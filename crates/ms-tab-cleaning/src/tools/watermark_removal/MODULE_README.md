# Module: crates/ms-tab-cleaning/src/tools/watermark_removal

## Purpose
The standalone «Удаление водяных знаков» cleaning tool (`WatermarkRemovalTool`, re-exported by
`tools/mod.rs`). Three modes in one region-editor window: `MaskOnly` and `Clean` stream the
Python backend's `watermark.detect` / `watermark.remove`; `Chapter` («По главе (точное
вычитание)») runs the GUI-free engine in `crate::watermark_chapter` with no backend, plus the
on-disk mark library (`../watermark_library.rs`, `../watermark_entry.rs`,
`../watermark_library_window.rs`). The full contract list (GUI thread never blocks, blob length
checks, honest reporting, single-image sessions have no chapter mode) is the header of `mod.rs`;
the tool's place among the other tools is in `../MODULE_README.md`.

## Architecture
One directory module. `mod.rs` holds the header, the imports, the constants and EVERY type of
the tool — `WatermarkMode`, `WatermarkNetworkMode`, `WatermarkRemovalSettings`, the session
state, the chapter catalog / state / request / event / report types, `GrownCrop`,
`WatermarkEditorCtx` and `WatermarkRemovalTool` with its `Default` — so private fields stay
visible to every child. The children hold behaviour only:

- GUI thread: `cleaning_tool.rs` (the `CleaningTool` hooks) drives `tool_ops.rs` (inherent tool
  methods: settings load/save, status, library panel, selection diversion, job start / poll /
  apply) and `editor_ui.rs` (every `draw_*` through `WatermarkEditorCtx`).
- Workers: `backend.rs` (neural pass over IPC, settings file), `chapter_jobs.rs` (chapter
  sample / scan / apply / match / library load), `library_capture.rs` (reference crop capture and
  scratch crops). They are spawned through `ms_thread` and report over channels.
- Shared helpers: `chapter_state.rs` (state methods, page decode, geometry, previews),
  `settings.rs` (mode / settings / session-state methods), `describe.rs` (user-facing verdict
  wording).

## Files and submodules
- `mod.rs`: header and contracts, constants, all type declarations, child `mod`s, the
  `describe_conditioning` re-export.
- `settings.rs`: `impl WatermarkMode` / `WatermarkNetworkMode` / `WatermarkRemovalSettings` /
  `WatermarkSessionState`, `effective_watermark_mode`, `offered_watermark_modes`.
- `chapter_state.rs`: `impl ChapterMark` / `ChapterCatalog` / `ChapterState`, page decode,
  overlay <-> page rect mapping, crops, histogram bins, kind refit, previews, `next_library_arm`.
- `library_capture.rs`: `run_library_capture`, `grow_page_rect`, scratch-crop path / staleness /
  sweep.
- `chapter_jobs.rs`: the `run_chapter_*` workers, kind rebuild, library adopt / release / match,
  `build_library_request`, `chapter_source_ref`.
- `describe.rs`: verdict, conditioning, alpha-uncertainty, residual, quality and histogram
  wording.
- `tool_ops.rs`: `impl WatermarkRemovalTool`.
- `cleaning_tool.rs`: `impl CleaningTool for WatermarkRemovalTool`.
- `editor_ui.rs`: `draw_mode_entry` and `impl WatermarkEditorCtx`.
- `backend.rs`: `run_watermark`, request header, streamed call, blob split / decode, model
  unload, settings load / save.
- `tests.rs`: the tool's unit tests (scratch data in the system temp directory only).

## Contracts and invariants
- Visibility: a helper shared between children is `pub(super)` (visible in this module only).
  `describe_conditioning` is `pub(in crate::tools)` and re-exported by `mod.rs`, because
  `../watermark_library_window.rs`'s wording test checks it against `entry_verdict_line`; keep
  that path (`watermark_removal::describe_conditioning`) stable.
- No child does blocking work on the GUI thread; every IPC call, page decode, fit and library
  write runs in `backend.rs`, `chapter_jobs.rs` or `library_capture.rs` on a worker.
- Chapter mode owns no maths: sample validation, the `c`/`s` fit, the conditioning verdict, mark
  identity, anchor discovery, detection and removal are `crate::watermark_chapter`; this layer
  decodes pages, runs jobs, applies patches, persists and reports.
- Apply goes through `CanvasView`; the tool never writes `CleanOverlaysModel` storage itself.
  Chapter removal is applied per page through `CanvasView::replace_overlay_region_px` on the GUI
  thread. Occurrences only correlation vouched for, and marks with no model, are COUNTED as refused
  and reported, never subtracted: subtracting a mark that is not there injects an inverse one.
- `ai_requirement()` is a CONSTANT `None` (the chapter mode needs nothing, and the answer also
  feeds `ensure_active_tool_available` every frame); the Torch gate sits on the two network
  entries of the mode picker and the run button, worded from the same keys as
  `../mask_generation.rs` and reading the flag the tab pushes through
  `set_ai_backend_torch_available` (unknown resolves to available). `WatermarkMode::requires_torch`
  is what those two gates ask and nothing else consumes it.
