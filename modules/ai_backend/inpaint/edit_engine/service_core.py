"""
File: modules/ai_backend/inpaint/edit_engine/service_core.py

Purpose:
`EditServiceCore` - the part of a two-handle region-edit service that does not
depend on the model: one run over the large-model manager with a PIPELINE handle
(DiT + AE) and a TEXT-ENCODER handle, each step reported to an optional
`PhaseObserver`. A model service subclasses it and adds its request, its plan
(`EditPlan`), its run scope and its `.status`.

Main responsibilities:
- `health` / `unload` - the service contract every backend service has
  (`inpaint/MODULE_README.md`, health snapshot); where each component is comes
  from the manager's ledger of both handle keys, never from the service's own
  bookkeeping;
- `_admit_locked` - the two admissions, the encoder's combined VRAM-axis ceiling
  (`runtime.large_models.paired.live_ceilings`) planned first;
- `run_admitted_locked` - from the admitted sessions to the end of a run: the
  disk-read sink, the load scope, the caller's run scope, the one failure path
  (`_finish_failed_locked`) and the run's memory readings (`memory_recorder`:
  begun after the admissions, measured until the sessions finished on every
  outcome; the caller's `run_report.RecordScope` finishes the record);
- `_step` - one manager step as one observer `Phase`, with the forecast info;
- `_load_locked`, `encode_steps_locked`, `served_steps_locked` - the steps every
  model runs alike.

Subclass seams: `_clear_cache` (the allocator-cache release, so a model keeps its
own patch point), `_health_fields` (the model's published keys, also read while
constructing: it must not touch subclass state), `_on_unload_locked` (what `unload`
drops beside the weights).

Notes:
- Lock order (the stated exception of the manager's rule "acquire before the
  service lock", `LargeModelManager.acquire`): both sessions are acquired
  UNDER the service lock, the pipeline before the encoder. These services hold no
  small-pool lease and register no reclaim callback that takes this lock (the
  large pool's reclaim only TRIES a handle's run lock), and one run opens two
  handles; under the lock the order is total: this lock -> pipeline ->
  encoder. Pinned by `flux3_klein/test_service.LockOrderTests`.
- The service never moves a weight itself: every placement change is a manager
  step; a phase function fetches its module from the `PhaseContext` on every
  call and is restartable (the manager may retry it on a gentler plan).
- Torch-free at import.
"""

from __future__ import annotations

import logging
import threading
import traceback
from abc import ABC, abstractmethod
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from typing import Any, TypeVar

from ...runtime.health_snapshot import HealthSnapshot
from ...runtime.large_models import paired
from ...runtime.large_models.degrade import classify_failure
from ...runtime.large_models.loader import LoadProgressSink
from ...runtime.large_models.manager import ComponentPlacement, LargeModelError, LargeModelManager, LargeModelRunFailed, PhaseContext, Session
from ...runtime.large_models.paired import EncoderNeed, HandleRequest, PairPhases
from ...runtime.large_models.run_report import RecordScope, RequestFacts, RunRecorder, encoder_count
from ...runtime.large_models.spec import ExecDevice, LargeModelSpec, RequestShape
from ...runtime.large_models.tiers import ComponentPlan, IDLE_PHASE, Steps, Tier, VramStep
from .phases import Phase, PhaseObserver, observed
from .spec_parts import COMPONENT_AE, COMPONENT_DIT, COMPONENT_ENCODER, PHASE_DECODE, PHASE_DENOISE, PHASE_ENCODE, PHASE_REF_ENCODE

log = logging.getLogger(__name__)

T = TypeVar("T")

#: A component's residency as the observer actions and `health()` read it:
#: (`DEVICE` / `HOST` / `DROPPED` = not held, where it executes; `None` = never ran).
Placement = tuple[Tier, ExecDevice | None]

_NOT_HELD: Placement = (Tier.DROPPED, None)

#: The components of each handle, in report order.
PIPELINE_COMPONENTS = (COMPONENT_DIT, COMPONENT_AE)
ENCODER_COMPONENTS = (COMPONENT_ENCODER,)

#: Which handle an observer phase's step belongs to (its effective steps and forecast).
_PIPELINE = "pipeline"
_ENCODER = "encoder"
_ENCODER_PHASES = frozenset({Phase.ENCODER_LOAD, Phase.ENCODE, Phase.ENCODER_RELEASE})


