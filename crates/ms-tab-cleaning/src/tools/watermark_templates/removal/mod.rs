/*
File: crates/ms-tab-cleaning/src/tools/watermark_templates/removal/mod.rs

Purpose:
Watermark REMOVAL in the «Водяные знаки» tool: «Удалить знаки» removes every found copy that has
no layer yet on a worker, from the WORKING PAGE (clean over source, taken at run time), and keeps
each result as a separate in-memory layer over its mark (`WatermarkRemovals`); the layers are shown on the canvas (corner brackets, class colours on the
scrollbar) until «Применить в клин» writes them into the clean layer, ONE undo step per page, or
«Отменить удаление» drops them.

Main responsibilities:
- `RemovalController`: the run state (idle / running / failed), the apply queue (bounded work per
  frame) with its stale-clean guard (`stale_copies`), the display caches and marks, and the
  panel section; every command a removal button raises. Layer EDITING: the selected copy (click,
  `WM_SELECT_COPY`), its parameter redo (one worker per request, latest wins per copy) and its
  cut override («Обработать как необрезанный» / «…как обрезанный»), the removal brush (keep mask), the local undo / redo history, and the input contexts of these
  states (`crate::input`: `WM_REMOVAL`, the brush contexts, `WM_UNDO_READY` / `WM_REDO_READY`).

Submodules:
- `job`: the removal worker (page loads, areas, classify, remove) and the per-copy redo worker.
- `apply`: the final clean pixel (one owner), the page chunks, the pre-write checks, the copies
  left out of an apply.
- `layers_view`: textures, brackets, scrollbar marks and the panel's snapshot.
- `panel`: the panel section and every removal text.
- `params`: the selection, the parameter editor and the brush section of the panel.
- `brush`: the brush maths and the running stroke.
- `history`: the local undo / redo of brush strokes, parameter redos and cut overrides.

Notes:
- GUI thread only; the GUI never waits on the worker. The store lock is taken briefly: handles
  (`Arc`s) are copied out and pixels built without it.
- A run never starts beside a detection or a template build / extension (the tool's
  `*_unavailable` reasons name each other), nor while an apply is in progress.
- A later layer wins on overlap (store order) in display and apply (user decision D4).
- «Применить в клин» checks every page before the first write and leaves out whole every copy
  with a refused page; a page refused only at write time after its seam partner was written is the
  documented residual («split»).
- Editing vs apply: «Применить в клин» and «Отменить удаление» wait while a brush stroke runs or
  ANY redo worker runs, superseded ones included (`editing_block`); «Пересчитать» waits while an
  apply runs (refused when the command runs too), and a redo answer that still arrives during an
  apply is dropped (shown under the editor); an apply start, a discard and a new run clear the
  local history; a redo answer whose copy's layer is gone (applied, discarded) or was replaced,
  or that a newer request / an undo superseded, is dropped on arrival. «Применить в клин» also
  waits while a detection runs (`apply_block` from the tool: the detection reads the live clean
  page by page). A running redo worker is never
  dropped (its drop would join it on the GUI thread): superseded runs are polled to their end.
- The brush and the cursor map DECODED page px (the layers' page sizes); nothing here makes the
  canvas load or create a clean overlay.
*/

mod apply;
mod brush;
mod history;
mod job;
mod layers_view;
mod panel;
mod params;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, PoisonError};

use eframe::egui;
use ms_canvas::{CanvasView, OverlayRectPx};
use ms_input::{ContextId, InputFrame, view};
use ms_log::runtime_log;
use ms_project::ProjectData;
use ms_watermark::{PxRect, RemovalError, RemovalParams, RemovalPatch, TemplateId};

use super::super::base::{StrokePoint, ToolScrollMark};
use super::job_worker::JobLost;
use super::marks;
use super::page_source::ChapterPages;
use super::store_jobs::LOG_TAG;
use crate::input::{self as cleaning_input, CleaningLabels};
use crate::watermark_detections::{self as detections, SharedWatermarkDetections};
use crate::watermark_removals::{self as removals, CopyInputs, CopyKey, CutState, RemovalLayer, SharedWatermarkRemovals, WatermarkRemovals};
use apply::{ApplyRefusal, PageFacts, PartFacts, PartPixels, check_page, chunk_work, compose_chunk, excluded_copies, part_clean_moved};
use brush::{BrushSettings, BrushStroke, exact_f32, page_px};
use history::{HistoryEntry, ParamsState, RemovalHistory};
use job::{CopyRequest, REMOVAL_BYTES_BUDGET, RedoJob, RemovalEnd, RemovalInput, RemovalJob, RemovalPhase};
use layers_view::{Bracket, LayersView, PartSnapshot, brackets_of};
use params::Selection;
pub(super) use layers_view::RemovalMarks;
pub(super) use panel::RemovalCommand;

/// Most compose work (`apply::chunk_work`: chunk pixels plus the part pixels each chunk reads)
/// «Применить в клин» does per frame. A page is one canvas call (one undo step), so it is the unit:
/// a page whose own work exceeds the budget is still done alone in one frame. That is bounded in
/// practice: each part is a template window (≤ `MAX_FRAME_SIDE` per side) plus `REMOVAL_MARGIN`,
/// and a page holds few copies. The canvas write itself (model diff) is not counted.
const APPLY_WORK_PER_FRAME: u64 = 8 * 1024 * 1024;

/// Width in points of the selection-coloured stroke over a selected copy's brackets.
const SELECTED_BRACKET_WIDTH: f32 = 2.0;

/// A run in flight.
struct RemovalRun {
    phase: RemovalPhase,
    job: RemovalJob,
}

/// The removal run state; at most one run at a time.
#[derive(Default)]
enum RemovalState {
    #[default]
    Idle,
    Running(Box<RemovalRun>),
    /// The last run could not run (user text); «Закрыть» returns to `Idle`.
    Failed { error: String },
}

/// The result of the last «Применить в клин».
#[derive(Debug, Default)]
struct ApplyNotice {
    /// Pages written.
    applied: usize,
    /// Pages refused (their layers stay), with the reason.
    refused: Vec<(usize, ApplyRefusal)>,
    /// Copies left out whole because one of their pages was refused (seam copies; their part on a
    /// written page stays a layer too).
    kept_whole: usize,
    /// Copies whose part on one page was written while a later page refused at write time (no
    /// cross-page rollback exists; the rest stays a layer). Expected 0: the checks ran first.
    split: usize,
    /// Copies left out because the live clean under a shown pixel differs from the clean their
    /// working page was made from (`apply::part_clean_moved`); their layers stay.
    stale: usize,
}

/// An apply in progress.
struct ApplyRun {
    pages: VecDeque<usize>,
    total: usize,
    /// Copies not written on any page (a page of theirs was refused before or during the apply).
    excluded: HashSet<CopyKey>,
    /// Copies with a part already written by this apply.
    written: HashSet<CopyKey>,
    notice: ApplyNotice,
}

/// One parameter redo in flight.
struct RedoRun {
    key: CopyKey,
    /// The request's serial: only the newest request of a key (`latest_redo`) may land.
    serial: u64,
    /// The inputs the redo works on: it lands only on the layer that still holds them.
    inputs: Arc<CopyInputs>,
    params: RemovalParams,
    job: RedoJob,
}

/// A brush stroke in progress.
struct ActiveStroke {
    stroke: BrushStroke,
    /// The decoded size of the stroke's page (its layers' page size).
    page_size: [u32; 2],
    /// The last painted point, decoded page px.
    last: egui::Pos2,
}

/// One part to apply: its pixel handles (source included), whether its page's clean held pixels.
struct ApplyPart {
    snapshot: PartSnapshot,
    clean_pixels: bool,
}

