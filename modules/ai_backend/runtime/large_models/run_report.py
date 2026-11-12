"""
File: modules/ai_backend/runtime/large_models/run_report.py

Purpose:
The per-run memory record of a two-handle large-model run (protocol 31,
`ipc/PROTOCOL.md` §5.10 "Memory record"): what one ADMITTED run of FLUX.2
klein, FLUX.3 klein, Fibo 2.0 Edit or Qwen Image 2.1 really used on the device
and on the host, next to the forecast the user was shown, and THE verdict on
that forecast. The one owner of the measurement, of the record's shape and of
the thresholds; the client (Rust `ms_local_ai::memory_report`) renders the
verdict as received and never re-judges.

Main responsibilities:
- `judge` / `judge_axis` - the thresholds (`UNDER_TOLERANCE_BYTES`,
  `OVER_ABS_BYTES`, `OVER_FRACTION`) and the per-axis rules (not applicable,
  not judged, a memory failure, the WARN downgrades); pure;
- `RecordScope` - the boundary of one request's record: the code that builds
  the complete answer opens it, the service attaches the run's recorder to it,
  and its close finishes the record with the TERMINAL outcome (an answer that
  fails after the run makes the record `failed`);
- `EncoderCount` / `encoder_count` - what the run's forecast counts of the
  encoder, decided from the run's `EncoderNeed` exactly as
  `paired.plan_pair` decides it for the panel's `run` figure;
- `MemorySampler` - one daemon thread per run sampling the host RSS, the
  device's used bytes and the other holdings' ledger every `SAMPLE_INTERVAL_S`;
- `TorchDeviceStats` (`DeviceStats`) - the allocator's peak reserved bytes
  (`reset_peak_memory_stats` / `max_memory_reserved`) and the device facts;
  `PeakRegistry` - the process-wide owner of those per-device counters;
- `RunRecorder` - the one builder of a record: `begin` after the admissions,
  `note_encoder` for an encoder session opened later (FLUX.2), `end_measure`
  when the sessions finished, `finish` (from the scope) builds the record
  and hands it to the `MemoryReportSink`;
- `MemoryReportSink` - the IPC layer's end: the method name and `emit`.

"Actual", so it compares with the forecast's own definition:
- device: `max_memory_reserved` since the run's start (this process, the
  allocator cache included: the forecast's margin covers cache) minus the
  ledger device bytes of every OTHER torch holding at the start (both pools;
  an onnxruntime arena is outside torch's allocator), plus the context
  constant the forecast assumed (`device_overhead`: it cannot be measured in
  production, so both sides compare torch bytes);
- host: the sampled peak of `RssAnon + RssShmem` (the manager's host probe,
  the reading the baseline RSS uses) minus the ledger host bytes of every
  OTHER large holding at the start (small-pool bytes are inside the baseline
  on both sides).
"Other" = every key but the run's pipeline and the encoder handle the
forecast counts. The forecast (`forecast.admitted`) is the panel's `run`
figure for the same request: the encoder is counted when the run's
`EncoderNeed` counts it (installed and needed, or resident), with the encode
moment when it says the run encodes, whether or not the run then opened an
encoder session; a counted encoder's handle is never "other".

Notes:
- Measurement never breaks a run: every failing reading becomes `null` and
  the axis is `not_judged` with a note naming the reading, logged once per
  process and reading; a record that cannot be built is logged and dropped;
  a sink that raises is logged once and ignored.
- `reset_peak_memory_stats` is process-wide per device: `PeakRegistry` resets
  only when no other recorder is active on the device, and a recorder that
  overlapped another one marks its device axis `not_judged`. A lease in use or
  a ledger change of another holding seen at the start, at the end or by the
  sampler makes the affected axis `not_judged`, never a false ERROR. A
  recorder exists only when a caller asked for a record (the calibration
  tool resets the same counters per step and never asks).
- An admission refusal writes no record: a recorder is begun only after the
  admissions succeeded, and a scope without a begun recorder emits nothing.
- Stdlib only at import; torch is reached lazily by `TorchDeviceStats`.
"""

from __future__ import annotations

import logging
import platform
import threading
import time
from collections.abc import Callable
from dataclasses import dataclass, field
from types import TracebackType
from typing import Any, Protocol

from ..memory_probe import cuda_device_index
from ..torch_support import is_torch_available
from .degrade import RunFailure, classify_failure
from .forecast import Forecast
from .manager import LargeModelManager, LargeModelRunFailed, OthersState, Session
from .paired import EncoderNeed, HandleRequest, PairPhases, RunForecast, plan_pair, run_forecast
from .planner import Planned
from .spec import RequestShape
from .tiers import Steps
log = logging.getLogger(__name__)

#: The record schema (`schema`); the client refuses any other.
SCHEMA = 1

_MIB = 1 << 20
_GIB = 1 << 30

#: `under` iff actual > forecast + this (bytes).
UNDER_TOLERANCE_BYTES = 256 * _MIB
#: `over` iff forecast - actual > max(this, `OVER_FRACTION` x actual) (bytes).
OVER_ABS_BYTES = 2 * _GIB
#: See `OVER_ABS_BYTES`.
OVER_FRACTION = 0.5

#: The sampler's period (seconds).
SAMPLE_INTERVAL_S = 0.05

#: How long `MemorySampler.stop` waits for its thread (seconds); it only sleeps between readings.
_SAMPLER_JOIN_S = 2.0

# Verdict statuses and severities (wire ids).
OK = "ok"
UNDER = "under"
OVER = "over"
NOT_JUDGED = "not_judged"
NOT_APPLICABLE = "not_applicable"
ERROR = "error"
WARN = "warn"
INFO = "info"
NONE = "none"

DEVICE_AXIS = "device"
HOST_AXIS = "host"


