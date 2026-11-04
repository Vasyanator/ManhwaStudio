"""
File: modules/ai_backend/inpaint/qwen_image21/region.py

Purpose:
Qwen Image 2.1 Turbo as the cleaning tab's region editor (IPC `inpaint.qwen_image21`):
a region PNG, a mask PNG and up to nine reference PNGs in, the RAW generated region PNG
out. The model has no mask input, so the mask reaches it as a drawing: a red ring around
the mask's bounding box on the region, seen by the VAE and, with `region_to_encoder` on
(the default), the vision tower as `<image1>`. The ring is drawn either way. The
mask is also validated (non-empty, or solid under `whole_region`), and the client's
composite is what keeps the page outside the mask.

Key functions:
- `draw_mask_ring(region_rgb, mask_u8)`: the region with the ring drawn on it, and the
  ring's box, which the answer reports as `ring_box`;
- `edit_region_bytes(service, image_png, mask_png, reference_pngs, params, *,
  progress_callback, should_cancel, memory_report)` -> the answer dict;
- `progress_sinks(progress_callback, should_cancel)`: THE frame builder,
  `edit_engine.region_host.progress_sinks` bound to this model.

Progress frames, disk-read frames and the cancel checks are defined in
`edit_engine/region_host.py`. A raised `service.Qwen21Canceled` ends the run.

Notes:
- The seed: `params.seed` `null` draws `secrets.randbits(32)`; the answer echoes the
  seed that ran.
- Refusals before any weight is read: params, the region size, the mask (L8, the
  region's size, non-empty; solid under `whole_region`), the references (count,
  decodable; a size the rule cannot fit is the service's refusal, also before any load).
- Torch is reached only through the service; this module needs numpy and PIL.
"""

from __future__ import annotations

import logging
import secrets
from collections.abc import Callable, Mapping, Sequence
from typing import TYPE_CHECKING, Any

from ...runtime.large_models.run_report import MemoryReportSink
from ..edit_engine import region_host
from ..edit_engine.region_host import FILE_COMPONENTS, PHASE_LABELS, STAGE_PREPARE, ProgressCallback, ProgressSinks, decode_references, edit_answer
from ..region_imaging import decode_image_rgb, decode_mask, require_solid_mask
from .large_model import AE_DTYPE
from .params import MAX_EXTRA_REFERENCES, MODEL_NAME, Qwen21Request
from .service import Qwen21Canceled, Qwen21EditService
from .wire import normalize_qwen21_params, validate_region_size

if TYPE_CHECKING:
    import numpy as np

log = logging.getLogger(__name__)

#: Display name in the refusals, the log records and the cancel exception.
_OWNER = MODEL_NAME

#: Log labels of the progress stages (the client shows its own text per `stage`).
_LABELS: Mapping[str, str] = {STAGE_PREPARE: f"Подготовка {MODEL_NAME}", **PHASE_LABELS}

#: The ring's colour. The default prompt and the hints call it «the red rectangle».
RING_RGB = (255, 0, 0)

#: The frame side the two pixel sizes below hold at; they scale with the longer side.
_RING_REFERENCE_SIDE = 1024

#: Stroke width of the ring at the reference side, and its floor on a small frame.
_RING_STROKE_PX = 4
_RING_MIN_STROKE_PX = 2

#: How far the ring's OUTER edge lies from the mask's bounding box at the reference side,
#: and its floor. The stroke runs inward from that edge (stage 0 measured exactly this
#: drawing), so the floor keeps a clear pixel between the smallest stroke and the box.
_RING_MARGIN_PX = 6
_RING_MIN_MARGIN_PX = 3

#: `[x0, y0, x1, y1]`, in pixels of the region, ends exclusive.
RingBox = list[int]


