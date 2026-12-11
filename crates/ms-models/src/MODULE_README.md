# Module: crates/ms-models/src (crate `ms-models`)

## Purpose
This directory contains shared runtime models used by multiple tabs and canvas instances.
The models own user-editable chapter state that must be synchronized between GUI views,
background workers, autosave, and export code.

## Architecture
Models in this directory are usually wrapped in `Arc<Mutex<_>>` by `StudioApp` and passed
to tabs through typed setter methods. GUI code should take short snapshots from these
models and release locks before doing rendering, image processing, file I/O, or callbacks.

`BubblesModel` owns the shared bubble list, a lookup index by bubble id, canvas settings
snapshots, and monotonic revisions. Runtime bubble writes are coalesced through a background saver
and go to the unsaved staging path; the main project file is updated only by explicit project save
flows. The model owns the saver's `JoinHandle`, and the saver is quiescable: it takes a barrier
(hold/resume, reference-counted), a pause gate, and an explicit shutdown. Those are the only
mechanisms that make "the bytes are on disk" true — see the contracts below.

`CleanOverlaysModel` keeps both `egui::ColorImage` for canvas/UI upload and
`image::RgbaImage` for disk/export when an overlay is materialized. Pages with no clean layer stay
virtual (`None`) until a tool edit needs pixels; fully transparent overlays loaded from disk may
also stay virtual because they are equivalent to absence for canvas/export behavior. The
`ColorImage` side uses egui's internal premultiplied color representation; the `RgbaImage` side is
straight-alpha RGBA and is the only format that should be written to PNG or used by export
composition. The model also owns the optional decoded source-page cache so tools can share heavy
page images across tabs. That cache is reconstructable and is bounded by explicit byte/item policy,
LRU order, and optional page-window pins.

`TextMaskModel` stores detector mask alpha planes by page index with source and mask dimensions,
plus the optional detector text boxes (`TextMaskPage.blocks`) that describe the same detection.
Writers replace whole pages (mask + blocks), use closure-based in-place edits, or replace one
source-pixel rect with a region detection (`merge_region`: in place, keeps brush edits outside the
rect, stores the caller's merged box set; its raster rule `replace_mask_region` is the one owner,
also applied by the Translation tab to its own result store); readers track the
model revision to refresh local mask caches. Autoclean reads `blocks` to build a box-based mask
candidate.

## Files and submodules
- `autosave_gate.rs`: `AutosaveGate`, the per-project (`Arc`) decision of WHEN held autosave work
  is flushed to `_unsaved`. A monotonic `flush_epoch` advances when the policy interval has passed
  since the FIRST pending action, when the action count reaches the threshold, or on
  `force_flush`; each writer keeps its own `seen_epoch` and is due iff `poll() != seen_epoch`. The
  policy is read from `ms_config::autosave_policy` on every call (live settings); tests inject one
  with `AutosaveGate::with_policy_fn` instead of touching the process globals. `action_count` is
  a separate monotonic lifetime counter of noted actions (never reset by a flush); single-image
  mode compares it with its last-write baseline to decide "dirty" (`src/studio/session/image_set/`).
- `bubbles_model.rs`: shared bubble list, revision tracking, canvas settings, and
  coalesced background saving. `SharedCanvasSettings::layout` / `apply_layout` map its 13 layout
  fields to and from `ms_project::CanvasLayout` (`apply_layout` is the one way a layout preset is
  written into shared canvas settings; the layout is persisted per title, see `ms-canvas`
  `settings.rs`), and its `Default` takes them from `ms_project::BASE_BUILTIN` (the
  layout table owned by `ms-project` `canvas_layout.rs`), never from literals of its own; the pure
  project `CanvasSettings` -> `SharedCanvasSettings` conversion lives in `ms-canvas` (its
  normalizing enums are there). The bubbles document is written only through
  `ms_docstore::write` (`write_bubbles_snapshot_to`) and its staging existence is
  probed with `ms_docstore::exists` (`staged_bubbles_exist`; `BubblesModel::new` probes it,
  `new_with_staging_probe` takes an answer pre-read off the GUI thread) — never a raw file write.
  The `DocRef` comes from
  `ms_page_ops::chapter_docs::chapter_doc_for_write`, so a NEW staging document is
  created in the chapter's format (`.json` / `.db`, docstore rule B.3), never the
  process default when the chapter already has a document.
