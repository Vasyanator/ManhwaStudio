"""
File: modules/ai_backend/inpaint/zits_pp/vendor/layers.py

Purpose:
Building blocks of the ZITS++ FTR structure encoder: the gated convolution,
the dilated residual block, and the two masked-position embeddings (MPE).

Key declarations:
- `GateConv` - conv (or transposed conv) whose second half of channels gates
  the first through a sigmoid;
- `ResnetBlock` - reflection-padded dilated residual block with BatchNorm;
- `MaskedSinusoidalPositionalEmbedding` - fixed sinusoidal table indexed by
  the distance-to-known-pixels code;
- `MultiLabelEmbedding` - learned embedding of the four direction flags.

Notes:
- Ported from stablecabal/gyre `gyre/pipeline/inpainting/zitspp/layers.py`
  (commit a824b122ac64c54710761e0211d8f25e4b60bdf8), itself from
  ewrfcas/ZITS-PlusPlus `networks/layers.py`; licensed under the Apache
  License, Version 2.0 (see `LICENSE` in `zits_pp/`).
- Modified:
  - subset to the classes the FTR builds; dropped `CrossAttention` (it needs
    NVIDIA apex `amp`, never imported), `EfficientAttention`, `Conv`,
    `ModulatedConv2d` and the commented-out apex import;
  - `spectral_norm(module, mode)` is kept for `ResnetBlock`'s signature, which
    the FTR always builds with `use_spectral_norm=False` (the module unchanged);
  - file header, type hints and docstrings added; wildcard-import consumers
    (`ffc.py`) import names explicitly.
  The computation, module and parameter names (checkpoint keys) are unchanged.
"""

from __future__ import annotations

import numpy as np
import torch
import torch.nn as nn


class GateConv(nn.Module):
    """Gated convolution: a conv to `2 * out_channels`, the second half sigmoid-gating the first."""

    def __init__(self, in_channels: int, out_channels: int, kernel_size: int = 3, stride: int = 1,
                 padding: int = 1, transpose: bool = False) -> None:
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
        """Apply the gated convolution to `x` (B, C, H, W)."""
        x = self.gate_conv(x)
        (x, g) = torch.split(x, self.out_channels, dim=1)
        return x * torch.sigmoid(g)


def spectral_norm(module: nn.Module, mode: bool = True) -> nn.Module:
    """Wrap `module` in spectral normalization when `mode` is true, else answer it unchanged."""
    if mode:
        return nn.utils.spectral_norm(module)

    return module


class MaskedSinusoidalPositionalEmbedding(nn.Embedding):
    """A fixed sinusoidal embedding table (sin features first, cos second), indexed by position code."""

    def __init__(self, num_embeddings: int, embedding_dim: int) -> None:
        super().__init__(num_embeddings, embedding_dim)
        self.weight = self._init_weight(self.weight)

    @staticmethod
    def _init_weight(out: nn.Parameter) -> nn.Parameter:
        """Fill `out` (n_pos, dim) with XLM-style sinusoids, not interleaved: cos features in `[dim // 2:]`."""
        n_pos, dim = out.shape
        position_enc = np.array(
            [[pos / np.power(10000, 2 * (j // 2) / dim) for j in range(dim)] for pos in range(n_pos)]
        )
        out.requires_grad = False  # set early to avoid an error in pytorch-1.8+
        sentinel = dim // 2 if dim % 2 == 0 else (dim // 2) + 1
        out[:, 0:sentinel] = torch.FloatTensor(np.sin(position_enc[:, 0::2]))
        out[:, sentinel:] = torch.FloatTensor(np.cos(position_enc[:, 1::2]))
        out.detach_()
        return out

    @torch.no_grad()
    def forward(self, input_ids: torch.Tensor) -> torch.Tensor:
        """Look up `input_ids` (B, L) long -> (B, L, dim)."""
        return super().forward(input_ids)


class MultiLabelEmbedding(nn.Module):
    """A learned embedding of a multi-hot label vector: `input_ids @ weight`."""

    def __init__(self, num_positions: int, embedding_dim: int) -> None:
        super().__init__()
        self.weight = nn.Parameter(torch.Tensor(num_positions, embedding_dim))
        self.reset_parameters()

    def reset_parameters(self) -> None:
        """Upstream random initialization (overwritten by every checkpoint load)."""
        nn.init.normal_(self.weight)

    def forward(self, input_ids: torch.Tensor) -> torch.Tensor:
        """Embed `input_ids` (B, HW, num_positions) float multi-hot -> (B, HW, dim)."""
        return torch.matmul(input_ids, self.weight)  # [B,HW,dim]


class ResnetBlock(nn.Module):
    """Reflection-padded residual block: dilated 3 x 3 conv, BN, ReLU, 3 x 3 conv, BN, plus the input."""

    def __init__(self, input_dim: int, out_dim: int | None = None, dilation: int = 1,
                 use_spectral_norm: bool = False) -> None:
        super().__init__()
        if out_dim is not None:
            self.proj = nn.Conv2d(in_channels=input_dim, out_channels=out_dim, kernel_size=1, bias=False)
        else:
            self.proj = None
            out_dim = input_dim

        self.conv1 = nn.Sequential(
            nn.ReflectionPad2d(dilation),
            spectral_norm(nn.Conv2d(in_channels=out_dim, out_channels=out_dim, kernel_size=3, padding=0, dilation=dilation,
                                    bias=not use_spectral_norm), use_spectral_norm)
        )
        self.bn1 = nn.BatchNorm2d(out_dim)
        self.act = nn.ReLU(True)

        self.conv2 = nn.Sequential(nn.ReflectionPad2d(1),
                                   spectral_norm(nn.Conv2d(in_channels=out_dim, out_channels=out_dim, kernel_size=3, padding=0, dilation=1,
                                                           bias=not use_spectral_norm), use_spectral_norm))
        self.bn2 = nn.BatchNorm2d(out_dim)

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        """Apply the block to `x` (B, C, H, W); no activation after the sum (residual-network convention)."""
        if self.proj is not None:
            x = self.proj(x)
        y = self.conv1(x)
        y = self.bn1(y.to(torch.float32))
        y = self.act(y)
        y = self.conv2(y)
        y = self.bn2(y.to(torch.float32))
        return x + y
