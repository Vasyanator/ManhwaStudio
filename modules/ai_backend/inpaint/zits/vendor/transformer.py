"""
File: modules/ai_backend/inpaint/zits/vendor/transformer.py

Purpose:
Transformer blocks of the ZITS TSR (transformer structure restoration) network
(`tsr_model.EdgeLineGPT256RelBCE`): axial attention with relative position
bias, and a plain full-attention block.

Key declarations:
- `BlockAxial` - row + column attention on a 32x32 token grid;
- `my_Block_2` - full self-attention + GELU2 MLP block;
- `SelfAttention`, `AxialAttention`, `CausalSelfAttention`, `GELU`, `GELU2`.

Notes:
- Ported from DQiaole/ZITS_inpainting `src/models/transformer.py`
  (commit 6f4a47bb03bfb82a4860fc55ae0719ab0db8f6eb), licensed under the Apache
  License, Version 2.0 (see `LICENSE` in this directory).
- Modified:
  - the attention-map outputs (`return_att`, and `debug`) are dropped: nothing
    in inference requests them;
  - `AxialAttention._cal_1d_pos_emb` builds its position ids on the hidden
    states' device (upstream built them on the CPU and relied on `type_as` to
    move the one-hot matrix);
  - the attention-mask branch of `SelfAttention` is dropped (always called
    without a mask);
  - the `n_embd % n_head` asserts are `ValueError`s;
  - the unused `rel_pos_bins` argument of `AxialAttention` and the empty
    `__init__` overrides of `GELU` / `GELU2` are dropped;
  - type hints and docstrings added. Module, parameter and buffer names are
    unchanged: they are the checkpoint keys (including the unused
    `CausalSelfAttention.mask` buffer, which the checkpoint carries).
"""

from __future__ import annotations

import math

import torch
from torch import nn
from torch.nn import functional as F


def gelu(x: torch.Tensor) -> torch.Tensor:
    """Exact (erf) GELU."""
    return x * 0.5 * (1.0 + torch.erf(x / math.sqrt(2.0)))


class GELU(nn.Module):
    """Module form of `gelu`."""

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        """Apply `gelu`."""
        return gelu(x)


class GELU2(nn.Module):
    """The sigmoid approximation of GELU: `x * sigmoid(1.702 x)`."""

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        """Apply the approximation."""
        return x * torch.sigmoid(1.702 * x)


def _require_heads(n_embd: int, n_head: int) -> None:
    """Refuse an embedding width that the head count does not divide."""
    if n_embd % n_head != 0:
        raise ValueError(f"n_embd {n_embd} is not divisible by n_head {n_head}")