/// The removal side of the tool (see the file header).
pub(super) struct RemovalController {
    store: SharedWatermarkRemovals,
    state: RemovalState,
    applying: Option<ApplyRun>,
    notice: Option<ApplyNotice>,
    /// The command a panel button raised this frame.
    command: Option<RemovalCommand>,
    view: LayersView,
    marks: RemovalMarks,
    /// The selected copy and its parameter draft.
    selection: Option<Selection>,
    /// The selected copy's brackets per page (refreshed with the marks; painted highlighted).
    selected_brackets: Vec<(usize, Bracket)>,
    brush: BrushSettings,
    stroke: Option<ActiveStroke>,
    /// `view.pan` is held this frame (no brush stroke, no brush cursor).
    pan_active: bool,
    history: RemovalHistory,
    /// Every redo worker still running, superseded ones included (polled to their end).
    redos: Vec<RedoRun>,
    /// The serial of the newest live request per copy; an answer of another serial is dropped.
    latest_redo: HashMap<CopyKey, u64>,
    redo_serial: u64,
    /// The last redo failure per copy (user text), shown under the editor.
    redo_failures: HashMap<CopyKey, String>,
    /// The binding texts of the hints.
    labels: Arc<CleaningLabels>,
}

impl RemovalController {
    /// A controller over the tab's `store`.
    pub(super) fn new(store: SharedWatermarkRemovals) -> Self {
        Self {
            store,
            state: RemovalState::Idle,
            applying: None,
            notice: None,
            command: None,
            view: LayersView::default(),
            marks: RemovalMarks::default(),
            selection: None,
            selected_brackets: Vec::new(),
            brush: BrushSettings::default(),
            stroke: None,
            pan_active: false,
            history: RemovalHistory::default(),
            redos: Vec::new(),
            latest_redo: HashMap::new(),
            redo_serial: 0,
            redo_failures: HashMap::new(),
            labels: Arc::default(),
        }
    }

    /// Whether a removal run is in flight.
    pub(super) fn running(&self) -> bool {
        matches!(self.state, RemovalState::Running(_))
    }

    /// Whether a run or an apply is in progress.
    pub(super) fn busy(&self) -> bool {
        self.running() || self.applying.is_some()
    }

    /// Whether template `id` has layers now (read under the store lock: commands re-check here,
    /// never against a snapshot of the previous frame).
    pub(super) fn template_locked(&self, id: &TemplateId) -> bool {
        removals::lock(&self.store).has_template(id)
    }

    /// The layers as marks (keys and templates with a layer, counts) as of the last refresh.
    pub(super) fn marks(&self) -> &RemovalMarks {
        &self.marks
    }

    /// The panel section. `any_detection`: some detection run is stored; `found`: found copies
    /// without a layer; `start_block`: why «Удалить знаки» is disabled.
    /// `apply_block`: why «Применить в клин» must wait for the rest of the tool (a detection).
    pub(super) fn draw_panel(&mut self, ui: &mut egui::Ui, any_detection: bool, found: usize, start_block: Option<&str>, apply_block: Option<&str>) {
        let applying = self.applying.as_ref().map(|run| (run.total - run.pages.len(), run.total));
        let editing_block = self.editing_block();
        let view = panel::PanelView { any_detection, found, start_block, state: &self.state, applying, notice: self.notice.as_ref(), marks: &self.marks, editing_block, apply_block };
        panel::draw(ui, &view, &mut self.command);
        if self.marks.counts().iter().sum::<usize>() == 0 {
            return;
        }
        ui.separator();
        params::draw_brush(ui, &mut self.brush, &self.labels);
        ui.separator();
        let (redo_running, redo_failure) = match &self.selection {
            Some(selection) => (self.latest_redo.contains_key(&selection.key), self.redo_failures.get(&selection.key).map(String::as_str)),
            None => (false, None),
        };
        let redo_block = self.applying.is_some().then(|| t!("cleaning.tools.watermark_templates.removal_busy_tooltip"));
        let editor = params::EditorView { redo_running, redo_failure, redo_block, brush_on: self.brush.enabled, labels: &self.labels };
        params::draw_editor(ui, self.selection.as_mut(), &editor, &mut self.command);
    }

