"""
File: modules/ai_backend/inpaint/zits/vendor/single_image.py

Purpose:
The ZITS single-image inference body: priors (Canny edges, LSM-HAWP lines,
masked positional encoding) and TSR structure restoration at 256 on the
padded working square, then structure upsampling and the FTR forward on the
square's top-left extent (the region plus its per-axis padding). One square
working image in, the predicted extent out (not composited).

Key declarations:
- `ZitsNetworks` - the four loaded networks;
- `inpaint_working(nets, image, mask, extent_hw, device)` - the whole
  forward: priors and TSR on the padded square, SSU and FTR on its
  top-left extent;
- `restore_structure` - the SSU path from the 256 TSR maps to the extent;
- `load_masked_position_encoding` - the MPE inputs from the mask;
- `wireframe_line_map` - the 256 x 256 line prior from LSM-HAWP;
- `resize_square` - the authors' resize rule.

Notes:
- Ported from DQiaole/ZITS_inpainting `single_image_test.py` (functions
  `load_masked_position_encoding`, `resize`, `to_tensor`, `load_image`,
  `wf_inference_test`, `test`; commit 6f4a47bb03bfb82a4860fc55ae0719ab0db8f6eb),
  licensed under the Apache License, Version 2.0 (see `LICENSE` in this
  directory).
- Modified:
  - arrays in, array out: no file reading or writing, no `argparse`, no
    seeding, no stitching; the input is already square (the service pads it),
    so the center crop of `load_image` is gone, and `resize` became
    `resize_square`;
  - the SSU and the FTR run on a top-left extent of the square instead of
    the whole square (`inpaint_working`, `restore_structure`): the TSR maps
    are cropped to the cells the extent needs plus a margin before the SSU,
    resampled on the whole square's grid, and the image, mask and MPE are
    cropped to the extent; an extent equal to the square is the upstream
    computation;
  - the device is an argument (upstream: CUDA device 0 everywhere) and every
    network runs in float32 (upstream ran the TSR in half precision);
  - `to_tensor` is a local numpy -> torch conversion with torchvision's
    `to_tensor` semantics for the types used here (uint8 / 255, float kept),
    so torchvision is not needed;
  - `load_masked_position_encoding`: refuses (ValueError) a mask that covers
    every pixel of the 256 grid, where upstream's border-growing loop never
    terminates; the unused `abs_pos` output is dropped; `np.float` (removed
    from numpy) is `np.float64`;
  - `wf_inference_test` runs only the masked forward (the unmasked forward fed
    only the object-removal branch, which ZITS inpainting does not use) and
    clips the line end points to the map like that branch did (unclipped, an
    end point exactly on the far edge indexed outside the map);
  - the result is rounded and clipped to uint8 (upstream truncated with
    `.int()`) and the known pixels are composited by the caller;
  - type hints, docstrings, logging; names of the configuration values come
    from `zits/config.py`.
"""

from __future__ import annotations

import logging
from dataclasses import dataclass

import cv2
import numpy as np
import torch
import torch.nn.functional as F

from .. import config as cfg
from ...lsm_hawp import model_config as hawp_cfg
from ...lsm_hawp.detector import WireframeDetector
from .ftr_model import FtrInpainter
from .sampling import SampleEdgeLineLogits
from .tsr_model import EdgeLineGPT256RelBCE
from .upsample import StructureUpsampling

log = logging.getLogger(__name__)

# The MPE border-direction filters (upstream literals).
_D_FILTERS = (
    np.array([[1, 1, 0], [1, 1, 0], [0, 0, 0]], dtype=np.float32),
    np.array([[0, 0, 0], [1, 1, 0], [1, 1, 0]], dtype=np.float32),
    np.array([[0, 1, 1], [0, 1, 1], [0, 0, 0]], dtype=np.float32),
    np.array([[0, 0, 0], [0, 1, 1], [0, 1, 1]], dtype=np.float32),
)
# The masked image the line detector sees has 127.5 in the hole (upstream: "the mask
# value of lcnn is 127.5").
_LCNN_HOLE_VALUE = 127.5


@dataclass(frozen=True)
class ZitsNetworks:
    """The four ZITS networks, loaded, in eval mode, float32, on one device."""

    tsr: EdgeLineGPT256RelBCE
    structure_upsample: StructureUpsampling
    ftr: FtrInpainter
    wireframe: WireframeDetector


