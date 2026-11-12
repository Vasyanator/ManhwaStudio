"""
File: modules/ai_backend/runtime/large_models/paired.py

Purpose:
The two-handle memory rule of a model service that runs ONE operation over two
large-model handles: a PIPELINE handle (admitted first) and a TEXT-ENCODER
handle (admitted second, on what the pipeline's reservation left). It owns the
combined VRAM-axis ceiling of the pair, the encoder's device cap beside an
admitted pipeline, the reservation / host-baseline arithmetic, THE forecast of
one run of the pair (`run_forecast`: the only place two handles' forecasts are
combined; the UI shows it verbatim, the observer and the calibration tool read
it) and the `large_models.profiles` composition with its wire answer, whose
picker rows are each planned as the run of their cell. Model packages (FLUX.2 klein, FLUX.3 klein, Fibo 2.0 Edit, Qwen Image
2.1) name their phases through `PairPhases`; nothing here names a model family.

Main responsibilities:
- `PairPhases` - which pipeline phases bound the run's device peak, the
  pipeline phase whose device weights sit beside the encode (`rest`), and the
  encoder's phase (`encode`);
- `HandleRequest` - one handle of a request (registered model, options, weight
  format); `EncoderNeed` - what a request asks of the encoder handle
  (`counted`: the one rule of whether a forecast counts it);
- `run_forecast` -> `RunForecast` - the forecast of one run of both handles
  (device peak with a retained encoder, host peak with the baseline counted
  once, times, calibration flags; `to_wire`);
- the combined VRAM-axis rule (module notes): `encode_moment_device`,
  `combined_device_peak` (`run_forecast`'s device peak of an encoding run),
  `encoder_device_cap`, `step_share_ceiling` / `share_requested` (the
  pair's share of the card, only under an explicitly requested share step),
  `combined_ceilings`, `pair_ceilings` (THE chain building, shared with
  FLUX.2's offline forecast), `live_ceilings` (the ceilings over a live manager) and
  `encoder_cap_beside` (the cap of an admitted pipeline session);
- `host_baseline` / `reservation_of` / `with_host_baseline` - what one
  admission reserves and the baseline RSS inside a forecast's host peak;
- `plan_pair` -> `PairedReport` (`to_wire`: the `large_models.profiles` answer
  of a two-handle model, with its `run` object; `run`: the run's forecast over
  the admitted plans; `refused_on`: whether the run's admission is refused on
  a resource) with one `PairCell` per picker row (`PairCells`).

Notes:
- Combined VRAM-axis monotonicity (the two handles together): the planner
  keeps each handle monotone on its own, but the encoder is admitted on what
  the pipeline's RESERVATION leaves, and its MAX / PHASE templates fill that
  room. A lower step whose pipeline reserves less would hand the encoder more
  room, and the encode moment (the pipeline's `rest`-state weights + the
  encoder) would forecast more device memory than the higher step. So a run's
  encoder is admitted with a device ceiling (`acquire(...,
  device_cap_bytes=)`): the combined device peak of the nearest fitting HIGHER
  VRAM step at the same RAM step (each planned under its own ceiling, the chain
  `combined_ceilings`), minus this step's pipeline weights in the `rest` state
  (`encoder_device_cap`). Hence, for the same request and budgets, a lower VRAM
  step never forecasts more device bytes than a higher one for the two handles
  together. A host run device has no VRAM axis: no ceiling.
- «Не больше половины» (HALF) requested explicitly bounds the MODEL: the pair
  together plans on at most half of the usable card
  (`ProfilesReport.device_usable`), never each handle on its own half. The
  pipeline's own HALF plan already stays under it (the planner's share); the
  HALF ceiling of the chain is that share (`step_share_ceiling`, passed to
  `combined_ceilings` as `share_at` when `share_requested`), so the encoder
  beside a HALF pipeline is capped at
  the share minus the pipeline's `rest`-state weights: the encode moment fits
  the half. The ceiling is lost only where `encoder_cap_beside` gives none (a
  pipeline admitted at another RAM step than planned).
- The half is a USER limit: «Авто» that the planner resolves to HALF for the
  pipeline imposes no pair share on the encoder (the encoder is admitted for
  «Авто» too and may run on the card, even stay there between runs), so the
  default never refuses a run the step it resolves to would admit only
  because of the pair rule. Under an explicit HALF the encoder is admitted at
  HALF and keeps nothing on the card between runs. The chain's ceilings from
  higher steps subtract the resting weights only (a retained encoder under
  them is a known gap: `MODULE_README.md`). FLUX.2's offline
  `forecast_memory` builds the same chain through `pair_ceilings`.
- The ceilings are planned BEFORE the run's pipeline holds a reservation (the
  manager would claim it a second time); `live_ceilings` is read-only.
- Picker rows (`plan_pair`): the highlighted step is the pipeline's selection
  alone (what a run admits first), and every row is the run of its concrete
  cell: the pipeline planned for that cell, then the encoder beside its
  reservation under the run's ceiling. The row whose cell is the selection
  reuses the run's two plans, so its figure is `run`. No step re-plans the
  pipeline with the encoder's claim: the run never does.
- A retained encoder (its between-runs tier on the card: VRAM «Максимум»
  without «Энкодер на CPU») stays on the device beside every pipeline phase
  after its release, so `run_forecast` adds the encoder's idle-state device
  weights to each of them (0 when the encoder parks or drops). The encode
  moment is counted only when the run encodes.
- Everything here is read-only over the manager (`profiles` only): it never
  acquires, loads or reserves, and never takes a service lock.
"""