    /// Why «Применить в клин» / «Отменить удаление» wait now: a brush stroke runs or a redo
    /// worker runs — ANY, a superseded one too, so no answer can arrive during an apply
    /// (`None` = they need not).
    fn editing_block(&self) -> Option<&'static str> {
        (self.stroke.is_some() || !self.redos.is_empty()).then(|| t!("cleaning.tools.watermark_templates.removal_editing_busy_tooltip"))
    }

    /// Whether «Применить в клин» is in progress.
    pub(super) fn applying(&self) -> bool {
        self.applying.is_some()
    }

    /// Test seam: an apply in progress with nothing queued.
    #[cfg(test)]
    pub(super) fn begin_empty_apply_for_tests(&mut self) {
        self.applying = Some(ApplyRun { pages: VecDeque::new(), total: 0, excluded: HashSet::new(), written: HashSet::new(), notice: ApplyNotice::default() });
    }

    /// The binding texts the hints are built from (pushed by the tool every frame).
    pub(super) fn set_labels(&mut self, labels: &Arc<CleaningLabels>) {
        if !Arc::ptr_eq(&self.labels, labels) {
            self.labels = Arc::clone(labels);
        }
    }

    /// Polls the running job (progress, and its end: the layers join the store) and the redo
    /// workers (an answer lands or is dropped, see `finish_redo`).
    pub(super) fn poll(&mut self) {
        self.poll_redos();
        let RemovalState::Running(run) = &mut self.state else { return };
        let poll = run.job.poll();
        if let Some(phase) = poll.phase {
            run.phase = phase;
        }
        let Some(end) = poll.end else { return };
        self.state = match end {
            Ok(RemovalEnd::Done(output)) => {
                let output = *output;
                removals::lock(&self.store).append(output.layers, output.failed);
                RemovalState::Idle
            }
            Ok(RemovalEnd::Cancelled) => RemovalState::Idle,
            Err(JobLost) => RemovalState::Failed { error: t!("cleaning.tools.watermark_templates.job_lost_error").to_owned() },
        };
    }

    /// The per-frame pass after the canvas draw: the panel's command (`start_block` re-checked
    /// for a start), a bounded apply step, the texture sync and the marks. Returns whether the tool should repaint soon.
    pub(super) fn update(&mut self, ctx: &egui::Context, canvas: &mut CanvasView, project: &ProjectData, detections: &SharedWatermarkDetections, start_block: Option<&str>, apply_block: Option<&str>) -> bool {
        if let Some(command) = self.command.take() {
            self.handle_command(command, canvas, project, detections, start_block, apply_block);
        }
        let visible = canvas.active_source_page_window(1);
        let mut repaint = self.apply_step(canvas, detections, &visible);
        let retain = canvas.active_source_page_window(3);
        repaint |= self.view.sync(ctx, &self.store, &visible, &retain);
        if self.marks.refresh(&self.store) {
            repaint = true;
            self.sync_selection();
        }
        repaint || !self.redos.is_empty()
    }

    /// Runs one panel command.
    fn handle_command(&mut self, command: RemovalCommand, canvas: &CanvasView, project: &ProjectData, detections: &SharedWatermarkDetections, start_block: Option<&str>, apply_block: Option<&str>) {
        match command {
            RemovalCommand::Start => {
                if start_block.is_none() && !self.busy() {
                    self.history.clear();
                    self.start(canvas, project, detections);
                }
            }
            RemovalCommand::Cancel => {
                if let RemovalState::Running(run) = &self.state {
                    run.job.cancel();
                }
            }
            RemovalCommand::Apply => {
                if !self.busy() && self.editing_block().is_none() && apply_block.is_none() {
                    self.history.clear();
                    self.start_apply(canvas);
                }
            }
            RemovalCommand::Discard => {
                if !self.busy() && self.editing_block().is_none() {
                    removals::lock(&self.store).clear();
                    self.view.clear();
                    self.notice = None;
                    self.history.clear();
                    self.selection = None;
                    self.selected_brackets.clear();
                    self.redo_failures.clear();
                    runtime_log::log_info(format!("{LOG_TAG} removal layers discarded"));
                }
            }
            RemovalCommand::Redo => self.start_redo(),
            RemovalCommand::Deselect => {
                self.selection = None;
                self.selected_brackets.clear();
            }
            RemovalCommand::TreatAsUncut => self.set_selected_cut(CutState::Cut, CutState::ClearedByUser),
            RemovalCommand::TreatAsCut => self.set_selected_cut(CutState::ClearedByUser, CutState::Cut),
            RemovalCommand::DismissFailure => {
                if matches!(self.state, RemovalState::Failed { .. }) {
                    self.state = RemovalState::Idle;
                }
            }
            RemovalCommand::DismissNotice => self.notice = None,
        }
    }

    /// Snapshots every found copy without a layer and starts the worker.
    fn start(&mut self, canvas: &CanvasView, project: &ProjectData, detections: &SharedWatermarkDetections) {
        // Two brief locks, never nested.
        let with_layer: HashSet<CopyKey> = removals::lock(&self.store).layers().iter().map(|layer| layer.key.clone()).collect();
        let copies: Vec<CopyRequest> = {
            let store = detections::lock(detections);
            store
                .runs()
                .iter()
                .flat_map(|run| {
                    run.copies.iter().map(move |copy| CopyRequest {
                        key: CopyKey { template_id: run.template_id.clone(), run_serial: run.run_serial, copy_id: copy.copy_id },
                        template: Arc::clone(&run.template),
                        page_idx: copy.page_idx,
                        page_size: copy.page_size,
                        window: PxRect { x: copy.detection.x, y: copy.detection.y, w: run.frame.w, h: run.frame.h },
                    })
                })
                .filter(|request| !with_layer.contains(&request.key))
                .collect()
        };
        if copies.is_empty() {
            return;
        }
        let input = RemovalInput { pages: ChapterPages::of(project, canvas.clean_overlays_model_handle()), copies, budget: REMOVAL_BYTES_BUDGET };
        self.state = match RemovalJob::start(input) {
            Ok(job) => RemovalState::Running(Box::new(RemovalRun { phase: RemovalPhase::Starting, job })),
            Err(err) => {
                runtime_log::log_error(format!("{LOG_TAG} cannot start the removal worker: {err}"));
                RemovalState::Failed { error: tf!("cleaning.tools.watermark_templates.job_start_error", error = err) }
            }
        };
    }

    /// «Применить в клин»: checks EVERY page before any write (`apply::check_page` on what the
    /// canvas and the model hold now, without loading anything), leaves out every copy with a part
    /// on a refused page (`apply::excluded_copies`: a seam copy is written whole or not at all) and
    /// every copy whose live clean moved since its working page was taken (`stale_copies`, also
    /// whole), and queues the remaining pages.
    fn start_apply(&mut self, canvas: &CanvasView) {
        let (pages, copies, facts) = {
            let store = removals::lock(&self.store);
            let copies: Vec<(CopyKey, Vec<usize>)> = store.layers().iter().map(|layer| (layer.key.clone(), layer.parts.iter().map(|part| part.page_idx).collect())).collect();
            let mut facts: BTreeMap<usize, Vec<PartFacts>> = BTreeMap::new();
            for layer in store.layers() {
                for part in &layer.parts {
                    facts.entry(part.page_idx).or_default().push(PartFacts { page_size: part.page_size, clean_pixels: part.clean_pixels });
                }
            }
            (store.pages(), copies, facts)
        };
        if pages.is_empty() {
            return;
        }
        let mut refused = BTreeMap::new();
        for (&page, parts) in &facts {
            if let Err(refusal) = check_page(parts, page_facts(canvas, page)) {
                runtime_log::log_warn(format!("{LOG_TAG} removal layers of page {page} not applied: {refusal}"));
                refused.insert(page, refusal);
            }
        }
        let refused_pages: BTreeSet<usize> = refused.keys().copied().collect();
        let excluded = excluded_copies(&copies, &refused_pages);
        let kept_whole = copies.iter().filter(|(key, pages)| excluded.contains(key) && pages.iter().any(|page| !refused_pages.contains(page))).count();
        let stale: HashSet<CopyKey> = stale_copies(&self.store, canvas, &refused_pages).into_iter().filter(|key| !excluded.contains(key)).collect();
        let mut excluded = excluded;
        excluded.extend(stale.iter().cloned());
        let queue: VecDeque<usize> = pages.into_iter().filter(|page| !refused_pages.contains(page)).collect();
        runtime_log::log_info(format!("{LOG_TAG} apply of removal layers started: {} pages queued, {} refused, {kept_whole} seam copies kept whole, {} copies left out (clean changed since the removal)", queue.len(), refused.len(), stale.len()));
        self.notice = None;
        let notice = ApplyNotice { refused: refused.into_iter().collect(), kept_whole, stale: stale.len(), ..ApplyNotice::default() };
        self.applying = Some(ApplyRun { total: queue.len(), pages: queue, excluded, written: HashSet::new(), notice });
    }

    /// Applies queued pages while the frame's compose work stays within `APPLY_WORK_PER_FRAME`
    /// (one page at least, see the constant). A page the canvas did not hold before and that is
    /// not in `visible` has its canvas copy released after the write. Returns whether pages wait.
    fn apply_step(&mut self, canvas: &mut CanvasView, detections: &SharedWatermarkDetections, visible: &HashSet<usize>) -> bool {
        let Some(mut run) = self.applying.take() else { return false };
        let mut used = 0u64;
        while let Some(&page) = run.pages.front() {
            let parts = self.apply_parts(page, &run.excluded);
            let work = chunk_work(&parts.iter().map(|part| part.snapshot.rect).collect::<Vec<_>>());
            if used > 0 && used.saturating_add(work) > APPLY_WORK_PER_FRAME {
                break;
            }
            run.pages.pop_front();
            used = used.saturating_add(work.max(1));
            if parts.is_empty() {
                continue;
            }
            let held_before = canvas.overlay_image(page).is_some();
            let result = apply_page(canvas, page, &parts);
            if !held_before && !visible.contains(&page) {
                canvas.release_overlay_copy(page);
            }
            let keys: HashSet<CopyKey> = parts.iter().map(|part| part.snapshot.key.clone()).collect();
            match result {
                Ok(()) => {
                    run.notice.applied += 1;
                    let applied = removals::lock(&self.store).remove_page_parts(page, &run.excluded);
                    drop_applied_copies(detections, &applied);
                    run.written.extend(keys);
                }
                Err(refusal) => {
                    // Refused at write time (the page changed after the checks): its copies are
                    // left out of the pages still queued; a copy already written on an earlier page
                    // cannot be rolled back (`split`).
                    let split = keys.iter().filter(|key| run.written.contains(*key)).count();
                    if split > 0 {
                        runtime_log::log_error(format!("{LOG_TAG} removal layers of page {page} not applied ({refusal}); {split} seam copies stay half applied"));
                    } else {
                        runtime_log::log_warn(format!("{LOG_TAG} removal layers of page {page} not applied: {refusal}"));
                    }
                    run.notice.split += split;
                    run.notice.refused.push((page, refusal));
                    run.excluded.extend(keys);
                }
            }
        }
        if run.pages.is_empty() {
            runtime_log::log_info(format!(
                "{LOG_TAG} apply of removal layers finished: {} pages written, {} refused, {} seam copies kept whole, {} split",
                run.notice.applied,
                run.notice.refused.len(),
                run.notice.kept_whole,
                run.notice.split
            ));
            run.notice.refused.sort_by_key(|(page, _)| *page);
            self.notice = Some(run.notice);
            false
        } else {
            self.applying = Some(run);
            true
        }
    }

    /// The parts on `page` of every copy not in `excluded`, in store order (handles copied under
    /// the lock).
    fn apply_parts(&self, page: usize, excluded: &HashSet<CopyKey>) -> Vec<ApplyPart> {
        let store = removals::lock(&self.store);
        store
            .layers()
            .iter()
            .filter(|layer| !excluded.contains(&layer.key))
            .flat_map(|layer| {
                PartSnapshot::of(layer)
                    .zip(layer.parts.iter())
                    .filter(|(snapshot, _)| snapshot.page_idx == page)
                    .map(|(snapshot, part)| ApplyPart { snapshot, clean_pixels: part.clean_pixels })
            })
            .collect()
    }

    /// Paints the layers of page `page_idx` (textures, then corner brackets).
    pub(super) fn paint_page(&mut self, painter: &egui::Painter, page_idx: usize, image_rect: egui::Rect) {
        self.view.paint(painter, page_idx, image_rect);
        for bracket in self.marks.brackets(page_idx) {
            if let Some(screen) = marks::mark_screen_rect(image_rect, bracket.page_size, bracket.rect) {
                marks::paint_corner_brackets(painter, screen, bracket.top, bracket.bottom);
            }
        }
        // The selected copy: its brackets again, the light stroke in the selection colour.
        for (_, bracket) in self.selected_brackets.iter().filter(|(page, _)| *page == page_idx) {
            if let Some(screen) = marks::mark_screen_rect(image_rect, bracket.page_size, bracket.rect) {
                for segment in marks::bracket_segments(screen, bracket.top, bracket.bottom) {
                    painter.line_segment(segment, egui::Stroke::new(SELECTED_BRACKET_WIDTH, ms_theme::canvas::SELECTION));
                }
            }
        }
    }

    /// One scrollbar mark per layer, in its class colour.
    pub(super) fn scroll_marks(&self) -> &[ToolScrollMark] {
        self.marks.scroll()
    }
}

