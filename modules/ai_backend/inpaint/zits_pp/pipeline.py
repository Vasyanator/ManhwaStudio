"""
File: modules/ai_backend/inpaint/zits_pp/pipeline.py

Purpose:
One ZITS++ inference over a prepared working square: line prior (LSM-HAWP),
masked position encoding and edge/line completion (TSR at 256) on the whole
square, then high-resolution structure (E-NMS + SSU) and texture restoration
(FTR) on its top-left extent (the region plus its per-axis padding). Square
image + mask in, the generated extent out; fitting, padding and the final
composite belong to the caller (`service.py` over `inpaint.mask_region`).

Main responsibilities:
- `run_working` - the whole model pass on one (S, S) working square,
  answering its extent;
- `restore_structure` - the E-NMS + SSU path from the 256 TSR maps to the
  extent;
- `detect_line_map` - the 256 x 256 line prior from the masked image.

Notes:
- Ported from stablecabal/gyre `gyre/pipeline/inpainting/zitspp_pipeline.py`
  (`ZitsPPPipeline.__call__`, `lsm_hasp_inference`; commit
  a824b122ac64c54710761e0211d8f25e4b60bdf8), itself derived from
  ewrfcas/ZITS-PlusPlus `test.py` and `trainers/pl_trainers.py`; licensed
  under the Apache License, Version 2.0 (see `LICENSE` in this directory).
- Modified (Apache-2.0 §4(b)):
  - numpy / cv2 arrays instead of gyre's image helpers (`gyre.images`), and
    the resampling of upstream `test.py` + `dataset/dataloader.py`
    (`InpaintingDataset`, ZITS-PlusPlus commit
    de8dd48b17aedd15824842adb7bcca7535daba84) instead of gyre's lanczos /
    kornia one: images resized with `INTER_AREA` to shrink, the 256 mask
    area-resized then `> 0`, the line detector's input resized BEFORE the
    hole is greyed with a nearest-neighbour 512 mask (gyre greyed first), and
    the structure maps brought to full size with `F.interpolate(bilinear)`;
    no kornia or diffusers import;
  - the 512 floor and the padding are the caller's (`mask_region`: the image
    and the mask mirror-padded to a square multiple of 32), not
    gyre's mid-grey constant pad with a masked border; the final crop is the
    caller's too;
  - the SSU and the FTR run on a top-left extent of the square (each side a
    multiple of 32, at least 512: gyre's per-axis floor) instead of the
    whole square: the 256 TSR maps are cropped to the cells the extent
    needs plus a margin before the SSU, resampled on the whole square's
    grid, and the image, mask and MPE are cropped to the extent; an extent
    equal to the square is the upstream computation;
  - the Sobel gradients (`np.float` there), the `rgb2gray` helper,
    `gradientx*` / `abs_pos` / `size_ratio` / `H` batch entries are dropped:
    the 512 FTR (`use_gradient: False`) never reads them;
  - the line map is drawn with integer pixel ends (`int()` truncation, as
    gyre) through cv2 `LINE_AA` with a per-line maximum, as gyre;
  - `obj_removal` is not offered (the masked-image line pass only, as gyre);
  - debug image logging (`VisualRecord`) dropped; inputs validated.
"""

from __future__ import annotations

import logging
from typing import TYPE_CHECKING

from . import config as cfg

if TYPE_CHECKING:
    import numpy as np
    import torch

    from ..lsm_hawp.detector import WireframeDetector
    from .weights import ZitsPpNetworks

log = logging.getLogger(__name__)


def _resize_to(arr: np.ndarray, side: int) -> np.ndarray:
    """Resize `arr` (H, W[, C]) to `side` x `side`: `INTER_AREA` to shrink, `INTER_LINEAR` otherwise (upstream `resize`)."""
    import cv2

    height, width = int(arr.shape[0]), int(arr.shape[1])
    if (height, width) == (side, side):
        return arr.copy()
    inter = cv2.INTER_AREA if height > side and width > side else cv2.INTER_LINEAR
    return cv2.resize(arr, (side, side), interpolation=inter)


