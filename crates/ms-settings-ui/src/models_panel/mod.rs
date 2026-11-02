/*
File: crates/ms-settings-ui/src/models_panel/mod.rs

Purpose:
The Settings › Models pane, shared by the launcher and the studio (double-interface pattern,
`egui-docs/04-widgets.md` §7): every app-managed model with its state, size and Download / Resume /
Verify / Accept files / Delete, plus what the model folders really occupy. Map: `MODULE_README.md`.

Key items:
- `ModelsPanelState`: view state only. The job belongs to `ms_model_store::jobs::JobService`, so
  it survives this pane, the launcher and the studio.
- `draw_models_panel()`: the entry both surfaces reach through `SharedSettingsPanels::draw`.

Notes:
- Draw never touches the disk or an `ms_config` path: it reads `scan::StoreScanner`'s slot.
- A scan runs when the section opens, when a job finishes and when the store revision moves. The
  live Reline list is read when its row is first open (`scan::RelineCatalogReader`).
- The launcher repaints at 60 FPS and `rows_for` is not cheap, so `RowsCache` keeps the tree until
  its inputs change; a running job's bare progress refreshes it at most every `PROGRESS_REBUILD_SECS`.
- The pane has no vertical `ScrollArea`: both surfaces wrap it.
- The tree stops at `TREE_MAX_WIDTH`, left-aligned: on a wide window a button stays near its name.
*/

mod rows;
mod scan;
mod tree;

use std::collections::HashMap;
use std::sync::Arc;

use ms_local_ai::local_ai::{LocalAiAvailability, model_runtime_platform_feature};
use ms_model_store::display::format_bytes;
use ms_model_store::hf_token_row::HfTokenControl;
use ms_model_store::jobs::{JobKind, JobService, JobTarget, revision_moved};
use ms_sysprobe::ai_models::disk_usage::DiskUsage;
use ms_sysprobe::ai_models::registry::ModelRuntime;
use ms_widgets::{ArmedDeleteButton, ArmedDeleteStep};

use crate::ai_backend_supervisor::AiBackendHandle;

use rows::{PaneMessage, RowContext, RowView, RunningRef, finished_message, rows_for};
use scan::{DiskState, RelineCatalogReader, RelineCatalogState, StoreScanner, StoreSnapshot};
use tree::{PaneAction, TREE_MAX_WIDTH, TreeColumns, TreeState, draw_progress, draw_rows};

/// The armed-delete id of the "Remove leftovers" button.
const LEFTOVERS_ARM_ID: &str = "settings.models.remove_leftovers";
/// Shortest time between two rebuilds of the tree for progress alone, in seconds.
const PROGRESS_REBUILD_SECS: f64 = 0.1;

/// Every input of [`rows_for`] that changes while the pane is open.
#[derive(Debug, Clone)]
struct RowInputs {
    store: Arc<StoreSnapshot>,
    reline_catalog: RelineCatalogState,
    local_ai: LocalAiAvailability,
    running: Option<RunningRef>,
}

impl RowInputs {
    /// Whether `self` and `other` build different rows beyond a progress figure. The snapshot is
    /// compared by identity: a scan answer is a new `Arc`, and equal facts then only cost a rebuild.
    fn same_but_progress(&self, other: &Self) -> bool {
        let job = |inputs: &Self| inputs.running.clone().map(|running| RunningRef { progress: None, ..running });
        Arc::ptr_eq(&self.store, &other.store) && self.reline_catalog == other.reline_catalog && self.local_ai == other.local_ai && job(self) == job(other)
    }

    /// Whether the rows built from `self` are exactly those of `other`.
    fn same(&self, other: &Self) -> bool {
        self.same_but_progress(other) && self.running.as_ref().map(|running| &running.progress) == other.running.as_ref().map(|running| &running.progress)
    }
}

/// The tree of the last rebuild.
#[derive(Debug)]
struct RowsCache {
    inputs: RowInputs,
    rows: Vec<RowView>,
    /// `egui::InputState::time` of the rebuild.
    built_at: f64,
}