/// Layer editing: selection, parameter redo, brush, local history, input.
impl RemovalController {
    /// Whether the store holds a layer now.
    fn has_layers(&self) -> bool {
        !removals::lock(&self.store).layers().is_empty()
    }

    /// The canvas-owner contexts of the editing states (`crate::input`), for a tool that is not
    /// picking: none without layers or during an apply; the brush (`TOOL_BRUSH` + the shared
    /// `BRUSH_ACTIVE`) while «Кисть» is on; the select state `WM_REMOVAL` otherwise.
    pub(super) fn owner_contexts(&self) -> Vec<ContextId> {
        if self.applying.is_some() || !self.has_layers() {
            return Vec::new();
        }
        if self.brush.enabled { vec![cleaning_input::TOOL_BRUSH, ms_tools::mask_brush::BRUSH_ACTIVE] } else { vec![cleaning_input::WM_REMOVAL] }
    }

    /// `WM_UNDO_READY` / `WM_REDO_READY` while the local history can undo / redo (not during a
    /// stroke or an apply): only then do the local undo / redo shadow the clean history's.
    pub(super) fn history_contexts(&self) -> Vec<ContextId> {
        if self.stroke.is_some() || self.applying.is_some() {
            return Vec::new();
        }
        let undo = self.history.can_undo().then_some(cleaning_input::WM_UNDO_READY);
        let redo = self.history.can_redo().then_some(cleaning_input::WM_REDO_READY);
        undo.into_iter().chain(redo).collect()
    }

    /// This frame's editing input: the pan state, the shared brush size actions (brush on), the
    /// local undo / redo. Returns whether something visible changed.
    pub(super) fn apply_input(&mut self, input: &InputFrame) -> bool {
        self.pan_active = input.mode_active(view::PAN);
        let mut changed = self.brush.enabled && self.brush.brush.apply_input(input);
        if self.stroke.is_none() {
            if input.fired(cleaning_input::WM_REMOVAL_UNDO).is_some() {
                changed |= self.step_history(true);
            } else if input.fired(cleaning_input::WM_REMOVAL_REDO).is_some() {
                changed |= self.step_history(false);
            }
        }
        changed
    }

    /// One local undo (`undo`) or redo. A redo in flight for a copy the step changes is
    /// superseded (its answer would overwrite the step). Returns whether a step ran.
    fn step_history(&mut self, undo: bool) -> bool {
        let keys = {
            let mut store = removals::lock(&self.store);
            if undo { self.history.undo(&mut store) } else { self.history.redo(&mut store) }
        };
        let Some(keys) = keys else { return false };
        for key in &keys {
            self.latest_redo.remove(key);
        }
        self.sync_selection();
        true
    }

    /// The press of `WM_SELECT_COPY` at `point`: selects the topmost removed copy under it, or
    /// clears the selection on empty page. Returns `true` (the press was used).
    pub(super) fn select_at(&mut self, canvas: &CanvasView, point: StrokePoint) -> bool {
        let hit = canvas.page_scene_rect(point.page_idx).and_then(|page_rect| {
            let store = removals::lock(&self.store);
            hit_copy(&store, point.page_idx, page_rect, point.scene_pos).map(|layer| Selection::new(layer.key.clone(), layer.class(), layer.cut, layer.params))
        });
        self.selection = hit;
        self.refresh_selected_brackets();
        true
    }

    /// Follows the store: the selected copy's class, cut state and parameters (a landed redo, an undo reset
    /// the draft), or no selection when its layer is gone.
    fn sync_selection(&mut self) {
        if let Some(selection) = &mut self.selection {
            let store = removals::lock(&self.store);
            match store.layer(&selection.key) {
                Some(layer) => selection.follow(layer.class(), layer.cut, layer.params),
                None => self.selection = None,
            }
        }
        self.refresh_selected_brackets();
    }

    /// Re-derives the selected copy's brackets (painted from inside the canvas draw, no lock).
    fn refresh_selected_brackets(&mut self) {
        self.selected_brackets = match &self.selection {
            Some(selection) => removals::lock(&self.store).layer(&selection.key).map(brackets_of).unwrap_or_default(),
            None => Vec::new(),
        };
    }

    /// «Обработать как необрезанный» / «…как обрезанный»: moves the selected copy's cut state from
    /// `from` to `to` and records the local undo step. Nothing happens when the layer no longer
    /// holds `from` (a stale command). No pixel changes, so neither an apply nor a running redo
    /// blocks it; the marks follow the store revision next frame.
    fn set_selected_cut(&mut self, from: CutState, to: CutState) {
        let Some(key) = self.selection.as_ref().map(|selection| selection.key.clone()) else { return };
        let changed = {
            let mut store = removals::lock(&self.store);
            store.layer(&key).is_some_and(|layer| layer.cut == from) && store.set_cut(&key, to)
        };
        if !changed {
            return;
        }
        runtime_log::log_info(format!("{LOG_TAG} copy {} cut state set by the user: {from:?} -> {to:?}", key.copy_id));
        self.history.record(HistoryEntry::Cut { key, before: from, after: to });
        self.sync_selection();
    }

    /// «Пересчитать»: redoes the selected copy with its draft on a new worker; the newest request
    /// of a copy wins.
    fn start_redo(&mut self) {
        let Some(selection) = &self.selection else { return };
        if self.applying.is_some() {
            // The button is disabled during an apply; a command raised the frame it started is
            // refused here (a seam copy could get old parameters on one page, new on the other).
            runtime_log::log_info(format!("{LOG_TAG} redo of copy {} refused: an apply is in progress", selection.key.copy_id));
            return;
        }
        let (key, params) = (selection.key.clone(), selection.draft);
        if let Err(err) = params.validate() {
            runtime_log::log_warn(format!("{LOG_TAG} redo of copy {} refused: {err}", key.copy_id));
            self.redo_failures.insert(key, params::redo_error_text(&err.to_string()));
            return;
        }
        let Some(inputs) = removals::lock(&self.store).layer(&key).map(|layer| Arc::clone(&layer.inputs)) else { return };
        self.redo_serial += 1;
        let serial = self.redo_serial;
        match RedoJob::start(Arc::clone(&inputs), params) {
            Ok(job) => {
                runtime_log::log_info(format!("{LOG_TAG} redo of copy {} of template {} (run {}) started: {params:?}", key.copy_id, key.template_id.as_str(), key.run_serial));
                self.redo_failures.remove(&key);
                self.latest_redo.insert(key.clone(), serial);
                self.redos.push(RedoRun { key, serial, inputs, params, job });
            }
            Err(err) => {
                runtime_log::log_error(format!("{LOG_TAG} cannot start the redo worker: {err}"));
                self.redo_failures.insert(key, tf!("cleaning.tools.watermark_templates.job_start_error", error = err));
            }
        }
    }