from __future__ import annotations

import logging
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from types import MappingProxyType
from typing import Any

from .forecast import Forecast, TimeForecast
from .manager import LargeModelManager, ProfilesReport, Session
from .planner import Planned, PlanRefusal, PlanResult
from .spec import RequestShape
from .tiers import IDLE_PHASE, VRAM_ORDER, RamStep, Steps, VramStep, template_for

log = logging.getLogger(__name__)


@dataclass(frozen=True)
class PairPhases:
    """The phase names the two-handle rule reads.

    `pipeline`: the pipeline phases whose device peaks bound the run (the encode
    moment aside); `rest`: the pipeline phase whose device weights sit on the
    card while the encoder runs (where a cold run encodes); `encode`: the
    encoder handle's phase.
    """

    pipeline: tuple[str, ...]
    rest: str
    encode: str


@dataclass(frozen=True)
class HandleRequest:
    """One handle of a request: the registered `model`, its spec `options` and the weight `format` to plan."""

    model: str
    options: Any
    format: str


@dataclass(frozen=True)
class EncoderNeed:
    """What a request asks of the text encoder handle.

    `encodes`: an encoder is installed and some text the run needs is missing
    from the prompt cache — the run will load the encoder and encode.
    `resident`: the encoder handle this request would use holds bytes in RAM or
    VRAM right now.
    """

    encodes: bool
    resident: bool

    @property
    def counted(self) -> bool:
        """Whether the forecast counts the encoder: left out ONLY when it is not resident AND the cache covers every text."""
        return self.encodes or self.resident


def encode_moment_device(pipeline: Forecast, encoder: Forecast | None, phases: PairPhases) -> int:
    """Device bytes while the encoder runs (`0` when nothing is encoded: `encoder=None` or no `phases.encode` phase).

    The pipeline's `phases.rest`-state device weights plus the encoder's
    `phases.encode` device peak (its own runtime overhead included). An encoder
    with nothing on the device (a CPU-pinned one: device peak `0`) adds the
    pipeline's `device_overhead` instead, so the moment still holds the
    device context exactly once.
    """
    if encoder is None or phases.encode not in encoder.phases:
        return 0
    encode = int(encoder.phases[phases.encode].device_peak)
    return int(pipeline.phases[phases.rest].device_weights) + (encode if encode > 0 else int(pipeline.device_overhead))


#: `RunForecast.peak_phase` when the encode moment bounds the run.
ENCODE_MOMENT = "encode"


@dataclass(frozen=True)
class RunForecast:
    """The forecast of one run of a two-handle model (`run_forecast`; bytes, seconds).

    `device_peak`: the run's device peak (`0` on a host run device);
    `host_peak`: absolute RSS with the baseline counted once; `host_baseline`:
    that baseline (the pipeline's, `host_baseline`); `peak_phase`: the pipeline
    phase bounding `device_peak`, or `ENCODE_MOMENT`; `device_overhead`: the
    device context constant inside `device_peak` (`0` on a host run device);
    `calibrated` / `device_calibrated`: both counted handles' flags; `time`:
    loads and totals of the two handles added (they run one after the other),
    the per-step time the pipeline's; `encoder_counted`: the encoder's forecast
    is inside the figures; `encodes`: the encode moment is.
    """

    device_peak: int
    host_peak: int
    host_baseline: int
    peak_phase: str
    device_overhead: int
    calibrated: bool
    device_calibrated: bool
    time: TimeForecast
    encoder_counted: bool
    encodes: bool

    def to_wire(self) -> dict[str, Any]:
        """The wire object (`large_models.profiles` `run`, PROTOCOL.md §5.10): keys as the fields, `time` as a forecast's `time`."""
        time_ = self.time
        return {
            "device_peak": self.device_peak,
            "host_peak": self.host_peak,
            "host_baseline": self.host_baseline,
            "peak_phase": self.peak_phase,
            "device_overhead": self.device_overhead,
            "calibrated": self.calibrated,
            "device_calibrated": self.device_calibrated,
            "time": {"load_cold_s": time_.load_cold_s, "load_warm_s": time_.load_warm_s, "per_step_s": time_.per_step_s, "total_s": time_.total_s},
            "encoder_counted": self.encoder_counted,
            "encodes": self.encodes,
        }


