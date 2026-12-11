# Module: crates/ms-tab-cleaning/src/tools/watermark_templates

## Purpose
The «Водяные знаки» cleaning tool: the user's library of watermark templates, shown in the
«Библиотека знаков» dock panel while the tool is active, and the template SESSION that builds a
new template from 2-4 copies picked on the canvas or extends a stored one from this chapter,
and «Найти в главе»: the DETECTION of a stored template on every page of the chapter, on any
background, recorded in the tab's in-memory `WatermarkDetections` (`../../watermark_detections.rs`)
and marked on the pages and the canvas scrollbar. The template itself (maths, pick rules, search, growth, previews, on-disk format, damage
handling) is owned by `ms-watermark`; this module only drives it, shows it and stores what the
user saves. It removes nothing: no clean-overlay write, no `CleanOverlaysModel` access.

## Architecture
```text
panel buttons -> PanelState::{pending (StoreRequest), session_command (SessionCommand)}
                 (draw_library_panel runs inside CanvasView::draw: no work starts there)
                                   v
draw_overlay_ui: poll store / intake / build job -> take the diverted drag -> run the command
                 -> sync the diversion -> start the next store job
New template:  Idle -> Picking --drag (diverted)--> PickIntake worker -> PickSlot (or a notice)
               Picking --«Построить»--> Running(Build) --> Result | Failed (picks kept) | Picking (cancel)
Extend:        Idle --«Дополнить из этой главы»--> Running(Extend) --> Result | Failed | Idle
Result --«Сохранить»--> StoreRequest::Create / Save (store slot) --> Idle (or the save error)
Detect:        DetectionState::Idle --«Найти в главе»--> Running --> run replaces the template's
               record in WatermarkDetections, Idle | Failed («Закрыть») | Idle (cancel)
draw_overlay_ui: FoundMarks::refresh — rebuilds the detection marks when the store's revision
               moved (one placements copy under the lock, built outside it)
draw_page_marks (per drawn page): the page's detection marks (clipped to the page) and their
               confidence labels, then the session's marks (picks; result: found copies)
scrollbar_marks (per frame): one stripe per stored detection (window centre), from FoundMarks
```

## Files and submodules
- `mod.rs`: `WatermarkTemplatesTool` (the `CleaningTool`), the diversion sync, the command
  handler, every poll and transition, store-root resolution, store-error -> user text.
- `session.rs`: `Session` and its states, `PickSlot`, `SaveTarget` / `ExtendTarget`,
  `SessionCommand`, the «Построить» rule (`build_block`), `chapter_key`.
- `pick_intake.rs`: `PickIntake` (one worker, queued, joined on drop) and `intake_pick`
  (decode, layout -> decoded map, engine pick rules, crop, side, thumbnail).
- `job_worker.rs`: `JobWorker<P, E>`, the one worker lifecycle of the long jobs (thread, cancel
  flag, progress + end over a channel, join on answer, cancel + join on drop).
- `build_job.rs`: `BuildJob` (over `JobWorker`) and `run_job` (build or extension: picks / load,
  search page by page, growth, template, previews, marks).
- `detect_job.rs`: `DetectJob` (over `JobWorker`) and `run_detect` (load, `DetectTemplate`,
  per-page `detect_page` with the next page as context, `drop_seam_duplicates` against the page
  above, skips).
- `detection.rs`: `DetectionState`, `DetectCommand`, the result rows (`RunView`, outdated rule),
  every detection text, the detections as page marks and scrollbar marks.