    /// Takes every redo answer that arrived (`finish_redo`).
    fn poll_redos(&mut self) {
        let mut index = 0;
        while index < self.redos.len() {
            let Some(end) = self.redos[index].job.poll() else {
                index += 1;
                continue;
            };
            let RedoRun { key, serial, inputs, params, .. } = self.redos.swap_remove(index);
            self.finish_redo(&key, serial, &inputs, params, end);
        }
    }

    /// One redo answer: dropped unless it is the newest request of its copy (`latest_redo`) and
    /// the copy's layer still holds `inputs` (not applied, discarded or replaced); otherwise a
    /// success replaces the layer's parameters and pixels (its keep mask stays) as one history
    /// step, and a failure is shown under the editor.
    fn finish_redo(&mut self, key: &CopyKey, serial: u64, inputs: &Arc<CopyInputs>, params: RemovalParams, end: Result<Result<RemovalPatch, RemovalError>, JobLost>) {
        if self.latest_redo.get(key) != Some(&serial) {
            runtime_log::log_info(format!("{LOG_TAG} superseded redo of copy {} dropped", key.copy_id));
            return;
        }
        self.latest_redo.remove(key);
        if self.applying.is_some() {
            // Not expected (an apply waits for every redo worker), kept as the last guard: a redo
            // landing mid-apply could split a seam copy between parameters, and its history step
            // would outlive the history the apply cleared.
            runtime_log::log_warn(format!("{LOG_TAG} redo of copy {} dropped: it arrived during an apply", key.copy_id));
            self.redo_failures.insert(key.clone(), t!("cleaning.tools.watermark_templates.removal_redo_dropped_error").to_owned());
            return;
        }
        match end {
            Ok(Ok(patch)) => {
                let patch = Arc::new(patch);
                let landed = {
                    let mut store = removals::lock(&self.store);
                    let before = store.layer(key).filter(|layer| Arc::ptr_eq(&layer.inputs, inputs)).map(|layer| ParamsState { params: layer.params, patch: Arc::clone(&layer.patch) });
                    before.filter(|_| store.set_patch(key, params, Arc::clone(&patch)))
                };
                match landed {
                    Some(before) => {
                        runtime_log::log_info(format!("{LOG_TAG} redo of copy {} landed", key.copy_id));
                        self.history.record(HistoryEntry::Params { key: key.clone(), before, after: ParamsState { params, patch } });
                        self.sync_selection();
                    }
                    None => runtime_log::log_info(format!("{LOG_TAG} redo of copy {} dropped: its layer is gone", key.copy_id)),
                }
            }
            Ok(Err(err)) => {
                runtime_log::log_warn(format!("{LOG_TAG} redo of copy {} of template {} (run {}) failed: {err}", key.copy_id, key.template_id.as_str(), key.run_serial));
                self.redo_failures.insert(key.clone(), params::redo_error_text(&err.to_string()));
            }
            Err(JobLost) => {
                self.redo_failures.insert(key.clone(), t!("cleaning.tools.watermark_templates.job_lost_error").to_owned());
            }
        }
    }

    /// Whether a brush stroke of this controller runs.
    pub(super) fn stroking(&self) -> bool {
        self.stroke.is_some()
    }

    /// The decoded size of page `page_idx` as its layers know it (`None`: no layer on it).
    fn layer_page_size(&self, page_idx: usize) -> Option<[u32; 2]> {
        self.marks.brackets(page_idx).first().map(|bracket| bracket.page_size)
    }

    /// Begins a brush stroke at `point` (brush on, no pan, no apply, a layer on the page).
    pub(super) fn stroke_begin(&mut self, canvas: &CanvasView, point: StrokePoint) {
        if !self.brush.enabled || self.pan_active || self.applying.is_some() || self.stroke.is_some() {
            return;
        }
        let Some(page_size) = self.layer_page_size(point.page_idx) else { return };
        let Some(px) = canvas.page_scene_rect(point.page_idx).and_then(|rect| page_px(point.scene_pos, rect, page_size)) else { return };
        let target = self.brush.target.for_stroke(point.modes.erase);
        let mut stroke = BrushStroke::new(point.page_idx, target);
        stroke.paint(&mut removals::lock(&self.store), px, px, self.brush.brush.radius_px(), target);
        self.stroke = Some(ActiveStroke { stroke, page_size, last: px });
    }

    /// Continues the stroke to `to` (a point on another page is ignored: the stroke driver ends
    /// the stroke and begins a new one at a page seam). The target follows `to`'s erase sample
    /// (latest during the gesture).
    pub(super) fn stroke_update(&mut self, canvas: &CanvasView, to: StrokePoint) {
        let radius = self.brush.brush.radius_px();
        let target = self.brush.target.for_stroke(to.modes.erase);
        let Some(active) = &mut self.stroke else { return };
        if to.page_idx != active.stroke.page_idx() {
            return;
        }
        let Some(px) = canvas.page_scene_rect(to.page_idx).and_then(|rect| page_px(to.scene_pos, rect, active.page_size)) else { return };
        active.stroke.paint(&mut removals::lock(&self.store), active.last, px, radius, target);
        active.last = px;
    }

    /// Ends the stroke: its changes become one history step.
    pub(super) fn stroke_end(&mut self) {
        if let Some(active) = self.stroke.take()
            && let Some(entry) = active.stroke.finish()
        {
            self.history.record(entry);
        }
    }

    /// Ends the stroke without its result (the claim was cancelled): the masks are restored.
    pub(super) fn stroke_cancel(&mut self) {
        if let Some(active) = self.stroke.take() {
            active.stroke.cancel(&mut removals::lock(&self.store));
        }
    }

    /// The brush cursor at `pointer` (brush on, no pan, over a page with layers): two rings of the
    /// brush radius in DECODED px of the page's layers. Nothing is loaded for it.
    pub(super) fn draw_cursor(&self, ui: &mut egui::Ui, canvas: &CanvasView, pointer: Option<egui::Pos2>) {
        if !self.brush.enabled || self.pan_active {
            return;
        }
        let Some(pointer) = pointer else { return };
        let Some(page_idx) = canvas.page_index_at_scene_pos(pointer) else { return };
        let (Some(page_rect), Some(page_size)) = (canvas.page_scene_rect(page_idx), self.layer_page_size(page_idx)) else { return };
        if page_size[0] == 0 {
            return;
        }
        // Screen points per decoded px along x.
        let scale = page_rect.width() / exact_f32(page_size[0]);
        let radius_px = f32::from(u16::try_from(self.brush.brush.radius_px()).unwrap_or(u16::MAX));
        let radius = (radius_px * scale).max(0.5);
        ui.ctx().output_mut(|out| out.cursor_icon = egui::CursorIcon::None);
        ui.painter().circle_stroke(pointer, radius, egui::Stroke::new(2.0, ms_theme::canvas::CORNER_BRACKET_INNER));
        ui.painter().circle_stroke(pointer, (radius - 1.0).max(0.5), egui::Stroke::new(1.0, ms_theme::canvas::CORNER_BRACKET_OUTER));
    }
}

/// The topmost layer (last in store order) whose window on page `page_idx` (its corner-bracket
/// rect: a seam copy's half on that page) contains `scene_pos`; the page is laid out at
/// `page_rect` and mapped by each layer's own decoded page size.
fn hit_copy(store: &WatermarkRemovals, page_idx: usize, page_rect: egui::Rect, scene_pos: egui::Pos2) -> Option<&RemovalLayer> {
    store.layers().iter().rev().find(|layer| {
        brackets_of(layer).iter().any(|(page, bracket)| {
            *page == page_idx
                && page_px(scene_pos, page_rect, bracket.page_size).is_some_and(|p| {
                    let (x0, y0) = (f64::from(bracket.rect.x), f64::from(bracket.rect.y));
                    let (x, y) = (f64::from(p.x), f64::from(p.y));
                    x >= x0 && y >= y0 && x < x0 + f64::from(bracket.rect.w) && y < y0 + f64::from(bracket.rect.h)
                })
        })
    })
}

