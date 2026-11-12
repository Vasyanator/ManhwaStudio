"""
File: modules/ai_backend/inpaint/flux2_klein/memory.py

Purpose:
The FLUX.2 klein resource glue over the large-model manager, which owns every
resource decision: the request's step pair, the step keys of an answer,
FLUX.2's binding of the two-handle rule (pipeline + text encoder; the rule
itself is `runtime.large_models.paired`), and the two-handle run forecast the
calibration tool and the golden tests read.
Nothing here forecasts on its own: the numbers come from `runtime.large_models`
(the planner on `large_model.py`'s specs, the one `forecast` arithmetic).

Main responsibilities:
- `requested_steps` - the manager step pair of a request: `params.vram_step` /
  `params.ram_step`, an absent axis «Авто»;
- `steps_fields` / `STEP_FIELD_KEYS` - the four step keys of an answer
  (requested and effective);
- `FLUX2_PAIR` - FLUX.2's `paired.PairPhases` (denoise + decode bound the
  run, the encoder runs beside the denoise state), and the combined VRAM-axis
  rule bound to it (`combined_device_peak`, `encoder_device_cap`; the chain
  `combined_ceilings` re-exported from `paired`; `forecast_memory` builds it
  through `paired.pair_ceilings`, the live chain's builder, so the pair's
  «Не больше половины» is the same here), shared by `forecast_memory`,
  the run's encoder admission and `large_model_profiles` (both through
  `paired`);
- `forecast_memory` - the forecast of one run of both handles: the pipeline
  planned first, the text encoder second on what the pipeline left (exactly
  how a run is admitted), as `vram_bytes`, `ram_bytes`, per-phase figures,
  `resident`, `breakdown`, the four step keys, `fits` and `calibrated`
  (consumers: `tools/large_model_calibration/flux2.py`, `test_characterization`);
- `is_host_run_device` - whether a run device is planned on the host alone.

Notes:
- `hardware.memory_snapshot` (the patch point the suite uses) supplies the
  free figures `forecast_memory` plans against; `0` = unknown, which plans
  against unbounded budgets and always "fits" (a forecast only: the manager's
  admission is the guard).
- A HOST run device (`cpu` / `mps`: any device the manager does not budget
  against a device probe, `runtime.residency.footprint.is_device_accounted`)
  is planned exactly as the manager plans it (`Budgets.host_device`): no
  device budget and no unbounded-VRAM rule, every byte on the host side, the
  RAM step alone picks the plan; the forecast's VRAM figures are `0` and `fits`
  is the host plan's.
- Combined VRAM-axis monotonicity (the two handles together): the rule and
  its reasoning are `runtime.large_models.paired`'s (module notes there); for
  FLUX.2 the encoder runs while the pipeline sits in its denoise state, so a
  lower VRAM step's encoder ceiling is the combined peak of the nearest fitting
  higher step minus this step's denoise-state pipeline weights. Hence, for the
  same request and budgets, a lower VRAM step never forecasts more device
  bytes than a higher one for the two handles together. A host run device has
  no VRAM axis: no ceiling.
- The planner relaxes only device phases whose cost entry is unmeasured (e.g. a
  borrowed table of an unknown device class): it may admit on their weights alone. The
  displayed peaks are the plan's full forecast (`Planned.full_forecast`, every
  activation estimate included); `calibrated` says whether it is measured.
- The weight format planned is the request's (`large_model.weight_format_of`):
  a GGUF transformer plans compute path `gguf`, which no calibration table
  measures, so its denoise forecast is an estimate (`calibrated: false`).
- The persisted FLUX.2 settings of a build before the step axes are migrated
  by the Rust client (`legacy_memory_steps` in the cleaning tab's
  `flux2_klein/settings.rs`, which owns that table); this backend refuses the
  retired fields (`params.RETIRED_FIELDS`).
"""

from __future__ import annotations