# --------------------------------------------------------------------- verdict
@dataclass(frozen=True)
class Verdict:
    """One axis' verdict: `status`, `severity`, the `forecast` and `actual` bytes (`None` = none), `delta` = actual - forecast, `note` (English log text)."""

    status: str
    severity: str
    forecast: int | None
    actual: int | None
    delta: int | None
    note: str

    def to_wire(self) -> dict[str, Any]:
        """The record's `verdict.<axis>` object."""
        return {"status": self.status, "severity": self.severity, "forecast": self.forecast, "actual": self.actual, "delta": self.delta, "note": self.note}


@dataclass(frozen=True)
class JudgeFlags:
    """What downgrades a miss of one axis from ERROR to WARN: an uncalibrated axis (`calibrated` false), the host axis of the first large run of the process (`first_run`), a degraded run (`degraded`)."""

    calibrated: bool
    first_run: bool = False
    degraded: bool = False


def judge(forecast: int, actual: int, flags: JudgeFlags) -> Verdict:
    """THE thresholds of one measured axis (bytes): `under` iff `actual > forecast + UNDER_TOLERANCE_BYTES`, `over` iff `forecast - actual > max(OVER_ABS_BYTES, OVER_FRACTION * actual)`, else `ok`.

    A miss is `error`, or `warn` when any of `flags` downgrades it (the note
    names why); `ok` is `info`.
    """
    delta = actual - forecast
    if actual > forecast + UNDER_TOLERANCE_BYTES:
        status, note = UNDER, "actual exceeds the forecast by more than 256 MiB"
    elif forecast - actual > max(OVER_ABS_BYTES, OVER_FRACTION * actual):
        status, note = OVER, "the forecast exceeds actual by more than max(2 GiB, 50% of actual)"
    else:
        return Verdict(OK, INFO, forecast, actual, delta, "within tolerance")
    reasons = [reason for reason, applies in (("uncalibrated axis", not flags.calibrated), ("first run of the backend process", flags.first_run), ("degraded run", flags.degraded)) if applies]
    if reasons:
        return Verdict(status, WARN, forecast, actual, delta, f"{note}; warn only: {', '.join(reasons)}")
    return Verdict(status, ERROR, forecast, actual, delta, note)


@dataclass(frozen=True)
class AxisFacts:
    """Everything one axis is judged on (`judge_axis`).

    `forecast`: the admitted run forecast's figure; `actual`: the measured one
    (`None` = not measured, `unmeasured` says why); `blocked`: the reason the
    axis cannot be judged (concurrency, moved holdings, a cancel, a
    non-memory failure, a memory failure on the other axis); `failure`: the
    note of a memory failure on THIS axis; `applicable`: false for the device
    axis of a host run device.
    """

    forecast: int
    actual: int | None
    flags: JudgeFlags
    blocked: str | None = None
    failure: str | None = None
    unmeasured: str | None = None
    applicable: bool = True


def judge_axis(facts: AxisFacts) -> Verdict:
    """The verdict of one axis, rules in order: not applicable; `blocked` -> `not_judged`; a memory failure here -> `under` + `error` (an admitted run that died of memory is a wrong prediction by definition); unmeasured -> `not_judged`; else `judge`."""
    if not facts.applicable:
        return Verdict(NOT_APPLICABLE, NONE, None, None, None, "host run device: no device axis")
    if facts.blocked is not None:
        delta = facts.actual - facts.forecast if facts.actual is not None else None
        return Verdict(NOT_JUDGED, INFO, facts.forecast, facts.actual, delta, facts.blocked)
    if facts.failure is not None:
        return Verdict(UNDER, ERROR, facts.forecast, None, None, facts.failure)
    if facts.actual is None:
        return Verdict(NOT_JUDGED, INFO, facts.forecast, None, None, facts.unmeasured or "not measured")
    return judge(facts.forecast, facts.actual, facts.flags)


# --------------------------------------------------------------------- sinks and context
@dataclass(frozen=True)
class MemoryReportSink:
    """Where a run's record goes: `method` (the IPC method the run serves, recorded verbatim), `emit(record)` (the IPC layer's frame writer; must not raise for a dead peer), `whole_region` (the wire switch when the caller knows it, `None` = unknown)."""

    method: str
    emit: Callable[[dict[str, Any]], None]
    whole_region: bool | None = None


@dataclass(frozen=True)
class RequestFacts:
    """What a service knows of a run before its admissions, recorded verbatim (`request` of the record, the switches aside).

    `steps`: the denoise steps; `references`: `(width, height)` of every
    reference image; `prompt_tokens` as the request shape says (`None` = the
    spec's default); `encoder_mode` the model's encoder build id (`None` when
    the model has none).
    """

    width: int
    height: int
    references: tuple[tuple[int, int], ...]
    prompt_tokens: int | None
    steps: int
    weight_format: str
    encoder_format: str | None
    encoder_on_cpu: bool
    encoder_mode: str | None
    lora: bool

    @classmethod
    def of(cls, shape: RequestShape, *, steps: int, weight_format: str, encoder_format: str | None, encoder_on_cpu: bool, encoder_mode: str | None, lora: bool) -> RequestFacts:
        """The facts of `shape` plus the run's switches."""
        return cls(width=int(shape.width), height=int(shape.height), references=tuple((int(w), int(h)) for w, h in shape.references), prompt_tokens=shape.prompt_tokens, steps=int(steps), weight_format=weight_format, encoder_format=encoder_format, encoder_on_cpu=bool(encoder_on_cpu), encoder_mode=encoder_mode, lora=bool(lora))


