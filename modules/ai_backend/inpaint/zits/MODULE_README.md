# Module: modules/ai_backend/inpaint/zits

## Purpose
ZITS mask inpainting for the cleaning tab's «Без промпта» engines (`inpaint.zits`): a structure-first
inpainter that restores edges and lines inside the hole (TSR transformer at 256, structure
upsampler) before a LaMa-style FFC network paints the texture (FTR). Runs the authors' HR Places2
checkpoints; answers FINAL pixels (composited inside the mask here).

## Architecture
- `service.py` follows the inpaint package's small-pool service shape (`../MODULE_README.md`
  "Architecture" and the lease protocol): cheap construction, lazy torch imports, one `RLock`,
  the lease (`owner="inpaint.zits"`, key `zits:<device>:<FTR file name>`, `hint_from_files` over
  the four files) taken BEFORE the lock, separate load and run scopes, health from a
  `HealthSnapshot`.
- One request: `require_model_files` + `normalize_params` + wire decode (`../region_imaging.py`:
  any image, alpha dropped; strict L8 mask) -> `../mask_region.fit_working` (longest side down to
  `inpaint_size`) -> `pad_square_mod(32, min 256)` (the TSR square) + `extent_mod(32, min 256)`
  (the per-axis FTR extent, the whole square for a square image) ->
  `vendor.single_image.inpaint_working` -> `Padding.crop` -> `restore_and_composite` (outside the
  mask byte-equal) -> RGB PNG.
- Inside `inpaint_working`, on the whole square: Canny (`skimage.feature.canny`, sigma 3) on the
  256 grey image; the LSM-HAWP line map (shared `../lsm_hawp/`, masked 512 input, lines scoring
  above 0.85); the masked positional encoding; TSR progressive sampling (5 passes). Then on the
  top-left extent only: the TSR maps cropped to the cells the extent needs plus
  `config.SSU_CROP_MARGIN` (`mask_region.structure_crop`), SSU doubling as on the whole square,
  bilinear onto the square's grid restricted to the extent (`mask_region.resample_to_extent`), the
  image, mask and MPE cropped, FTR forward.

## Files and submodules
- `service.py`: `ZitsInpaintService`, `MODEL_ROLES`, `require_model_files`, `normalize_params`,
  the checkpoint readers (`torch.load(..., weights_only=True)`, strict key sets).
- `config.py`: every constant of the pipeline (authors' HR config, TSR architecture, prior
  thresholds, geometry, the `inpaint_size` range).
- `vendor/`: the vendored networks and single-image forward (Apache-2.0, own `LICENSE` and
  `MODULE_README.md` with the modification list).
- `test_zits.py`: random-weight checkpoints through the service path on the CPU; placement only
  through the ROCm transfer seam; the per-axis extent (square identity against an in-test copy of
  the former forward, strip shapes and cropped MPE, cropped SSU, outside pixels).

## Contracts and invariants
- **Request.** `inpaint_image_bytes(image_png, mask_png, *, params, model_files)`.
  `model_files` holds exactly the roles `ftr` (`InpaintingModel_best_gen.pth`: `generator` +
  `str_encoder`), `tsr` (`best_transformer_places2.pth`: `model`), `structure_upsample`
  (`StructureUpsampling.pth`: `model`), `lsm_hawp` (`best_lsm_hawp.pth`: `model`), each an
  absolute path of an existing file. A missing, extra, non-string or relative role is a
  `ValueError` naming it, a missing file a `FileNotFoundError` naming role and path; both before
  any decode, lease or load. `params.inpaint_size`: integer clamped to 256..2048, default 1024
  (the Rust descriptor mirrors the range); a non-integer is a `ValueError`.
- **Answer.** `{"image_png", "source_size": [w, h], "device", "inpaint_size"}`; the handler adds
  `engine`. Every pixel outside the mask equals the source. An empty mask answers the source
  without a lease or load.
- **Weights.** A checkpoint `weights_only=True` refuses is a `ValueError` naming the file, never a
  retry with `weights_only=False`; any key mismatch is a `ValueError` listing the keys (no partial
  load). The authors' four files are legacy (non-zip) torch pickles and load this way. Nothing is
  downloaded here (`PROJECT_RULES.md` "Network downloads").
- **Placement.** Every network (the LSM-HAWP detector included) is built and strictly loaded on the
  CPU, then placed as one complete module in float32 through
  `runtime.rocm_mmap_transfer.move_module_to` (`PROJECT_RULES.md` "Python backend on ROCm"); a bare
  `Module.to(device)` or a network constructed on its device is a defect. Guarded by
  `test_every_network_reaches_the_device_only_through_the_seam`.
- **No silent fallback.** A line-detector failure propagates; a mask that leaves no unmasked pixel
  on the 256 structure grid is a `ValueError` (upstream looped forever); both are inference
  failures (the model stays leased and counted) recorded in `health()["last_error"]`.
- **Geometry.** The TSR is a fixed 32 x 32 token grid (a `Linear(63, n_head)` axial bias and a
  learned 32 x 32 position table), so the priors and the TSR always see the padded square. The
  SSU and the FTR run on the per-axis extent; a square working image takes exactly the former
  whole-square forward (byte-identical, `test_zits.py` `ExtentTests`), and the cropped SSU path
  equals the whole-square one on the extent. The FTR was trained on squares only; strips are an
  aspect it never saw (quality measured with the real weights during the change, not in tests).
- **Precision and cost.** Every network runs in float32 on the device `General.ai_device`
  resolves to (`mps_last_resort=True`, as AOT). The TSR always runs at 256 and dominates the CPU
  time (tens of seconds per request on a desktop CPU); the FTR and the SSU grow with the extent. Peak
  host memory on the CPU at a 1024 working side is about 3.5 GiB.
- Dependencies: torch, numpy, cv2, PIL, scikit-image. This package must not import `ipc/` or
  `server.py`.

## Editing map
- Wire validation, params, lease / lock / health: `service.py`.
- A constant of the pipeline: `config.py`.
- The forward, priors or stage order: `vendor/single_image.py` (`inpaint_working`,
  `restore_structure`); the TSR schedule `vendor/sampling.py`.
- The line detector: `../lsm_hawp/` (shared with ZITS++).
- Working-size geometry and the composite: `../mask_region.py` (shared with ZITS++).
