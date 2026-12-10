# Module: crates/ms-tab-cleaning/src/tools/watermark_templates

## Purpose
The «Водяные знаки» cleaning tool: the user's library of watermark templates, shown in the
«Библиотека знаков» dock panel while the tool is active, and the template SESSION that builds a
new template from 2-4 copies picked on the canvas or extends a stored one from this chapter.
The template itself (maths, pick rules, search, growth, previews, on-disk format, damage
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
draw_page_marks (per drawn page): the session's marks (picks; result: found copies)
```

## Files and submodules
- `mod.rs`: `WatermarkTemplatesTool` (the `CleaningTool`), the diversion sync, the command
  handler, every poll and transition, store-root resolution, store-error -> user text.
- `session.rs`: `Session` and its states, `PickSlot`, `SaveTarget` / `ExtendTarget`,
  `SessionCommand`, the «Построить» rule (`build_block`), `chapter_key`.
- `pick_intake.rs`: `PickIntake` (one worker, queued, joined on drop) and `intake_pick`
  (decode, layout -> decoded map, engine pick rules, crop, side, thumbnail).
- `build_job.rs`: `BuildJob` (one worker per run, cancel flag, joined on drop) and `run_job`
  (build or extension: picks / load, search page by page, growth, template, previews, marks).
- `result_view.rs`: the session section of the panel and every session text (exhaustive over
  the engine's error and warning enums), the «Сохранить» rule (`save_block`).
- `marks.rs`: `PageMark`, `MarkKind` (colours from `ms_theme::canvas`), the decoded px -> screen
  mapping and the painter.
- `store_jobs.rs`: `StoreJobRunner`, `StoreRequest` (list, rename, delete, create, save),
  `LibraryRow`, `StoreJobOutcome`; the preview decode / downscale. Its tests own the
  scratch-root and test-library helpers the module's tests share.
- `previews.rs`: `PreviewTextures` (list previews, reused per id + revision).
- `panel.rs`: the template list, `PanelState`, `PanelRow`, `row_actions`, the side summary.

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
  (thumbnails ≤ 128 px, previews ≤ 256 px, list previews ≤ 192 px). A job decodes ONE page at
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
  stay; «Новый шаблон» and «Дополнить из этой главы» are disabled with the reason.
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
- Canvas mark colours and mapping: `marks.rs`.
- Store operations, their logs, the list preview size: `store_jobs.rs`.
- What a list row shows or offers: `panel.rs`.
- Template maths, search, previews, file format: `crates/ms-watermark/src/` (not here).
