"""
File: modules/ai_backend/inpaint/zits/vendor/upsample.py

Purpose:
The ZITS structure upsampler (SSU): doubles a 1-channel edge or line map.

Key declarations:
- `StructureUpsampling` - (B, 1, H, W) in, `(x, x2)` out where `x` is the
  (B, 1, 2H, 2W) upsampled map as logits (ZITS applies
  `sigmoid((x + 2) * 2)`) and `x2` the training-only downsampled check.

Notes:
- Ported from DQiaole/ZITS_inpainting `src/models/upsample.py`
  (commit 6f4a47bb03bfb82a4860fc55ae0719ab0db8f6eb), licensed under the Apache
  License, Version 2.0 (see `LICENSE` in this directory).
- Modified: type hints and docstrings only. Module and parameter names are
  unchanged: they are the checkpoint keys.
"""

from __future__ import annotations

import torch
import torch.nn.functional as F
from torch import nn


class StructureUpsampling(nn.Module):
    """Bilinear x2 upsampling refined by a small convolution stack."""

    def __init__(self) -> None:
        super().__init__()

        self.convs = nn.Sequential(nn.ReflectionPad2d(3),
                                   nn.Conv2d(1, 64, kernel_size=7, stride=1, padding=0),
                                   nn.ReLU(inplace=True),
                                   nn.Conv2d(64, 64, kernel_size=3, stride=1, padding=1),
                                   nn.ReLU(inplace=True),
                                   nn.Conv2d(64, 64, kernel_size=3, stride=1, padding=1),
                                   nn.ReLU(inplace=True),
                                   nn.Conv2d(64, 1, kernel_size=3, stride=1, padding=1))
        self.out = nn.Sequential(nn.Conv2d(1, 32, kernel_size=4, stride=2, padding=1),
                                 nn.ReLU(inplace=True),
                                 nn.Conv2d(32, 1, kernel_size=3, stride=1, padding=1))

    def forward(self, line: torch.Tensor) -> tuple[torch.Tensor, torch.Tensor]:
        """Upsample `line` (B, 1, H, W); see the file header for the answer."""
        x = line
        x = F.interpolate(x, scale_factor=2, mode='bilinear', align_corners=False)
        x = self.convs(x)
        x2 = self.out(x)

        return x, x2