@dataclass(frozen=True)
class EditPlan:
    """What the core reads of a run decided before the admissions; a model's plan extends it.

    `pipeline` / `encoder`: the two handles' `paired.HandleRequest`s (model,
    `model_options`, format); `resource_steps`: the requested step pair;
    `info`: the observer info of every phase.
    """

    device: str
    pipeline: HandleRequest
    encoder: HandleRequest
    shape: RequestShape
    resource_steps: Steps
    info: Mapping[str, Any]


@dataclass
class HeldRun:
    """The last run's handles as the service knows them: the (finished) pipeline session, both keys and the run's facts.

    Where the components are is the manager's (`health()` reads the ledger of
    `pipeline_key` and `encoder_key`). `encoder_key` is computed from the
    options, whether or not the run opened the encoder handle; `variant` is the
    DiT source (`.value` its format id).
    """

    session: Session
    pipeline_key: str
    encoder_key: str
    device: str
    variant: Any
    compute_path: str


@dataclass
class Sessions:
    """The open sessions of one run: the pipeline's, and the encoder's (`None` when the run opened none).

    `admission_degrade` is the failure kind when the model lowered the request to
    be admitted at all (no session's ladder saw that); `None` otherwise.
    """

    pipeline: Session
    encoder: Session | None
    admission_degrade: str | None = None

    def of(self, phase: Phase) -> Session:
        """The session a step of `phase` belongs to (the pipeline's when the run has no encoder session)."""
        if phase in _ENCODER_PHASES and self.encoder is not None:
            return self.encoder
        return self.pipeline


def placement_of(placement: ComponentPlacement | None) -> Placement:
    """Where a component is per the manager's ledger, as the actions and `health()` read it.

    Not held (`tier` `None`) -> `DROPPED`; a component with any block on the
    device (whole, or juggled from RAM or the file) counts as on the device; one
    with no block on the device but units parked in RAM counts as in RAM.
    """
    if placement is None or placement.tier is None:
        return _NOT_HELD
    if placement.tier is Tier.HOST and placement.blocks_device == 0:
        return Tier.HOST, placement.exec_device
    return Tier.DEVICE, placement.exec_device


def target_of(plan: ComponentPlan) -> Placement:
    """Where a component will be after a step that reaches `plan` (the prediction an action is named by): juggled with k > 0 = on the device."""
    if plan.resident_blocks is not None and plan.resident_blocks > 0:
        return Tier.DEVICE, plan.exec_device
    tier = Tier.DROPPED if plan.tier is Tier.DISK else plan.tier
    return tier, plan.exec_device


def holds(placement: Placement) -> bool:
    """Whether `placement` is any held state (on the device or in RAM)."""
    return placement[0] in (Tier.DEVICE, Tier.HOST)


def steps_info(steps: Steps, suffix: str = "") -> dict[str, str]:
    """Observer / health keys of a step pair: `vram_step<suffix>`, `ram_step<suffix>`."""
    return {f"vram_step{suffix}": steps.vram.value, f"ram_step{suffix}": steps.ram.value}


#: The forecast entry each observer phase is measured against: `(handle,
#: kind, name)` = a model phase or the transition the step performs
#: (`"<from>-><to>"`, `idle` = before the first phase) of that handle's
#: forecast; `None` = no forecast entry (ENCODER_RELEASE ends the encoder
#: session, which `finish` performs outside any forecast step). The load scope
#: and DIT_OFFLOAD are parts of the pipeline's first transition (into
#: `ref_encode`, its first phase).
_FORECAST_STEP: Mapping[Phase, tuple[str, str, str] | None] = {
    Phase.DIT_LOAD: (_PIPELINE, "transition", f"{IDLE_PHASE}->{PHASE_REF_ENCODE}"),
    Phase.AE_LOAD: (_PIPELINE, "transition", f"{IDLE_PHASE}->{PHASE_REF_ENCODE}"),
    Phase.DIT_OFFLOAD: (_PIPELINE, "transition", f"{IDLE_PHASE}->{PHASE_REF_ENCODE}"),
    Phase.ENCODER_LOAD: (_ENCODER, "transition", f"{IDLE_PHASE}->{PHASE_ENCODE}"),
    Phase.ENCODE: (_ENCODER, "phase", PHASE_ENCODE),
    Phase.ENCODER_RELEASE: None,
    Phase.REF_ENCODE: (_PIPELINE, "phase", PHASE_REF_ENCODE),
    Phase.DIT_RESTORE: (_PIPELINE, "transition", f"{PHASE_REF_ENCODE}->{PHASE_DENOISE}"),
    Phase.DENOISE: (_PIPELINE, "phase", PHASE_DENOISE),
    Phase.DIT_OFFLOAD_DECODE: (_PIPELINE, "transition", f"{PHASE_DENOISE}->{PHASE_DECODE}"),
    Phase.DECODE: (_PIPELINE, "phase", PHASE_DECODE),
}


