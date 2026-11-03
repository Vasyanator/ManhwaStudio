"""
File: modules/ai_backend/inpaint/zits/config.py

Purpose:
The fixed configuration of ZITS inference as plain Python constants: the
architecture of the released HR Places2 checkpoints, the authors' single-image
inference settings, and the service's working-size rule. No yacs, no YAML read.

Key declarations:
- FTR: `USE_MPE`, `REZERO_FOR_MPE`, `REL_POS_NUM`;
- TSR: `STR_SIZE`, `TSR_N_EMBD`, `TSR_N_HEAD`, `TSR_N_LAYER`, `TSR_BLOCK_SIZE`,
  `TSR_ITERATIONS`, `TSR_ADD_V`, `TSR_MUL_V`;
- priors: `CANNY_SIGMA`, `LINE_MASK_TH`, `LINE_INPUT_SIZE`;
- geometry and parameters: `PAD_MOD`, `MIN_WORKING_SIZE`, `SSU_CROP_MARGIN`, `INPAINT_SIZE_MIN`,
  `INPAINT_SIZE_MAX`, `INPAINT_SIZE_DEFAULT`.

Notes:
- The FTR values are DQiaole/ZITS_inpainting
  `config_list/config_ZITS_HR_places2.yml` (commit
  6f4a47bb03bfb82a4860fc55ae0719ab0db8f6eb, Apache-2.0) — only the keys
  inference reads (`use_MPE`, `rel_pos_num`, `str_size`, `rezero_for_mpe`);
  the training keys (paths, losses, optimizers, iteration counts, the unused
  `generator` / `discriminator` blocks) are left out.
- The TSR architecture is the literal `EdgeLineGPTConfig(...)` of the same
  commit's `src/models/FTR_model.py` (`BaseInpaintingTrainingModule.__init__`);
  the sampling and prior values are the literals of `single_image_test.py`.
- The geometry (`PAD_MOD`, `MIN_WORKING_SIZE`) is IOPaint's ZITS rule, applied
  per axis to the FTR extent; the
  `INPAINT_SIZE_*` range is this backend's, mirrored by the Rust descriptor.
"""

from __future__ import annotations

# FTR (`config_ZITS_HR_places2.yml`).
USE_MPE = True
REZERO_FOR_MPE = True
REL_POS_NUM = 128
# The TSR's fixed working side, and the MPE grid side (`str_size`).
STR_SIZE = 256

# TSR architecture (`FTR_model.py`: `EdgeLineGPTConfig(embd_pdrop=0.0, resid_pdrop=0.0,
# n_embd=256, block_size=32, attn_pdrop=0.0, n_layer=16, n_head=8)`).
TSR_N_EMBD = 256
TSR_N_HEAD = 8
TSR_N_LAYER = 16
TSR_BLOCK_SIZE = 32
TSR_DROPOUT = 0.0

# TSR progressive sampling (`single_image_test.py`: `iterations=5, add_v=0.05, mul_v=4`).
TSR_ITERATIONS = 5
TSR_ADD_V = 0.05
TSR_MUL_V = 4.0

# Priors (`single_image_test.py`): Canny sigma on the 256 grey image, the LSM-HAWP
# score a line needs (`valid_th = mask_th = 0.85`), the detector's input side.
CANNY_SIGMA = 3.0
LINE_MASK_TH = 0.85
LINE_INPUT_SIZE = 512

# Working geometry: the priors and the TSR see a square multiple of 32, at least 256
# (IOPaint `zits.py`: `pad_mod=32`, `min_size=256`, `pad_to_square=True`); the SSU and the
# FTR run on the per-axis extent with the same rule on each side (`mask_region.extent_mod`;
# the FTR needs a multiple of 8 and the structure path a side >= `STR_SIZE`).
PAD_MOD = 32
MIN_WORKING_SIZE = 256
# Cells of the 256 TSR maps kept beyond the extent before the SSU (`mask_region.structure_crop`):
# the SSU's receptive field (bilinear x2, reflection-padded 7x7 and three 3x3 convolutions) is
# under 3.5 input pixels per doubling, so all doublings together reach under 7 cells of the
# 256 grid, and the final bilinear resample one more.
SSU_CROP_MARGIN = 8

# `params.inpaint_size`: the longest side the source is fitted into before padding.
INPAINT_SIZE_MIN = 256
INPAINT_SIZE_MAX = 2048
INPAINT_SIZE_DEFAULT = 1024
