# Module: modules/ai_backend/inpaint/lsm_hawp

## Purpose
The LSM-HAWP wireframe (line segment) detector: the line prior of ZITS and ZITS++. One vendored
copy serves both models; neither service carries its own. Inference only, float32, on the device
the caller names (placed by `loader.build_detector` through the ROCm transfer seam).

## Source and license
- Vendored from https://github.com/DQiaole/ZITS_inpainting `src/lsm_hawp/` at commit
  `6f4a47bb03bfb82a4860fc55ae0719ab0db8f6eb` (2024-02-23), Apache License 2.0; `LICENSE` here is
  the upstream file, unchanged. The backbone credits HAWP (Nan Xue), LCNN (Yichao Zhou) and
  Wei Yang (`stacked_hg.py` header).
- ewrfcas/ZITS-PlusPlus `trainers/lsm_hawp/detector.py` is byte-identical to the vendored
  `detector.py`, so ZITS++ uses this copy too.
- Not vendored: `lsm_hawp_model.py` (the dataset tool that writes `.pkl` wireframes with
  `skimage.io`, `tqdm`, `pickle`, a hard `.cuda()`); only its input statistics are kept, in
  `model_config.py`. No compiled op is involved.

### Modifications (Apache-2.0 §4(b))
Each vendored file's header repeats its own list; in short:
- `model_config.py`: the `yacs` `get_config()` tree becomes module constants holding only the
  values inference reads; `INPUT_SIZE`, `LCNN_MEAN`, `LCNN_STD` taken from `lsm_hawp_model.py`.
- `detector.py`:
  - the constructor takes no device (`WireframeDetector()`, not `is_cuda=True` with a `.cuda()`
    buffer): the module is always built on the CPU in float32 and placed by its loader;
  - `forward` validates its input (one (1, 3, H, W) float32 image on the detector's device, eval
    mode) and raises `ValueError`; the batch `assert` is folded into that check;
  - the blanket `except Exception` that answered an empty result for ANY failure is gone. The two
    legitimate empty cases (no junction above the threshold; no candidate line between the
    junctions) are explicit guards answering empty tensors with `num_proposals == 0`; any other
    failure propagates. The empty answer holds empty tensors instead of empty lists;
  - inference runs under `torch.no_grad()`; training-only members (`loss`, `train_step`, sampling
    counts, output caps) dropped; `pooling` uses `DIM_LOI` / `N_PTS0` for the literals 128 / 32;
    `torch.meshgrid(..., indexing="ij")`; the NMS map is computed once; literals named.
- `multi_task_head.py`: the class-count `assert` is a `ValueError`; `head_size` is a tuple.
- `stacked_hg.py`: type hints, docstrings, `_` loop variables only.
- All files: ManhwaStudio file headers, type hints and docstrings. Module, parameter and buffer
  names are unchanged: they are the checkpoint keys.

## Files
- `detector.py`: `WireframeDetector` (network + single-image inference), `build_hg`, junction
  decoding.
- `stacked_hg.py`, `multi_task_head.py`: the hourglass backbone and its output heads.
- `model_config.py`: architecture constants and the input contract (`INPUT_SIZE` 512,
  `LCNN_MEAN`, `LCNN_STD` over RGB in 0..255).
- `loader.py` (ManhwaStudio code, not vendored): `read_pth_state_dict(path)` reads the authors'
  `best_lsm_hawp.pth` with `torch.load(..., weights_only=True)` and returns its `model` entry;
  `build_detector(state_dict, device)` builds on the CPU, checks the key set strictly, loads, places
  the complete detector on `device` in float32 through `runtime.rocm_mmap_transfer.move_module_to`,
  and returns it in eval mode.
- `test_lsm_hawp.py`: random-weight 512x512 CPU forward, the `.pth` round trip, the empty answer,
  every refusal, seam-only placement; it also owns `recorded_seam_placements`, the placement guard
  the ZITS and ZITS++ tests import.

## Contracts and invariants
- Input: one image, (1, 3, H, W) float32, RGB 0..255 normalized by `LCNN_MEAN` / `LCNN_STD`,
  trained at 512 x 512 (H, W divisible by 64). The caller masks, resizes and normalizes.
- Answer: `lines_pred` (L, 4) `x1, y1, x2, y2` as fractions of the input width / height,
  `lines_score` (L,) above 0.05, `juncs_pred` / `juncs_score`, `num_proposals`. Callers apply their
  own score threshold and draw the line map (the ZITS / ZITS++ services).
- Weights: a `weights_only` refusal is a `ValueError` naming the file, never a retry with
  `weights_only=False`. A key mismatch is a `ValueError` listing the keys; there is no partial load.
  ZITS++'s safetensors copy is read by its own service and handed to `build_detector`.
- Placement: weights reach the device only through `runtime.rocm_mmap_transfer.move_module_to`
  (`PROJECT_RULES.md` "Python backend on ROCm"), once per detector, after the CPU load. Never
  construct the detector on its device or call a bare `Module.to(device)`.
- Importing the package imports nothing (no torch); import `loader` / `model_config` directly.
- Dependencies: torch, numpy and `runtime.rocm_mmap_transfer` (`loader.py` only). This package must
  not import a service, `ipc/` or `server.py`.

## Editing map
- Load a new weight container: read it in the service, then `build_detector`.
- Change the input normalization or trained size: `model_config.py` (it is the checkpoint's, so
  only for a different checkpoint).
- Change what counts as "no line": the two guards in `WireframeDetector.forward_test`.
