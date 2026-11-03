"""
File: modules/ai_backend/inpaint/qwen_image21/vae.py

Purpose:
The Qwen-Image 2.1 autoencoder for ONE image: a 16x KL VAE with 4-channel (RGBA)
input and output and 64 latent channels. Module and parameter names are the
state keys of Turbo's `vae/diffusion_pytorch_model.safetensors`, so the file
loads key for key (238 keys, all BF16).

Main responsibilities:
- `VaeConfig` / `read_vae_config` - the dimensions and the latent mean / std,
  always read from the catalog's `vae/config.json`, never typed here;
- `QwenVae`: `encode` (RGB image -> normalized latents) and `decode` (normalized
  latents -> RGB image) on top of the raw `encode_frame` / `decode_frame`;
- `build_vae_meta`, `vae_tensor_cast`, `vae_block_of` - what a large-model
  `ComponentSpec` needs to load this VAE.

Key declarations:
- `QwenVae`, `VaeConfig`, `Encoder3d`, `Decoder3d`, `ResidualBlock`, `AttentionBlock`

Notes:
- Ported from huggingface/diffusers 0.42.1
  `src/diffusers/models/autoencoders/autoencoder_kl_qwenimage21.py`, Copyright
  2026 The Qwen Team and The HuggingFace Team, licensed under the Apache License,
  Version 2.0 (full text: `../edit_engine/LICENSE`).
- Modified: classes renamed, no diffusers dependency. Dropped because a single
  frame of the shipped config never reaches them: multi-frame video and the
  `feat_cache` machinery, decoder and encoder tiling, slicing, the non-residual
  branch (`is_residual=False`, plain up block), attention scales, `patch_size`,
  dropout (0.0), the RMS norm's non-channel-first form and bias, the Identity
  resample. `read_vae_config` refuses a config that would need any of them.
- Kept on purpose: the T axis. The latents are `[B, C, 1, H, W]` and the temporal
  blocks keep their single-frame effect: `AvgDown3D` pads a zero frame into its
  mean and `DupUp3D` runs with `first_chunk=True`. Dropping T would change the
  numbers. `time_conv` stays as an unused module because its weights are in the
  file, and it never runs for one frame (diffusers' first-chunk cache path skips
  it too).
- Modified numerics, none of them visible at float32: the RMS norm always
  normalizes in float32 (the reference does for sub-float32 dtypes), and
  `normalize` / `denormalize` run in float32 where the reference uses the VAE's
  dtype, so a bf16 VAE hands the DiT the same scaling as a float32 one.
- Limit: no tiling, so a 2048-pixel region goes through in one piece. The mid
  block's attention is quadratic in `latent h * w`, which caps the frame size
  this VAE can decode on a given device.
- Torch is imported at module level: only torch-side components import this.
"""

from __future__ import annotations

import json
import logging
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import torch
import torch.nn.functional as F
from torch import Tensor, nn

log = logging.getLogger(__name__)

#: Prefix of every refusal raised here.
OWNER = "Qwen-Image 2.1 VAE"

#: RGBA, both ways: the VAE was trained on 4 channels.
FRAME_CHANNELS = 4

#: Alpha of an opaque input in the VAE's [-1, 1] value range.
OPAQUE_ALPHA = 1.0

#: Run dtypes `vae_tensor_cast` accepts.
_RUN_DTYPES = (torch.float32, torch.bfloat16)


# =====================================================================
#  Config
# =====================================================================
def _positive_int(mapping: Mapping[str, Any], name: str) -> int:
    """The positive integer `mapping[name]`, a `ValueError` naming the field otherwise."""
    value = mapping.get(name)
    if isinstance(value, bool) or not isinstance(value, int) or value <= 0:
        raise ValueError(f"{OWNER}: поле {name} должно быть положительным целым, а не {value!r}")
    return value


def _sequence(mapping: Mapping[str, Any], name: str) -> Sequence[Any]:
    """The JSON array `mapping[name]`, a `ValueError` naming the field otherwise."""
    value = mapping.get(name)
    if not isinstance(value, list):
        raise ValueError(f"{OWNER}: поле {name} должно быть массивом, а не {value!r}")
    return value