- `clean_assign.rs`: the worker I/O half of the page <-> clean binding owner (the pure rule is
  `ms_page_ops::clean_binding`, re-exported here). `PageCleanPaths` + `probe_page_clean` ->
  `PageCleanResolution` resolve one page's clean in a `CleanTreeScope` (the app's overlay loader
  uses `LOADER_CLEAN_SCOPE` = `StagedOverCommitted`: staged shadows committed, the same view the
  save-merge produces; `CommittedOnly` — what a saved chapter holds alone — has no production
  consumer yet and is exercised by the resolver tests); `scan_clean_inventory` -> `CleanInventory` (`PageCleanEntry` per page,
  `UnassignedClean` for non-canonical names) scans both trees once, and `scan_orphan_cleans` is
  its projection (`orphans_from_inventory`). `loader_clean_file` + `page_clean_snapshot`
  (`CleanSnapshotError`) own "a page's clean as a worker must see it" (see Contracts). Also: the `*_detached` naming convention
  (`detached_clean_name` / `allocate_detached_clean_path`: `<stem>[_<n>]_detached.png`, free in
  BOTH trees and never a page's canonical name), the page manager's immediate file operations
  (`write_new_clean_png`, `move_clean_file`, `delete_unassigned_clean`; typed `CleanFileOpError`),
  `attach_fit` / `load_clean_for_attach` (OPERATION policy for attaching a picked file — 1% aspect,
  rescales — not the binding rule), and moving committed files to trash. Consumers: the app
  loader, the page manager (every operation), the Cleaning tab's «Клин» status area
  (`scan_clean_inventory`: `PageCleanEntry::resolve` in `LOADER_CLEAN_SCOPE` for "not loaded",
  `orphans_from_inventory` for unassigned files) and the typing export's disk fallback
  (`probe_page_clean` in `LOADER_CLEAN_SCOPE` + `loadable_file`), so these agree with the canvas
  on which file binds; so do the page manager's clean cards (`PageCleanEntry::resolve` in
  `LOADER_CLEAN_SCOPE`).
  The scan compares found names with `clean_binding::clean_name_key` (ASCII-case-insensitive on
  Windows, as the loader's open of `<stem>.png` is there).
- `clean_overlays_model.rs`: shared clean overlay images, undo/redo history, per-consumer change
  revisions (`delta_since`), save-dirty tracking, autosave snapshots, and cached decoded page images.
  It is the runtime owner of the canvas "cache pages" setting (`cache_pages_enabled`): readers that
  need its current value (the studio's page-cache loader) ask the model, never a canvas copy.
- `text_mask_model.rs`: shared text detector masks keyed by page index.
- `session_caps.rs`: `SessionCapabilities`, the `Copy` set of features the open studio session
  offers (title documents, lasting chapter storage, clean scan, watermark templates, alt
  versions, project export, project settings), each field with a named tab consumer.
  Two values, `PROJECT` and `IMAGE_SET`; the root maps its session kind onto them in one place
  (`SessionMode::capabilities`) and pushes the value once per `StudioApp` through one
  `set_session_capabilities` per tab. Tab crates read these
  fields and never call `ProjectData::is_single_image` themselves. `Default` = `PROJECT`.
- `page_view.rs`: source-page view model shared by the app shell, the canvas and the tabs —
  page geometry with its load state (`PageImageInfo` / `SourcePageLoadState`) plus the tiled GPU
  residency of a decoded page (`PageTexture` / `TextureTile`). Producing and evicting the
  textures stays in `studio.rs`; only the types live here.
- `layer_model/`: the chapter layer document (`LayerDoc`, per-page `layers.json` manifest, text
  payload, migration, background layer saver, the one owner of layer composite order /
  visibility / group fold in `ordering.rs`, the chapter's layer undo history in `history/`, and
  transformation layers — mapping, binding, materialized warp, outline clip — in `surface/`).
  See `layer_model/MODULE_README.md`.
- `lib.rs`: module declarations for the shared model layer.

## Crate boundary
`ms-models` sits ABOVE `ms-project` (these models load and save the chapter domain model) and
BELOW `ms-canvas` and the tabs. egui appears here only as DATA types — pixel formats
(`ColorImage` / `Color32`) and, in `page_view.rs`, GPU residency handles (`TextureHandle`, `Vec2`);
an `egui::Ui` or `egui::Painter` in this crate is a layer violation. The crate may
not name `ms-canvas`, `ms-widgets` or anything in `src/`.

The three-way canvas-defaults agreement test (`canvas_defaults_agree_across_the_three_mirrors`,
the full layout against `BASE_BUILTIN` plus the named non-layout fields) therefore lives with the mirror it cannot reach from here — `CanvasState::default` in
`crates/ms-canvas/src/types.rs` — and not next to `SharedCanvasSettings::default`.

Four accessors of `layer_model/layer_doc.rs` (`LayerDoc::ensure_page_loaded`, `LayerDoc::node`,
`LayerNode::is_text`, `LayerNode::display_image`) are test-only and reach dependent crates'
tests through this crate's `test-support` feature rather than `#[cfg(test)]`; the binary enables
it from its `[dev-dependencies]`, so no production build carries them.

## Contracts and invariants
- Page-sized rasters read here (an attached clean in `clean_assign::load_clean_for_attach`,
  layer PNGs in `layer_model::layer_doc` / `layer_model::persist::png`) are decoded through
  `ms_page_ops::page_decode` (page limits of `ms_raster::page_limits`), never a bare `image` call;
  an oversized file is logged (and, for the attach, refused with `ms_project::page_too_large_message`).
- Every `clean_assign` public function that accesses images or files is synchronous and must run
  on a worker thread. Unreadable clean images remain visible to callers as diagnostic orphans.
- The page <-> clean binding (canonical `<stem>.png` name, exact-size fit) is decided only by
  `ms_page_ops::clean_binding` + `clean_assign`. Clean writers here name files through
  `OverlaySaveSnapshot::file_name` / `clean_overlay_file_name` and derive stems with
  `writer_clean_stem`; never restate the name or the fit rule. Only the exact canonical name binds:
  a same-stem file of another extension (`001.webp`) belongs to no page (`NoMatchingPage`).
- **Worker clean snapshot** (`clean_assign::page_clean_snapshot`, one owner): the model's in-memory
  straight overlay as a shared `Arc` (unsaved edits included) when it holds one, otherwise the decode
  of the caller's file — normally `loader_clean_file`, i.e. `LOADER_CLEAN_SCOPE` + `loadable_file`
  (staged shadows committed, a size mismatch is "no clean" with one warning). The file closure runs
  only when the model has no overlay; a poisoned lock reads as "no overlay"; the lock is held only
  for the `Arc` clone. Read-only toward the model: a write-back would mark the page save-dirty and
  let the autosave overwrite the staged clean. Errors are typed (`Read` / `TooLarge` / `Decode`,
  English diagnostics); consumers localize (the typing export: `tab/export.rs`).
  Non-owners on purpose: the PS editor page loader (`ms-tab-ps-editor` `page_loader.rs`, a
  mismatch is "no clean" against its own decoded size) and the cleaning region loader
  (`ms-tab-cleaning` `tools/base.rs`, nearest-resizes a mismatched overlay chunk captured on the
  GUI thread) apply different rules for their own views.
- Do not hold model locks during long operations or disk I/O. Clone snapshots first.
- To replace one bubble and remove another as one gesture (one revision step, one autosave action,
  all or nothing), use `BubblesModel::merge_into`.
- To read a single bubble (or its `extra` map) by id, use `BubblesModel::with_bubble` /
  `extra_of` instead of `snapshot()`; they look up via `bubble_index_by_id` and avoid cloning
  the whole list. The saver channel carries `BubblesSaverMessage`, whose snapshot variant holds an
  `Arc<Vec<Bubble>>`, so publishing a save shares the snapshot rather than deep-cloning it.
- **Saver quiescence — the durability contract.** Coalescing means an enqueued edit is not yet on
  disk; only these make it so, and each caller uses a different one deliberately:
  - `barrier_and_hold_blocking` — flush + HOLD, for save-to-project (taken before the merge, so the
    merge cannot copy a staging file the saver has not written yet, and the saver cannot re-create
    staging after the merge deleted it). Holds are **reference-counted**: each guard's `Resume`
    releases exactly one level; at zero the held snapshot returns to the normal (gate) decision. The
    barrier itself first force-writes whatever the autosave gate was holding, then acks. (A boolean
    hold would let a second concurrent holder release someone else's.) Shutdown during a hold waits for every
    holder, then persists the held snapshot — it must never drop it silently.
    Never call it on the GUI thread; the one exception is `shutdown_saver`, which uses it internally
    on the exit path where the drain is bounded and the process is ending anyway. Its "flushes
    everything enqueued before this call" guarantee is exact only for the FIRST holder: a barrier
    nested inside an active hold acks immediately while pre-barrier snapshots still sit in
    the worker's `pending` snapshot. Safe today (only `shutdown_saver` nests, and Shutdown waits + persists), but do
    not build a new caller on the flush semantic under concurrency without fixing that.
  - `pause_saver_for_page_op` / `pause_saver_for_discard` — PERMANENT pause: waits for the
    in-flight write, then drops all later publications and makes shutdown drain-and-join **without
    writing**. Safe for page-ops only because they reload the project afterwards; DISCARD uses its
    own entry point because it must not write at all. The two differ only in the reason the saver
    names when it logs a dropped snapshot (`runtime_log`, `[bubbles_saver]`).
  - `resume_saver_after_failed_discard` — the ONLY resume. Exists solely because a failed discard
    hands a still-running app back to the user; do not generalize it into a `resume(scope)` (a
    post-remap resume would write obsolete page indices).
  - `shutdown_saver` — drain + join at exit.
- **The discard path must not flush.** `start_exit_cleanup` pauses the saver before deleting the
  staging dir. Otherwise a write landing after the delete re-creates `_unsaved/`
  (`write_bubbles_snapshot_to` goes through `ms_docstore::write`, whose default
  `create_parent_dirs` re-creates the parent dir) and the next launch offers to restore exactly
  what the user discarded. Deletions stay eager; anti-resurrection never depends on a flush point.
- `mark_saved_to_project` probes staging EXISTENCE rather than clearing the dirty flag outright, so
  an edit accepted while the save was running is correctly still reported as unsaved afterwards.
- The saver is not respawned on demand (the model owns its handle). If the thread ever dies, each
  dropped publication is logged and persistence stops until `shutdown_saver` surfaces the error at
  exit.
- **An autosave "action" is one enqueued save gesture** (stroke commit, text edit, bubble change),
  reported via `AutosaveGate::note_action` at the enqueue funnel — never per pixel mark or per
  frame, or the action threshold would degenerate into immediate mode. The gate does no I/O and
  holds its lock only for counter updates.
- **Autosave hold — the three writers** (each takes `Option<Arc<AutosaveGate>>`; `None` = immediate
  mode, today's write-on-drain, used by tests/tools): the layer saver (`LayerDoc::enable_background_saver`)
  keeps its coalescing bucket across drains; the bubbles saver (`BubblesModel::new(.., gate)`) keeps
  its latest snapshot; the clean-overlay autosave keeps the model's dirty set
  (`CleanOverlaysModel::set_autosave_gate` + `ms_canvas::spawn_overlay_autosave_thread(.., gate)`).
  Each writes when the gate epoch moves past the epoch it last acted on. ORDER CONTRACT: an action
  is reported AFTER its job/snapshot is sent (or its dirty mark inserted), and a writer polls the
  gate BEFORE draining — so a flush epoch never covers work the pass does not contain (reversing
  either side can strand a job with no open window). Barriers, `BarrierAndHold`, non-discarding
  shutdown and `FlushAndStop` always write what is held; discard drops it. Held layer jobs keep
  their epochs unacknowledged, so `has_pending_saves()` stays true. Memory: held layer jobs carry
  pixels only for `pixels_dirty` rasters + dirty/missing text renders of pending pages (which stay
  resident) + the PS active page's raster set; bubbles hold one `Arc`; clean holds nothing extra.
- Model revisions and dirty sets are the synchronization contract with canvas/runtime
  subscribers; update them whenever visible shared state changes. `LayerDoc` keeps a document-wide
  `version` (whole-doc readers, e.g. the page manager's node count) and a per-page
  `page_revision(page)`: the `version` right after that page's last mutation (the
  `CleanOverlaysModel::page_change_revision` pattern), never removed (survives evict + re-insert), so a
  stamp only grows and is never reused. A content change of a page always advances its revision; a
  mutation of another page never does. Tabs projecting one page (typing, PS editor) gate on the page
  revision, so an edit elsewhere costs them no re-projection. Every mutator bumps through the private
  `bump_page(page)`; a raw `node_mut` edit must be followed by `mark_page_changed(page)`. GPU texture
  caches key on the per-node pixel `generation` (`LayerNode::bump_generation`), which is orthogonal.
- **One layer undo history per chapter, shared by the tabs.** `LayerDoc` holds the only
  `ActionHistory<LayerEditOp>` for layer edits (`layer_model/history/`): ops carry their page, mutate
  the DOC only and survive page switches; `evict_page` prunes the evicted page's entries. A tab
  records observer-style (`record_edit`, after its live doc mutation) and calls `undo` / `redo`,
  which also persist the page through the doc's saver funnels; it then re-projects from the page
  revision like after any doc edit. Bookkeeping only: the history never moves a revision by itself
  and is not page content. Clean-overlay strokes stay on `CleanOverlaysModel`'s own history.
- **Placement write-back rule.** A tab's runtime may write placement into the doc only while its
  projection of that page is current (the page revision it last projected equals
  `page_revision(page)`); otherwise the doc wins and the runtime re-projects first. Without it a
  deferred runtime -> doc sync would overwrite an undo (or another tab's edit) that landed while the
  projection was stale.
- Bubble ids are the stable identity for updates. Maintain the id index whenever the stored bubble
  list changes.
- Bubble autosave writes the latest snapshot to the unsaved staging path and must preserve
  explicit project-save semantics.
- A structural page operation pauses the bubble saver under its write gate, takes its shared
  snapshot, and writes that snapshot synchronously before remapping page indices. Do not add a
  bypass writer that can race this quiescence boundary.
- RGBA image buffers must match `width * height * 4`; mask buffers must match
  `width * height`.
- `TextMaskPage.blocks` are detector text boxes as `[x1, y1, x2, y2]` covering integer rects in
  **source-page pixel space** (same space as `source_size`, NOT `mask_size`); mask-space consumers
  must apply the source→mask scale themselves. Writers pass the boxes matching what the mask
  contains (raw boxes for the raw glyph mask, resolved/expanded/merged boxes for a rasterized-box
  mask). `blocks == None` means "no detector boxes known"; the model never stores `Some(vec![])`.
  A manual mask edit (`edit_page_mask` closure reporting a change) invalidates `blocks` to `None`,
  because a hand-edited mask no longer matches the detector boxes.
- Clean-overlay change delivery is NON-DESTRUCTIVE and per consumer: every page change stamps the
  page with the revision that carries it, `set_visible` stamps a visibility revision, and
  `CleanOverlaysModel::delta_since(known)` (`&self`) returns the changed page INDEXES and visibility
  newer than `known`. Several consumers (the Cleaning and Typing canvases) share one model, each
  with its own known revision; nothing may ever drain or reset change state on read, or one
  consumer steals the other's changes. The delta carries no pixels: a consumer re-reads only the
  pages it caches. `page_change_revision(idx)` exposes a page's stamp so a consumer can recognise
  that a page still holds its own last write. The save-dirty set (`save_dirty_indexes`) is separate and owned by autosave.
- PNG/export-facing clean overlay buffers must be straight-alpha RGBA. Convert from
  `Color32` with `to_srgba_unmultiplied()` before writing to `RgbaImage`.
- Undo/redo for clean overlays uses `ms_actions::ActionHistory<CleanOverlayDiffOp>`: each committed
  edit of one page is one entry holding one tiled, zstd-compressed, reversible straight-RGBA
  `RasterDiff` per written rect (a grouped `replace_regions` write: several rects, one undo step, one
  revision bump, one autosave action, later rects win on overlap; undo applies the rects' diffs in
  reverse order), bounded by a 128-step
  count cap AND a per-memory-profile COMPRESSED byte budget (`MemoryBudget::clean_overlay_undo_bytes`,
  pushed via `set_memory_profile`, which also stores the profile for `memory_profile()` readers: the
  cleaning region host budgets its generation variants by it). Applying an entry (`apply_raster_diffs`) mutates the straight-RGBA
  cache first, then re-derives the `ColorImage` over the changed rects with `from_rgba_unmultiplied`
  so both representations stay byte-consistent. Region/brush construction is bounded and runs inline;
  the full-page construction path (`apply_overlay_snapshot`: clear / quick-clean / large region apply)
  still scans+compresses synchronously on the caller's thread. Because `RasterDiff` works in straight-alpha space, a synced
  `ColorImage` pixel can differ from a directly-blitted one by at most premultiplication rounding for
  partial alpha; the save/export RGBA cache is bit-exact.
- `detach_page_overlay` (page-manager clean management) selectively removes the page's undo/redo
  entries (per-page raster diffs are independent across pages, so other pages keep their history)
  and bumps the page's detach generation. `OverlaySaveSnapshot` carries that generation: writers
  that persist snapshots WITHOUT holding the model lock must use `save_overlay_snapshots_guarded`
  (or the autosave's guarded path), which skips stale pages before writing and removes a file
  written for a page detached mid-write, so an in-flight save can never resurrect a detached
  clean layer. `restore_dirty_save_snapshots` likewise skips stale snapshots on failure restore.
  `mark_overlay_needs_save` re-queues a page's current pixels for saving without recording an edit
  (for a worker that removed the page's staged file while an edit may have re-materialized it).
- `clean_assign`'s file operations never replace an existing file: a new file is written to a
  hidden same-directory temp (`ms_docstore::temp_path_for`, `.{name}.{pid}.tmp`; crash leftovers
  are skipped by the inventory scan via `ms_docstore::is_temp_artifact`), fsynced, and renamed only
  after re-checking the
  destination is free; a move is check-then-rename (a cross-device staged -> committed move falls
  back to copy + remove). The check-then-rename is not atomic by itself — it relies on the page
  manager's single serial clean worker plus the app refusing page ops / saves while it runs.
  `delete_unassigned_clean` removes BOTH tree copies of a name (a surviving one would resurface).
- `clean_assign::trash_clean_file` accepts only paths that stay strictly inside one of the two
  managed clean folders after lexical component validation (no `..`/root re-anchoring); anything
  else is rejected with a typed `TrashCleanError` before any filesystem access.
- Page cache eviction and population must not make canvas/export results depend on whether caching
  is enabled; it is a performance cache only.
- Decoded source-page cache entries are always clean and reconstructable from page files; memory
  pressure may evict them by LRU as long as page-window pins are respected.
- Dirty or materialized clean overlay CPU data is user-editable state, not a normal cache entry.
  Memory pressure APIs may report its estimated bytes but must not evict unsaved overlay data.

## Editing map
- To change bubble persistence or shared canvas settings, edit `bubbles_model.rs`.
- To change clean overlay painting storage, saving, autosave, or undo/redo, edit
  `clean_overlays_model.rs`.
- To add or change an undoable layer edit (an op, its apply, its page save), edit
  `layer_model/history/` (see its `MODULE_README.md`).
- To change decoded source-page cache behavior for tools, edit `clean_overlays_model.rs`.
- To change detector mask storage, dimensions, allocation, or revisioning, edit
  `text_mask_model.rs`.
- To gate a tab feature on the session kind, add a field to `SessionCapabilities`
  (`session_caps.rs`) with its consumer named, set it in both constants, and read it in the tab.
