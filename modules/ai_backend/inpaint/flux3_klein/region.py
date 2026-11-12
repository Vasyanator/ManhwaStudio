"""
File: modules/ai_backend/inpaint/flux3_klein/region.py

Purpose:
FLUX.3 klein as the cleaning tab's region editor (IPC `inpaint.flux3_klein`):
a region PNG, a mask PNG and up to `wire.MAX_EXTRA_REFERENCES` reference PNGs
in, the RAW generated region PNG out. FLUX.3 has no mask input, so the region
is reference #0 and the output is the region's size. The painted mask is a
PERMISSION TO CHANGE that the client enforces: it colour-matches and composites
the raw answer inside the mask itself. Here the mask travels for validation
only (non-empty, or solid under `whole_region`).

Key functions:
- `edit_region_bytes(service, image_png, mask_png, reference_pngs, params, *,
  progress_callback, should_cancel, memory_report)` -> the answer dict (module notes);
- `build_prompt_cache(service, params, *, name, progress_callback,
  should_cancel)` -> the `.prompt_cache.build` answer, with the same frames
  (stages `prepare`, `encoder_load`, `encode`, `encoder_release`);
- `progress_sinks(progress_callback, should_cancel)` -> `ProgressSinks`: THE
  frame builder of both, `edit_engine.region_host.progress_sinks` bound to this
  model's labels, owner and `service.Flux3Canceled`.

Progress frames, disk-read frames and the cancel checks are defined in
`edit_engine/region_host.py`. A raised `service.Flux3Canceled` ends the run (the
service keeps whatever the manager's `finish` leaves, no unload).

Byte level of a frame: each `LoadProgress` re-emits the `load` frame of the
stage IN FORCE (the observer phase whose step performs the read; a degrade
reload during the denoise is a `load` frame of stage `denoise`) plus
`file_step` / `file_total` (bytes of this read of the component; a re-read
counts only the units it brings back), `file_label` (the file name; the folder
name for a component of several files) and `file_component` (`transformer` =
DiT, `text_encoder` = encoder, `vae` = AE). The Rust bar
(`engines/shared/stream_progress*`) draws it as the second bar with a
client-side read speed. Step level: `phase:"load"` per observer phase begin
(`step` = its index in `progress_stages()`, `total` = the last index, stable
`stage` id), `phase:"generate"` per denoise step.

Prompt library: the run passes the wire's prompt-library fields
(`wire.Flux3WireParams.prompt_cache`) to `service.generate`; a served caption
still reports the encoder stages (the service's `cached` ENCODER_LOAD).

Notes:
- The seed: `params.seed` `null` draws `secrets.randbits(32)`; the answer
  echoes the seed that ran, so the client can pin it.
- Refusals before any weight is read: params (`wire.normalize_flux3_params`),
  the region size (`wire.validate_region_size`), the mask (L8, the region's
  size, non-empty; solid under `whole_region`), the references (count,
  decodable).
- Torch is reached only through the service; this module needs numpy and PIL.
"""

from __future__ import annotations

import logging
import secrets
from collections.abc import Callable, Mapping, Sequence
from typing import Any

from ...runtime.large_models.run_report import MemoryReportSink
from ..edit_engine import region_host
from ..edit_engine.region_host import FILE_COMPONENTS, PHASE_LABELS, STAGE_PREPARE, ProgressCallback, ProgressSinks, decode_references, require_generated_size
from ..region_imaging import decode_image_rgb, decode_mask, encode_png_rgb, require_solid_mask
from .params import Flux3Request
from .service import Flux3Canceled, Flux3KleinService
from .wire import MAX_EXTRA_REFERENCES, normalize_flux3_params, validate_region_size

log = logging.getLogger(__name__)

#: Display name in the refusals, the log records and the cancel exception.
_OWNER = "FLUX.3 klein"

#: Log labels of the progress stages (the client shows its own text per `stage`).
_LABELS: Mapping[str, str] = {STAGE_PREPARE: "Подготовка FLUX.3 klein", **PHASE_LABELS}


def progress_sinks(progress_callback: ProgressCallback | None, should_cancel: Callable[[], bool] | None) -> ProgressSinks:
    """THE frame builder of a run and of a prompt-cache build (`region_host.progress_sinks` for this model)."""
    return region_host.progress_sinks(progress_callback, should_cancel, labels=_LABELS, file_components=FILE_COMPONENTS, canceled=Flux3Canceled, owner=_OWNER)