def _image_tensor(image_rgb: np.ndarray, device: torch.device | str) -> torch.Tensor:
    """(H, W, 3) uint8 RGB -> (1, 3, H, W) float32 in -1..1 on `device`."""
    import numpy as np
    import torch

    arr = np.ascontiguousarray(image_rgb, dtype=np.float32) / 127.5 - 1.0
    return torch.from_numpy(arr).permute(2, 0, 1).unsqueeze(0).to(device)


def _mask_tensor(mask_u8: np.ndarray, device: torch.device | str) -> torch.Tensor:
    """(H, W) uint8 0 / 255 -> (1, 1, H, W) float32 0 / 1 on `device`."""
    import numpy as np
    import torch

    arr = (mask_u8 > 0).astype(np.float32)
    return torch.from_numpy(arr).unsqueeze(0).unsqueeze(0).to(device)


def detect_line_map(detector: WireframeDetector, image_rgb: np.ndarray, mask_u8: np.ndarray,
                    device: torch.device | str) -> np.ndarray:
    """The (256, 256) float32 line prior in 0..1 of a working square.

    As upstream `test.py` / `wf_inference_test`: the image is resized to the
    detector's 512 x 512 (`INTER_AREA` to shrink), the mask with nearest
    neighbour, the hole filled with mid-grey (127.5) and the result normalized
    by the LCNN statistics; lines scoring above `LINE_SCORE_THRESHOLD` are
    drawn anti-aliased, each line's coverage combined with the others by
    maximum.
    """
    import cv2
    import numpy as np
    import torch

    from ..lsm_hawp import model_config as hawp_cfg

    size = cfg.LINE_DETECTOR_SIZE
    image_512 = _resize_to(image_rgb, size).astype(np.float32)
    mask_512 = cv2.resize(mask_u8, (size, size), interpolation=cv2.INTER_NEAREST)
    masked = np.where((mask_512 > 0)[..., None], np.float32(127.5), image_512).astype(np.float32)
    mean = np.asarray(hawp_cfg.LCNN_MEAN, dtype=np.float32)
    std = np.asarray(hawp_cfg.LCNN_STD, dtype=np.float32)
    normalized = (masked - mean) / std
    batch = torch.from_numpy(np.ascontiguousarray(normalized)).permute(2, 0, 1).unsqueeze(0).to(device)

    output = detector(batch)
    side = cfg.TSR_SIZE
    line_map = np.zeros((side, side), dtype=np.uint8)
    if int(output["num_proposals"]) == 0:
        log.debug("ZITS++ line prior: no line detected")
        return line_map.astype(np.float32)
    lines = output["lines_pred"].detach().cpu().numpy()
    scores = output["lines_score"].detach().cpu().numpy()
    drawn = 0
    for line, score in zip(lines, scores, strict=True):
        if score <= cfg.LINE_SCORE_THRESHOLD:
            continue
        x1, y1, x2, y2 = (int(line[0] * side), int(line[1] * side), int(line[2] * side), int(line[3] * side))
        stroke = np.zeros_like(line_map)
        cv2.line(stroke, (x1, y1), (x2, y2), 255, 1, cv2.LINE_AA)
        np.maximum(line_map, stroke, out=line_map)
        drawn += 1
    log.debug("ZITS++ line prior: %d of %d lines above %.2f", drawn, len(scores), cfg.LINE_SCORE_THRESHOLD)
    return line_map.astype(np.float32) / 255.0


def _ssu_doublings(side: int) -> int:
    """How many line-map SSU doublings a `side` square takes (upstream: double while twice the size still fits)."""
    count, size = 0, cfg.TSR_SIZE
    while size * 2 <= side:
        size *= 2
        count += 1
    return count


