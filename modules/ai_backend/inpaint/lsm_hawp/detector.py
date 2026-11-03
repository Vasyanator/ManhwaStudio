"""
File: modules/ai_backend/inpaint/lsm_hawp/detector.py

Purpose:
The LSM-HAWP wireframe (line segment) detector used as the line prior of ZITS
and ZITS++: a normalized 3-channel image in, line segments with scores out.
Inference only, fp32.

Main responsibilities:
- `WireframeDetector` - the network (hourglass backbone + line verification
  head) and its single-image inference (`forward`);
- `build_hg` - the backbone from `model_config`;
- `non_maximum_suppression`, `get_junctions` - junction decoding.

Key declarations:
- `WireframeDetector.forward(images)` -> dict with `lines_pred` (L, 4) as
  `x1, y1, x2, y2` in 0..1 of the input width / height, `lines_score` (L,),
  `juncs_pred` (J, 2), `juncs_score` (J,), `num_proposals` (int). An image
  without junctions or candidate lines answers empty tensors and
  `num_proposals == 0`.

Notes:
- Ported from DQiaole/ZITS_inpainting `src/lsm_hawp/detector.py`
  (commit 6f4a47bb03bfb82a4860fc55ae0719ab0db8f6eb), licensed under the Apache
  License, Version 2.0 (see `LICENSE` in this directory). The same file is in
  ewrfcas/ZITS-PlusPlus `trainers/lsm_hawp/detector.py` byte for byte.
- Modified:
  - configuration from `model_config` constants instead of a `yacs` tree;
  - `__init__()` replaces `__init__(is_cuda=True)`: no hard `.cuda()`
    buffer, the module is always built on the CPU (float32); the caller places
    the loaded module (`loader.build_detector`, through the ROCm transfer
    seam);
  - `forward` validates its input (a (1, 3, H, W) float32 tensor on the
    detector's device, the module in eval mode) and raises `ValueError`
    otherwise; the batch-size `assert` is part of that check;
  - the blanket `except Exception` that turned ANY failure into an empty result
    is removed: the two legitimate empty cases (no junction above the
    threshold, no candidate line between junctions) are explicit guards that
    answer empty tensors, and every other error propagates;
  - the empty answer holds empty tensors instead of empty lists;
  - inference runs under `torch.no_grad()`;
  - the training-only members (`loss`, `train_step`, the dynamic sampling
    counts and output caps) are dropped (none is in the checkpoint);
  - `pooling` reshapes with `DIM_LOI` / `N_PTS0` instead of the literals 128 /
    32 (the same values);
  - `torch.meshgrid` gets `indexing="ij"` (its former default, now explicit);
  - the junction NMS map is computed once and reused for `get_junctions`
    (upstream recomputed the identical value); the upstream literals 0.008,
    300 and 0.05 are named module constants;
  - the junction scores are named `junc_scores` instead of `_`; type hints and
    docstrings added. Module, parameter and buffer names are unchanged
    (checkpoint keys, including the `tspan` buffer).
"""

from __future__ import annotations

import logging

import numpy as np
import torch
import torch.nn.functional as F
from torch import nn

from . import model_config as cfg
from .multi_task_head import MultitaskHead
from .stacked_hg import Bottleneck2D, HourglassNet

log = logging.getLogger(__name__)

# Junction heat threshold of the junction proposal count, and the line score below
# which a verified line is dropped (upstream literals).
_JUNCTION_THRESHOLD = 0.008
_MAX_JUNCTIONS = 300
_LINE_SCORE_MIN = 0.05


def build_hg() -> HourglassNet:
    """Build the stacked-hourglass backbone from the `model_config` constants."""
    num_feats = cfg.OUT_FEATURE_CHANNELS // 2
    head_size = cfg.HEAD_SIZE
    num_class = sum(size for group in head_size for size in group)
    model = HourglassNet(
        input_channel=3,
        block=Bottleneck2D,
        inplanes=cfg.HG_INPLANES,
        num_feats=num_feats,
        depth=cfg.HG_DEPTH,
        head=lambda c_in, c_out: MultitaskHead(c_in, c_out, head_size=head_size),
        num_stacks=cfg.HG_NUM_STACKS,
        num_blocks=cfg.HG_NUM_BLOCKS,
        num_classes=num_class)

    model.out_feature_channels = cfg.OUT_FEATURE_CHANNELS

    return model