def draw_mask_ring(region_rgb: np.ndarray, mask_u8: np.ndarray) -> tuple[np.ndarray, RingBox | None]:
    """A copy of `region_rgb` with the ring around the bounding box of `mask_u8 > 0`, and its box.

    The box is `[x0, y0, x1, y1]`, the ring's outer rectangle clamped to the frame, with
    exclusive ends, or `None` when nothing was drawn. This is the one owner of the ring's
    geometry: the client learns where the ring lies only from this box (`ring_box` in the
    answer), to keep a ring the model left in place out of the colour match.

    The stroke width is `max(2, round(4 * s))` and the outer edge lies
    `max(3, round(6 * s))` px from the box, with `s = max(width, height) / 1024`. The
    stroke lies wholly outside the box, so no mask pixel is ever touched, whatever the
    mask's shape, and the client's composite, which takes pixels only inside the mask,
    cannot carry the ring to the page.

    Clamped to the frame: the part of a side outside the frame is simply not there, a
    side wholly outside is not drawn, and the remaining sides run to the frame's edge.
    When no side fits, the mask reaches every edge and the copy is unchanged: the run
    then behaves as a whole-region run, with no drawing to steer the model.

    # Raises
    `ValueError` when the sizes differ or the mask is empty (`edit_region_bytes` refuses
    an empty mask first).
    """
    import numpy as np

    height, width = region_rgb.shape[:2]
    if tuple(mask_u8.shape) != (height, width):
        raise ValueError(f"{_OWNER}: маска {mask_u8.shape} не совпадает с областью {width}x{height}")
    inside = mask_u8 > 0
    rows = np.flatnonzero(inside.any(axis=1))
    columns = np.flatnonzero(inside.any(axis=0))
    if rows.size == 0:
        raise ValueError(f"{_OWNER}: маска пуста — обводить нечего")
    scale = max(width, height) / _RING_REFERENCE_SIDE
    stroke = max(_RING_MIN_STROKE_PX, round(_RING_STROKE_PX * scale))
    margin = max(_RING_MIN_MARGIN_PX, round(_RING_MARGIN_PX * scale))
    # Half-open outer rectangle: it may run past the frame on any side.
    top, bottom = int(rows[0]) - margin, int(rows[-1]) + margin + 1
    left, right = int(columns[0]) - margin, int(columns[-1]) + margin + 1
    ringed = region_rgb.copy()
    if top + stroke <= 0 and left + stroke <= 0 and bottom - stroke >= height and right - stroke >= width:
        log.info("%s: вокруг маски нет места для красной рамки, запуск идёт как по всей области", _OWNER)
        return ringed, None
    # The clamps are of the slices' ends: a side wholly outside the frame is an empty slice.
    across_top, across_bottom = max(top, 0), min(bottom, height)
    across_left, across_right = max(left, 0), min(right, width)
    ringed[across_top : max(top + stroke, 0), across_left:across_right] = RING_RGB
    ringed[min(bottom - stroke, height) : across_bottom, across_left:across_right] = RING_RGB
    ringed[across_top:across_bottom, across_left : max(left + stroke, 0)] = RING_RGB
    ringed[across_top:across_bottom, min(right - stroke, width) : across_right] = RING_RGB
    return ringed, [across_left, across_top, across_right, across_bottom]


def progress_sinks(progress_callback: ProgressCallback | None, should_cancel: Callable[[], bool] | None) -> ProgressSinks:
    """THE frame builder of a run (`region_host.progress_sinks` for this model)."""
    return region_host.progress_sinks(progress_callback, should_cancel, labels=_LABELS, file_components=FILE_COMPONENTS, canceled=Qwen21Canceled, owner=_OWNER)


def edit_region_bytes(
    service: Qwen21EditService,
    image_png: bytes,
    mask_png: bytes,
    reference_pngs: Sequence[bytes],
    params: Mapping[str, Any] | None,
    *,
    progress_callback: ProgressCallback | None = None,
    should_cancel: Callable[[], bool] | None = None,
    memory_report: MemoryReportSink | None = None,
) -> dict[str, Any]:
    """Edit one region; returns the `inpaint.qwen_image21` answer: `region_host.edit_answer` plus `ring_box`.

    `ring_box` is `draw_mask_ring`'s box, `None` for a whole-region run or when no side fit.

    `memory_report` (`None` = no record) gets the run's memory record
    (`region_host.record_scope`: opened around the service call AND the answer,
    so a failing answer makes the record `failed`; `whole_region` recorded).

    # Raises
    `ValueError` for the refusals in the module notes and for a generated image that
    is not exactly the region's size; `Qwen21Canceled` when `should_cancel()` turned
    true; whatever `service.generate` raises.
    """
    from PIL import Image

    wire = normalize_qwen21_params(params, require_prompt=True)
    region_rgb = decode_image_rgb(image_png)
    height, width = region_rgb.shape[:2]
    validate_region_size(width, height)
    mask_u8 = decode_mask(mask_png, expected_hw=(height, width))
    if wire.whole_region:
        require_solid_mask(mask_u8)
    elif not mask_u8.any():
        raise ValueError(f"{_OWNER}: маска пуста — нечего менять. Закрасьте область изменения или включите режим «без маски».")
    references = decode_references(reference_pngs, max_references=MAX_EXTRA_REFERENCES, owner=_OWNER)
    seed = wire.seed if wire.seed is not None else secrets.randbits(32)
    sinks = progress_sinks(progress_callback, should_cancel)
    sinks.prepare()
    # Drawn here, before the request exists: the AE, and with `region_to_encoder` the
    # tower and the encode cache's image digest, read `request.image`, so a different
    # ring is a different encode. A marks overlay is already baked into the PNG, so
    # the ring lies on top of it.
    model_input, ring_box = (region_rgb, None) if wire.whole_region else draw_mask_ring(region_rgb, mask_u8)
    request = Qwen21Request(instruction=wire.prompt, image=Image.fromarray(model_input, "RGB"), seed=seed, references=tuple(references))
    log.info("%s: правка области %dx%d, %d доп. референсов, сид %d, %s", _OWNER, width, height, len(references), seed, "вся область" if wire.whole_region else "по маске")
    # The record's outcome is the request's: the scope spans the answer too.
    with region_host.record_scope(memory_report, whole_region=wire.whole_region, canceled=Qwen21Canceled) as scope:
        result = service.generate(request, wire.options, observer=sinks.observer, step_callback=sinks.on_step, load_progress=sinks.on_read, memory_report=scope)
        return {**edit_answer(result, width=width, height=height, encoder_mode=result.applied.encoder_mode, ae_dtype=AE_DTYPE, owner=_OWNER), "ring_box": ring_box}
