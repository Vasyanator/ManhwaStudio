# Module: modules/ai_backend/inpaint/zits/vendor

## Purpose
The inference networks and the single-image forward of ZITS (Dong et al., "Incremental Transformer
Structure Enhanced Image Inpainting with Masking Positional Encoding", CVPR 2022), vendored for
`../service.py`. Inference only, float32, on the device the caller names. The LSM-HAWP line
detector is not here: it is the shared `inpaint/lsm_hawp/` copy.

## Source and license
- Vendored from https://github.com/DQiaole/ZITS_inpainting at commit
  `6f4a47bb03bfb82a4860fc55ae0719ab0db8f6eb` (2024-02-23), Apache License 2.0; `LICENSE` here is
  the upstream file, unchanged.
- Weights are the authors' released checkpoints (Google Drive, pinned by the Rust catalog
  `ms_sysprobe::ai_models::external_catalog::zits`); none is stored in the repository.

| Vendored file | Upstream file |
|---|---|
| `ffc.py` | `src/models/ffc.py` |
| `layers.py` | `src/models/layers.py` (`GateConv`, `ResnetBlock`) |
| `lama.py` | `src/models/LaMa.py` (`ReZeroFFC`, `StructureEncoder` and their parts) |
| `ftr_model.py` | `src/models/FTR_model.py` (inference forward of `DefaultInpaintingTrainingModule`) |
| `transformer.py` | `src/models/transformer.py` |
| `tsr_model.py` | `src/models/TSR_model.py` (`EdgeLineGPTConfig`, `EdgeLineGPT256RelBCE`) |
| `upsample.py` | `src/models/upsample.py` |
| `sampling.py` | `src/utils.py` (`SampleEdgeLineLogits` only) |
| `single_image.py` | `single_image_test.py` (`load_masked_position_encoding`, `resize`, `to_tensor`, `load_image`, `wf_inference_test`, `test`) |

Not vendored: the trainers, datasets, losses, `inception.py`, `ade20k/`, the LaMa baseline and
discriminators, `src/config.py` (yacs / YAML; the values live in `../config.py`), the rest of
`src/utils.py`, and every script. No compiled op is involved.

### Modifications (Apache-2.0 §4(b))
Each file's header repeats its own list; in short:
- All files: ManhwaStudio file headers, type hints and docstrings; explicit imports instead of
  wildcard ones. Module, parameter and buffer names are unchanged: they are the checkpoint keys.
- Configuration: the yacs `config` objects become constructor arguments filled from
  `../config.py` (`ReZeroFFC(use_mpe)`, `StructureEncoder(rezero_for_mpe, rel_pos_num)`,
  `FtrInpainter(...)`).
- Precision and device: everything runs in float32 on a given device. Upstream ran the TSR in
  half precision and pinned CUDA device 0.
- Training-only code dropped: losses, optimizers, schedulers, AMP, DDP, discriminators,
  `EdgeLineGPT256RelBCE.forward` (the BCE training forward), `_init_weights`, `configure_optimizers`,
  attention-map outputs, `Conv`, the spectral-norm option of `ResnetBlock` (built with it off).
- `ffc.py`: the torch <= 1.7.1 FFT branch and its version-string check are gone; the unused
  `separable_fu` argument is dropped; the stride assert is a `ValueError`.
- `transformer.py`: position ids are built on the input's device; the unused attention-mask and
  `rel_pos_bins` arguments are gone; asserts are `ValueError`s. The unused
  `CausalSelfAttention.mask` buffer stays, because the checkpoint carries it.
- `lama.py`: `ReZeroFFC` declares the `LaMa_model` layers itself instead of subclassing it;
  `StructureEncoder` raises `ValueError` when MPE inputs are missing.
- `ftr_model.py`: `FtrInpainter` keeps only the MPE + ReZero forward of the HR setup and refuses
  any other configuration.
- `sampling.py`: float32, no `device` argument, the mask is cloned, the assert is a
  `RuntimeError`.
- `single_image.py`: arrays in and out (no files, argparse, seeding or stitching), the input is
  already square (no center crop), a local `to_tensor` replaces torchvision's; the SSU and the FTR
  run on a top-left extent of the square (`inpaint_working`, `restore_structure`: the TSR maps
  cropped with a margin before the SSU and resampled on the whole square's grid, the image, mask
  and MPE cropped), which is the upstream computation when the extent is the square;
  `load_masked_position_encoding` refuses a mask covering the whole 256 grid (upstream looped
  forever) and drops `abs_pos`; the line prior runs only the masked detector forward and clips
  line end points into the map; the output is rounded instead of truncated, and the caller
  composites.

## Contracts and invariants
- `single_image.inpaint_working(nets, image, mask, extent_hw, device)`: square (S, S, 3) uint8
  RGB and (S, S) uint8 0 / 255 mask, S >= 256 and a multiple of 8; `extent_hw` multiples of 8
  within 256..S. Answers the (extent_h, extent_w, 3) uint8 prediction for every pixel of the
  extent (not composited); an extent of (S, S) is the whole-square upstream forward.
- No module here imports a service, `ipc/` or `server.py`, or reads a file; the only sibling
  imports are `../config.py` and `inpaint/lsm_hawp/`. Dependencies: torch, numpy, cv2,
  scikit-image.
- Importing the package imports nothing (no torch).

## Editing map
- A wrong prior (edges, lines, MPE) or the order of the stages: `single_image.py`.
- TSR sampling schedule: `sampling.py` (its constants in `../config.py`).
- Architecture: the network files; any change breaks loading the released checkpoints, so only
  for a different checkpoint.
