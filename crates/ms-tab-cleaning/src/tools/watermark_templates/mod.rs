/*
File: crates/ms-tab-cleaning/src/tools/watermark_templates/mod.rs

Purpose:
The «Водяные знаки» cleaning tool: the user's library of watermark templates
(`ms_watermark::TemplateStore` under `ms_config::watermark_templates_dir()`), shown in the
«Библиотека знаков» dock panel while the tool is active, the template session that builds
a new template from 2-4 copies picked on the canvas or extends a stored one from this chapter,
and «Найти в главе»: the detection of a stored template on every page of the chapter, whose
records go to the tab's `WatermarkDetections` and are marked on the pages and the scrollbar, and
«Удалить знаки»: the removal of the found copies as in-memory layers (`removal/`) applied to the
clean layer on «Применить в клин».

Main responsibilities:
- `WatermarkTemplatesTool`: the `CleaningTool` — asks for the library panel while active,
  lists the store on activation, diverts the canvas selection while picking, feeds finished
  drags to the pick intake, runs the session's commands (build, extend, save, discard) and the
  detection's (start, cancel, clear), polls every worker in `draw_overlay_ui`, paints the
  session's marks and the stored detections on the pages and the scrollbar, turns failures
  into user text plus a log line; routes the removal layers' editing (click-select, brush
  strokes and cursor, local undo / redo, their contexts) to `removal/`.

Submodules:
- `store_jobs`: the one-slot store job runner (list, rename, delete, create, save).
- `previews`: template preview textures named by content.
- `panel`: the template list (rename, delete, «Дополнить из этой главы»).
- `session`: the session state machine and its pure rules (chapter key, «Построить» rule).
- `pick_intake`: the pick worker (decode, map, validate, classify, thumbnail).
- `job_worker`: the one worker lifecycle (thread, cancel, progress, join on drop) of the jobs.
- `build_job`: the build / extension worker (picks, search, growth, previews).
- `page_source`: a page as the canvas shows it for the workers (source + clean snapshot,
  composite).
- `detect_job`: the «Найти в главе» worker (load, prepare, per-page detection on the composite,
  seam duplicates).
- `detection`: the detection state, its commands, result rows, texts and canvas marks.
- `result_view`: the session section of the panel and every session text.
- `marks`: the canvas marks.
- `removal`: removal layers — the job, display, apply and the «Выбранный инструмент» section.

Notes:
- The store root is resolved lazily at the first `draw_overlay_ui`; tests build the tool with
  `with_store_root` (a temp dir), and a test process without one (the crate's test-process
  latch, `user_data_suppressed_by_tests`) gets a path under the system temp dir, so no test
  ever reads or sweeps the user's `data_dir()`.
- The library is app-wide (not per chapter), so it is listed in every session kind; building
  and extending need `SessionCapabilities::watermark_templates` (an image set has no lasting
  chapter identity) and are disabled with the reason otherwise.
- The canvas selection is diverted (`RegionEditToolBase::set_selection_diverted`) exactly while
  the tool is active, the session capability holds and the session is picking below
  `PICKS_MAX`; the flag is re-synced every frame (base contract). The tool publishes the region
  base's contexts only then, so no drag ever reaches the base's region loader.
- The only clean-overlay writes are «Применить в клин» of the removal layers (`removal/`, one
  canvas call per page). Detection and removal READ the canvas's `CleanOverlaysModel` (through
  `page_source`, one `Arc` clone per page on the worker) so they see what the canvas shows.
  Nothing is stored before «Сохранить»; detection results and removal layers live only in memory
  (the tab's `WatermarkDetections` / `WatermarkRemovals`).
- A detection, a removal run and a build / extension never run together: each is disabled with
  the reason while another runs (two page-decoding workers would double the memory). A template
  with removal layers cannot be searched again or have its result cleared (D3).
*/

mod build_job;
mod detect_job;
mod detection;
mod job_worker;
mod marks;
mod page_source;
mod panel;
mod pick_intake;
mod previews;
mod removal;
mod result_view;
mod session;
mod store_jobs;

use std::borrow::Cow;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use eframe::egui;
use ms_canvas::CanvasView;
use ms_input::{ActionId, ContextId, InputFrame};
use ms_log::runtime_log;
use ms_models::SessionCapabilities;
use ms_project::ProjectData;
use ms_watermark::StoreError;
use ms_watermark::constants::PICKS_MAX;

use super::base::{CleaningTool, DivertedSelection, RegionEditToolBase, StrokePoint};
use super::region_edit_v2::engine_settings_file::user_data_suppressed_by_tests;
use super::base::ToolScrollMark;
use crate::input::CleaningLabels;
use crate::watermark_detections::{self as detections, SharedWatermarkDetections};
use crate::watermark_removals::SharedWatermarkRemovals;
use detect_job::{DetectEnd, DetectInput, DetectJob};
use detection::{DetectCommand, DetectRun, DetectionState, FoundMarks};
use build_job::{BuildJob, JobEnd, JobInput, JobLost, JobOutput, PageSpec, Phase, PickSpec};
use marks::PageMark;
use page_source::ChapterPages;
use panel::PanelState;
use pick_intake::{IntakeAnswer, IntakeRequest, PickIntake};
use previews::PreviewTextures;
use session::{Picking, PickSlot, ResultPreviews, ResultState, Running, SaveTarget, Session, SessionCommand, chapter_key};
use store_jobs::{LOG_TAG, StoreJobKind, StoreJobOutcome, StoreJobRunner, StoreJobStartError, StoreRequest};

/// Repaint interval while a worker runs, so its answer is applied without waiting for input.
const BUSY_REPAINT: Duration = Duration::from_millis(100);

/// Window id of the region base (it never opens a window: the tool only diverts selections).
const REGION_BASE_ID: &str = "cleaning.tools.watermark_templates.region";

/// The chapter facts a session command needs, snapshotted from `ProjectData` on the GUI thread.
pub(super) struct ChapterView {
    /// `session::chapter_key`.
    key: String,
    /// Every page of the chapter, in order.
    pages: Vec<PageSpec>,
}

impl ChapterView {
    /// The snapshot of `project`.
    fn of(project: &ProjectData) -> Self {
        Self { key: chapter_key(project), pages: project.pages.iter().map(|page| PageSpec { page_idx: page.idx, path: page.path.clone() }).collect() }
    }

    /// The file of page `page_idx`.
    fn page_path(&self, page_idx: usize) -> Option<&PathBuf> {
        self.pages.iter().find(|page| page.page_idx == page_idx).map(|page| &page.path)
    }
}

/// The «Водяные знаки» tool. See the file header.
pub struct WatermarkTemplatesTool {
    /// Store root set by tests; `None` resolves the real root at the first job.
    store_root_override: Option<PathBuf>,
    /// The job runner, created at the first `draw_overlay_ui`.
    jobs: Option<StoreJobRunner>,
    /// Whether the tool is the active one (the panel is wanted exactly then).
    active: bool,
    /// A listing is owed (activation): started once the runner is idle.
    list_wanted: bool,
    panel: PanelState,
    previews: PreviewTextures,
    /// The selection drag (rubber band, size checks) and its diversion to this tool.
    region: RegionEditToolBase,
    /// Whether this session may build and extend templates (pushed every frame; `false` until
    /// the first push).
    templates_allowed: bool,
    /// Whether the selection is diverted now (mirrors the base flag; set by `sync_diversion`).
    diverting: bool,
    session: Session,
    /// Epoch of the current pick session; intake answers of another epoch are dropped.
    session_epoch: u64,
    /// The chapter key of the current pick session (thumbnail texture names).
    session_chapter: String,
    /// The pick intake worker, started at the first drag.
    intake: Option<PickIntake>,
    /// The «Найти в главе» run in flight or its failure.
    detection: DetectionState,
    /// The tab's detection records (written here when a run finishes, read for the marks).
    detections: SharedWatermarkDetections,
    /// The records as ready marks, rebuilt in `draw_overlay_ui` when the store changed.
    found_marks: FoundMarks,
    /// «Удалить знаки», the removal layers and «Применить в клин».
    removal: removal::RemovalController,
}