def resize_square(img: np.ndarray, side: int) -> np.ndarray:
    """Resize `img` to `side` x `side`: `INTER_AREA` when shrinking both sides, else `INTER_LINEAR`."""
    imgh, imgw = img.shape[0:2]
    if imgh > side and imgw > side:
        inter = cv2.INTER_AREA
    else:
        inter = cv2.INTER_LINEAR
    return cv2.resize(img, (side, side), interpolation=inter)


def _to_tensor(arr: np.ndarray) -> torch.Tensor:
    """torchvision `to_tensor` for the types used here: (H, W[, C]) -> (C, H, W) float32; uint8 is divided by 255."""
    if arr.ndim == 2:
        arr = arr[:, :, None]
    tensor = torch.from_numpy(np.ascontiguousarray(arr.transpose(2, 0, 1)))
    if tensor.dtype == torch.uint8:
        return tensor.to(torch.float32).div(255.0)
    return tensor.to(torch.float32)


def load_masked_position_encoding(mask: np.ndarray) -> tuple[np.ndarray, np.ndarray]:
    """The MPE inputs of `mask` (H, W) uint8 0 / 255.

    Computed on the `STR_SIZE` grid by growing the known area into the hole one
    ring per step: `rel_pos` (H, W) int32 is the ring index scaled to
    `0..REL_POS_NUM - 1`, `direct` (H, W, 4) int32 the four border directions;
    both are resized back with `INTER_NEAREST` and zero outside the hole.

    Raises `ValueError` when the hole covers the whole `STR_SIZE` grid (no known
    pixel to grow from).
    """
    ones_filter = np.ones((3, 3), dtype=np.float32)
    str_size = cfg.STR_SIZE
    pos_num = cfg.REL_POS_NUM

    ori_mask = mask.copy()
    ori_h, ori_w = ori_mask.shape[0:2]
    ori_mask = ori_mask / 255
    mask = cv2.resize(mask, (str_size, str_size), interpolation=cv2.INTER_AREA)
    mask[mask > 0] = 255
    if np.all(mask > 0):
        raise ValueError(
            f"ZITS: the mask covers the whole image at the {str_size}x{str_size} structure grid; "
            "it needs some unmasked pixels around the hole"
        )
    h, w = mask.shape[0:2]
    mask3 = mask.copy()
    mask3 = 1. - (mask3 / 255.0)
    pos = np.zeros((h, w), dtype=np.int32)
    direct = np.zeros((h, w, 4), dtype=np.int32)
    i = 0
    # Terminates: at least one known pixel exists (checked above), so every step grows
    # the known area by a ring until it covers the grid.
    while np.sum(1 - mask3) > 0:
        i += 1
        mask3_ = cv2.filter2D(mask3, -1, ones_filter)
        mask3_[mask3_ > 0] = 1
        sub_mask = mask3_ - mask3
        pos[sub_mask == 1] = i

        for channel, d_filter in enumerate(_D_FILTERS):
            m = cv2.filter2D(mask3, -1, d_filter)
            m[m > 0] = 1
            m = m - mask3
            direct[m == 1, channel] = 1

        mask3 = mask3_

    rel_pos = pos / (str_size / 2)  # to 0~1 maybe larger than 1
    rel_pos = (rel_pos * pos_num).astype(np.int32)
    rel_pos = np.clip(rel_pos, 0, pos_num - 1)

    if ori_w != w or ori_h != h:
        rel_pos = cv2.resize(rel_pos, (ori_w, ori_h), interpolation=cv2.INTER_NEAREST)
        rel_pos[ori_mask == 0] = 0
        direct = cv2.resize(direct, (ori_w, ori_h), interpolation=cv2.INTER_NEAREST)
        direct[ori_mask == 0, :] = 0

    return rel_pos, direct