import functools
import logging
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from ...runtime.large_models.cost_tables import CostTables, detect_device_class, load_tables
from ...runtime.large_models.forecast import Forecast
from ...runtime.large_models.inventory import ComponentInventory, build_inventory
from ...runtime.large_models.planner import Budgets, Planned, PlanRefusal, plan
from ...runtime.large_models.spec import LargeModelSpec
from ...runtime.large_models import paired
from ...runtime.large_models.paired import PairPhases, combined_ceilings  # `combined_ceilings`: re-exported (module header)
from ...runtime.large_models.tiers import Limits, RamStep, Steps, VramStep
from ...runtime.memory_budget import DeviceBudget, HostBudget
from ...runtime.residency.footprint import is_device_accounted
from . import attention, hardware, large_model
from .components import text_encoder_available

log = logging.getLogger(__name__)

#: "Unbounded" figure for an unknown budget side (1 PiB): the plan of an
#: unknown machine is the step pair's first choice.
_UNBOUNDED = 1 << 50


def requested_steps(normalized: dict[str, Any]) -> Steps:
    """The step pair of a normalized request: `params.vram_step` / `params.ram_step`, an absent axis «Авто»."""
    vram, ram = normalized.get("vram_step"), normalized.get("ram_step")
    return Steps(VramStep(vram) if vram else VramStep.AUTO, RamStep(ram) if ram else RamStep.AUTO)


#: The keys `steps_fields` returns (wire order).
STEP_FIELD_KEYS = ("vram_step", "ram_step", "vram_step_effective", "ram_step_effective")


def steps_fields(requested: Steps, effective: Steps | None) -> dict[str, str | None]:
    """The wire keys of a requested / effective step pair (`None` effective = nothing planned): `STEP_FIELD_KEYS`."""
    return {
        "vram_step": requested.vram.value,
        "ram_step": requested.ram.value,
        "vram_step_effective": effective.vram.value if effective is not None else None,
        "ram_step_effective": effective.ram.value if effective is not None else None,
    }


@functools.lru_cache(maxsize=None)
def _tables_for(device: str) -> CostTables:
    """The cost tables of `device`'s class (patch point of the golden tests)."""
    return load_tables(detect_device_class(device))


_SPECS: dict[tuple[Any, ...], LargeModelSpec] = {}


def _pipeline_spec(dtype: str) -> LargeModelSpec:
    """The pipeline spec of `dtype`, built once per process."""
    key = ("pipeline", dtype)
    if key not in _SPECS:
        _SPECS[key] = large_model.pipeline_spec(dtype)
    return _SPECS[key]


def _encoder_spec(options: large_model.EncoderOptions) -> LargeModelSpec:
    """The encoder spec `options` select (precision), built once per process."""
    key = ("encoder", options.fp8)
    if key not in _SPECS:
        _SPECS[key] = large_model.encoder_spec(options.fp8)
    return _SPECS[key]


def _inventories(spec: LargeModelSpec, options: Any) -> dict[str, ComponentInventory]:
    """Header inventories of every component of `spec` for `options`, cached per file set, size and mtime."""
    found: dict[str, ComponentInventory] = {}
    for component in spec.components:
        paths = [Path(path) for path in component.files(options, large_model.weight_format_of(options))]
        key = (id(spec), component.name, tuple((str(path), path.stat().st_size, path.stat().st_mtime_ns) for path in paths))
        cached = _INVENTORY_CACHE.get(key)
        if cached is None:
            cached = build_inventory(component, paths)
            _INVENTORY_CACHE[key] = cached
        found[component.name] = cached
    return found


_INVENTORY_CACHE: dict[tuple[int, str, tuple[tuple[str, int, int], ...]], ComponentInventory] = {}


def is_host_run_device(device: str) -> bool:
    """Whether `device` is a host run device (`cpu` / `mps`): no device budget, everything planned on the host (module notes)."""
    return not is_device_accounted(device)