impl WatermarkTemplatesTool {
    /// The tool, writing its detection results into the tab's `detections` and its removal layers
    /// into the tab's `removals`.
    pub(crate) fn new(detections: SharedWatermarkDetections, removals: SharedWatermarkRemovals) -> Self {
        Self {
            store_root_override: None,
            jobs: None,
            active: false,
            list_wanted: false,
            panel: PanelState::default(),
            previews: PreviewTextures::default(),
            region: RegionEditToolBase::new(REGION_BASE_ID, None),
            templates_allowed: false,
            diverting: false,
            session: Session::Idle,
            session_epoch: 0,
            session_chapter: String::new(),
            intake: None,
            detection: DetectionState::Idle,
            detections,
            found_marks: FoundMarks::default(),
            removal: removal::RemovalController::new(removals),
        }
    }

    /// A tool over the store at `root` instead of the user's data directory.
    #[cfg(test)]
    fn with_store_root(root: PathBuf) -> Self {
        Self { store_root_override: Some(root), ..Self::new(detections::WatermarkDetections::shared(), crate::watermark_removals::WatermarkRemovals::shared()) }
    }

    /// The store root: the test override, else the program's template directory. In a test
    /// process (`user_data_suppressed_by_tests`: this crate's tests or any crate's that armed
    /// the latch) without an override it is a path under the system temp dir that no test
    /// creates, so it lists empty and the list's sweep never touches the user's `data_dir()`.
    fn store_root(&self) -> PathBuf {
        if let Some(root) = &self.store_root_override {
            return root.clone();
        }
        if user_data_suppressed_by_tests() { std::env::temp_dir().join("ms-wm-templates-test-unset-root") } else { ms_config::watermark_templates_dir() }
    }

    /// Whether a store job is in flight.
    fn busy(&self) -> bool {
        self.jobs.as_ref().is_some_and(StoreJobRunner::is_busy)
    }