def wireframe_line_map(wireframe: WireframeDetector, image_512: torch.Tensor, mask_512: torch.Tensor, size: int, mask_th: float) -> torch.Tensor:
    """The (1, 1, size, size) line map in 0..1 that LSM-HAWP sees in the masked image.

    `image_512` (1, 3, 512, 512) RGB in 0..1 and `mask_512` (1, 1, 512, 512) in
    0..1 on the detector's device. The hole is filled with the LCNN grey value,
    the image normalized with the LCNN statistics, and every detected line
    scoring above `mask_th` is drawn anti-aliased. An image without a line
    answers an empty map. Detector failures propagate.
    """
    import skimage.draw

    device = image_512.device
    lcnn_mean = torch.tensor(hawp_cfg.LCNN_MEAN, dtype=torch.float32, device=device).reshape(1, 3, 1, 1)
    lcnn_std = torch.tensor(hawp_cfg.LCNN_STD, dtype=torch.float32, device=device).reshape(1, 3, 1, 1)
    with torch.no_grad():
        images = image_512 * 255.
        masks = F.interpolate(mask_512, size=(images.shape[2], images.shape[3]), mode='nearest')
        masked_images = images * (1 - masks) + torch.ones_like(images) * masks * _LCNN_HOLE_VALUE
        masked_images = (masked_images - lcnn_mean) / lcnn_std

        output_masked = wireframe(masked_images)

    lmap = np.zeros((size, size))
    num_proposals = int(output_masked['num_proposals'])
    drawn = 0
    if num_proposals > 0:
        lines_masked = output_masked['lines_pred'].detach().cpu().numpy()
        scores_masked = output_masked['lines_score'].detach().cpu().numpy()
        for line, score in zip(lines_masked, scores_masked):
            if score <= mask_th:
                continue
            # Detector order is x1, y1, x2, y2 in 0..1; skimage wants (row, col).
            end_points = np.clip([line[1] * size, line[0] * size, line[3] * size, line[2] * size], 0, size - 1)
            r0, c0, r1, c1 = (int(v) for v in end_points)
            rr, cc, value = skimage.draw.line_aa(r0, c0, r1, c1)
            lmap[rr, cc] = np.maximum(lmap[rr, cc], value)
            drawn += 1
    log.debug("ZITS lines: %d proposals, %d drawn above %.2f", num_proposals, drawn, mask_th)

    lmap = np.clip(lmap * 255, 0, 255).astype(np.uint8)
    return _to_tensor(lmap).unsqueeze(0).to(device)


def _ssu_doublings(side: int) -> int:
    """How many SSU doublings take the 256 TSR maps to at least `side` (upstream: double while smaller)."""
    count, size = 0, cfg.STR_SIZE
    while size < side:
        size *= 2
        count += 1
    return count


def restore_structure(upsample: StructureUpsampling, edge_256: torch.Tensor, line_256: torch.Tensor, side: int,
                      extent_hw: tuple[int, int]) -> tuple[torch.Tensor, torch.Tensor]:
    """Bring the TSR's (1, 1, 256, 256) edge and line maps of a `side` square to the `extent_hw` region.

    As upstream on the whole square: SSU doublings (`sigmoid((x + 2) * 2)` after
    each) until the maps reach at least `side`, then bilinear onto the side.
    Only the cells the region needs (plus `SSU_CROP_MARGIN`) go through the SSU
    (`mask_region.structure_crop`), and the final resample keeps the whole
    square's sampling grid (`mask_region.resample_to_extent`); an extent equal
    to the square runs the uncropped upstream path. Answers two
    (1, 1, extent_h, extent_w) maps in 0..1.
    """
    from ...mask_region import resample_to_extent, structure_crop

    if side == cfg.STR_SIZE:
        # No SSU and no resample upstream; the extent of a 256 square is the square.
        return edge_256, line_256
    rows, cols = structure_crop(extent_hw, side, cfg.STR_SIZE, cfg.SSU_CROP_MARGIN)
    edge_pred = edge_256[:, :, :rows, :cols]
    line_pred = line_256[:, :, :rows, :cols]
    doublings = _ssu_doublings(side)
    for _ in range(doublings):
        edge_pred = upsample(edge_pred)[0]
        edge_pred = torch.sigmoid((edge_pred + 2) * 2)

        line_pred = upsample(line_pred)[0]
        line_pred = torch.sigmoid((line_pred + 2) * 2)

    full = cfg.STR_SIZE * 2 ** doublings
    return (
        resample_to_extent(edge_pred, full, side, extent_hw),
        resample_to_extent(line_pred, full, side, extent_hw),
    )