class SelfAttention(nn.Module):
    """Multi-head self-attention with an optional additive bias (no mask) and an output projection."""

    def __init__(self, n_embd: int, n_head: int, attn_pdrop: float, resid_pdrop: float) -> None:
        super().__init__()
        _require_heads(n_embd, n_head)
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

    def forward(self, x: torch.Tensor, rel_pos: torch.Tensor | None = None) -> torch.Tensor:
        """Attend over `x` (B, T, C); `rel_pos` (1 or B, n_head, T, T) is added to the logits."""
        B, T, C = x.size()

        # calculate query, key, values for all heads in batch and move head forward to be the batch dim
        k = self.key(x).view(B, T, self.n_head, C // self.n_head).transpose(1, 2)  # (B, nh, T, hs)
        q = self.query(x).view(B, T, self.n_head, C // self.n_head).transpose(1, 2)  # (B, nh, T, hs)
        v = self.value(x).view(B, T, self.n_head, C // self.n_head).transpose(1, 2)  # (B, nh, T, hs)

        # (B, nh, T, hs) x (B, nh, hs, T) -> (B, nh, T, T)
        att = (q @ k.transpose(-2, -1)) * (1.0 / math.sqrt(k.size(-1)))
        if rel_pos is not None:
            att += rel_pos

        att = F.softmax(att, dim=-1)
        att = self.attn_drop(att)
        y = att @ v  # (B, nh, T, T) x (B, nh, T, hs) -> (B, nh, T, hs)
        y = y.transpose(1, 2).contiguous().view(B, T, C)  # re-assemble all head outputs side by side

        # output projection
        return self.resid_drop(self.proj(y))


class AxialAttention(nn.Module):
    """Row attention + column attention (each with a learned 1D relative position bias) and an MLP."""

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
        """The (1, n_head, L, L) relative position bias for sequences of `hidden_states` (B, L, D)."""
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
        """Apply the block to `x` (B, C, H, W); the shape is kept."""
        [b, c, h, w] = x.shape
        x0 = x.clone()
        x0 = x0.permute(0, 2, 3, 1).reshape(b, h * w, c)

        # ROW ATTENTION
        x = x.permute(0, 3, 2, 1).reshape(b * w, h, c)
        if self.add_rel_pos:
            row_rel_pos = self._cal_1d_pos_emb(x, rel_pos_onehot_size=h, row=True)
        else:
            row_rel_pos = None
        x_row = self.attn_row(self.rln1(x), row_rel_pos)
        x_row = x_row.reshape(b, w, h, c).permute(0, 2, 1, 3).reshape(b, h * w, c)

        # COL ATTENTION
        x = x.reshape(b, w, h, c).permute(0, 2, 1, 3).reshape(b * h, w, c)
        if self.add_rel_pos:
            col_rel_pos = self._cal_1d_pos_emb(x, rel_pos_onehot_size=w, row=False)
        else:
            col_rel_pos = None
        x_col = self.attn_col(self.cln1(x), col_rel_pos)
        x_col = x_col.reshape(b, h, w, c).reshape(b, h * w, c)

        # [B,HW,C]
        x = x0 + x_row + x_col
        x = x + self.ff(self.ln2(x))
        x = x.reshape(b, h, w, c).permute(0, 3, 1, 2)

        return x.contiguous()


class BlockAxial(AxialAttention):
    """`AxialAttention` on the TSR's 32x32 token grid with the config's widths."""

    def __init__(self, config: object) -> None:
        super().__init__(config.n_embd, config.n_head, config.attn_pdrop, config.resid_pdrop, 32, 32)


class CausalSelfAttention(nn.Module):
    """Full multi-head self-attention (despite the upstream name, no causal mask is applied)."""

    def __init__(self, config: object) -> None:
        super().__init__()
        _require_heads(config.n_embd, config.n_head)
        # key, query, value projections for all heads
        self.key = nn.Linear(config.n_embd, config.n_embd)
        self.query = nn.Linear(config.n_embd, config.n_embd)
        self.value = nn.Linear(config.n_embd, config.n_embd)
        # regularization
        self.attn_drop = nn.Dropout(config.attn_pdrop)
        self.resid_drop = nn.Dropout(config.resid_pdrop)
        # output projection
        self.proj = nn.Linear(config.n_embd, config.n_embd)

        # Never read by `forward`; kept because it is a persistent buffer of the
        # released checkpoint, which a strict key check requires.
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

        # (B, nh, T, hs) x (B, nh, hs, T) -> (B, nh, T, T)
        att = (q @ k.transpose(-2, -1)) * (1.0 / math.sqrt(k.size(-1)))

        att = F.softmax(att, dim=-1)
        att = self.attn_drop(att)
        y = att @ v  # (B, nh, T, T) x (B, nh, T, hs) -> (B, nh, T, hs)
        y = y.transpose(1, 2).contiguous().view(B, T, C)  # re-assemble all head outputs side by side

        # output projection
        return self.resid_drop(self.proj(y))


class my_Block_2(nn.Module):
    """Transformer block with the original GELU2 MLP, on a (B, C, H, W) token grid."""

    def __init__(self, config: object) -> None:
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
        """Apply the block to `x` (B, C, H, W); the shape is kept."""
        [b, c, h, w] = x.shape
        x = x.permute(0, 2, 3, 1).reshape(b, h * w, c)
        x = x + self.attn(self.ln1(x))
        x = x + self.mlp(self.ln2(x))
        x = x.reshape(b, h, w, c).permute(0, 3, 1, 2)
        return x.contiguous()
