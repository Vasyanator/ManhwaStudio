# Module: crates/ms-tab-cleaning/src/tools/watermark_templates/removal

## Purpose
Watermark REMOVAL inside the «Водяные знаки» tool: «Удалить знаки» removes every found copy
(the tab's `WatermarkDetections`) that has no layer yet, keeps each result as a separate
in-memory REMOVAL LAYER over its mark (the tab's `WatermarkRemovals`,
`../../../watermark_removals.rs`), shows the layers on the canvas, and «Применить в клин» writes
them into the clean layer. Before that the user can EDIT the layers: select a removed copy
(click) and redo its removal with other parameters, paint its keep mask with the removal brush,
and undo / redo those edits locally. The removal maths (classification, inversion, fill) is
`ms_watermark::remove`; this module drives it, shows it and owns the final clean pixel.

## Architecture
```text
draw_ui («Выбранный инструмент») -> panel::draw -> RemovalCommand (stored, nothing runs there)
draw_overlay_ui -> RemovalController::poll (job end -> WatermarkRemovals::append)
                -> update: command -> Start: snapshot copies without a layer + ChapterPages
                                       -> job (JobWorker): page by page, load_page (≤ 2 pages),
                                          area = window ± REMOVAL_MARGIN (next page rows when
                                          window bottom + REMOVAL_MARGIN passes the page bottom),
                                          P = clean over source, classify(P, source) ->
                                          default_for -> remove_copy(P) -> RemovalLayer
                                     Apply: check_page on EVERY page first (no load, no write),
                                       copies with a refused page or a moved clean
                                       (stale_copies) left out whole,
                                       queue the rest -> apply_step (compose-work budget / frame)
                                     Discard: clear the store
                           apply_step, per page: load_overlay_from_model -> check_page again
                              -> one chunk per part (compose_chunk over the ORIGINAL canvas overlay,
                              all parts in order) -> ONE CanvasView::replace_overlay_regions_px =
                              ONE undo step -> release_overlay_copy (page not held before, not
                              visible) -> remove_page_parts -> WatermarkDetections::drop_copies
                           LayersView::sync (visible pages, ≤ 16 Mpx / frame) -> RemovalMarks
draw_page_marks -> paint_page: part textures (store order), then corner brackets (the selected
                   copy's again in the selection colour)
scrollbar_marks -> one mark per layer in its class colour (+ found copies without a layer)

Editing (the tool delegates; see "Editing contracts"):
input_contexts -> owner_contexts (WM_REMOVAL | TOOL_BRUSH + brush.active | none) + history_contexts
apply_input    -> brush size actions, WM_REMOVAL_UNDO / _REDO -> RemovalHistory -> store
on_page_press(WM_SELECT_COPY) -> hit_copy (topmost bracket rect, decoded px) -> Selection
draw_ui        -> params::draw_brush / draw_editor -> RemovalCommand::{Redo, Deselect, TreatAsUncut, TreatAsCut}
TreatAs*Cut    -> set_selected_cut (from -> to, stale = no-op) -> set_cut + history step (no pixels)
Redo           -> RedoJob (worker: remove_copy on CopyInputs, clean None) -> poll -> finish_redo
                  (newest serial + same inputs -> set_patch, keep kept, history step)
stroke_*       -> BrushStroke (keep = f(before, soft strength)) -> set_keep; end = history step
```

## Files
- `mod.rs`: `RemovalController` (run state, apply queue, notices, clean refresh, commands),
  `apply_page`, `stale_copies`, `drop_applied_copies`.
- `job.rs`: `RemovalJob` / `run_removal`, `CopyRequest`, the area cut, the byte budget.
- `apply.rs`: `final_pixel` (THE owner of a layer's final clean pixel), `clean_moved` /
  `part_clean_moved` (the stale-clean test),
  `compose_chunk`, `chunk_work`, `check_page` (+ `page_fits`), `excluded_copies`, `ApplyRefusal`.
- `layers_view.rs`: `display_image`, `LayersView` (textures), `RemovalMarks` (brackets, scrollbar,
  keys, counts, failures), `brackets_of`.
- `panel.rs`: the panel section, `RemovalCommand`, every removal text of the run / apply part.
- `params.rs`: `Selection` (selected copy, cut state, draft), the parameter editor (with the cut
  row) and the brush section.
- `brush.rs`: `BrushTarget`, `BrushSettings`, `BrushStroke`, `blend_keep` (the brush maths),
  `page_px` (screen -> decoded page px).
- `history.rs`: `RemovalHistory` (local undo / redo of brush strokes, parameter redos and cut
  overrides).
- `job.rs` also holds `RedoJob` / `redo_copy` (one copy's parameter redo).

## Contracts and invariants
- **Working page, one model** (user decision): the job composites the area's WORKING PAGE
  `P` = clean over source (`straight_over_pixel` per pixel, the same rule as detection's
  `ms_raster::straight_rgba_over_rgb` in `../page_source.rs`) and EVERYTHING works on it: the
  engine removes from `P` (`O = P`, fill median of `P`), a redo removes from the same stored `P`
  (`CopyInputs::page`), and the layer is an opaque cutout of `P` with the removal applied
  (`R(P)` on written pixels) drawn at alpha `keep`. «Вернуть оригинал» of the brush lowers
  `keep` toward 0 (the original = `P`), «вернуть удаление» raises it toward 255.
- **Final pixel, one owner** (`apply::final_pixel`): on a written pixel with `keep > 0`, the
  OPAQUE `round(lerp(P, R(P), keep / 255))`; `keep == 0` or unwritten leaves the overlay pixel
  untouched. No clean is put back on top: it is already inside `P`. The display
  (`layers_view::display_image`) is `R(P)` at alpha `keep` over page + live clean, i.e. the same
  `lerp` while the live clean still makes `P` (tests `display_over_the_page_equals_the_applied_pixel_over_the_page`,
  `display_and_apply_agree_for_every_clean_and_keep`).
- **Stale clean**: since `P` is fixed at job time, «Применить в клин» first compares the live
  clean (canvas overlay, else the model's) with the job's clean (`CopyInputs::clean`) on every
  pixel a layer shows (`apply::part_clean_moved`, premultiplied, 2-level tolerance); a copy that
  differs is left out whole (both pages of a seam copy), its layer stays, the notice counts it
  (`removal_stale_label`) and a log line names it. Writing it would undo the user's newer edit.
- **Cut copies and the inverse ghost**: where the clean had visibly hidden part of the mark
  (the copy's `Cut` class), whole-mark subtraction on `P` subtracts the mark from the clean there
  and leaves an inverse ghost; the user repairs it with «Вернуть оригинал» on those pixels. A
  clean that merely reproduces the source over the mark changes nothing and is not cut.
- **One undo step per page**: all parts of a page go to the canvas in ONE
  `replace_overlay_regions_px` call; each rect = one part's area (window ± margin ∩ page). Every
  chunk is composed from ALL parts of the page over the ORIGINAL overlay, so overlapping rects
  carry identical pixels; a later layer (store order) wins on overlap in display and apply (D4).
  A short count from the canvas is a refusal of the page (layers kept, logged); since sizes are
  checked first it is not expected, and a partial write would be one ordinary undo step.
- **Refused pages keep their layers** (`check_page`): layers of mixed page sizes, the page's
  clean held real pixels when the removal ran (`AreaPart::clean_pixels`: a pixel with alpha > 0,
  or a clean of another size; NOT a fully transparent or undecodable clean) but neither canvas
  nor model holds it now (`CleanNotLoaded`: the write would materialize a transparent overlay and
  the autosave would replace the clean file with the patches alone), page not laid out, or a size
  that differs (`page_fits`: the canvas's overlay or layout size must equal the part's page size,
  and the model's remembered size when known — a write would RESCALE).
- **A copy is applied whole or not at all, as far as possible.** Every page is checked BEFORE any
  write; every copy with a part on a refused page is left out of ALL its pages
  (`excluded_copies`; its layer stays whole, the notice counts it). Each page is checked again at
  write time (after `load_overlay_from_model`); a page refused then leaves its copies out of the
  pages still queued. Residual case (no cross-page rollback exists): a seam copy whose earlier
  page was already written when its later page is refused at write time, or a short canvas write
  count, stays half applied — logged as an error and shown in the notice («split»). The checks run
  right before, so this needs the page to change between the preflight and its write.
- **Memory of the batch write**: the canvas loads each page from the model before writing it
  (`CanvasView::load_overlay_from_model`); a page the canvas did not hold before and that is not
  visible is released again after the write (`release_overlay_copy`: the canvas re-pulls it from
  the model when drawn), so no extra full-page copy outlives the apply.
- **Exclusion**: a run never starts beside a detection, a template build / extension or an
  apply; a detection or a build never starts beside a run (the tool's `*_unavailable`). A template
  with layers cannot be re-searched or have its result cleared (D3); no result is cleared while a
  run or an apply is in progress (both re-checked when the command runs). «Новый шаблон» /
  «Дополнить» stay allowed (layers keep their own `Arc<Template>`).
- **Seam**: the next page's rows join the area when the window bottom + `REMOVAL_MARGIN` passes
  the page bottom (the engine may write that far: offset + fill dilation). Whether the mark is cut
  by an edge or the seam is the engine's rule on MARK pixels (`classify(.., own_rows)`, contract in
  `crates/ms-watermark/src/remove/MODULE_README.md`): the job passes the area rows on the copy's own
  page; a window whose transparent margin alone crosses the seam or an edge is not cut.
- **Found vs removed**: `FoundMarks` (`../detection.rs`) skips every copy that has a layer — the
  one owner of "which copies show as found". A fully applied copy leaves `WatermarkDetections`
  (`drop_copies` by `(template, run_serial, copy_id)`).
- **Classification is fixed at removal time** ("originally cut"): nothing is recomputed when the
  clean changes later (such a copy is refused at apply, see "Stale clean"). A layer holds the engine's surroundings class and a `CutState`
  (`Whole` / `Cut` / `ClearedByUser`); its UI class is derived (`RemovalLayer::class`).
- **Cut override**: «Обработать как необрезанный» (shown only for a `Cut` copy) sets
  `ClearedByUser`; «Обработать как обрезанный» (shown only then) returns it to `Cut`. A `Whole`
  copy offers neither. The flag drives only the class colour, counts and the selected-copy line:
  no pixel changes, so neither an apply nor a running redo blocks it, and it supersedes no redo.
  `set_cut` moves only the store revision (marks and counts follow; the layer revision and its
  textures stay). Each change is one local history step (`HistoryEntry::Cut`).
- **Memory**: the job holds ≤ 2 decoded pages; layer areas cost `AREA_BYTES_PER_PX` (12 B) each,
  at most `REMOVAL_BYTES_BUDGET` (1 GiB) per run (copies past it fail with a reason). Textures
  exist only for pages in `active_source_page_window(1)`, kept for window(3).
- **GUI thread** never blocks on a worker: decode and removal run on the worker. Per-frame GUI work
  is budgeted by what is really computed: apply `APPLY_WORK_PER_FRAME` (8 M of `chunk_work`:
  chunk pixels plus the part pixels each chunk reads, overlaps counted), display
  `DISPLAY_PX_PER_FRAME` (16 M part pixels). The unit is not split: one page (one canvas call =
  one undo step) or one display part larger than the budget is still done alone in one frame.
  That is bounded in practice: a part is one template window (≤ `MAX_FRAME_SIDE` per side) plus
  `REMOVAL_MARGIN`, and a page holds few copies. The canvas's own write (model diff) is not
  counted. Repaint is requested while work waits.
- **Errors**: every failed copy and refused page has a localized reason in the panel and a
  `[cleaning::watermark_templates]` log line; a lost worker is a panel failure; a failed or
  lost redo is shown under the editor of its copy and logged.

## Editing contracts
- **One owner of the final pixel stays `apply::final_pixel`**: the brush changes only `keep`;
  the display of a partial keep (`R(P)` at alpha `keep` over page + clean) agrees with the
  applied pixel within 2 levels (test `display_and_apply_agree_for_every_clean_and_keep`).
- **Selection**: a click (`WM_SELECT_COPY`, select state only) selects the topmost layer (store
  order) whose bracket rect on the clicked page contains the point (a seam copy's half on the next
  page counts), in DECODED px of that layer's page; empty page clears it. A selection whose layer
  vanished is cleared; the draft follows the layer's parameters when they change (a landed redo,
  an undo).
- **Parameter redo**: «Пересчитать» starts one `RedoJob` per request (never on the GUI thread);
  the NEWEST request of a copy wins (`latest_redo` serial), and an answer lands only on the layer
  that still holds the very `CopyInputs` it ran on (`Arc::ptr_eq`): an applied, discarded or
  replaced layer, a newer request or a local undo / redo of that copy drops it. A landed redo
  replaces `params` + `patch` (`set_patch`), keeps `keep` (area coordinates do not depend on the
  offset) and is one history step. The redo removes from the stored working page `P`
  (`CopyInputs::page`); the class is fixed at removal time. Superseded workers are polled to their end, never
  dropped (a `JobWorker` drop joins). Defaults («По умолчанию») = `RemovalClass::default_params`.
- **Brush**: decoded page px of the layers' page size (`marks` brackets), never a canvas overlay
  (the tool implements no `ensure_hover_overlay`); radius = the shared `MaskBrush` (decoded px);
  soft dabs (`ms_tools::paint_soft_line_mask`); `keep` recomputed from the mask before the stroke
  (`blend_keep`: hide `base·(1−s)`, show `base + (255−base)·s`), only on the rows of the
  parts on the stroke's page; any area pixel may be painted (`keep` matters only where written,
  so a later redo that writes more pixels honours the painted mask). The target is the panel's
  choice inverted by `cleaning.erase_mode`, sampled per segment (latest during the gesture); a
  flip rebases the stroke on the mask painted so far, so earlier segments keep their result and
  the history step still runs from the mask before the stroke (`cleaning.rect_mode` is sampled
  by the shared stroke gesture but ignored: no rectangle brush here). `view.pan` held:
  no stroke, no cursor. A cancelled stroke restores the masks; an ended one is one history step.
- **Local history** (`history.rs`): 64 steps / 256 MiB, oldest dropped; its contexts
  `WM_UNDO_READY` / `WM_REDO_READY` are published only while it can step (and not during a stroke
  or an apply), so Ctrl+Z goes to the clean history otherwise. Cleared at an apply start, a
  discard and a new run.
- **Editing vs apply / discard**: both wait while a stroke runs or ANY redo worker runs,
  superseded ones included (`editing_block`, a disabled button with the reason; the command
  re-checks). «Пересчитать» is disabled during an apply and `start_redo` refuses it; an answer
  that still arrives during an apply is DROPPED (shown under the editor: recompute again), never
  deferred — it could split a seam copy between parameters and its history step would outlive
  the history the apply cleared. During an apply the tool publishes no editing context.
- **Apply vs detection**: «Применить в клин» waits while «Найти в главе» runs (the tool's
  `apply_unavailable`: the detection reads the live clean page by page), and a detection does
  not start during an apply (`detect_unavailable`).
- **Display refresh**: a part whose layer revision moved marks its tiles dirty before the sync
  (`LayersView::sync`): a sync uploads only missing or dirty tiles.

## Known gaps
- **Layers live in memory only** (D2): a chapter switch, restart or page op drops unapplied
  layers without a warning; the panel says so. A real warning needs a close-flow / page-op
  confirmation in `src/studio/` (separate task).
- **Undo depth**: applying more than `OVERLAY_HISTORY_LIMIT` (128) pages, or fewer huge ones
  (byte budget), drops the oldest clean history entries; the panel warns before applying.
- **Precision inside the rects**: untouched semi-transparent clean pixels inside a part rect go
  through the canvas's premultiplied copy and back to straight in the model (≤ 0.5 level; saved
  PNG bytes there may change). Outside the part rects nothing is touched.
- Layers show only while the tool is active (`draw_page_marks` reaches the active tool only).
- Mid-apply Ctrl+Z undoes the last applied page as a normal clean edit (its layers are gone).

## Editing map
- Final pixel / chunk / size check: `apply.rs`.
- Area cut, seam handling, budget, failure reasons: `job.rs` (+ `RemovalFailure` in
  `../../../watermark_removals.rs`).
- Display, brackets, scrollbar colours: `layers_view.rs`, `../marks.rs` (bracket painter),
  `ms_theme::canvas` (`WM_REMOVED_*`, `CORNER_BRACKET_*`).
- Panel and texts: `panel.rs` (+ `cleaning.tools.watermark_templates.removal_*` in `ms-i18n`).
- Cut override: button row `params.rs` (`draw_cut_row`), command `mod.rs` (`set_selected_cut`),
  state `CutState` + `set_cut` in `../../../watermark_removals.rs`, undo `history.rs`.
- Parameter editor, brush section: `params.rs`; redo worker: `job.rs` (`RedoJob`); landing and
  supersession: `mod.rs` (`finish_redo`).
- Brush maths and strokes: `brush.rs`; local history: `history.rs`; their bindings and contexts:
  `crate::input` (`WM_*`).
- Removal maths: `crates/ms-watermark/src/remove/` (not here).
