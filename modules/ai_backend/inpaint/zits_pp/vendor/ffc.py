"""
File: modules/ai_backend/inpaint/zits_pp/vendor/ffc.py

Purpose:
Fast Fourier Convolution (FFC) blocks of the ZITS++ FTR generator (the LaMa
backbone): a local convolution branch and a global spectral branch that
convolves in the Fourier domain.

Key declarations:
- `ResnetBlock_remove_IN` - the FTR's residual FFC block (75 % global
  channels, no LFU);
- `FFC_BN_ACT`, `FFC` - the FFC layer with its norm and activation;
- `SpectralTransform`, `FourierUnit` - the global branch.

Notes:
- Ported from stablecabal/gyre `gyre/pipeline/inpainting/zitspp/ffc.py`
  (commit a824b122ac64c54710761e0211d8f25e4b60bdf8), itself from
  ewrfcas/ZITS-PlusPlus `networks/ffc.py`; licensed under the Apache License,
  Version 2.0 (see `LICENSE` in `zits_pp/`).
- Modified:
  - subset to the classes `ResnetBlock_remove_IN` builds; dropped
    `FFCSE_block`, `SELayer`, `DCTUnit`, `SeparableFourierUnit`,
    `DCTSpectralTransform`, `FFC_AXIAL`, `FFC_atten`, `FFCDCT` and their
    `*_BN_ACT` wrappers, `GlobalFilter`, `GFBlock` (the 512 model has
    `use_GFBlock: False`), the commented-out `FourierUnitN_NoNorm` and the
    `basic_module` / `torch_dct` imports;
  - `FourierUnit.forward` keeps only the `torch.fft` path; the branch for
    torch <= 1.7.1 (`torch.rfft`, removed from torch) and its string version
    comparison are gone;
  - `FourierUnit` takes only the arguments the FTR passes (`spatial_scale_*`,
    `spectral_pos_encoding`, `use_se`, `se_kwargs`, `ffc3d` were unused);
  - `FFC`'s `assert` on the stride is a `ValueError`; the wildcard import of
    `layers` is gone (nothing from it is used here);
  - file header, type hints and docstrings added.
  The computation, module and parameter names (checkpoint keys) are unchanged.
"""

from __future__ import annotations

from collections.abc import Callable

import torch
import torch.nn as nn

# A tensor branch, or the integer 0 standing for an absent branch (upstream convention).
Branch = torch.Tensor | int


class FourierUnit(nn.Module):
    """Real FFT over H, W -> 1 x 1 conv + BN + ReLU on (real, imag) channels -> inverse FFT."""

    def __init__(self, in_channels: int, out_channels: int, groups: int = 1, fft_norm: str = 'ortho') -> None:
        super().__init__()
        self.groups = groups
        self.fft_norm = fft_norm
        self.conv_layer = torch.nn.Conv2d(in_channels=in_channels * 2,
                                          out_channels=out_channels * 2,
                                          kernel_size=1, stride=1, padding=0, groups=self.groups, bias=False)
        self.bn = torch.nn.BatchNorm2d(out_channels * 2)
        self.relu = torch.nn.ReLU(inplace=True)

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        """Apply the unit to `x` (B, C, H, W) in float32; the output has the input's spatial size."""
        x = x.to(torch.float32)
        batch = x.shape[0]

        # (batch, c, h, w/2+1, 2)
        fft_dim = (-2, -1)
        ffted = torch.fft.rfftn(x, dim=fft_dim, norm=self.fft_norm)
        ffted = torch.stack((ffted.real, ffted.imag), dim=-1)
        ffted = ffted.permute(0, 1, 4, 2, 3).contiguous()  # (batch, c, 2, h, w/2+1)
        ffted = ffted.view((batch, -1,) + ffted.size()[3:])

        ffted = self.conv_layer(ffted)  # (batch, c*2, h, w/2+1)
        ffted = self.relu(self.bn(ffted.to(torch.float32)))
        ffted = ffted.to(torch.float32)

        ffted = ffted.view((batch, -1, 2,) + ffted.size()[2:]).permute(0, 1, 3, 4, 2).contiguous()  # (batch,c, t, h, w/2+1, 2)
        ffted = torch.complex(ffted[..., 0], ffted[..., 1])

        ifft_shape_slice = x.shape[-2:]
        return torch.fft.irfftn(ffted, s=ifft_shape_slice, dim=fft_dim, norm=self.fft_norm)


