"""
File: modules/ai_backend/runtime/qwen3vl_patch_conv.py

Purpose:
The Qwen3-VL patch embedding as two 3-D weight slices: an mmproj GGUF stores the
`Conv3d` weight `[out, in, 2, H, W]` as two tensors `[out, in, H, W]`, and the
large-model inventory refuses two file tensors filling one state key. So the
module has one parameter per file tensor and stacks them per forward.

Key declarations:
- `SplitPatchConv` - the `Conv3d` replacement (`weight_0`, `weight_1`, `bias`);
- `swap_patch_conv` - installs it in a `Qwen3VLModel`.

Notes:
- Separate from `qwen3vl_mmproj.py` because it imports torch at module top: that
  module is imported by torch-free large-model specs, this one only lazily
  (the `gguf_layers.py` arrangement).
- Which slice is temporal index 0 is decided by `qwen3vl_mmproj.mmproj_state_key`
  and proven on the real files by `test_qwen3vl_mmproj.py`.
"""

from __future__ import annotations

from typing import Any

import torch
import torch.nn.functional as F
from torch import Tensor, nn

#: Temporal extent of the patch kernel, the number of slices an mmproj stores.
_TEMPORAL_SLICES = 2


class SplitPatchConv(nn.Module):
    """A bias-carrying `Conv3d` with temporal kernel 2 whose weight is two parameters.

    `weight_0` / `weight_1` are temporal indices 0 and 1, each
    `[out_channels, in_channels, H, W]`; `weight` is `weight_0`, there for
    `Qwen3VLVisionPatchEmbed.forward`, which reads only `proj.weight.dtype`. The
    stride is the kernel, padding 0, as `Qwen3VLVisionPatchEmbed` builds it.
    """

    def __init__(self, weight_0: nn.Parameter, weight_1: nn.Parameter, bias: nn.Parameter, *, stride: tuple[int, int, int]) -> None:
        super().__init__()
        self.weight_0 = weight_0
        self.weight_1 = weight_1
        self.bias = bias
        self.stride = stride

    @property
    def weight(self) -> Tensor:
        """The first slice; both slices share the dtype and the device."""
        return self.weight_0

    def forward(self, x: Tensor) -> Tensor:
        """Convolve `[N, in, 2, H, W]`; the stacked weight lives only for this call."""
        return F.conv3d(x, torch.stack((self.weight_0, self.weight_1), dim=2), self.bias, stride=self.stride)


def swap_patch_conv(model: Any) -> None:
    """Replace `model.visual.patch_embed.proj` of a `Qwen3VLModel` with a `SplitPatchConv`.

    The new parameters have the old weight's device (`meta` for the loader) and
    dtype, with uninitialized storage: the caller fills them from the file. The
    bias parameter is kept.

    # Raises
    `ValueError` for a target that is not a bias-carrying, unpadded, ungrouped
    `Conv3d` with temporal kernel 2 (a model the mmproj layout does not describe).
    """
    patch_embed = model.visual.patch_embed
    proj = patch_embed.proj
    if not isinstance(proj, nn.Conv3d) or proj.bias is None or proj.groups != 1 or proj.kernel_size[0] != _TEMPORAL_SLICES or any(proj.padding):
        raise ValueError(f"Свёртка патчей Qwen3-VL не подходит для раздельных весов mmproj: {proj!r}")
    out_channels, in_channels, _, height, width = proj.weight.shape

    def slice_parameter() -> nn.Parameter:
        return nn.Parameter(torch.empty(out_channels, in_channels, height, width, device=proj.weight.device, dtype=proj.weight.dtype))

    patch_embed.proj = SplitPatchConv(slice_parameter(), slice_parameter(), proj.bias, stride=proj.stride)