/// The copies (on pages outside `refused_pages`) whose live clean differs from the clean their
/// working page was made from on a pixel the layer shows (`apply::part_clean_moved`): applying
/// the stale `P` would undo the user's newer clean edit there. The live clean is the canvas
/// overlay, else the model's (checked under the model lock: O(part pixels) of that page), else
/// none (a page neither holds: `check_page` refuses it when its clean held pixels). Handles are
/// copied out under the store lock first; the two locks are never nested.
fn stale_copies(store: &SharedWatermarkRemovals, canvas: &CanvasView, refused_pages: &BTreeSet<usize>) -> HashSet<CopyKey> {
    let parts: Vec<PartSnapshot> = removals::lock(store).layers().iter().flat_map(PartSnapshot::of).filter(|part| !refused_pages.contains(&part.page_idx)).collect();
    let mut by_page: BTreeMap<usize, Vec<&PartSnapshot>> = BTreeMap::new();
    for part in &parts {
        by_page.entry(part.page_idx).or_default().push(part);
    }
    let model = canvas.clean_overlays_model_handle();
    let mut stale = HashSet::new();
    for (page, parts) in by_page {
        let moved = |part: &PartSnapshot, live: Option<&egui::ColorImage>| {
            let pixels = PartPixels { rect: part.rect, area_row0: part.area_row0, area_w: part.area_w, restored: &part.patch.restored, written: &part.patch.written, keep: &part.keep, page: &part.inputs.page };
            part_clean_moved(&pixels, part.inputs.clean.as_ref(), live)
        };
        let keys: Vec<CopyKey> = if let Some(overlay) = canvas.overlay_image(page) {
            parts.iter().filter(|part| moved(part, Some(overlay))).map(|part| part.key.clone()).collect()
        } else if let Some(model) = &model {
            // Reading pixels cannot observe a half-made change: a poisoned lock is recovered.
            let locked = model.lock().unwrap_or_else(PoisonError::into_inner);
            parts.iter().filter(|part| moved(part, locked.get(page))).map(|part| part.key.clone()).collect()
        } else {
            parts.iter().filter(|part| moved(part, None)).map(|part| part.key.clone()).collect()
        };
        for key in keys {
            runtime_log::log_warn(format!("{LOG_TAG} removal layer of copy {} not applied: the clean of page {page} changed since the removal", key.copy_id));
            stale.insert(key);
        }
    }
    stale
}

/// What the canvas and the model hold of page `page` now (no load, brief model lock).
fn page_facts(canvas: &CanvasView, page: usize) -> PageFacts {
    // Reading a size and a presence cannot observe a half-made change: a poisoned lock is recovered.
    let (model_size, model_holds) = canvas.clean_overlays_model_handle().map_or((None, false), |model| {
        let locked = model.lock().unwrap_or_else(PoisonError::into_inner);
        (locked.overlay_size(page), locked.get(page).is_some())
    });
    let canvas_size = canvas.overlay_size(page).or_else(|| canvas.page_layout_size(page));
    PageFacts { model_size, canvas_size, clean_held: model_holds || canvas.overlay_image(page).is_some() }
}

/// Writes the parts of page `page` into the clean as ONE canvas call (one undo step), after the
/// lazy load from the model and `check_page` on the facts as they are now.
///
/// # Errors
/// Every `ApplyRefusal`: nothing written except for `Write` with `written > 0` (a canvas refusal
/// after passed checks; the written rects are one undo step).
fn apply_page(canvas: &mut CanvasView, page: usize, parts: &[ApplyPart]) -> Result<(), ApplyRefusal> {
    // Lazily load the page from the model as drawing it would (else the canvas write would
    // materialize a transparent overlay under the rects).
    canvas.load_overlay_from_model(page);
    let part_facts: Vec<PartFacts> = parts.iter().map(|part| PartFacts { page_size: part.snapshot.page_size, clean_pixels: part.clean_pixels }).collect();
    check_page(&part_facts, page_facts(canvas, page))?;
    let pixels: Vec<PartPixels<'_>> = parts
        .iter()
        .map(|part| PartPixels {
            rect: part.snapshot.rect,
            area_row0: part.snapshot.area_row0,
            area_w: part.snapshot.area_w,
            restored: &part.snapshot.patch.restored,
            written: &part.snapshot.patch.written,
            keep: &part.snapshot.keep,
            page: &part.snapshot.inputs.page,
        })
        .collect();
    let chunks: Vec<(OverlayRectPx, egui::ColorImage)> = pixels
        .iter()
        .filter_map(|part| {
            let rect = part.rect;
            let target = OverlayRectPx { x: usize::try_from(rect.x).ok()?, y: usize::try_from(rect.y).ok()?, w: usize::try_from(rect.w).ok()?, h: usize::try_from(rect.h).ok()? };
            Some((target, compose_chunk(canvas.overlay_image(page), rect, &pixels)))
        })
        .collect();
    let regions: Vec<(OverlayRectPx, &egui::ColorImage)> = chunks.iter().map(|(target, chunk)| (*target, chunk)).collect();
    let written = canvas.replace_overlay_regions_px(page, &regions);
    if written == parts.len() { Ok(()) } else { Err(ApplyRefusal::Write { written, total: parts.len() }) }
}