def _float_tuple(mapping: Mapping[str, Any], name: str) -> tuple[float, ...]:
    """The numeric JSON array `mapping[name]` as floats, a `ValueError` naming the field otherwise."""
    values = _sequence(mapping, name)
    if any(isinstance(value, bool) or not isinstance(value, (int, float)) for value in values):
        raise ValueError(f"{OWNER}: поле {name} должно содержать только числа")
    return tuple(float(value) for value in values)


def _refuse_unported(mapping: Mapping[str, Any]) -> None:
    """Refuse a config that needs a path this port dropped (see the file header)."""
    expected: tuple[tuple[str, Any], ...] = (
        ("is_residual", True),
        ("attn_scales", []),
        ("patch_size", None),
        ("dropout", 0.0),
        ("in_channels", FRAME_CHANNELS),
        ("out_channels", FRAME_CHANNELS),
    )
    for name, value in expected:
        if name not in mapping or mapping[name] != value:
            raise ValueError(f"{OWNER}: поле {name} = {mapping.get(name)!r} не поддерживается (ожидается {value!r})")


@dataclass(frozen=True)
class VaeConfig:
    """The architecture and the latent statistics of one checkpoint's `vae/config.json`.

    `temperal_downsample` keeps the file's spelling and has one flag per
    downsampling level (`len(dim_mult) - 1`). `latents_mean` and `latents_std`
    have `z_dim` entries each.

    # Raises
    `ValueError` for inconsistent values.
    """

    base_dim: int
    decoder_base_dim: int
    z_dim: int
    dim_mult: tuple[int, ...]
    num_res_blocks: int
    temperal_downsample: tuple[bool, ...]
    latents_mean: tuple[float, ...]
    latents_std: tuple[float, ...]

    def __post_init__(self) -> None:
        if len(self.dim_mult) < 2 or any(value <= 0 for value in self.dim_mult):
            raise ValueError(f"{OWNER}: некорректное поле dim_mult: {self.dim_mult}")
        if len(self.temperal_downsample) != len(self.dim_mult) - 1:
            raise ValueError(
                f"{OWNER}: поле temperal_downsample должно иметь {len(self.dim_mult) - 1} значений, а не {len(self.temperal_downsample)}"
            )
        for name, values in (("latents_mean", self.latents_mean), ("latents_std", self.latents_std)):
            if len(values) != self.z_dim:
                raise ValueError(f"{OWNER}: поле {name} должно иметь {self.z_dim} значений, а не {len(values)}")
        if any(value <= 0.0 for value in self.latents_std):
            raise ValueError(f"{OWNER}: поле latents_std должно быть положительным")

    @property
    def spatial_ratio(self) -> int:
        """Pixels per latent along one side (16 for the released VAE)."""
        return 2 ** (len(self.dim_mult) - 1)

    @classmethod
    def from_mapping(cls, mapping: Mapping[str, Any]) -> VaeConfig:
        """The config of a parsed `vae/config.json`; keys this port does not read are ignored.

        # Raises
        `ValueError` naming the field: a missing or malformed value, or a value
        that needs a path this port dropped.
        """
        _refuse_unported(mapping)
        dim_mult = tuple(_positive_int({"dim_mult": value}, "dim_mult") for value in _sequence(mapping, "dim_mult"))
        temperal_downsample = _sequence(mapping, "temperal_downsample")
        if any(not isinstance(value, bool) for value in temperal_downsample):
            raise ValueError(f"{OWNER}: поле temperal_downsample должно содержать только true / false")
        config = cls(
            base_dim=_positive_int(mapping, "base_dim"),
            decoder_base_dim=_positive_int(mapping, "decoder_base_dim"),
            z_dim=_positive_int(mapping, "z_dim"),
            dim_mult=dim_mult,
            num_res_blocks=_positive_int(mapping, "num_res_blocks"),
            temperal_downsample=tuple(temperal_downsample),
            latents_mean=_float_tuple(mapping, "latents_mean"),
            latents_std=_float_tuple(mapping, "latents_std"),
        )
        if _positive_int(mapping, "scale_factor_spatial") != config.spatial_ratio:
            raise ValueError(f"{OWNER}: поле scale_factor_spatial = {mapping['scale_factor_spatial']} не равно {config.spatial_ratio}, выведенному из dim_mult")
        return config