def run_forecast(pipeline: Forecast, encoder: Forecast | None, phases: PairPhases, *, encodes: bool) -> RunForecast:
    """THE forecast of one run of both handles: the one place two handles' forecasts are combined.

    `encoder=None`: the encoder is not counted (`EncoderNeed.counted` false).
    Device: the maximum of every `phases.pipeline` phase's device peak plus the
    encoder's idle-state device weights (a retained encoder stays on the card
    beside them, module notes; 0 without an encoder or when it parks / drops)
    and, when `encodes`, the encode moment (`encode_moment_device`). Host: the
    pipeline's host peak plus the encoder's growth above its baseline RSS (the
    baseline counted once; an upper bound, the two peaks need not coincide).

    # Raises
    `ValueError` when `encodes` but there is no encoder forecast or it has no
    `phases.encode` phase (a caller bug: an encode the figure cannot see).
    """
    if encodes and (encoder is None or phases.encode not in encoder.phases):
        raise ValueError(f"run_forecast: an encoding run needs an encoder forecast with the {phases.encode!r} phase")
    retained = int(encoder.phases[IDLE_PHASE].device_weights) if encoder is not None else 0
    peak_phase = phases.pipeline[0]
    device_peak = -1
    for name in phases.pipeline:
        peak = int(pipeline.phases[name].device_peak) + retained
        if peak > device_peak:
            device_peak, peak_phase = peak, name
    if encodes:
        moment = encode_moment_device(pipeline, encoder, phases)
        if moment > device_peak:
            device_peak, peak_phase = moment, ENCODE_MOMENT
    host_peak = int(pipeline.host_peak)
    time_ = pipeline.time
    calibrated, device_calibrated = pipeline.calibrated, pipeline.device_calibrated
    overhead = int(pipeline.device_overhead)
    if encoder is not None:
        host_peak += max(0, int(encoder.host_peak) - host_baseline(encoder))
        other = encoder.time
        time_ = TimeForecast(load_cold_s=time_.load_cold_s + other.load_cold_s, load_warm_s=time_.load_warm_s + other.load_warm_s, per_step_s=time_.per_step_s, total_s=time_.total_s + other.total_s)
        calibrated = calibrated and encoder.calibrated
        device_calibrated = device_calibrated and encoder.device_calibrated
        # One device context per process: a CPU-pinned encoder reports 0, an
        # encoder on the card the same table constant as the pipeline.
        overhead = max(overhead, int(encoder.device_overhead))
    return RunForecast(
        device_peak=device_peak,
        host_peak=host_peak,
        host_baseline=host_baseline(pipeline),
        peak_phase=peak_phase,
        device_overhead=overhead,
        calibrated=bool(calibrated),
        device_calibrated=bool(device_calibrated),
        time=time_,
        encoder_counted=encoder is not None,
        encodes=encodes,
    )


def combined_device_peak(pipeline: Forecast, encoder: Forecast | None, phases: PairPhases) -> int:
    """The device peak of one run of both handles (bytes): `run_forecast`'s, encoding exactly when `encoder` is given.

    The ceiling chain's figure (`combined_ceilings`): a VRAM-axis rule that
    always assumes the run encodes. `encoder=None` = nothing is encoded.

    # Raises
    `ValueError` for an encoder forecast without the `phases.encode` phase.
    """
    return run_forecast(pipeline, encoder, phases, encodes=encoder is not None).device_peak


def encoder_device_cap(ceiling: int | None, pipeline: Forecast, phases: PairPhases) -> int | None:
    """The encoder's device ceiling beside `pipeline`'s plan (bytes; `None` = none): `ceiling` minus the pipeline's `phases.rest`-state device weights, at least 0."""
    if ceiling is None:
        return None
    return max(0, ceiling - int(pipeline.phases[phases.rest].device_weights))


def share_requested(requested: Steps) -> bool:
    """Whether the pair's share of the card applies to a run requested at `requested`.

    Only a VRAM step with a share chosen EXPLICITLY («Не больше половины» is a
    user limit): «Авто» that the planner resolves to such a step imposes no
    share on the pair (the pipeline keeps the planner's own share). An
    explicit share step also admits the encoder at that step, which keeps
    nothing on the card between runs (tiers table), so no retained encoder
    sits beside the pipeline.
    """
    if requested.vram is VramStep.AUTO:
        return False
    return template_for(Steps(requested.vram, RamStep.KEEP)).device_share is not None