impl RowsCache {
    /// Whether the tree must be built again for `inputs` at time `now`: the job's progress alone
    /// waits for [`PROGRESS_REBUILD_SECS`], anything else is immediate.
    fn stale_for(&self, inputs: &RowInputs, now: f64) -> bool {
        !self.inputs.same_but_progress(inputs) || (!self.inputs.same(inputs) && now - self.built_at >= PROGRESS_REBUILD_SECS)
    }
}

/// View state of the pane. Building it does no I/O: the studio builds it on its open worker.
#[derive(Debug, Default)]
pub struct ModelsPanelState {
    /// The disk worker and its slot.
    scanner: StoreScanner,
    /// The live Reline list.
    reline_catalog: RelineCatalogReader,
    /// `Context::cumulative_frame_nr` of the last draw: a gap means the section was reopened.
    last_frame: Option<u64>,
    /// Whether this frame is the first of an opening.
    just_opened: bool,
    /// `seq` of the newest finished job already seen; `None` before the first draw.
    finished_seen: Option<u64>,
    /// The store revision the last scan answers.
    revision_seen: u64,
    /// The last job outcome or refusal.
    message: Option<PaneMessage>,
    /// The row id whose delete button is armed.
    delete_armed: Option<String>,
    /// The token field of each gated model, by group salt.
    tokens: HashMap<String, HfTokenControl>,
    /// The tree, kept across frames.
    rows: Option<RowsCache>,
}

impl ModelsPanelState {
    /// Per-frame housekeeping: finishes, token workers, and a scan when one is due.
    fn begin_frame(&mut self, ctx: &egui::Context, last_finished_seq: u64) {
        let frame = ctx.cumulative_frame_nr();
        let opened = self.last_frame.is_none_or(|last| frame > last.saturating_add(1));
        self.last_frame = Some(frame);
        self.just_opened = opened;
        if opened {
            // The rows hold localized text, and the language may have changed meanwhile.
            self.rows = None;
        }

        let seen = *self.finished_seen.get_or_insert(last_finished_seq);
        let finished = if seen == last_finished_seq { Vec::new() } else { JobService::global().finished_since(seen) };
        // The list may hold a job newer than the snapshot, and it is capped: neither may repeat
        // a message or lose the rescan.
        let job_ended = seen != last_finished_seq;
        self.finished_seen = Some(finished.iter().map(|job| job.seq).fold(last_finished_seq, u64::max));
        if let Some(message) = finished.iter().filter_map(finished_message).next_back() {
            self.message = Some(message);
        }
        for control in self.tokens.values_mut() {
            control.poll("models-panel");
        }
        if scan_due(opened, job_ended, revision_moved(&mut self.revision_seen)) {
            self.scanner.request();
        }
    }

    /// Carries out the click of this frame. A refused start leaves the service's text.
    fn apply(&mut self, action: PaneAction) {
        match action {
            PaneAction::Start(kind, target) => match JobService::global().start(kind, target) {
                Ok(_job) => self.message = None,
                Err(err) => self.message = Some(PaneMessage::error(err.user_message())),
            },
            PaneAction::Cancel(seq) => JobService::global().cancel_job(seq),
        }
    }
}

/// Whether the facts on screen may be stale: the section just opened, a job ended (a cancelled one
/// moves no revision but changes the staged bytes), or the store changed.
fn scan_due(opened: bool, job_ended: bool, revision_moved: bool) -> bool {
    opened || job_ended || revision_moved
}

/// Whether this platform has `runtime` at all.
fn runtime_exists(runtime: ModelRuntime) -> bool {
    model_runtime_platform_feature(runtime).is_available()
}

