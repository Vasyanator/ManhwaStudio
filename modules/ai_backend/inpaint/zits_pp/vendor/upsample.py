"""
File: modules/ai_backend/inpaint/zits_pp/vendor/upsample.py

Purpose:
The ZITS++ structure upsampler (SSU): doubles a one-channel structure map
(edges or lines) with a small learned refinement.

Key declarations:
- `StructureUpsampling4` - `forward(line)` -> `(x, x2)`: `x` the map at twice
  the input size (pre-sigmoid logits), `x2` a half-size auxiliary output the
  inference does not use.

Notes:
- Ported from stablecabal/gyre `gyre/pipeline/inpainting/zitspp/upsample.py`
  (commit a824b122ac64c54710761e0211d8f25e4b60bdf8), itself from
  ewrfcas/ZITS-PlusPlus `networks/upsample.py`; licensed under the Apache
  License, Version 2.0 (see `LICENSE` in `zits_pp/`).
- Modified: file header, type hints and docstrings added. The computation,
  module and parameter names (checkpoint keys) are unchanged.
"""

from __future__ import annotations

import torch
import torch.nn as nn
import torch.nn.functional as F


class StructureUpsampling4(nn.Module):
    """The SSU of the ZITS++ 512 model (`structure_upsample_class` of `last.yaml`)."""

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
        """Upsample a (B, 1, H, W) map to (B, 1, 2H, 2W) logits; also answer the auxiliary output."""
        x = line
        x = F.interpolate(x, scale_factor=2, mode='bilinear', align_corners=False)
        x = self.convs(x)
        x2 = self.out(x)

        return x, x2
