"""
File: modules/ai_backend/inpaint/fibo2_edit/region.py

Purpose:
Fibo 2.0 Edit as the cleaning tab's region editor (IPC `inpaint.fibo2_edit`): a
region PNG and a mask PNG in, the RAW generated region PNG out. Here the mask IS a
model input: the masked pixels become flat grey before the AE and, with
`region_to_encoder` on, the vision tower. Nothing else of the model reads it. The client still finishes the raw answer inside the mask
itself: colour match and composite are its, and the source it composites over never
saw the grey.

Key functions:
- `edit_region_bytes(service, image_png, mask_png, reference_pngs, params, *,
  progress_callback, should_cancel, memory_report)` -> the answer dict;
- `grey_out(region_rgb, mask_u8)`: the mask rule;
- `progress_sinks(progress_callback, should_cancel)`: THE frame builder,
  `edit_engine.region_host.progress_sinks` bound to this model.

Progress frames, disk-read frames and the cancel checks are defined in
`edit_engine/region_host.py`. A raised `service.Fibo2Canceled` ends the run.

Notes:
- The seed: `params.seed` `null` draws `secrets.randbits(32)`; the answer echoes the
  seed that ran.
- Refusals before any weight is read: params, a reference, the region size, the
  mask (L8, the region's size, something at >= 128; solid under `whole_region`).
- `whole_region`: no grey-out. The whole region is regenerated from the instruction
  with the source fully visible, which is the model's plain edit.
- Torch is reached only through the service; this module needs numpy and PIL.
"""

from __future__ import annotations

import io
import logging
import secrets
from collections.abc import Callable, Mapping, Sequence
from typing import Any

from ...runtime.large_models.run_report import MemoryReportSink
from ..edit_engine import region_host
from ..edit_engine.region_host import FILE_COMPONENTS, PHASE_LABELS, STAGE_PREPARE, ProgressCallback, ProgressSinks, edit_answer
from ..region_imaging import decode_image_rgb, decode_mask, require_solid_mask
from .config import MASK_GREY, MODEL_NAME
from .large_model import AE_DTYPE
from .params import Fibo2Request
from .service import Fibo2Canceled, Fibo2EditService
from .wire import normalize_fibo2_params, validate_region_size

log = logging.getLogger(__name__)

#: Display name in the refusals, the log records and the cancel exception.
_OWNER = MODEL_NAME

#: A mask pixel at or above this value is regenerated (the reference's binarization).
MASK_THRESHOLD = 128

#: Log labels of the progress stages (the client shows its own text per `stage`).
_LABELS: Mapping[str, str] = {STAGE_PREPARE: f"Подготовка {MODEL_NAME}", **PHASE_LABELS}


def progress_sinks(progress_callback: ProgressCallback | None, should_cancel: Callable[[], bool] | None) -> ProgressSinks:
    """THE frame builder of a run (`region_host.progress_sinks` for this model)."""
    return region_host.progress_sinks(progress_callback, should_cancel, labels=_LABELS, file_components=FILE_COMPONENTS, canceled=Fibo2Canceled, owner=_OWNER)


def _mask_values(mask_png: bytes) -> Any:
    """The mask's own values `[H, W]`: `decode_mask` binarizes at non-zero, and the grey-out threshold is the reference's 128. Call it on a mask `decode_mask` accepted."""
    import numpy as np
    from PIL import Image

    with Image.open(io.BytesIO(mask_png)) as image:
        return np.array(image)


def grey_out(region_rgb: Any, mask_u8: Any) -> Any:
    """A copy of `region_rgb` (`[H, W, 3]` uint8) with every pixel of `mask_u8 >= MASK_THRESHOLD` set to `MASK_GREY` in each channel.

    `mask_u8` is `[H, W]`. `region_rgb` is left untouched.

    # Raises
    `ValueError` when the shapes do not agree.
    """
    if region_rgb.ndim != 3 or region_rgb.shape[2] != 3 or mask_u8.shape != region_rgb.shape[:2]:
        raise ValueError(f"{_OWNER}: форма области {region_rgb.shape} не сочетается с формой маски {mask_u8.shape}")
    greyed = region_rgb.copy()
    greyed[mask_u8 >= MASK_THRESHOLD] = MASK_GREY
    return greyed


def edit_region_bytes(
    service: Fibo2EditService,
    image_png: bytes,
    mask_png: bytes,
    reference_pngs: Sequence[bytes],
    params: Mapping[str, Any] | None,
    *,
    progress_callback: ProgressCallback | None = None,
    should_cancel: Callable[[], bool] | None = None,
    memory_report: MemoryReportSink | None = None,
) -> dict[str, Any]:
    """Edit one region; returns the `inpaint.fibo2_edit` answer.

    The answer: `image_png` (the raw generated region, RGB, the region's size; no
    colour match, no composite), `seed`, `steps`, `width`, `height`, `text_tokens`,
    `applied` (`format`, `fp8_compute` `None`, `compute_path`, `encoder_mode`
    `vl` | `text` = the encoder build that ran, `ae_dtype`), the step keys, `degraded`, `degrade_reason`.

    `memory_report` (`None` = no record) gets the run's memory record
    (`region_host.record_scope`: opened around the service call AND the answer,
    so a failing answer makes the record `failed`; `whole_region` recorded).

    # Raises
    `ValueError` for the refusals in the module notes and for a generated image that
    is not exactly the region's size; `Fibo2Canceled` when `should_cancel()` turned
    true; whatever `service.generate` raises.
    """
    from PIL import Image

    wire = normalize_fibo2_params(params, require_prompt=True)
    if reference_pngs:
        raise ValueError(f"{_OWNER}: поле «reference_lens»: модель принимает только саму область, получено референсов: {len(reference_pngs)}")
    region_rgb = decode_image_rgb(image_png)
    height, width = region_rgb.shape[:2]
    validate_region_size(width, height)
    # Checks the mode and the size, and answers every non-zero pixel as 255.
    binary_mask = decode_mask(mask_png, expected_hw=(height, width))
    mask_u8 = _mask_values(mask_png)
    if wire.whole_region:
        require_solid_mask(binary_mask)
        source = region_rgb
    elif (mask_u8 >= MASK_THRESHOLD).any():
        source = grey_out(region_rgb, mask_u8)
    else:
        raise ValueError(f"{_OWNER}: маска пуста — нечего менять. Закрасьте область изменения или включите режим «без маски».")
    seed = wire.seed if wire.seed is not None else secrets.randbits(32)
    sinks = progress_sinks(progress_callback, should_cancel)
    sinks.prepare()
    request = Fibo2Request(instruction=wire.prompt, image=Image.fromarray(source, "RGB"), seed=seed)
    log.info("%s: правка области %dx%d, сид %d, %s", _OWNER, width, height, seed, "вся область" if wire.whole_region else "по маске")
    # The record's outcome is the request's: the scope spans the answer too.
    with region_host.record_scope(memory_report, whole_region=wire.whole_region, canceled=Fibo2Canceled) as scope:
        result = service.generate(request, wire.options, observer=sinks.observer, step_callback=sinks.on_step, load_progress=sinks.on_read, memory_report=scope)
        return edit_answer(result, width=width, height=height, encoder_mode=result.applied.encoder_mode, ae_dtype=AE_DTYPE, owner=_OWNER)
