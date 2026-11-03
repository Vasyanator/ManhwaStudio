"""
File: modules/ai_backend/inpaint/qwen_image21/dit.py

Purpose:
The Qwen Image 2.1 DiT: one joint sequence of text, references and the target,
32 single-stream blocks with block-causal attention, one shared modulation. Text
and references (the prefix) modulate from `t = 0`, so their K and V can be kept
across passes (`kv_cache.py`).

Key declarations:
- `QwenImage21Dit(config)`; `forward(target, *, text, refs, layout, sigma, kv, writing)`
- `QwenBlock`, `Modulation`, `model_timestep`, `rope_positions`
- `dit_expected_shapes`, `require_dit_file`, `build_dit_meta`, `convert_dit_tensor`

Notes:
- Ported from huggingface/diffusers 0.42.1
  `src/diffusers/models/transformers/transformer_qwenimage21.py`
  (`QwenImage21AttnProcessor` semantics), Copyright 2026 Qwen-Image Team, The
  HuggingFace Team, licensed under the Apache License, Version 2.0 (see
  `../edit_engine/LICENSE`). The prefix / target split and the fused `gate_up`
  follow ComfyUI `comfy/ldm/qwen_image21/model.py` (GPL-3.0).
- Modified from diffusers:
  - the prefix and the target run separately inside ONE `QwenBlock.forward`
    (Comfy's split). A second block call would re-enter the residency hooks,
    and `_prefetch_after` would fetch the next block between the two
    (`runtime/large_models/hooks.py`);
  - module and parameter names are the Comfy checkpoint keys: one `gate_up`
    Linear instead of `gate_layer` + `proj` (gate rows first);
  - rope is computed per pass from the positions, without the position table;
  - `QwenAttention` works in `(B, heads, tokens, head width)` and reuses
    `../edit_engine/dit_math.py`, so RMS norm and rope run in fp32 and the fp16
    clip of the block is gone: the model never runs in fp16;
  - no batch: a run has one sample, so no padding mask and one `t` row.
- Kept exactly, because they change the output: the rope in fp32 (not
  `dit_math.rope_embed`, which computes in fp64), the zero-centred `text_norm`,
  the `t = 0` row for the prefix, the block-causal rule.
- Dtypes: the module runs in the dtype of `target`, bf16 in production; every
  plain weight is bf16 through `convert_dit_tensor`, and `GgufLinear` computes
  in bf16.
"""

from __future__ import annotations

import logging
from collections.abc import Iterator, Sequence
from dataclasses import replace
from pathlib import Path
from typing import Any, NamedTuple

import torch
import torch.nn.functional as F
from torch import Tensor, nn

from ...runtime.tensor_container import read_container_layout
from ..edit_engine import gguf_dit
from ..edit_engine.dit_math import TIMESTEP_DIM, rmsnorm_rope, timestep_embedding
from .config import DIT_CONFIG, DitConfig, TokenLayout, dit_state_key
from .kv_cache import KvStore

log = logging.getLogger(__name__)

_OWNER = "Qwen Image 2.1 DiT"

#: Rope frequency base.
_ROPE_THETA = 10000

#: `/ 1000` of the pipeline's scheduler timesteps.
_TIMESTEP_SCALE = 1000

#: Plain GGUF / safetensors types of a DiT file; each runs bf16.
_PLAIN_TOKENS = frozenset({"F32", "F16", "BF16"})


def model_timestep(sigma: float, *, dtype: torch.dtype, device: Any) -> Tensor:
    """The DiT's `sigma` argument for a schedule value: `[1]`, rounded in `dtype` as the pipeline rounds it."""
    scheduled = torch.tensor([sigma], dtype=torch.float32, device=device) * _TIMESTEP_SCALE
    return scheduled.to(dtype) / _TIMESTEP_SCALE