- `result_view.rs`: the session section of the panel and every session text (exhaustive over
  the engine's error and warning enums), the «Сохранить» rule (`save_block`).
- `marks.rs`: `PageMark`, `MarkKind` (colours from `ms_theme::canvas`; a detection is `Found` =
  `canvas::FOUND`), the decoded px -> screen mapping and the painter; `ConfidenceLabel`, the
  label placement rule (`label_origin`, `label_shown`) and its painter.
- `store_jobs.rs`: `StoreJobRunner`, `StoreRequest` (list, rename, delete, create, save),
  `LibraryRow`, `StoreJobOutcome`; the preview decode / downscale. Its tests own the
  scratch-root and test-library helpers the module's tests share.
- `previews.rs`: `PreviewTextures` (list previews, reused per id + revision).
- `panel.rs`: the template list, `PanelState`, `PanelRow`, `row_actions`, the side summary, the
  per-row «Найти в главе» and detection result, the results of templates no longer listed.

## Contracts and invariants
- **Nothing is written before «Сохранить».** A build or extension produces an unsaved
  `ResultState`; «Отменить» drops it. A new template is `TemplateStore::create`; an extension is
  `save_library(id, revision_at_load, &grown)` on its OWN template, never `create` (a loaded
  library has no ref windows: `StoreError::MissingRefWindow`). A changed template is a
  `RevisionConflict`, shown in the result with the advice to run the extension again.
- **Selection diversion** is on exactly while the tool is active, the session capability
  `watermark_templates` holds and the session is `Picking` with fewer than `PICKS_MAX` picks
  counting the intakes in flight; `sync_diversion` re-derives it every frame (capabilities push
  and `draw_overlay_ui`) and on deactivate. The diverted rect is taken BEFORE the re-sync
  (turning the flag off drops it). The tool publishes the region base's contexts only while
  diverting, so no drag ever reaches the base's region loader. Esc drops the drag in flight;
  the panel's «Отменить» ends the session.
- **Picks** are mapped with `layout_rect_to_decoded_rect` (its one owner) and validated with
  `ms_watermark::validate_pick_rect` BEFORE any crop (the mapping's far-edge case is a 1 px
  rect outside the image). Side and size rules are the engine's. «Построить» needs no intake
  in flight, `PICKS_MIN..=PICKS_MAX` picks and both sides; the disabled button says why.
- **Chapter key** = `<title dir name>/<chapter dir name>` (`chapter_key`), the opaque
  `PageKey::chapter`; page number = `Page::idx`.
- **Workers and memory.** Every store call, page decode, build and scan runs on a worker;
  the GUI thread only polls (repaint every 100 ms while any runs) and uploads small textures
  (thumbnails ≤ 128 px, previews ≤ 256 px, list previews ≤ 192 px). A build or extension decodes ONE page at
  a time (a build decodes each pick page once for all its picks) and keeps pool windows
  across pages within a BYTE budget: at most `POOL_BYTES_BUDGET` = 512 MiB of windows
  (`frame.w · frame.h · 3` bytes each) and never more than `MAX_POOL`, the flattest kept (the
  order `grow` uses); the number dropped is shown. The grown library travels as
  `Arc<Library>` (job output -> result -> save request), so the GUI thread never copies it.
  Every worker is joined on drop (a build is cancelled first; teardown runs on the studio's
  teardown worker). Texture names come from content, never an instance counter.
- **Failures.** A page that cannot be decoded or whose prefilter is ineffective is skipped and
  listed in the result; a pick page that cannot be read or changed size, and every engine
  error, ends in `Failed` with a localized text, picks kept («Назад к выделениям»). Every
  failure is also a log line (`[cleaning::watermark_templates]`).
- **The template under extension is locked in the list**: while an extension of it runs or
  its result is unsaved, its rename and delete are disabled with the reason (either would
  turn the save into a conflict or a vanished template).
- **Idle, the tool takes no canvas gesture** (no owner context; `takes_canvas_gesture_when_idle`
  answers `false` for the registration test); while picking it publishes exactly one.
- **Image sets** (`!SessionCapabilities::watermark_templates`): the list, rename and delete
  stay; «Новый шаблон» and «Дополнить из этой главы» are disabled with the reason. «Найти в
  главе» stays (it writes nothing).
- **Detection.** One run at a time, never beside a build / extension (`build_unavailable` and
  `detect_unavailable` give each the other's reason; «Построить» too), and never started while a
  store job runs or a store request waits (a rename / delete / save of the template would race
  its load). The worker holds at most
  TWO decoded pages (the searched page and the next one, its context below the seam, reused as
  the next searched page). A copy found from both sides of a seam is kept on the EARLIER page
  (engine rule); only adjacent searched pages are compared. A page that cannot be decoded or that
  the engine refuses (too wide, out of memory) is skipped and listed; a template that cannot be
  loaded or prepared fails the run. The searched template is locked in the list (rename, delete)
  while the run lasts. A finished run REPLACES the template's record; a record whose revision
  differs from the listed template's is shown as outdated, never dropped automatically; a record
  whose template is no longer listed is shown after the list with «Очистить результаты». A run
  with skipped pages never reads as «not found»: the headline says the search was partial (or that
  nothing was searched) next to the per-page reasons. The marks hooks never scan the records or
  take the store's lock: they read `FoundMarks`, rebuilt only after a store change.
  **Confidence labels**: every detection mark (and only those) carries «Уверенность N%» under
  its page-clipped box, N = `ms_watermark::Detection::confidence` (its one owner) in whole
  percent, formatted into `FoundMarks` at rebuild (and again after a UI-locale change), never
  per frame. Screen-constant size on an `OUTLINE_BACKING` plate; the plate stays on the box's
  page (above the box when under it would leave the page, since the next page's image covers
  anything past the bottom edge); boxes under 40 × 8 pt on screen get no label. The
  records are tab memory only (no disk, no page-op remap): see `../../watermark_detections.rs`.
- **Test hygiene**: tests build the tool with `with_store_root` (a temp dir) and render their
  pages into temp dirs; without an override a test process gets a non-existent temp root, so
  no test lists or sweeps the user's `data_dir()`.

## Known gaps
- **Page renumbering double counts.** References are keyed by page POSITION. After a page op
  (insert, delete, move) an extension from the same chapter can re-add a copy already in the
  template under its new page number; it is counted twice within its group, whose cap
  (`n_cap`, 8) bounds the harm. Accepted (user decision); a content hash of the window would
  remove it.
- **Renamed folders double count.** The chapter key is `<title dir name>/<chapter dir name>`;
  after the user renames either folder, an extension from that chapter sees a new key and can
  re-add copies already in the template, with the same bound (`n_cap`) as above.
- A session lives in the tool instance of one opened chapter; switching chapters drops it.

## Editing map
- Session states, the «Построить» rule, the chapter key: `session.rs`.
- What a pick is (mapping, validation, thumbnail): `pick_intake.rs`; the rules themselves:
  `crates/ms-watermark/src/pick.rs`.
- Build / extension pipeline, progress phases, skips: `build_job.rs`.
- Every session text and the save rule: `result_view.rs` (+ `cleaning.tools.watermark_templates.*`
  in `ms-i18n` `en.json` / `ru.json`).
- Canvas mark colours and mapping, confidence label placement and look: `marks.rs`; which detections become page / scrollbar marks:
  `detection.rs`.
- Detection pipeline, progress, skips: `detect_job.rs`; its texts, state and commands:
  `detection.rs`; the record shape: `../../watermark_detections.rs`.
- Store operations, their logs, the list preview size: `store_jobs.rs`.
- What a list row shows or offers: `panel.rs`.
- Template maths, search, previews, file format: `crates/ms-watermark/src/` (not here).