class RunCounter:
    """The process-wide run counter: `next()` -> `(run_id, first_run_in_process)`. Thread-safe."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._count = 0

    def next(self) -> tuple[int, bool]:
        """The next run id (1-based) and whether it is the first."""
        with self._lock:
            self._count += 1
            return self._count, self._count == 1


#: The backend process's counter: "the first large run of the process" is a
#: process fact by definition (its host growth includes the one-time runtime
#: libraries), so it lives once per process. Tests pass their own.
PROCESS_RUNS = RunCounter()


class _OnceLog:
    """Log a message once per process and key (a reading that fails fails on every run)."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._seen: set[str] = set()

    def warning(self, key: str, message: str, *args: Any, exc_info: bool = False) -> None:
        with self._lock:
            first = key not in self._seen
            self._seen.add(key)
        log.log(logging.WARNING if first else logging.DEBUG, message, *args, exc_info=exc_info)


_ONCE = _OnceLog()


# --------------------------------------------------------------------- device stats
@dataclass(frozen=True)
class DeviceFacts:
    """The run device as torch names it (`None` = unknown): `name`, `gcn_arch` (ROCm), `capability` (`"<major>.<minor>"`)."""

    name: str | None
    gcn_arch: str | None
    capability: str | None


class DeviceStats(Protocol):
    """The allocator readings of a GPU run device; every method may raise (the recorder turns a failure into `null`)."""

    def reset_peak(self, device: str) -> None: ...

    def reserved(self, device: str) -> int: ...

    def peak_reserved(self, device: str) -> int: ...

    def facts(self, device: str) -> DeviceFacts: ...


class TorchDeviceStats:
    """`DeviceStats` over `torch.cuda` (CUDA and ROCm builds); torch imported lazily.

    # Raises (every method)
    `RuntimeError` without torch or without a usable CUDA/ROCm device; what
    `torch.cuda` raises otherwise.
    """

    @staticmethod
    def _cuda() -> Any:
        if not is_torch_available():
            raise RuntimeError("torch is not available")
        import torch

        if not torch.cuda.is_available():
            raise RuntimeError("torch.cuda is not available")
        return torch.cuda

    def reset_peak(self, device: str) -> None:
        cuda = self._cuda()
        # Before CUDA is initialized the allocator holds nothing and refuses a
        # reset ("Invalid device argument"); its peak then counts from zero
        # anyway, so there is nothing to reset (and initializing it here could
        # create a context on another card).
        if cuda.is_initialized():
            cuda.reset_peak_memory_stats(cuda_device_index(device))

    def reserved(self, device: str) -> int:
        return int(self._cuda().memory_reserved(cuda_device_index(device)))

    def peak_reserved(self, device: str) -> int:
        return int(self._cuda().max_memory_reserved(cuda_device_index(device)))

    def facts(self, device: str) -> DeviceFacts:
        from .. import torch_flavour

        cuda = self._cuda()
        index = cuda_device_index(device)
        if index is None:
            index = int(cuda.current_device())
        major, minor = cuda.get_device_capability(index)
        entry = next((fact for fact in torch_flavour.gpu_device_facts() if fact.get("index") == index), None)
        name = str(entry["name"]) if entry is not None and entry.get("name") else None
        gcn_arch = entry.get("gcn_arch") if entry is not None else None
        return DeviceFacts(name=name, gcn_arch=str(gcn_arch) if gcn_arch else None, capability=f"{major}.{minor}")



# --------------------------------------------------------------------- the encoder the forecast counts
@dataclass(frozen=True)
class EncoderCount:
    """What a run's forecast counts of the encoder handle (`encoder_count`).

    `need`: the run's `EncoderNeed`, decided as the profiles adapter decides it;
    `key`: the encoder handle's residency key (never an "other" holding while
    counted); `forecast`: the encoder's forecast beside the pipeline as
    `paired.plan_pair` shows it, for a counted encoder the run does not open a
    session for (a served prompt); `None` otherwise (an opened session's own
    admitted forecast is used).
    """

    need: EncoderNeed
    key: str | None
    forecast: Forecast | None = None


def encoder_count(manager: LargeModelManager, pipeline: HandleRequest, encoder: HandleRequest, shape: RequestShape, device: str, steps: Steps, pair: PairPhases, need: EncoderNeed, *, key: str | None, opens_session: bool, owner: str) -> EncoderCount:
    """The run's `EncoderCount`; call it BEFORE the pipeline's admission (`paired.plan_pair` would claim its reservation twice).

    A counted encoder the run opens no session for gets its forecast from
    `paired.plan_pair` over the same inputs as the panel (the encoder's shown
    forecast: a plan's full one, a refusal's closest attempt). Read-only and
    only when that forecast is needed; never raises (a failed planning is
    logged once and the encoder is then left out of the figure).
    """
    if not need.counted or opens_session:
        return EncoderCount(need, key)
    try:
        report = plan_pair(manager, pipeline, encoder, shape, device, steps, pair, encodes=need.encodes, pickers=False)
    except Exception:  # noqa: BLE001 - the record must never break the run it measures (module notes)
        _ONCE.warning(f"encoder-count:{owner}", "memory record (%s): the encoder's forecast could not be planned; it is left out of the record", owner, exc_info=True)
        return EncoderCount(need, key)
    selected = report.encoder.selected if report.encoder is not None else None
    # The forecast the profiles answer shows for it (`paired` `_shown_run`): a plan's full one, a refusal's closest attempt.
    forecast = selected.full_forecast if isinstance(selected, Planned) else (selected.forecast if selected is not None else None)
    return EncoderCount(need, key, forecast)