/// The disk line, and the leftovers line with its button.
fn draw_disk_header(ui: &mut egui::Ui, disk: &DiskState, armed: &mut Option<String>, action: &mut Option<PaneAction>) {
    match disk {
        DiskState::Unknown => {
            ui.weak(t!("settings.models.disk_scanning_status"));
        }
        DiskState::Failed => {
            ui.colored_label(ms_theme::status::ERROR, t!("settings.models.disk_scan_failed_error"));
        }
        DiskState::Ready(usage) => {
            ui.label(tf!("settings.models.disk_total_status", size = format_bytes(usage.total_bytes)));
            if usage.linked_outside_bytes > 0 {
                ui.label(tf!("settings.models.disk_linked_outside_status", size = format_bytes(usage.linked_outside_bytes)));
            }
            if usage.leftover_bytes > 0 {
                draw_leftovers(ui, usage, armed, action);
            }
        }
    }
}

/// The leftovers line with its armed "Remove" button.
fn draw_leftovers(ui: &mut egui::Ui, usage: &Arc<DiskUsage>, armed: &mut Option<String>, action: &mut Option<PaneAction>) {
    ui.horizontal_wrapped(|ui| {
        ui.label(tf!("settings.models.disk_leftovers_status", size = format_bytes(usage.leftover_bytes)));
        let is_armed = armed.as_deref() == Some(LEFTOVERS_ARM_ID);
        let (_response, step) = ArmedDeleteButton::new(t!("settings.models.remove_leftovers_button"), t!("settings.models.remove_leftovers_confirm_button")).show(ui, is_armed);
        match step {
            ArmedDeleteStep::Confirm => {
                *action = Some(PaneAction::Start(JobKind::Delete, JobTarget::Leftovers(usage.leftovers.clone())));
                *armed = None;
            }
            ArmedDeleteStep::Arm => *armed = Some(LEFTOVERS_ARM_ID.to_owned()),
            ArmedDeleteStep::Disarm => *armed = None,
            ArmedDeleteStep::Keep => {}
        }
    });
}

/// The line of a running job, wherever it was started, with Cancel unless it is a delete.
fn draw_running_line(ui: &mut egui::Ui, running: &RunningRef, action: &mut Option<PaneAction>) {
    let title = match running.kind {
        JobKind::Download => tf!("settings.models.running_download_status", name = running.name),
        JobKind::Verify => tf!("settings.models.running_verify_status", name = running.name),
        JobKind::Adopt => tf!("settings.models.running_adopt_status", name = running.name),
        JobKind::Delete => tf!("settings.models.running_delete_status", name = running.name),
    };
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if running.kind != JobKind::Delete && ui.add_enabled(!running.cancel_requested, egui::Button::new(t!("translation.common.cancel_button"))).clicked() {
                *action = Some(PaneAction::Cancel(running.seq));
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.add(egui::Label::new(title).truncate());
            });
        });
    });
    let (fraction, text) = running.progress_view();
    draw_progress(ui, fraction, &text);
}

/// The model tree of `store`.
fn draw_tree(ui: &mut egui::Ui, state: &mut ModelsPanelState, store: &Arc<StoreSnapshot>, running: Option<&RunningRef>, local_ai: &LocalAiAvailability, action: &mut Option<PaneAction>) {
    let inputs = RowInputs { store: Arc::clone(store), reline_catalog: state.reline_catalog.latest(), local_ai: *local_ai, running: running.cloned() };
    let now = ui.input(|input| input.time);
    if state.rows.as_ref().is_none_or(|cache| cache.stale_for(&inputs, now)) {
        let rows = rows_for(&RowContext { store, running, reline_catalog: &inputs.reline_catalog, local_ai, runtime_exists: &runtime_exists });
        state.rows = Some(RowsCache { inputs, rows, built_at: now });
    }
    let rows = state.rows.as_ref().map_or(&[][..], |cache| &cache.rows);
    let mut reline_row_open = false;
    let width = ui.available_width().min(TREE_MAX_WIDTH);
    ui.vertical(|ui| {
        ui.set_max_width(width);
        let columns = TreeColumns::for_width(ui.cursor().left(), width);
        let mut tree = TreeState { columns, delete_armed: &mut state.delete_armed, tokens: &mut state.tokens, action, reline_row_open: &mut reline_row_open };
        draw_rows(ui, rows, &mut tree);
    });
    if reline_row_open {
        state.reline_catalog.ensure(state.just_opened);
    }
}

