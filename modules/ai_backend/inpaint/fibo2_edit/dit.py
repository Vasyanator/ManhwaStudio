"""
File: modules/ai_backend/inpaint/fibo2_edit/dit.py

Purpose:
The Fibo 2.0 DiT: a noise refiner over image and reference tokens, a Perceiver
that squeezes the first text bundle into gist tokens, a single stream of gist,
image and reference tokens whose injection blocks cross-attend their own text
bundle, and a final layer that returns the velocity of the image tokens.

Main responsibilities:
- the modules `RMSNorm`, `SelfAttention`, `CrossAttention`, `FeedForward`,
  `Block`, `PerceiverLayer`, `Perceiver`, `TimeEmbedder`, `FinalLayer` and the
  model `Fibo2Dit`;
- `plane_ids` (the rope ids of one latent grid), `build_dit_meta` (header checks
  and the GGUF swap on `meta`).

Key declarations:
- `Fibo2Dit(config: Fibo2DitConfig)`; `forward(x, *, refs, bundles, image_ids, ref_ids, sigma) -> Tensor`
- `TokenModulation`: which tokens of a block are noisy.

Notes:
- Ported from two sources of the same model, which agree on math and token
  order: ComfyUI 0.43.0 `comfy/ldm/fibo2/model.py` + `comfy/ldm/lumina/model.py`,
  GPL-3.0 (module tree and checkpoint keys), and diffusers 0.42.1
  `models/transformers/transformer_bria_fibo2.py`, Copyright Bria AI and The
  HuggingFace Team, Apache-2.0 (`../edit_engine/LICENSE`; the conformance reference).
- Modified:
  - tokens are unbatched: one run is one image, one tensor `[L, C]`;
  - modulation applied by token span, instead of ComfyUI's in-place slices and
    diffusers' per-token select;
  - plain out-of-place residuals; the rope and norm helpers are
    `../edit_engine/dit_math.py`'s; default SDPA; no masks, no block replacement
    patches, no NTK rope scales, no gradient checkpointing.
- Kept exactly, because they change the output or the checkpoint: Comfy's fused
  layout (`qkv`, `to_kv`, `w13`; `w13` runs whole, then splits, gate half first), gist before
  image before references, clean modulation of gist and references, the image's
  rope plane fixed at `max_gist + 1`, no rope and an unnormed value in cross
  attention, a learned global gate of cross attention.
- Module and parameter names equal the file keys, so a state dict loads without
  renaming, and every `nn.Linear` weight is one file tensor (`runtime.gguf_layers`
  swaps them 1:1).
- Dtypes: the module runs in the dtype of its plain parameters and casts its
  inputs to it. The latent tokens stay the caller's float32 between steps; the
  output is in the run dtype.
- One forward per block, the unit `runtime.large_models` streams.
"""

from __future__ import annotations

import logging
from collections.abc import Sequence
from pathlib import Path
from typing import NamedTuple

import torch
import torch.nn.functional as F
from torch import Tensor, nn

from ...runtime.safetensors_stream import TensorSpan
from ..edit_engine.dit_math import TIMESTEP_DIM, rmsnorm_rope, rope_embed, timestep_embedding
from ..edit_engine.gguf_dit import require_dit_keys
from .config import DIT_OWNER, DIT_PLAIN_TOKENS, MODEL_NAME, ROPE_AXES, Fibo2DitConfig, dit_config_from_keys, gist_count, logical_shapes

log = logging.getLogger(__name__)

#: Epsilon of the final LayerNorm (not the RMS norms' `NORM_EPS`).
_FINAL_NORM_EPS = 1e-6


def plane_ids(rows: int, columns: int, plane: int, *, device: torch.device | str | None = None) -> Tensor:
    """Rope ids `[rows * columns, 3]` (long) of a latent grid on `plane`, row-major: `(plane, row, column)`."""
    grid_rows, grid_columns = torch.meshgrid(torch.arange(rows, device=device), torch.arange(columns, device=device), indexing="ij")
    return torch.stack([torch.full_like(grid_rows, plane), grid_rows, grid_columns], dim=-1).reshape(-1, 3)


def _split_heads(t: Tensor, heads: int) -> Tensor:
    """`[L, H * D]` -> `[1, H, L, D]`."""
    return t.reshape(1, t.shape[0], heads, -1).transpose(1, 2)