def restore_structure(networks: ZitsPpNetworks, edge_256: torch.Tensor, line_256: torch.Tensor, side: int,
                      extent_hw: tuple[int, int]) -> tuple[torch.Tensor, torch.Tensor]:
    """Bring the TSR's (1, 1, 256, 256) edge and line maps of a `side` square to the `extent_hw` region.

    As upstream on the whole square: the line map doubles through the SSU while
    twice its size fits the side; the edge map is thinned (E-NMS on the whole
    256 map) and doubled once; all three maps are resampled bilinearly onto the
    side and every edge pixel at or above `EDGE_NMS_SWITCH` takes the thinned
    value. Only the cells the region needs (plus `SSU_CROP_MARGIN`) go through
    the SSU (`mask_region.structure_crop`), and each resample keeps the whole
    square's sampling grid (`mask_region.resample_to_extent`); an extent equal
    to the square runs the uncropped upstream path. Answers the edge and line
    maps, (1, 1, extent_h, extent_w) each.

    Raises `ValueError` for a side under `MIN_WORKING_SIZE` (the loop would not
    run) and for an extent outside `1..side`.
    """
    import torch

    from ..mask_region import resample_to_extent, structure_crop
    from .vendor.nms import get_nms

    if side < cfg.MIN_WORKING_SIZE:
        raise ValueError(f"ZITS++: the working side must be >= {cfg.MIN_WORKING_SIZE}, got {side}")
    tsr = cfg.TSR_SIZE
    rows, cols = structure_crop(extent_hw, side, tsr, cfg.SSU_CROP_MARGIN)
    doublings = _ssu_doublings(side)
    line_pred = line_256[:, :, :rows, :cols]
    for _ in range(doublings):
        line_pred = networks.structure_upsample(line_pred)[0]
        line_pred = torch.sigmoid((line_pred + 2) * 2)
    # Upstream recomputes the NMS of the 256 edge map on every pass, so the thinned edge
    # map is doubled exactly once whatever the side.
    edge_pred_nms = get_nms(edge_256, binary_threshold=cfg.NMS_BINARY_THRESHOLD)[:, :, :rows, :cols]
    edge_pred_nms = networks.structure_upsample(edge_pred_nms)[0]
    edge_pred_nms = torch.sigmoid((edge_pred_nms + 2) * 2)
    edge_pred_nms = resample_to_extent(edge_pred_nms, tsr * 2, side, extent_hw)

    edge_pred = resample_to_extent(edge_256[:, :, :rows, :cols], tsr, side, extent_hw)
    strong = edge_pred >= cfg.EDGE_NMS_SWITCH
    edge_pred[strong] = edge_pred_nms[strong]
    line_pred = resample_to_extent(line_pred, tsr * 2 ** doublings, side, extent_hw)
    return edge_pred, line_pred


