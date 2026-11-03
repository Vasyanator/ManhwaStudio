"""
File: modules/ai_backend/inpaint/zits_pp/config.py

Purpose:
The frozen architecture and inference constants of the pinned ZITS++ 512
model: what `last.yaml` of `halffried/gyre_zitspp` at the pinned commit says,
written as Python, so nothing is read from a YAML file and no class is
imported by a name taken from a downloaded file.

Key declarations:
- `FTR_ARGS` - the `g_args` of `last.yaml` (the FTR configuration);
- `INFERENCE_PREFIXES` / `DROPPED_PREFIXES` - which top-level tensor groups of
  `last.safetensors` the inference loads, and which it drops on purpose;
- the pipeline constants (`MIN_WORKING_SIZE`, `PAD_MOD`, `SSU_CROP_MARGIN`, `TSR_SIZE`,
  thresholds) and the `inpaint_size` range.

Notes:
- Source: https://huggingface.co/halffried/gyre_zitspp/blob/e2a179c90ee0405a27038aa40038b74e5a4901fe/last.yaml
  (= ewrfcas/ZITS-PlusPlus `configs/config_zitspp_finetune.yml`). The classes
  it names are fixed in `weights.build_networks`:
  `structure_upsample_class: networks.upsample.StructureUpsampling4`,
  `edgeline_tsr_class: networks.tsr.EdgeLineGPT256RelBCE_edge_pred_infer`,
  `g_class: networks.generators.FTRModel`. `grad_tsr_class` and `d_class`
  are not built (the 512 model has `use_gradient: False`; the discriminator
  is training-only).
- Pure constants, no imports beyond the standard library.
"""

from __future__ import annotations

from types import MappingProxyType

#: `g_args` of `last.yaml`, verbatim (read-only).
FTR_ARGS = MappingProxyType({
    "use_gradient": False,
    "use_GFBlock": False,
    "activation": "swish",
    "use_VAN_between_FFC": False,
    "van_kernel_size": 21,
    "van_dilation": 3,
    "prior_ch": 3,
    "rezero_for_mpe": True,
    "rel_pos_num": 128,
})

#: Top-level groups of `last.safetensors` the inference loads, by network attribute.
#: The FTR is the EMA copy (`ftr_ema`), as the authors' README runs `test.py --use_ema`;
#: gyre loads the raw `ftr` instead (same architecture, measured mean |diff| 1.6 levels
#: inside the mask on the pinned weights).
SSU_PREFIX = "structure_upsample"
TSR_PREFIX = "edgeline_tsr"
FTR_PREFIX = "ftr_ema"
INFERENCE_PREFIXES = (SSU_PREFIX, TSR_PREFIX, FTR_PREFIX)

#: Groups present in `last.safetensors` that inference never reads: the raw (non-EMA)
#: FTR, the gradient TSR (512 model: `use_gradient: False`), the discriminator and
#: the perceptual-loss ResNet. Any OTHER group is an error: the file is not the pinned one.
DROPPED_PREFIXES = frozenset({"ftr", "grad_tsr", "D", "loss_resnet_pl"})

#: The TSR and the line map run at this fixed size (`str_size` of `last.yaml`).
TSR_SIZE = 256
#: The LSM-HAWP detector input side (the detector's trained size).
LINE_DETECTOR_SIZE = 512
#: Line score above which a detected line is drawn into the line prior (gyre / upstream `mask_th`).
LINE_SCORE_THRESHOLD = 0.85
#: E-NMS binarization threshold on the 0..255 scale (upstream `test.py --binary_threshold` default).
NMS_BINARY_THRESHOLD = 50
#: Edge probability above which the upsampled edge takes the NMS-thinned value (upstream `test.py`).
EDGE_NMS_SWITCH = 0.25
#: The working square is never smaller than this (gyre pads to 512: the model's trained size).
MIN_WORKING_SIZE = 512
#: The working square side is a multiple of this (three stride-2 stages need 8; 32 keeps
#: IOPaint's ZITS rule and the shared `mask_region.pad_square_mod` contract). The SSU and
#: the FTR run on the per-axis extent with the same rule on each side (`mask_region.extent_mod`;
#: gyre pads each axis to 512 on its own).
PAD_MOD = 32
#: Cells of the 256 TSR maps kept beyond the extent before the SSU (`mask_region.structure_crop`):
#: the SSU's receptive field (bilinear x2, reflection-padded 7x7 and three 3x3 convolutions) is
#: under 3.5 input pixels per doubling, so all doublings together reach under 7 cells of the
#: 256 grid, and the final bilinear resample one more.
SSU_CROP_MARGIN = 8

#: `inpaint_size` (longest side of the working image) range and default; the Rust descriptor mirrors them.
INPAINT_SIZE_MIN = 512
INPAINT_SIZE_MAX = 2048
INPAINT_SIZE_DEFAULT = 1024