class SpectralTransform(nn.Module):
    """The global branch: optional 2x downsample, 1 x 1 conv, `FourierUnit` (+ optional local FU), 1 x 1 conv."""

    def __init__(self, in_channels: int, out_channels: int, stride: int = 1, groups: int = 1,
                 enable_lfu: bool = True) -> None:
        super().__init__()
        self.enable_lfu = enable_lfu
        if stride == 2:
            self.downsample = nn.AvgPool2d(kernel_size=(2, 2), stride=2)
        else:
            self.downsample = nn.Identity()

        self.stride = stride
        self.conv1 = nn.Sequential(
            nn.Conv2d(in_channels, out_channels //
                      2, kernel_size=1, groups=groups, bias=False),
            nn.BatchNorm2d(out_channels // 2),
            nn.ReLU(inplace=True)
        )
        self.fu = FourierUnit(out_channels // 2, out_channels // 2, groups)
        if self.enable_lfu:
            self.lfu = FourierUnit(out_channels // 2, out_channels // 2, groups)
        self.conv2 = torch.nn.Conv2d(out_channels // 2, out_channels, kernel_size=1, groups=groups, bias=False)

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        """Apply the global branch to `x` (B, C, H, W)."""
        x = self.downsample(x)
        x = self.conv1(x)
        output = self.fu(x)

        if self.enable_lfu:
            n, c, h, w = x.shape
            split_no = 2
            split_s = h // split_no
            xs = torch.cat(torch.split(x[:, :c // 4], split_s, dim=-2), dim=1).contiguous()
            xs = torch.cat(torch.split(xs, split_s, dim=-1), dim=1).contiguous()
            xs = self.lfu(xs)
            xs = xs.repeat(1, 1, split_no, split_no).contiguous()
        else:
            xs = 0

        return self.conv2(x + output + xs)


class FFC(nn.Module):
    """One FFC layer over a (local, global) channel split; answers the (local, global) outputs.

    Raises `ValueError` at construction for a stride other than 1 or 2.
    """

    def __init__(self, in_channels: int, out_channels: int, kernel_size: int,
                 ratio_gin: float, ratio_gout: float, stride: int = 1, padding: int = 0,
                 dilation: int = 1, groups: int = 1, bias: bool = False, enable_lfu: bool = True,
                 padding_type: str = 'reflect', gated: bool = False) -> None:
        super().__init__()

        if stride not in (1, 2):
            raise ValueError(f"FFC: stride must be 1 or 2, got {stride}")
        self.stride = stride

        in_cg = int(in_channels * ratio_gin)
        in_cl = in_channels - in_cg
        out_cg = int(out_channels * ratio_gout)
        out_cl = out_channels - out_cg

        self.ratio_gin = ratio_gin
        self.ratio_gout = ratio_gout
        self.global_in_num = in_cg

        module = nn.Identity if in_cl == 0 or out_cl == 0 else nn.Conv2d
        self.convl2l = module(in_cl, out_cl, kernel_size,
                              stride, padding, dilation, groups, bias, padding_mode=padding_type)
        module = nn.Identity if in_cl == 0 or out_cg == 0 else nn.Conv2d
        self.convl2g = module(in_cl, out_cg, kernel_size,
                              stride, padding, dilation, groups, bias, padding_mode=padding_type)
        module = nn.Identity if in_cg == 0 or out_cl == 0 else nn.Conv2d
        self.convg2l = module(in_cg, out_cl, kernel_size,
                              stride, padding, dilation, groups, bias, padding_mode=padding_type)
        module = nn.Identity if in_cg == 0 or out_cg == 0 else SpectralTransform
        self.convg2g = module(
            in_cg, out_cg, stride, 1 if groups == 1 else groups // 2, enable_lfu)

        self.gated = gated
        module = nn.Identity if in_cg == 0 or out_cl == 0 or not self.gated else nn.Conv2d
        self.gate = module(in_channels, 2, 1)

    def forward(self, x: tuple[Branch, Branch] | torch.Tensor) -> tuple[Branch, Branch]:
        """Apply the layer to `(x_l, x_g)` (or a tensor taken as the local branch)."""
        x_l, x_g = x if type(x) is tuple else (x, 0)
        out_xl, out_xg = 0, 0

        if self.ratio_gout != 1:
            out_xl = self.convl2l(x_l) + self.convg2l(x_g)
        if self.ratio_gout != 0:
            out_xg = self.convl2g(x_l) + self.convg2g(x_g)

        return out_xl, out_xg


class FFC_BN_ACT(nn.Module):  # noqa: N801 - upstream class name
    """`FFC` followed by a norm and an activation on each branch (float32)."""

    def __init__(self, in_channels: int, out_channels: int,
                 kernel_size: int, ratio_gin: float, ratio_gout: float,
                 stride: int = 1, padding: int = 0, dilation: int = 1, groups: int = 1, bias: bool = False,
                 norm_layer: Callable[[int], nn.Module] = nn.BatchNorm2d,
                 activation_layer: Callable[..., nn.Module] = nn.Identity,
                 padding_type: str = 'reflect',
                 enable_lfu: bool = True) -> None:
        super().__init__()
        self.ffc = FFC(in_channels, out_channels, kernel_size,
                       ratio_gin, ratio_gout, stride, padding, dilation,
                       groups, bias, enable_lfu, padding_type=padding_type)
        lnorm = nn.Identity if ratio_gout == 1 else norm_layer
        gnorm = nn.Identity if ratio_gout == 0 else norm_layer
        global_channels = int(out_channels * ratio_gout)
        self.bn_l = lnorm(out_channels - global_channels)
        self.bn_g = gnorm(global_channels)

        lact = nn.Identity if ratio_gout == 1 else activation_layer
        gact = nn.Identity if ratio_gout == 0 else activation_layer
        self.act_l = lact(inplace=True)
        self.act_g = gact(inplace=True)

    def forward(self, x: tuple[Branch, Branch] | torch.Tensor) -> tuple[torch.Tensor, torch.Tensor]:
        """Apply FFC, norm and activation; both branches are tensors here (ratios strictly between 0 and 1)."""
        x_l, x_g = self.ffc(x)
        x_l = self.act_l(self.bn_l(x_l.to(torch.float32)))
        x_g = self.act_g(self.bn_g(x_g.to(torch.float32)))
        return x_l, x_g


class ResnetBlock_remove_IN(nn.Module):  # noqa: N801 - upstream class name
    """Residual block of two `FFC_BN_ACT` layers with 75 % global channels and no LFU."""

    def __init__(self, dim: int, dilation: int = 1, activation_layer: Callable[..., nn.Module] = nn.ReLU) -> None:
        super().__init__()

        self.ffc1 = FFC_BN_ACT(dim, dim, 3, 0.75, 0.75, stride=1, padding=1, dilation=dilation, groups=1, bias=False,
                               norm_layer=nn.BatchNorm2d, activation_layer=activation_layer, enable_lfu=False)

        self.ffc2 = FFC_BN_ACT(dim, dim, 3, 0.75, 0.75, stride=1, padding=1, dilation=1, groups=1, bias=False,
                               norm_layer=nn.BatchNorm2d, activation_layer=activation_layer, enable_lfu=False)

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        """Apply the block to `x` (B, dim, H, W)."""
        output = x
        _, c, _, _ = output.shape
        output = torch.split(output, [c - int(c * 0.75), int(c * 0.75)], dim=1)
        x_l, x_g = self.ffc1(output)
        output = self.ffc2((x_l, x_g))
        output = torch.cat(output, dim=1)
        return x + output