def run_working(networks: ZitsPpNetworks, detector: WireframeDetector, image_rgb: np.ndarray,
                mask_u8: np.ndarray, extent_hw: tuple[int, int], device: torch.device | str) -> np.ndarray:
    """Inpaint one working square's top-left `extent_hw` region; answers it as (extent_h, extent_w, 3) uint8 RGB.

    `image_rgb` (S, S, 3) uint8 and `mask_u8` (S, S) uint8 0 / 255 with
    S >= `MIN_WORKING_SIZE` and a multiple of `PAD_MOD`; `extent_hw` each side
    a multiple of `PAD_MOD` within `MIN_WORKING_SIZE..S`. The line prior, the
    MPE and the TSR see the whole square (the TSR's 32 x 32 token grid is
    fixed); the SSU and the FTR run only on the region. Pixels outside the mask
    are the input's own (the network's raw output is used only inside). An
    extent of (S, S) is the upstream whole-square pass.

    Raises `ValueError` for malformed inputs and when the mask leaves no
    known pixel (see `position_encoding`).
    """
    import numpy as np
    import torch

    from .vendor.position_encoding import load_masked_position_encoding

    _require_square(image_rgb, mask_u8)
    side = int(image_rgb.shape[0])
    extent_h, extent_w = (int(v) for v in extent_hw)
    if not all(cfg.MIN_WORKING_SIZE <= v <= side and v % cfg.PAD_MOD == 0 for v in (extent_h, extent_w)):
        raise ValueError(
            f"ZITS++: the extent must be multiples of {cfg.PAD_MOD} within {cfg.MIN_WORKING_SIZE}..{side}, got {extent_h}x{extent_w}"
        )

    with torch.no_grad():
        # Priors at the TSR size: the image area-downscaled, the mask covering every
        # 256-pixel that touches the hole (gyre: any coverage counts as hole).
        image_256 = _resize_to(image_rgb, cfg.TSR_SIZE)
        coverage_256 = _resize_to((mask_u8 > 0).astype(np.float32), cfg.TSR_SIZE)
        mask_256 = np.where(coverage_256 > 0, np.uint8(255), np.uint8(0)).astype(np.uint8)
        line_256 = detect_line_map(detector, image_rgb, mask_u8, device)

        # The MPE grid is the whole square's (isotropic rings); the region takes its crop.
        rel_pos, direct = load_masked_position_encoding(mask_u8)
        rel_pos = rel_pos[:extent_h, :extent_w]
        direct = direct[:extent_h, :extent_w]

        image_t = _image_tensor(image_rgb[:extent_h, :extent_w], device)
        mask_t = _mask_tensor(mask_u8[:extent_h, :extent_w], device)
        image_256_t = _image_tensor(image_256, device)
        mask_256_t = _mask_tensor(mask_256, device)
        line_256_t = torch.from_numpy(line_256).unsqueeze(0).unsqueeze(0).to(device)

        edge_pred, line_pred = networks.edgeline_tsr(image_256_t, line_256_t, masks=mask_256_t)
        line_pred = line_256_t * (1 - mask_256_t) + line_pred * mask_256_t
        edge_pred, line_pred = restore_structure(networks, edge_pred, line_pred, side, (extent_h, extent_w))

        batch = {
            "image": image_t,
            "mask": mask_t,
            "edge": edge_pred,
            "line": line_pred,
            "rel_pos": torch.from_numpy(rel_pos.astype(np.int64)).unsqueeze(0).to(device),
            "direct": torch.from_numpy(direct.astype(np.int64)).unsqueeze(0).to(device),
        }
        prediction = networks.ftr(batch)
        combined = image_t * (1 - mask_t) + prediction * mask_t
        combined = (torch.clamp(combined, -1, 1) + 1) / 2

    out = combined[0].permute(1, 2, 0).cpu().numpy() * 255.0
    return np.ascontiguousarray(np.clip(np.round(out), 0, 255).astype(np.uint8))


def _require_square(image_rgb: np.ndarray, mask_u8: np.ndarray) -> None:
    """Refuse anything but an (S, S, 3) uint8 image and an (S, S) uint8 mask with a valid side S."""
    import numpy as np

    if not isinstance(image_rgb, np.ndarray) or image_rgb.dtype != np.uint8 or image_rgb.ndim != 3 or image_rgb.shape[2] != 3:
        raise ValueError(f"ZITS++: expected an (S, S, 3) uint8 image, got {getattr(image_rgb, 'shape', None)}")
    side = int(image_rgb.shape[0])
    if int(image_rgb.shape[1]) != side:
        raise ValueError(f"ZITS++: the working image must be square, got {image_rgb.shape[0]}x{image_rgb.shape[1]}")
    if side < cfg.MIN_WORKING_SIZE or side % cfg.PAD_MOD != 0:
        raise ValueError(f"ZITS++: the working side must be >= {cfg.MIN_WORKING_SIZE} and a multiple of {cfg.PAD_MOD}, got {side}")
    if not isinstance(mask_u8, np.ndarray) or mask_u8.dtype != np.uint8 or mask_u8.shape != (side, side):
        raise ValueError(f"ZITS++: expected an ({side}, {side}) uint8 mask, got {getattr(mask_u8, 'shape', None)}")