def step_share_ceiling(usable: int | None, steps: Steps) -> int | None:
    """The pair's device ceiling set by the share of the card the concrete step pair `steps` may plan on (bytes; `None` = no share).

    «Не больше половины» (`ProfileTemplate.device_share`) bounds the MODEL, so
    the two handles of a pair TOGETHER stay under `usable * share`, the same
    figure the planner gives one handle (`int(device_usable * share)`).
    `usable`: `ProfilesReport.device_usable` (`None` = unknown, no ceiling).
    """
    share = template_for(steps).device_share
    if usable is None or share is None:
        return None
    return int(usable * share)


def _lower(first: int | None, second: int | None) -> int | None:
    """The tighter of two ceilings (`None` = none)."""
    if first is None:
        return second
    if second is None:
        return first
    return min(first, second)


def combined_ceilings(ram: RamStep, combined_at: Callable[[Steps, int | None], int | None], *, until: VramStep, share_at: Callable[[Steps], int | None] | None = None) -> dict[VramStep, int | None]:
    """The combined ceiling of every concrete VRAM step from MAX down to `until` at the RAM step `ram` (module notes).

    A step's ceiling is the tighter of the combined device peak of the nearest
    FITTING higher step (`None` for MAX, or when no higher step fits) and the
    pair's share ceiling of the cell, `share_at(cell)` (`None` = none; without
    `share_at` no share applies: the pair's «Не больше половины», module
    notes, `step_share_ceiling`, `share_requested`).
    `combined_at(cell, ceiling)` plans `cell` with the encoder capped by
    `encoder_device_cap(ceiling, <its pipeline plan>)` and returns
    `combined_device_peak` (`None` = the cell does not fit); it is called only
    for the steps ABOVE `until`. The chain is monotone by construction: every
    planned cell stays under its ceiling.
    """
    ceilings: dict[VramStep, int | None] = {}
    above: int | None = None
    for vram in VRAM_ORDER:
        ceiling = _lower(above, share_at(Steps(vram, ram)) if share_at is not None else None)
        ceilings[vram] = ceiling
        if vram is until:
            break
        peak = combined_at(Steps(vram, ram), ceiling)
        if peak is not None:
            above = peak
    return ceilings


def pair_ceilings(ram: RamStep, *, until: VramStep, phases: PairPhases, usable: int | None, requested: Steps, pipeline_at: Callable[[Steps], Forecast | None], encoder_at: Callable[[Steps, int | None], Forecast | None]) -> dict[VramStep, int | None]:
    """THE combined ceilings of a pair at the RAM step `ram`, down to `until`: `combined_ceilings` with its cells planned through the caller's planner and the pair's share (module notes).

    The one chain building of the live manager (`live_ceilings`) and of an
    offline forecast (FLUX.2 `forecast_memory`): only how a handle is planned
    differs. `pipeline_at(cell)`: the pipeline's FULL forecast at the concrete
    `cell` (`None` = it does not plan there); `encoder_at(cell, cap)`: the
    encoder's full forecast beside that cell's pipeline reservation with the
    device cap `cap` (`None` = refused). `usable`: the card's usable size the
    share is taken of (`ProfilesReport.device_usable`; `None` = no share);
    `requested`: the run's requested steps (the share applies only when
    `share_requested`).
    Each cell's pipeline is planned at most once.
    """
    pipelines: dict[Steps, Forecast | None] = {}

    def pipeline_of(cell: Steps) -> Forecast | None:
        if cell not in pipelines:
            pipelines[cell] = pipeline_at(cell)
        return pipelines[cell]

    def combined_at(cell: Steps, ceiling: int | None) -> int | None:
        pipeline = pipeline_of(cell)
        if pipeline is None:
            return None
        encoder = encoder_at(cell, encoder_device_cap(ceiling, pipeline, phases))
        return combined_device_peak(pipeline, encoder, phases) if encoder is not None else None

    share = share_requested(requested)

    def share_at(cell: Steps) -> int | None:
        return step_share_ceiling(usable, cell) if share else None

    return combined_ceilings(ram, combined_at, until=until, share_at=share_at)