def non_maximum_suppression(a: torch.Tensor) -> torch.Tensor:
    """Keep only the 3x3 local maxima of the heat map `a` (C, H, W); other cells become 0."""
    ap = F.max_pool2d(a, 3, stride=1, padding=1)
    mask = (a == ap).float().clamp(min=0.0)
    return a * mask


def get_junctions(jloc: torch.Tensor, joff: torch.Tensor, topk: int = 300, th: float = 0) -> tuple[torch.Tensor, torch.Tensor]:
    """Decode the `topk` strongest junctions of `jloc` (1, H, W) with sub-cell offsets `joff` (2, H, W).

    Returns `(junctions (K, 2) as x, y in feature-map cells, scores (K,))`, keeping
    only scores above `th`.
    """
    height, width = jloc.size(1), jloc.size(2)
    jloc = jloc.reshape(-1)
    joff = joff.reshape(2, -1)

    scores, index = torch.topk(jloc, k=topk)
    y = (index // width).float() + torch.gather(joff[1], 0, index) + 0.5
    x = (index % width).float() + torch.gather(joff[0], 0, index) + 0.5

    junctions = torch.stack((x, y)).t()

    return junctions[scores > th], scores[scores > th]


class WireframeDetector(nn.Module):
    """The LSM-HAWP wireframe detector, built on the CPU in float32.

    The input of `forward` is ONE image as a (1, 3, H, W) float32 tensor on the
    detector's device: RGB in 0..255 normalized with `model_config.LCNN_MEAN` /
    `LCNN_STD` (the trained size is `model_config.INPUT_SIZE` square; H and W
    must be divisible by 64). Weights are loaded and the module is placed on
    its device by the caller (`loader.build_detector`); `forward` refuses to
    run in training mode.
    """

    def __init__(self) -> None:
        super(WireframeDetector, self).__init__()
        self.backbone = build_hg()

        self.n_pts0 = cfg.N_PTS0
        self.n_pts1 = cfg.N_PTS1
        self.dim_loi = cfg.DIM_LOI
        self.dim_fc = cfg.DIM_FC
        self.use_residual = cfg.USE_RESIDUAL
        # Sample positions along a line (0..1); a persistent buffer, so it is a checkpoint key.
        self.register_buffer('tspan', torch.linspace(0, 1, self.n_pts0)[None, None, :])

        self.fc1 = nn.Conv2d(cfg.OUT_FEATURE_CHANNELS, self.dim_loi, 1)
        self.pool1d = nn.MaxPool1d(self.n_pts0 // self.n_pts1, self.n_pts0 // self.n_pts1)
        self.fc2 = nn.Sequential(
            nn.Linear(self.dim_loi * self.n_pts1, self.dim_fc),
            nn.ReLU(inplace=True),
            nn.Linear(self.dim_fc, self.dim_fc),
            nn.ReLU(inplace=True),
            nn.Linear(self.dim_fc, 1),
        )

    def pooling(self, features_per_image: torch.Tensor, lines_per_im: torch.Tensor) -> torch.Tensor:
        """Score every line of `lines_per_im` (L >= 1, 4) by bilinear sampling `features_per_image` (DIM_LOI, H, W).

        Returns the logits (L,).
        """
        h, w = features_per_image.size(1), features_per_image.size(2)
        U, V = lines_per_im[:, :2], lines_per_im[:, 2:]
        sampled_points = U[:, :, None] * self.tspan + V[:, :, None] * (1 - self.tspan) - 0.5
        sampled_points = sampled_points.permute((0, 2, 1)).reshape(-1, 2)
        px, py = sampled_points[:, 0], sampled_points[:, 1]
        px0 = px.floor().clamp(min=0, max=w - 1)
        py0 = py.floor().clamp(min=0, max=h - 1)
        px1 = (px0 + 1).clamp(min=0, max=w - 1)
        py1 = (py0 + 1).clamp(min=0, max=h - 1)
        px0l, py0l, px1l, py1l = px0.long(), py0.long(), px1.long(), py1.long()

        xp = ((features_per_image[:, py0l, px0l] * (py1 - py) * (px1 - px) + features_per_image[:, py1l, px0l] * (
                py - py0) * (px1 - px) + features_per_image[:, py0l, px1l] * (py1 - py) * (
                       px - px0) + features_per_image[:, py1l, px1l] * (py - py0) * (px - px0)).reshape(
            self.dim_loi, -1, self.n_pts0)
              ).permute(1, 0, 2)

        xp = self.pool1d(xp)
        features_per_line = xp.view(-1, self.n_pts1 * self.dim_loi)
        logits = self.fc2(features_per_line).flatten()
        return logits

    def forward(self, images: torch.Tensor) -> dict[str, torch.Tensor | int]:
        """Detect the wireframe of one image; see the file header for the answer.

        Raises `ValueError` for an input that is not a (1, 3, H, W) float32 tensor on
        the detector's device, or when the module is in training mode.
        """
        return self.forward_test(images)

    def _require_input(self, images: torch.Tensor) -> None:
        """Refuse an input outside the `forward` contract (see the class docstring)."""
        if self.training:
            raise ValueError("LSM-HAWP detector is in training mode; call eval() before inference")
        if not isinstance(images, torch.Tensor):
            raise ValueError(f"LSM-HAWP detector expects a torch.Tensor, got {type(images).__name__}")
        if images.ndim != 4 or images.shape[0] != 1 or images.shape[1] != 3:
            raise ValueError(f"LSM-HAWP detector expects a (1, 3, H, W) tensor, got {tuple(images.shape)}")
        if images.dtype != torch.float32:
            raise ValueError(f"LSM-HAWP detector runs in float32, got {images.dtype}")
        if images.device != self.tspan.device:
            raise ValueError(f"LSM-HAWP input is on {images.device}, the detector on {self.tspan.device}")

    def _empty_answer(self, device: torch.device) -> dict[str, torch.Tensor | int]:
        """The answer of an image without a line: empty tensors, `num_proposals == 0`."""
        return {
            'lines_pred': torch.zeros((0, 4), dtype=torch.float32, device=device),
            'lines_score': torch.zeros((0,), dtype=torch.float32, device=device),
            'juncs_pred': torch.zeros((0, 2), dtype=torch.float32, device=device),
            'juncs_score': torch.zeros((0,), dtype=torch.float32, device=device),
            'num_proposals': 0,
        }

    @torch.no_grad()
    def forward_test(self, images: torch.Tensor) -> dict[str, torch.Tensor | int]:
        """The inference body of `forward` (same contract)."""
        self._require_input(images)
        device = images.device

        outputs, features = self.backbone(images)

        loi_features = self.fc1(features)
        output = outputs[0]
        md_pred = output[:, :3].sigmoid()
        dis_pred = output[:, 3:4].sigmoid()
        res_pred = output[:, 4:5].sigmoid()
        jloc_pred = output[:, 5:7].softmax(1)[:, 1:]
        joff_pred = output[:, 7:9].sigmoid() - 0.5

        if self.use_residual:
            lines_pred = self.proposal_lines_new(md_pred[0], dis_pred[0], res_pred[0]).view(-1, 4)
        else:
            lines_pred = self.proposal_lines_new(md_pred[0], dis_pred[0], None).view(-1, 4)

        jloc_pred_nms = non_maximum_suppression(jloc_pred[0])
        topK = min(_MAX_JUNCTIONS, int((jloc_pred_nms > _JUNCTION_THRESHOLD).float().sum().item()))
        # Upstream reached the empty answer here through an exception (a min over an
        # empty dimension); the guard keeps that answer without hiding real failures.
        if topK == 0:
            log.debug("LSM-HAWP: no junction above %s", _JUNCTION_THRESHOLD)
            return self._empty_answer(device)

        juncs_pred, junc_scores = get_junctions(jloc_pred_nms, joff_pred[0], topk=topK)
        dis_junc_to_end1, idx_junc_to_end1 = torch.sum((lines_pred[:, :2] - juncs_pred[:, None]) ** 2, dim=-1).min(0)
        dis_junc_to_end2, idx_junc_to_end2 = torch.sum((lines_pred[:, 2:] - juncs_pred[:, None]) ** 2, dim=-1).min(0)

        idx_junc_to_end_min = torch.min(idx_junc_to_end1, idx_junc_to_end2)
        idx_junc_to_end_max = torch.max(idx_junc_to_end1, idx_junc_to_end2)

        iskeep = (idx_junc_to_end_min < idx_junc_to_end_max)
        # idx_lines_for_junctions: [n_line', 2], the start and end junction index of every kept line
        idx_lines_for_junctions = torch.unique(torch.cat((idx_junc_to_end_min[iskeep, None],
                                                          idx_junc_to_end_max[iskeep, None]), dim=1), dim=0)
        # Upstream: an exception in `pooling` (reshape of zero elements); same guard reason.
        if idx_lines_for_junctions.shape[0] == 0:
            log.debug("LSM-HAWP: %d junctions, no candidate line between them", int(juncs_pred.shape[0]))
            return self._empty_answer(device)

        # [n_line', 4]
        lines_adjusted = torch.cat((juncs_pred[idx_lines_for_junctions[:, 0]],
                                    juncs_pred[idx_lines_for_junctions[:, 1]]), dim=1)
        scores = self.pooling(loi_features[0], lines_adjusted).sigmoid()

        lines_final = lines_adjusted[scores > _LINE_SCORE_MIN]
        score_final = scores[scores > _LINE_SCORE_MIN]

        juncs_final = juncs_pred[idx_lines_for_junctions.unique()]
        juncs_score = junc_scores[idx_lines_for_junctions.unique()]

        sx = 1 / output.size(3)
        sy = 1 / output.size(2)

        lines_final[:, 0] *= sx
        lines_final[:, 1] *= sy
        lines_final[:, 2] *= sx
        lines_final[:, 3] *= sy

        juncs_final[:, 0] *= sx
        juncs_final[:, 1] *= sy

        return {
            'lines_pred': lines_final,
            'lines_score': score_final,
            'juncs_pred': juncs_final,
            'juncs_score': juncs_score,
            'num_proposals': int(lines_adjusted.size(0)),
        }

    def proposal_lines_new(self, md_maps: torch.Tensor, dis_maps: torch.Tensor, residual_maps: torch.Tensor | None, scale: float = 5.0) -> torch.Tensor:
        """Propose one line per pixel (three with residuals) from the attraction-field maps.

        `md_maps` (3, H, W) and `dis_maps` (1, H, W) are in 0..1; `residual_maps`
        (1, H, W) or `None`. Returns (K, H, W, 4) endpoints `x1, y1, x2, y2` in
        feature-map cells, K = 3 with residuals, else 1.
        """
        device = md_maps.device
        sign_pad = torch.tensor([-1, 0, 1], device=device, dtype=torch.float32).reshape(3, 1, 1)

        if residual_maps is None:
            dis_maps_new = dis_maps.repeat((1, 1, 1))
        else:
            dis_maps_new = dis_maps.repeat((3, 1, 1)) + sign_pad * residual_maps.repeat((3, 1, 1))
        height, width = md_maps.size(1), md_maps.size(2)
        _y = torch.arange(0, height, device=device).float()
        _x = torch.arange(0, width, device=device).float()

        y0, x0 = torch.meshgrid(_y, _x, indexing="ij")
        md_ = (md_maps[0] - 0.5) * np.pi * 2
        st_ = md_maps[1] * np.pi / 2
        ed_ = -md_maps[2] * np.pi / 2

        cs_md = torch.cos(md_)
        ss_md = torch.sin(md_)

        cs_st = torch.cos(st_).clamp(min=1e-3)
        ss_st = torch.sin(st_).clamp(min=1e-3)

        cs_ed = torch.cos(ed_).clamp(min=1e-3)
        ss_ed = torch.sin(ed_).clamp(max=-1e-3)

        y_st = ss_st / cs_st
        y_ed = ss_ed / cs_ed

        x_st_rotated = (cs_md - ss_md * y_st)[None] * dis_maps_new * scale
        y_st_rotated = (ss_md + cs_md * y_st)[None] * dis_maps_new * scale

        x_ed_rotated = (cs_md - ss_md * y_ed)[None] * dis_maps_new * scale
        y_ed_rotated = (ss_md + cs_md * y_ed)[None] * dis_maps_new * scale

        x_st_final = (x_st_rotated + x0[None]).clamp(min=0, max=width - 1)
        y_st_final = (y_st_rotated + y0[None]).clamp(min=0, max=height - 1)

        x_ed_final = (x_ed_rotated + x0[None]).clamp(min=0, max=width - 1)
        y_ed_final = (y_ed_rotated + y0[None]).clamp(min=0, max=height - 1)

        lines = torch.stack((x_st_final, y_st_final, x_ed_final, y_ed_final)).permute((1, 2, 3, 0))

        return lines