/// Draws the pane. `ai_backend` carries `--no-ai`, which closes Download and never Delete.
pub fn draw_models_panel(ui: &mut egui::Ui, state: &mut ModelsPanelState, ai_backend: &AiBackendHandle) {
    let snapshot = JobService::global().snapshot();
    state.begin_frame(ui.ctx(), snapshot.last_finished_seq);
    let running = snapshot.running.as_ref().map(RunningRef::from_running);
    let (store, disk) = state.scanner.latest();
    let mut action = None;

    draw_disk_header(ui, &disk, &mut state.delete_armed, &mut action);
    if let Some(running) = &running {
        draw_running_line(ui, running, &mut action);
    }
    if let Some(message) = &state.message {
        if message.is_error {
            ui.colored_label(ms_theme::status::ERROR, &message.text);
        } else {
            ui.label(&message.text);
        }
    }
    ui.separator();
    match &store {
        Some(store) => draw_tree(ui, state, store, running.as_ref(), &ai_backend.local_ai, &mut action),
        None => {
            ui.weak(t!("translation.ocr_model.checking_status"));
        }
    }
    if let Some(action) = action {
        state.apply(action);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ms_model_store::jobs::{JobPhase, JobProgress};

    fn running(file_done: u64) -> RunningRef {
        let progress = JobProgress { file_index: 0, file_count: 1, file_path: "a.bin".into(), phase: JobPhase::Downloading, file_done, file_total: None, total_done: file_done, total_bytes: None };
        RunningRef { seq: 1, key: "k".to_owned(), kind: JobKind::Download, name: "n".to_owned(), target_ids: Vec::new(), done_ids: Vec::new(), progress: Some(progress), cancel_requested: false }
    }

    fn inputs(store: &Arc<StoreSnapshot>, running: Option<RunningRef>) -> RowInputs {
        RowInputs { store: Arc::clone(store), reline_catalog: RelineCatalogState::NotRead, local_ai: LocalAiAvailability { backend: Ok(()), native_onnx: Ok(()), sdcpp: Ok(()) }, running }
    }

    #[test]
    fn the_tree_is_kept_until_an_input_changes() {
        let store = Arc::new(StoreSnapshot::default());
        let cache = RowsCache { inputs: inputs(&store, None), rows: Vec::new(), built_at: 10.0 };
        assert!(!cache.stale_for(&inputs(&store, None), 99.0), "an idle pane never rebuilds");
        assert!(cache.stale_for(&inputs(&Arc::new(StoreSnapshot::default()), None), 10.0), "a scan answer");
        assert!(cache.stale_for(&inputs(&store, Some(running(1))), 10.0), "a job started");
        let reline = RowInputs { reline_catalog: RelineCatalogState::Unavailable, ..inputs(&store, None) };
        assert!(cache.stale_for(&reline, 10.0), "the Reline list answered");
    }

    /// A transfer reports per chunk: the bar moves ten times a second, not per frame.
    #[test]
    fn bare_progress_rebuilds_at_most_at_its_interval_and_anything_else_at_once() {
        let store = Arc::new(StoreSnapshot::default());
        let cache = RowsCache { inputs: inputs(&store, Some(running(1))), rows: Vec::new(), built_at: 10.0 };
        assert!(!cache.stale_for(&inputs(&store, Some(running(2))), 10.05));
        assert!(cache.stale_for(&inputs(&store, Some(running(2))), 10.0 + 2.0 * PROGRESS_REBUILD_SECS));
        let cancelling = RunningRef { cancel_requested: true, ..running(2) };
        assert!(cache.stale_for(&inputs(&store, Some(cancelling)), 10.0), "not a progress figure");
        assert!(!cache.stale_for(&inputs(&store, Some(running(1))), 99.0), "the same report");
    }

    #[test]
    fn a_scan_is_due_on_open_on_a_finish_and_on_a_revision_move() {
        assert!(!scan_due(false, false, false), "an idle open pane never rescans");
        assert!(scan_due(true, false, false));
        assert!(scan_due(false, true, false));
        assert!(scan_due(false, false, true));
    }
}
