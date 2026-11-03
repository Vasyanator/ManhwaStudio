"""
File: modules/ai_backend/inpaint/zits/vendor/lama.py

Purpose:
The two networks of the ZITS FTR (Fourier texture restoration) stage: the
LaMa-style FFC generator with ReZero structure inputs (`ReZeroFFC`) and the
structure encoder that turns the edge / line maps and the masked positional
encoding into its inputs (`StructureEncoder`).

Key declarations:
- `ReZeroFFC` - generator: masked RGB + mask (4 channels) in, RGB in 0..1 out;
- `StructureEncoder` - edge + line + mask (3 channels) in, four ReZero-scaled
  feature maps plus the relative-position and direction embeddings out;
- `ResnetBlock_remove_IN`, `MaskedSinusoidalPositionalEmbedding`,
  `MultiLabelEmbedding` - their parts.

Notes:
- Ported from DQiaole/ZITS_inpainting `src/models/LaMa.py`
  (commit 6f4a47bb03bfb82a4860fc55ae0719ab0db8f6eb), licensed under the Apache
  License, Version 2.0 (see `LICENSE` in this directory).
- Modified:
  - `ReZeroFFC` no longer subclasses `LaMa_model`: it declares the same layers
    itself (same attribute names, so the same checkpoint keys) and keeps only
    its own forward; `LaMa_model` (the plain LaMa baseline) and
    `NLayerDiscriminator` (training only) are not vendored;
  - the yacs `config` argument becomes explicit constructor arguments
    (`use_mpe` for `ReZeroFFC`; `rezero_for_mpe`, `rel_pos_num` for
    `StructureEncoder`), filled from `zits/config.py`;
  - `StructureEncoder.forward` raises `ValueError` when MPE is enabled and
    `rel_pos` / `direct` are missing (upstream failed on `None.shape`);
  - wildcard imports replaced by explicit ones; type hints and docstrings
    added. Module, parameter and buffer names are unchanged: they are the
    checkpoint keys.
"""

from __future__ import annotations

import numpy as np
import torch
from torch import nn

from .ffc import FFC_BN_ACT
from .layers import GateConv, ResnetBlock


class ResnetBlock_remove_IN(nn.Module):
    """Residual block of two `FFC_BN_ACT` (75 % global channels) without instance norm."""

    def __init__(self, dim: int, dilation: int = 1) -> None:
        super().__init__()

        self.ffc1 = FFC_BN_ACT(dim, dim, 3, 0.75, 0.75, stride=1, padding=1, dilation=dilation, groups=1, bias=False,
                               norm_layer=nn.BatchNorm2d, activation_layer=nn.ReLU, enable_lfu=False)

        self.ffc2 = FFC_BN_ACT(dim, dim, 3, 0.75, 0.75, stride=1, padding=1, dilation=1, groups=1, bias=False,
                               norm_layer=nn.BatchNorm2d, activation_layer=nn.ReLU, enable_lfu=False)

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        """Apply the block to (B, dim, H, W); the shape is kept."""
        output = x
        _, c, _, _ = output.shape
        output = torch.split(output, [c - int(c * 0.75), int(c * 0.75)], dim=1)
        x_l, x_g = self.ffc1(output)
        output = self.ffc2((x_l, x_g))
        output = torch.cat(output, dim=1)
        return x + output


class MaskedSinusoidalPositionalEmbedding(nn.Embedding):
    """Fixed sinusoidal embedding of the distance-to-the-hole-border index (MPE)."""

    def __init__(self, num_embeddings: int, embedding_dim: int) -> None:
        super().__init__(num_embeddings, embedding_dim)
        self.weight = self._init_weight(self.weight)

    @staticmethod
    def _init_weight(out: nn.Parameter) -> nn.Parameter:
        """Fill `out` with sin features in the first half of each row and cos in the second (not interleaved)."""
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
        """Embed `input_ids` (B, L) long to (B, L, dim)."""
        return super().forward(input_ids)


class MultiLabelEmbedding(nn.Module):
    """Linear embedding of a multi-hot label vector (the four MPE border directions)."""

    def __init__(self, num_positions: int, embedding_dim: int) -> None:
        super().__init__()
        self.weight = nn.Parameter(torch.Tensor(num_positions, embedding_dim))
        self.reset_parameters()

    def reset_parameters(self) -> None:
        """Initialize the weight from a standard normal distribution."""
        nn.init.normal_(self.weight)

    def forward(self, input_ids: torch.Tensor) -> torch.Tensor:
        """Map (B, L, num_positions) float multi-hot to (B, L, dim)."""
        return torch.matmul(input_ids, self.weight)