def _budgets(memory: dict[str, int] | None, *, host_device: bool = False, claimed_device: int = 0, claimed_host: int = 0, device_cap: int | None = None) -> Budgets:
    """Synthetic planner budgets from a `hardware.memory_snapshot` (unknown sides unbounded).

    `host_device`: the run device is the host (module notes): a zero device
    budget that is never read, and every claimed byte on the host side.
    `device_cap`: the per-handle device ceiling (`Budgets.device_cap_bytes`,
    `None` = none; the encoder's under the combined rule, module notes).
    """
    memory = memory or {}
    vram_total = int(memory.get("vram_total") or 0)
    vram_free = int(memory.get("vram_free") or 0)
    ram_total = int(memory.get("ram_total") or 0)
    ram_free = int(memory.get("ram_free") or 0)
    if vram_total <= 0 or vram_free <= 0:
        vram_total = vram_free = _UNBOUNDED
    if ram_free <= 0:
        ram_total = ram_free = _UNBOUNDED
    host = HostBudget(total=max(ram_total, ram_free), available=ram_free, cgroup_limit=None, cgroup_used=None, rss_anon=0, rss_shmem=0, reserve=0)
    if host_device:
        zero = DeviceBudget(device="estimate", total=0, free=0, torch_allocated=0, torch_reserved=0, non_torch=0, reserve=0, cap=None)
        return Budgets(host=host, device=zero, baseline_rss=0, claimed_host_bytes=claimed_device + claimed_host, host_device=True)
    device = DeviceBudget(device="estimate", total=vram_total, free=vram_free, torch_allocated=0, torch_reserved=0, non_torch=max(0, vram_total - vram_free), reserve=0, cap=None)
    return Budgets(host=host, device=device, baseline_rss=0, claimed_device_bytes=claimed_device, claimed_host_bytes=claimed_host, device_cap_bytes=device_cap)


#: FLUX.2's phases in the two-handle rule (`runtime.large_models.paired`): the
#: pipeline's denoise and decode bound the run, and the encoder runs while the
#: pipeline sits in its denoise state.
FLUX2_PAIR = PairPhases(pipeline=(large_model.PHASE_DENOISE, large_model.PHASE_DECODE), rest=large_model.PHASE_DENOISE, encode=large_model.PHASE_ENCODE)


def combined_device_peak(pipeline: Forecast, encoder: Forecast | None) -> int:
    """The device peak of one FLUX.2 run of both handles (bytes): `paired.combined_device_peak` over `FLUX2_PAIR`.

    The pipeline's denoise / decode peaks with a retained encoder's device
    weights beside them, and the encode moment (the pipeline's denoise-state
    device weights plus the encoder's `encode` peak; `encoder=None` = nothing
    is encoded). Equal to `forecast_memory`'s `vram_bytes` for the same two
    plans.
    """
    return paired.combined_device_peak(pipeline, encoder, FLUX2_PAIR)


def encoder_device_cap(ceiling: int | None, pipeline: Forecast) -> int | None:
    """The encoder's device ceiling beside `pipeline`'s plan (bytes; `None` = none): `paired.encoder_device_cap` over `FLUX2_PAIR` (module notes)."""
    return paired.encoder_device_cap(ceiling, pipeline, FLUX2_PAIR)


@dataclass(frozen=True)
class _Part:
    """One planned handle of the forecast.

    `steps` is the concrete pair planned (`None` when refused); `guarded` the
    forecast the planner admitted on (what the manager reserves: without the
    activations of unmeasured device phases), or the closest refusal's; `full`
    the same plan with every activation estimate, for display.
    """

    fits: bool
    steps: Steps | None
    guarded: Forecast | None
    full: Forecast | None


def _plan_part(spec: LargeModelSpec, options: Any, shape: Any, steps: Steps, budgets: Budgets, tables: CostTables) -> _Part:
    inventories = _inventories(spec, options)
    weight_format = large_model.weight_format_of(options)
    result = plan(spec, {weight_format: inventories}, format=weight_format, formats=spec.formats(options), steps=steps, limits=Limits(), budgets=budgets, shape=shape, tables=tables, options=options)
    if isinstance(result, Planned):
        return _Part(True, result.plan.steps, result.forecast, result.full_forecast)
    assert isinstance(result, PlanRefusal)
    return _Part(False, None, result.forecast, result.forecast)


