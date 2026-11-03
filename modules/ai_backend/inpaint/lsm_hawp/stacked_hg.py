"""
File: modules/ai_backend/inpaint/lsm_hawp/stacked_hg.py

Purpose:
The stacked-hourglass backbone of the LSM-HAWP wireframe detector (hourglass
network inserted in a pre-activated ResNet): image in, per-stack head outputs
plus the last stack's feature map out.

Key declarations:
- `Bottleneck2D` - the pre-activated residual block;
- `Hourglass` - one recursive hourglass;
- `HourglassNet` - the stacked network with intermediate supervision heads.

Notes:
- Ported from DQiaole/ZITS_inpainting `src/lsm_hawp/stacked_hg.py`
  (commit 6f4a47bb03bfb82a4860fc55ae0719ab0db8f6eb), licensed under the Apache
  License, Version 2.0 (see `LICENSE` in this directory). Upstream credits:
  (c) Nan Xue (HAWP), (c) Yichao Zhou (LCNN), (c) YANG, Wei.
- Modified: type hints and docstrings added; unused loop variables renamed to
  `_`; the upstream module docstring's "use lr=0.01" training note dropped. The computation, module and parameter
  names (checkpoint keys) are unchanged.
"""

from __future__ import annotations

from collections.abc import Callable

import torch
import torch.nn as nn
import torch.nn.functional as F


class Bottleneck2D(nn.Module):
    """Pre-activated bottleneck: `BN-ReLU-conv1x1`, `BN-ReLU-conv3x3`, `BN-ReLU-conv1x1` plus a residual.

    The output has `planes * expansion` channels; `downsample` adapts the
    residual when the input does not match.
    """

    expansion = 2

    def __init__(self, inplanes: int, planes: int, stride: int = 1, downsample: nn.Module | None = None) -> None:
        super(Bottleneck2D, self).__init__()

        self.bn1 = nn.BatchNorm2d(inplanes)
        self.conv1 = nn.Conv2d(inplanes, planes, kernel_size=1)
        self.bn2 = nn.BatchNorm2d(planes)
        self.conv2 = nn.Conv2d(planes, planes, kernel_size=3, stride=stride, padding=1)
        self.bn3 = nn.BatchNorm2d(planes)
        self.conv3 = nn.Conv2d(planes, planes * 2, kernel_size=1)
        self.relu = nn.ReLU(inplace=True)
        self.downsample = downsample
        self.stride = stride

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        """Apply the block to `x` (N, C, H, W)."""
        residual = x

        out = self.bn1(x)
        out = self.relu(out)
        out = self.conv1(out)

        out = self.bn2(out)
        out = self.relu(out)
        out = self.conv2(out)

        out = self.bn3(out)
        out = self.relu(out)
        out = self.conv3(out)

        if self.downsample is not None:
            residual = self.downsample(x)

        out += residual

        return out


class Hourglass(nn.Module):
    """One hourglass of `depth` levels: pool down, recurse, upsample (nearest, x2) and add the skip.

    The spatial size of the input must be divisible by `2 ** depth`.
    """

    def __init__(self, block: type[Bottleneck2D], num_blocks: int, planes: int, depth: int) -> None:
        super(Hourglass, self).__init__()
        self.depth = depth
        self.block = block
        self.hg = self._make_hour_glass(block, num_blocks, planes, depth)

    def _make_residual(self, block: type[Bottleneck2D], num_blocks: int, planes: int) -> nn.Sequential:
        """`num_blocks` blocks that keep `planes * expansion` channels."""
        layers = []
        for _ in range(0, num_blocks):
            layers.append(block(planes * block.expansion, planes))
        return nn.Sequential(*layers)

    def _make_hour_glass(self, block: type[Bottleneck2D], num_blocks: int, planes: int, depth: int) -> nn.ModuleList:
        """Per level three residual stacks (skip, down, up); the innermost level has a fourth (bottom)."""
        hg = []
        for i in range(depth):
            res = []
            for _ in range(3):
                res.append(self._make_residual(block, num_blocks, planes))
            if i == 0:
                res.append(self._make_residual(block, num_blocks, planes))
            hg.append(nn.ModuleList(res))
        return nn.ModuleList(hg)

    def _hour_glass_forward(self, n: int, x: torch.Tensor) -> torch.Tensor:
        """Forward of level `n` (counting down to 1, the innermost)."""
        up1 = self.hg[n - 1][0](x)
        low1 = F.max_pool2d(x, 2, stride=2)
        low1 = self.hg[n - 1][1](low1)

        if n > 1:
            low2 = self._hour_glass_forward(n - 1, low1)
        else:
            low2 = self.hg[n - 1][3](low1)
        low3 = self.hg[n - 1][2](low2)
        up2 = F.interpolate(low3, scale_factor=2)
        out = up1 + up2
        return out

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        """Apply the hourglass to `x`; the output has the input's shape."""
        return self._hour_glass_forward(self.depth, x)


