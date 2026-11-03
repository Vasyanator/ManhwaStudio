"""
File: modules/ai_backend/inpaint/zits/vendor/ftr_model.py

Purpose:
The ZITS FTR stage as one inference module: the structure encoder and the FFC
generator wired the way the authors' inpainting module runs them.

Key declarations:
- `FtrInpainter` - `str_encoder` (`lama.StructureEncoder`) + `generator`
  (`lama.ReZeroFFC`); `forward(image, mask, edge, line, rel_pos, direct)`
  answers the predicted RGB (not yet composited).

Notes:
- Ported from DQiaole/ZITS_inpainting `src/models/FTR_model.py`
  (commit 6f4a47bb03bfb82a4860fc55ae0719ab0db8f6eb), licensed under the Apache
  License, Version 2.0 (see `LICENSE` in this directory).
- Modified:
  - only the inference forward of `DefaultInpaintingTrainingModule` is kept,
    as `FtrInpainter.forward` taking tensors instead of a batch dict; its
    checkpoint loading, the structure upsampler and transformer it also owned
    (loaded separately by the ZITS service), the discriminator, losses,
    optimizers, schedulers, AMP, DDP and the `LaMa*` training modules are not
    vendored;
  - the yacs config becomes the constructor arguments `use_mpe`,
    `rezero_for_mpe`, `rel_pos_num` (values in `zits/config.py`); the non-MPE
    branch of the forward is dropped because ZITS HR runs with
    `rezero_for_mpe: True` (`__init__` refuses anything else);
  - the `inpainted` / `mask_for_losses` batch entries are not computed (the
    service composites outside this module);
  - type hints and docstrings added. Submodule names `str_encoder` and
    `generator` are the two state dicts of `InpaintingModel_best_gen.pth`.
"""

from __future__ import annotations

import torch
from torch import nn

from .lama import ReZeroFFC, StructureEncoder


class FtrInpainter(nn.Module):
    """Structure encoder + FFC generator of ZITS (MPE and ReZero structure features)."""

    def __init__(self, use_mpe: bool, rezero_for_mpe: bool, rel_pos_num: int) -> None:
        super().__init__()
        if not (use_mpe and rezero_for_mpe):
            raise ValueError("FtrInpainter supports only the ZITS HR setup (use_mpe and rezero_for_mpe)")
        self.str_encoder = StructureEncoder(rezero_for_mpe=rezero_for_mpe, rel_pos_num=rel_pos_num)
        self.generator = ReZeroFFC(use_mpe=use_mpe)

    def forward(self, image: torch.Tensor, mask: torch.Tensor, edge: torch.Tensor, line: torch.Tensor, rel_pos: torch.Tensor, direct: torch.Tensor) -> torch.Tensor:
        """Predict the image inside the hole.

        `image` (B, 3, H, W) RGB in 0..1, `mask` / `edge` / `line` (B, 1, H, W)
        in 0..1 (mask 1 = hole), `rel_pos` (B, H, W) long, `direct` (B, H, W, 4)
        long; H and W multiples of 8. Answers (B, 3, H, W) RGB in 0..1 for every
        pixel (the caller keeps the known pixels).
        """
        masked_img = image * (1 - mask)
        masked_img = torch.cat([masked_img, mask], dim=1)
        masked_str = torch.cat([edge, line, mask], dim=1)
        str_feats, rel_pos_emb, direct_emb = self.str_encoder(masked_str, rel_pos, direct)
        return self.generator(masked_img.to(torch.float32), rel_pos_emb, direct_emb, str_feats)
