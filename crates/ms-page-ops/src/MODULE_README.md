# Module: crates/ms-page-ops/src

## Purpose
Crate root of `ms-page-ops`, re-exported by the binary as `crate::page_ops` (`src/lib.rs`).

GUI-free engine for STRUCTURAL page operations on a loaded chapter: move a page, insert pages
(from image files or a generated blank), delete pages, stitch several pages into one composed
page, split one page into several ordered parts, rotate and crop one page in place. An operation
is executed on disk as a journaled, crash-safe transaction that keeps every page-keyed artifact
consistent in BOTH trees — the committed chapter dir and the sibling `{chapter}_unsaved` staging
mirror (the save flow copy-merges unsaved over committed without deleting, so a tree remapped on
only one side would resurrect stale files on save).

## Architecture
```text
execute_page_op(paths, pages, op)             recover_pending_page_op(project_dir)
        |                                                   |
   fs_exec::execute                                  fs_exec::recover
        |  scan_chapter  -> plan::ChapterSnapshot           |
        |  plan::build_plan (pure) <- json_remap (pure)     |
        v                                                   v
  journal A -> phase A + per-rename dir fsync -> journal B -> phase B -> slots deleted
  (write plan)          (reversible)            (commit pt)  (idempotent)
```
- `plan.rs` + `plan/` are pure (permutation math + a journal-serializable action plan built
  from a snapshot); `json_remap.rs` is pure (`Value`-level rewrites of the page-keyed JSON
  documents); all filesystem work is `fs_exec.rs` (protocol in its header).
- Phase A stages created files (composed, cut and rotated rasters included, so they read the
  sources at their original paths) and renames every affected file to a unique temp
  (`__ms_pageop_{id}_{n}.mstmp`) in its own directory. Phase B is committed by a separate
  `page_ops_journal.b.json` written after every phase-A change is fsynced; then slot A
  (`page_ops_journal.json`) is removed. Recovery trusts B when both exist, rolls A back and B
  forward, validates every journal path first, fails closed on a missing staged artifact and
  never re-composes or re-reads an external insert source. A failed rollback keeps A.
- Rewritten JSON bodies are computed at plan time and stored IN the journal, so roll-forward
  never re-reads half-moved inputs.
- Deleted artifacts are moved (never destroyed) into `{chapter}/.pageop_trash/{unix-millis}/`
  keeping their title-relative structure; removed JSON entries are archived next to them
  (`deleted_bubbles.json`, `deleted_text_info.json`, `deleted_layers_pages.json`). Trash folders
  are never garbage-collected by the engine.
- `deleted_layers_pages.json` is ONE array of page entries, each with the page's ORIGINAL
  `img_idx`: a page deleted whole contributes its entry verbatim; a page that survives but loses
  part of its tree (a split's deleted part, a crop's removed frame) contributes the dropped
  records plus the group / text-group records they claimed. Only a dropped layer's PNG goes to
  the trash, so this record is the sole surviving copy of its transform, membership and — for a
  TEXT node — the typed text.

## Files and submodules
- `lib.rs`: the pinned public surface — `PageOpKind`, `PageOpOutcome`, `PageOpError`,
  `execute_page_op`, `recover_pending_page_op`, and the chapter types `Page` / `ProjectPaths`.
  Those two are declared here (why: at their declaration) because `ProjectData::load` must
  resolve a pending journal before any reconcile pass, so `ms-project` depends on this crate and
  re-exports them. Layout (paths need not exist): title dir — `translation_notes.txt`,
  `char_favorites.json`, `color_presets.json`, `characters/`, `terms.json`, `settings.json`;
  chapter dir — `translation_bubbles.json`, `src/`, `clean_layers/`, `cleaned/` (legacy),
  `alt_vers/`, `saved/`, `image_bubbles/`, `text_images/`, `layers/`, `text_detection/`; staging
  `{title}/{chapter}_unsaved/` — bubbles, `clean_layers/`, `image_bubbles/`, `text_images/`,
  `layers/`. Owned documents may be `.json` or `.db`: open them through `chapter_docs` /
  `ms_docstore`, never by the literal file name.
- `plan.rs` + `plan/` (map: `plan/MODULE_README.md`): the canonical page-keyed name helpers,
  snapshot / plan / geometry types (`PlacementMap`, `StitchGeometry`, `SplitGeometry`,
  `CropGeometry`, `PageGeometry`, `ComposeSource`) and the planners. `PageGeometry` has NO
  per-variant accessor on purpose: every consumer destructures it with its own exhaustive
  `match`, so a new variant fails to compile at each site that must reconsider it.