def host_baseline(forecast: Forecast) -> int:
    """The backend's baseline RSS a forecast's host peaks include, read back from its idle state (`host_peak` = baseline + host weights there).

    The manager's baseline takes EVERY large-pool holding out
    (`Budgets.baseline_rss`), so the pipeline's and the encoder's forecasts of
    one request carry the same figure (up to the RSS moving between the two
    probes) and neither contains the other handle's resident bytes.
    """
    idle = forecast.phases[IDLE_PHASE]
    return max(0, int(idle.host_peak) - int(idle.host_weights))


def reservation_of(admitted: Forecast) -> tuple[int, int]:
    """`(device bytes, host growth)` a plan's admission reserves: its device peak, and its host peak above the baseline RSS (`host_baseline`, the figure the manager subtracts)."""
    return int(admitted.device_peak), max(0, int(admitted.host_peak) - host_baseline(admitted))


def _shown_forecast(result: PlanResult) -> Forecast | None:
    """The forecast a report shows for `result`: a plan's full one, a refusal's closest attempt (`None` when it has none)."""
    return result.full_forecast if isinstance(result, Planned) else result.forecast


def with_host_baseline(selected: dict[str, Any], result: PlanResult) -> dict[str, Any]:
    """`selected` (a report's wire `selected`) with `forecast.host_baseline` added: the baseline RSS inside its `host_peak`.

    Additive (protocol 21): the client sums the pipeline's and the encoder's
    host peaks, and each one already includes the backend process once; it
    subtracts one baseline. The baseline holds no large-pool bytes, so a
    resident encoder is counted once, by its own forecast. `result` is the `PlanResult` `selected` was
    serialized from (its shown forecast: a plan's full one, a refusal's
    closest attempt). A `selected` without a forecast is returned unchanged.
    """
    forecast = _shown_forecast(result)
    if forecast is None or selected.get("forecast") is None:
        return selected
    return {**selected, "forecast": {**selected["forecast"], "host_baseline": host_baseline(forecast)}}


#: Plans the encoder handle at `steps` with `(device, host)` bytes claimed and a device cap (`None` = none): a `LargeModelManager.profiles` call.
EncoderPlanner = Callable[[Steps, tuple[int, int], int | None], ProfilesReport]


def _encoder_planner(manager: LargeModelManager, encoder: HandleRequest, shape: RequestShape, device: str) -> EncoderPlanner:
    """The `EncoderPlanner` of `encoder` over `manager`, memoized per `(steps, claim, cap)` (one planning call answers every cell that asks the same)."""
    memo: dict[tuple[Steps, tuple[int, int], int | None], ProfilesReport] = {}

    def plan_encoder(steps: Steps, claim: tuple[int, int], cap: int | None) -> ProfilesReport:
        key = (steps, claim, cap)
        if key not in memo:
            memo[key] = manager.profiles(encoder.model, encoder.options, shape, device=device, format=encoder.format, steps=steps, claimed_device_bytes=claim[0], claimed_host_bytes=claim[1], device_cap_bytes=cap)
        return memo[key]

    return plan_encoder


def _ceilings_of(alone: ProfilesReport, plan_encoder: EncoderPlanner, phases: PairPhases, *, until: VramStep) -> tuple[RamStep, dict[VramStep, int | None]] | None:
    """`live_ceilings` over an `EncoderPlanner` (the one implementation; module notes)."""
    if not alone.vram_applicable or not isinstance(alone.selected, Planned):
        return None
    ram = alone.selected.plan.steps.ram

    def pipeline_at(cell: Steps) -> Forecast | None:
        row = alone.vram_rows.get(cell.vram)
        return row.full_forecast if isinstance(row, Planned) else None

    def encoder_at(cell: Steps, cap: int | None) -> Forecast | None:
        row = alone.vram_rows.get(cell.vram)
        if not isinstance(row, Planned):
            # Unreachable: `pair_ceilings` asks only beside a cell `pipeline_at` planned.
            return None
        beside = plan_encoder(cell, reservation_of(row.forecast), cap)
        return beside.selected.full_forecast if isinstance(beside.selected, Planned) else None

    # The run admits its encoder for the pipeline's requested steps (both handles take the request).
    return ram, pair_ceilings(ram, until=until, phases=phases, usable=alone.device_usable, requested=alone.steps_requested, pipeline_at=pipeline_at, encoder_at=encoder_at)


def live_ceilings(manager: LargeModelManager, alone: ProfilesReport, encoder: HandleRequest, shape: RequestShape, device: str, phases: PairPhases, *, until: VramStep) -> tuple[RamStep, dict[VramStep, int | None]] | None:
    """`(RAM step, combined_ceilings)` of the pipeline report `alone`'s VRAM column, with `manager`'s live budgets; `None` when there is no VRAM axis to keep monotone.

    Each higher cell is the pipeline's grid row (`alone.vram_rows`) and the
    `encoder` admitted beside its reservation under that cell's own ceiling,
    exactly as a run of that cell would admit it; a step with a share of the
    card (HALF) is also capped at that share of `alone.device_usable` for the
    pair together (module notes). Call it BEFORE the run's pipeline holds a
    reservation (the manager would claim it a second time). Read-only.
    """
    return _ceilings_of(alone, _encoder_planner(manager, encoder, shape, device), phases, until=until)