# --------------------------------------------------------------------- the record's boundary
class RecordScope:
    """The boundary of one request's memory record: open it where the COMPLETE answer is built (a context manager).

    `sink` (`None` = no record asked); `canceled`: the exception types that mean
    the user canceled. A service attaches the run's recorder (`attach`) once
    the run is admitted; the scope's exit finishes it with the exception that
    left the scope (`None` = the answer exists), so an answer that fails after
    the run is a `failed` record. Exactly one recorder per scope; a scope with
    none (a refusal before or at the admission) emits nothing. Never raises.
    """

    def __init__(self, sink: MemoryReportSink | None, *, canceled: tuple[type[BaseException], ...] = ()) -> None:
        self.sink = sink
        self._canceled = canceled
        self._recorder: RunRecorder | None = None

    def attach(self, recorder: RunRecorder) -> bool:
        """Make `recorder` the scope's one record; `False` (logged) when one is attached already."""
        if self._recorder is not None:
            log.warning("memory record: a second run in one request scope is not recorded (%s)", recorder.owner)
            return False
        self._recorder = recorder
        return True

    def close(self, error: BaseException | None) -> dict[str, Any] | None:
        """Finish the attached recorder with the terminal `error` (`None` = success); returns its record. Idempotent through the recorder."""
        if self._recorder is None:
            return None
        return self._recorder.finish(error=error, canceled=error is not None and isinstance(error, self._canceled))

    def __enter__(self) -> RecordScope:
        return self

    def __exit__(self, exc_type: type[BaseException] | None, exc: BaseException | None, tb: TracebackType | None) -> None:
        self.close(exc)


# --------------------------------------------------------------------- peak counters
class PeakRegistry:
    """The process-wide owner of the per-device torch peak counters (`reset_peak_memory_stats` is process-wide).

    `enter(device)` -> `(may_reset, epoch)`: a reset is allowed only when no
    other recorder is active on the device; `leave(device, epoch)` -> whether
    the recorder overlapped another one (active at its start, or begun after
    it). Thread-safe.
    """

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._active: dict[str, int] = {}
        self._epoch: dict[str, int] = {}

    def enter(self, device: str) -> tuple[bool, int, bool]:
        """Register a recorder on `device`: `(may_reset, epoch, overlapped_at_start)`."""
        with self._lock:
            busy = self._active.get(device, 0) > 0
            self._active[device] = self._active.get(device, 0) + 1
            self._epoch[device] = self._epoch.get(device, 0) + 1
            return not busy, self._epoch[device], busy

    def leave(self, device: str, epoch: int) -> bool:
        """Unregister a recorder entered at `epoch`; whether another one began on `device` since."""
        with self._lock:
            self._active[device] = max(0, self._active.get(device, 0) - 1)
            return self._epoch.get(device, 0) != epoch


#: The backend process's registry (tests pass their own).
PROCESS_PEAKS = PeakRegistry()


# --------------------------------------------------------------------- sampler
@dataclass(frozen=True)
class SamplerPeaks:
    """What `MemorySampler` saw (bytes; `None` = never read): the first and last host readings, the host peak, the device's first reading and peak, and the reading count."""

    host_rss_before: int | None
    host_rss_peak: int | None
    host_rss_end: int | None
    device_used_before: int | None
    device_used_peak: int | None
    samples: int


def _max(current: int | None, value: int | None) -> int | None:
    if value is None:
        return current
    return value if current is None else max(current, value)


class MemorySampler:
    """One daemon thread sampling `host_rss()` and `device_used()` (each `None` = unknown) and calling `watch()` every `interval_s` between `start` and `stop`.

    `start` and `stop` take one reading each on the caller's thread, so a run
    shorter than one period is still bounded by both ends. A reader or a
    `watch` that raises is read as unknown (logged once per process). Not
    restartable.
    """

    def __init__(self, host_rss: Callable[[], int | None], device_used: Callable[[], int | None] | None, *, interval_s: float = SAMPLE_INTERVAL_S, watch: Callable[[], None] | None = None) -> None:
        self._host_rss = host_rss
        self._device_used = device_used
        self._watch = watch
        self._interval_s = interval_s
        self._stop = threading.Event()
        self._lock = threading.Lock()
        self._thread: threading.Thread | None = None
        self._host_before: int | None = None
        self._host_peak: int | None = None
        self._host_last: int | None = None
        self._device_before: int | None = None
        self._device_peak: int | None = None
        self._samples = 0

    def _read(self, reader: Callable[[], int | None] | None, what: str) -> int | None:
        if reader is None:
            return None
        try:
            value = reader()
        except Exception:  # noqa: BLE001 - a measurement never breaks a run (module notes)
            _ONCE.warning(f"sampler:{what}", "memory record: the %s reading failed; it reads as unknown", what, exc_info=True)
            return None
        return int(value) if value is not None else None

    def _sample(self) -> tuple[int | None, int | None]:
        host = self._read(self._host_rss, "host RSS")
        device = self._read(self._device_used, "device used")
        if self._watch is not None:
            try:
                self._watch()
            except Exception:  # noqa: BLE001 - a measurement never breaks a run (module notes)
                _ONCE.warning("sampler:watch", "memory record: the ledger watch failed", exc_info=True)
        with self._lock:
            self._samples += 1
            self._host_peak = _max(self._host_peak, host)
            self._device_peak = _max(self._device_peak, device)
            if host is not None:
                self._host_last = host
        return host, device

    def _loop(self) -> None:
        while not self._stop.wait(self._interval_s):
            self._sample()

    def start(self) -> None:
        """Take the first reading and start the sampling thread."""
        host, device = self._sample()
        self._host_before, self._device_before = host, device
        self._thread = threading.Thread(target=self._loop, name="memory-report-sampler", daemon=True)
        self._thread.start()

    def stop(self) -> SamplerPeaks:
        """Stop the thread, take the last reading and answer the peaks."""
        self._stop.set()
        if self._thread is not None:
            self._thread.join(_SAMPLER_JOIN_S)
        self._sample()
        with self._lock:
            return SamplerPeaks(self._host_before, self._host_peak, self._host_last, self._device_before, self._device_peak, self._samples)