- `crop_geometry.rs` (`pub` module): the page-ROTATION model (`PageRotation`, `RotatedPage`:
  canvas size, both point mappings, crop legality), imported by the page-manager UI too.
- `clean_binding.rs` (`pub`, pure): the ONE owner of the page <-> clean-overlay binding rule
  (canonical `<stem>.png`, its inverse, page stems, the exact-size fit, found-name comparison);
  the worker resolver built on it is `ms_models::clean_assign`.
- `json_remap.rs`: bubbles / layers-manifest / `text_info` / detection-blocks rewrites over
  `serde_json::Value` (unknown fields survive), the per-op geometry application, transformation
  layers and stored angles (rules in its header).
- `fs_exec.rs`: chapter scan, journal I/O, phase A/B execution, recovery, pixel work, durability
  helpers, integration + crash-recovery tests.
- `page_decode.rs` (`pub`): the ONE decode entry for page-sized images (contract below).
- `chapter_docs.rs` (`pub`): the chapter's two owned documents as `DocRef`s, docstore rule B.3
  (`chapter_doc_for_write`: a new document joins the chapter's format) and
  `chapter_doc_durability` (staging -> `Durability::None`, committed -> the caller's); used by
  the save merge (`ms-project`) and the staging savers (`ms-models`).

## What is remapped
In committed AND unsaved trees unless noted (move / insert / delete; the geometric ops below):
- `src/{stem}.{ext}` — renamed onto the canonical stems of the new order (`{idx:03}`, same as
  `project::normalize_page_filenames`, so the next load's normalize is a no-op); committed only.
- `clean_layers/{stem}.png` — follows its page's stem (by NAME only, see Contracts).
- `layers/*.png` (`ps_p{page:04}_...`) — renamed to the new prefix; load-bearing, since
  `layer_model::persist::prune_orphan_pngs` prunes by it.
- `layers/layers.json|.db` — `img_idx` remapped, `base_file` / `rendered_file` rewritten by each
  name's embedded index, pages kept sorted; a page's `surfaces` side table travels with it.
- `translation_bubbles.json|.db` — `img_idx` remapped, bubbles of deleted pages archived,
  `crop_page_idx` remapped; when the crop TARGET page is deleted `crop_page_idx` / `crop_rect` are
  removed, so the bubble degrades to a plain image bubble.
- `text_info.json` (legacy, in `layers/` and `text_images/` of each tree) — `img_idx` remapped,
  deleted entries archived with their overlay PNGs (+ `*_layout.png`) trashed.
- `text_images/mask_page_{idx}.png` — renamed by index.
- `text_detection/{idx:05}_blocks.json` + `_mask.png` — committed only (`plan/detection.rs`).

Geometric ops (rules owned by the named file headers):
- STITCH (N pages -> one at `min(idx)`): rasters composed, documents merged and mapped —
  `plan/artifacts.rs`, `json_remap.rs`.
- SPLIT (one page -> N parts, parts deletable): rasters cut bit-exactly, every entry routed to
  ONE part (layers by exact area, bubbles by anchor), a deleted part behaves like a `Delete` —
  `plan/split.rs`.
- CROP (one page rotated + cropped in place, identity permutation): entries survive or are
  archived, stored angles gain the rotation, fine-angle degradations — `plan/crop.rs`,
  `json_remap.rs`, pixels `fs_exec.rs`.
- Detection documents under every op: `plan/detection.rs`. Mask rasters are resampled without
  interpolation at every step of every op (`ComposeSource::nearest`, set by `plan_typing_masks`
  and the detection planner).

Deliberately NOT touched:
- `alt_vers/` — alternate versions pair with pages by SORTED POSITION inside each
  `alt_vers/<name>/` (the cleaning stamp tool's `source_path_for_page` indexes the sorted list)
  and their names are arbitrary, so there is no per-file page key; every stitch and split (the
  count shifts) and crop (the page's size / orientation changes) emits a `runtime_log` warning
  instead (`plan/builder.rs`).
- typing overlay PNG names in `text_images/` (`typing_overlay_p{page:04}_...`): the page token
  is a creation-time uniqueness hint; the stable overlay uid is derived FROM the file name
  (`text_payload::stable_overlay_uid`), so renaming would sever `layers.json` references; the
  page association is `img_idx`, which IS remapped.
- `image_bubbles/` — keyed by bubble id; files of bubbles removed with a page stay as orphans,
  and the archived `deleted_bubbles.json` keeps their `image_path`.
- `cleaned/`, `saved/` — legacy folders consumed at load before any op can run
  (`reconcile_clean_layers_dir`, `ensure_clean_layers_dir`). Known edge: if `clean_layers/` is
  emptied by hand, a bootstrap re-copy from a stale `cleaned/` restores the pre-op order.

## Contracts and invariants
- **Page decode (`page_decode`).** Every reader of a page-sized image (source pages, clean
  overlays, page-sized layer rasters, stitch sources) decodes through `open_page_image` (format
  from the extension, like `image::open`), `decode_page_image` (format from the content, like
  `image::load_from_memory`) or `page_decoder` (any `ImageReader` whose format the caller chose;
  metadata such as ICC / EXIF orientation stays readable). The header is read first and checked
  with `ms_raster::page_limits::check_page_size`; an oversized page is
  `PageDecodeError::TooLarge(PageSizeError)` before any pixel allocation. The decode then runs
  under `page_decode_limits()` (both sides `MAX_PAGE_SIDE_PX`, `max_alloc` =
  `MAX_PAGE_PIXELS * 8`, RGBA16 at the largest page) instead of `image`'s 512 MiB default. A
  zero-sized header is not refused here. The crate is i18n-free: callers turn `TooLarge` into
  `project.page.decode_too_large_error` through `ms_project::page_too_large_message` and log
  with their context. The owner's numbers are re-exported here for crates without `ms-raster`.
- **Intake decode (`page_decode`).** Raw sources gathered before they become pages (the New
  Project window's imports, downloads and Reline output) decode through `open_intake_image` /
  `decode_intake_image` / `decode_intake_reader` instead: NO side or area limit. The header is
  parsed (no side limit, metadata bounded by the budget floor), then the caller's admission gets
  an `IntakeSize` whose `needed_bytes` is `ms_memory::decode_budget::image_import_peak_bytes`
  (native + 2 x RGBA8) and returns a value held for the whole decode (a reservation guard of a
  shared budget, or `()` from `admit_within(budget)`) or a refusal
  (`IntakeDecodeError::ExceedsMemory`), before any pixel allocation. Once admitted, the codec's
  `max_alloc` is `decoder_max_alloc(needed)` (headroom), so a near-budget image is refused by the
  admission, never as a codec error. The budget RULE is owned by `ms_memory::decode_budget`,
  whose floor is asserted at compile time to equal `PAGE_DECODE_MAX_ALLOC_BYTES`.
  Format-inherent caps (JPEG / GIF 65535 px, WebP 16383 px) remain codec errors. Intake output
  is not a valid page by itself: whoever writes it into a project checks `check_page_size`.
- **Stitch bounds are the page limits.** `STITCH_MAX_SIDE_PX` / `STITCH_MAX_TOTAL_PX` are
  aliases of `MAX_PAGE_SIDE_PX` / `MAX_PAGE_PIXELS` and the planner checks the canvas with
  `check_page_size`, so a stitched page always reopens (pinned by
  `stitch_canvas_bounds_match_the_page_decoder`). `BLANK_MAX_SIDE_PX` (20000, the blank-page
  dialog bound) is stricter and asserted at compile time to stay within the side limit.
- Worker-thread only (synchronous disk I/O and fsync). Callers quiesce every chapter writer
  (layer saver, bubble flush, overlay autosave) before `execute_page_op` and reload after.
- Operations hit BOTH trees immediately; they are not staged and not undone by discarding.
- `recover_pending_page_op` runs at the very start of `ProjectData::load_internal`, before any
  reconcile / normalize pass; a failed recovery aborts the load and leaves the journal.
- Clean overlays are carried by NAME only (`clean_binding::clean_overlay_stem` /
  `clean_overlay_file_name`); the engine is size-blind and never restates `<stem>.png`; the name
  match is case-sensitive on every platform (`dev-docs/known_gaps.md`, KG-022).
- The planner learns pixel sizes only through the snapshot: `scan_chapter` probes page sizes and
  the cut / reframed page's layer-PNG sizes only for stitch, split and crop (both switches are
  exhaustive `match`es). A geometric op without page sizes is `InvalidOp`; a missing layer-PNG
  size degrades that layer to its centre point with a warning.
- Nothing removed is destroyed: every removed JSON entry is archived and every removed FILE is
  trashed; a removal path without an archive is a defect. A stitch and a split keeping every part
  archive no entries (only files go to the trash).
- Legacy un-migrated documents (bubbles / `text_info` in absolute-ribbon coordinates: no
  `img_idx`, numeric `x`/`y`) are rejected with `InvalidOp` until a normal load migrated them.
- The placement affine is `rotation -> crop -> scale -> translate`. Stitch and split use
  `PageRotation::IDENTITY` (bit-for-bit pass-through, which keeps them pixel-identical); the crop
  is the one rotating placement: its `crop` is in ROTATED-CANVAS pixels, a pixel consumer
  rotates first (`PlacementMap::rotates()`, `ComposeSource::rotation`), stored angles gain
  `rotation_radians()` / `rotation_degrees()`, an axis-aligned stored rect degrades to the
  bounding box (fine angle only, warned), and a half-specified point (`map_x_without_y` ->
  `None`) must be gated out by the operation (`detection_rect_blocker` for blocks).
- `std::fs`, not the `ms_storage::global` seam (fsync, same-volume rename). Native-desktop
  feature: on wasm the journal never exists and recovery is an inert no-op.
- Owned documents (`layers/layers`, bubbles) are `.json` or `.db` and a chapter KEEPS its format
  per tree. `fs_exec::read_owned_doc` reads each under the store's lock (finishing an interrupted
  conversion, rule B.4; two different formats -> `Json` error) and records the actual format;
  the plan journals `PlannedJsonWrite { target, format, content }` with the LOGICAL body; phase
  B writes `.json` through `ms_atomic_file::write_atomic_with` and `.db` through
  `ms_docstore::write_whole_atomic`; `validate_plan` refuses a `.db` write to any other name. No
  store handle is open during phase A, and no page-keyed pattern can match a `-journal` sidecar
  or a docstore temp.
- Not owned, plain JSON here: `text_info.json`, detection blocks (JSON in both storage modes),
  journals and trash archives.
- Windows: phase-B targets are free (phase A vacated them) and A / B use distinct journal names,
  so no rename-over-existing is relied on. Directory fsync is Unix-only best-effort
  (`ms_atomic_file::sync_directory`, failure logged). Temps sit in their file's directory and the
  trash inside the chapter, so every rename stays on one volume.

## Editing map
- Page size limits: `ms_raster::page_limits` (the owner); decoder limits and the header check:
  `page_decode.rs`. Never add a second page bound here.
- New op kind or index math: `plan/permutation.rs` (`permutation_for_op`) + `PageOpKind` in
  `lib.rs`. A new PIXEL-IDENTITY op also needs a `PageGeometry` variant (the compiler then
  demands every planner and remap site) and both `fs_exec::scan_chapter` switches.
- New page-keyed artifact: `TreeSnapshot` / `ChapterSnapshot`, a `plan_*` planner in
  `plan/artifacts.rs` called from `build_plan` (`plan/builder.rs`), scanning in
  `fs_exec::scan_tree`, and a rewrite in `json_remap.rs` for a JSON document.
- Journal format / crash safety: `fs_exec.rs`; bump `JOURNAL_SCHEMA_VERSION` on any incompatible
  plan change (accepted versions and the v3 upgrade: its declaration).
- Chapter document format rule, layout, write durability of owned documents: `chapter_docs.rs`.
- Stitch / split geometry: `plan/placement.rs` (`PlacementMap`, the single affine) +
  `plan/split.rs` (`SplitGeometry::part_for_*`, the single routing decision;
  `validate_split_routing`, `resolve_split_parts`; every per-part loop branches on
  `part_new_idx` being `None`, never defaults to part 0) + `json_remap.rs` (`split_layer_routing`,
  `assign_layer_part`, `deform_mesh_cells`).
- Page rotation: only `crop_geometry.rs` (engine, pixel executor and UI preview all call it; a
  second copy of `|w·cosθ| + |h·sinθ|` is a defect).
- Crop legality and survival: `plan/crop.rs` (`resolve_crop`, `CropGeometry::keeps_*`) +
  `json_remap.rs` (`crop_layer_routing`, `layer_survives_crop`, `bubble_survives_crop`,
  `text_info_survives_crop`, `crop_page_layers`, `crop_detection_blocks`); crop pixels:
  `fs_exec.rs` (`rotate_page_raster`, `sample_nearest`, `sample_bilinear_premultiplied`).
- Transformation layers in page ops: `json_remap.rs` (`apply_page_layers_geometry`, `BAND_KEYS`,
  `split_surface_part`, `surface_survives_crop`, `archived_layer_page`); their shape is owned by
  `ms_models::layer_model` — a new page-pixel field there must be mapped here too.
- Detection gates and per-part documents: `json_remap.rs` (`detection_merge_blocker`,
  `detection_rect_blocker`, `split_detection_blocks`) + `plan/detection.rs`.
- Canonical file-name formats are OWNED by other modules (cited at the helpers in `plan.rs`);
  change them there first, then mirror here.