def _merge_heads(t: Tensor) -> Tensor:
    """`[1, H, L, D]` -> `[L, H * D]`."""
    return t[0].transpose(0, 1).flatten(1)


class TokenModulation(NamedTuple):
    """How the tokens of one block are modulated.

    `noisy`, `clean`: the `[1, cond_dim]` time conditioning of noisy and clean
    tokens; `clean` is `None` when every token is noisy. `image`: the `(start, end)`
    span of the noisy tokens.
    """

    noisy: Tensor
    clean: Tensor | None
    image: tuple[int, int]


def _by_span(x: Tensor, noisy: Tensor, clean: Tensor | None, image: tuple[int, int]) -> Tensor:
    """`x [L, D]` times `noisy [1, D]` inside the span `image` and `clean [1, D]` outside it."""
    if clean is None:
        return x * noisy
    start, end = image
    return torch.cat([x[:start] * clean, x[start:end] * noisy, x[end:] * clean])


class RMSNorm(nn.Module):
    """RMS norm with a learned `weight`, over the last dimension.

    The variance and its product stay in float32 for a bf16 input, as the reference does:
    a bf16 mean over thousands of values loses bits. The result is in `weight`'s dtype.
    """

    def __init__(self, dim: int, eps: float) -> None:
        super().__init__()
        self.eps = eps
        self.weight = nn.Parameter(torch.ones(dim))

    def forward(self, x: Tensor) -> Tensor:
        """Normalized `x [..., dim]`."""
        variance = x.float().pow(2).mean(-1, keepdim=True)
        return (x * variance.add(self.eps).rsqrt()).to(self.weight.dtype) * self.weight