# --------------------------------------------------------------------- recorder
@dataclass(frozen=True)
class _Admitted:
    """One session as it was admitted: its full and guarded forecasts, steps and relaxed flag."""

    session: Session
    full: Forecast
    guarded: Forecast
    steps: Steps
    relaxed: bool

    @classmethod
    def of(cls, session: Session) -> _Admitted:
        return cls(session, session.full_forecast, session.forecast, session.steps_effective, session.relaxed)


@dataclass
class _Watched:
    """What the ledger watch saw of the other holdings during the run (mutated under `RunRecorder._watch_lock`)."""

    start: OthersState | None = None
    device_moved: bool = False
    host_moved: bool = False
    in_use: set[str] = field(default_factory=set)


@dataclass(frozen=True)
class _Measured:
    """The readings `end_measure` took when the run's sessions finished."""

    peaks: SamplerPeaks
    torch_peak: int | None
    others_end: OthersState | None
    overlapped: bool


def _steps_dict(steps: Steps) -> dict[str, str]:
    return {"vram": steps.vram.value, "ram": steps.ram.value}


def _run_wire(forecast: RunForecast, steps: Steps) -> dict[str, Any]:
    """`RunForecast.to_wire()` plus the pipeline plan's steps (`vram`, `ram`), as the profiles answer's `run`."""
    return {**forecast.to_wire(), **_steps_dict(steps)}


def _torch_info() -> dict[str, Any]:
    """The record's `torch` object (`torch_flavour.torch_health_payload`; `unknown` when torch is absent or a fact failed)."""
    from .. import torch_flavour

    payload = torch_flavour.torch_health_payload()
    if payload is None:
        return {"flavour": "unknown", "version": "unknown", "hip_version": None, "cuda_version": None}
    return {"flavour": str(payload["flavour"]), "version": str(payload["version"]), "hip_version": payload.get("hip_version"), "cuda_version": payload.get("cuda_version")}