def inpaint_working(nets: ZitsNetworks, image: np.ndarray, mask: np.ndarray, extent_hw: tuple[int, int],
                    device: torch.device | str) -> np.ndarray:
    """Run ZITS on one padded working square and answer its top-left `extent_hw` region.

    `image` (S, S, 3) uint8 RGB and `mask` (S, S) uint8 0 / 255 (255 = hole),
    with S >= `STR_SIZE` and a multiple of 8; `extent_hw` the region the
    texture stage (FTR) runs on: each side a multiple of 8 within
    `STR_SIZE..S`. The priors (Canny, LSM-HAWP lines, MPE) and the TSR see the
    whole square (the TSR's 32 x 32 token grid is fixed); the SSU and the FTR
    run only on the region. Answers the (extent_h, extent_w, 3) uint8 RGB
    prediction for every pixel of the region; the caller keeps the known ones.
    An extent of (S, S) is the upstream whole-square forward.

    Raises `ValueError` for a non-square or too small input, an invalid
    extent, and a hole that covers the whole structure grid
    (`load_masked_position_encoding`).
    """
    from skimage.color import rgb2gray
    from skimage.feature import canny

    side = int(image.shape[0])
    if image.shape[:2] != (side, side) or mask.shape != (side, side):
        raise ValueError(f"ZITS: expected a square image and mask, got {image.shape} and {mask.shape}")
    if side < cfg.STR_SIZE or side % 8 != 0:
        raise ValueError(f"ZITS: the working side must be >= {cfg.STR_SIZE} and a multiple of 8, got {side}")
    extent_h, extent_w = (int(v) for v in extent_hw)
    if not all(cfg.STR_SIZE <= v <= side and v % 8 == 0 for v in (extent_h, extent_w)):
        raise ValueError(f"ZITS: the extent must be multiples of 8 within {cfg.STR_SIZE}..{side}, got {extent_h}x{extent_w}")

    str_size = cfg.STR_SIZE
    img_256 = resize_square(image, str_size)
    mask_256 = cv2.resize(mask, (str_size, str_size), interpolation=cv2.INTER_AREA)
    mask_256[mask_256 > 0] = 255
    mask_512 = cv2.resize(mask, (cfg.LINE_INPUT_SIZE, cfg.LINE_INPUT_SIZE), interpolation=cv2.INTER_AREA)
    mask_512[mask_512 > 0] = 255

    gray_256 = rgb2gray(img_256)
    edge_256 = canny(gray_256, sigma=cfg.CANNY_SIGMA, mask=None).astype(np.float64)

    img_512 = resize_square(image, cfg.LINE_INPUT_SIZE)

    # The MPE grid is the whole square's (isotropic rings); the region takes its crop.
    rel_pos, direct = load_masked_position_encoding(mask)
    rel_pos = rel_pos[:extent_h, :extent_w]
    direct = direct[:extent_h, :extent_w]

    image_t = _to_tensor(image[:extent_h, :extent_w]).unsqueeze(0).to(device)
    # Normalized to -1..1 for the TSR (torchvision normalize with mean = std = 0.5).
    img_256_t = (_to_tensor(img_256).unsqueeze(0) - 0.5).div(0.5).to(device)
    mask_t = _to_tensor(mask[:extent_h, :extent_w]).unsqueeze(0).to(device)
    mask_256_t = _to_tensor(mask_256).unsqueeze(0).to(device)
    mask_512_t = _to_tensor(mask_512).unsqueeze(0).to(device)
    edge_256_t = _to_tensor(edge_256).unsqueeze(0).to(device)
    img_512_t = _to_tensor(img_512).unsqueeze(0).to(device)
    rel_pos_t = torch.from_numpy(rel_pos.astype(np.int64)).unsqueeze(0).to(device)
    direct_t = torch.from_numpy(direct.astype(np.int64)).unsqueeze(0).to(device)

    line_256_t = wireframe_line_map(nets.wireframe, img_512_t, mask_512_t, size=str_size, mask_th=cfg.LINE_MASK_TH)

    with torch.no_grad():
        edge_pred, line_pred = SampleEdgeLineLogits(
            nets.tsr, img_256_t, edge_256_t, line_256_t, mask_256_t,
            iterations=cfg.TSR_ITERATIONS, add_v=cfg.TSR_ADD_V, mul_v=cfg.TSR_MUL_V,
        )
        edge_pred, line_pred = restore_structure(nets.structure_upsample, edge_pred, line_pred, side, (extent_h, extent_w))

        predicted = nets.ftr(image_t, mask_t, edge_pred, line_pred, rel_pos_t, direct_t)

    out = predicted[0].permute(1, 2, 0).detach().cpu().numpy() * 255.0
    return np.ascontiguousarray(np.clip(np.round(out), 0, 255).astype(np.uint8))