def encoder_cap_beside(ceilings: tuple[RamStep, dict[VramStep, int | None]] | None, pipeline: Session, phases: PairPhases, *, owner: str) -> int | None:
    """The encoder's device ceiling beside the admitted `pipeline` session (`encoder_device_cap`); `None` without ceilings.

    The ceilings were computed for the RAM step the pre-admission plan chose
    (`live_ceilings`); a session admitted at another RAM step (the budgets
    moved in between) gets no ceiling, logged under `owner` (the model's
    display name, e.g. "FLUX.2 klein").
    """
    if ceilings is None:
        return None
    ram, table = ceilings
    effective = pipeline.steps_effective
    if effective.ram is not ram:
        log.info("%s: пайплайн принят на шаге ОЗУ «%s», а потолок энкодера считался для «%s»; энкодер принимается без потолка.", owner, effective.ram.value, ram.value)
        return None
    return encoder_device_cap(table.get(effective.vram), pipeline.forecast, phases)


@dataclass(frozen=True)
class PairCell:
    """One step-picker row of a two-handle model: the run a request of that concrete step pair would admit (`plan_pair`).

    `pipeline`: the pipeline's plan for the cell, exactly as the run's
    admission resolves it (a learned floor applied); `encoder`: the encoder
    beside that plan's reservation under the run's ceiling (`None` = not
    counted). The row's figure is `run_forecast` over both (`shown_run`).
    """

    pipeline: PlanResult
    encoder: PlanResult | None

    @property
    def fits(self) -> bool:
        """Whether a run of the cell is admitted: the pipeline plans and a counted encoder plans beside it."""
        return isinstance(self.pipeline, Planned) and (self.encoder is None or isinstance(self.encoder, Planned))

    def shown_run(self, phases: PairPhases, *, encodes: bool) -> RunForecast | None:
        """`run_forecast` over the SHOWN forecasts (a plan's full one, a refusal's closest attempt); `None` without a pipeline forecast.

        A counted encoder whose refusal carries no forecast is left out (as the
        wire `run`).
        """
        pipeline = _shown_forecast(self.pipeline)
        if pipeline is None:
            return None
        encoder = _shown_forecast(self.encoder) if self.encoder is not None else None
        return run_forecast(pipeline, encoder, phases, encodes=encodes and encoder is not None)


@dataclass(frozen=True)
class PairCells:
    """The two step pickers of a two-handle model, one `PairCell` per row (`plan_pair`).

    `vram`: the VRAM rows at the selected RAM step; `ram`: the RAM rows at the
    selected VRAM step (the same columns as the pipeline's `ProfilesReport`).
    """

    vram: Mapping[VramStep, PairCell]
    ram: Mapping[RamStep, PairCell]


