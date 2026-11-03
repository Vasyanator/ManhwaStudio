"""
File: modules/ai_backend/inpaint/zits/vendor/tsr_model.py

Purpose:
The ZITS TSR network: restores the edge and line maps inside the hole at
256 x 256 (the masked image, edges, lines and mask in; edge and line logits
out).

Key declarations:
- `EdgeLineGPTConfig` - the attribute bag the blocks read;
- `EdgeLineGPT256RelBCE` - the network; inference entry
  `forward_with_logits`.

Notes:
- Ported from DQiaole/ZITS_inpainting `src/models/TSR_model.py`
  (commit 6f4a47bb03bfb82a4860fc55ae0719ab0db8f6eb), licensed under the Apache
  License, Version 2.0 (see `LICENSE` in this directory).
- Modified:
  - only the inference path is kept: the training `forward` (BCE loss),
    `configure_optimizers`, `_init_weights` (overwritten by the checkpoint) and
    the parameter-count log line are dropped, and with them the members only
    they used (`act_last`, `get_block_size`; neither holds a weight);
  - type hints and docstrings added. Module, parameter and buffer names are
    unchanged: they are the checkpoint keys.
"""

from __future__ import annotations

import torch
from torch import nn

from .transformer import BlockAxial, my_Block_2


class EdgeLineGPTConfig:
    """Hyperparameters of `EdgeLineGPT256RelBCE`, set as attributes from keyword arguments."""

    embd_pdrop = 0.1
    resid_pdrop = 0.1
    attn_pdrop = 0.1

    def __init__(self, **kwargs: object) -> None:
        for k, v in kwargs.items():
            setattr(self, k, v)


class EdgeLineGPT256RelBCE(nn.Module):
    """Convolutional encoder to a 32x32 token grid, axial / full transformer blocks, convolutional decoder.

    Input maps are (B, 1 or 3, 256, 256); the answer is two (B, 1, 256, 256)
    logit maps (edge, line).
    """

    def __init__(self, config: EdgeLineGPTConfig) -> None:
        super().__init__()

        self.pad1 = nn.ReflectionPad2d(3)
        self.conv1 = nn.Conv2d(in_channels=6, out_channels=64, kernel_size=7, padding=0)
        self.act = nn.ReLU(True)

        self.conv2 = nn.Conv2d(in_channels=64, out_channels=128, kernel_size=4, stride=2, padding=1)

        self.conv3 = nn.Conv2d(in_channels=128, out_channels=256, kernel_size=4, stride=2, padding=1)

        self.conv4 = nn.Conv2d(in_channels=256, out_channels=256, kernel_size=4, stride=2, padding=1)

        self.pos_emb = nn.Parameter(torch.zeros(1, 1024, 256))
        self.drop = nn.Dropout(config.embd_pdrop)
        # transformer, input: 32*32*config.n_embd
        blocks = []
        for _ in range(config.n_layer // 2):
            blocks.append(BlockAxial(config))
            blocks.append(my_Block_2(config))
        self.blocks = nn.Sequential(*blocks)
        # decoder, input: 32*32*config.n_embd
        self.ln_f = nn.LayerNorm(256)

        self.convt1 = nn.ConvTranspose2d(256, 256, kernel_size=4, stride=2, padding=1)

        self.convt2 = nn.ConvTranspose2d(256, 128, kernel_size=4, stride=2, padding=1)

        self.convt3 = nn.ConvTranspose2d(128, 64, kernel_size=4, stride=2, padding=1)

        self.padt = nn.ReflectionPad2d(3)
        self.convt4 = nn.Conv2d(in_channels=64, out_channels=2, kernel_size=7, padding=0)

        self.block_size = 32
        self.config = config

    def forward_with_logits(self, img_idx: torch.Tensor, edge_idx: torch.Tensor, line_idx: torch.Tensor, masks: torch.Tensor) -> tuple[torch.Tensor, torch.Tensor]:
        """Predict edge and line logits.

        `img_idx` (B, 3, 256, 256) in -1..1, `edge_idx` / `line_idx` / `masks`
        (B, 1, 256, 256) in 0..1 (mask 1 = hole). Hole pixels of the inputs are
        zeroed here. Answers `(edge_logits, line_logits)`, each (B, 1, 256, 256).
        """
        img_idx = img_idx * (1 - masks)
        edge_idx = edge_idx * (1 - masks)
        line_idx = line_idx * (1 - masks)
        x = torch.cat((img_idx, edge_idx, line_idx, masks), dim=1)
        x = self.pad1(x)
        x = self.conv1(x)
        x = self.act(x)

        x = self.conv2(x)
        x = self.act(x)

        x = self.conv3(x)
        x = self.act(x)

        x = self.conv4(x)
        x = self.act(x)

        [b, c, h, w] = x.shape
        x = x.view(b, c, h * w).transpose(1, 2).contiguous()

        position_embeddings = self.pos_emb[:, :h * w, :]  # each position maps to a (learnable) vector
        x = self.drop(x + position_embeddings)  # [b,hw,c]
        x = x.permute(0, 2, 1).reshape(b, c, h, w)

        x = self.blocks(x)
        x = x.permute(0, 2, 3, 1)
        x = self.ln_f(x).permute(0, 3, 1, 2).contiguous()

        x = self.convt1(x)
        x = self.act(x)

        x = self.convt2(x)
        x = self.act(x)

        x = self.convt3(x)
        x = self.act(x)

        x = self.padt(x)
        x = self.convt4(x)

        edge, line = torch.split(x, [1, 1], dim=1)

        return edge, line