def forecast_memory(
    normalized: dict[str, Any],
    region_width: int,
    region_height: int,
    *,
    with_reference: bool = False,
    memory: dict[str, int] | None = None,
    steps: Steps | None = None,
    device: str | None = None,
) -> dict[str, Any]:
    """The manager's forecast of one run of both handles (bytes).

    The pipeline is planned for `steps` (default `requested_steps`) against
    `memory` (a `hardware.memory_snapshot`; `None` / unknown = unbounded; a
    host run `device` plans on the host alone, module notes),
    then the text encoder against what the pipeline's peak left, under the
    combined VRAM-axis ceiling (module notes), as the service admits them. A
    side that does not fit reports the planner's closest attempt. With no text
    encoder installed both encode phases are 0.

    Returns `{"vram_bytes", "ram_bytes", "phases", "resident", "breakdown",
    "fits", "calibrated"}` plus the `steps_fields` keys (effective = the
    pipeline's plan, `None` when it does not fit); `vram_bytes` is the run's
    device peak (`paired.run_forecast` of the two plans, encoding whenever an
    encoder is installed); `phases` maps
    `encode`, `encode_standalone`, `denoise`, `decode` to `{"vram_bytes",
    "ram_bytes"}` (denoise / decode include the encoder's between-runs device
    and host weights, a retained encoder sitting beside them); `breakdown` names the weight bytes per component, the
    activations and the per-phase device peaks (+ `attention_mask` while that
    term is non-zero).

    # Raises
    `ValueError` for files whose headers cannot be read (the manager would
    refuse the run the same way).
    """
    chosen = steps or requested_steps(normalized)
    device_name = device or hardware._resolve_selected_backend_device("cuda")
    tables = _tables_for(device_name)
    host_device = is_host_run_device(device_name)
    options = large_model.pipeline_options(normalized, guidance=False)
    shape = large_model.request_shape(region_width, region_height, with_reference=with_reference, max_sequence_length=options.max_sequence_length, steps=options.steps)
    pipeline_spec = _pipeline_spec(normalized["dtype"])
    pipeline = _plan_part(pipeline_spec, options, shape, chosen, _budgets(memory, host_device=host_device), tables)

    encoder_installed = text_encoder_available(normalized)
    encoder_options = large_model.encoder_options(normalized)
    encoder: _Part | None = None
    if encoder_installed:
        encoder_spec = _encoder_spec(encoder_options)

        def encoder_beside(part: _Part, steps_: Steps, cap: int | None) -> _Part:
            # The encoder is admitted on what the pipeline's RESERVATION leaves:
            # the guarded peaks, as the manager reserves them.
            claimed = part.guarded.device_peak if part.guarded is not None else 0
            claimed_host = part.guarded.host_peak if part.guarded is not None else 0
            return _plan_part(encoder_spec, encoder_options, shape, steps_, _budgets(memory, host_device=host_device, claimed_device=claimed, claimed_host=claimed_host, device_cap=cap), tables)

        parts: dict[Steps, _Part] = {}

        def pipeline_at(cell: Steps) -> Forecast | None:
            parts[cell] = _plan_part(pipeline_spec, options, shape, cell, _budgets(memory), tables)
            return parts[cell].full if parts[cell].fits else None

        def encoder_at(cell: Steps, cap: int | None) -> Forecast | None:
            beside = encoder_beside(parts[cell], cell, cap)
            return beside.full if beside.fits else None

        cap = None
        if not host_device and pipeline.steps is not None and pipeline.full is not None:
            # The live chain's building (`paired.pair_ceilings`): the pair's half included, the
            # share taken of the card the planner sees (`Budgets.device_usable`, no user cap here).
            ceilings = paired.pair_ceilings(pipeline.steps.ram, until=pipeline.steps.vram, phases=FLUX2_PAIR, usable=_budgets(memory).device_usable(None), requested=chosen, pipeline_at=pipeline_at, encoder_at=encoder_at)
            cap = encoder_device_cap(ceilings[pipeline.steps.vram], pipeline.full)
        encoder = encoder_beside(pipeline, chosen, cap)

    def phase(full: Forecast | None, name: str) -> tuple[int, int]:
        if full is None or name not in full.phases:
            return 0, 0
        entry = full.phases[name]
        return int(entry.device_peak), int(entry.host_peak)

    pipe_full = pipeline.full
    enc_full = encoder.full if encoder is not None else None
    denoise_vram, denoise_ram = phase(pipe_full, large_model.PHASE_DENOISE)
    decode_vram, decode_ram = phase(pipe_full, large_model.PHASE_DECODE)
    alone_vram, alone_ram = phase(enc_full, large_model.PHASE_ENCODE)
    resting_pipeline = pipe_full.phases[large_model.PHASE_DENOISE].device_weights if pipe_full is not None else 0
    resting_pipeline_host = pipe_full.phases[large_model.PHASE_DENOISE].host_weights if pipe_full is not None else 0
    encoder_idle_host = int(enc_full.phases["idle"].host_weights) if enc_full is not None else 0
    # A retained encoder (its between-runs tier on the card) stays beside the
    # denoise and decode phases after its release (`paired.run_forecast`).
    encoder_idle_device = int(enc_full.phases["idle"].device_weights) if enc_full is not None else 0
    phases = {
        # The encoder runs while the pipeline already sits in its denoise state
        # (the paired encode moment: a CPU encoder adds only the device context).
        "encode": {"vram_bytes": (paired.encode_moment_device(pipe_full, enc_full, FLUX2_PAIR) if pipe_full is not None else int(alone_vram)) if enc_full else 0, "ram_bytes": int(resting_pipeline_host + alone_ram) if enc_full else 0},
        "encode_standalone": {"vram_bytes": alone_vram, "ram_bytes": alone_ram},
        "denoise": {"vram_bytes": denoise_vram + encoder_idle_device, "ram_bytes": denoise_ram + encoder_idle_host},
        "decode": {"vram_bytes": decode_vram + encoder_idle_device, "ram_bytes": decode_ram + encoder_idle_host},
    }
    # The run's device peak has one owner (`paired.run_forecast`); the phase
    # entries above are its terms, so their maximum is the same figure.
    vram_bytes = paired.run_forecast(pipe_full, enc_full, FLUX2_PAIR, encodes=enc_full is not None).device_peak if pipe_full is not None else max(entry["vram_bytes"] for entry in phases.values())

    pipe_inventories = _inventories(pipeline_spec, options)
    transformer_bytes = pipe_inventories[large_model.TRANSFORMER].bytes_total
    vae_bytes = pipe_inventories[large_model.VAE].bytes_total
    encoder_bytes = 0
    if encoder_installed:
        encoder_bytes = _inventories(_encoder_spec(encoder_options), encoder_options)[large_model.TEXT_ENCODER].bytes_total
    activations = 0
    if pipe_full is not None:
        activations = sum(int(pipe_full.phases[name].device_activation) for name in (large_model.PHASE_DENOISE, large_model.PHASE_DECODE))
    noisy = (int(region_width) // 16) * (int(region_height) // 16)
    reference = noisy if with_reference else 0
    attention_mask_bytes = attention.text_attention_mask_bytes(options.max_sequence_length, noisy, reference, normalized["dtype"]) if normalized["text_attention_in_mask"] else 0
    breakdown = {
        "transformer": int(transformer_bytes),
        "text_encoder": int(encoder_bytes),
        "vae": int(vae_bytes),
        "activations": int(activations),
        "peak_encode": max(phases["encode"]["vram_bytes"], phases["encode"]["ram_bytes"]),
        "peak_denoise": phases["denoise"]["vram_bytes"],
        "peak_decode": phases["decode"]["vram_bytes"],
    }
    if attention_mask_bytes:
        breakdown["attention_mask"] = int(attention_mask_bytes)
    calibrated = all(part.full.calibrated for part in (pipeline, encoder) if part is not None and part.full is not None)
    return {
        "vram_bytes": vram_bytes,
        "ram_bytes": max(entry["ram_bytes"] for entry in phases.values()),
        "phases": phases,
        "resident": {"pipeline_device": int(resting_pipeline), "text_encoder_host": int(encoder_idle_host)},
        "breakdown": breakdown,
        **steps_fields(chosen, pipeline.steps),
        "fits": pipeline.fits and (encoder is None or encoder.fits),
        "calibrated": calibrated,
    }