- `WatermarkMode` is the three-way user selection; `WatermarkNetworkMode` the two-way one that
  reaches the backend, so "which IPC method does the chapter mode call" cannot be asked. The model
  catalog, the ✓/«скачать» hint, the download block, the run gate, the progress bar and the
  `CallError` mapping are REUSED from `../mask_generation.rs` (`pub(super)` items; the mapping is
  `../backend_call.rs`'s under the name `map_watermark_call_error`), never duplicated. Model ids
  (`slbr` / `wdnet` / `splitnet`) are wire values and persisted identity, so they stay literals;
  only the display label is an i18n key.
- Every request parameter passes through `WatermarkRemovalSettings::normalized()` first, so a
  hand-edited file cannot push an out-of-range tile, overlap, threshold, dilation, mode or model id
  onto the network, nor an out-of-range anchor tolerance, background radius or ring width onto the
  chapter engine; the chapter parameters are normalized by the ENGINE's own `DetectionParams` /
  `SampleParams`, so the file and the values used cannot disagree.
- Chapter jobs decode ONE page at a time and take a COPY of the catalog; the GUI draws its previous
  copy and holds the catalog UI read-only until the worker hands its version back.
  `ChapterCatalog::kinds` and `::marks` are INDEX-ALIGNED, and a mark's crops are kept in LOCKSTEP
  with its kind's calibration samples (the engine hands no sample pixels back and the library needs
  them). Catalog identity is `WatermarkKind::id`, in one place; `ChapterMark` does not duplicate it,
  and a new selection offered as a mark is resolved with `find_matching_kind`, never by comparing
  templates.
- Library entries in a chapter: `ChapterMark::pinned_entry` is the user's explicit override and
  survives a rescan; `adopted_entry` is what is in effect and is rebuilt by every scan (a scan
  releases adopted entries before pass 1 and re-applies them in pass 1.5). The chapter's own crops
  are PARKED, never dropped, so an override is reversible. A card's library SELECTION is chapter
  catalog MEMBERSHIP (a mark whose `library_entry` names the entry), never `pinned_entry`.
  Membership has THREE states (`chapter_library_selection`, `chapter_saved_entries`,
  `chapter_entry_index`): an entry can also be in the chapter because a DISCOVERED mark was saved
  to it, keeping its `mark-{n}` kind id — neither loadable (a second kind for one physical mark) nor
  removable (the scan paid for its measurements).
- The canvas reservation (`library_arm`, an ENTRY ID): `next_library_arm` is the reducer that keeps
  exactly one reservation live; `WatermarkLibraryWindow::arm_survives` ENDS one when the panel is
  hidden, the armed entry leaves the listing, or the user walks to another screen, and every ending
  is reported. The armed drag is cut out by `run_library_capture` on a lane of its own, so the
  cut-out never queues behind an icon batch or a chapter scan; writing the crop shares the panel's
  single channel and is QUEUED there. `library_arm_select_hint` is drawn beside the cancel button
  because the region base's own selection hint lives in a different dock tab. A capture is refused
  outright when the ring could not be MEASURED at all (no stated level can license such a crop).
- Single-image session (`set_session_capabilities` without `series_watermark_library`): no chapter
  mode and no library panel (`effective_watermark_mode`; the chapter mode would key the GLOBAL
  library by the scratch root). Full rule: the `mod.rs` header.
- Honest reporting is a contract, not a wording preference: see the `mod.rs` header and
  `dev-docs/watermark_chapter_decomposition_plan.md` (corrections).

## Editing map
- Modes, persisted parameters, their clamping: `settings.rs` (+ the types in `mod.rs`).
- Neural run / IPC / blob format / settings file: `backend.rs`.
- Region-editor and chapter-panel UI: `editor_ui.rs`; the tab-facing hooks: `cleaning_tool.rs`.
- Library panel requests, selection diversion, chapter job dispatch and polling: `tool_ops.rs`.
- Chapter worker passes: `chapter_jobs.rs`; capture of reference crops: `library_capture.rs`.
- Wording of verdicts: `describe.rs` (wording is load-bearing, see `describe_conditioning`).
- What a library card does to the open chapter (select / unselect / already here) or what an armed
  canvas selection becomes: `run_library_panel_request`, `unload_library_entry`,
  `chapter_library_selection`, `chapter_saved_entries`, `chapter_entry_index` (`tool_ops.rs`),
  `next_library_arm` (`chapter_state.rs`), `run_library_capture` (`library_capture.rs`); the card's
  three-way state is `entry_membership` in `../watermark_library_window.rs`.
- When a reservation ENDS: `WatermarkLibraryWindow::arm_survives` and the one place the tool
  consults it in `draw_overlay_ui`.
- How long session scratch crops live: `sweep_stale_scratch_crops` / `scratch_crop_is_stale`
  (`library_capture.rs`); the panel's delete-on-commit / discard is `remove_scratch_crop`.
- The maths behind the chapter mode: `../../watermark_chapter/`; what a stored watermark holds on
  disk or how it is exported / imported: `../watermark_library.rs` and
  `config::watermark_library_dir`; reference-crop intake, auto-match ranking and footprint trim:
  `../watermark_entry.rs`; the library screen: `../watermark_library_window.rs`, its default dock
  place `cleaning_default_dock_layout` in `../../tab.rs`.
