"""
File: modules/ai_backend/inpaint/zits_pp/vendor/van.py

Purpose:
The Visual Attention Network block (large-kernel attention) that the ZITS++
FTR generator inserts around its encoder and decoder stages.

Key declarations:
- `VANBlock` - BN + large-kernel attention + BN + conv MLP, each with a
  learned layer scale and a residual;
- `Mlp`, `LKA`, `Attention` - its parts.

Notes:
- Ported from stablecabal/gyre `gyre/pipeline/inpainting/zitspp/van.py`
  (commit a824b122ac64c54710761e0211d8f25e4b60bdf8), itself from
  ewrfcas/ZITS-PlusPlus `networks/van.py`; licensed under the Apache License,
  Version 2.0 (see `LICENSE` in `zits_pp/`).
- Modified:
  - no `timm` dependency: `trunc_normal_` is `torch.nn.init.trunc_normal_`
    (same distribution; it only seeds weights the checkpoint overwrites), and
    the stochastic-depth `DropPath` is gone because inference builds every
    block with `drop_path=0.`, where upstream used `nn.Identity` too; a
    non-zero `drop_path` is a `ValueError`;
  - the identical `_init_weights` methods of `Mlp` and `VANBlock` are one
    module function, `_init_van_weights`;
  - commented-out upstream alternatives in `VANBlock.forward` dropped;
  - file header, type hints and docstrings added.
  The computation, module and parameter names (checkpoint keys) are unchanged.
"""

from __future__ import annotations

import math
from collections.abc import Callable

import torch
import torch.nn as nn


def _init_van_weights(m: nn.Module) -> None:
    """Upstream random initialization of the VAN parts (overwritten by every checkpoint load)."""
    if isinstance(m, nn.Linear):
        nn.init.trunc_normal_(m.weight, std=.02)
        if m.bias is not None:
            nn.init.constant_(m.bias, 0)
    elif isinstance(m, nn.LayerNorm):
        nn.init.constant_(m.bias, 0)
        nn.init.constant_(m.weight, 1.0)
    elif isinstance(m, nn.Conv2d):
        fan_out = m.kernel_size[0] * m.kernel_size[1] * m.out_channels
        fan_out //= m.groups
        m.weight.data.normal_(0, math.sqrt(2.0 / fan_out))
        if m.bias is not None:
            m.bias.data.zero_()


class Mlp(nn.Module):
    """Two 3 x 3 convolutions with an activation between them."""

    def __init__(self, in_features: int, hidden_features: int | None = None, out_features: int | None = None,
                 act_layer: Callable[[], nn.Module] = nn.GELU, drop: float = 0.) -> None:
        super().__init__()
        out_features = out_features or in_features
        hidden_features = hidden_features or in_features
        self.fc1 = nn.Conv2d(in_features, hidden_features, 3, 1, 1)
        self.act = act_layer()
        self.fc2 = nn.Conv2d(hidden_features, out_features, 3, 1, 1)
        self.drop = nn.Dropout(drop)
        self.apply(_init_van_weights)

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        """Apply the MLP to `x` (B, C, H, W)."""
        x = self.fc1(x)
        x = self.act(x)
        x = self.drop(x)
        x = self.fc2(x)
        return self.drop(x)


class LKA(nn.Module):
    """Large-kernel attention: depthwise conv, dilated depthwise conv, 1 x 1 conv, multiplied into the input."""

    def __init__(self, dim: int, kernel_size: int = 21, dilation: int = 3) -> None:
        super().__init__()
        self.conv0 = nn.Conv2d(dim, dim, 2*dilation-1, padding=dilation-1, groups=dim)
        self.conv_spatial = nn.Conv2d(dim, dim, math.ceil(kernel_size / dilation), stride=1,
                                      padding=math.ceil((kernel_size - dilation - 1) / 2), groups=dim,
                                      dilation=dilation)
        self.conv1 = nn.Conv2d(dim, dim, 1)

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        """Gate `x` by its large-kernel attention map."""
        u = x.clone()
        attn = self.conv0(x)
        attn = self.conv_spatial(attn)
        attn = self.conv1(attn)

        return u * attn


class Attention(nn.Module):
    """1 x 1 projection, activation, `LKA`, 1 x 1 projection, plus a residual."""

    def __init__(self, d_model: int, kernel_size: int = 21, dilation: int = 3,
                 act_layer: Callable[[], nn.Module] = nn.GELU) -> None:
        super().__init__()

        self.proj_1 = nn.Conv2d(d_model, d_model, 1)
        self.activation = act_layer()
        self.spatial_gating_unit = LKA(d_model, kernel_size=kernel_size, dilation=dilation)
        self.proj_2 = nn.Conv2d(d_model, d_model, 1)

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        """Apply the attention to `x` (B, C, H, W)."""
        shorcut = x.clone()
        x = self.proj_1(x)
        x = self.activation(x)
        x = self.spatial_gating_unit(x)
        x = self.proj_2(x)
        return x + shorcut


class VANBlock(nn.Module):
    """One VAN block; `drop_path` must be 0 (inference only, see the file header)."""

    def __init__(self, dim: int, mlp_ratio: float = 1., drop: float = 0., drop_path: float = 0.,
                 act_layer: Callable[[], nn.Module] = nn.GELU, kernel_size: int = 21, dilation: int = 3) -> None:
        super().__init__()
        if drop_path != 0.:
            raise ValueError(f"VANBlock: stochastic depth is training-only, got drop_path={drop_path}")
        self.norm1 = nn.BatchNorm2d(dim)
        self.attn = Attention(dim, kernel_size=kernel_size, dilation=dilation, act_layer=act_layer)
        self.drop_path = nn.Identity()

        self.norm2 = nn.BatchNorm2d(dim)
        mlp_hidden_dim = int(dim * mlp_ratio)
        self.mlp = Mlp(in_features=dim, hidden_features=mlp_hidden_dim, act_layer=act_layer, drop=drop)
        layer_scale_init_value = 1e-2
        self.layer_scale_1 = nn.Parameter(
            layer_scale_init_value * torch.ones((dim)), requires_grad=True)
        self.layer_scale_2 = nn.Parameter(
            layer_scale_init_value * torch.ones((dim)), requires_grad=True)

        self.apply(_init_van_weights)

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        """Apply the block to `x` (B, C, H, W)."""
        x = x + self.drop_path(self.layer_scale_1.unsqueeze(-1).unsqueeze(-1) * self.attn(self.norm1(x)))
        return x + self.drop_path(self.layer_scale_2.unsqueeze(-1).unsqueeze(-1) * self.mlp(self.norm2(x)))