class ReZeroFFC(nn.Module):
    """The FTR generator: LaMa-big FFC encoder/decoder with the structure features added per scale.

    Input (B, 4, H, W): masked RGB in 0..1 plus the mask; H and W multiples of 8.
    Output (B, 3, H, W) RGB in 0..1. `use_mpe` adds the positional embeddings to
    the first feature map (ZITS: on).
    """

    def __init__(self, use_mpe: bool) -> None:
        super().__init__()
        self.use_mpe = use_mpe

        self.pad1 = nn.ReflectionPad2d(3)
        self.conv1 = nn.Conv2d(in_channels=4, out_channels=64, kernel_size=7, padding=0)
        self.bn1 = nn.BatchNorm2d(64)
        self.act = nn.ReLU(True)

        self.conv2 = nn.Conv2d(in_channels=64, out_channels=128, kernel_size=3, stride=2, padding=1)
        self.bn2 = nn.BatchNorm2d(128)

        self.conv3 = nn.Conv2d(in_channels=128, out_channels=256, kernel_size=3, stride=2, padding=1)
        self.bn3 = nn.BatchNorm2d(256)

        self.conv4 = nn.Conv2d(in_channels=256, out_channels=512, kernel_size=3, stride=2, padding=1)
        self.bn4 = nn.BatchNorm2d(512)

        self.middle = nn.Sequential(*[ResnetBlock_remove_IN(512, 1) for _ in range(9)])

        self.convt1 = nn.ConvTranspose2d(512, 256, kernel_size=3, stride=2, padding=1, output_padding=1)
        self.bnt1 = nn.BatchNorm2d(256)

        self.convt2 = nn.ConvTranspose2d(256, 128, kernel_size=3, stride=2, padding=1, output_padding=1)
        self.bnt2 = nn.BatchNorm2d(128)

        self.convt3 = nn.ConvTranspose2d(128, 64, kernel_size=3, stride=2, padding=1, output_padding=1)
        self.bnt3 = nn.BatchNorm2d(64)

        self.padt = nn.ReflectionPad2d(3)
        self.convt4 = nn.Conv2d(in_channels=64, out_channels=3, kernel_size=7, padding=0)
        self.act_last = nn.Tanh()

    def forward(self, x: torch.Tensor, rel_pos_emb: torch.Tensor | None, direct_emb: torch.Tensor | None, str_feats: list[torch.Tensor]) -> torch.Tensor:
        """Inpaint `x` with the structure features `str_feats` (full, 1/2, 1/4, 1/8 scale) and MPE embeddings."""
        x = self.pad1(x)
        x = self.conv1(x)
        if self.use_mpe:
            inp = x.to(torch.float32) + rel_pos_emb + direct_emb
        else:
            inp = x.to(torch.float32)
        x = self.bn1(inp)
        x = self.act(x)

        x = self.conv2(x + str_feats[0])
        x = self.bn2(x.to(torch.float32))
        x = self.act(x)

        x = self.conv3(x + str_feats[1])
        x = self.bn3(x.to(torch.float32))
        x = self.act(x)

        x = self.conv4(x + str_feats[2])
        x = self.bn4(x.to(torch.float32))
        x = self.act(x)

        x = self.middle(x + str_feats[3])

        x = self.convt1(x)
        x = self.bnt1(x.to(torch.float32))
        x = self.act(x)

        x = self.convt2(x)
        x = self.bnt2(x.to(torch.float32))
        x = self.act(x)

        x = self.convt3(x)
        x = self.bnt3(x.to(torch.float32))
        x = self.act(x)

        x = self.padt(x)
        x = self.convt4(x)
        x = self.act_last(x)
        return (x + 1) / 2


