"""
File: modules/ai_backend/inpaint/zits_pp/vendor/nms.py

Purpose:
Edge non-maximum suppression (E-NMS) in pure torch: thins a predicted edge
probability map and binarizes it, before each structure-upsampling step of the
high-resolution path.

Key declarations:
- `get_nms(edge_pred, binary_threshold)` - (B, 1, H, W) edge map in 0..1 ->
  a thinned 0 / 1 map of the same shape.

Notes:
- Ported from stablecabal/gyre `gyre/pipeline/inpainting/zitspp_nms.py`
  (commit a824b122ac64c54710761e0211d8f25e4b60bdf8), itself
  ewrfcas/ZITS-PlusPlus `trainers/nms_torch.py`; licensed under the Apache
  License, Version 2.0 (see `LICENSE` in `zits_pp/`). This is the pure-torch
  port; the upstream `nms_temp` path that loads a prebuilt `solve_csa.so` is
  NOT vendored.
- Modified: `torch.meshgrid(..., indexing="ij")` (its former default, now
  explicit), the meshgrid built on the edge map's device; file header, type
  hints and docstrings added. The computation is unchanged.
- `grad_torch` takes a CPU round trip through `numpy.gradient` (upstream).
"""

from __future__ import annotations

import numpy as np
import torch
import torch.nn.functional as F


def conv_tri_torch(image: torch.Tensor, r: int) -> torch.Tensor:
    """Separable triangle filter of radius `r` over (B, 1, H, W), zero-padded (Dollar's `convTri`)."""
    if r <= 1:
        p = 12 / r / (r + 2) - 2
        f = np.array([[1, p, 1]]) / (2 + p)
        r = 1
    else:
        f = np.array([list(range(1, r + 1)) + [r + 1] + list(range(r, 0, -1))]) / (r + 1) ** 2
    f = torch.tensor(f, dtype=image.dtype, device=image.device)[None, None, ...]
    image = F.pad(image, (r, r, r, r), mode='constant')
    return F.conv2d(F.conv2d(image, f, stride=1), f.permute(0, 1, 3, 2), stride=1)


def grad_torch(image: torch.Tensor) -> tuple[torch.Tensor, torch.Tensor]:
    """`numpy.gradient` of each (B, 1, H, W) map; answers `(d/dx, d/dy)` on the input's device and dtype."""
    image_np = image.cpu().numpy()
    oy, ox = [], []
    for bi in range(image.shape[0]):
        oy_, ox_ = np.gradient(image_np[bi, 0])
        oy.append(torch.from_numpy(oy_))
        ox.append(torch.from_numpy(ox_))
    oy = torch.stack(oy, dim=0).unsqueeze(1).to(device=image.device, dtype=image.dtype)
    ox = torch.stack(ox, dim=0).unsqueeze(1).to(device=image.device, dtype=image.dtype)
    return ox, oy


def interp_torch(edge: torch.Tensor, h: int, w: int, cos_o: torch.Tensor, sin_o: torch.Tensor) -> list[torch.Tensor]:
    """Sample `edge` one pixel along and against the orientation (`cos_o`, `sin_o`); answers the two maps."""
    grid_h = torch.arange(h, dtype=torch.float32, device=edge.device)
    grid_w = torch.arange(w, dtype=torch.float32, device=edge.device)
    grid_y, grid_x = torch.meshgrid(grid_h, grid_w, indexing="ij")
    interp_res = []
    for d in [-1, 1]:
        grid_y_ = torch.clamp(grid_y + d * sin_o, 0, h)
        grid_y_ = (grid_y_ / h - 0.5) * 2
        grid_x_ = torch.clamp(grid_x + d * cos_o, 0, w)
        grid_x_ = (grid_x_ / w - 0.5) * 2
        grid = torch.stack([grid_x_, grid_y_], dim=-1)
        interp_res_ = F.grid_sample(edge, grid, mode='bilinear', align_corners=False)
        interp_res.append(interp_res_)

    return interp_res


def nms_torch(edge: torch.Tensor, ori: torch.Tensor, m: float, h: int, w: int) -> torch.Tensor:
    """Suppress every non-zero edge pixel weaker (times `m`) than either neighbour along its orientation `ori`."""
    nms = edge.clone()
    mask = (edge != 0)
    mask = mask.to(torch.float32)
    cos_o = torch.cos(ori)
    sin_o = torch.sin(ori)
    interp_maps = interp_torch(edge, h, w, cos_o, sin_o)
    edgem = edge * m
    for interp_map in interp_maps:
        nms[edgem < interp_map] = 0
    return edge * (1 - mask) + nms * mask


def get_nms(edge_pred: torch.Tensor, binary_threshold: int = 55) -> torch.Tensor:
    """Thin and binarize `edge_pred` (B, 1, H, W) in 0..1.

    `binary_threshold` is on the 0..255 scale: a thinned value above it
    becomes 1, the rest 0.
    """
    edge_pred = conv_tri_torch(edge_pred, r=1)
    edge_pred2 = conv_tri_torch(edge_pred, r=5)
    oxt, oyt = grad_torch(edge_pred2)
    oxxt, _ = grad_torch(oxt)
    oxyt, oyyt = grad_torch(oyt)
    orit = torch.arctan(oyyt * torch.sign(-oxyt) / (oxxt + 1e-5)) % np.pi
    orit = orit.squeeze(1)
    m, h, w = 1.001, int(edge_pred.shape[2]), int(edge_pred.shape[3])
    edges_nms = nms_torch(edge_pred, orit, m, h, w)
    edges_nms = torch.round(edges_nms * 255)
    edges_nms[edges_nms > binary_threshold] = 255
    edges_nms[edges_nms <= binary_threshold] = 0
    return edges_nms / 255.
