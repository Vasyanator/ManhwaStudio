"""
File: modules/ai_backend/inpaint/lsm_hawp/model_config.py

Purpose:
The fixed architecture of the LSM-HAWP wireframe detector and its input
normalization, as plain Python constants. The values are the released
`best_lsm_hawp` checkpoint's; changing one breaks loading that checkpoint.

Key declarations:
- hourglass backbone: `HG_DEPTH`, `HG_NUM_STACKS`, `HG_NUM_BLOCKS`,
  `HG_INPLANES`, `OUT_FEATURE_CHANNELS`, `HEAD_SIZE`;
- line verification head: `N_PTS0`, `N_PTS1`, `DIM_LOI`, `DIM_FC`,
  `USE_RESIDUAL`;
- input: `INPUT_SIZE`, `LCNN_MEAN`, `LCNN_STD`.

Notes:
- Ported from DQiaole/ZITS_inpainting `src/lsm_hawp/model_config.py`
  (commit 6f4a47bb03bfb82a4860fc55ae0719ab0db8f6eb), licensed under the Apache
  License, Version 2.0 (see `LICENSE` in this directory).
- Modified: the `yacs` `CfgNode` tree built by `get_config()` is replaced by
  module constants; only the values the inference path reads are kept (the
  training-only loss weights, static/dynamic sampling counts, output caps, the
  unused `NUM_FEATS`, `DEVICE`, `WEIGHTS`, `SCALE` and `NAME` are dropped);
  `INPUT_SIZE`, `LCNN_MEAN` and `LCNN_STD` come from the same commit's
  `src/lsm_hawp/lsm_hawp_model.py` (`LSM_HAWP.__init__`), which is not vendored.
"""

from __future__ import annotations

# Hourglass backbone (`MODEL.HGNETS.*`, `MODEL.OUT_FEATURE_CHANNELS`, `MODEL.HEAD_SIZE`).
HG_DEPTH = 4
HG_NUM_STACKS = 2
HG_NUM_BLOCKS = 1
HG_INPLANES = 64
OUT_FEATURE_CHANNELS = 256
# Output heads in order: md (3), dis (1), res (1), jloc (2), joff (2).
HEAD_SIZE: tuple[tuple[int, ...], ...] = ((3,), (1,), (1,), (2,), (2,))

# Line-of-interest verification head (`MODEL.PARSING_HEAD.*`).
N_PTS0 = 32
N_PTS1 = 8
DIM_LOI = 128
DIM_FC = 1024
USE_RESIDUAL = True

# Input contract: the detector was trained on 512x512 RGB in 0..255, normalized per
# channel with these statistics (LCNN's).
INPUT_SIZE = 512
LCNN_MEAN: tuple[float, float, float] = (109.730, 103.832, 98.681)
LCNN_STD: tuple[float, float, float] = (22.275, 22.124, 23.229)