/// Drops the fully applied copies `applied` from the detection records (one call per run).
fn drop_applied_copies(detections: &SharedWatermarkDetections, applied: &[CopyKey]) {
    if applied.is_empty() {
        return;
    }
    let mut by_run: BTreeMap<(&TemplateId, u64), Vec<u32>> = BTreeMap::new();
    for key in applied {
        by_run.entry((&key.template_id, key.run_serial)).or_default().push(key.copy_id);
    }
    let mut store = detections::lock(detections);
    for ((id, serial), ids) in by_run {
        store.drop_copies(id, serial, &ids);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watermark_detections::tests::{copy_at, run_of};
    use crate::watermark_removals::tests::{key, layer};
    use crate::watermark_removals::{RemovalClass, WatermarkRemovals};
    use image::RgbaImage;

    #[test]
    fn applied_copies_leave_the_detection_records() {
        let shared = detections::WatermarkDetections::shared();
        detections::lock(&shared).replace(run_of("0123456789abcdef0123456789abcdef", vec![copy_at(0, [100, 100], 0, 0), copy_at(1, [100, 100], 0, 0)]));
        let serial = detections::lock(&shared).runs()[0].run_serial;
        let applied = [CopyKey { run_serial: serial, ..key(1) }, CopyKey { run_serial: serial + 7, ..key(0) }];
        drop_applied_copies(&shared, &applied);
        let ids: Vec<u32> = detections::lock(&shared).runs()[0].copies.iter().map(|copy| copy.copy_id).collect();
        assert_eq!(ids, [0], "copy 1 of this run dropped; a key of another run drops nothing");
    }

    /// The data-loss guard: a page whose clean held pixels when the removal ran, held by neither
    /// the canvas nor the model now, is refused before anything is written.
    #[test]
    fn a_page_whose_clean_nobody_holds_is_refused_without_a_write() {
        let model = Arc::new(std::sync::Mutex::new(ms_models::clean_overlays_model::CleanOverlaysModel::new_from_pages(&[std::path::PathBuf::from("001.png")])));
        let mut canvas = CanvasView::default();
        canvas.set_overlays_model(Arc::clone(&model));
        let revision = model.lock().unwrap_or_else(PoisonError::into_inner).revision();
        let mut seam = layer(key(0), RemovalClass::Uniform, [2, 2], &[(0, PxRect { x: 0, y: 0, w: 2, h: 2 })], [1, 1, 1]);
        seam.parts[0].clean_pixels = true;
        let parts: Vec<ApplyPart> = PartSnapshot::of(&seam).map(|snapshot| ApplyPart { snapshot, clean_pixels: true }).collect();
        assert_eq!(apply_page(&mut canvas, 0, &parts), Err(ApplyRefusal::CleanNotLoaded));
        assert!(canvas.overlay_image(0).is_none(), "nothing materialized on the canvas");
        assert_eq!(model.lock().unwrap_or_else(PoisonError::into_inner).revision(), revision, "nothing written to the model");
    }

    /// The stale-clean guard: a copy whose live clean (here the model's) differs from the clean
    /// its working page was made from on a shown pixel is left out; an unchanged one is not, and
    /// a page already refused is not looked at.
    #[test]
    fn a_copy_whose_clean_changed_since_the_removal_is_stale() {
        let model = Arc::new(std::sync::Mutex::new(ms_models::clean_overlays_model::CleanOverlaysModel::new_from_pages(&[std::path::PathBuf::from("001.png")])));
        let mut canvas = CanvasView::default();
        canvas.set_overlays_model(Arc::clone(&model));
        let store = WatermarkRemovals::shared();
        let job_clean = RgbaImage::from_pixel(4, 4, image::Rgba([50, 60, 70, 255]));
        let mut same = layer(key(0), RemovalClass::Textured, [4, 4], &[(0, rect(0, 0, 4, 4))], [1, 1, 1]);
        same.inputs = Arc::new(CopyInputs { template: Arc::clone(&same.inputs.template), page: same.inputs.page.clone(), clean: Some(job_clean.clone()), window: [0, 0] });
        let mut moved = layer(key(1), RemovalClass::Textured, [4, 4], &[(0, rect(6, 6, 4, 4))], [1, 1, 1]);
        moved.inputs = Arc::new(CopyInputs { template: Arc::clone(&moved.inputs.template), page: moved.inputs.page.clone(), clean: Some(job_clean.clone()), window: [0, 0] });
        removals::lock(&store).append(vec![same, moved], Vec::new());
        // The live clean: the job's clean everywhere except one pixel under copy 1, painted since.
        let mut live = RgbaImage::from_pixel(20, 20, image::Rgba([50, 60, 70, 255]));
        live.put_pixel(7, 7, image::Rgba([255, 0, 0, 255]));
        model.lock().unwrap_or_else(PoisonError::into_inner).replace_from_rgba(0, live);
        assert!(canvas.overlay_image(0).is_none(), "the canvas holds no copy: the model's clean is read");
        let stale = stale_copies(&store, &canvas, &BTreeSet::new());
        assert_eq!(stale, [key(1)].into_iter().collect::<HashSet<_>>());
        assert!(stale_copies(&store, &canvas, &[0].into_iter().collect()).is_empty(), "a refused page is not checked");
        removals::lock(&store).set_keep(&key(1), Arc::new(vec![0; 16]));
        assert!(stale_copies(&store, &canvas, &BTreeSet::new()).is_empty(), "keep 0 everywhere: nothing of copy 1 is shown");
    }

    fn rect(x: u32, y: u32, w: u32, h: u32) -> PxRect {
        PxRect { x, y, w, h }
    }

    /// Page 0 laid out at (0, 0) at 2x: decoded px (x, y) sit at screen (2x, 2y).
    fn page_rect() -> egui::Rect {
        egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(200.0, 200.0))
    }

    #[test]
    fn a_click_selects_the_topmost_copy_its_seam_half_or_nothing() {
        let mut store = WatermarkRemovals::default();
        let mut a = layer(key(0), RemovalClass::Uniform, [30, 30], &[(0, rect(0, 0, 30, 30))], [1, 1, 1]);
        a.window = rect(10, 10, 20, 20);
        let mut b = layer(key(1), RemovalClass::Textured, [30, 30], &[(0, rect(10, 10, 30, 30))], [1, 1, 1]);
        b.window = rect(20, 20, 20, 20);
        // A seam copy of page 0 reaching 6 rows into page 1.
        let mut seam = layer(key(2), RemovalClass::TexturedCut, [20, 20], &[(0, rect(60, 86, 20, 14)), (1, rect(60, 0, 20, 6))], [1, 1, 1]);
        seam.window = rect(60, 90, 20, 16);
        store.append(vec![a, b, seam], Vec::new());
        let at = |page: usize, x: f32, y: f32| hit_copy(&store, page, page_rect(), egui::pos2(2.0 * x, 2.0 * y)).map(|layer| layer.key.copy_id);
        assert_eq!(at(0, 12.0, 12.0), Some(0));
        assert_eq!(at(0, 25.0, 25.0), Some(1), "the later layer is on top where they overlap");
        assert_eq!(at(0, 5.0, 5.0), None, "the margin of the area is not the copy");
        assert_eq!(at(0, 70.0, 95.0), Some(2), "the seam copy on its own page");
        assert_eq!(at(1, 70.0, 3.0), Some(2), "…and its half on the next page");
        assert_eq!(at(1, 70.0, 8.0), None, "below its window on the next page");
    }

    /// A store with one textured layer whose keep mask was brushed, and a controller over it.
    fn brushed_controller() -> (SharedWatermarkRemovals, RemovalController) {
        let store = WatermarkRemovals::shared();
        removals::lock(&store).append(vec![layer(key(0), RemovalClass::Textured, [40, 20], &[(0, rect(0, 0, 40, 20))], [1, 1, 1])], Vec::new());
        removals::lock(&store).set_keep(&key(0), Arc::new(vec![7; 800]));
        let controller = RemovalController::new(Arc::clone(&store));
        (store, controller)
    }

    fn patch_of(value: u8) -> RemovalPatch {
        RemovalPatch { restored: image::RgbImage::from_pixel(40, 20, image::Rgb([value; 3])), written: vec![true; 800] }
    }

    #[test]
    fn only_the_newest_redo_of_a_copy_lands_and_the_mask_stays() {
        let (store, mut controller) = brushed_controller();
        let inputs = Arc::clone(&removals::lock(&store).layer(&key(0)).expect("a layer").inputs);
        let params = RemovalParams { strength: 1.2, ..RemovalClass::Textured.default_params() };
        controller.latest_redo.insert(key(0), 2);
        controller.finish_redo(&key(0), 1, &inputs, params, Ok(Ok(patch_of(50))));
        assert_eq!(removals::lock(&store).layer(&key(0)).expect("a layer").patch.restored.get_pixel(0, 0).0, [1, 1, 1], "an older request is dropped");
        assert!(controller.latest_redo.contains_key(&key(0)), "the newer one still runs");
        controller.finish_redo(&key(0), 2, &inputs, params, Ok(Ok(patch_of(60))));
        {
            let locked = removals::lock(&store);
            let landed = locked.layer(&key(0)).expect("a layer");
            assert_eq!(landed.patch.restored.get_pixel(0, 0).0, [60, 60, 60]);
            assert_eq!(landed.params, params);
            assert_eq!(*landed.keep, vec![7; 800], "a redo keeps the user's mask");
        }
        assert!(controller.latest_redo.is_empty() && controller.editing_block().is_none());
        assert!(controller.history.can_undo(), "a landed redo is one local step");
        assert!(controller.step_history(true));
        assert_eq!(removals::lock(&store).layer(&key(0)).expect("a layer").params, RemovalClass::Textured.default_params(), "undo restores the parameters");
    }

    #[test]
    fn a_redo_for_a_vanished_or_replaced_layer_is_dropped_and_a_failure_is_shown() {
        let _guard = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let (store, mut controller) = brushed_controller();
        let params = RemovalClass::Textured.default_params();
        let stale_inputs = Arc::new(CopyInputs { template: Arc::new(crate::watermark_detections::tests::test_template()), page: image::RgbImage::new(40, 20), clean: None, window: [0, 0] });
        controller.latest_redo.insert(key(0), 1);
        controller.finish_redo(&key(0), 1, &stale_inputs, params, Ok(Ok(patch_of(50))));
        assert_eq!(removals::lock(&store).layer(&key(0)).expect("a layer").patch.restored.get_pixel(0, 0).0, [1, 1, 1], "other inputs: another layer, dropped");
        assert!(!controller.history.can_undo());
        controller.latest_redo.insert(key(0), 2);
        controller.redos.push(RedoRun { key: key(0), serial: 2, inputs: stale_inputs, params, job: RedoJob::lost() });
        controller.poll_redos();
        assert!(controller.redos.is_empty() && controller.latest_redo.is_empty());
        assert!(controller.redo_failures.contains_key(&key(0)), "a lost worker is a failure under the editor");
        removals::lock(&store).clear();
        controller.latest_redo.insert(key(0), 3);
        let inputs = Arc::new(CopyInputs { template: Arc::new(crate::watermark_detections::tests::test_template()), page: image::RgbImage::new(40, 20), clean: None, window: [0, 0] });
        controller.finish_redo(&key(0), 3, &inputs, params, Ok(Ok(patch_of(50))));
        assert!(!controller.history.can_undo(), "the layer is gone (applied, discarded): nothing lands");
    }

    /// An apply in progress refuses a new redo and drops an answer that still arrives (no seam
    /// copy split between parameters, no history step outliving the cleared history).
    #[test]
    fn no_redo_starts_or_lands_during_an_apply() {
        let _guard = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let (store, mut controller) = brushed_controller();
        let layer_params = removals::lock(&store).layer(&key(0)).expect("a layer").params;
        let mut selection = Selection::new(key(0), RemovalClass::Textured, CutState::Whole, layer_params);
        selection.draft.dx = 1;
        controller.selection = Some(selection);
        controller.begin_empty_apply_for_tests();
        controller.start_redo();
        assert!(controller.redos.is_empty() && controller.latest_redo.is_empty(), "refused during an apply");
        let inputs = Arc::clone(&removals::lock(&store).layer(&key(0)).expect("a layer").inputs);
        controller.latest_redo.insert(key(0), 1);
        controller.finish_redo(&key(0), 1, &inputs, RemovalParams { dx: 1, ..layer_params }, Ok(Ok(patch_of(50))));
        assert_eq!(removals::lock(&store).layer(&key(0)).expect("a layer").params, layer_params, "an answer during an apply is dropped");
        assert!(!controller.history.can_undo(), "no history step during an apply");
        assert!(controller.redo_failures.contains_key(&key(0)), "the drop is shown under the editor");
    }

    /// Apply / discard wait for EVERY redo worker: a superseded slow one keeps them waiting
    /// after the newest landed.
    #[test]
    fn a_superseded_redo_still_running_blocks_the_apply() {
        let (store, mut controller) = brushed_controller();
        let inputs = Arc::clone(&removals::lock(&store).layer(&key(0)).expect("a layer").inputs);
        let params = RemovalParams { strength: 1.2, ..RemovalClass::Textured.default_params() };
        // A: request 1, still running (not polled yet); B: request 2, already answered.
        controller.redos.push(RedoRun { key: key(0), serial: 1, inputs: Arc::clone(&inputs), params, job: RedoJob::lost() });
        controller.latest_redo.insert(key(0), 2);
        controller.finish_redo(&key(0), 2, &inputs, params, Ok(Ok(patch_of(60))));
        assert!(controller.latest_redo.is_empty(), "B landed");
        assert!(controller.editing_block().is_some(), "A still runs: apply waits");
        controller.poll_redos();
        assert!(controller.redos.is_empty() && controller.editing_block().is_none(), "A ended (dropped as superseded): apply may run");
        assert_eq!(removals::lock(&store).layer(&key(0)).expect("a layer").patch.restored.get_pixel(0, 0).0, [60, 60, 60], "A's end changed nothing");
    }

    #[test]
    fn a_real_redo_runs_on_a_worker_and_lands() {
        let (store, mut controller) = brushed_controller();
        let layer_params = removals::lock(&store).layer(&key(0)).expect("a layer").params;
        let mut selection = Selection::new(key(0), RemovalClass::Textured, CutState::Whole, layer_params);
        selection.draft.dx = 1;
        controller.selection = Some(selection);
        controller.start_redo();
        assert!(controller.editing_block().is_some(), "apply and discard wait for the redo");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !controller.redos.is_empty() && std::time::Instant::now() < deadline {
            controller.poll_redos();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(controller.redos.is_empty(), "the redo answered");
        assert_eq!(removals::lock(&store).layer(&key(0)).expect("a layer").params.dx, 1);
        assert_eq!(controller.selection.as_ref().map(|selection| selection.draft.dx), Some(1), "the draft follows the landed parameters");
    }

    /// «Обработать как необрезанный» clears a cut copy's flag (amber class), records one local
    /// step whose undo restores it, and «…как обрезанный» is offered and works afterwards; a stale
    /// command (the layer no longer holds the expected state) does nothing.
    #[test]
    fn the_cut_override_is_undoable_and_reversible() {
        let (store, mut controller) = brushed_controller();
        removals::lock(&store).set_cut(&key(0), CutState::Cut);
        let params = removals::lock(&store).layer(&key(0)).expect("a layer").params;
        controller.selection = Some(Selection::new(key(0), RemovalClass::TexturedCut, CutState::Cut, params));
        controller.set_selected_cut(CutState::ClearedByUser, CutState::Cut);
        assert!(!controller.history.can_undo(), "stale: the layer is not cleared");
        controller.set_selected_cut(CutState::Cut, CutState::ClearedByUser);
        assert_eq!(removals::lock(&store).layer(&key(0)).expect("a layer").class(), RemovalClass::Textured);
        assert_eq!(controller.selection.as_ref().map(|selection| (selection.class, selection.cut)), Some((RemovalClass::Textured, CutState::ClearedByUser)));
        assert!(controller.marks.refresh(&store), "the marks follow the store revision");
        assert_eq!(controller.marks.counts(), [0, 1, 0]);
        assert!(controller.step_history(true));
        assert_eq!(controller.selection.as_ref().map(|selection| selection.cut), Some(CutState::Cut), "undo restores the cut flag");
        assert!(controller.step_history(false));
        controller.set_selected_cut(CutState::ClearedByUser, CutState::Cut);
        assert_eq!(removals::lock(&store).layer(&key(0)).expect("a layer").class(), RemovalClass::TexturedCut, "«…как обрезанный» returns it");
        assert_eq!(*removals::lock(&store).layer(&key(0)).expect("a layer").keep, vec![7; 800], "no pixel state changed");
    }

    #[test]
    fn the_editing_states_publish_one_owner_and_the_history_its_contexts() {
        let (store, mut controller) = brushed_controller();
        assert_eq!(controller.owner_contexts(), [cleaning_input::WM_REMOVAL]);
        controller.brush.enabled = true;
        assert_eq!(controller.owner_contexts(), [cleaning_input::TOOL_BRUSH, ms_tools::mask_brush::BRUSH_ACTIVE]);
        assert!(controller.history_contexts().is_empty());
        controller.history.record(HistoryEntry::Keep(vec![history::KeepChange { key: key(0), before: Arc::new(vec![255; 800]), after: Arc::new(vec![7; 800]) }]));
        assert_eq!(controller.history_contexts(), [cleaning_input::WM_UNDO_READY]);
        assert!(controller.step_history(true));
        assert_eq!(controller.history_contexts(), [cleaning_input::WM_REDO_READY]);
        removals::lock(&store).clear();
        assert!(controller.owner_contexts().is_empty(), "no layers, no canvas gesture");
    }

    #[test]
    fn a_lost_run_fails_and_discard_waits_for_it() {
        let _guard = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let store = WatermarkRemovals::shared();
        removals::lock(&store).append(vec![layer(key(0), RemovalClass::Uniform, [2, 2], &[(0, PxRect { x: 0, y: 0, w: 2, h: 2 })], [1, 1, 1])], Vec::new());
        let mut controller = RemovalController::new(Arc::clone(&store));
        controller.state = RemovalState::Running(Box::new(RemovalRun { phase: RemovalPhase::Starting, job: RemovalJob::lost() }));
        assert!(controller.busy());
        assert!(controller.template_locked(&key(0).template_id));
        controller.poll();
        assert!(matches!(controller.state, RemovalState::Failed { .. }), "a lost worker is a failure");
        assert!(!controller.busy());
        assert_eq!(removals::lock(&store).layers().len(), 1, "the layers survive a failed run");
    }
}
