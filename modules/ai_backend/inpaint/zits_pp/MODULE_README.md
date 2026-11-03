# Module: modules/ai_backend/inpaint/zits_pp

## Purpose
ZITS++ mask inpainting for the backend method `inpaint.zits_pp`: image + mask PNG in, the final
image PNG out, composited inside the mask (every pixel outside it is the source's). Runs the pinned
third-party safetensors conversion of the authors' 512 model, float32, on the user's backend device.

## Source and license
- Inference networks vendored from https://github.com/stablecabal/gyre at commit
  `a824b122ac64c54710761e0211d8f25e4b60bdf8` (`dev`, 2023-07-31), `gyre/pipeline/inpainting/zitspp/`,
  `zitspp_nms.py`, `zitspp_postition_encoder.py` and `zitspp_pipeline.py`; gyre took them from
  https://github.com/ewrfcas/ZITS-PlusPlus (`networks/`, `trainers/nms_torch.py`, `test.py`). Both are
  Apache License 2.0; `LICENSE` here is gyre's file, unchanged.
- The pipeline's resampling follows ewrfcas/ZITS-PlusPlus `test.py` and `dataset/dataloader.py` at
  commit `de8dd48b17aedd15824842adb7bcca7535daba84` (read, not vendored).
- Weights: `halffried/gyre_zitspp@e2a179c90ee0405a27038aa40038b74e5a4901fe`, `last.safetensors`
  (785,269,879 B) and `best_lsm_hawp.safetensors` (41,525,248 B), pinned in the Rust catalog
  (`ms-sysprobe` `external_catalog/zits.rs`). A third-party conversion of the authors' 512 model,
  Apache-2.0 per its README; it cannot be checked against the originals (OneDrive only).
- Never vendored: the upstream `nms_temp` + prebuilt `solve_csa.so`, NVIDIA `torch_utils` / `dnnlib`
  (not Apache), the discriminators, training code, `timm`.

### Modifications (Apache-2.0 §4(b))
Each vendored file's header lists its own; in short:
- Configuration: `last.yaml` is frozen as `config.py` constants; no YAML is read and no class is
  imported by a name from a file (gyre's `class_from_fqname`). The vendored classes accept only the
  pinned 512 configuration and refuse others with `ValueError` (upstream built an empty FTR middle
  for one of them).
- Weights choice: gyre loads the raw generator `ftr`; this port follows upstream and loads the
  EMA generator `ftr_ema` (same architecture; on the pinned weights the two outputs differ inside
  the mask by 1.6 levels on average, max 51, 2.2 % of pixels by more than 8).
- Subsetting: only the classes the 512 model's inference builds (SSU, edge/line TSR, VAN + FFC FTR,
  structure encoder, E-NMS, MPE). Dropped: the gradient TSR, `myFFCResNetGenerator`, `GFBlock`,
  DCT / axial / attention FFC variants, `CrossAttention` (needs apex), the torch <= 1.7 FFT path,
  the attention-score debug outputs, the `obj_removal` line pass, Sobel gradients (where gyre's
  `np.float` was) and `abs_pos`.
- No `timm`: `trunc_normal_` from torch, `DropPath` refused (inference uses 0).
- Robustness: `assert`s are `ValueError`s; the MPE growth loop's endless case (a fully masked
  256 grid) is a `ValueError`; meshgrid indexing explicit; index tensors built on the input's device.