    /// Why building and extending are unavailable now (`None` = available): an image set, or
    /// a detection or removal running (one page-decoding job at a time).
    fn build_unavailable(&self) -> Option<&'static str> {
        if !self.templates_allowed {
            Some(t!("cleaning.tools.watermark_templates.image_set_tooltip"))
        } else if self.detection.running_id().is_some() {
            Some(t!("cleaning.tools.watermark_templates.detect_running_tooltip"))
        } else if self.removal.running() {
            Some(t!("cleaning.tools.watermark_templates.removal_running_tooltip"))
        } else {
            None
        }
    }

    /// Why «Найти в главе» is unavailable now (`None` = available): a run is in flight, a
    /// removal or a build / extension runs, «Применить в клин» writes the clean the detection
    /// reads, or a store job runs or waits. Image sets may detect (nothing is written). Per
    /// template, removal layers also block it (`DetectView`).
    fn detect_unavailable(&self) -> Option<&'static str> {
        if self.detection.running_id().is_some() {
            Some(t!("cleaning.tools.watermark_templates.detect_running_tooltip"))
        } else if self.removal.running() {
            Some(t!("cleaning.tools.watermark_templates.removal_running_tooltip"))
        } else if self.removal.applying() {
            Some(t!("cleaning.tools.watermark_templates.removal_busy_tooltip"))
        } else if matches!(self.session, Session::Running(_)) {
            Some(t!("cleaning.tools.watermark_templates.detect_session_busy_tooltip"))
        } else if self.busy() || self.panel.pending.is_some() {
            // A rename, delete or save of the template in flight would race the run's load.
            Some(t!("cleaning.tools.watermark_templates.busy_tooltip"))
        } else {
            None
        }
    }

    /// Why «Удалить знаки» is unavailable now (`None` = available): nothing left to remove, or a
    /// detection or a build / extension runs, or an apply is in progress.
    fn removal_unavailable(&self) -> Option<&'static str> {
        if self.found_marks.copies() == 0 {
            Some(t!("cleaning.tools.watermark_templates.removal_nothing_tooltip"))
        } else if self.detection.running_id().is_some() {
            Some(t!("cleaning.tools.watermark_templates.detect_running_tooltip"))
        } else if matches!(self.session, Session::Running(_)) {
            Some(t!("cleaning.tools.watermark_templates.detect_session_busy_tooltip"))
        } else if self.removal.busy() {
            Some(t!("cleaning.tools.watermark_templates.removal_busy_tooltip"))
        } else {
            None
        }
    }

    /// Why «Применить в клин» waits for the rest of the tool: a detection runs (it reads the live
    /// clean page by page, so an apply would split its result between two cleans).
    fn apply_unavailable(&self) -> Option<&'static str> {
        self.detection.running_id().is_some().then(|| t!("cleaning.tools.watermark_templates.detect_running_tooltip"))
    }

    /// Re-derives the diversion from its reasons and keeps the base flag in step (turning it
    /// off drops an unclaimed rect, which then belongs to no reason).
    fn sync_diversion(&mut self) {
        self.diverting = self.active && self.templates_allowed && self.session.wants_diversion();
        self.region.set_selection_diverted(self.diverting);
    }

    /// Leaving the tool: no diversion, no drag, no transient panel state. The session (picks, a
    /// running job, a result) survives a tool switch.
    fn on_deactivate(&mut self) {
        self.active = false;
        self.panel.reset_transient();
        self.region.cancel_selection();
        self.sync_diversion();
    }

    /// Starts the panel's pending request, else an owed listing, when the runner is idle.
    fn start_next_job(&mut self) {
        if self.jobs.is_none() {
            self.jobs = Some(StoreJobRunner::new(self.store_root()));
        }
        let Some(jobs) = self.jobs.as_mut() else { return };
        if jobs.is_busy() {
            return;
        }
        let request = match self.panel.pending.take() {
            Some(request) => request,
            None if self.list_wanted => StoreRequest::List,
            None => return,
        };
        let kind = request_kind(&request);
        match jobs.start(request) {
            // Every job ends with a fresh listing, so a mutation also pays the owed list; an
            // owed list whose job did not start stays owed and is retried next frame.
            Ok(()) => self.list_wanted = false,
            Err(StoreJobStartError::Busy) => {
                // Checked just above on the same thread; nothing else starts jobs.
                runtime_log::log_warn(format!("{LOG_TAG} a store job was refused as busy right after an idle check"));
            }
            Err(err @ StoreJobStartError::Spawn(_)) => {
                let text = tf!("cleaning.tools.watermark_templates.job_start_error", error = err);
                if !self.fail_save(kind, text.clone()) {
                    self.panel.error = Some(text);
                }
            }
        }
    }

    /// Ends a save in flight with `text` when `kind` is a save; returns whether it was one.
    fn fail_save(&mut self, kind: StoreJobKind, text: String) -> bool {
        match kind {
            StoreJobKind::Create | StoreJobKind::Save => {
                if let Session::Result(result) = &mut self.session {
                    result.saving = false;
                    result.save_error = Some(text);
                }
                true
            }
            StoreJobKind::List | StoreJobKind::Rename | StoreJobKind::Delete => false,
        }
    }

    /// Applies a finished job's answer: rows, textures, the error line, and a save's outcome
    /// on the session.
    fn apply_outcome(&mut self, ctx: &egui::Context, outcome: StoreJobOutcome) {
        let StoreJobOutcome { kind, mutation_error, listing } = outcome;
        let mutation_text = mutation_error.as_ref().map(|err| mutation_error_text(kind, err));
        let mutation_text = match (kind, mutation_text) {
            (StoreJobKind::Create | StoreJobKind::Save, Some(text)) => {
                self.fail_save(kind, text);
                None
            }
            (StoreJobKind::Create | StoreJobKind::Save, None) => {
                // Committed: the session is over, the listing below shows the template.
                if matches!(self.session, Session::Result(_)) {
                    self.session = Session::Idle;
                }
                None
            }
            (StoreJobKind::List | StoreJobKind::Rename | StoreJobKind::Delete, text) => text,
        };
        match listing {
            Ok(rows) => {
                self.panel.rows = self.previews.rebuild(ctx, rows);
                self.panel.listed = true;
                self.panel.error = mutation_text;
            }
            Err(err) => {
                let list_text = tf!("cleaning.tools.watermark_templates.list_error", path = self.store_root().display(), error = err);
                self.panel.error = Some(match mutation_text {
                    Some(text) => format!("{text}\n{list_text}"),
                    None => list_text,
                });
            }
        }
        // A rename or delete arm that names a template no longer listed is dropped.
        let still_listed = |id: &ms_watermark::TemplateId| {
            self.panel.rows.iter().any(|row| match row {
                panel::PanelRow::Template { summary, .. } => &summary.id == id,
                panel::PanelRow::Broken { id: row_id, .. } => row_id.as_ref() == Some(id),
            })
        };
        let drop_rename = self.panel.rename.as_ref().is_some_and(|edit| !still_listed(&edit.id));
        let drop_arm = self.panel.armed_delete.as_ref().is_some_and(|id| !still_listed(id));
        if drop_rename {
            self.panel.rename = None;
        }
        if drop_arm {
            self.panel.armed_delete = None;
        }
    }

    /// Polls the store runner and applies its answer.
    fn poll_store(&mut self, ctx: &egui::Context) {
        let Some(answer) = self.jobs.as_mut().and_then(StoreJobRunner::poll) else { return };
        match answer {
            Ok(outcome) => self.apply_outcome(ctx, outcome),
            Err(lost) => {
                runtime_log::log_error(format!("{LOG_TAG} {:?} job lost; the list may be stale", lost.kind));
                let text = t!("cleaning.tools.watermark_templates.job_lost_error").to_owned();
                if !self.fail_save(lost.kind, text.clone()) {
                    self.panel.error = Some(text);
                }
            }
        }
    }

    /// Applies every intake answer that arrived.
    fn poll_intake(&mut self, ctx: &egui::Context) {
        loop {
            let Some(answer) = self.intake.as_ref().and_then(PickIntake::poll) else { return };
            match answer {
                Ok(answer) => self.apply_intake(ctx, answer),
                Err(_lost) => {
                    // The worker died (logged by its join); drop it and every pick in flight.
                    self.intake = None;
                    if let Session::Picking(picking) = &mut self.session {
                        picking.pending_intakes = 0;
                        picking.notice = Some(t!("cleaning.tools.watermark_templates.job_lost_error").to_owned());
                    }
                    runtime_log::log_error(format!("{LOG_TAG} pick intake worker lost; its picks in flight are dropped"));
                    return;
                }
            }
        }
    }

    /// One intake answer: a pick slot (thumbnail uploaded) or the refusal as the notice.
    fn apply_intake(&mut self, ctx: &egui::Context, answer: IntakeAnswer) {
        let current = matches!(self.session, Session::Picking(_)) && answer.epoch == self.session_epoch;
        if !current {
            runtime_log::log_info(format!("{LOG_TAG} pick on page {} answered for an ended pick session; dropped", answer.page_idx));
            return;
        }
        let Session::Picking(picking) = &mut self.session else { return };
        picking.pending_intakes = picking.pending_intakes.saturating_sub(1);
        match answer.result {
            Ok(pick) if picking.picks.len() < PICKS_MAX => {
                let rect = pick.rect;
                let name = format!("wm_pick_thumb:{}:{}:{}:{}:{}:{}", self.session_chapter, pick.page_idx, rect.x, rect.y, rect.w, rect.h);
                let thumb = ctx.load_texture(name, pick.thumb, egui::TextureOptions::LINEAR);
                picking.picks.push(PickSlot { page_idx: pick.page_idx, rect, page_size: pick.page_size, class: pick.class, thumb: Some(thumb) });
                picking.notice = None;
            }
            Ok(pick) => {
                // `accepts_more` counted this intake, so a full list here means a pick was
                // added another way; the drag is dropped, not squeezed in.
                runtime_log::log_warn(format!("{LOG_TAG} pick on page {} dropped: the session already holds {PICKS_MAX} picks", pick.page_idx));
            }
            Err(err) => picking.notice = Some(result_view::intake_error_text(&err)),
        }
    }

    /// Sends a finished diverted drag to the intake worker.
    fn submit_selection(&mut self, selection: DivertedSelection, project: &ProjectData) {
        let Session::Picking(picking) = &mut self.session else {
            runtime_log::log_info(format!("{LOG_TAG} diverted selection on page {} dropped: no pick session", selection.page_idx));
            return;
        };
        if !picking.accepts_more() {
            runtime_log::log_info(format!("{LOG_TAG} diverted selection on page {} dropped: {PICKS_MAX} picks already", selection.page_idx));
            return;
        }
        let Some(page) = project.pages.iter().find(|page| page.idx == selection.page_idx) else {
            picking.notice = Some(tf!("cleaning.tools.watermark_templates.pick_page_missing_error", page = selection.page_idx + 1));
            return;
        };
        let intake = match self.intake.take() {
            Some(intake) => intake,
            None => match PickIntake::start() {
                Ok(intake) => intake,
                Err(err) => {
                    runtime_log::log_error(format!("{LOG_TAG} cannot start the pick intake worker: {err}"));
                    picking.notice = Some(tf!("cleaning.tools.watermark_templates.job_start_error", error = err));
                    return;
                }
            },
        };
        match intake.submit(IntakeRequest { epoch: self.session_epoch, path: page.path.clone(), selection }) {
            Ok(()) => {
                picking.pending_intakes += 1;
                self.intake = Some(intake);
            }
            Err(_lost) => {
                runtime_log::log_error(format!("{LOG_TAG} pick intake worker gone; selection on page {} dropped", selection.page_idx));
                picking.notice = Some(t!("cleaning.tools.watermark_templates.job_lost_error").to_owned());
            }
        }
    }

    /// Polls the running job: progress, and its end.
    fn poll_run(&mut self, ctx: &egui::Context) {
        let end = match &mut self.session {
            Session::Running(running) => {
                let poll = running.job.poll();
                if let Some(phase) = poll.phase {
                    running.phase = phase;
                }
                poll.end
            }
            Session::Idle | Session::Picking(_) | Session::Result(_) | Session::Failed { .. } => None,
        };
        if let Some(end) = end
            && let Session::Running(running) = std::mem::take(&mut self.session)
        {
            self.finish_run(ctx, *running, end);
        }
    }

    /// The session after a job ended.
    fn finish_run(&mut self, ctx: &egui::Context, running: Running, end: Result<JobEnd, JobLost>) {
        let Running { target, resume, job, .. } = running;
        drop(job);
        self.session = match end {
            Ok(JobEnd::Done(output)) => Session::Result(Box::new(result_state(ctx, target, *output))),
            Ok(JobEnd::Cancelled) => resume.map_or(Session::Idle, Session::Picking),
            Ok(JobEnd::Failed(failure)) => Session::Failed { error: result_view::failure_text(&failure), resume },
            Err(JobLost) => Session::Failed { error: t!("cleaning.tools.watermark_templates.job_lost_error").to_owned(), resume },
        };
    }

    /// Runs one panel command. `chapter` snapshots the project when the command needs it.
    fn handle_command(&mut self, command: SessionCommand, chapter: impl FnOnce() -> ChapterView) {
        match command {
            SessionCommand::NewTemplate => {
                if self.session.is_idle() && self.build_unavailable().is_none() {
                    self.session_epoch += 1;
                    self.session_chapter = chapter().key;
                    self.session = Session::Picking(Picking::default());
                }
            }
            SessionCommand::Extend(target) => {
                if self.session.is_idle() && self.build_unavailable().is_none() {
                    let chapter = chapter();
                    let input = JobInput::Extend { chapter: chapter.key, store_root: self.store_root(), id: target.id.clone(), pages: chapter.pages };
                    self.start_run(SaveTarget::Existing(target), input, None);
                }
            }
            SessionCommand::RemovePick(index) => {
                if let Session::Picking(picking) = &mut self.session
                    && index < picking.picks.len()
                {
                    picking.picks.remove(index);
                    picking.notice = None;
                }
            }
            SessionCommand::Build => self.start_build(chapter),
            SessionCommand::CancelRun => {
                if let Session::Running(running) = &self.session {
                    running.job.cancel();
                }
            }
            SessionCommand::BackToPicks => {
                if let Session::Failed { resume, .. } = &mut self.session
                    && let Some(picking) = resume.take()
                {
                    self.session = Session::Picking(picking);
                }
            }
            SessionCommand::Save => self.request_save(),
            SessionCommand::Discard => match &self.session {
                Session::Result(result) if result.saving => {}
                Session::Running(_) => {}
                Session::Idle | Session::Picking(_) | Session::Result(_) | Session::Failed { .. } => {
                    // A new epoch drops the answers of intakes still in flight.
                    self.session_epoch += 1;
                    self.session = Session::Idle;
                }
            },
        }
    }

    /// «Построить»: snapshots the picks and the chapter and starts the build.
    fn start_build(&mut self, chapter: impl FnOnce() -> ChapterView) {
        let unavailable = self.build_unavailable().is_some();
        let Session::Picking(picking) = &mut self.session else { return };
        if unavailable || picking.build_block().is_some() {
            return;
        }
        let chapter = chapter();
        let mut picks = Vec::with_capacity(picking.picks.len());
        for pick in &picking.picks {
            let Some(path) = chapter.page_path(pick.page_idx) else {
                picking.notice = Some(tf!("cleaning.tools.watermark_templates.pick_page_missing_error", page = pick.page_idx + 1));
                return;
            };
            picks.push(PickSpec { page_idx: pick.page_idx, path: path.clone(), rect: pick.rect, page_size: pick.page_size });
        }
        let Session::Picking(picking) = std::mem::take(&mut self.session) else { return };
        self.start_run(SaveTarget::New, JobInput::Build { chapter: chapter.key, picks, pages: chapter.pages }, Some(picking));
    }

    /// Starts a job; a refused thread is a failure that keeps the picks.
    fn start_run(&mut self, target: SaveTarget, input: JobInput, resume: Option<Picking>) {
        self.session = match BuildJob::start(input) {
            Ok(job) => Session::Running(Box::new(Running { target, phase: Phase::Starting, job, resume })),
            Err(err) => {
                runtime_log::log_error(format!("{LOG_TAG} cannot start the template build worker: {err}"));
                Session::Failed { error: tf!("cleaning.tools.watermark_templates.job_start_error", error = err), resume }
            }
        };
    }

    /// «Сохранить»: queues the create or save of the result (one store slot).
    fn request_save(&mut self) {
        let store_busy = self.busy() || self.panel.pending.is_some();
        let Session::Result(result) = &mut self.session else { return };
        if result_view::save_block(&result.target, &result.name, &result.report, store_busy || result.saving).is_some() {
            return;
        }
        // A shared handle: the worker reads the same library, nothing is copied here.
        let library = Arc::clone(&result.library);
        self.panel.pending = Some(match &result.target {
            SaveTarget::New => StoreRequest::Create { name: result.name.trim().to_owned(), library },
            SaveTarget::Existing(target) => StoreRequest::Save { id: target.id.clone(), expected_revision: target.revision, library },
        });
        result.saving = true;
        result.save_error = None;
    }

    /// Runs one detection command. `chapter` snapshots the chapter key (`session::chapter_key`)
    /// and its pages with the canvas's clean model when the command needs them.
    fn handle_detect_command(&mut self, command: DetectCommand, chapter: impl FnOnce() -> (String, ChapterPages)) {
        match command {
            DetectCommand::Start { id, name } => {
                if self.detect_unavailable().is_some() || self.removal.template_locked(&id) {
                    return;
                }
                let (key, pages) = chapter();
                let input = DetectInput { chapter: key, store_root: self.store_root(), id: id.clone(), pages };
                self.detection = match DetectJob::start(input) {
                    Ok(job) => DetectionState::Running(Box::new(DetectRun { id, name, phase: detect_job::DetectPhase::Starting, job })),
                    Err(err) => {
                        runtime_log::log_error(format!("{LOG_TAG} cannot start the detection worker: {err}"));
                        DetectionState::Failed { error: tf!("cleaning.tools.watermark_templates.job_start_error", error = err) }
                    }
                };
            }
            DetectCommand::Cancel => {
                if let DetectionState::Running(run) = &self.detection {
                    run.job.cancel();
                }
            }
            DetectCommand::Clear(id) => {
                // Refused while the template has removal layers (they address its copies) or a
                // removal works from the records.
                if !self.removal.busy() && !self.removal.template_locked(&id) {
                    detections::lock(&self.detections).remove(&id);
                }
            }
            DetectCommand::Dismiss => {
                if matches!(self.detection, DetectionState::Failed { .. }) {
                    self.detection = DetectionState::Idle;
                }
            }
        }
    }

    /// Polls the running detection: progress, and its end (a finished run replaces the
    /// template's stored one).
    fn poll_detection(&mut self) {
        let DetectionState::Running(run) = &mut self.detection else { return };
        let poll = run.job.poll();
        if let Some(phase) = poll.phase {
            run.phase = phase;
        }
        let Some(end) = poll.end else { return };
        let name = std::mem::take(&mut run.name);
        self.detection = match end {
            Ok(DetectEnd::Done(found)) => {
                detections::lock(&self.detections).replace(*found);
                DetectionState::Idle
            }
            Ok(DetectEnd::Cancelled) => DetectionState::Idle,
            Ok(DetectEnd::Failed(failure)) => DetectionState::Failed { error: detection::failure_text(&name, &failure) },
            Err(JobLost) => DetectionState::Failed { error: t!("cleaning.tools.watermark_templates.job_lost_error").to_owned() },
        };
    }

    /// Whether any worker of the tool is in flight.
    fn any_work(&self) -> bool {
        let intakes = matches!(&self.session, Session::Picking(picking) if picking.pending_intakes > 0);
        self.busy() || intakes || matches!(self.session, Session::Running(_)) || self.detection.running_id().is_some() || self.removal.busy()
    }
}

