# Module: crates/ms-models/src/layer_model/persist

## Purpose
Disk save / load of the chapter layer document: the `layers.json` manifest (or `layers.db`) and the
per-layer PNGs under `{chapter}/layers/` (staged in `{chapter}_unsaved/layers/`). Every public item
is re-exported from `mod.rs`, so callers name it `persist::X`. Callers: `LayerDoc` (sync flush),
the background `LayerSaver` (`../saver.rs`), the eager migration (`../migrate.rs`) and the studio's
save-to-project merge.

## Files
- `mod.rs` — file-name scheme (`base_file_name`, `rendered_file_name` `_fx`, `text_image_file_name`
  `_text`), manifest read / write, `read_page_with_fallback`, `MANIFEST_LOCK` (private; lock order
  documented there) and the `ManifestTxn` transaction (checkpoint, rollback, "unchanged" snapshot,
  deferred cleanup, commit).
- `rasters.rs` — raster save / load / add / geometry / effects and orphan-PNG pruning.
- `text.rs` — the text payload writer / loader and rendered-text PNGs.
- `structural.rs` — band order, grouping, the page's surfaces + bindings (`SurfacesEdit`) and
  staging seeding (`ensure_page_staged`).
- `merge.rs` — the save-to-project layers merge. `png.rs` — PNG read (staging fallback) / write.
- `tests.rs` — the module's tests.

## Document ownership (`ms-docstore`)
- `layers.json` is `DocKind::Layers`: `compat::read_manifest` reads it with
  `ms_docstore::read_value`; `write_manifest` replaces it whole with `ms_docstore::write` (atomic;
  pretty, struct field order, no trailing newline — byte-identical to the historical writer; the
  parent dir must exist). Never open it with `std::fs` or the storage seam directly.
- An existing manifest keeps its format (`.json` / `.db`); a NEW one is created in the chapter's
  format through `ms_page_ops::chapter_docs::chapter_doc_for_write`. The merge therefore reads
  staging in its format and writes committed in committed's; it never copies files.
- Durability: `chapter_docs::chapter_doc_durability` — a staging manifest is not fsynced (JSON;
  `.db` ignores durability), a committed one keeps `Contents`.
- Lock order: `MANIFEST_LOCK` wraps every multi-step per-page RMW and the document lock is taken
  inside `write_manifest`, so it is always **`MANIFEST_LOCK` -> document lock**, never the reverse.

## Transactions (`ManifestTxn`)
- A docstore write is a durable commit (~100-170 ms of fsyncs on an HDD for a `.db`), so the page
  writers are operations on one transaction: `begin` takes `MANIFEST_LOCK` and reads once;
  `save_page_rasters` / `write_page_text_payload` / `update_raster_effects` / `save_page_band_order` /
  `save_page_grouping` / `save_page_surfaces` edit the in-memory manifest (each atomic: an `Err`
  restores its page from a checkpoint); `commit` writes ONCE (skipped when nothing changed). The free
  functions of the same names are one-operation transactions.
- File ordering: a PNG is written BEFORE any manifest names it; a file that became unreferenced
  (raster orphan prune, a replaced `_fx` render) is deleted only AFTER the commit, keeping every file
  the committed page still references (a page's live `_text.png` survives a raster save). A failed
  commit deletes nothing.
- Loads read the staging dir first, falling back to the committed dir, for the manifest and each
  PNG. Unmaterializable nodes and missing / size-mismatched PNGs are skipped with a warning.

## Absent vs. empty in staging (both writers)
A page ABSENT from staging means "use the committed page" (loader fallback and merge). So a page
that existed anywhere (staged or committed) and is emptied stays PRESENT-but-EMPTY — the explicit
override; removing it would resurrect deleted rasters or a staged text tombstone's committed text.
Only a page that never existed anywhere is omitted. With a committed `fallback_dir`, the
transaction forms first SEED a page staging has no record of from committed (so committed text and
unowned rasters are carried and a committed deletion is expressible); a seeded page the write leaves
unchanged (tree compared order-insensitively, no PNG written) is elided, and a structural edit that
changes nothing undoes its seed. The free functions pass no committed dir and never seed (free
structural ops keep "page absent -> no-op, present -> rewrite").

## Rasters (`rasters.rs`)
- `save_page_rasters` preserves existing text nodes. The PS editor is authoritative only over the
  rasters it loaded: a manifest raster whose uid is not in the saved `layers` is preserved verbatim
  (effects + PNGs; it belongs to another tab, e.g. the typing tab). Only `removed_uids` are dropped
  and pruned, so a whole-page flush never wipes the typing tab's rasters and their effects.
- Non-destructive effects: a raster keeps `base_file`, an `effects` chain and a cached
  `rendered_file` (`_fx`). `load_page_rasters` returns the DISPLAY image (render when effects exist,
  else base) plus the base name and chain. Per `RasterLayerOut`, `pixels_dirty = false` preserves
  base + render + chain; a dirty layer (paint / cut / merge / bake) rewrites the base and drops the
  chain. `RasterLayerOut.image` is `Option`: pixels are required only for a dirty or not-yet-recorded
  raster, and such a raster without pixels fails that page's write (rolled back).
- `mask_clip` (typing; rasters default OFF) round-trips through `LayerRec.mask_clip`; a writer that
  passes `None` (the PS editor) preserves the stored value.
- Targeted ops (no whole-page rewrite, every other node / group preserved): `add_page_raster`
  (`PageRasterSpec`, one node + PNG on top); `update_raster_geometry` (the ONE targeted geometry
  writer, transform + deform together; `deform` is verbatim, so `None` CLEARS a mesh and a
  transform-only edit passes the current mesh); `update_raster_effects` (sets the chain and writes /
  clears the render, `base_file` intact — the only path that can express the CLEAR case).
- The writers preserve the page's surfaces and every `surface_binding` (written only by the page's
  `SurfacesEdit`). `base_file_name(page, uid)` is public so a tab names a doc raster's PNG exactly
  as the writers do.

