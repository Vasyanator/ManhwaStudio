"""
File: modules/ai_backend/inpaint/lsm_hawp/multi_task_head.py

Purpose:
The per-task output heads of the LSM-HAWP hourglass: one small conv branch per
output map, concatenated along the channel axis.

Key declarations:
- `MultitaskHead`

Notes:
- Ported from DQiaole/ZITS_inpainting `src/lsm_hawp/multi_task_head.py`
  (commit 6f4a47bb03bfb82a4860fc55ae0719ab0db8f6eb), licensed under the Apache
  License, Version 2.0 (see `LICENSE` in this directory).
- Modified: `head_size` is a tuple of tuples (`model_config.HEAD_SIZE`); the
  `assert` on the class count is a `ValueError` (asserts vanish under `-O`); type
  hints and docstrings added. Module and parameter names are unchanged
  (checkpoint keys).
"""

from __future__ import annotations

import torch
import torch.nn as nn


class MultitaskHead(nn.Module):
    """One `conv3x3 -> ReLU -> conv1x1` branch per output channel group.

    `head_size` lists the channel count of every output group (flattened in
    order); the forward output has `num_class` channels.

    Raises `ValueError` when `num_class` differs from the total of `head_size`.
    """

    def __init__(self, input_channels: int, num_class: int, head_size: tuple[tuple[int, ...], ...]) -> None:
        super(MultitaskHead, self).__init__()

        flat_sizes = [size for group in head_size for size in group]
        if num_class != sum(flat_sizes):
            raise ValueError(f"LSM-HAWP head: num_class {num_class} != sum of head sizes {sum(flat_sizes)}")

        m = int(input_channels / 4)
        heads = []
        for output_channels in flat_sizes:
            heads.append(
                nn.Sequential(
                    nn.Conv2d(input_channels, m, kernel_size=3, padding=1),
                    nn.ReLU(inplace=True),
                    nn.Conv2d(m, output_channels, kernel_size=1),
                )
            )
        self.heads = nn.ModuleList(heads)

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        """Run every head on `x` (N, C, H, W) and concatenate the outputs on dim 1."""
        return torch.cat([head(x) for head in self.heads], dim=1)
