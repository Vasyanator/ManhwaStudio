"""
File: modules/ai_backend/inpaint/zits/vendor/sampling.py

Purpose:
The progressive edge / line sampling of the ZITS TSR: the hole is filled over
several iterations, each committing the most confident predicted pixels.

Key declarations:
- `SampleEdgeLineLogits` - TSR network + 256 x 256 context in, restored edge
  and line maps out.

Notes:
- Ported from DQiaole/ZITS_inpainting `src/utils.py` (`SampleEdgeLineLogits`,
  commit 6f4a47bb03bfb82a4860fc55ae0719ab0db8f6eb), licensed under the Apache
  License, Version 2.0 (see `LICENSE` in this directory). Nothing else of
  `src/utils.py` is vendored.
- Modified:
  - float32 throughout: upstream ran the transformer in half precision
    (`model.half()`, inputs cast to `float16`); half precision is not usable on
    the CPU and the backend runs every small model in float32;
  - the `device` argument is dropped: the tensors arrive on the model's device;
  - the mask is cloned before the loop, so the caller's tensor is never
    mutated (upstream relied on the caller passing a clone);
  - the `assert` on the committed pixels is a `RuntimeError`;
  - the `context` list becomes three named arguments; type hints and docstring
    added.
"""

from __future__ import annotations

import torch
from torch import nn


def SampleEdgeLineLogits(model: nn.Module, img: torch.Tensor, edge: torch.Tensor, line: torch.Tensor, mask: torch.Tensor, iterations: int, add_v: float, mul_v: float) -> tuple[torch.Tensor, torch.Tensor]:
    """Restore the edge and line maps inside the hole with `iterations` progressive TSR passes.

    `img` (B, 3, 256, 256) in -1..1, `edge` / `line` / `mask` (B, 1, 256, 256)
    in 0..1 (mask 1 = hole), all float32 on `model`'s device. Each pass keeps the
    `(i + 1) / iterations` share of the remaining hole pixels the model is most
    sure about. Line logits are sharpened as `sigmoid((logits + add_v) * mul_v)`.
    Answers `(edge, line)`, (B, 1, 256, 256) in 0..1.

    Raises `RuntimeError` if a pass would commit a pixel outside the hole (an
    invariant of the ranking, kept from upstream's assert).
    """
    mask = mask.clone()
    img = img * (1 - mask)
    edge = edge * (1 - mask)
    line = line * (1 - mask)
    model.eval()
    with torch.no_grad():
        for i in range(iterations):
            edge_logits, line_logits = model.forward_with_logits(img, edge, line, masks=mask)
            edge_pred = torch.sigmoid(edge_logits)
            line_pred = torch.sigmoid((line_logits + add_v) * mul_v)
            edge = edge + edge_pred * mask
            edge[edge >= 0.25] = 1
            edge[edge < 0.25] = 0
            line = line + line_pred * mask

            b, _, h, w = edge_pred.shape
            edge_pred = edge_pred.reshape(b, -1, 1)
            line_pred = line_pred.reshape(b, -1, 1)
            mask = mask.reshape(b, -1)

            edge_probs = torch.cat([1 - edge_pred, edge_pred], dim=-1)
            line_probs = torch.cat([1 - line_pred, line_pred], dim=-1)
            edge_probs[:, :, 1] += 0.5
            line_probs[:, :, 1] += 0.5
            # Known pixels sink to the end of the ranking.
            edge_max_probs = edge_probs.max(dim=-1)[0] + (1 - mask) * (-100)
            line_max_probs = line_probs.max(dim=-1)[0] + (1 - mask) * (-100)

            indices = torch.sort(edge_max_probs + line_max_probs, dim=-1, descending=True)[1]

            for ii in range(b):
                keep = int((i + 1) / iterations * torch.sum(mask[ii, ...]))

                if torch.sum(mask[ii][indices[ii, :keep]]) != keep:
                    raise RuntimeError(f"ZITS TSR sampling: pass {i} ranked a known pixel among the {keep} to commit")
                mask[ii][indices[ii, :keep]] = 0

            mask = mask.reshape(b, 1, h, w)
            edge = edge * (1 - mask)
            line = line * (1 - mask)

        return edge, line