- Pipeline (`pipeline.py`): numpy / cv2 instead of gyre's image helpers, upstream resampling (see
  above), padding and composite delegated to `inpaint.mask_region`, debug image logging dropped;
  the SSU and the FTR run on a top-left per-axis extent of the square (each side at least 512,
  gyre's per-axis floor) with the TSR maps cropped before the SSU and resampled on the whole
  square's grid; an extent equal to the square is the upstream computation.
- All files: ManhwaStudio headers, type hints, docstrings. Module, parameter and buffer names are
  unchanged (checkpoint keys).

## Files
- `service.py`: `ZitsPpInpaintService` (`inpaint_image_bytes`, `unload`, `health`), `MODEL_ROLES`,
  `resolve_model_files`, `normalize_inpaint_size`.
- `pipeline.py`: `run_working` (one model pass over a padded working square, answering its
  per-axis extent), `restore_structure` (E-NMS + SSU from the 256 TSR maps to the extent) and
  `detect_line_map` (the LSM-HAWP line prior).
- `weights.py`: `read_inference_state` (`safe_open`, kept / dropped / refused groups),
  `build_networks` (strict keys on the CPU, then float32 placement, eval), `load_line_detector`
  (`inpaint.lsm_hawp`).
- `config.py`: the frozen `last.yaml` values, the tensor groups, pipeline constants, the
  `inpaint_size` range.
- `vendor/`: the vendored networks (`vendor/MODULE_README.md`).
- `test_zits_pp.py`: role / size refusals, weight reader, key counts against the pinned checkpoint,
  MPE, one CPU run through the service over random-weight safetensors (no network), placement only
  through the ROCm transfer seam, the per-axis extent (square identity against an in-test copy of
  the former pass, strip shapes and cropped MPE, cropped structure path, outside pixels).

## Contracts and invariants
- Request: `inpaint_image_bytes(image_png, mask_png, *, params, model_files)`. `model_files` has
  exactly the roles `model` (`last.safetensors`) and `lsm_hawp` (`best_lsm_hawp.safetensors`), each
  an absolute path to an existing file; a missing / extra role, a relative path or a missing file is
  a `ValueError` / `FileNotFoundError` naming the role, raised before any decode or load.
  `params.inpaint_size` is an int in 512..2048 (default 1024 when absent); anything else is a
  `ValueError`, never clamped (the Rust descriptor mirrors the range). The mask is strict L8, same
  size, non-zero = inpaint (`region_imaging.decode_mask`).
- Answer: `{image_png, source_size: [w, h], device, inpaint_size}`; the image has the source size,
  and outside the mask it is byte-equal to the source. An empty mask answers the source without
  loading anything.
- Geometry: `mask_region.fit_working` to `inpaint_size` (never upscaled), then
  `pad_square_mod(mod 32, min 512)` for the line prior, the MPE and the TSR (fixed 32 x 32 token
  grid: the TSR and the line map run at 256, the detector at 512), and `extent_mod(mod 32,
  min 512)` per axis for the SSU and the FTR (the whole square for a square image: byte-identical
  to the former whole-square pass, `test_zits_pp.py` `ExtentTests`). The FTR was trained on 512
  squares; a strip is an aspect it never saw.
- Weights: only `structure_upsample`, `edgeline_tsr` and `ftr_ema` are read from
  `last.safetensors` (331,337,588 B, 42 % of the file). `ftr`, `grad_tsr`, `D` and
  `loss_resnet_pl` are dropped by name with a logged count; any other group, a missing group or a
  key mismatch is a `ValueError`. The FTR is the EMA copy (`config.FTR_PREFIX`), the generator the
  authors' README tests with (`test.py --use_ema`). The LSM-HAWP file's keys equal the vendored
  detector's (no mapping).
- Placement: the three networks and the detector are built and strictly loaded on the CPU, then
  placed as complete modules in float32 through `runtime.rocm_mmap_transfer.move_module_to`
  (`PROJECT_RULES.md` "Python backend on ROCm"); never a bare `Module.to(device)` or a network
  constructed on its device.
- Lease protocol, lock order, health snapshot and device policy as in `inpaint/MODULE_README.md`
  "Architecture" (owner `inpaint.zits_pp`, key `zits_pp:<device>:<model>|<lsm_hawp>`, hint from both
  files: an over-estimate until the first measured load). float32 only.
- Measured on the CPU with the pinned weights: about 10-16 s for a 512 square, 18 s for a 1024
  square, 40 s for a 2048 square; peak RSS about 2.1 GB, 4.0 GB and 11.3 GB.
- Dependencies: torch, numpy, cv2, PIL, safetensors. Nothing here downloads; this package must not
  import `ipc/` or `server.py`.

## Editing map
- Another checkpoint layout: `config.py` (groups) and `weights.py`.
- Switch between the EMA and the raw generator: `config.FTR_PREFIX` / `DROPPED_PREFIXES`.
- Change resampling, thresholds or the HR loop: `pipeline.py` (`restore_structure`) + `config.py`;
  the extent / crop geometry: `../mask_region.py`.
- Change the request contract: `service.py`, and the Rust descriptor and B3 handler with it.
