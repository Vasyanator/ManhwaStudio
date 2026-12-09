# Module: crates/ms-launcher/src/psd_import_window

## Purpose
Submodules of the PSD import window (`../psd_import_window.rs`, the window's content and its
workers). Only pieces with a contract of their own live here; the window file stays the owner of
the import flow.

## Files and submodules
- `preview_tiles.rs`: the preview raster as a tiled GPU image. `prepare_preview` (preview worker)
  splits a rendered `PreviewRender` into tiles of the side the job carries, through
  `ms_widgets::tiled_image::PreparedTiles`; `PreviewTexture` (GUI thread, one per preview-cache
  entry) uploads them by reference under a per-frame tile budget
  (`TiledImage::sync_prepared_logged`) and paints them fitted over the preview rect, culled to the
  scroll viewport (`TiledImage::paint_fitted`).

## Contracts and invariants
- No preview is ever one texture and no texture side exceeds the backend limit, whatever the PSD
  size. The tile side is `tile_side_for(ctx, PORTABLE_TILE_SIDE)`, read by the window on the GUI
  thread every `poll` (`preview_tile_side`) and sent with each preview job (the worker has no
  `Context`). A split or cached preview of another side (`tile_side()`) is never uploaded: the
  window drops it and re-requests the selected preview at the current side. The tiling owner is
  `ms_widgets::tiled_image`; nothing here cuts pixels by hand.
- The only pixel copy between render and GPU is the worker's split; the GUI path hands out the
  worker's `Arc<ColorImage>` tiles (tests assert pointer identity) and drops the CPU tiles once
  every tile is resident.
- Errors: a zero-sized or unsplittable preview is a `WorkerError` from the worker (logged once by
  `poll_preview`, shown in the existing preview error line); a grid failure on the GUI thread
  follows the owner's log-once policy (`sync_prepared_logged`, no latch here) and the preview
  draws nothing. No user-visible literals.

## Editing map
- Upload budget, paint mapping, the split: `preview_tiles.rs`; which tile side a job carries and
  the stale-side re-request: `../psd_import_window.rs` (`adopt_preview_tile_side`, `poll_preview`).
- What the preview shows (layer, overlay composite, highlight), caching, the panel layout:
  `../psd_import_window.rs`.