class SelfAttention(nn.Module):
    """Rope self-attention over one fused `qkv` projection."""

    def __init__(self, dim: int, heads: int, eps: float) -> None:
        super().__init__()
        self.heads = heads
        self.qkv = nn.Linear(dim, 3 * dim, bias=False)
        self.out = nn.Linear(dim, dim, bias=False)
        self.q_norm = RMSNorm(dim // heads, eps)
        self.k_norm = RMSNorm(dim // heads, eps)

    def forward(self, x: Tensor, freqs: Tensor) -> Tensor:
        """`x [L, dim]` -> `[L, dim]`; `freqs` is `rope_embed` of the `L` tokens."""
        q, k, v = (_split_heads(part, self.heads) for part in self.qkv(x).chunk(3, dim=-1))
        q = rmsnorm_rope(q, self.q_norm.weight, freqs, eps=self.q_norm.eps)
        k = rmsnorm_rope(k, self.k_norm.weight, freqs, eps=self.k_norm.eps)
        return self.out(_merge_heads(F.scaled_dot_product_attention(q, k, v)))


class CrossAttention(nn.Module):
    """Attention to `context` without rope: `q` and `k` RMS-normed per head, `v` not.

    Also the Perceiver's self-attention, with `context` = the input.
    """

    def __init__(self, dim: int, heads: int, context_dim: int, eps: float) -> None:
        super().__init__()
        self.heads = heads
        self.to_q = nn.Linear(dim, dim, bias=False)
        self.to_kv = nn.Linear(context_dim, 2 * dim, bias=False)
        self.to_out = nn.Linear(dim, dim, bias=False)
        self.norm_q = RMSNorm(dim // heads, eps)
        self.norm_k = RMSNorm(dim // heads, eps)

    def forward(self, x: Tensor, context: Tensor) -> Tensor:
        """`x [L, dim]`, `context [T, context_dim]` -> `[L, dim]`."""
        k, v = (_split_heads(part, self.heads) for part in self.to_kv(context).chunk(2, dim=-1))
        q = self.norm_q(_split_heads(self.to_q(x), self.heads))
        return self.to_out(_merge_heads(F.scaled_dot_product_attention(q, self.norm_k(k), v)))


class FeedForward(nn.Module):
    """SwiGLU over the fused `w13`: its first half gates its second.

    `w13` runs whole, then splits: a quantized `w13` is one tensor, dequantized once
    per forward.
    """

    def __init__(self, dim: int, hidden: int) -> None:
        super().__init__()
        self.w13 = nn.Linear(dim, 2 * hidden, bias=False)
        self.w2 = nn.Linear(hidden, dim, bias=False)

    def forward(self, x: Tensor) -> Tensor:
        """`x [L, dim]` -> `[L, dim]`."""
        gate, up = self.w13(x).chunk(2, dim=-1)
        return self.w2(F.silu(gate) * up)


class Block(nn.Module):
    """One refiner or main block: rope self-attention, in an injection block gated
    cross-attention to the block's text bundle, then the SwiGLU feed forward.

    `context_dim` makes it an injection block.
    """

    def __init__(self, config: Fibo2DitConfig, context_dim: int | None) -> None:
        super().__init__()
        dim, eps = config.dim, config.eps
        self.attention = SelfAttention(dim, config.heads, eps)
        self.feed_forward = FeedForward(dim, config.ffn_dim)
        self.attention_norm1 = RMSNorm(dim, eps)
        self.ffn_norm1 = RMSNorm(dim, eps)
        self.attention_norm2 = RMSNorm(dim, eps)
        self.ffn_norm2 = RMSNorm(dim, eps)
        self.adaLN_modulation = nn.Sequential(nn.Linear(config.cond_dim, 4 * dim, bias=True))
        self.cross_attention: CrossAttention | None = None
        if context_dim is not None:
            self.cross_attn_norm1 = RMSNorm(dim, eps)
            self.cross_attention = CrossAttention(dim, config.heads, context_dim, eps)
            self.cross_attn_norm2 = RMSNorm(dim, eps)
            self.cross_attn_gate = nn.Parameter(torch.empty(1))

    def _terms(self, cond: Tensor) -> tuple[Tensor, Tensor, Tensor, Tensor]:
        """The attention scale and gate, then the feed-forward scale and gate, each `[1, dim]`."""
        scale_msa, gate_msa, scale_mlp, gate_mlp = self.adaLN_modulation(cond).chunk(4, dim=-1)
        return 1.0 + scale_msa, gate_msa.tanh(), 1.0 + scale_mlp, gate_mlp.tanh()

    def forward(self, x: Tensor, freqs: Tensor, modulation: TokenModulation, context: Tensor | None = None) -> Tensor:
        """`x [L, dim]` -> `[L, dim]`; `context` is required exactly by an injection block."""
        if self.cross_attention is not None and context is None:
            raise ValueError(f"{DIT_OWNER}: блоку инъекции не передан текст")
        noisy = self._terms(modulation.noisy)
        clean = (None, None, None, None) if modulation.clean is None else self._terms(modulation.clean)
        scaled = _by_span(self.attention_norm1(x), noisy[0], clean[0], modulation.image)
        x = x + _by_span(self.attention_norm2(self.attention(scaled, freqs)), noisy[1], clean[1], modulation.image)
        if self.cross_attention is not None:
            cross = self.cross_attention(self.cross_attn_norm1(x), context)
            x = x + self.cross_attn_gate.tanh() * self.cross_attn_norm2(cross)
        scaled = _by_span(self.ffn_norm1(x), noisy[2], clean[2], modulation.image)
        return x + _by_span(self.ffn_norm2(self.feed_forward(scaled)), noisy[3], clean[3], modulation.image)


class PerceiverLayer(nn.Module):
    """Gist tokens read the text, then each other, then a feed forward; plain residuals, no modulation."""

    def __init__(self, config: Fibo2DitConfig) -> None:
        super().__init__()
        dim, heads, eps = config.dim, config.heads, config.eps
        self.cross_attn_norm = RMSNorm(dim, eps)
        self.cross_attention = CrossAttention(dim, heads, config.text_dim, eps)
        self.self_attn_norm = RMSNorm(dim, eps)
        self.self_attention = CrossAttention(dim, heads, dim, eps)
        self.ffn_norm = RMSNorm(dim, eps)
        self.ffn = FeedForward(dim, config.ffn_dim)

    def forward(self, x: Tensor, context: Tensor) -> Tensor:
        """`x [G, dim]`, `context [T, text_dim]` -> `[G, dim]`."""
        x = x + self.cross_attention(self.cross_attn_norm(x), context)
        normed = self.self_attn_norm(x)
        x = x + self.self_attention(normed, normed)
        return x + self.ffn(self.ffn_norm(x))


class Perceiver(nn.Module):
    """Squeezes the first text bundle into gist tokens."""

    def __init__(self, config: Fibo2DitConfig) -> None:
        super().__init__()
        self.latent_queries = nn.Parameter(torch.empty(config.max_gist, config.dim))
        self.layers = nn.ModuleList([PerceiverLayer(config) for _ in range(config.perceiver_layers)])
        self.norm_out = RMSNorm(config.dim, config.eps)

    def forward(self, context: Tensor, count: int) -> Tensor:
        """`context [T, text_dim]` -> `[count, dim]`."""
        x = self.latent_queries[:count]
        for layer in self.layers:
            x = layer(x, context)
        return self.norm_out(x)


class TimeEmbedder(nn.Module):
    """Sinusoidal embedding of `1000 * sigma` through an MLP."""

    def __init__(self, hidden: int, out_dim: int) -> None:
        super().__init__()
        self.mlp = nn.Sequential(nn.Linear(TIMESTEP_DIM, hidden, bias=True), nn.SiLU(), nn.Linear(hidden, out_dim, bias=True))

    def forward(self, sigma: Tensor, dtype: torch.dtype) -> Tensor:
        """`sigma [1]` (float32) -> `[1, out_dim]` in `dtype`. The sinusoids stay float32 until here."""
        return self.mlp(timestep_embedding(sigma).to(dtype))


class FinalLayer(nn.Module):
    """Non-affine LayerNorm scaled by the condition, then the projection to latent channels."""

    def __init__(self, dim: int, cond_dim: int, out_channels: int) -> None:
        super().__init__()
        self.linear = nn.Linear(dim, out_channels, bias=True)
        self.adaLN_modulation = nn.Sequential(nn.SiLU(), nn.Linear(cond_dim, dim, bias=True))

    def forward(self, x: Tensor, cond: Tensor) -> Tensor:
        """`x [N, dim]`, `cond [1, cond_dim]` -> `[N, out_channels]`."""
        scale = 1.0 + self.adaLN_modulation(cond)
        return self.linear(F.layer_norm(x, (x.shape[-1],), eps=_FINAL_NORM_EPS) * scale)


class Fibo2Dit(nn.Module):
    """The Fibo 2.0 transformer, dimensions from `config`.

    Parameter names equal the Comfy file keys. Built on `meta` by `build_dit_meta`
    and filled by the large-model manager; a plain construction leaves the
    `torch.empty` parameters uninitialized.
    """

    def __init__(self, config: Fibo2DitConfig) -> None:
        super().__init__()
        self.config = config
        self.x_embedder = nn.Linear(config.in_channels, config.dim, bias=True)
        self.t_embedder = TimeEmbedder(config.time_hidden, config.cond_dim)
        self.noise_refiner = nn.ModuleList([Block(config, None) for _ in range(config.refiner_layers)])
        self.perceiver = Perceiver(config)
        injection = frozenset(config.injection_layers)
        self.layers = nn.ModuleList([Block(config, config.text_dim if i in injection else None) for i in range(config.layers)])
        self.final_layer = FinalLayer(config.dim, config.cond_dim, config.in_channels)

    def _check_input(self, x: Tensor, refs: Tensor | None, bundles: Sequence[Tensor], image_ids: Tensor, ref_ids: Tensor | None, sigma: Tensor) -> None:
        """Refuse inputs that would otherwise fail deep inside a block, or silently run the wrong tokens."""
        config = self.config
        if x.dim() != 2 or x.shape[0] == 0 or x.shape[1] != config.in_channels:
            raise ValueError(f"Fibo2Dit: токены изображения формы {tuple(x.shape)}, ожидается [N, {config.in_channels}]")
        if image_ids.shape != (x.shape[0], 3):
            raise ValueError(f"Fibo2Dit: id изображения формы {tuple(image_ids.shape)}, ожидается [{x.shape[0]}, 3]")
        if (refs is None) != (ref_ids is None):
            raise ValueError("Fibo2Dit: refs и ref_ids передаются только вместе")
        if refs is not None and ref_ids is not None and (refs.dim() != 2 or refs.shape[1] != config.in_channels or ref_ids.shape != (refs.shape[0], 3)):
            raise ValueError(f"Fibo2Dit: токены референсов {tuple(refs.shape)} и id {tuple(ref_ids.shape)} не согласованы")
        if len(bundles) != config.text_bundles:
            raise ValueError(f"Fibo2Dit: передано {len(bundles)} пачек текста, модель читает {config.text_bundles}")
        if sigma.numel() != 1:
            raise ValueError(f"Fibo2Dit: sigma формы {tuple(sigma.shape)}, ожидается одно значение")

    def forward(
        self,
        x: Tensor,
        *,
        refs: Tensor | None,
        bundles: Sequence[Tensor],
        image_ids: Tensor,
        ref_ids: Tensor | None,
        sigma: Tensor,
    ) -> Tensor:
        """Velocity `[N, in_channels]` of the image tokens, in the run dtype.

        `x [N, in_channels]`: noisy image tokens. `refs [R, in_channels]`: every
        reference's clean tokens one after another, or `None`; `ref_ids [R, 3]` their
        rope ids (`plane_ids` on `config.reference_plane(k)`), `image_ids [N, 3]` the
        image's on `config.image_plane`. `bundles`: `config.text_bundles` tensors
        `[T, text_dim]`, the Perceiver's first; `T` includes the image tokens of the
        prompt and sets the gist count. `sigma`: one value in `[0, 1]`.

        # Raises
        `ValueError` for inputs of the wrong shape or count.
        """
        self._check_input(x, refs, bundles, image_ids, ref_ids, sigma)
        config = self.config
        dtype = self.perceiver.latent_queries.dtype
        time = sigma.reshape(1).float()
        noisy = self.t_embedder(time, dtype)
        clean = self.t_embedder(torch.zeros_like(time), dtype)

        image_tokens = x.shape[0]
        tokens = x if refs is None else torch.cat([x, refs])
        h = self.x_embedder(tokens.to(dtype))

        gist = gist_count(bundles[0].shape[0], config.max_gist)
        gist_ids = torch.zeros(gist, 3, dtype=torch.float64, device=x.device)
        gist_ids[:, 0] = torch.arange(1, gist + 1, dtype=torch.float64, device=x.device)
        ids = [gist_ids, image_ids.to(torch.float64)]
        if ref_ids is not None:
            ids.append(ref_ids.to(torch.float64))
        freqs = rope_embed(torch.cat(ids)[None], config.axes_dim, config.theta)

        # Every token is noisy without references, so the clean terms are never computed.
        refiner = TokenModulation(noisy, None if refs is None else clean, (0, image_tokens))
        refiner_freqs = freqs[:, :, gist:]
        for block in self.noise_refiner:
            h = block(h, refiner_freqs, refiner)

        h = torch.cat([self.perceiver(bundles[0].to(dtype), gist), h])
        stream = TokenModulation(noisy, clean, (gist, gist + image_tokens))
        text = dict(zip(config.injection_layers, bundles[1:], strict=True))
        for index, block in enumerate(self.layers):
            context = text.get(index)
            h = block(h, freqs, stream, None if context is None else context.to(dtype))
        return self.final_layer(h[gist : gist + image_tokens], noisy)


def build_dit_meta(spans: Sequence[TensorSpan], *, source: Path, format_id: str, axes_dim: tuple[int, ...] = ROPE_AXES) -> Fibo2Dit:
    """The `Fibo2Dit` of a checkpoint header on `meta`, its quantized linears swapped.

    Derives the config from `spans` (`dit_config_from_keys`), then checks the
    file's whole key set and every shape against the built model
    (`edit_engine.gguf_dit.require_dit_keys`), which works for a safetensors file
    too: its spans are all plain. A block-quantized weight becomes a `GgufLinear`
    computing in bf16. Header facts only, no tensor byte is read. `source` and
    `format_id` name the file in a refusal; `axes_dim` as in `dit_config_from_keys`.

    # Raises
    `ValueError` as `dit_config_from_keys` and `require_dit_keys`.
    """
    from ...runtime.gguf_layers import swap_gguf_modules

    config = dit_config_from_keys(logical_shapes(spans), source=source, format_id=format_id, axes_dim=axes_dim)
    with torch.device("meta"):
        model = Fibo2Dit(config)
    expected = {name: tuple(value.shape) for name, value in model.state_dict().items()}
    linear_weights = frozenset(f"{name}.weight" for name, module in model.named_modules() if isinstance(module, nn.Linear))
    quant_types = require_dit_keys(
        spans,
        expected,
        linear_weights=linear_weights,
        source=source,
        format_id=format_id,
        owner=DIT_OWNER,
        model=MODEL_NAME,
        plain_tokens=DIT_PLAIN_TOKENS,
    )
    swapped = swap_gguf_modules(model, quant_types, compute_dtype=torch.bfloat16)
    log.debug("%s: %s: заменено слоёв GGUF: %d", DIT_OWNER, source.name, swapped)
    return model