/// The kind of a request (for a start failure).
fn request_kind(request: &StoreRequest) -> StoreJobKind {
    match request {
        StoreRequest::List => StoreJobKind::List,
        StoreRequest::Rename { .. } => StoreJobKind::Rename,
        StoreRequest::Delete { .. } => StoreJobKind::Delete,
        StoreRequest::Create { .. } => StoreJobKind::Create,
        StoreRequest::Save { .. } => StoreJobKind::Save,
    }
}

/// The result state of a finished job: previews uploaded (named by content), the extension's
/// save target bound to the revision it was LOADED at.
fn result_state(ctx: &egui::Context, target: SaveTarget, output: JobOutput) -> ResultState {
    let JobOutput { library, loaded_revision, report, previews, marks } = output;
    let target = match (target, loaded_revision) {
        (SaveTarget::Existing(mut target), Some(revision)) => {
            target.revision = revision;
            SaveTarget::Existing(target)
        }
        (target, _) => target,
    };
    let upload = |kind: &str, image: egui::ColorImage| {
        (image.size[0] > 0 && image.size[1] > 0).then(|| {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            image.size.hash(&mut hasher);
            image.pixels.hash(&mut hasher);
            ctx.load_texture(format!("wm_result_preview:{kind}:{:016x}", hasher.finish()), image, egui::TextureOptions::LINEAR)
        })
    };
    let previews = ResultPreviews { mark: upload("mark", previews.mark), alpha: upload("alpha", previews.alpha) };
    ResultState { target, library, report, previews, marks, name: String::new(), saving: false, save_error: None }
}

/// The user text of a failed store mutation: what failed and what to check.
fn mutation_error_text(kind: StoreJobKind, err: &StoreError) -> String {
    if matches!(kind, StoreJobKind::Create | StoreJobKind::Save) {
        return save_error_text(err);
    }
    match err {
        StoreError::InvalidName => t!("cleaning.tools.watermark_templates.invalid_name_error").to_owned(),
        StoreError::RevisionConflict { .. } => t!("cleaning.tools.watermark_templates.conflict_error").to_owned(),
        StoreError::NotFound { .. } => t!("cleaning.tools.watermark_templates.not_found_error").to_owned(),
        StoreError::Io { .. }
        | StoreError::Write { .. }
        | StoreError::Corrupt { .. }
        | StoreError::UnsupportedFormat { .. }
        | StoreError::Png { .. }
        | StoreError::MissingRefWindow { .. }
        | StoreError::Library(_)
        | StoreError::Template(_) => match kind {
            StoreJobKind::Delete => tf!("cleaning.tools.watermark_templates.delete_error", error = err),
            StoreJobKind::Rename | StoreJobKind::List | StoreJobKind::Create | StoreJobKind::Save => tf!("cleaning.tools.watermark_templates.rename_error", error = err),
        },
    }
}