class EditServiceCore(ABC):
    """A two-handle region-edit generator over the large-model manager (module notes).

    Registers the model's handles (`specs`, by name) with `large_models` once.
    `owner` is the display name in the service's log records and refusals;
    `pair` the two-handle rule's phases; `canceled` the exception a caller's
    observer or step callback raises to cancel: not a memory failure, nothing
    is unloaded for it and it is not recorded as the last error.

    Between runs the weights stay wherever the run's step pair leaves them,
    owned by the manager (an idle handle may be parked or dropped there for
    another model). One `RLock` serializes the service's runs and is taken
    BEFORE both admissions (module notes); `health()` never takes it.
    """

    def __init__(self, large_models: LargeModelManager, *, owner: str, specs: Mapping[str, LargeModelSpec], pair: PairPhases, canceled: type[Exception]) -> None:
        self._lock = threading.RLock()
        self._large = large_models
        self._owner = owner
        self._pair = pair
        self._canceled = canceled
        self._model_names = tuple(specs)
        registered = set(large_models.models())
        for name, spec in specs.items():
            if name not in registered:
                large_models.register(spec, model=name)
        # Replaced (never mutated) so `health()` reads it without the lock.
        self._held: HeldRun | None = None
        self._last_error: str | None = None
        self._health = HealthSnapshot(**self._published_fields())

    # ---- subclass seams ----
    @abstractmethod
    def _clear_cache(self) -> None:
        """Release the allocator cache with this model's policy."""

    @abstractmethod
    def _health_fields(self, held: HeldRun | None) -> Mapping[str, Any]:
        """The model's own published health keys for the run `held` (`None` = no run); called from `__init__` too, so it reads `held` alone."""

    @abstractmethod
    def _on_unload_locked(self) -> None:
        """Drop what `unload` drops beside the manager's weights; caller holds `self._lock`."""

    # ---- health / unload ----
    def health(self) -> dict[str, Any]:
        """The health fields; answers while a run holds the lock (never takes it).

        Published at the end of every run / unload: `device`, `model_key` (the
        pipeline handle's key), `variant`, the model's `_health_fields`,
        `compute_path`, `vram_step` / `ram_step` (the pipeline's effective pair
        of the last run), `degraded`, `last_error`. Live, from the manager's
        ledger of BOTH handle keys (`LargeModelManager.placements`: no probe,
        never waits for a session; the manager may park or drop an idle handle
        at any time): `loaded` (any weights of either handle held), `ready`
        (DiT + AE held), `dit_device` (the run device while any DiT block is
        there, `cpu` while it is parked in RAM, `None` when not held),
        `encoder_resident` (likewise for the text encoder handle; `cpu` also
        when it runs on the CPU).
        """
        fields = self._health.read()
        held = self._held
        placements: dict[str, ComponentPlacement] = {}
        if held is not None:
            placements.update(self._large.placements(held.pipeline_key))
            placements.update(self._large.placements(held.encoder_key))
        locations = {name: self._location(held, placements.get(name)) for name in (*PIPELINE_COMPONENTS, *ENCODER_COMPONENTS)}
        fields.update(
            loaded=any(value is not None for value in locations.values()),
            ready=locations[COMPONENT_DIT] is not None and locations[COMPONENT_AE] is not None,
            dit_device=locations[COMPONENT_DIT],
            encoder_resident=locations[COMPONENT_ENCODER],
        )
        return fields

    @staticmethod
    def _location(held: HeldRun | None, placement: ComponentPlacement | None) -> str | None:
        """`health()` location of a component placed at `placement`: the run device, `cpu`, or `None` when not held."""
        tier, exec_device = placement_of(placement)
        if held is None or not holds((tier, exec_device)):
            return None
        if tier is Tier.DEVICE and exec_device is ExecDevice.RUN_DEVICE:
            return held.device
        return "cpu"

    def _published_fields(self) -> dict[str, Any]:
        """The published health fields of the guarded state."""
        held = self._held
        session = held.session if held is not None else None
        return {
            "device": held.device if held is not None else None,
            "model_key": held.pipeline_key if held is not None else None,
            "variant": held.variant.value if held is not None else None,
            **self._health_fields(held),
            "compute_path": held.compute_path if held is not None else None,
            "vram_step": session.steps_effective.vram.value if session is not None else None,
            "ram_step": session.steps_effective.ram.value if session is not None else None,
            "degraded": session.degraded if session is not None else False,
            "last_error": self._last_error,
        }

    def _publish_health_locked(self) -> None:
        """Republish the published fields from the guarded state; caller holds `self._lock`."""
        self._health.publish(**self._published_fields())

    def unload(self) -> bool:
        """Drop every idle handle of this service's models (all formats, devices) from the manager; `False` when none held weights.

        A handle in another thread's session is skipped by the manager (this
        service's own runs are serialized by its lock).
        """
        with self._lock:
            dropped: list[str] = []
            for name in self._model_names:
                dropped.extend(self._large.unload(name))
            self._on_unload_locked()
            self._held = None
            self._publish_health_locked()
        if dropped:
            log.info("%s: выгружено: %s", self._owner, ", ".join(dropped))
        return bool(dropped)

    # ---- admission ----
    def _admit_locked(self, plan: EditPlan, *, encodes: bool) -> Sessions:
        """The admissions of one run, pipeline before encoder (module notes); caller holds `self._lock`.

        `encodes`: only then is the encoder handle admitted, its combined
        VRAM-axis ceiling planned FIRST, while this run's pipeline holds no
        reservation (`paired.live_ceilings`). A refusal of either admission
        records `last_error`, touches no weight (a pipeline already admitted is
        finished with nothing read) and is re-raised.

        # Raises
        `LargeModelError` (`LargeModelRefused`) from either admission;
        `ValueError` from the manager for an invalid request.
        """
        try:
            ceilings = None
            if encodes:
                alone = self._large.profiles(plan.pipeline.model, plan.pipeline.options, plan.shape, device=plan.device, format=plan.pipeline.format, steps=plan.resource_steps)
                ceilings = paired.live_ceilings(self._large, alone, plan.encoder, plan.shape, plan.device, self._pair, until=VramStep.MIN)
            pipeline = self._acquire(plan.pipeline, plan)
        except LargeModelError as exc:
            self._refused_locked(plan.pipeline.model, exc)
            raise
        if not encodes:
            return Sessions(pipeline, None)
        try:
            encoder = self._acquire(plan.encoder, plan, device_cap_bytes=paired.encoder_cap_beside(ceilings, pipeline, self._pair, owner=self._owner))
        except BaseException as exc:
            # Nothing was read for the pipeline: its finish only releases the
            # reservation, the run lock and the lease.
            pipeline.finish(exc)
            if isinstance(exc, LargeModelError):
                self._refused_locked(plan.encoder.model, exc)
            raise
        return Sessions(pipeline, encoder)

    def _acquire(self, handle: HandleRequest, plan: EditPlan, *, device_cap_bytes: int | None = None) -> Session:
        """Admit one session of `handle` with the request's steps (call under `self._lock`, pipeline before encoder)."""
        return self._large.acquire(handle.model, handle.options, plan.shape, device=plan.device, format=handle.format, steps=plan.resource_steps, device_cap_bytes=device_cap_bytes)

    def _refused_locked(self, model: str, exc: LargeModelError) -> None:
        """Record an admission refusal of `model` as the last error (logged); caller holds `self._lock`."""
        self._last_error = str(exc)
        self._publish_health_locked()
        log.warning("%s: запуск не допущен (%s): %s", self._owner, model, exc)

    # ---- one run ----
    def memory_recorder(self, plan: EditPlan, scope: RecordScope | None, *, encoder_on_cpu: bool, need: EncoderNeed, opens_session: bool, encoder_key: str) -> RunRecorder | None:
        """The run's memory recorder (`run_report.RunRecorder`), attached to `scope`; `None` when the caller asked for no record (`scope` or its sink `None`).

        Call it under the service lock BEFORE the admissions: what the record's
        forecast counts of the encoder is decided here from `need` (the run's
        `EncoderNeed`, as the profiles adapter decides it), planning the
        encoder's forecast like `paired.plan_pair` when it is counted but
        `opens_session` is false (`run_report.encoder_count`); `encoder_key` is
        the encoder handle's key. The request facts come from `plan`: its shape,
        the handles' formats and the observer info's `steps` / `encoder_mode`;
        `encoder_on_cpu` is the model's «Энкодер на CPU» switch. It measures
        nothing until `run_admitted_locked` begins it; the scope finishes it.
        """
        if scope is None or scope.sink is None:
            return None
        encoder_mode = plan.info.get("encoder_mode")
        request = RequestFacts.of(plan.shape, steps=int(plan.info["steps"]), weight_format=plan.pipeline.format, encoder_format=plan.encoder.format, encoder_on_cpu=encoder_on_cpu, encoder_mode=str(encoder_mode) if encoder_mode is not None else None, lora=False)
        count = encoder_count(self._large, plan.pipeline, plan.encoder, plan.shape, plan.device, plan.resource_steps, self._pair, need, key=encoder_key, opens_session=opens_session, owner=self._owner)
        recorder = RunRecorder(self._large, scope.sink, owner=self._owner, model=plan.pipeline.model, device=plan.device, pair=self._pair, request=request, encoder=count)
        return recorder if scope.attach(recorder) else None

    def run_admitted_locked(self, sessions: Sessions, held: HeldRun, plan: EditPlan, observer: PhaseObserver | None, load_progress: LoadProgressSink | None, run: Callable[[], T], *, recorder: RunRecorder | None = None) -> T:
        """From the admissions to the end of a run: `load_progress` on both sessions, the load scope, `run()`, then the pipeline's `finish`; caller holds `self._lock`.

        `held` becomes the last run on success and on failure; any failure goes
        through `_finish_failed_locked` and is re-raised. `recorder` (the
        memory record, `memory_recorder`) begins before the load scope and
        takes its end readings after the sessions finished, on every outcome;
        the caller's `RecordScope` finishes it with the request's terminal
        outcome. It never changes the run's outcome.
        """
        # Registered before the first step, so the load scope's reads are seen too.
        sessions.pipeline.set_load_progress(load_progress)
        if sessions.encoder is not None:
            sessions.encoder.set_load_progress(load_progress)
        if recorder is not None:
            recorder.begin(sessions.pipeline, sessions.encoder, admission_degrade=sessions.admission_degrade)
        try:
            try:
                load_failed = True
                self._load_locked(sessions, plan, observer)
                load_failed = False
                result = run()
            except BaseException as exc:
                self._finish_failed_locked(sessions, held, exc, load_failed=load_failed)
                raise
            sessions.pipeline.finish()
            self._held = held
            self._last_error = None
            self._publish_health_locked()
            return result
        finally:
            if recorder is not None:
                recorder.end_measure()

    def _release_failed_run_memory(self, exc: BaseException) -> None:
        """Free what a failed run left only in `exc`'s frames, then release the allocator cache.

        A tensor a failed call created (the activations of a failed denoise) is
        referenced by the locals of the frames in `exc.__traceback__` until the
        caller drops the exception, so a cache release alone would free nothing.
        `traceback.clear_frames` drops those locals (finished frames only; the
        line information stays) before `_clear_cache`. Call it after the
        traceback was logged. A failing release is logged and goes no further,
        so the caller re-raises the run's own exception.
        """
        traceback.clear_frames(exc.__traceback__)
        try:
            self._clear_cache()
        except Exception:
            log.exception("%s: кэш распределителя не освобождён после сбоя", self._owner)

    def _finish_failed_locked(self, sessions: Sessions, held: HeldRun, exc: BaseException, *, load_failed: bool) -> None:
        """End a failed run: both sessions finish with `exc`, a failed LOAD scope drops the run's pipeline handle, the error is recorded and its memory released.

        A memory failure makes the manager drop every component of the
        session it hit; any other failure keeps the between-runs state, except
        in the load scope: a failed load registers nothing (the partial
        pipeline handle `held.pipeline_key` is unloaded; every other handle is
        left alone). Caller holds `self._lock`.
        """
        canceled = isinstance(exc, self._canceled)
        try:
            # The encoder first: it was admitted last (finish is idempotent; the
            # run may have finished it at ENCODER_RELEASE already).
            if sessions.encoder is not None:
                sessions.encoder.finish(exc)
            sessions.pipeline.finish(exc)
            memory = isinstance(exc, LargeModelRunFailed) or classify_failure(exc, step="finish") is not None
            if load_failed and not memory and not canceled:
                dropped = self._large.unload_key(held.pipeline_key)
                log.info("%s: загрузка не удалась, частично загруженный пайплайн выгружен (%s)", self._owner, held.pipeline_key if dropped else "-")
            self._held = held
        finally:
            if canceled:
                # A cancel is the user's choice, not a failure of the service.
                self._publish_health_locked()
                log.info("%s: генерация отменена (%s): %s", self._owner, held.pipeline_key, exc)
                self._release_failed_run_memory(exc)
            else:
                self._last_error = str(exc)
                self._publish_health_locked()
                if isinstance(exc, Exception):
                    log.exception("%s: генерация не удалась (%s): %s", self._owner, held.pipeline_key, exc)
                else:
                    log.warning("%s: генерация прервана (%s): %r", self._owner, held.pipeline_key, exc)
                self._release_failed_run_memory(exc)

    # ---- the ledger ----
    @staticmethod
    def _placements(session: Session, components: tuple[str, ...]) -> dict[str, Placement]:
        """Where `components` of `session`'s handle are right now (the ledger, via `Session.placements`)."""
        found = session.placements()
        return {name: placement_of(found.get(name)) for name in components}

    def _holds_key(self, key: str) -> bool:
        """Whether the handle `key` holds any byte anywhere (the ledger; never waits for a session)."""
        return any(holds(placement_of(placement)) for placement in self._large.placements(key).values())

    # ---- steps ----
    def _forecast_info(self, sessions: Sessions, phase: Phase) -> dict[str, Any]:
        """Observer info: the forecast of `phase`'s step and of the whole run, from the plans in force (bytes; host = absolute RSS).

        The run's figures are the two-handle rule's (`paired.run_forecast` over
        the service's `pair`, encoding exactly when the run holds an encoder
        session: the pipeline's phases with a retained encoder beside them, the
        encode moment beside the `ref_encode` weights; host = the pipeline's
        plus the encoder's growth above the baseline RSS, counted once). A step
        without an entry (ENCODER_RELEASE, or an encoder step of a run without
        an encoder session) reports `None` for its own two keys.
        """
        pipeline = sessions.pipeline.forecast
        encoder = sessions.encoder.forecast if sessions.encoder is not None else None
        target = _FORECAST_STEP[phase]
        entry = None
        if target is not None:
            handle, kind, name = target
            forecast = pipeline if handle == _PIPELINE else encoder
            if forecast is not None:
                entry = (forecast.phases if kind == "phase" else forecast.transitions).get(name)
        run = paired.run_forecast(pipeline, encoder, self._pair, encodes=encoder is not None)
        return {
            "forecast_device_peak": entry.device_peak if entry is not None else None,
            "forecast_host_peak": entry.host_peak if entry is not None else None,
            "forecast_run_device_peak": run.device_peak,
            "forecast_run_host_peak": run.host_peak,
            "forecast_calibrated": run.calibrated,
        }

    def _step(self, observer: PhaseObserver | None, phase: Phase, sessions: Sessions, info: Mapping[str, Any], run: Callable[[], T], **extra: Any) -> T:
        """Run one manager step as observer `phase`.

        Begin info = `info` + the effective steps of the step's handle
        (`vram_step_effective`, `ram_step_effective`) + the forecast of the
        plans in force for this step (`_forecast_info`) + `extra`; the end event
        repeats it.
        """
        session = sessions.of(phase)
        with observed(observer, phase, **info, **steps_info(session.steps_effective, "_effective"), **self._forecast_info(sessions, phase), **extra):
            return run()

    def _load_locked(self, sessions: Sessions, plan: EditPlan, observer: PhaseObserver | None) -> None:
        """The load scope: DIT_LOAD, AE_LOAD on the pipeline handle.

        A component that holds nothing is read into its place for the
        pipeline's first phase (`Session.load`, action `loaded`); one already
        held is left for DIT_OFFLOAD (action `resident` = nothing read). A
        component the plan keeps nowhere before its own phase is read by the
        step that needs it. Caller holds `self._lock`.
        """
        session = sessions.pipeline
        first = session.plan.phases[0]
        for phase, name in ((Phase.DIT_LOAD, COMPONENT_DIT), (Phase.AE_LOAD, COMPONENT_AE)):
            reads = not holds(self._placements(session, PIPELINE_COMPONENTS)[name]) and holds(target_of(first.components[name]))
            self._step(observer, phase, sessions, plan.info, (lambda name=name: session.load(name)) if reads else (lambda: None), action="loaded" if reads else "resident")

    @staticmethod
    def _dit_out_action(before: Placement, after: Placement) -> str:
        """DIT_OFFLOAD / DIT_OFFLOAD_DECODE `action`: `offloaded` (leaves the device), `on_host` (stays in RAM), `skipped`."""
        if before[0] is Tier.DEVICE and after[0] is not Tier.DEVICE:
            return "offloaded"
        if before[0] is Tier.HOST and after[0] is Tier.HOST:
            return "on_host"
        return "skipped"

    def served_steps_locked(self, sessions: Sessions, info: Mapping[str, Any], observer: PhaseObserver | None, *, build: Callable[[], T], text_info: Callable[[T], Mapping[str, Any]]) -> T:
        """ENCODER_LOAD, ENCODE and ENCODER_RELEASE of a run whose encoder output is already known (caller holds `self._lock`).

        Touches no encoder: ENCODER_LOAD reports `action` `cached` (nothing
        done), ENCODE runs `build()`, ENCODER_RELEASE does nothing; their
        forecast keys are `None` when the run has no encoder session.
        `text_info(encoded)` adds the release step's keys. Returns `build()`'s
        result.
        """
        self._step(observer, Phase.ENCODER_LOAD, sessions, info, lambda: None, action="cached")
        encoded = self._step(observer, Phase.ENCODE, sessions, info, build)
        self._step(observer, Phase.ENCODER_RELEASE, sessions, {**info, **text_info(encoded)}, lambda: None)
        return encoded

    def encode_steps_locked(
        self,
        sessions: Sessions,
        info: Mapping[str, Any],
        observer: PhaseObserver | None,
        *,
        prepare: Callable[[], Any],
        encode_phase: Callable[[], Callable[[PhaseContext], T]],
        text_info: Callable[[T], Mapping[str, Any]],
        on_encoded: Callable[[T], None] | None = None,
    ) -> T:
        """ENCODER_LOAD, ENCODE and ENCODER_RELEASE on the encoder handle; returns the phase's result (caller holds `self._lock`).

        ENCODER_LOAD = `prepare()` (host-side reads such as the text processor)
        then `transition(None, encode)`, `action` `loaded` / `restored` /
        `resident`; ENCODE = `run_phase(encode)` of the restartable function
        `encode_phase()` returns; `on_encoded(result)` runs between the two
        steps; ENCODER_RELEASE (`text_info(result)` adds its keys) = `finish()`,
        which shrinks the encoder to its between-runs state now (it is not
        needed again this run) and releases its reservation.

        # Raises
        `RuntimeError` when the run has no encoder session (`_admit_locked`
        opens one whenever `encodes` is true); whatever the steps raise.
        """
        encoder = sessions.encoder
        if encoder is None:
            # `_admit_locked` opens the encoder whenever the prompt decision says the run encodes.
            raise RuntimeError(f"{self._owner}: кодирование промпта без сеанса текстового энкодера")
        before = self._placements(encoder, ENCODER_COMPONENTS)[COMPONENT_ENCODER]
        target = target_of(encoder.plan.phase(PHASE_ENCODE).components[COMPONENT_ENCODER])
        if not holds(before) or before[1] is not target[1]:
            encoder_action = "loaded"
        elif before[0] is Tier.HOST and target[0] is Tier.DEVICE:
            encoder_action = "restored"
        else:
            encoder_action = "resident"

        def enter_encode() -> None:
            prepare()
            encoder.transition(None, PHASE_ENCODE)

        self._step(observer, Phase.ENCODER_LOAD, sessions, info, enter_encode, action=encoder_action)

        encode = encode_phase()
        encoded = self._step(observer, Phase.ENCODE, sessions, info, lambda: encoder.run_phase(PHASE_ENCODE, encode))
        if on_encoded is not None:
            on_encoded(encoded)
        self._step(observer, Phase.ENCODER_RELEASE, sessions, {**info, **text_info(encoded)}, encoder.finish)
        return encoded