def rope_positions(layout: TokenLayout, device: Any) -> Tensor:
    """`(tokens, 3)` integer (frame, height, width) positions of the joint sequence.

    Text advances one position on all axes. An image freezes the frame at the
    position reached and centres its grid on zero, then the position moves by
    its longer side.
    """
    rows: list[Tensor] = []
    position = 0
    for run, (height, width) in zip(layout.text_runs, (*layout.ref_grids, layout.target_grid), strict=True):
        if run:
            rows.append(torch.arange(position, position + run, device=device).unsqueeze(1).expand(run, 3))
            position += run
        heights = torch.arange(height, device=device) - (height - height // 2)
        widths = torch.arange(width, device=device) - (width - width // 2)
        frames = torch.full((height * width,), position, device=device)
        rows.append(torch.stack([frames, heights.repeat_interleave(width), widths.repeat(height)], dim=1))
        position += max(height, width)
    return torch.cat(rows, dim=0)


def _rope_axis(positions: Tensor, width: int) -> Tensor:
    """`(tokens, width // 2, 2, 2)` rotation matrices of one axis, computed in fp32 as the reference does."""
    scale = torch.arange(0, width, 2, device=positions.device).to(torch.float32).div(width)
    angles = positions.float().unsqueeze(1) * (1.0 / torch.pow(_ROPE_THETA, scale))
    cos, sin = torch.cos(angles), torch.sin(angles)
    return torch.stack([cos, -sin, sin, cos], dim=-1).reshape(*angles.shape, 2, 2)


def _rope(positions: Tensor, axes: Sequence[int]) -> Tensor:
    """`(1, 1, tokens, head width // 2, 2, 2)` matrices of `positions (tokens, 3)` for `dit_math.rmsnorm_rope`."""
    with torch.autocast(device_type=positions.device.type, enabled=False):
        rotations = torch.cat([_rope_axis(positions[:, axis], width) for axis, width in enumerate(axes)], dim=1)
    return rotations[None, None]


class TokenModulation(NamedTuple):
    """The per-token scales and gates of one row, `(1, 1, dim)` each; gates through tanh."""

    scale1: Tensor
    gate1: Tensor
    scale2: Tensor
    gate2: Tensor


class Modulation(NamedTuple):
    """The shared modulation of one pass: `target` from the sampled `t`, `prefix` from `t = 0`."""

    target: TokenModulation
    prefix: TokenModulation


def _token_modulation(row: Tensor) -> TokenModulation:
    """`TokenModulation` of one `[4 * dim]` row."""
    scale1, gate1, scale2, gate2 = row[None, None].chunk(4, dim=-1)
    return TokenModulation(scale1, gate1.tanh(), scale2, gate2.tanh())


class ZeroCenteredRMSNorm(nn.Module):
    """RMS norm whose stored `weight` is `scale - 1`, applied in fp32."""

    def __init__(self, dim: int, eps: float) -> None:
        super().__init__()
        self.weight = nn.Parameter(torch.zeros(dim))
        self.eps = eps

    def forward(self, x: Tensor) -> Tensor:
        """Normalize the last axis of `x`, keeping its dtype."""
        wide = x.float()
        rrms = torch.rsqrt(torch.mean(wide**2, dim=-1, keepdim=True) + self.eps)
        return (wide * rrms * (self.weight.float() + 1)).to(x.dtype)


class TextProjection(nn.Module):
    """Encoder hidden states -> tokens."""

    def __init__(self, config: DitConfig) -> None:
        super().__init__()
        self.text_norm = ZeroCenteredRMSNorm(config.context_in_dim, config.eps)
        self.in_layer = nn.Linear(config.context_in_dim, config.hidden_size, bias=False)
        self.out_layer = nn.Linear(config.hidden_size, config.hidden_size, bias=False)

    def forward(self, x: Tensor) -> Tensor:
        """`(B, L, context)` -> `(B, L, dim)`."""
        return self.out_layer(F.gelu(self.in_layer(self.text_norm(x)), approximate="tanh"))


class TimestepEmbedder(nn.Module):
    """The two-layer MLP over the sinusoidal embedding."""

    def __init__(self, dim: int) -> None:
        super().__init__()
        self.linear_1 = nn.Linear(TIMESTEP_DIM, dim, bias=False)
        self.linear_2 = nn.Linear(dim, dim, bias=False)

    def forward(self, x: Tensor) -> Tensor:
        """`[rows, TIMESTEP_DIM]` -> `[rows, dim]`."""
        return self.linear_2(F.silu(self.linear_1(x)))


class TimestepProjection(nn.Module):
    """Holder of `timestep_embedder`, for the checkpoint's key names."""

    def __init__(self, dim: int) -> None:
        super().__init__()
        self.timestep_embedder = TimestepEmbedder(dim)

    def forward(self, timestep: Tensor, dtype: torch.dtype) -> Tensor:
        """`timestep [rows]` -> `[rows, dim]` in `dtype`; the sinusoid is computed in fp32."""
        return self.timestep_embedder(timestep_embedding(timestep.float(), TIMESTEP_DIM).to(dtype))


class SwiGLUFeedForward(nn.Module):
    """SwiGLU MLP: `gate_up` holds the gate rows, then the up rows."""

    def __init__(self, dim: int, hidden: int) -> None:
        super().__init__()
        self.gate_up = nn.Linear(dim, 2 * hidden, bias=False)
        self.out = nn.Linear(hidden, dim, bias=False)

    def forward(self, x: Tensor) -> Tensor:
        """`[..., dim]` -> `[..., dim]`."""
        gate, up = self.gate_up(x).chunk(2, dim=-1)
        return self.out(F.silu(gate) * up)


class RMSNormScale(nn.Module):
    """Holder of an RMS norm `weight` (applied by `dit_math.rmsnorm_rope`)."""

    def __init__(self, dim: int) -> None:
        super().__init__()
        self.weight = nn.Parameter(torch.ones(dim))


class QwenAttention(nn.Module):
    """The projections of one block; `project` and `merge` are the two ends of an attention."""

    def __init__(self, config: DitConfig) -> None:
        super().__init__()
        dim = config.hidden_size
        self.heads = config.num_attention_heads
        self.eps = config.eps
        self.to_q = nn.Linear(dim, dim, bias=False)
        self.to_k = nn.Linear(dim, dim, bias=False)
        self.to_v = nn.Linear(dim, dim, bias=False)
        self.to_out = nn.ModuleList([nn.Linear(dim, dim, bias=False)])
        self.norm_q = RMSNormScale(config.attention_head_dim)
        self.norm_k = RMSNormScale(config.attention_head_dim)

    def _split(self, x: Tensor) -> Tensor:
        """`(B, L, dim)` -> `(B, heads, L, head width)`."""
        return x.unflatten(-1, (self.heads, -1)).transpose(1, 2)

    def project(self, x: Tensor, rope: Tensor) -> tuple[Tensor, Tensor, Tensor]:
        """`(q, k, v)` of `x (B, L, dim)`: q and k normed and rotated, v raw, each `(B, heads, L, head width)`."""
        q = rmsnorm_rope(self._split(self.to_q(x)), self.norm_q.weight, rope, self.eps)
        k = rmsnorm_rope(self._split(self.to_k(x)), self.norm_k.weight, rope, self.eps)
        return q, k, self._split(self.to_v(x))

    def merge(self, attended: Tensor) -> Tensor:
        """`(B, heads, L, head width)` -> `(B, L, dim)` through `to_out`."""
        return self.to_out[0](attended.transpose(1, 2).flatten(2, 3))


def _prefix_mask(layout: TokenLayout, device: Any) -> list[tuple[int, int, Tensor | None]]:
    """The block-causal rule per prefix segment: `(start, end, attention mask)`.

    A segment attends to the keys `[0, end)`: everything before it plus itself.
    An image block is bidirectional, so it has no mask; a text run is causal
    over itself, a boolean `(1, 1, tokens, end)`. Built once per pass.
    """
    segments: list[tuple[int, int, Tensor | None]] = []
    for start, end, is_text in layout.prefix_segments():
        mask = torch.ones(end - start, end, dtype=torch.bool, device=device).tril(start)[None, None] if is_text else None
        segments.append((start, end, mask))
    return segments


class QwenBlock(nn.Module):
    """One single-stream block; prefix and target pass through one `forward`, so one pair of residency hooks."""

    def __init__(self, config: DitConfig) -> None:
        super().__init__()
        dim = config.hidden_size
        self.img_norm1 = nn.LayerNorm(dim, elementwise_affine=False, eps=config.eps)
        self.attn = QwenAttention(config)
        self.img_norm2 = nn.LayerNorm(dim, elementwise_affine=False, eps=config.eps)
        self.img_mlp = SwiGLUFeedForward(dim, dim * config.mlp_ratio)

    def _feed_forward(self, x: Tensor, attended: Tensor, modulation: TokenModulation) -> Tensor:
        """`x` after its attention output and its MLP."""
        x = x + modulation.gate1 * self.attn.merge(attended)
        return x + modulation.gate2 * self.img_mlp(self.img_norm2(x) * (1 + modulation.scale2))

    def forward(
        self,
        target: Tensor,
        prefix: Tensor | None,
        *,
        modulation: Modulation,
        target_rope: Tensor,
        prefix_rope: Tensor | None,
        kv: KvStore | None,
        index: int,
        writing: bool,
        prefix_mask: Sequence[tuple[int, int, Tensor | None]],
    ) -> tuple[Tensor, Tensor | None]:
        """One block over `target` and, unless the pass reads the cache, `prefix`.

        `prefix` (with `prefix_rope`, `prefix_mask` from `_prefix_mask`) is
        `None` on a cached pass, which reads this block's K/V from `kv` at
        slot `index`; otherwise, with `writing`, its K/V are stored there. K/V
        leave the host only here, between this block's hooks. Returns both
        streams, `None` for a cached prefix.

        # Raises
        `ValueError` for no prefix and no store, or a prefix without rope;
        `RuntimeError` from `KvStore.read` for a block never written.
        """
        if prefix is None:
            if kv is None:
                raise ValueError(f"{_OWNER}: блок {index} без префикса и без кэша KV")
            prefix_k, prefix_v = kv.read(index, target.device)
        else:
            if prefix_rope is None:
                raise ValueError(f"{_OWNER}: блок {index}: префикс без rope")
            q, prefix_k, prefix_v = self.attn.project(self.img_norm1(prefix) * (1 + modulation.prefix.scale1), prefix_rope)
            if writing and kv is not None:
                kv.write(index, prefix_k, prefix_v)
            attended = [F.scaled_dot_product_attention(q[:, :, start:end], prefix_k[:, :, :end], prefix_v[:, :, :end], attn_mask=mask) for start, end, mask in prefix_mask]
            prefix = self._feed_forward(prefix, torch.cat(attended, dim=2), modulation.prefix)
        q, k, v = self.attn.project(self.img_norm1(target) * (1 + modulation.target.scale1), target_rope)
        # A target query sees the whole prefix and its own block, so the block-causal rule reduces to no mask.
        attended_target = F.scaled_dot_product_attention(q, torch.cat([prefix_k, k], dim=2), torch.cat([prefix_v, v], dim=2))
        return self._feed_forward(target, attended_target, modulation.target), prefix


class LastLayer(nn.Module):
    """Modulated norm (scale only) before `proj_out`."""

    def __init__(self, config: DitConfig) -> None:
        super().__init__()
        self.linear = nn.Linear(config.hidden_size, config.hidden_size, bias=False)
        self.norm = nn.LayerNorm(config.hidden_size, config.eps, elementwise_affine=False)

    def forward(self, x: Tensor, temb: Tensor) -> Tensor:
        """`x (B, L, dim)`, `temb [dim]` -> `(B, L, dim)`."""
        return self.norm(x) * (1 + self.linear(F.silu(temb))[None, None])


class QwenImage21Dit(nn.Module):
    """The DiT. Module and parameter names are the keys of a Comfy checkpoint after `dit_state_key`.

    Non-block weights are `img_in`, `txt_in`, `time_text_embed`, `modulation`,
    `norm_out`, `proj_out`; blocks are independent of each other, and all
    per-pass shared state is computed before them.
    """

    def __init__(self, config: DitConfig = DIT_CONFIG) -> None:
        super().__init__()
        self.config = config
        dim = config.hidden_size
        self.time_text_embed = TimestepProjection(dim)
        self.txt_in = TextProjection(config)
        self.img_in = nn.Linear(config.in_channels, dim, bias=False)
        self.modulation = nn.Sequential(nn.SiLU(), nn.Linear(dim, 4 * dim, bias=False))
        self.transformer_blocks = nn.ModuleList(QwenBlock(config) for _ in range(config.num_layers))
        self.norm_out = LastLayer(config)
        self.proj_out = nn.Linear(dim, config.out_channels, bias=False)

    def _prefix(self, text: Tensor, refs: Sequence[Tensor], layout: TokenLayout) -> Tensor:
        """The prefix tokens: text with each reference at its slots, whose encoder tokens are dropped; a slotless reference has none to drop (`TokenLayout.ref_slots`)."""
        kept: list[Tensor] = []
        cursor = 0
        for index, run in enumerate(layout.text_runs):
            kept.append(text[:, cursor:cursor + run])
            cursor += run
            if index < len(layout.ref_grids):
                cursor += layout.ref_slots(index)
        projected = self.txt_in(torch.cat(kept, dim=1)).split(list(layout.text_runs), dim=1)
        parts: list[Tensor] = []
        for index, run_tokens in enumerate(projected):
            parts.append(run_tokens)
            if index < len(refs):
                parts.append(self.img_in(refs[index]))
        return torch.cat(parts, dim=1)

    def forward(self, target: Tensor, *, text: Tensor, refs: Sequence[Tensor], layout: TokenLayout, sigma: Tensor, kv: KvStore | None, writing: bool) -> Tensor:
        """One pass; returns the velocity of the target tokens, `(1, target tokens, out channels)`.

        `target` and each of `refs` are packed latents `(1, tokens, in channels)`
        in the run dtype, `text` the encoder output `(1, encoder tokens,
        context)` vision slots included, and `sigma` a `model_timestep`.

        With `kv=None` the prefix is recomputed. With a store, `writing=True`
        runs the prefix and fills it, and `writing=False` runs the target alone
        over the stored K/V: `text` and `refs` are then not read, and both modes
        give the same velocity (within fp rounding of the separate projections).

        # Raises
        `ValueError` for inputs that do not match `layout`, `writing` without a
        store, or an empty sequence; `RuntimeError` from `KvStore.read`.
        """
        if writing and kv is None:
            raise ValueError(f"{_OWNER}: запись кэша KV без хранилища")
        reading = kv is not None and not writing
        if target.shape[1] != layout.target_tokens or len(refs) != len(layout.ref_grids):
            raise ValueError(f"{_OWNER}: цель {tuple(target.shape)} и {len(refs)} референсов не совпадают с раскладкой {layout}")
        if not reading:
            if text.shape[1] != layout.encoder_tokens:
                raise ValueError(f"{_OWNER}: текст {tuple(text.shape)} не совпадает с раскладкой ({layout.encoder_tokens} токенов)")
            if any(ref.shape[1] != grid[0] * grid[1] for ref, grid in zip(refs, layout.ref_grids, strict=True)):
                raise ValueError(f"{_OWNER}: размеры референсов не совпадают с раскладкой {layout}")
        dtype = target.dtype
        device = target.device
        temb = self.time_text_embed(torch.cat([sigma.to(dtype), sigma.new_zeros(1, dtype=dtype)]), dtype)
        rows = self.modulation(temb)
        modulation = Modulation(_token_modulation(rows[0]), _token_modulation(rows[1]))
        positions = rope_positions(layout, device)
        axes = self.config.axes_dims_rope
        target_rope = _rope(positions[layout.prefix_tokens:], axes)
        prefix = None if reading else self._prefix(text, refs, layout)
        prefix_rope = None if reading else _rope(positions[:layout.prefix_tokens], axes)
        prefix_mask = () if reading else _prefix_mask(layout, device)
        hidden = self.img_in(target)
        for index, block in enumerate(self.transformer_blocks):
            hidden, prefix = block(hidden, prefix, modulation=modulation, target_rope=target_rope, prefix_rope=prefix_rope, kv=kv, index=index, writing=writing, prefix_mask=prefix_mask)
        return self.proj_out(self.norm_out(hidden, temb[0]))


def dit_expected_shapes(config: DitConfig = DIT_CONFIG) -> tuple[dict[str, tuple[int, ...]], frozenset[str]]:
    """The DiT of `config`, off a meta model: `{state key: shape}` and the keys that are an `nn.Linear` weight."""
    with torch.device("meta"):
        dit = QwenImage21Dit(config)
    shapes = {name: tuple(value.shape) for name, value in dit.state_dict().items()}
    return shapes, frozenset(f"{name}.weight" for name, module in dit.named_modules() if isinstance(module, nn.Linear))


def require_dit_spans(spans: Sequence[Any], config: DitConfig, *, source: Path, format_id: str) -> dict[str, int]:
    """Refuse a DiT header that does not describe `config`; returns `{state key: ggml type}` of the quantized tensors.

    Header facts only: the names without `DIT_KEY_PREFIX`, the shapes and the
    types, through `edit_engine.gguf_dit.require_dit_keys`.
    `general.architecture` is not read: exports differ.

    # Raises
    `ValueError` (`dit_refusal`), naming the file, the format id and the wire field `format`.
    """
    named = [replace(span, name=dit_state_key(span.name)) for span in spans]
    if len({span.name for span in named}) != len(named):
        raise gguf_dit.dit_refusal("один тензор записан дважды, с префиксом и без него", source=source, format_id=format_id, owner=_OWNER)
    expected, linear_weights = dit_expected_shapes(config)
    return gguf_dit.require_dit_keys(named, expected, linear_weights=linear_weights, source=source, format_id=format_id, owner=_OWNER, model="Qwen Image 2.1", plain_tokens=_PLAIN_TOKENS)


def require_dit_file(path: Path, *, format_id: str, config: DitConfig = DIT_CONFIG) -> dict[str, int]:
    """`require_dit_spans` over the header of the safetensors or GGUF file `path` (no tensor byte is read).

    # Raises
    `ValueError` (`dit_refusal`) as there, also for an unreadable header.
    """
    try:
        layout = read_container_layout(path)
    except (ValueError, RuntimeError) as exc:
        raise gguf_dit.dit_refusal(f"заголовок не прочитан: {exc}", source=path, format_id=format_id, owner=_OWNER) from exc
    return require_dit_spans(layout.spans, config, source=path, format_id=format_id)


def build_dit_meta(path: Path, *, format_id: str, config: DitConfig = DIT_CONFIG) -> QwenImage21Dit:
    """The meta DiT of the file `path`, checked first, a `GgufLinear` (compute bf16) in place of every quantized weight.

    # Raises
    `ValueError` from `require_dit_file` or `swap_gguf_modules`.
    """
    quant_types = require_dit_file(path, format_id=format_id, config=config)
    with torch.device("meta"):
        dit = QwenImage21Dit(config)
    if quant_types:
        from ...runtime.gguf_layers import swap_gguf_modules

        swapped = swap_gguf_modules(dit, quant_types, compute_dtype=torch.bfloat16)
        log.info("%s: %s (формат «%s») — %d слоёв GGUF, распаковка в bfloat16 при каждом проходе", _OWNER, path.name, format_id, swapped)
    return dit


def convert_dit_tensor(file_key: str, tensor: Tensor) -> Iterator[tuple[str, Tensor]]:
    """`ComponentSpec.convert` of the DiT: the state key, plain floats cast to bf16, quantized `uint8` rows as stored."""
    yield dit_state_key(file_key), tensor.to(torch.bfloat16) if tensor.is_floating_point() else tensor
