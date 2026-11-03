# Module: modules/ai_backend/inpaint/zits_pp/vendor

## Purpose
The ZITS++ inference networks, vendored from stablecabal/gyre (Apache-2.0). Source commit, license
and the full modification list: `../MODULE_README.md`; each file's header repeats its own changes.

## Files
- `upsample.py`: `StructureUpsampling4` (SSU).
- `tsr.py`: `EdgeLineGPT256RelBCE_edge_pred_infer` (edge/line TSR at 256).
- `transformer_layers.py`: the TSR's attention blocks and `model_config`.
- `generators.py`: `FTRModel` = `StructureEncoder` (`GCs`) + `VANFFCResNetGenerator` (`G`).
- `ffc.py`: the FFC residual block and its Fourier units.
- `van.py`: `VANBlock` (large-kernel attention).
- `layers.py`: `GateConv`, `ResnetBlock`, the two MPE embeddings.
- `nms.py`: pure-torch edge NMS (`get_nms`).
- `position_encoding.py`: `load_masked_position_encoding` (MPE input).

## Contracts and invariants
- Module, parameter and buffer names are checkpoint keys: never rename them.
- Inference only, float32; configurations other than the pinned 512 model's are refused with
  `ValueError`.
- Depends on torch, numpy and cv2 only; never on a service, `ipc/` or `server.py`.

## Editing map
- Anything about which tensors load or how the pass runs lives one level up (`weights.py`,
  `pipeline.py`); change a file here only to fix the network itself, and list the change in its
  header and in `../MODULE_README.md`.
