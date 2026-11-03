"""
File: modules/ai_backend/inpaint/zits/vendor/layers.py

Purpose:
Convolution building blocks of the ZITS structure encoder
(`lama.StructureEncoder`).

Key declarations:
- `GateConv` - gated (optionally transposed) convolution;
- `ResnetBlock` - reflection-padded residual block with BatchNorm, no final
  ReLU.

Notes:
- Ported from DQiaole/ZITS_inpainting `src/models/layers.py`
  (commit 6f4a47bb03bfb82a4860fc55ae0719ab0db8f6eb), licensed under the Apache
  License, Version 2.0 (see `LICENSE` in this directory).
- Modified:
  - `Conv` (unused by inference) is not vendored;
  - `ResnetBlock` drops its `use_spectral_norm` option and the `spectral_norm`
    helper: ZITS builds it with the default `False`, where the helper returned
    the convolution unchanged and the convolutions keep their bias, which is
    exactly what is built here;
  - type hints and docstrings added. Module, parameter and buffer names are
    unchanged: they are the checkpoint keys (`conv1.1.weight`, ...).
"""

from __future__ import annotations

import torch
from torch import nn


class GateConv(nn.Module):
    """Convolution producing `2 * out_channels`, half of which gates the other half (sigmoid)."""

    def __init__(self, in_channels: int, out_channels: int, kernel_size: int = 3, stride: int = 1, padding: int = 1, transpose: bool = False) -> None:
        super().__init__()
        self.out_channels = out_channels
        if transpose:
            self.gate_conv = nn.ConvTranspose2d(in_channels, out_channels * 2,
                                                kernel_size=kernel_size,
                                                stride=stride, padding=padding)
        else:
            self.gate_conv = nn.Conv2d(in_channels, out_channels * 2,
                                       kernel_size=kernel_size,
                                       stride=stride, padding=padding)

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        """Convolve and gate: `features * sigmoid(gate)`."""
        x = self.gate_conv(x)
        (x, g) = torch.split(x, self.out_channels, dim=1)
        return x * torch.sigmoid(g)


class ResnetBlock(nn.Module):
    """Two 3x3 reflection-padded convolutions with BatchNorm and a residual add (no ReLU at the end).

    `out_dim` adds a 1x1 projection of the input first; `dilation` applies to the
    first convolution.
    """

    def __init__(self, input_dim: int, out_dim: int | None = None, dilation: int = 1) -> None:
        super().__init__()
        if out_dim is not None:
            self.proj = nn.Conv2d(in_channels=input_dim, out_channels=out_dim, kernel_size=1, bias=False)
        else:
            self.proj = None
            out_dim = input_dim

        self.conv1 = nn.Sequential(
            nn.ReflectionPad2d(dilation),
            nn.Conv2d(in_channels=out_dim, out_channels=out_dim, kernel_size=3, padding=0, dilation=dilation, bias=True),
        )
        self.bn1 = nn.BatchNorm2d(out_dim)
        self.act = nn.ReLU(True)

        self.conv2 = nn.Sequential(
            nn.ReflectionPad2d(1),
            nn.Conv2d(in_channels=out_dim, out_channels=out_dim, kernel_size=3, padding=0, dilation=1, bias=True),
        )
        self.bn2 = nn.BatchNorm2d(out_dim)

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        """Apply the block to (B, C, H, W); the shape is kept."""
        if self.proj is not None:
            x = self.proj(x)
        y = self.conv1(x)
        y = self.bn1(y.to(torch.float32))
        y = self.act(y)
        y = self.conv2(y)
        y = self.bn2(y.to(torch.float32))
        # No ReLU after the residual add (http://torch.ch/blog/2016/02/04/resnets.html).
        return x + y