class RunRecorder:
    """The builder of one run's memory record (module notes); drive it from the run's thread.

    `manager`: the run's large-model manager (ledger, probes, tables);
    `sink`: where the record goes; `owner`: the model's display name; `model`:
    the pipeline's registered model name; `device`: the run device; `pair`:
    the model's two-handle binding (`run_forecast`); `request`: the request
    facts; `encoder`: what the forecast counts of the encoder (`encoder_count`;
    `None` = counted exactly when an encoder session is opened). `stats`
    (default `TorchDeviceStats` on a GPU run device, none on a host run device),
    `peaks`, `counter`, `interval_s` and `clock` are test seams.
    """

    def __init__(self, manager: LargeModelManager, sink: MemoryReportSink, *, owner: str, model: str, device: str, pair: PairPhases, request: RequestFacts, encoder: EncoderCount | None = None, stats: DeviceStats | None = None, peaks: PeakRegistry = PROCESS_PEAKS, counter: RunCounter = PROCESS_RUNS, interval_s: float = SAMPLE_INTERVAL_S, clock: Callable[[], float] = time.time) -> None:
        self.owner = owner
        self._manager = manager
        self._sink = sink
        self._model = model
        self._device = device
        self._pair = pair
        self._request = request
        self._count = encoder
        self._host_device = manager.is_host_device(device)
        self._stats: DeviceStats | None = None if self._host_device else (stats if stats is not None else TorchDeviceStats())
        self._peaks = peaks
        self._counter = counter
        self._interval_s = interval_s
        self._clock = clock
        self._begun = False
        self._finished = False
        self._notes: dict[str, list[str]] = {DEVICE_AXIS: [], HOST_AXIS: []}
        # Set by `begin` (read only once `_begun` is true).
        self._pipeline: _Admitted | None = None
        self._encoder: _Admitted | None = None
        self._admission_degrade: str | None = None
        self._undeclared: str | None = None
        self._own_keys: set[str] = set()
        self._run_id, self._first = 0, False
        self._device_total: int | None = None
        self._torch_before: int | None = None
        self._peak_reset = False
        self._peak_epoch: int | None = None
        self._overlapped_at_start = False
        self._sampler: MemorySampler | None = None
        self._watch_lock = threading.Lock()
        self._watched = _Watched()
        self._measured: _Measured | None = None

    # ---- readings ----
    def _measure(self, axes: tuple[str, ...], what: str, read: Callable[[], Any]) -> Any:
        """`read()`, or `None` with a note on every axis of `axes` when it raises (logged once per process and reading)."""
        try:
            return read()
        except Exception as exc:  # noqa: BLE001 - a measurement never breaks a run (module notes)
            _ONCE.warning(f"reading:{what}", "memory record (%s): %s not readable (%s: %s); recorded as null", self.owner, what, type(exc).__name__, exc)
            for axis in axes:
                self._notes[axis].append(f"{what} not readable ({type(exc).__name__})")
            return None

    def _host_rss(self) -> int | None:
        rss = int(self._manager.host_probe().rss_private)
        return rss if rss > 0 else None

    def _device_used(self) -> int | None:
        budget = self._manager.device_probe(self._device)
        return int(budget.used) if budget.total > 0 else None

    def _others(self) -> OthersState:
        return self._manager.others_state(self._device, exclude=self._own_keys)

    def _watch(self) -> None:
        """The sampler's ledger watch: any move of another holding, or another lease in use, between the start and now."""
        state = self._others()
        with self._watch_lock:
            start = self._watched.start
            if start is None:
                return
            self._watched.device_moved |= state.device_fingerprint != start.device_fingerprint
            self._watched.host_moved |= state.host_fingerprint != start.host_fingerprint
            self._watched.in_use.update(state.in_use)

    # ---- the run ----
    def begin(self, pipeline: Session, encoder: Session | None, *, admission_degrade: str | None = None) -> None:
        """Start the record of a run whose sessions were just admitted (before the load scope).

        `encoder`: the encoder session admitted with the pipeline (`None` when
        it opens later or never); `admission_degrade`: the failure kind when the
        model lowered the request to be admitted. Never raises: a failure here
        logs and the run gets no record.
        """
        try:
            self._pipeline = _Admitted.of(pipeline)
            self._encoder = _Admitted.of(encoder) if encoder is not None else None
            self._admission_degrade = admission_degrade
            declared = self._count.key if self._count is not None and self._count.need.counted else None
            self._own_keys = {pipeline.key, *([encoder.key] if encoder is not None else []), *([declared] if declared else [])}
            self._run_id, self._first = self._counter.next()
            start = self._measure((DEVICE_AXIS, HOST_AXIS), "ledger of other holdings", self._others)
            with self._watch_lock:
                self._watched.start = start
                if start is not None:
                    self._watched.in_use.update(start.in_use)
            if self._stats is not None:
                stats = self._stats
                may_reset, self._peak_epoch, self._overlapped_at_start = self._peaks.enter(self._device)

                def reset_peak() -> bool:
                    if may_reset:
                        stats.reset_peak(self._device)
                    return True

                budget = self._measure((), "device budget", lambda: self._manager.device_probe(self._device))
                self._device_total = int(budget.total) if budget is not None and budget.total > 0 else None
                self._torch_before = self._measure((), "torch reserved bytes", lambda: stats.reserved(self._device))
                self._peak_reset = self._measure((DEVICE_AXIS,), "torch peak reset", reset_peak) is True
            self._sampler = MemorySampler(self._host_rss, None if self._host_device else self._device_used, interval_s=self._interval_s, watch=self._watch)
            self._sampler.start()
            self._begun = True
        except Exception:  # noqa: BLE001 - the record must never break the run it measures (module notes)
            log.exception("memory record (%s): could not start; this run has no record", self.owner)
            self._release_peak()

    def _release_peak(self) -> bool:
        """Leave the peak registry (once); whether another recorder overlapped this one on the device."""
        if self._peak_epoch is None:
            return False
        epoch, self._peak_epoch = self._peak_epoch, None
        return self._peaks.leave(self._device, epoch) or self._overlapped_at_start

    def note_encoder(self, encoder: Session) -> None:
        """Record the encoder session the run opened after `begin` (FLUX.2: the pipeline loads first); call it right after its admission. Never raises."""
        if not self._begun or self._measured is not None or self._encoder is not None:
            return
        try:
            self._encoder = _Admitted.of(encoder)
        except Exception:  # noqa: BLE001 - the record must never break the run it measures (module notes)
            log.exception("memory record (%s): the encoder session could not be read; this run has no record", self.owner)
            self._begun = False
            if self._sampler is not None:
                self._sampler.stop()
            self._release_peak()
            return
        if encoder.key not in self._own_keys:
            # Its idle bytes were counted as "other" at the start: the
            # ledger comparison cannot be trusted any more.
            self._undeclared = encoder.key

    def end_measure(self) -> None:
        """Take the end readings once the run's sessions finished (sampler stop, torch peak, other holdings, the peak registry). Idempotent; never raises."""
        if not self._begun or self._measured is not None:
            return
        try:
            if self._sampler is None:
                raise RuntimeError("the sampler was never started")
            peaks = self._sampler.stop()
            torch_peak = None
            if self._stats is not None and self._peak_reset:
                stats = self._stats
                torch_peak = self._measure((DEVICE_AXIS,), "torch peak reserved bytes", lambda: stats.peak_reserved(self._device))
            if self._encoder is not None:
                self._own_keys.add(self._encoder.session.key)
            others_end = self._measure((DEVICE_AXIS, HOST_AXIS), "ledger of other holdings", self._others)
            if others_end is not None:
                self._watch_end(others_end)
            self._measured = _Measured(peaks, torch_peak, others_end, self._release_peak())
        except Exception:  # noqa: BLE001 - the record must never break the run it measures (module notes)
            log.exception("memory record (%s): the end readings failed; this run has no record", self.owner)
            self._release_peak()
            self._begun = False

    def _watch_end(self, state: OthersState) -> None:
        with self._watch_lock:
            start = self._watched.start
            if start is None:
                return
            self._watched.device_moved |= state.device_fingerprint != start.device_fingerprint
            self._watched.host_moved |= state.host_fingerprint != start.host_fingerprint
            self._watched.in_use.update(state.in_use)

    def finish(self, *, error: BaseException | None, canceled: bool) -> dict[str, Any] | None:
        """End the record with the request's TERMINAL outcome: build it (verdict included) and hand it to the sink; returns it (`None` without `begin` or when it could not be built).

        Called by the `RecordScope` once the complete answer exists (`error`
        `None`) or the request failed (`canceled`: it is the user's cancel);
        takes the end readings first when `end_measure` was not called.
        Idempotent; never raises (a sink failure is logged once).
        """
        if not self._begun or self._finished:
            return None
        self._finished = True
        self.end_measure()
        measured = self._measured
        if measured is None:
            return None
        try:
            record = self._build(error, canceled, measured)
        except Exception:  # noqa: BLE001 - the record must never break the run it measures (module notes)
            log.exception("memory record (%s): could not be built; this run has no record", self.owner)
            return None
        verdict = record["verdict"]
        log.info("memory record %s #%d (%s): device %s, host %s", self.owner, record["run_id"], record["outcome"], verdict["device"]["status"], verdict["host"]["status"])
        try:
            self._sink.emit(record)
        except Exception:  # noqa: BLE001 - a broken sink never changes the run's outcome (module notes)
            _ONCE.warning(f"sink:{self._sink.method}", "memory record (%s): the sink of %s failed; the record is dropped", self.owner, self._sink.method, exc_info=True)
        return record

    # ---- building ----
    def _failure(self, error: BaseException | None, canceled: bool) -> tuple[RunFailure, Session, int] | None:
        """`(failure, the session it hit, retries)` of a memory failure that ended the run; `None` otherwise."""
        if error is None or canceled:
            return None
        pipeline = self._admitted_pipeline().session
        encoder = self._encoder.session if self._encoder is not None else None
        if isinstance(error, LargeModelRunFailed):
            session = encoder if encoder is not None and error.model == encoder.model else pipeline
            return error.failure, session, int(error.retries)
        failure = classify_failure(error, step="finish")
        if failure is None:
            return None
        return failure, pipeline, pipeline.retries

    def _admitted_pipeline(self) -> _Admitted:
        """The pipeline as admitted (`begin` set it; called only after `_begun`)."""
        if self._pipeline is None:
            raise RuntimeError("memory record: no pipeline session (begin was not called)")
        return self._pipeline

    def _sessions(self) -> list[_Admitted]:
        return [self._admitted_pipeline(), *([self._encoder] if self._encoder is not None else [])]

    def _degrade(self) -> dict[str, Any]:
        """The record's `degrade` object over both sessions (pipeline first)."""
        rungs: list[dict[str, Any]] = []
        hints: list[str] = []
        for admitted in self._sessions():
            before = admitted.steps
            for rung in admitted.session.history:
                after = rung.planned.plan.steps if rung.planned is not None else None
                rungs.append({"kind": rung.kind.value, "step": _steps_dict(before), "failure_kind": rung.failure.kind.value, "deficit_bytes": int(rung.failure.deficit_bytes), "steps_after": _steps_dict(after) if after is not None else None})
                before = after if after is not None else before
            hints.extend(hint for hint in admitted.session.hints if hint not in hints)
        pipeline = self._admitted_pipeline().session
        encoder = self._encoder.session if self._encoder is not None else None
        reason = pipeline.degrade_reason if pipeline.degrade_reason is not None else (encoder.degrade_reason if encoder is not None else None)
        return {
            "degraded": self._degraded(),
            "reason": reason if reason is not None else self._admission_degrade,
            "retries": sum(admitted.session.retries for admitted in self._sessions()),
            "admission_degrade": self._admission_degrade,
            "rungs": rungs,
            "floor_recorded": any(admitted.session.floor_recorded for admitted in self._sessions()),
            "hints": hints,
        }

    def _degraded(self) -> bool:
        return any(admitted.session.degraded for admitted in self._sessions()) or self._admission_degrade is not None

    def _device_info(self) -> dict[str, Any]:
        if self._stats is None:
            return {"name": "host", "label": self._device, "gcn_arch": None, "capability": None, "total_bytes": None, "host_device": True}
        stats = self._stats
        facts = self._measure((), "device facts", lambda: stats.facts(self._device))
        return {
            "name": (facts.name if facts is not None else None) or self._device,
            "label": self._device,
            "gcn_arch": facts.gcn_arch if facts is not None else None,
            "capability": facts.capability if facts is not None else None,
            "total_bytes": self._device_total,
            "host_device": False,
        }

    def _tables(self) -> dict[str, Any]:
        tables = self._measure((), "cost tables", lambda: self._manager.cost_tables(self._device))
        if tables is None:
            return {"device_class": "unknown", "calibrated": False, "source": "unknown"}
        return {"device_class": tables.device_class, "calibrated": bool(tables.calibrated), "source": tables.source}

    def _counted_encoder(self) -> tuple[Forecast | None, Forecast | None, bool]:
        """`(full, guarded, encodes)` of the encoder as the forecast counts it (module notes): an opened session's admitted forecasts, else the panel's pre-computed one."""
        count = self._count
        if self._encoder is not None:
            # An opened encoder session encodes (it is opened for nothing else).
            return self._encoder.full, self._encoder.guarded, True
        if count is None or not count.need.counted or count.forecast is None:
            return None, None, False
        return count.forecast, count.forecast, count.need.encodes

    def _build(self, error: BaseException | None, canceled: bool, measured: _Measured) -> dict[str, Any]:
        pipeline = self._admitted_pipeline()
        encoder = self._encoder
        encoder_full, encoder_guarded, encodes = self._counted_encoder()
        admitted = run_forecast(pipeline.full, encoder_full, self._pair, encodes=encodes)
        guarded = run_forecast(pipeline.guarded, encoder_guarded, self._pair, encodes=encodes)
        final_encoder = encoder.session.full_forecast if encoder is not None else encoder_full
        final = self._measure((), "final forecast", lambda: run_forecast(pipeline.session.full_forecast, final_encoder, self._pair, encodes=encodes))
        relaxed = pipeline.relaxed or (encoder is not None and encoder.relaxed)

        peaks = measured.peaks
        torch_peak = measured.torch_peak
        with self._watch_lock:
            start = self._watched.start
            device_moved = self._watched.device_moved
            host_moved = self._watched.host_moved
            concurrent = sorted(self._watched.in_use)
        others_end = measured.others_end
        ledger_known = start is not None and others_end is not None
        overhead = int(admitted.device_overhead)

        failure = self._failure(error, canceled)
        failed_axis = None
        failure_wire = None
        failure_note = None
        if failure is not None:
            run_failure, session, retries = failure
            failed_axis = DEVICE_AXIS if run_failure.kind.device_side and not self._host_device else HOST_AXIS
            steps = session.steps_effective
            failure_wire = {"kind": run_failure.kind.value, "step": _steps_dict(steps), "phase": run_failure.phase, "deficit_bytes": int(run_failure.deficit_bytes)}
            failure_note = f"{run_failure.kind.value} at {steps.vram.value}/{steps.ram.value} in {run_failure.phase or run_failure.step} after {retries} retries"

        def blocked(axis: str, moved: bool) -> str | None:
            if self._undeclared is not None:
                return f"the run opened an encoder handle it did not declare at its start ({self._undeclared})"
            if axis == DEVICE_AXIS and measured.overlapped:
                return "another large run overlapped this one on the device (one process-wide peak counter)"
            if concurrent:
                return f"other leases in use during the run: {', '.join(concurrent)}"
            if not ledger_known:
                return "the ledger of other holdings could not be read"
            if moved:
                return "other holdings changed during the run"
            if canceled:
                return "the run was canceled"
            if error is not None and failure is None:
                return "the run failed for a reason other than memory"
            if failed_axis is not None and failed_axis != axis:
                return f"memory failure on the {failed_axis} axis"
            return None

        others_device_start = start.device_bytes if start is not None else None
        others_host_start = start.host_bytes if start is not None else None
        others_device_end = others_end.device_bytes if others_end is not None else None
        others_host_end = others_end.host_bytes if others_end is not None else None

        device_actual = None
        if torch_peak is not None and others_device_start is not None:
            device_actual = torch_peak - others_device_start + overhead
            if device_actual < 0:
                self._notes[DEVICE_AXIS].append("other holdings exceed the torch peak (inconsistent ledger)")
                device_actual = None
        host_actual = None
        if peaks.host_rss_peak is not None and others_host_start is not None:
            host_actual = peaks.host_rss_peak - others_host_start
            if host_actual < 0:
                self._notes[HOST_AXIS].append("other holdings exceed the RSS peak (inconsistent ledger)")
                host_actual = None
        if peaks.host_rss_peak is None:
            self._notes[HOST_AXIS].append("host RSS not readable")

        degraded = self._degraded()
        device_verdict = judge_axis(AxisFacts(
            forecast=int(admitted.device_peak),
            actual=device_actual,
            flags=JudgeFlags(calibrated=bool(admitted.device_calibrated) and not relaxed, degraded=degraded),
            blocked=blocked(DEVICE_AXIS, device_moved),
            failure=failure_note if failed_axis == DEVICE_AXIS else None,
            unmeasured="; ".join(self._notes[DEVICE_AXIS]) or None,
            applicable=not self._host_device,
        ))
        host_verdict = judge_axis(AxisFacts(
            forecast=int(admitted.host_peak),
            actual=host_actual,
            flags=JudgeFlags(calibrated=bool(admitted.calibrated), first_run=self._first, degraded=degraded),
            blocked=blocked(HOST_AXIS, host_moved),
            failure=failure_note if failed_axis == HOST_AXIS else None,
            unmeasured="; ".join(self._notes[HOST_AXIS]) or None,
        ))
        request = self._request
        outcome = "canceled" if canceled else ("ok" if error is None else "failed")
        return {
            "schema": SCHEMA,
            "ts": float(self._clock()),
            "run_id": self._run_id,
            "first_run_in_process": self._first,
            "method": self._sink.method,
            "owner": self.owner,
            "model": self._model,
            "pipeline_key": pipeline.session.key,
            "encoder_key": encoder.session.key if encoder is not None else None,
            "outcome": outcome,
            "error": str(error) if error is not None else None,
            "failure": failure_wire,
            "device": self._device_info(),
            "torch": _torch_info(),
            "platform": platform.platform(),
            "tables": self._tables(),
            "request": {
                "width": request.width,
                "height": request.height,
                "references": [[w, h] for w, h in request.references],
                "prompt_tokens": request.prompt_tokens,
                "steps": request.steps,
                "weight_format": request.weight_format,
                "encoder_format": request.encoder_format,
                "encoder_on_cpu": request.encoder_on_cpu,
                "encoder_mode": request.encoder_mode,
                "lora": request.lora,
                "encoder_counted": bool(admitted.encoder_counted),
                "encodes": bool(admitted.encodes),
                "whole_region": self._sink.whole_region,
            },
            "steps": {
                "requested": _steps_dict(pipeline.session.steps_requested),
                "pipeline_admitted": _steps_dict(pipeline.steps),
                "pipeline_effective": _steps_dict(pipeline.session.steps_effective),
                "encoder_admitted": _steps_dict(encoder.steps) if encoder is not None else None,
                "encoder_effective": _steps_dict(encoder.session.steps_effective) if encoder is not None else None,
            },
            "forecast": {
                "admitted": _run_wire(admitted, pipeline.steps),
                "final": _run_wire(final, pipeline.session.steps_effective) if final is not None else None,
                "guarded_device_peak": int(guarded.device_peak),
                "relaxed": bool(relaxed),
            },
            "measured": {
                "device_torch_before": self._torch_before,
                "device_torch_peak": torch_peak,
                "device_used_before": peaks.device_used_before,
                "device_used_peak": peaks.device_used_peak,
                "others_device_start": None if self._host_device else others_device_start,
                "others_device_end": None if self._host_device else others_device_end,
                "device_overhead_assumed": overhead,
                "host_rss_before": peaks.host_rss_before,
                "host_rss_peak": peaks.host_rss_peak,
                "host_rss_end": peaks.host_rss_end,
                "others_host_start": others_host_start,
                "others_host_end": others_host_end,
                "samples": peaks.samples,
                "sample_interval_s": float(self._interval_s),
                "concurrent_keys": concurrent,
            },
            "degrade": self._degrade(),
            "verdict": {DEVICE_AXIS: device_verdict.to_wire(), HOST_AXIS: host_verdict.to_wire()},
        }
