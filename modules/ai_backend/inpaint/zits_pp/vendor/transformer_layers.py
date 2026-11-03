"""
File: modules/ai_backend/inpaint/zits_pp/vendor/transformer_layers.py

Purpose:
The transformer blocks of the ZITS++ edge/line structure transformer (TSR):
axial attention with relative position bias, and a plain transformer block,
over the 32 x 32 token grid of the 256 x 256 structure input.

Key declarations:
- `SelfAttention` - multi-head attention with an optional additive bias;
- `AxialAttention` / `BlockAxial` - row + column attention block;
- `CausalSelfAttention` / `my_Block_2` - the plain block (its `mask` buffer is
  part of the checkpoint but not applied, as upstream);
- `EdgeLineGPTConfig`, `model_config` - the TSR hyper-parameters.

Notes:
- Ported from stablecabal/gyre
  `gyre/pipeline/inpainting/zitspp/transformer_layers.py` (commit
  a824b122ac64c54710761e0211d8f25e4b60bdf8), itself from ewrfcas/ZITS-PlusPlus
  `networks/transformer_layers.py`; licensed under the Apache License,
  Version 2.0 (see `LICENSE` in `zits_pp/`).
- Modified:
  - subset to the classes the edge/line TSR builds; dropped `TransformerBlock`,
    `PositionEmbedding`, `AxialZeroAttention`, `SingleAxialAttention`,
    `VanillaAttention`, `BlockRel`, `SequenceAxialAttention`;
  - the `return_att` / `debug` attention-score outputs dropped (inference never
    asks for them), so `SelfAttention.forward` and `AxialAttention.forward`
    always answer the tensor;
  - `SelfAttention`'s `assert` on the head split is a `ValueError`;
  - the relative-position index is built on the input's device instead of the
    CPU (upstream moved it there afterwards through `type_as`; same values);
  - file header, type hints and docstrings added; unused `logging` / `numpy`
    imports dropped.
  The computation, module, parameter and buffer names (checkpoint keys) are
  unchanged.
"""

from __future__ import annotations

import math

import torch
import torch.nn as nn
from torch.nn import functional as F


def gelu(x: torch.Tensor) -> torch.Tensor:
    """The exact (erf) GELU activation."""
    return x * 0.5 * (1.0 + torch.erf(x / math.sqrt(2.0)))


class GELU(nn.Module):
    """Module wrapper of `gelu`."""

    def __init__(self) -> None:
        super().__init__()

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        """Apply `gelu`."""
        return gelu(x)


