"""
File: modules/ai_backend/inpaint/edit_engine/image_tensors.py

Purpose:
RGB PIL image <-> `[3, H, W]` tensor in [-1, 1], the value range of the image
autoencoders here.

Key declarations:
- `to_tensor(image)`, `to_pil(image)`

Notes:
- Ported from black-forest-labs/flux-3-image-klein `src/flux3/pipeline.py`
  (commit e53f4ea), Copyright 2026 Black Forest Labs, Inc., licensed under the
  Apache License, Version 2.0 (see `LICENSE` in this directory).
- Modified: `to_pil` rounds (half to even) where the reference truncates to
  uint8.
- Torch, numpy and PIL are imported at module level: only torch-side components
  import this.
"""

from __future__ import annotations

import numpy as np
import torch
from PIL import Image
from torch import Tensor


def to_tensor(image: Image.Image) -> Tensor:
    """An RGB PIL image -> float32 `[3, H, W]` in [-1, 1] on the CPU.

    # Raises
    `ValueError` when the image is not RGB.
    """
    if image.mode != "RGB":
        raise ValueError(f"to_tensor: ожидается RGB-изображение, а не режим {image.mode!r}")
    return torch.from_numpy(np.asarray(image).copy()).permute(2, 0, 1).float() / 127.5 - 1.0


def to_pil(image: Tensor) -> Image.Image:
    """A `[3, H, W]` tensor in [-1, 1] -> RGB PIL image: clamped, then ROUNDED
    (half to even) to uint8.

    Rounding, not the reference's truncation: truncating biases every pixel up
    to one level dark, which shows as a seam where the client composites the
    answer over the untouched region. The clamp comes first, so the scaled
    value lies in [0, 255] and the rounded one cannot overflow the uint8 range.
    """
    array = ((image.float().clamp(-1, 1) + 1) * 127.5).round().to(torch.uint8).permute(1, 2, 0).cpu().numpy()
    return Image.fromarray(array)
