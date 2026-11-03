"""
File: modules/ai_backend/inpaint/zits_pp/vendor/position_encoding.py

Purpose:
The masked position encoding (MPE) input of the ZITS++ FTR: for every masked
pixel, how far it is from the nearest known pixel (`rel_pos`) and from which
directions the known region approaches it (`direct`).

Key declarations:
- `load_masked_position_encoding(mask)` -> `(rel_pos, direct)`.

Notes:
- Ported from stablecabal/gyre `gyre/pipeline/inpainting/zitspp_postition_encoder.py`
  (commit a824b122ac64c54710761e0211d8f25e4b60bdf8), itself from
  ewrfcas/ZITS-PlusPlus `test.py`; licensed under the Apache License,
  Version 2.0 (see `LICENSE` in `zits_pp/`).
- Modified:
  - the growth loop could never end on a mask that covers the whole 256 x 256
    grid (nothing known to grow from): such a mask is a `ValueError` before
    the loop;
  - the input is validated (2D uint8, values 0 / 255) with `ValueError`;
  - `abs_pos` is no longer answered (the FTR never reads it);
  - the literals 256 (grid) and 128 (distance codes) are named constants;
  - file header, type hints and docstrings added; the misspelt upstream file
    name (`postition`) is not kept.
  The computation is unchanged.
"""

from __future__ import annotations

import cv2
import numpy as np

ones_filter = np.ones((3, 3), dtype=np.float32)
d_filter1 = np.array([[1, 1, 0], [1, 1, 0], [0, 0, 0]], dtype=np.float32)
d_filter2 = np.array([[0, 0, 0], [1, 1, 0], [1, 1, 0]], dtype=np.float32)
d_filter3 = np.array([[0, 1, 1], [0, 1, 1], [0, 0, 0]], dtype=np.float32)
d_filter4 = np.array([[0, 0, 0], [0, 1, 1], [0, 1, 1]], dtype=np.float32)

# The grid the encoding is computed on and the number of distance codes (rel_pos_num).
_GRID = 256
_REL_POS_NUM = 128


def load_masked_position_encoding(mask: np.ndarray) -> tuple[np.ndarray, np.ndarray]:
    """Compute the MPE of `mask` (H, W) uint8, 255 = hole, 0 = known.

    The encoding is computed on a 256 x 256 grid and resized back with
    nearest neighbour. Answers `rel_pos` (H, W) int32 in 0..127 and `direct`
    (H, W, 4) int32 flags, both 0 outside the hole.

    Raises `ValueError` for a malformed mask, and when the 256 x 256 mask
    leaves no known pixel (the encoding grows outward from known pixels).
    """
    if not isinstance(mask, np.ndarray) or mask.dtype != np.uint8 or mask.ndim != 2:
        raise ValueError(f"MPE: expected an (H, W) uint8 mask, got {getattr(mask, 'shape', type(mask).__name__)}")
    if np.any((mask != 0) & (mask != 255)):
        raise ValueError("MPE: the mask must hold only 0 and 255")
    ori_mask = mask.copy()
    ori_h, ori_w = ori_mask.shape[0:2]
    ori_mask = ori_mask / 255
    mask = cv2.resize(mask, (_GRID, _GRID), interpolation=cv2.INTER_AREA)
    mask[mask > 0] = 255
    if np.all(mask == 255):
        raise ValueError("MPE: the mask covers the whole image; ZITS++ needs known pixels around the hole")
    h, w = mask.shape[0:2]
    mask3 = mask.copy()
    mask3 = 1.0 - (mask3 / 255.0)
    pos = np.zeros((h, w), dtype=np.int32)
    direct = np.zeros((h, w, 4), dtype=np.int32)
    i = 0
    while np.sum(1 - mask3) > 0:
        i += 1
        mask3_ = cv2.filter2D(mask3, -1, ones_filter)
        mask3_[mask3_ > 0] = 1
        sub_mask = mask3_ - mask3
        pos[sub_mask == 1] = i

        m = cv2.filter2D(mask3, -1, d_filter1)
        m[m > 0] = 1
        m = m - mask3
        direct[m == 1, 0] = 1

        m = cv2.filter2D(mask3, -1, d_filter2)
        m[m > 0] = 1
        m = m - mask3
        direct[m == 1, 1] = 1

        m = cv2.filter2D(mask3, -1, d_filter3)
        m[m > 0] = 1
        m = m - mask3
        direct[m == 1, 2] = 1

        m = cv2.filter2D(mask3, -1, d_filter4)
        m[m > 0] = 1
        m = m - mask3
        direct[m == 1, 3] = 1

        mask3 = mask3_

    rel_pos = pos / (_GRID / 2)  # to 0~1 maybe larger than 1
    rel_pos = (rel_pos * _REL_POS_NUM).astype(np.int32)
    rel_pos = np.clip(rel_pos, 0, _REL_POS_NUM - 1)

    if ori_w != w or ori_h != h:
        rel_pos = cv2.resize(rel_pos, (ori_w, ori_h), interpolation=cv2.INTER_NEAREST)
        rel_pos[ori_mask == 0] = 0
        direct = cv2.resize(direct, (ori_w, ori_h), interpolation=cv2.INTER_NEAREST)
        direct[ori_mask == 0, :] = 0

    return rel_pos, direct