class SelfAttention(nn.Module):
    """Multi-head self-attention over (B, T, C) with an optional additive bias and an output projection.

    Raises `ValueError` at construction when `n_embd` is not divisible by `n_head`.
    """

    def __init__(self, n_embd: int, n_head: int, attn_pdrop: float, resid_pdrop: float) -> None:
        super().__init__()
        if n_embd % n_head != 0:
            raise ValueError(f"SelfAttention: n_embd {n_embd} is not divisible by n_head {n_head}")
        # key, query, value projections for all heads
        self.key = nn.Linear(n_embd, n_embd)
        self.query = nn.Linear(n_embd, n_embd)
        self.value = nn.Linear(n_embd, n_embd)
        # regularization
        self.attn_drop = nn.Dropout(attn_pdrop)
        self.resid_drop = nn.Dropout(resid_pdrop)
        # output projection
        self.proj = nn.Linear(n_embd, n_embd)
        self.n_head = n_head

    def forward(
        self,
        x: torch.Tensor,
        mask: torch.Tensor | None = None,
        rel_pos: torch.Tensor | None = None,
    ) -> torch.Tensor:
        """Attend over `x` (B, T, C); `rel_pos` (B or 1, nh, T, T) is added to the logits, `mask == 1` blanks them."""
        B, T, C = x.size()

        # calculate query, key, values for all heads in batch and move head forward to be the batch dim
        k = self.key(x).view(B, T, self.n_head, C // self.n_head).transpose(1, 2)  # (B, nh, T, hs)
        q = self.query(x).view(B, T, self.n_head, C // self.n_head).transpose(1, 2)  # (B, nh, T, hs)
        v = self.value(x).view(B, T, self.n_head, C // self.n_head).transpose(1, 2)  # (B, nh, T, hs)

        # Self-attend: (B, nh, T, hs) x (B, nh, hs, T) -> (B, nh, T, T)
        att = (q @ k.transpose(-2, -1)) * (1.0 / math.sqrt(k.size(-1)))
        if rel_pos is not None:
            att += rel_pos
        if mask is not None:  # maybe we don't need mask in axial-transformer
            # mask:[B,1,L(1),L]
            att = att.masked_fill(mask == 1, float('-inf'))

        att = F.softmax(att, dim=-1)
        att = self.attn_drop(att)
        y = att @ v  # (B, nh, T, T) x (B, nh, T, hs) -> (B, nh, T, hs)
        y = y.transpose(1, 2).contiguous().view(B, T, C)  # re-assemble all head outputs side by side

        # output projection
        return self.resid_drop(self.proj(y))


class AxialAttention(nn.Module):
    """Row attention + column attention with learned relative-position biases, then a feed-forward.

    `H` and `W` fix the size of the bias tables (the token grid the
    checkpoint was trained on).
    """

    def __init__(self, n_embd: int, n_head: int, attn_pdrop: float, resid_pdrop: float, H: int, W: int,
                 add_rel_pos: bool = True) -> None:
        super().__init__()

        self.rln1 = nn.LayerNorm(n_embd, eps=1e-4)
        self.cln1 = nn.LayerNorm(n_embd, eps=1e-4)
        self.ln2 = nn.LayerNorm(n_embd, eps=1e-4)
        self.attn_row = SelfAttention(n_embd, n_head, attn_pdrop, resid_pdrop)
        self.attn_col = SelfAttention(n_embd, n_head, attn_pdrop, resid_pdrop)
        self.ff = nn.Sequential(
            nn.Linear(n_embd, 4 * n_embd),
            GELU(),
            nn.Linear(4 * n_embd, n_embd),
            nn.Dropout(resid_pdrop),
        )

        self.add_rel_pos = add_rel_pos
        self.row_rel_pos_bias = nn.Linear(2 * H - 1, n_head, bias=False)
        self.col_rel_pos_bias = nn.Linear(2 * W - 1, n_head, bias=False)

    def _cal_1d_pos_emb(self, hidden_states: torch.Tensor, rel_pos_onehot_size: int, row: bool = True) -> torch.Tensor:
        """The (1, nh, L, L) relative-position bias for a sequence of `hidden_states.shape[1]` tokens."""
        # hidden_states:[B,L,D], [1,L]
        position_ids = torch.arange(hidden_states.shape[1], dtype=torch.long, device=hidden_states.device).unsqueeze(0)
        # [1,1,L]-[1,L,1]-->[1,L,L]
        rel_pos_mat = position_ids.unsqueeze(-2) - position_ids.unsqueeze(-1)
        rel_pos_mat -= torch.min(rel_pos_mat)
        # [1,L,L]->[1,L,L,D]
        rel_pos = F.one_hot(rel_pos_mat, num_classes=rel_pos_onehot_size * 2 - 1).type_as(hidden_states)
        # [1,L,L,D]->[1,L,L,H]->[1,H,L,L]
        if row:
            rel_pos = self.row_rel_pos_bias(rel_pos).permute(0, 3, 1, 2)
        else:
            rel_pos = self.col_rel_pos_bias(rel_pos).permute(0, 3, 1, 2)

        return rel_pos.contiguous()

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        """Transform `x` (B, C, H, W) into a tensor of the same shape."""
        [b, c, h, w] = x.shape
        x0 = x.clone()
        x0 = x0.permute(0, 2, 3, 1).reshape(b, h * w, c)

        # ROW ATTENTION
        x = x.permute(0, 3, 2, 1).reshape(b * w, h, c)
        row_rel_pos = self._cal_1d_pos_emb(x, rel_pos_onehot_size=h, row=True) if self.add_rel_pos else None
        x_row = self.attn_row(self.rln1(x), None, row_rel_pos)
        x_row = x_row.reshape(b, w, h, c).permute(0, 2, 1, 3).reshape(b, h * w, c)

        # COL ATTENTION
        x = x.reshape(b, w, h, c).permute(0, 2, 1, 3).reshape(b * h, w, c)
        col_rel_pos = self._cal_1d_pos_emb(x, rel_pos_onehot_size=w, row=False) if self.add_rel_pos else None
        x_col = self.attn_col(self.cln1(x), None, col_rel_pos)
        x_col = x_col.reshape(b, h, w, c).reshape(b, h * w, c)

        # [B,HW,C]
        x = x0 + x_row + x_col
        x = x + self.ff(self.ln2(x))
        x = x.reshape(b, h, w, c).permute(0, 3, 1, 2)

        return x.contiguous()


class BlockAxial(AxialAttention):
    """`AxialAttention` on the TSR's 32 x 32 token grid."""

    def __init__(self, config: EdgeLineGPTConfig) -> None:
        super().__init__(config.n_embd, config.n_head, config.attn_pdrop, config.resid_pdrop, 32, 32)


class CausalSelfAttention(nn.Module):
    """Plain multi-head self-attention.

    The registered lower-triangular `mask` buffer is a checkpoint key but is
    never applied (upstream behaviour: the attention is not causal at all).
    """

    def __init__(self, config: EdgeLineGPTConfig) -> None:
        super().__init__()
        if config.n_embd % config.n_head != 0:
            raise ValueError(f"CausalSelfAttention: n_embd {config.n_embd} is not divisible by n_head {config.n_head}")
        # key, query, value projections for all heads
        self.key = nn.Linear(config.n_embd, config.n_embd)
        self.query = nn.Linear(config.n_embd, config.n_embd)
        self.value = nn.Linear(config.n_embd, config.n_embd)
        # regularization
        self.attn_drop = nn.Dropout(config.attn_pdrop)
        self.resid_drop = nn.Dropout(config.resid_pdrop)
        # output projection
        self.proj = nn.Linear(config.n_embd, config.n_embd)

        self.register_buffer("mask", torch.tril(torch.ones(config.block_size, config.block_size))
                             .view(1, 1, config.block_size, config.block_size))
        self.n_head = config.n_head

        self.config = config

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        """Attend over `x` (B, T, C)."""
        B, T, C = x.size()

        # calculate query, key, values for all heads in batch and move head forward to be the batch dim
        k = self.key(x).view(B, T, self.n_head, C // self.n_head).transpose(1, 2)  # (B, nh, T, hs)
        q = self.query(x).view(B, T, self.n_head, C // self.n_head).transpose(1, 2)  # (B, nh, T, hs)
        v = self.value(x).view(B, T, self.n_head, C // self.n_head).transpose(1, 2)  # (B, nh, T, hs)

        # Self-attend: (B, nh, T, hs) x (B, nh, hs, T) -> (B, nh, T, T)
        att = (q @ k.transpose(-2, -1)) * (1.0 / math.sqrt(k.size(-1)))

        att = F.softmax(att, dim=-1)
        att = self.attn_drop(att)
        y = att @ v  # (B, nh, T, T) x (B, nh, T, hs) -> (B, nh, T, hs)
        y = y.transpose(1, 2).contiguous().view(B, T, C)  # re-assemble all head outputs side by side

        # output projection
        return self.resid_drop(self.proj(y))


class GELU2(nn.Module):
    """The sigmoid approximation of GELU, `x * sigmoid(1.702 x)`."""

    def __init__(self) -> None:
        super().__init__()

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        """Apply the approximation."""
        return x * torch.sigmoid(1.702 * x)


class my_Block_2(nn.Module):  # noqa: N801 - upstream class name, kept for traceability
    """Transformer block (attention + GELU2 MLP) over a (B, C, H, W) grid flattened to tokens."""

    def __init__(self, config: EdgeLineGPTConfig) -> None:
        super().__init__()
        self.ln1 = nn.LayerNorm(config.n_embd)
        self.ln2 = nn.LayerNorm(config.n_embd)
        self.attn = CausalSelfAttention(config)
        self.mlp = nn.Sequential(
            nn.Linear(config.n_embd, 4 * config.n_embd),
            GELU2(),
            nn.Linear(4 * config.n_embd, config.n_embd),
            nn.Dropout(config.resid_pdrop),
        )

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        """Transform `x` (B, C, H, W) into a tensor of the same shape."""
        [b, c, h, w] = x.shape
        x = x.permute(0, 2, 3, 1).reshape(b, h * w, c)
        x = x + self.attn(self.ln1(x))
        x = x + self.mlp(self.ln2(x))
        x = x.reshape(b, h, w, c).permute(0, 3, 1, 2)
        return x.contiguous()


class EdgeLineGPTConfig:
    """TSR hyper-parameters: dropouts, embedding width, block size, layer and head counts."""

    embd_pdrop = 0.1
    resid_pdrop = 0.1
    attn_pdrop = 0.1

    def __init__(self, **kwargs: float | int) -> None:
        for k, v in kwargs.items():
            setattr(self, k, v)


model_config = EdgeLineGPTConfig(embd_pdrop=0.0, resid_pdrop=0.0, n_embd=256, block_size=32,
                                 attn_pdrop=0.0, n_layer=16, n_head=8)