def edit_region_bytes(
    service: Flux3KleinService,
    image_png: bytes,
    mask_png: bytes,
    reference_pngs: Sequence[bytes],
    params: Mapping[str, Any] | None,
    *,
    progress_callback: ProgressCallback | None = None,
    should_cancel: Callable[[], bool] | None = None,
    memory_report: MemoryReportSink | None = None,
) -> dict[str, Any]:
    """Edit one region with FLUX.3 klein; returns the `inpaint.flux3_klein` answer.

    The answer: `image_png` (the raw generated region, RGB, the region's size;
    no colour match, no composite), `seed`,
    `steps`, `width`, `height`, `text_tokens`, `applied` (`format`,
    `fp8_compute` or `None`, `compute_path`, `encoder_mode` = the encoder build
    that ran after the presence rule (`text` / `vl_refs`), `ae_dtype`), the
    step keys `vram_step`, `ram_step`, `vram_step_effective`,
    `ram_step_effective`, `degraded`, `degrade_reason`.

    `memory_report` (`None` = no record) gets the run's memory record
    (`region_host.record_scope`: opened around the service call AND the answer,
    so a failing answer makes the record `failed`; `whole_region` recorded).

    # Raises
    `ValueError` for the refusals in the module notes and for a generated
    image that is not exactly the region's size; `Flux3Canceled` when
    `should_cancel()` turned true; whatever `service.generate` raises
    (`FileNotFoundError`, `LargeModelRefused`, `LargeModelRunFailed`, ...).
    """
    from PIL import Image

    wire = normalize_flux3_params(params, require_prompt=True)
    region_rgb = decode_image_rgb(image_png)
    height, width = region_rgb.shape[:2]
    validate_region_size(width, height)
    mask_u8 = decode_mask(mask_png, expected_hw=(height, width))
    if wire.whole_region:
        require_solid_mask(mask_u8)
    elif not mask_u8.any():
        raise ValueError("FLUX.3 klein: маска пуста — нечего менять. Закрасьте область изменения или включите режим «без маски».")
    references = decode_references(reference_pngs, max_references=MAX_EXTRA_REFERENCES, owner=_OWNER)
    seed = wire.seed if wire.seed is not None else secrets.randbits(32)
    sinks = progress_sinks(progress_callback, should_cancel)
    sinks.prepare()
    request = Flux3Request(caption=wire.prompt, references=(Image.fromarray(region_rgb, "RGB"), *references), width=width, height=height, seed=seed, steps=wire.steps)
    log.info("FLUX.3 klein: правка области %dx%d, %d доп. референсов, сид %d, %s", width, height, len(references), seed, "вся область" if wire.whole_region else "по маске")
    # The record's outcome is the request's: the scope spans the answer too.
    with region_host.record_scope(memory_report, whole_region=wire.whole_region, canceled=Flux3Canceled) as scope:
        result = service.generate(request, wire.options, observer=sinks.observer, step_callback=sinks.on_step, load_progress=sinks.on_read, prompt_cache=wire.prompt_cache, memory_report=scope)
        generated = require_generated_size(result.image, width, height, owner=_OWNER)
        applied = result.applied
        return {
            "image_png": encode_png_rgb(generated),
            "seed": int(result.seed),
            "steps": int(result.steps),
            "width": int(width),
            "height": int(height),
            "text_tokens": int(result.text_tokens),
            "applied": {
                "format": applied.variant.value,
                "fp8_compute": applied.fp8_compute.value if applied.fp8_compute is not None else None,
                "compute_path": applied.compute_path,
                "encoder_mode": applied.encoder_mode.value,
                "ae_dtype": applied.ae_dtype.value,
            },
            "vram_step": applied.steps_requested.vram.value,
            "ram_step": applied.steps_requested.ram.value,
            "vram_step_effective": applied.steps_effective.vram.value,
            "ram_step_effective": applied.steps_effective.ram.value,
            "degraded": bool(applied.degraded),
            "degrade_reason": applied.degrade_reason,
        }


def build_prompt_cache(
    service: Flux3KleinService,
    params: Mapping[str, Any] | None,
    *,
    name: str | None = None,
    progress_callback: ProgressCallback | None = None,
    should_cancel: Callable[[], bool] | None = None,
) -> dict[str, Any]:
    """«Кэшировать» for the IPC `inpaint.flux3_klein.prompt_cache.build`: `service.prompt_cache_build` with this module's frames.

    Frames: `prepare`, then (only when the caption must be encoded)
    `encoder_load`, `encode`, `encoder_release` with their disk-read frames;
    `should_cancel()` is checked before the call and at every phase begin.

    # Raises
    `Flux3Canceled` when `should_cancel()` turned true; whatever
    `service.prompt_cache_build` raises.
    """
    sinks = progress_sinks(progress_callback, should_cancel)
    sinks.prepare()
    return service.prompt_cache_build(dict(params) if params is not None else None, name=name, observer=sinks.observer, load_progress=sinks.on_read)