## Text (`text.rs`, the single text writer)
- `write_page_text_payload(layers_dir, fallback_dir, page, &[TextPayloadOut])` writes each text
  node's FULL payload inline (`render_data`, canonical `transform` / `deform`, `rendered_file`,
  `mask_clip`, optional `overlay_is_image`, v4 `text_centers` / `centering_frame`). Kind-filtered
  preservation: rasters, PS groups and bands survive.
- Fully manual text Z: it always emits text `pinned` with an explicit Z and never creates a
  `TextGroup` band (legacy groups are dropped on write; their members were flattened to per-text
  bands on read by `LayerDoc::ensure_page_loaded`). `merge_preserved_text_fields` carries the
  PS-owned `group_uid`, writes the incoming `pinned_by_group` as given (the doc node owns it), and
  keeps the explicit `z` ONLY from an already-pinned disk node, so a legacy unpinned node never
  clobbers the doc's freshly flattened Z.
- `load_page_text_nodes` returns `TextNodeIn.inline` (`TextInlineIn`) when the node carries inline
  `render_data`. `write_text_image` writes the rendered PNG.

## Structural edits (`structural.rs`)
- `save_page_grouping(GroupingEdit)`: one RMW, no PNG IO — creates / removes `GroupRec`s, sets
  `group_uid` on raster and text nodes, toggles collapse / visibility / opacity, applies a complete
  band `order` (`apply_band_order`), records group-owned pins (`pinned_by_group`), prunes emptied
  text-group bands. A text put into a PS group is auto-pinned so it owns a `Band::PinnedText` Z.
- Doc-wired callers enqueue these as saver `StructuralEdit`s (`LayerDoc::enqueue_page_grouping` /
  `enqueue_page_band_order`), applied after every earlier content part of the page.
- `SurfacesEdit` is the page's full surface state, applied last; an unknown mapping kind is kept
  verbatim.

## Save-to-project merge (`merge.rs`)
`merge_unsaved_layers_into_committed(committed_dir, unsaved_dir, owned_text_pages)` merges staging
INTO committed per page (`ms_project::save_merge` calls it through the binary's `merge_layers`
closure). Two ownership axes:
1. A committed-only page (absent from staging) is preserved entirely: staging holds only the pages
   the session visited, committed may hold all (e.g. written by the eager migration).
2. For a page in both, rasters / groups take the staging version; TEXT takes it only when the page
   is in `owned_text_pages` (the doc loaded its text this session, so staging text, deletions
   included, is authoritative); otherwise committed text nodes and text-group bands are preserved.
   This keeps a PS raster-only edit on a never-loaded page from dropping committed text, without
   resurrecting a legitimately deleted one.
The owned set comes from the typing tab's `flush_text_layers`, which flushes text for EVERY
doc-resident page (`LayerDoc::resident_pages`), minus pages whose latest TEXT saver write FAILED at
the merge barrier (fail-safe, not coupled to raster / effects outcomes). The saver may elide an
owned page's unchanged write; the merge result is identical.

## Editing map
- File names, manifest IO, lock, transaction mechanics: `mod.rs`.
- Raster records, effects model, targeted ops, pruning: `rasters.rs`.
- Text payload, Z preservation: `text.rs`. Bands, grouping, surfaces, seeding: `structural.rs`.
- Merge ownership: `merge.rs`. The JSON shape itself: `../manifest.rs`; old formats: `../compat.rs`.