class StructureEncoder(nn.Module):
    """Encoder of the structure maps (edge, line, mask) into the generator's ReZero inputs.

    `rezero_for_mpe` also builds the relative-position (`rel_pos_num` positions)
    and direction embeddings (ZITS: on).
    """

    def __init__(self, rezero_for_mpe: bool, rel_pos_num: int) -> None:
        super().__init__()
        self.rezero_for_mpe = rezero_for_mpe

        self.pad1 = nn.ReflectionPad2d(3)
        self.conv1 = GateConv(in_channels=3, out_channels=64, kernel_size=7, stride=1, padding=0)
        self.bn1 = nn.BatchNorm2d(64)
        self.act = nn.ReLU(True)

        self.conv2 = GateConv(in_channels=64, out_channels=128, kernel_size=4, stride=2, padding=1)
        self.bn2 = nn.BatchNorm2d(128)

        self.conv3 = nn.Conv2d(in_channels=128, out_channels=256, kernel_size=4, stride=2, padding=1)
        self.bn3 = nn.BatchNorm2d(256)

        self.conv4 = nn.Conv2d(in_channels=256, out_channels=512, kernel_size=4, stride=2, padding=1)
        self.bn4 = nn.BatchNorm2d(512)

        self.middle = nn.Sequential(*[ResnetBlock(input_dim=512, out_dim=None, dilation=2) for _ in range(3)])
        self.alpha1 = nn.Parameter(torch.tensor(0, dtype=torch.float32), requires_grad=True)

        self.convt1 = GateConv(512, 256, kernel_size=4, stride=2, padding=1, transpose=True)
        self.bnt1 = nn.BatchNorm2d(256)
        self.alpha2 = nn.Parameter(torch.tensor(0, dtype=torch.float32), requires_grad=True)

        self.convt2 = GateConv(256, 128, kernel_size=4, stride=2, padding=1, transpose=True)
        self.bnt2 = nn.BatchNorm2d(128)
        self.alpha3 = nn.Parameter(torch.tensor(0, dtype=torch.float32), requires_grad=True)

        self.convt3 = GateConv(128, 64, kernel_size=4, stride=2, padding=1, transpose=True)
        self.bnt3 = nn.BatchNorm2d(64)
        self.alpha4 = nn.Parameter(torch.tensor(0, dtype=torch.float32), requires_grad=True)

        if self.rezero_for_mpe:
            self.rel_pos_emb = MaskedSinusoidalPositionalEmbedding(num_embeddings=rel_pos_num,
                                                                   embedding_dim=64)
            self.direct_emb = MultiLabelEmbedding(num_positions=4, embedding_dim=64)
            self.alpha5 = nn.Parameter(torch.tensor(0, dtype=torch.float32), requires_grad=True)
            self.alpha6 = nn.Parameter(torch.tensor(0, dtype=torch.float32), requires_grad=True)

    def forward(self, x: torch.Tensor, rel_pos: torch.Tensor | None = None, direct: torch.Tensor | None = None) -> tuple[list[torch.Tensor], torch.Tensor, torch.Tensor] | list[torch.Tensor]:
        """Encode `x` (B, 3, H, W).

        With `rezero_for_mpe`: `rel_pos` (B, H, W) long and `direct` (B, H, W, 4)
        long are required, and the answer is `(features, rel_pos_emb,
        direct_emb)`; otherwise just `features`. `features` are full, 1/2, 1/4
        and 1/8 scale maps, each scaled by its learned ReZero alpha.

        Raises `ValueError` when MPE is enabled and `rel_pos` or `direct` is None.
        """
        x = self.pad1(x)
        x = self.conv1(x)
        x = self.bn1(x.to(torch.float32))
        x = self.act(x)

        x = self.conv2(x)
        x = self.bn2(x.to(torch.float32))
        x = self.act(x)

        x = self.conv3(x)
        x = self.bn3(x.to(torch.float32))
        x = self.act(x)

        x = self.conv4(x)
        x = self.bn4(x.to(torch.float32))
        x = self.act(x)

        return_feats = []
        x = self.middle(x)
        return_feats.append(x * self.alpha1)

        x = self.convt1(x)
        x = self.bnt1(x.to(torch.float32))
        x = self.act(x)
        return_feats.append(x * self.alpha2)

        x = self.convt2(x)
        x = self.bnt2(x.to(torch.float32))
        x = self.act(x)
        return_feats.append(x * self.alpha3)

        x = self.convt3(x)
        x = self.bnt3(x.to(torch.float32))
        x = self.act(x)
        return_feats.append(x * self.alpha4)

        return_feats = return_feats[::-1]

        if not self.rezero_for_mpe:
            return return_feats
        if rel_pos is None or direct is None:
            raise ValueError("StructureEncoder with MPE needs rel_pos and direct")
        b, h, w = rel_pos.shape
        rel_pos = rel_pos.reshape(b, h * w)
        rel_pos_emb = self.rel_pos_emb(rel_pos).reshape(b, h, w, -1).permute(0, 3, 1, 2) * self.alpha5
        direct = direct.reshape(b, h * w, 4).to(torch.float32)
        direct_emb = self.direct_emb(direct).reshape(b, h, w, -1).permute(0, 3, 1, 2) * self.alpha6

        return return_feats, rel_pos_emb, direct_emb