@dataclass(frozen=True)
class PairedReport:
    """The planning of a two-handle `large_models.profiles` answer (`plan_pair`).

    `alone`: the pipeline planned alone for the requested steps (what a run
    admits first; its steps are the highlighted ones); `encoder`: the encoder
    beside `alone`'s reservation under the run's ceiling (`None` = the encoder
    is not counted); `cells`: every picker row planned as a run of its cell
    (`None` when `plan_pair` was asked for the selection only, or the encoder
    is not counted: the rows are then `alone`'s own). `phases`: the model's
    binding of the rule; `encodes`: whether the run encodes
    (`EncoderNeed.encodes`; only meaningful with a counted encoder), both read
    by `run`, the rows and the wire `run` object.
    """

    alone: ProfilesReport
    encoder: ProfilesReport | None
    phases: PairPhases
    encodes: bool
    cells: PairCells | None = None

    def refused_on(self, resource: str) -> bool:
        """Whether the run's admission is refused on `resource` (`"host"` / `"device"`): the pipeline alone, or a counted encoder beside it."""
        parts = (self.alone, self.encoder)
        return any(part is not None and isinstance(part.selected, PlanRefusal) and part.selected.shortest_resource == resource for part in parts)

    def to_wire(self) -> dict[str, Any]:
        """The wire answer: the pipeline's `ProfilesReport.to_dict()` plus the additive `encoder`, `encoder_formats` and `run`.

        `selected` is the pipeline's plan alone (the run's first admission);
        each forecast carries `host_baseline` (`with_host_baseline`).
        `encoder` is the encoder's `selected` (`null` when not counted) and
        `encoder_formats` its `formats` rows (`[]` when not counted). A refused
        encoder makes `selected.fits` false with the encoder's `reason` /
        `shortest_resource` and no step pair. `run` is the forecast of the
        run (`_shown_run`, the figure the client shows verbatim; `null` only
        when the pipeline has no forecast). With a counted encoder every
        `vram.steps` / `ram.steps` row is its `PairCell`: `fits` the pair's,
        `device_peak` / `host_peak` / `total_s` the row's run figure, so the
        highlighted row shows `run`; a row's `same_as` is kept only when the
        named row shows the same pair verdict and figures, and the axis'
        `recommended` is cleared when its row's run is refused (`_pair_axis`).

        # Raises
        `ValueError` for a report with a counted encoder but no `cells` (planned
        with `pickers=False`: it has no picker rows to answer with).
        """
        run = self._shown_run()
        answer = self.alone.to_dict()
        selected = with_host_baseline(answer["selected"], self.alone.selected)
        if self.encoder is None:
            return {**answer, "selected": selected, "encoder": None, "encoder_formats": [], "run": run}
        if self.cells is None:
            raise ValueError("PairedReport.to_wire: отчёт построен без строк выбора шагов (pickers=False)")
        encoder_report = self.encoder.to_dict()
        encoder_selected = with_host_baseline(encoder_report["selected"], self.encoder.selected)
        if not isinstance(self.encoder.selected, Planned):
            selected = {**selected, "fits": False, "vram": None, "ram": None, "needs_reclaim": None, "reason": encoder_selected["reason"], "shortest_resource": encoder_selected["shortest_resource"]}
        answer["vram"] = _pair_axis(answer["vram"], [self._row(row, self.cells.vram.get(VramStep(row["id"])), "device_peak") for row in answer["vram"]["steps"]], "device_peak")
        answer["ram"] = _pair_axis(answer["ram"], [self._row(row, self.cells.ram.get(RamStep(row["id"])), "host_peak") for row in answer["ram"]["steps"]], "host_peak")
        return {**answer, "selected": selected, "encoder": encoder_selected, "encoder_formats": encoder_report["formats"], "run": run}

    def _row(self, row: dict[str, Any], cell: PairCell | None, peak_key: str) -> dict[str, Any]:
        """A picker row with the pair's verdict and run figure (`peak_key`: `device_peak` / `host_peak`); `row` unchanged without a cell."""
        if cell is None:
            return row
        figure = cell.shown_run(self.phases, encodes=self.encodes)
        peak = (figure.device_peak if peak_key == "device_peak" else figure.host_peak) if figure is not None else None
        return {**row, "fits": cell.fits, peak_key: peak, "total_s": figure.time.total_s if figure is not None else None}

    def run(self) -> RunForecast | None:
        """The forecast of one run as it is admitted (`run_forecast` over `alone`'s plan and the encoder's beside it, full forecasts).

        `None` when the pipeline or a counted encoder is refused. Consumers:
        the calibration tool and the tests (the observer computes the same
        figure over the admitted sessions).
        """
        if not isinstance(self.alone.selected, Planned):
            return None
        encoder: Forecast | None = None
        if self.encoder is not None:
            if not isinstance(self.encoder.selected, Planned):
                return None
            encoder = self.encoder.selected.full_forecast
        return run_forecast(self.alone.selected.full_forecast, encoder, self.phases, encodes=self.encodes and encoder is not None)

    def _shown_run(self) -> dict[str, Any] | None:
        """The wire `run` object: `run_forecast` over the SHOWN forecasts (`PairCell.shown_run` of the selection) plus `vram` / `ram`.

        `vram` / `ram` are `alone`'s steps (what a run admits; `null` when the
        pipeline is refused). `None` when the pipeline has no forecast at all.
        """
        run = PairCell(self.alone.selected, self.encoder.selected if self.encoder is not None else None).shown_run(self.phases, encodes=self.encodes)
        if run is None:
            return None
        steps = self.alone.selected.plan.steps if isinstance(self.alone.selected, Planned) else None
        return {**run.to_wire(), "vram": steps.vram.value if steps is not None else None, "ram": steps.ram.value if steps is not None else None}