class HourglassNet(nn.Module):
    """Hourglass model from Newell et al. ECCV 2016, with a head after every stack.

    `forward` returns `(outputs, features)`: `outputs` is the list of the stacks'
    head outputs, LAST stack first; `features` is the last stack's feature map
    (`num_feats * expansion` channels) at 1/4 of the input size (1/2 for an input
    narrower than 512 rows, see the pooling rule in `forward`).
    """

    def __init__(
        self,
        input_channel: int,
        inplanes: int,
        num_feats: int,
        block: type[Bottleneck2D],
        head: Callable[[int, int], nn.Module],
        depth: int,
        num_stacks: int,
        num_blocks: int,
        num_classes: int,
    ) -> None:
        super(HourglassNet, self).__init__()

        self.inplanes = inplanes
        self.num_feats = num_feats
        self.num_stacks = num_stacks
        self.conv1 = nn.Conv2d(input_channel, self.inplanes, kernel_size=7, stride=2, padding=3)
        self.bn1 = nn.BatchNorm2d(self.inplanes)
        self.relu = nn.ReLU(inplace=True)
        self.layer1 = self._make_residual(block, self.inplanes, 1)
        self.layer2 = self._make_residual(block, self.inplanes, 1)
        self.layer3 = self._make_residual(block, self.num_feats, 1)
        self.maxpool = nn.MaxPool2d(2, stride=2)

        # build hourglass modules
        ch = self.num_feats * block.expansion
        hg, res, fc, score, fc_, score_ = [], [], [], [], [], []
        for i in range(num_stacks):
            hg.append(Hourglass(block, num_blocks, self.num_feats, depth))
            res.append(self._make_residual(block, self.num_feats, num_blocks))
            fc.append(self._make_fc(ch, ch))
            score.append(head(ch, num_classes))
            if i < num_stacks - 1:
                fc_.append(nn.Conv2d(ch, ch, kernel_size=1))
                score_.append(nn.Conv2d(num_classes, ch, kernel_size=1))
        self.hg = nn.ModuleList(hg)
        self.res = nn.ModuleList(res)
        self.fc = nn.ModuleList(fc)
        self.score = nn.ModuleList(score)
        self.fc_ = nn.ModuleList(fc_)
        self.score_ = nn.ModuleList(score_)

    def _make_residual(self, block: type[Bottleneck2D], planes: int, blocks: int, stride: int = 1) -> nn.Sequential:
        """`blocks` blocks from the current `self.inplanes` to `planes * expansion` (updates `self.inplanes`)."""
        downsample = None
        if stride != 1 or self.inplanes != planes * block.expansion:
            downsample = nn.Sequential(
                nn.Conv2d(
                    self.inplanes,
                    planes * block.expansion,
                    kernel_size=1,
                    stride=stride,
                )
            )

        layers = []
        layers.append(block(self.inplanes, planes, stride, downsample))
        self.inplanes = planes * block.expansion
        for _ in range(1, blocks):
            layers.append(block(self.inplanes, planes))

        return nn.Sequential(*layers)

    def _make_fc(self, inplanes: int, outplanes: int) -> nn.Sequential:
        """`conv1x1 -> BN -> ReLU` between a stack and its head."""
        bn = nn.BatchNorm2d(inplanes)
        conv = nn.Conv2d(inplanes, outplanes, kernel_size=1)
        return nn.Sequential(conv, bn, self.relu)

    def forward(self, x: torch.Tensor) -> tuple[list[torch.Tensor], torch.Tensor]:
        """Run the backbone on `x` (N, 3, H, W); see the class docstring for the result."""
        out = []
        x = self.conv1(x)
        x = self.bn1(x)
        x = self.relu(x)

        x = self.layer1(x)
        # if the inputsize is 256，remain the hourglass input/output is 128
        if x.shape[2] >= 256:
            x = self.maxpool(x)
        x = self.layer2(x)
        x = self.layer3(x)

        for i in range(self.num_stacks):
            y = self.hg[i](x)
            y = self.res[i](y)
            y = self.fc[i](y)
            score = self.score[i](y)
            out.append(score)

            if i < self.num_stacks - 1:
                fc_ = self.fc_[i](y)
                score_ = self.score_[i](score)
                x = x + fc_ + score_

        return out[::-1], y