/// The user text of a failed save of a result.
fn save_error_text(err: &StoreError) -> String {
    match err {
        StoreError::InvalidName => t!("cleaning.tools.watermark_templates.invalid_name_error").to_owned(),
        StoreError::RevisionConflict { .. } => tf!("cleaning.tools.watermark_templates.save_conflict_retry_error", discard_button = t!("cleaning.tools.watermark_templates.discard_button"), button = t!("cleaning.tools.watermark_templates.extend_button")),
        StoreError::NotFound { .. } => t!("cleaning.tools.watermark_templates.save_not_found_error").to_owned(),
        // A library loaded from the store saved through `create` is a caller bug (the tool
        // saves an extension with `save_library`); the store refused it and logged nothing,
        // so the job's warn line carries the details.
        StoreError::Io { .. }
        | StoreError::Write { .. }
        | StoreError::Corrupt { .. }
        | StoreError::UnsupportedFormat { .. }
        | StoreError::Png { .. }
        | StoreError::MissingRefWindow { .. }
        | StoreError::Library(_)
        | StoreError::Template(_) => tf!("cleaning.tools.watermark_templates.save_error", error = err),
    }
}

impl CleaningTool for WatermarkTemplatesTool {
    fn title(&self) -> &'static str {
        t!("cleaning.tools.watermark_templates.title")
    }

    fn activate(&mut self, _canvas: &mut CanvasView) {
        self.active = true;
        self.list_wanted = true;
        self.sync_diversion();
    }

    fn deactivate(&mut self, _canvas: &mut CanvasView) {
        self.on_deactivate();
    }

    fn draw_ui(&mut self, ui: &mut egui::Ui) {
        ui.label(tf!("cleaning.tools.watermark_templates.library_hint_label", panel = t!("cleaning.tab.watermark_library_tab")));
        if self.diverting {
            self.region.draw_ui_hint(ui);
        }
        ui.separator();
        let start_block = self.removal_unavailable();
        self.removal.draw_panel(ui, self.found_marks.runs() > 0, self.found_marks.copies(), start_block, self.apply_unavailable());
    }

    /// The region base's contexts while picking (the drag selects), else the removal layers'
    /// editing state (select or brush; none without layers), plus the local history's contexts.
    fn input_contexts(&self) -> Vec<ContextId> {
        let mut contexts = if self.diverting { self.region.input_contexts() } else { self.removal.owner_contexts() };
        contexts.extend(self.removal.history_contexts());
        contexts
    }

    /// Idle, the tool only lists templates; it selects on the canvas only during a pick session.
    #[cfg(test)]
    fn takes_canvas_gesture_when_idle(&self) -> bool {
        false
    }

    /// Esc drops only the drag in flight (and an unclaimed rect); «Отменить» ends the session.
    /// The removal layers take the brush size actions and their local undo / redo.
    fn apply_input(&mut self, input: &InputFrame) -> bool {
        let removal = self.removal.apply_input(input);
        if self.diverting && RegionEditToolBase::cancel_fired(input) {
            self.region.cancel_selection();
            return true;
        }
        removal
    }

    fn set_input_labels(&mut self, labels: &Arc<CleaningLabels>) {
        self.region.set_input_labels(labels);
        self.removal.set_labels(labels);
    }

    /// `WM_SELECT_COPY`: select the removed copy under the press.
    fn on_page_press(&mut self, canvas: &mut CanvasView, _project: &ProjectData, action: ActionId, point: StrokePoint) -> bool {
        action == crate::input::WM_SELECT_COPY && self.removal.select_at(canvas, point)
    }

    /// While picking the drag selects; otherwise it is a removal-brush stroke (brush on).
    fn stroke_begin(&mut self, canvas: &mut CanvasView, point: StrokePoint) {
        if self.diverting {
            self.region.begin_selection(canvas, point);
        } else {
            self.removal.stroke_begin(canvas, point);
        }
    }

    fn stroke_update(&mut self, canvas: &mut CanvasView, _from: StrokePoint, to: StrokePoint) {
        if self.removal.stroking() {
            self.removal.stroke_update(canvas, to);
        } else {
            self.region.update_selection(canvas, to);
        }
    }

    fn stroke_end(&mut self, canvas: &mut CanvasView) {
        if self.removal.stroking() {
            self.removal.stroke_end();
        } else {
            self.region.end_selection(canvas);
        }
    }

    /// A cancelled claim (a second finger, focus loss) drops only the drag in flight, or
    /// restores the masks a removal-brush stroke changed.
    fn stroke_cancel(&mut self, _canvas: &mut CanvasView) {
        if self.removal.stroking() {
            self.removal.stroke_cancel();
        } else {
            self.region.abort_selection_drag();
        }
    }

    /// The removal layers of the page first (images, then corner brackets), then the stored
    /// detections without a layer (boxes, then their confidence labels), then the session's marks.
    fn draw_page_marks(&mut self, ui: &mut egui::Ui, page_idx: usize, image_rect: egui::Rect) {
        self.removal.paint_page(ui.painter(), page_idx, image_rect);
        marks::paint_page_marks(ui.painter(), self.found_marks.page(page_idx), page_idx, image_rect);
        marks::paint_confidence_labels(ui.painter(), self.found_marks.labels(page_idx), image_rect);
        let marks: Cow<'_, [PageMark]> = self.session.marks();
        marks::paint_page_marks(ui.painter(), &marks, page_idx, image_rect);
    }

    /// One stripe per removal layer (its class colour) and per stored detection without a layer
    /// (from the mark snapshots; no lock).
    fn scrollbar_marks(&self) -> Vec<ToolScrollMark> {
        self.removal.scroll_marks().iter().chain(self.found_marks.scroll()).copied().collect()
    }

    fn set_session_capabilities(&mut self, caps: SessionCapabilities) {
        self.templates_allowed = caps.watermark_templates;
        self.sync_diversion();
    }

    fn wants_library_panel(&self) -> bool {
        self.active
    }

    fn draw_library_panel(&mut self, ui: &mut egui::Ui) {
        let busy = self.busy();
        let build_unavailable = self.build_unavailable();
        let hint = self.region.selection_hint();
        result_view::draw_session(
            ui,
            &mut self.session,
            result_view::SessionView { build_unavailable, store_busy: busy || self.panel.pending.is_some(), selection_hint: &hint, command: &mut self.panel.session_command },
        );
        ui.separator();
        detection::draw_status(ui, &self.detection, &mut self.panel.detect_command);
        let extend_unavailable = build_unavailable.or_else(|| (!self.session.is_idle()).then(|| t!("cleaning.tools.watermark_templates.session_busy_tooltip")));
        // A snapshot: the lock is not held while the list draws.
        let runs = detection::run_views(detections::lock(&self.detections).runs());
        let clear_unavailable = self.removal.busy().then(|| t!("cleaning.tools.watermark_templates.removal_busy_tooltip"));
        let detect = panel::DetectView { unavailable: self.detect_unavailable(), running: self.detection.running_id(), runs: &runs, removal_locked: self.removal.marks().templates(), clear_unavailable };
        panel::draw_panel(ui, &mut self.panel, busy, extend_unavailable, self.session.extension_target(), &detect);
    }

    fn draw_overlay_ui(&mut self, ctx: &egui::Context, canvas: &mut CanvasView, project: &ProjectData, _input: &InputFrame) {
        self.poll_store(ctx);
        self.poll_intake(ctx);
        self.poll_run(ctx);
        self.poll_detection();
        self.removal.poll();
        // Taken before the diversion is re-synced: turning it off would drop the rect.
        if let Some(selection) = self.region.take_diverted_selection() {
            self.submit_selection(selection, project);
        }
        if let Some(reason) = self.region.take_selection_refusal()
            && let Session::Picking(picking) = &mut self.session
        {
            picking.notice = Some(reason);
        }
        if let Some(command) = self.panel.session_command.take() {
            self.handle_command(command, || ChapterView::of(project));
        }
        if let Some(command) = self.panel.detect_command.take() {
            self.handle_detect_command(command, || (chapter_key(project), ChapterPages::of(project, canvas.clean_overlays_model_handle())));
        }
        self.sync_diversion();
        self.start_next_job();
        let start_block = self.removal_unavailable();
        let removal_repaint = self.removal.update(ctx, canvas, project, &self.detections, start_block, self.apply_unavailable());
        // The marks hooks ran earlier this frame (inside the canvas draw): a rebuilt snapshot
        // shows next frame.
        let found_rebuilt = self.found_marks.refresh(&self.detections, self.removal.marks().keys(), self.removal.marks().revision());
        if removal_repaint || found_rebuilt {
            ctx.request_repaint();
        }
        if self.any_work() {
            ctx.request_repaint_after(BUSY_REPAINT);
        }
    }

    fn draw_cursor(&mut self, ui: &mut egui::Ui, canvas: &CanvasView, pointer_scene_pos: Option<egui::Pos2>) {
        if self.diverting {
            self.region.draw_cursor_tinted(ui, canvas, pointer_scene_pos, ms_theme::canvas::SELECTION);
        } else {
            self.removal.draw_cursor(ui, canvas, pointer_scene_pos);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    use ms_canvas::OverlayRectPx;
    use ms_watermark::{PickBackground, PxRect, TemplateStore};
    use build_job::BuildReport;
    use session::ExtendTarget;
    use store_jobs::tests::{ScratchRoot, test_library};

    /// Drives the tool's store and session loop (as `draw_overlay_ui` does, without a canvas
    /// or a project) until no worker runs.
    fn run_until_idle(tool: &mut WatermarkTemplatesTool, ctx: &egui::Context) {
        let deadline = Instant::now() + Duration::from_secs(120);
        tool.start_next_job();
        while tool.any_work() {
            assert!(Instant::now() < deadline, "the tool's work did not finish in time");
            std::thread::sleep(Duration::from_millis(5));
            tool.poll_store(ctx);
            tool.poll_intake(ctx);
            tool.poll_run(ctx);
            tool.poll_detection();
            tool.start_next_job();
        }
    }

    fn slot(class: PickBackground) -> PickSlot {
        PickSlot { page_idx: 0, rect: PxRect { x: 0, y: 0, w: 60, h: 60 }, page_size: [100, 100], class, thumb: None }
    }

    fn no_chapter() -> ChapterView {
        ChapterView { key: "title/chapter".to_owned(), pages: Vec::new() }
    }

    /// The detection's chapter snapshot of a chapter without pages or clean model.
    fn no_pages() -> (String, ChapterPages) {
        ("title/chapter".to_owned(), ChapterPages::new(Vec::new(), None))
    }

    #[test]
    fn activation_lists_and_a_panel_delete_runs_and_relists() {
        let root = ScratchRoot::new("tool");
        let created = TemplateStore::new(root.0.clone()).create("mark", &test_library()).expect("stored");
        let ctx = egui::Context::default();
        let mut tool = WatermarkTemplatesTool::with_store_root(root.0.clone());
        assert!(!tool.wants_library_panel());
        tool.active = true;
        tool.list_wanted = true;
        assert!(tool.wants_library_panel());

        run_until_idle(&mut tool, &ctx);
        assert!(tool.panel.listed);
        assert_eq!(tool.panel.rows.len(), 1);
        assert!(matches!(&tool.panel.rows[0], panel::PanelRow::Template { texture: Some(_), .. }), "the preview is uploaded");
        assert!(tool.panel.error.is_none());

        tool.panel.armed_delete = Some(created.id.clone());
        tool.panel.pending = Some(StoreRequest::Delete { id: created.id.clone() });
        run_until_idle(&mut tool, &ctx);
        assert!(tool.panel.rows.is_empty());
        assert!(tool.panel.armed_delete.is_none(), "an arm on a vanished template is dropped");
        assert!(tool.panel.error.is_none());
    }

    #[test]
    fn a_rejected_rename_is_shown_and_the_list_kept() {
        let _guard = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = ScratchRoot::new("tool-rename");
        let created = TemplateStore::new(root.0.clone()).create("mark", &test_library()).expect("stored");
        let ctx = egui::Context::default();
        let mut tool = WatermarkTemplatesTool::with_store_root(root.0.clone());
        tool.panel.pending = Some(StoreRequest::Rename { id: created.id.clone(), expected_revision: created.revision + 5, name: "other".to_owned() });
        run_until_idle(&mut tool, &ctx);
        assert_eq!(tool.panel.error.as_deref(), Some(t!("cleaning.tools.watermark_templates.conflict_error")));
        assert_eq!(tool.panel.rows.len(), 1, "the listing still arrives");
    }

    #[test]
    fn a_test_build_never_resolves_the_user_data_dir() {
        let tool = WatermarkTemplatesTool::new(detections::WatermarkDetections::shared(), crate::watermark_removals::WatermarkRemovals::shared());
        assert!(tool.store_root().starts_with(std::env::temp_dir()));
    }

    #[test]
    fn the_selection_is_diverted_only_while_picking_below_the_maximum() {
        let mut tool = WatermarkTemplatesTool { active: true, templates_allowed: true, ..WatermarkTemplatesTool::new(detections::WatermarkDetections::shared(), crate::watermark_removals::WatermarkRemovals::shared()) };
        tool.sync_diversion();
        assert!(!tool.diverting, "idle: no diversion");
        assert!(tool.input_contexts().is_empty(), "idle: no canvas gesture");

        tool.handle_command(SessionCommand::NewTemplate, no_chapter);
        tool.sync_diversion();
        assert!(tool.diverting);
        assert!(tool.input_contexts().contains(&crate::input::REGION_ARMED), "a plain drag picks");
        let owners = crate::input::CANVAS_OWNER_CONTEXTS;
        assert_eq!(tool.input_contexts().iter().filter(|context| owners.contains(context)).count(), 1, "exactly one canvas owner while picking");
        assert!(!tool.takes_canvas_gesture_when_idle());

        // A drag parked while diverting is the tool's (base seam, as a finished drag does it).
        tool.region.park_diverted_selection(0, OverlayRectPx { x: 0, y: 0, w: 60, h: 60 }, [100, 100]);
        assert!(tool.region.take_diverted_selection().is_some());

        if let Session::Picking(picking) = &mut tool.session {
            picking.picks = (0..PICKS_MAX).map(|i| slot(if i == 0 { PickBackground::Dark } else { PickBackground::Light })).collect();
        }
        tool.sync_diversion();
        assert!(!tool.diverting, "the maximum is reached");
        assert!(tool.input_contexts().is_empty());

        tool.handle_command(SessionCommand::RemovePick(0), no_chapter);
        tool.sync_diversion();
        assert!(tool.diverting, "below the maximum again");
        tool.region.park_diverted_selection(0, OverlayRectPx { x: 0, y: 0, w: 60, h: 60 }, [100, 100]);
        tool.on_deactivate();
        assert!(!tool.diverting, "no diversion after deactivate");
        assert!(tool.region.take_diverted_selection().is_none(), "an unclaimed rect is dropped");
        assert!(matches!(tool.session, Session::Picking(_)), "the picks survive a tool switch");

        tool.active = true;
        tool.templates_allowed = false;
        tool.sync_diversion();
        assert!(!tool.diverting, "never without the session capability");
    }

    /// With removal layers: the select state owns the canvas, picking takes it over (one owner
    /// either way, D3 keeps picking allowed).
    #[test]
    fn removal_layers_add_exactly_one_owner_state() {
        let removals = crate::watermark_removals::WatermarkRemovals::shared();
        let layer = crate::watermark_removals::tests::layer(crate::watermark_removals::tests::key(0), crate::watermark_removals::RemovalClass::Uniform, [4, 4], &[(0, PxRect { x: 0, y: 0, w: 4, h: 4 })], [1, 1, 1]);
        crate::watermark_removals::lock(&removals).append(vec![layer], Vec::new());
        let mut tool = WatermarkTemplatesTool { active: true, templates_allowed: true, ..WatermarkTemplatesTool::new(detections::WatermarkDetections::shared(), removals) };
        tool.sync_diversion();
        assert_eq!(tool.input_contexts(), [crate::input::WM_REMOVAL], "layers: click-select");
        tool.handle_command(SessionCommand::NewTemplate, no_chapter);
        tool.sync_diversion();
        let owners = crate::input::CANVAS_OWNER_CONTEXTS;
        let published: Vec<ContextId> = tool.input_contexts().into_iter().filter(|context| owners.contains(context)).collect();
        assert_eq!(published, [crate::input::REGION_SELECT], "picking with layers: the selection only");
    }

    #[test]
    fn an_image_set_session_cannot_start_a_template() {
        let mut tool = WatermarkTemplatesTool { active: true, ..WatermarkTemplatesTool::new(detections::WatermarkDetections::shared(), crate::watermark_removals::WatermarkRemovals::shared()) };
        tool.set_session_capabilities(SessionCapabilities::IMAGE_SET);
        assert!(tool.build_unavailable().is_some());
        tool.handle_command(SessionCommand::NewTemplate, no_chapter);
        assert!(tool.session.is_idle());
        tool.set_session_capabilities(SessionCapabilities::PROJECT);
        assert!(tool.build_unavailable().is_none());
    }

    #[test]
    fn discard_drops_intakes_in_flight() {
        let mut tool = WatermarkTemplatesTool { templates_allowed: true, ..WatermarkTemplatesTool::new(detections::WatermarkDetections::shared(), crate::watermark_removals::WatermarkRemovals::shared()) };
        tool.handle_command(SessionCommand::NewTemplate, no_chapter);
        let old_epoch = tool.session_epoch;
        tool.handle_command(SessionCommand::Discard, no_chapter);
        assert!(tool.session.is_idle());
        assert_ne!(tool.session_epoch, old_epoch, "answers of the old session no longer match");
    }

    /// A light pick answer of `epoch`.
    fn intake_answer(epoch: u64) -> IntakeAnswer {
        let pick = pick_intake::IntakePick {
            page_idx: 0,
            rect: PxRect { x: 0, y: 0, w: 60, h: 60 },
            page_size: [100, 100],
            class: PickBackground::Light,
            thumb: egui::ColorImage::filled([2, 2], egui::Color32::WHITE),
        };
        IntakeAnswer { epoch, page_idx: 0, result: Ok(pick) }
    }

    #[test]
    fn an_intake_answer_of_a_discarded_session_is_ignored() {
        let ctx = egui::Context::default();
        let mut tool = WatermarkTemplatesTool { templates_allowed: true, ..WatermarkTemplatesTool::new(detections::WatermarkDetections::shared(), crate::watermark_removals::WatermarkRemovals::shared()) };
        tool.handle_command(SessionCommand::NewTemplate, no_chapter);
        let old_epoch = tool.session_epoch;
        tool.handle_command(SessionCommand::Discard, no_chapter);
        tool.handle_command(SessionCommand::NewTemplate, no_chapter);
        if let Session::Picking(picking) = &mut tool.session {
            picking.pending_intakes = 1;
        }
        tool.apply_intake(&ctx, intake_answer(old_epoch));
        let Session::Picking(picking) = &tool.session else { panic!("still picking") };
        assert!(picking.picks.is_empty(), "the old session's pick is dropped");
        assert_eq!(picking.pending_intakes, 1, "the new session's intake count is untouched");
        tool.apply_intake(&ctx, intake_answer(tool.session_epoch));
        let Session::Picking(picking) = &tool.session else { panic!("still picking") };
        assert_eq!(picking.picks.len(), 1);
        assert_eq!(picking.pending_intakes, 0);
    }

    #[test]
    fn a_lost_intake_worker_drops_the_picks_in_flight_with_a_notice() {
        let ctx = egui::Context::default();
        let mut tool = WatermarkTemplatesTool { templates_allowed: true, ..WatermarkTemplatesTool::new(detections::WatermarkDetections::shared(), crate::watermark_removals::WatermarkRemovals::shared()) };
        tool.handle_command(SessionCommand::NewTemplate, no_chapter);
        if let Session::Picking(picking) = &mut tool.session {
            picking.pending_intakes = 2;
        }
        tool.intake = Some(PickIntake::dead());
        tool.poll_intake(&ctx);
        assert!(tool.intake.is_none());
        let Session::Picking(picking) = &tool.session else { panic!("still picking") };
        assert_eq!(picking.pending_intakes, 0);
        assert!(picking.notice.is_some());
    }

    #[test]
    fn a_lost_build_worker_fails_and_keeps_the_picks() {
        let ctx = egui::Context::default();
        let mut tool = WatermarkTemplatesTool::new(detections::WatermarkDetections::shared(), crate::watermark_removals::WatermarkRemovals::shared());
        let picking = Picking { picks: vec![slot(PickBackground::Light), slot(PickBackground::Dark)], ..Picking::default() };
        tool.session = Session::Running(Box::new(Running { target: SaveTarget::New, phase: Phase::Starting, job: BuildJob::lost(), resume: Some(picking) }));
        tool.poll_run(&ctx);
        let Session::Failed { resume: Some(picking), .. } = &tool.session else { panic!("a lost job is a failure with the picks kept") };
        assert_eq!(picking.picks.len(), 2);
        tool.handle_command(SessionCommand::BackToPicks, no_chapter);
        assert!(matches!(tool.session, Session::Picking(_)));
    }

    #[test]
    fn a_lost_save_job_keeps_the_result_with_an_error() {
        let root = ScratchRoot::new("tool-lost-save");
        let ctx = egui::Context::default();
        let mut tool = WatermarkTemplatesTool::with_store_root(root.0.clone());
        let id = ms_watermark::TemplateId::parse("0123456789abcdef0123456789abcdef").expect("a valid id");
        tool.session = extension_result(id, 1);
        if let Session::Result(result) = &mut tool.session {
            result.saving = true;
        }
        tool.jobs = Some(StoreJobRunner::with_lost_job(root.0.clone(), StoreJobKind::Save));
        tool.poll_store(&ctx);
        let Session::Result(result) = &tool.session else { panic!("the result is kept") };
        assert!(!result.saving);
        assert!(result.save_error.is_some());
        assert!(tool.panel.error.is_none(), "a save failure belongs to the result view");
    }

    /// A result of an extension of `id` at `revision`, holding `library` with one new copy.
    fn extension_result(id: ms_watermark::TemplateId, revision: u64) -> Session {
        Session::Result(Box::new(ResultState {
            target: SaveTarget::Existing(ExtendTarget { id, revision, name: "mark".to_owned() }),
            library: Arc::new(test_library()),
            report: BuildReport { merged: 1, ..BuildReport::default() },
            previews: ResultPreviews::default(),
            marks: Vec::new(),
            name: String::new(),
            saving: false,
            save_error: None,
        }))
    }

    #[test]
    fn an_extension_save_after_a_change_elsewhere_is_a_conflict_and_keeps_the_result() {
        let _guard = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = ScratchRoot::new("tool-extend-conflict");
        let store = TemplateStore::new(root.0.clone());
        let created = store.create("mark", &test_library()).expect("stored");
        // Changed elsewhere after the extension loaded it.
        let renamed = store.rename(&created.id, created.revision, "renamed").expect("renamed");
        let ctx = egui::Context::default();
        let mut tool = WatermarkTemplatesTool::with_store_root(root.0.clone());
        tool.session = extension_result(created.id.clone(), created.revision);
        tool.handle_command(SessionCommand::Save, no_chapter);
        assert!(matches!(&tool.session, Session::Result(result) if result.saving));
        run_until_idle(&mut tool, &ctx);
        let Session::Result(result) = &tool.session else { panic!("a refused save keeps the result") };
        assert!(!result.saving);
        let expected = tf!("cleaning.tools.watermark_templates.save_conflict_retry_error", discard_button = t!("cleaning.tools.watermark_templates.discard_button"), button = t!("cleaning.tools.watermark_templates.extend_button"));
        assert_eq!(result.save_error.as_deref(), Some(expected.as_str()));
        assert!(tool.panel.error.is_none(), "the save failure is shown in the result, not the list");

        // At the current revision the save commits and the session ends.
        tool.session = extension_result(created.id.clone(), renamed.revision);
        tool.handle_command(SessionCommand::Save, no_chapter);
        run_until_idle(&mut tool, &ctx);
        assert!(tool.session.is_idle());
        assert_eq!(store.load(&created.id).expect("loads").summary.revision, renamed.revision + 1);
    }

    #[test]
    fn a_build_from_picks_ends_in_an_unsaved_result_that_saves_as_new() {
        let root = ScratchRoot::new("tool-build-store");
        let chapter = build_job::tests::chapter("tool-build-pages");
        let ctx = egui::Context::default();
        let mut tool = WatermarkTemplatesTool::with_store_root(root.0.clone());
        tool.templates_allowed = true;
        let view = || ChapterView { key: "title/chapter".to_owned(), pages: chapter.pages.clone() };
        tool.handle_command(SessionCommand::NewTemplate, view);
        if let Session::Picking(picking) = &mut tool.session {
            let classes = [PickBackground::Light, PickBackground::Light, PickBackground::Dark];
            picking.picks = chapter.picks.iter().zip(classes).map(|(spec, class)| PickSlot { page_idx: spec.page_idx, rect: spec.rect, page_size: spec.page_size, class, thumb: None }).collect();
        }
        tool.handle_command(SessionCommand::Build, view);
        assert!(matches!(tool.session, Session::Running(_)));
        run_until_idle(&mut tool, &ctx);
        let Session::Result(result) = &mut tool.session else { panic!("the build ends in a result") };
        assert_eq!(result.report.accepted(), 2);
        assert!(result.previews.mark.is_some());
        assert!(!root.0.exists(), "nothing is written before «Сохранить»");
        result.name = " built ".to_owned();
        tool.handle_command(SessionCommand::Save, view);
        run_until_idle(&mut tool, &ctx);
        assert!(tool.session.is_idle());
        let listed = TemplateStore::new(root.0.clone()).list().expect("lists");
        let [ms_watermark::ListEntry::Ok(summary)] = listed.as_slice() else { panic!("one stored template") };
        assert_eq!(summary.name, "built");
        assert_eq!(summary.copies, 5);
    }

    /// A running detection blocks every template build and extension (and the reverse), and
    /// locks nothing else; a lost worker ends in a failure that «Закрыть» clears.
    #[test]
    fn a_detection_and_a_build_exclude_each_other() {
        let _guard = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = ms_watermark::TemplateId::parse("0123456789abcdef0123456789abcdef").expect("a valid id");
        let mut tool = WatermarkTemplatesTool { active: true, ..WatermarkTemplatesTool::new(detections::WatermarkDetections::shared(), crate::watermark_removals::WatermarkRemovals::shared()) };
        tool.set_session_capabilities(SessionCapabilities::IMAGE_SET);
        assert!(tool.detect_unavailable().is_none(), "an image set may detect");
        tool.set_session_capabilities(SessionCapabilities::PROJECT);
        tool.detection = DetectionState::Running(Box::new(DetectRun { id: id.clone(), name: "mark".to_owned(), phase: detect_job::DetectPhase::Starting, job: DetectJob::lost() }));
        assert_eq!(tool.build_unavailable(), Some(t!("cleaning.tools.watermark_templates.detect_running_tooltip")));
        assert!(tool.detect_unavailable().is_some(), "one run at a time");
        assert!(tool.apply_unavailable().is_some(), "no apply under a detection reading the clean");
        tool.handle_command(SessionCommand::NewTemplate, no_chapter);
        assert!(tool.session.is_idle(), "no template session starts during a detection");
        tool.poll_detection();
        assert!(matches!(tool.detection, DetectionState::Failed { .. }), "a lost worker is a failure");
        tool.handle_detect_command(DetectCommand::Dismiss, no_pages);
        assert!(matches!(tool.detection, DetectionState::Idle));
        assert!(tool.build_unavailable().is_none() && tool.apply_unavailable().is_none());
        tool.removal.begin_empty_apply_for_tests();
        assert_eq!(tool.detect_unavailable(), Some(t!("cleaning.tools.watermark_templates.removal_busy_tooltip")), "no detection during an apply");
        tool.removal = removal::RemovalController::new(crate::watermark_removals::WatermarkRemovals::shared());
        let picking = Picking { picks: vec![slot(PickBackground::Light), slot(PickBackground::Dark)], ..Picking::default() };
        tool.session = Session::Running(Box::new(Running { target: SaveTarget::New, phase: Phase::Starting, job: BuildJob::lost(), resume: Some(picking) }));
        assert_eq!(tool.detect_unavailable(), Some(t!("cleaning.tools.watermark_templates.detect_session_busy_tooltip")));
        tool.handle_detect_command(DetectCommand::Start { id, name: "mark".to_owned() }, no_pages);
        assert!(matches!(tool.detection, DetectionState::Idle), "no detection starts during a build");
    }

    /// The stored detections reach the scrollbar and the clear command drops them.
    #[test]
    fn stored_detections_are_marked_and_cleared() {
        use crate::watermark_detections::tests::{copy_at, run_of};
        let shared = detections::WatermarkDetections::shared();
        let mut tool = WatermarkTemplatesTool::new(Arc::clone(&shared), crate::watermark_removals::WatermarkRemovals::shared());
        tool.found_marks.refresh(&tool.detections, &std::collections::HashSet::new(), None);
        assert!(tool.scrollbar_marks().is_empty());
        let run = run_of("0123456789abcdef0123456789abcdef", vec![copy_at(0, [100, 100], 0, 0), copy_at(2, [100, 100], 0, 40)]);
        let id = run.template_id.clone();
        detections::lock(&shared).replace(run);
        assert!(tool.found_marks.refresh(&tool.detections, &std::collections::HashSet::new(), None), "a store change rebuilds the marks");
        assert_eq!(tool.scrollbar_marks().len(), 2);
        tool.handle_detect_command(DetectCommand::Clear(id), no_pages);
        assert!(tool.found_marks.refresh(&tool.detections, &std::collections::HashSet::new(), None));
        assert!(tool.scrollbar_marks().is_empty());
        assert!(detections::lock(&shared).runs().is_empty(), "the tab's store is the one cleared");
    }

    /// A detection does not start while a store job runs or waits (a rename, delete or save
    /// of the template would race the run's load).
    #[test]
    fn a_detection_waits_for_store_work() {
        let _guard = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = ScratchRoot::new("tool-detect-store-busy");
        let created = TemplateStore::new(root.0.clone()).create("mark", &test_library()).expect("stored");
        let ctx = egui::Context::default();
        let mut tool = WatermarkTemplatesTool::with_store_root(root.0.clone());
        let start = || DetectCommand::Start { id: created.id.clone(), name: "mark".to_owned() };
        // A pending request (raised this frame, not started yet).
        tool.panel.pending = Some(StoreRequest::Rename { id: created.id.clone(), expected_revision: created.revision, name: "renamed".to_owned() });
        assert_eq!(tool.detect_unavailable(), Some(t!("cleaning.tools.watermark_templates.busy_tooltip")));
        tool.handle_detect_command(start(), no_pages);
        assert!(matches!(tool.detection, DetectionState::Idle), "refused while a request waits");
        // The same request running.
        tool.start_next_job();
        assert!(tool.busy(), "the rename job runs");
        assert!(tool.detect_unavailable().is_some());
        tool.handle_detect_command(start(), no_pages);
        assert!(matches!(tool.detection, DetectionState::Idle), "refused while a store job runs");
        run_until_idle(&mut tool, &ctx);
        assert!(tool.detect_unavailable().is_none(), "free once the store is idle");
        tool.panel.pending = Some(StoreRequest::Delete { id: created.id.clone() });
        assert!(tool.detect_unavailable().is_some(), "a pending delete blocks too");
    }
}