def _pair_axis(axis: dict[str, Any], rows: list[dict[str, Any]], peak_key: str) -> dict[str, Any]:
    """A wire picker axis (`vram` / `ram`) over pair rows: `rows`, with every `same_as` checked and `recommended` never naming a refused row.

    The pipeline's `same_as` says ITS plan repeats a higher step's; the pair
    rows can still differ there (another encoder plan), and the client then
    shows "= «…»" instead of the row's own figure, so `same_as` stays only
    when the named row has the same `fits`, `peak_key` and `total_s`.
    `recommended` is the pipeline's «Авто» on that axis; when the pair run of
    that row is refused it names nothing (`None`).
    """
    shown = {row["id"]: (row["fits"], row[peak_key], row["total_s"]) for row in rows}
    checked = [row if row.get("same_as") is None or shown.get(row["same_as"]) == shown[row["id"]] else {**row, "same_as": None} for row in rows]
    recommended = axis.get("recommended")
    if recommended is not None and not shown.get(recommended, (False,))[0]:
        recommended = None
    return {**axis, "steps": checked, "recommended": recommended}


def _encoder_beside(alone: ProfilesReport, plan_encoder: EncoderPlanner, phases: PairPhases, steps: Steps, *, until: VramStep | None) -> ProfilesReport:
    """The encoder planned for the requested `steps` beside `alone`'s selection, as a run admits it (`plan_pair` step 2).

    Claim: the selection's reservation (`(0, 0)` when refused). Cap: the run's
    combined ceiling at the selection's VRAM step (`_ceilings_of`; the chain is
    planned down to `until`, `None` = that step).
    """
    if not isinstance(alone.selected, Planned):
        return plan_encoder(steps, (0, 0), None)
    selected_vram = alone.selected.plan.steps.vram
    ceilings = _ceilings_of(alone, plan_encoder, phases, until=until or selected_vram)
    cap = encoder_device_cap(ceilings[1][selected_vram], alone.selected.full_forecast, phases) if ceilings is not None else None
    return plan_encoder(steps, reservation_of(alone.selected.forecast), cap)


def plan_pair(manager: LargeModelManager, pipeline: HandleRequest, encoder: HandleRequest | None, shape: RequestShape, device: str, steps: Steps, phases: PairPhases, *, encodes: bool | None = None, pickers: bool = True) -> PairedReport:
    """The planning of a two-handle request on `manager` (read-only; never waits for a service lock).

    (1) the pipeline alone for `steps`; (2) when `encoder` is given (`None` =
    not counted, `EncoderNeed.counted`), the encoder for `steps` with (1)'s
    reservation claimed and the combined VRAM-axis ceiling a run would give it
    (`live_ceilings`, module notes) — exactly a run's two admissions; (3) with
    `pickers`, every picker row planned the same way as a run of its concrete
    cell (`PairCell`: the row whose cell is (1)'s selection reuses (1) and (2),
    so the highlighted row IS the run; every other row plans the pipeline for
    the cell, then the encoder for the cell beside it under the ceiling of the
    pipeline's column). Every call plans the handle's own `format`. `encodes`
    (`EncoderNeed.encodes`) says whether the run encodes; `None` = exactly when
    the encoder is counted (a counted encoder that only is resident over
    served texts then over-counts the encode moment, never under-counts).
    `pickers=False` plans (1) and (2) only (a run's own record).

    # Raises
    `ValueError` from `LargeModelManager.profiles` (an unregistered model, a
    format the model lacks, an invalid claim).
    """
    alone = manager.profiles(pipeline.model, pipeline.options, shape, device=device, format=pipeline.format, steps=steps)
    run_encodes = (encoder is not None) and (encodes is None or encodes)
    if encoder is None:
        return PairedReport(alone, None, phases, run_encodes)
    plan_encoder = _encoder_planner(manager, encoder, shape, device)
    beside = _encoder_beside(alone, plan_encoder, phases, steps, until=VramStep.MIN if pickers else None)
    if not pickers:
        return PairedReport(alone, beside, phases, run_encodes)
    selected_cell = alone.selected.plan.steps if isinstance(alone.selected, Planned) else None
    pipelines: dict[Steps, ProfilesReport] = {}

    def cell_of(cell: Steps) -> PairCell:
        if cell == selected_cell:
            return PairCell(alone.selected, beside.selected)
        if cell not in pipelines:
            pipelines[cell] = manager.profiles(pipeline.model, pipeline.options, shape, device=device, format=pipeline.format, steps=cell)
        own = pipelines[cell]
        return PairCell(own.selected, _encoder_beside(own, plan_encoder, phases, cell, until=VramStep.MIN).selected)

    cells = PairCells(
        vram=MappingProxyType({vram: cell_of(Steps(vram, alone.vram_rows_ram)) for vram in alone.vram_rows}),
        ram=MappingProxyType({ram: cell_of(Steps(alone.ram_rows_vram, ram)) for ram in alone.ram_rows}),
    )
    return PairedReport(alone, beside, phases, run_encodes, cells)

