"""
File: modules/ai_backend/inpaint/edit_engine/dit_math.py

Purpose:
The stateless math of a flow-matching DiT with 4-axis rope: the sinusoidal
timestep embedding, the rope rotation matrices and the RMS norm + rope step of
query and key.

Key declarations:
- `TIMESTEP_DIM`
- `timestep_embedding(t, dim, max_period)`
- `rope(pos, dim, theta)`, `rope_embed(ids, axes_dim, theta)`
- `rmsnorm_rope(x, scale, freqs, eps)`

Notes:
- Ported from black-forest-labs/flux-3-image-klein `src/flux3/dit.py`
  (commit e53f4ea), Copyright 2026 Black Forest Labs, Inc., licensed under the
  Apache License, Version 2.0 (see `LICENSE` in this directory).
- Modified:
  - `rope_embed` takes `axes_dim` and `theta` instead of module constants;
  - `rmsnorm_rope` disables autocast for the tensor's own device type instead
    of a hard-coded `"cuda"` (same effect on CUDA/HIP, no warning on CPU).
- Torch is imported at module level: only torch-side components import this.
"""

from __future__ import annotations

import math
from collections.abc import Sequence

import torch
from torch import Tensor

#: Width of the sinusoidal timestep embedding fed to the time MLPs.
TIMESTEP_DIM = 256


def timestep_embedding(t: Tensor, dim: int = TIMESTEP_DIM, max_period: int = 10000) -> Tensor:
    """Sinusoidal embedding `[cos, sin]` of `1000 * t` (`t` shape `[L]`), in `t`'s dtype."""
    t = 1000.0 * t
    half = dim // 2
    freqs = torch.exp(-math.log(max_period) * torch.arange(half, device=t.device, dtype=torch.float32) / half)
    args = t[:, None].float() * freqs[None]
    return torch.cat([torch.cos(args), torch.sin(args)], dim=-1).to(t)


def rope(pos: Tensor, dim: int, theta: float) -> Tensor:
    """Rotation matrices `[..., n, dim // 2, 2, 2]` (float32) of one rope axis, computed in float64."""
    scale = torch.arange(0, dim, 2, dtype=torch.float64, device=pos.device) / dim
    out = torch.einsum("...n,d->...nd", pos, 1.0 / (theta**scale))
    out = torch.stack([torch.cos(out), -torch.sin(out), torch.sin(out), torch.cos(out)], dim=-1)
    return out.reshape(*out.shape[:-1], 2, 2).float()


def rope_embed(ids: Tensor, axes_dim: Sequence[int], theta: float) -> Tensor:
    """ids `(B, L, n_axes)` -> rotation matrices `(B, 1, L, head_dim // 2, 2, 2)`, outside autocast."""
    with torch.autocast(device_type=ids.device.type, enabled=False):
        emb = torch.cat([rope(ids[..., i], axes_dim[i], theta) for i in range(len(axes_dim))], dim=-3)
    return emb.unsqueeze(1)


def rmsnorm_rope(x: Tensor, scale: Tensor, freqs: Tensor, eps: float = 1e-6) -> Tensor:
    """RMS-normalize `x (B, H, L, D)` by `scale [D]` and rotate it by `freqs`, in float32; returns `x.dtype`."""
    with torch.autocast(device_type=x.device.type, enabled=False):
        b, h, length, d = x.shape
        x_f = x.float()
        x_norm = x_f * x_f.pow(2).mean(-1, keepdim=True).add(eps).rsqrt() * scale.float()
        x_r, freqs = x_norm.reshape(b, h, length, d // 2, 1, 2), freqs.float()
        rotated = freqs[..., 0] * x_r[..., 0] + freqs[..., 1] * x_r[..., 1]
        return rotated.reshape(b, h, length, d).to(x.dtype)