def read_vae_config(path: Path) -> VaeConfig:
    """Read `path` (the catalog's `vae/config.json`).

    # Raises
    `ValueError` naming the file when it is unreadable or not JSON, or from
    `VaeConfig.from_mapping`.
    """
    try:
        mapping = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as error:
        raise ValueError(f"{OWNER}: не удалось прочитать {path}: {error}") from error
    if not isinstance(mapping, dict):
        raise ValueError(f"{OWNER}: {path} должен содержать объект JSON")
    return VaeConfig.from_mapping(mapping)


# =====================================================================
#  Layers (verbatim semantics, see the file header)
# =====================================================================
class AvgDown3D(nn.Module):
    """The downsampling shortcut: pixel-unshuffle over T, H, W, then a mean over channel groups.

    A T that is not a multiple of `factor_t` is padded with zero frames in FRONT,
    so a single frame at `factor_t=2` averages with a zero frame and halves.

    # Raises
    `ValueError` when `in_channels * factor` is not a multiple of `out_channels`.
    """

    def __init__(self, in_channels: int, out_channels: int, factor_t: int, factor_s: int = 1) -> None:
        super().__init__()
        factor = factor_t * factor_s * factor_s
        if in_channels * factor % out_channels != 0:
            raise ValueError(f"{OWNER}: {in_channels} каналов с фактором {factor} не делятся на {out_channels}")
        self.out_channels = out_channels
        self.factor_t = factor_t
        self.factor_s = factor_s
        self.factor = factor
        self.group_size = in_channels * factor // out_channels

    def forward(self, x: Tensor) -> Tensor:
        pad_t = (self.factor_t - x.shape[2] % self.factor_t) % self.factor_t
        x = F.pad(x, (0, 0, 0, 0, pad_t, 0))
        b, c, t, h, w = x.shape
        x = x.view(b, c, t // self.factor_t, self.factor_t, h // self.factor_s, self.factor_s, w // self.factor_s, self.factor_s)
        x = x.permute(0, 1, 3, 5, 7, 2, 4, 6).contiguous()
        x = x.view(b, c * self.factor, t // self.factor_t, h // self.factor_s, w // self.factor_s)
        x = x.view(b, self.out_channels, self.group_size, t // self.factor_t, h // self.factor_s, w // self.factor_s)
        return x.mean(dim=2)


class DupUp3D(nn.Module):
    """The upsampling shortcut: repeat channels, then pixel-shuffle over T, H, W.

    The leading `factor_t - 1` output frames are dropped (diffusers'
    `first_chunk=True`), so one frame in gives one frame out.

    # Raises
    `ValueError` when `out_channels * factor` is not a multiple of `in_channels`.
    """

    def __init__(self, in_channels: int, out_channels: int, factor_t: int, factor_s: int = 1) -> None:
        super().__init__()
        self.out_channels = out_channels
        self.factor_t = factor_t
        self.factor_s = factor_s
        self.factor = factor_t * factor_s * factor_s
        if out_channels * self.factor % in_channels != 0:
            raise ValueError(f"{OWNER}: {out_channels} каналов с фактором {self.factor} не делятся на {in_channels}")
        self.repeats = out_channels * self.factor // in_channels

    def forward(self, x: Tensor) -> Tensor:
        x = x.repeat_interleave(self.repeats, dim=1)
        x = x.view(x.size(0), self.out_channels, self.factor_t, self.factor_s, self.factor_s, x.size(2), x.size(3), x.size(4))
        x = x.permute(0, 1, 5, 2, 6, 3, 7, 4).contiguous()
        x = x.view(x.size(0), self.out_channels, x.size(2) * self.factor_t, x.size(4) * self.factor_s, x.size(6) * self.factor_s)
        return x[:, :, self.factor_t - 1 :, :, :]


class CausalConv3d(nn.Conv2d):
    """A 2D convolution over `[B, C, 1, H, W]`: the image specialization of Wan's causal 3D one."""

    def __init__(self, in_channels: int, out_channels: int, kernel_size: int | tuple[int, int], stride: int = 1, padding: int = 0) -> None:
        super().__init__(in_channels=in_channels, out_channels=out_channels, kernel_size=kernel_size, stride=stride, padding=padding)
        self._padding = (self.padding[1], self.padding[1], self.padding[0], self.padding[0])
        self.padding = (0, 0)

    def forward(self, x: Tensor) -> Tensor:
        x = x.squeeze(2)
        x = F.pad(x, list(self._padding))
        x = super().forward(x)
        return x.unsqueeze(2)


class RmsNorm(nn.Module):
    """Channel-first RMS normalization with a learned per-channel `gamma`.

    `images=True` expects `[B, C, H, W]`, `False` `[B, C, T, H, W]`: only the
    `gamma` shape differs, and that shape is in the file.
    """

    def __init__(self, dim: int, images: bool = True) -> None:
        super().__init__()
        broadcastable_dims = (1, 1) if images else (1, 1, 1)
        self.scale = dim**0.5
        self.gamma = nn.Parameter(torch.ones((dim, *broadcastable_dims)))

    def forward(self, x: Tensor) -> Tensor:
        # A sum of squares overflows or loses range below float32.
        normalized = F.normalize(x.float(), dim=1).to(x.dtype)
        return normalized * self.scale * self.gamma


class Upsample(nn.Upsample):
    """`nn.Upsample` that runs in float32 and returns the input's dtype."""

    def forward(self, x: Tensor) -> Tensor:
        return super().forward(x.float()).type_as(x)


class Resample(nn.Module):
    """2x spatial resampling; `mode` is `upsample2d`, `upsample3d`, `downsample2d` or `downsample3d`.

    The `3d` modes only add a `time_conv`, which never runs for one frame and
    exists to hold its checkpoint weights.

    # Raises
    `ValueError` for another `mode`.
    """

    def __init__(self, dim: int, mode: str, upsample_out_dim: int | None = None) -> None:
        super().__init__()
        out_dim = dim // 2 if upsample_out_dim is None else upsample_out_dim
        if mode in ("upsample2d", "upsample3d"):
            self.resample = nn.Sequential(Upsample(scale_factor=(2.0, 2.0), mode="nearest-exact"), nn.Conv2d(dim, out_dim, 3, padding=1))
        elif mode in ("downsample2d", "downsample3d"):
            self.resample = nn.Sequential(nn.ZeroPad2d((0, 1, 0, 1)), nn.Conv2d(dim, dim, 3, stride=(2, 2)))
        else:
            raise ValueError(f"{OWNER}: неизвестный режим ресемплинга {mode!r}")
        if mode == "upsample3d":
            self.time_conv = CausalConv3d(dim, dim * 2, (1, 1))
        elif mode == "downsample3d":
            self.time_conv = CausalConv3d(dim, dim, (1, 1))

    def forward(self, x: Tensor) -> Tensor:
        b, c, t, h, w = x.size()
        x = x.permute(0, 2, 1, 3, 4).reshape(b * t, c, h, w)
        x = self.resample(x)
        return x.view(b, t, x.size(1), x.size(2), x.size(3)).permute(0, 2, 1, 3, 4)


class ResidualBlock(nn.Module):
    """Norm, SiLU, conv, twice, with a 1x1 conv shortcut when the width changes."""

    def __init__(self, in_dim: int, out_dim: int) -> None:
        super().__init__()
        self.norm1 = RmsNorm(in_dim, images=False)
        self.conv1 = CausalConv3d(in_dim, out_dim, 3, padding=1)
        self.norm2 = RmsNorm(out_dim, images=False)
        self.conv2 = CausalConv3d(out_dim, out_dim, 3, padding=1)
        self.conv_shortcut = CausalConv3d(in_dim, out_dim, 1) if in_dim != out_dim else nn.Identity()

    def forward(self, x: Tensor) -> Tensor:
        h = self.conv_shortcut(x)
        x = self.conv1(F.silu(self.norm1(x)))
        x = self.conv2(F.silu(self.norm2(x)))
        return x + h


class AttentionBlock(nn.Module):
    """Single-head self-attention over `H * W` tokens per frame."""

    def __init__(self, dim: int) -> None:
        super().__init__()
        self.norm = RmsNorm(dim)
        self.to_qkv = nn.Conv2d(dim, dim * 3, 1)
        self.proj = nn.Conv2d(dim, dim, 1)

    def forward(self, x: Tensor) -> Tensor:
        identity = x
        batch_size, channels, time, height, width = x.size()
        x = x.permute(0, 2, 1, 3, 4).reshape(batch_size * time, channels, height, width)
        x = self.norm(x)
        qkv = self.to_qkv(x).reshape(batch_size * time, 1, channels * 3, -1)
        q, k, v = qkv.permute(0, 1, 3, 2).contiguous().chunk(3, dim=-1)
        x = F.scaled_dot_product_attention(q, k, v)
        x = x.squeeze(1).permute(0, 2, 1).reshape(batch_size * time, channels, height, width)
        x = self.proj(x)
        return x.view(batch_size, time, channels, height, width).permute(0, 2, 1, 3, 4) + identity


class MidBlock(nn.Module):
    """Resnet, attention, resnet."""

    def __init__(self, dim: int) -> None:
        super().__init__()
        self.attentions = nn.ModuleList([AttentionBlock(dim)])
        self.resnets = nn.ModuleList([ResidualBlock(dim, dim), ResidualBlock(dim, dim)])

    def forward(self, x: Tensor) -> Tensor:
        x = self.resnets[0](x)
        x = self.attentions[0](x)
        return self.resnets[1](x)


class ResidualDownBlock(nn.Module):
    """`num_res_blocks` resnets plus an optional downsampler, around an `AvgDown3D` shortcut."""

    def __init__(self, in_dim: int, out_dim: int, num_res_blocks: int, temperal_downsample: bool, down_flag: bool) -> None:
        super().__init__()
        self.avg_shortcut = AvgDown3D(in_dim, out_dim, factor_t=2 if temperal_downsample else 1, factor_s=2 if down_flag else 1)
        self.resnets = nn.ModuleList()
        for _ in range(num_res_blocks):
            self.resnets.append(ResidualBlock(in_dim, out_dim))
            in_dim = out_dim
        self.downsampler = Resample(out_dim, mode="downsample3d" if temperal_downsample else "downsample2d") if down_flag else None

    def forward(self, x: Tensor) -> Tensor:
        identity = x
        for resnet in self.resnets:
            x = resnet(x)
        if self.downsampler is not None:
            x = self.downsampler(x)
        return x + self.avg_shortcut(identity)


class Encoder3d(nn.Module):
    """`[B, 4, 1, H, W]` -> `[B, 2 * z_dim, 1, H / ratio, W / ratio]`."""

    def __init__(self, config: VaeConfig) -> None:
        super().__init__()
        dims = [config.base_dim * multiple for multiple in (1, *config.dim_mult)]
        last = len(config.dim_mult) - 1
        self.conv_in = CausalConv3d(FRAME_CHANNELS, dims[0], 3, padding=1)
        self.down_blocks = nn.ModuleList()
        for i, (in_dim, out_dim) in enumerate(zip(dims[:-1], dims[1:], strict=True)):
            down_flag = i != last
            temporal = config.temperal_downsample[i] if down_flag else False
            self.down_blocks.append(ResidualDownBlock(in_dim, out_dim, config.num_res_blocks, temporal, down_flag))
        self.mid_block = MidBlock(dims[-1])
        self.norm_out = RmsNorm(dims[-1], images=False)
        self.conv_out = CausalConv3d(dims[-1], config.z_dim * 2, 3, padding=1)

    def forward(self, x: Tensor) -> Tensor:
        x = self.conv_in(x)
        for block in self.down_blocks:
            x = block(x)
        x = self.mid_block(x)
        return self.conv_out(F.silu(self.norm_out(x)))


class ResidualUpBlock(nn.Module):
    """`num_res_blocks + 1` resnets plus, when `up_flag`, an upsampler around a `DupUp3D` shortcut."""

    def __init__(self, in_dim: int, out_dim: int, num_res_blocks: int, temperal_upsample: bool, up_flag: bool) -> None:
        super().__init__()
        self.avg_shortcut = DupUp3D(in_dim, out_dim, factor_t=2 if temperal_upsample else 1, factor_s=2) if up_flag else None
        self.resnets = nn.ModuleList()
        current_dim = in_dim
        for _ in range(num_res_blocks + 1):
            self.resnets.append(ResidualBlock(current_dim, out_dim))
            current_dim = out_dim
        self.upsampler = Resample(out_dim, mode="upsample3d" if temperal_upsample else "upsample2d", upsample_out_dim=out_dim) if up_flag else None

    def forward(self, x: Tensor) -> Tensor:
        identity = x
        for resnet in self.resnets:
            x = resnet(x)
        if self.upsampler is not None:
            x = self.upsampler(x)
        if self.avg_shortcut is not None:
            x = x + self.avg_shortcut(identity)
        return x


class Decoder3d(nn.Module):
    """`[B, z_dim, 1, h, w]` -> `[B, 4, 1, h * ratio, w * ratio]`, unclamped."""

    def __init__(self, config: VaeConfig) -> None:
        super().__init__()
        dims = [config.decoder_base_dim * multiple for multiple in (config.dim_mult[-1], *config.dim_mult[::-1])]
        temperal_upsample = config.temperal_downsample[::-1]
        last = len(config.dim_mult) - 1
        self.conv_in = CausalConv3d(config.z_dim, dims[0], 3, padding=1)
        self.mid_block = MidBlock(dims[0])
        self.up_blocks = nn.ModuleList()
        for i, (in_dim, out_dim) in enumerate(zip(dims[:-1], dims[1:], strict=True)):
            up_flag = i != last
            temporal = temperal_upsample[i] if up_flag else False
            self.up_blocks.append(ResidualUpBlock(in_dim, out_dim, config.num_res_blocks, temporal, up_flag))
        self.norm_out = RmsNorm(dims[-1], images=False)
        self.conv_out = CausalConv3d(dims[-1], FRAME_CHANNELS, 3, padding=1)

    def forward(self, x: Tensor) -> Tensor:
        x = self.conv_in(x)
        x = self.mid_block(x)
        for block in self.up_blocks:
            x = block(x)
        return self.conv_out(F.silu(self.norm_out(x)))


# =====================================================================
#  The autoencoder
# =====================================================================
class QwenVae(nn.Module):
    """The whole VAE of one `VaeConfig`; its `state_dict` keys are the checkpoint's keys.

    The statistics are kept on `config`, not in buffers: a buffer would be a
    state key the file does not have. One frame only: a `T` other than 1 is
    refused.
    """

    def __init__(self, config: VaeConfig) -> None:
        super().__init__()
        self.config = config
        self.encoder = Encoder3d(config)
        self.quant_conv = CausalConv3d(config.z_dim * 2, config.z_dim * 2, 1)
        self.post_quant_conv = CausalConv3d(config.z_dim, config.z_dim, 1)
        self.decoder = Decoder3d(config)

    def _param_dtype(self) -> torch.dtype:
        """The dtype the weights run in (inputs are cast to it)."""
        return self.quant_conv.weight.dtype

    def _statistics(self, like: Tensor) -> tuple[Tensor, Tensor]:
        """Float32 latent mean and std on `like`'s device, broadcastable over `like`.

        # Raises
        `ValueError` when `like` is not `[B, z_dim, T, H, W]`.
        """
        if like.ndim != 5 or like.shape[1] != self.config.z_dim:
            raise ValueError(f"{OWNER}: ожидаются латенты [B, {self.config.z_dim}, T, H, W], а не {tuple(like.shape)}")
        shape = (1, self.config.z_dim, 1, 1, 1)
        mean = torch.tensor(self.config.latents_mean, device=like.device, dtype=torch.float32).view(shape)
        std = torch.tensor(self.config.latents_std, device=like.device, dtype=torch.float32).view(shape)
        return mean, std

    def _check_side(self, height: int, width: int) -> None:
        """Refuse a pixel size off the latent grid."""
        ratio = self.config.spatial_ratio
        if height <= 0 or width <= 0 or height % ratio or width % ratio:
            raise ValueError(f"{OWNER}: размер {width}x{height} должен быть положительным и кратным {ratio}")

    @torch.inference_mode()
    def encode_frame(self, frame: Tensor) -> Tensor:
        """Raw `[B, 4, 1, H, W]` -> `[B, z_dim, 1, H / ratio, W / ratio]`, un-normalized, in the run dtype.

        Returns the posterior's mode (the first half of the moments), never a
        sample: the reference encodes references with `sample_mode="argmax"`.

        # Raises
        `ValueError` for another shape or a side off the grid.
        """
        if frame.ndim != 5 or frame.shape[1] != FRAME_CHANNELS or frame.shape[2] != 1:
            raise ValueError(f"{OWNER}: ожидается кадр [B, {FRAME_CHANNELS}, 1, H, W], а не {tuple(frame.shape)}")
        self._check_side(int(frame.shape[3]), int(frame.shape[4]))
        with torch.autocast(device_type=frame.device.type, enabled=False):
            moments = self.quant_conv(self.encoder(frame.to(self._param_dtype())))
        return moments.chunk(2, dim=1)[0]

    @torch.inference_mode()
    def decode_frame(self, latents: Tensor) -> Tensor:
        """Raw un-normalized `[B, z_dim, 1, h, w]` -> `[B, 4, 1, h * ratio, w * ratio]` clamped to [-1, 1], in the run dtype.

        # Raises
        `ValueError` for another shape.
        """
        if latents.ndim != 5 or latents.shape[1] != self.config.z_dim or latents.shape[2] != 1 or 0 in latents.shape:
            raise ValueError(f"{OWNER}: ожидаются латенты [B, {self.config.z_dim}, 1, h, w], а не {tuple(latents.shape)}")
        with torch.autocast(device_type=latents.device.type, enabled=False):
            frame = self.decoder(self.post_quant_conv(latents.to(self._param_dtype())))
        return frame.clamp(min=-1.0, max=1.0)

    def normalize(self, latents: Tensor) -> Tensor:
        """`(z - mean) / std` over `[B, z_dim, T, H, W]`, in float32; a `ValueError` for another shape."""
        mean, std = self._statistics(latents)
        return (latents.float() - mean) / std

    def denormalize(self, latents: Tensor) -> Tensor:
        """`z * std + mean` over `[B, z_dim, T, H, W]`, in float32; a `ValueError` for another shape."""
        mean, std = self._statistics(latents)
        return latents.float() * std + mean

    def encode(self, image: Tensor) -> Tensor:
        """RGB `[3, H, W]` in [-1, 1] -> normalized float32 latents `[z_dim, H / ratio, W / ratio]`.

        The image is opaque: alpha is `OPAQUE_ALPHA` everywhere.

        # Raises
        `ValueError` for a non-`[3, H, W]` input or a side off the grid.
        """
        if image.ndim != 3 or image.shape[0] != 3:
            raise ValueError(f"{OWNER}: ожидается изображение [3, H, W], а не {tuple(image.shape)}")
        alpha = torch.full_like(image[:1], OPAQUE_ALPHA)
        frame = torch.cat((image, alpha), dim=0)[None, :, None]
        return self.normalize(self.encode_frame(frame))[0, :, 0]

    def decode(self, latents: Tensor) -> Tensor:
        """Normalized `[z_dim, h, w]` -> RGB `[3, h * ratio, w * ratio]` float32 in [-1, 1]; the alpha channel is dropped.

        # Raises
        `ValueError` for a non-`[z_dim, h, w]` input.
        """
        if latents.ndim != 3:
            raise ValueError(f"{OWNER}: ожидаются латенты [{self.config.z_dim}, h, w], а не {tuple(latents.shape)}")
        frame = self.decode_frame(self.denormalize(latents[None, :, None]))
        return frame[0, :3, 0].float()


def build_vae_meta(config: VaeConfig) -> QwenVae:
    """The VAE of `config` on `meta`, for a filler."""
    with torch.device("meta"):
        return QwenVae(config)


def vae_tensor_cast(dtype: torch.dtype) -> Callable[[str, Tensor], Tensor]:
    """The run-dtype cast of the VAE: every float tensor to `dtype`.

    Device-agnostic (the large-model loader runs it on `meta`).

    # Raises
    `ValueError` (when called to build) for a `dtype` other than float32 / bfloat16.
    """
    if dtype not in _RUN_DTYPES:
        raise ValueError(f"{OWNER}: тип {dtype} не поддерживается (ожидается один из {_RUN_DTYPES})")

    def cast(state_key: str, tensor: Tensor) -> Tensor:
        """Run-dtype cast that keeps non-float tensors as stored."""
        return tensor.to(dtype) if tensor.is_floating_point() else tensor

    return cast


def vae_block_of(state_key: str) -> str | None:
    """No state key belongs to a residency block: the VAE loads and moves as one piece."""
    return None
