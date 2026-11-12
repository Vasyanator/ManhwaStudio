/*
File: src/launcher/pages/settings_page.rs

Purpose:
Launcher settings page for global launcher options.

Main responsibilities:
- render the Rust launcher settings card in the same shell/theme as other pages;
- split launcher settings into tabs (a vertical sidebar) without blocking the fullscreen page shell;
- edit and persist the projects root stored in `user_config.json`;
- host the System info tab (`system_info/`, native only: hardware facts and AI acceleration);
- probe AI Python packages through the shared startup/settings probe path;
- reconcile `General.ai_install_type` to `Full` when PyTorch is actually importable;
- run the launcher-side PyTorch/full-dependency upgrade flow through installer backend helpers
  (the choice itself is the shared `ms_installer::torch::draw_torch_choice` widget; this page
  keeps the Idle/Preparing/Choice/Running state machine around it). The install runs as an
  environment job (`env_maintenance.rs`: slot + backend lease), its progress in `install_console.rs`;
  a Base -> Full upgrade persists `General.ai_install_type` as the job's last step (job thread);
- host a shell console for the detected Python environment. It runs only after the user presses
  Start, as one environment job for the whole time its shell runs (`python_console.rs`: slot +
  backend lease, shell spawned on the job thread); Stop, closing the page and the shell's own
  exit end it;
- keep `pip` console commands usable via the active env or `uv pip` fallback;
- notify the launcher runtime when the projects root changes so dependent pages refresh;
- host the System registration tab (`system_registration.rs`, Windows / Linux) and recheck
  its warnings after every possible change of the OS records;
- host the Python dependencies tab (`python_deps/`, native) and reset the AI computations probe
  after a repair that may have changed the environment.

Notes:
Config edits stay synchronous because they are tiny, but the Python environment console runs in
background worker threads (the session's job thread and the shell's I/O threads) so the launcher
UI never blocks on the backend stop, the shell spawn or shell I/O.

The tab set, ordering, tab labels, and the shared General/AiBackend/Tutorials sections come from the
shared section registry (`ms_settings_ui::settings_shared`): `active_tab` is a `SettingsSectionId`, the tab
sidebar iterates `sections_for(SettingsSurface::Launcher)`, and the shared panels are owned as one
`SharedSettingsPanels`. The launcher-exclusive sections (AiComputations/TorchUpgrade/
PythonEnvironment) keep their local renderers here; SystemInfo is drawn by `system_info/`
(`SystemInfoState`, owned here) and PythonDependencies by `python_deps/` (`PythonDepsState`, owned
here); the dynamic TorchUpgrade hide/relabel logic is applied in the sidebar, its label by
`torch_upgrade_tab_label` (also named by the dependencies tab's notes).

Layout: under the title the card is split into two explicit child rects — the vertical tab
sidebar on the left (`show_sidebar`, width `sidebar_width`: a clamped sixth of the card) and the
active section in its own vertical `ScrollArea` on the right. The sidebar scrolls its tabs and
pins the "Save log" button below them, outside the scroll; tab labels that do not fit run as
marquees (`ms_widgets::paint_marquee_galley`). The PythonEnvironment tab is the one exception
to the content scroll: it fills the content rect itself (command row and hint pinned bottom-up,
output frame with its own stick-to-bottom scroll in the rest) and only falls back to the
content scroll, as a fixed-height block, when the column is shorter than its minimum.

"Save log" (native) goes through the non-blocking `ms_platform::file_dialog` seam: the open
save dialog and then the copy + commit worker live in `LogSaveState`, are polled each frame,
and keep the button disabled; the outcome replaces the button's second line.
*/

use ms_settings_ui::ai_backend_supervisor::AiBackendHandle;
use ms_sysprobe::ai_install_probe::{
    AiComputationsReport, AiPackageProbe, detect_ai_install_type_from_report,
    spawn_ai_computations_probe,
};
use ms_config as config;
// Installer types/helpers drive the native PyTorch/full-dependency upgrade
// flow. The installer subsystem is desktop-only, so these are gated to native;
// on web the whole Torch-upgrade tab is a stub.
#[cfg(not(target_arch = "wasm32"))]
use ms_installer::install::InstallEvent;
#[cfg(not(target_arch = "wasm32"))]
use ms_installer::torch::{
    TorchChoicePrompt, TorchChoiceState, TorchInstallSelection, TorchPreflightResult, detect_torch_preflight,
    draw_torch_choice, run_torch_upgrade_worker,
};
#[cfg(not(target_arch = "wasm32"))]
use ms_installer::python_deps::{EnvJobBusy, EnvJobKind, running_env_job};
#[cfg(not(target_arch = "wasm32"))]
use crate::pages::{env_maintenance::{self, EnvJobHandle, EnvJobPoll}, install_console::InstallProgressView};
#[cfg(not(target_arch = "wasm32"))]
use crate::pages::python_console::{ConsoleSession, ConsoleSessionEnd, ConsoleSessionPoll, ConsoleShell, PythonConsoleEvent};
#[cfg(not(target_arch = "wasm32"))]
use crate::pages::shell_tree::{ShellTree, TreeKiller};
use crate::pages::base::{self, PageNavAction};
use crate::state::LauncherHost;
#[cfg(any(target_os = "windows", target_os = "linux"))]
use crate::pages::system_registration::SystemRegistrationState;
#[cfg(not(target_arch = "wasm32"))]
use crate::pages::system_info::SystemInfoState;
#[cfg(not(target_arch = "wasm32"))]
use crate::pages::python_deps::{PythonDepsOutcome, PythonDepsState};
use crate::theme;
use ms_settings_ui::settings_shared::{
    SettingsSectionId, SettingsSurface, SharedSettingsPanels, sections_for, title_key,
};
use ms_settings_ui::settings_warnings::{
    CheckContext, SettingChange, SettingsWarnings, WarningLevel, paint_corner_badge,
};
#[cfg(feature = "tutorial")]
use ms_settings_ui::tutorial::TutorialProgressHandle;
// Used only by the native Python-environment console (shell spawning); gated to
// native alongside it.
#[cfg(not(target_arch = "wasm32"))]
use ms_sysprobe::python_manager::{self, PythonShellKind};
use ms_log::runtime_log;
// Only used to timestamp exported log filenames in the native save flow.
#[cfg(not(target_arch = "wasm32"))]
use chrono::Local;
use egui::{
    Align, Area, Color32, CornerRadius, FontId, Frame, Layout, Margin, Order, RichText, ScrollArea,
    Sense, Stroke, Ui, UiBuilder, Vec2,
};
use ms_widgets::{MarqueeTiming, paint_marquee_galley};
// `Key`/`TextEdit`/`TextStyle` are used only by the native Python-console tab.
#[cfg(not(target_arch = "wasm32"))]
use egui::{Key, TextEdit, TextStyle};
use ms_platform::file_dialog::PendingDialog;
// The save-log dialog flow runs only on native (no log file or save dialog on web).
#[cfg(not(target_arch = "wasm32"))]
use ms_platform::file_dialog::{self, DialogKind, FileDialogRequest, SaveTarget};
use serde_json::Value;
// I/O traits used only by the native Python-environment console threads.
#[cfg(not(target_arch = "wasm32"))]
use std::io::{BufRead, BufReader, BufWriter, Write};
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
use std::collections::VecDeque;
use std::path::PathBuf;
// `Path` is only referenced by native folder-picking and shell-path helpers.
#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
// Process spawning for the native Python console; unavailable on web.
#[cfg(not(target_arch = "wasm32"))]
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
// `Sender` is used only by the native console channels.
#[cfg(not(target_arch = "wasm32"))]
use std::sync::mpsc::Sender;
use ms_thread as thread;

const STATUS_ERROR: Color32 = Color32::from_rgb(214, 104, 104);
const TAB_ACTIVE_FILL: Color32 = Color32::from_rgba_premultiplied(72, 72, 78, 176);
const TAB_IDLE_FILL: Color32 = theme::BUTTON_FILL;
const TAB_STROKE: Color32 = theme::BUTTON_STROKE;
const TAB_HIGHLIGHT_FILL: Color32 = Color32::from_rgba_premultiplied(120, 88, 18, 188);
const TAB_HIGHLIGHT_STROKE: Color32 = Color32::from_rgba_premultiplied(236, 197, 76, 170);
const SETTINGS_CARD_EDGE_GAP: f32 = 18.0;
// Vertical tab sidebar. Its width follows the card (a sixth of it, the column the design asks
// for) but is clamped: below 220 pt most localized tab names would be marquees, above 280 pt
// the sidebar steals width the section content needs on a wide window.
const SIDEBAR_WIDTH_FRACTION: f32 = 1.0 / 6.0;
const SIDEBAR_MIN_WIDTH: f32 = 220.0;
const SIDEBAR_MAX_WIDTH: f32 = 280.0;
const SIDEBAR_CONTENT_GAP: f32 = 18.0;
const SIDEBAR_TAB_HEIGHT: f32 = 36.0;
const SIDEBAR_TAB_SPACING: f32 = 6.0;
const SIDEBAR_SAVE_LOG_GAP: f32 = 10.0;
const SAVE_LOG_BUTTON_HEIGHT: f32 = 44.0;
// Inset of the tabs inside the sidebar scroll clip: covers the hover expansion
// (`theme::BUTTON_HOVER_EXPANSION`, 2 pt) plus the part of the corner warning badge that
// reaches past the button corner (`paint_corner_badge`: 0.4 x its 7 pt radius), with slack.
const SIDEBAR_CLIP_INSET: i8 = 8;
// Horizontal text padding inside a tab / two-line button; the marquee clips to it.
const TAB_LABEL_PADDING: f32 = 12.0;
// Layout constants for the native Python-console tab only. The tab fills the content column:
// the command row and its hint are pinned to the bottom, the output frame takes the rest.
// Smallest output frame the pinned layout accepts; below it the tab falls back to the scrolled
// content column with a block of `CONSOLE_MIN_HEIGHT + CONSOLE_BOTTOM_BLOCK_RESERVE`.
#[cfg(not(target_arch = "wasm32"))]
const CONSOLE_MIN_HEIGHT: f32 = 320.0;
// Height budgeted for the pinned bottom block: gap above the Start / Stop row (12) + that row
// (40) + gap (6) + up to three 12 pt notice / error lines + gap (10) + command row
// (`CONSOLE_INPUT_ROW_HEIGHT`) + gap (6) + up to two 12 pt hint lines + item spacing, with slack.
#[cfg(not(target_arch = "wasm32"))]
const CONSOLE_BOTTOM_BLOCK_RESERVE: f32 = 220.0;
#[cfg(not(target_arch = "wasm32"))]
const CONSOLE_INPUT_ROW_HEIGHT: f32 = 56.0;
#[cfg(not(target_arch = "wasm32"))]
const CONSOLE_INPUT_ROWS: usize = 2;
/// Scroll-state salt of the Torch upgrade's install console.
#[cfg(not(target_arch = "wasm32"))]
const TORCH_CONSOLE_ID: &str = "launcher.settings.torch_upgrade.console";
// The Python-environment console spawns a native OS shell; it has no web
// equivalent, so its state types are compiled out on wasm.
/// The OS shell of a console session: owned by the session's job thread
/// (`python_console::run_session`) through the `ConsoleShell` seam.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
struct PythonConsoleRuntime {
    /// The shell, root of its own process tree (`shell_tree::ShellTree`): its `Drop` ends the
    /// tree, so a runtime dropped on any path (an early error, a panic unwind) leaves nothing
    /// running.
    tree: ShellTree,
    command_tx: Sender<String>,
}

/// The console tab's view state. The shell runs only while `session` is `Some` and started;
/// the session is an environment job (slot + backend lease), so the tab does not start it by
/// itself: the user presses Start.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Default)]
struct PythonConsoleState {
    output: String,
    input: String,
    session: Option<ConsoleSession>,
    /// Why the last Start was refused or the last session never ran (shown under the button);
    /// cleared by the next Start.
    error: Option<String>,
    /// Layout mode of the last drawn frame (`Some(true)` = pinned to the content column,
    /// `Some(false)` = scrolled fallback for a short window); only used to log mode changes once.
    last_layout_pinned: Option<bool>,
}

pub struct SettingsPageState {
    /// Currently selected settings section. Sourced from the shared section
    /// registry (`ms_settings_ui::settings_shared`); only sections listed for
    /// `SettingsSurface::Launcher` can ever be active here.
    active_tab: SettingsSectionId,
    /// The three shared "double-interface" panel states (General / AiBackend /
    /// Tutorials), owned as ONE instance so the launcher renders exactly the same
    /// widgets as the studio settings tab. See `ms_settings_ui::settings_shared`.
    shared: SharedSettingsPanels,
    // Native Python-environment console; no OS shell on web.
    #[cfg(not(target_arch = "wasm32"))]
    python_console: PythonConsoleState,
    ai_probe: AiComputationsProbeState,
    /// The System info tab (native only: its probes and runtimes do not exist on web).
    #[cfg(not(target_arch = "wasm32"))]
    system_info: SystemInfoState,
    ai_install_type: config::AiInstallType,
    // Native PyTorch upgrade flow driven by the desktop installer.
    #[cfg(not(target_arch = "wasm32"))]
    torch_upgrade: TorchUpgradeState,
    log_popup_open: bool,
    /// The "Save log" flow: open dialog, copy worker, last outcome.
    log_save: LogSaveState,
    /// Actions reported in one frame beyond the one `show` can return (e.g. a saved
    /// projects root AND a finished storage switch); delivered one per frame, in order.
    queued_actions: VecDeque<PageNavAction>,
    /// Shared app-global backend handle, passed by reference into the shared
    /// `AiBackend` panel each frame so the launcher exposes the same backend
    /// controls as the studio settings tab.
    ai_backend: AiBackendHandle,
    /// Per-setting warnings ("!" badges) of this launcher entry: item badges in the
    /// shared panes, worst level per tab here, overall level on the main-menu Settings
    /// button. Inert until `ensure_warning_checks_started` runs on the entry's first frame.
    warnings: SettingsWarnings,
    /// Whether `warnings` was started for this entry (the full run happens once per entry).
    warning_checks_started: bool,
    /// `--ignore-installed`: registration checks are silent (`CheckContext`) and the System
    /// registration tab is read-only.
    ignore_installed: bool,
    /// The System registration tab (Windows / Linux only, where its section is listed).
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    system_registration: SystemRegistrationState,
    /// The Python dependencies tab (native only, where its section is listed).
    #[cfg(not(target_arch = "wasm32"))]
    python_deps: PythonDepsState,
}

#[derive(Debug, Clone, Copy)]
enum LogKind {
    Current,
    Previous,
}

/// The "Save log" flow: the save dialog, then the copy + commit worker, then the localized
/// outcome shown as the save-log button's second line. While `busy`, the button is disabled.
/// On web nothing ever starts it (no log file, no save dialog).
#[derive(Debug, Default)]
struct LogSaveState {
    /// The open save dialog and the log it saves.
    dialog: Option<(LogKind, PendingDialog)>,
    /// The copy worker: `Ok(saved file name)` or `Err(localized error)`.
    copy: Option<Receiver<Result<String, String>>>,
    /// Outcome of the last save; cleared when the next save starts.
    status: Option<String>,
}

impl LogSaveState {
    fn busy(&self) -> bool {
        self.dialog.is_some() || self.copy.is_some()
    }
}

#[derive(Debug, Default)]
struct AiComputationsProbeState {
    status: AiProbeStatus,
    rx: Option<Receiver<Result<AiProbeOutcome, String>>>,
}

/// A finished AI computations probe, as the probe thread hands it to the GUI: the report and
/// the install type it already persisted (`update_ai_install_type_from_probe`, done on that
/// thread so no config I/O runs on the GUI thread).
#[derive(Debug)]
struct AiProbeOutcome {
    report: AiComputationsReport,
    /// `Some(Full)` when the probe upgraded the saved install type; the launcher is told.
    install_type_upgrade: Option<config::AiInstallType>,
}

// Torch-upgrade state carries installer events; the installer subsystem is
// desktop-only, so this and its status enum are compiled out on wasm.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Default)]
struct TorchUpgradeState {
    status: TorchUpgradeStatus,
    /// Preflight answer, then the install's progress events (closed when the worker ends).
    rx: Option<Receiver<InstallEvent>>,
    /// The install as an environment job (slot + backend lease); its result ends `Running`.
    job: Option<EnvJobHandle<Result<(), String>>>,
    pending_ai_install_type_action: Option<config::AiInstallType>,
    console: InstallProgressView,
}

#[derive(Debug, Default)]
enum AiProbeStatus {
    #[default]
    Idle,
    Running,
    Ready(AiComputationsReport),
    Error(String),
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Default, Clone)]
enum TorchUpgradeStatus {
    #[default]
    Idle,
    Preparing,
    /// The PyTorch choice on screen; the state carries the user's pick across frames.
    Choice(TorchChoiceState),
    Running,
    Completed,
    Error(String),
}

#[derive(Debug, Clone, Copy)]
enum AiPackageStatusView<'a> {
    Checking,
    Torch(&'a AiPackageProbe),
    OnnxRuntime(&'a AiPackageProbe),
}

impl SettingsPageState {
    pub fn new(
        projects_root: PathBuf,
        ai_install_type: config::AiInstallType,
        ai_backend: AiBackendHandle,
        host: LauncherHost,
        #[cfg(feature = "tutorial")] tutorial_progress: TutorialProgressHandle,
    ) -> Self {
        // Build the shared panel container, then seed its General widget from the
        // passed root so the page opens clean.
        let mut shared = SharedSettingsPanels::new(
            #[cfg(feature = "tutorial")]
            tutorial_progress,
        );
        shared.set_projects_root(&projects_root.to_string_lossy());
        Self {
            active_tab: SettingsSectionId::General,
            shared,
            #[cfg(not(target_arch = "wasm32"))]
            python_console: PythonConsoleState::default(),
            ai_probe: AiComputationsProbeState::default(),
            #[cfg(not(target_arch = "wasm32"))]
            system_info: SystemInfoState::default(),
            ai_install_type,
            #[cfg(not(target_arch = "wasm32"))]
            torch_upgrade: TorchUpgradeState::default(),
            log_popup_open: false,
            log_save: LogSaveState::default(),
            queued_actions: VecDeque::new(),
            ai_backend,
            // `new` has no egui context (and also runs for the web entry): the worker is
            // started on the first frame by `ensure_warning_checks_started`.
            warnings: SettingsWarnings::disabled(),
            warning_checks_started: false,
            ignore_installed: host.ignore_installed,
            #[cfg(any(target_os = "windows", target_os = "linux"))]
            system_registration: SystemRegistrationState::new(host.version_core, host.ignore_installed),
            #[cfg(not(target_arch = "wasm32"))]
            python_deps: PythonDepsState::new(ai_install_type),
        }
    }

    /// Starts the settings-warnings worker with a full run of every checked setting, on
    /// the first call of this launcher entry only (later calls do nothing). Called by
    /// `LauncherApp::poll_workers` every frame; `LauncherApp` is rebuilt per entry, so the
    /// first frame IS the entry. On wasm the started instance is inert.
    pub fn ensure_warning_checks_started(&mut self, egui_ctx: &egui::Context) {
        if self.warning_checks_started {
            return;
        }
        self.warning_checks_started = true;
        self.warnings = SettingsWarnings::start(egui_ctx, self.warning_context());
    }

    /// Per-frame warnings upkeep, whatever page or tab is shown: rechecks the AI pane's
    /// off-thread writes that landed since the last frame (so a save landing while a
    /// launcher-only tab or another page is open is not lost), then applies arrived results
    /// and requests a repaint when the set changed. Non-blocking.
    pub fn poll_warnings(&mut self, egui_ctx: &egui::Context) {
        let landed = self.shared.take_landed_changes();
        self.recheck_warnings(&landed);
        if self.warnings.poll() {
            egui_ctx.request_repaint();
        }
    }

    /// Queues a recheck of the evaluation units `changes` affect (no-op when empty or
    /// before the worker started). The context is captured here on the GUI thread (one
    /// short mutex read of the backend snapshot).
    pub fn recheck_warnings(&mut self, changes: &[SettingChange]) {
        if changes.is_empty() {
            return;
        }
        let ctx = self.warning_context();
        self.warnings.recheck(changes, ctx);
    }

    /// The warning-check context of this frame. Registration checks are off under
    /// `--ignore-installed`: the System registration tab is read-only then, and a badge must
    /// be clearable from its tab.
    fn warning_context(&self) -> CheckContext {
        CheckContext::from_handle(&self.ai_backend, !self.ignore_installed)
    }

    /// The worst warning level over every setting (the main-menu Settings button badge);
    /// `None` when nothing is flagged.
    #[must_use]
    pub fn overall_warning_level(&self) -> Option<WarningLevel> {
        self.warnings.set().overall_level()
    }

    pub fn set_projects_root(&mut self, projects_root: PathBuf) {
        self.shared
            .set_projects_root(&projects_root.to_string_lossy());
    }

    /// Ends and resets the Python-environment console: dropping the session ends it (its job
    /// thread kills the shell, then releases the backend lease and the env-job slot).
    ///
    /// Native only. On web there is no console to close, so the web twin is a
    /// no-op that keeps the launcher's call site target-agnostic.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn close_python_console(&mut self) {
        self.python_console.session = None;
        self.python_console.error = None;
        self.python_console.input.clear();
        self.python_console.output.clear();
    }

    /// Web twin of `close_python_console`: no Python console exists on web.
    #[cfg(target_arch = "wasm32")]
    pub fn close_python_console(&mut self) {}

    /// Applies a reconciled (already persisted) AI install type: hides the Torch-upgrade
    /// tab when it becomes `None` and rechecks the backend warnings, whose Python-missing
    /// exemption depends on the install type.
    pub fn set_ai_install_type(&mut self, ai_install_type: config::AiInstallType) {
        self.ai_install_type = ai_install_type;
        self.recheck_warnings(&[SettingChange::AiInstallType]);
        if ai_install_type == config::AiInstallType::None
            && self.active_tab == SettingsSectionId::TorchUpgrade
        {
            self.active_tab = SettingsSectionId::General;
        }
    }

    pub fn show(&mut self, ui: &mut Ui) -> Option<PageNavAction> {
        #[cfg(not(target_arch = "wasm32"))]
        self.poll_log_save();
        let mut action = None;
        let mut save_log_button_rect = None;
        if let Some(back_action) = base::show_page_shell(ui, |ui| {
            ui.add_space(16.0);
            let available_width = ui.available_width();
            let card_width = (available_width - SETTINGS_CARD_EDGE_GAP * 2.0).max(700.0);
            theme::card_frame().show(ui, |ui| {
                ui.set_width(card_width);
                ui.set_min_height(420.0);
                ui.vertical(|ui| {
                    ui.label(RichText::new(t!("launcher.settings.heading")).size(24.0).strong());
                    ui.add_space(18.0);

                    // Below the title the card splits into explicit rects: the tab sidebar on
                    // the left (full remaining height) and the active section on the right.
                    // Explicit child rects rather than `ui.horizontal`, whose child starts one
                    // interact-row high and would not give the sidebar the page height.
                    let region = ui.available_rect_before_wrap();
                    let sidebar_rect = egui::Rect::from_min_size(
                        region.min,
                        egui::vec2(sidebar_width(region.width()), region.height()),
                    );
                    let content_left = (sidebar_rect.right() + SIDEBAR_CONTENT_GAP).min(region.right());
                    let content_rect = egui::Rect::from_min_max(egui::pos2(content_left, region.top()), region.max);

                    let mut sidebar_ui = ui.new_child(
                        UiBuilder::new()
                            .id_salt("launcher.settings.sidebar")
                            .max_rect(sidebar_rect)
                            .layout(Layout::top_down(Align::Min)),
                    );
                    save_log_button_rect = Some(self.show_sidebar(&mut sidebar_ui));

                    let mut content_ui = ui.new_child(
                        UiBuilder::new()
                            .id_salt("launcher.settings.content")
                            .max_rect(content_rect)
                            .layout(Layout::top_down(Align::Min)),
                    );
                    // The children do not move the parent's cursor; claim the whole region so
                    // the card keeps its size.
                    ui.advance_cursor_after_rect(region);

                    // The Python console fills the content column itself (output frame with
                    // its own scroll, command row pinned to the bottom), so it bypasses the
                    // column scroll whenever the column is tall enough for it.
                    if self.active_tab == SettingsSectionId::PythonEnvironment
                        && self.python_console_layout_pinned(content_rect.height())
                    {
                        self.show_python_environment_tab(&mut content_ui);
                        return;
                    }

                    ScrollArea::vertical()
                        .id_salt("launcher.settings.content_scroll")
                        .auto_shrink([false, false])
                        .show(&mut content_ui, |ui| match self.active_tab {
                            // Shared sections render through the shared panel container,
                            // with the current warnings as inline item badges. `General`
                            // may report a saved projects root; every shared section
                            // reports the checked settings whose write landed, which are
                            // rechecked here.
                            #[cfg(feature = "tutorial")]
                            id @ (SettingsSectionId::General
                            | SettingsSectionId::AiBackend
                            | SettingsSectionId::Models
                            | SettingsSectionId::Tutorials) => {
                                let outcome = self.shared.draw(
                                    id,
                                    ui,
                                    SettingsSurface::Launcher,
                                    &self.ai_backend,
                                    Some(self.warnings.set()),
                                );
                                queue_shared_outcome(&mut self.queued_actions, outcome.projects_dir_saved, outcome.storage_mode_changed);
                                self.recheck_warnings(&outcome.changed_settings);
                                // The launcher has no MemoryManager; the memory profile is
                                // already persisted by the shared widget, so
                                // `outcome.memory_profile_changed` is intentionally ignored.
                            }
                            #[cfg(not(feature = "tutorial"))]
                            id @ (SettingsSectionId::General | SettingsSectionId::AiBackend | SettingsSectionId::Models) => {
                                let outcome = self.shared.draw(
                                    id,
                                    ui,
                                    SettingsSurface::Launcher,
                                    &self.ai_backend,
                                    Some(self.warnings.set()),
                                );
                                queue_shared_outcome(&mut self.queued_actions, outcome.projects_dir_saved, outcome.storage_mode_changed);
                                self.recheck_warnings(&outcome.changed_settings);
                                // The launcher has no MemoryManager; the memory profile is
                                // already persisted by the shared widget, so
                                // `outcome.memory_profile_changed` is intentionally ignored.
                            }
                            #[cfg(not(target_arch = "wasm32"))]
                            SettingsSectionId::SystemInfo => self.system_info.show(ui, &self.ai_backend),
                            #[cfg(target_arch = "wasm32")]
                            SettingsSectionId::SystemInfo => {
                                ui.label(theme::status(t!("launcher.settings.system_info.web_unsupported_status"), theme::TEXT_MUTED));
                            }
                            SettingsSectionId::AiComputations => {
                                if let Some(tab_action) = self.show_ai_computations_tab(ui) {
                                    action = Some(tab_action);
                                }
                            }
                            SettingsSectionId::TorchUpgrade => {
                                if let Some(tab_action) = self.show_torch_upgrade_tab(ui) {
                                    action = Some(tab_action);
                                }
                            }
                            SettingsSectionId::PythonEnvironment => {
                                self.show_python_environment_tab_scrolled(ui);
                            }
                            // Listed on Windows / Linux only (its `SECTIONS` row is cfg'd), so on
                            // other systems `active_tab` never holds it. Every possible change of
                            // the OS records (an action ended, a refresh) rechecks their badges.
                            SettingsSectionId::SystemRegistration => {
                                #[cfg(any(target_os = "windows", target_os = "linux"))]
                                if self.system_registration.show(ui, Some(self.warnings.set())) {
                                    self.recheck_warnings(&[SettingChange::SystemRegistration]);
                                }
                            }
                            // Listed on native builds only. A repair that may have changed the
                            // environment makes the AI computations package probe stale: it
                            // re-runs on that tab's next show.
                            SettingsSectionId::PythonDependencies => {
                                #[cfg(not(target_arch = "wasm32"))]
                                if let Some(PythonDepsOutcome::EnvironmentChanged) =
                                    self.python_deps.show(ui, &self.ai_backend, self.ai_install_type)
                                {
                                    self.ai_probe = AiComputationsProbeState::default();
                                }
                            }
                            // Studio-only sections are never listed for the launcher
                            // surface, so `active_tab` can never hold one; render nothing.
                            SettingsSectionId::CanvasRibbon
                            | SettingsSectionId::Typesetting
                            | SettingsSectionId::Hotkeys => {
                                debug_assert!(
                                    false,
                                    "launcher settings active_tab holds studio-only section {:?}",
                                    self.active_tab
                                );
                            }
                        });
                });
            });
        }) {
            action = Some(back_action);
        }

        self.show_save_log_popup(ui, save_log_button_rect);

        let action = next_action(&mut self.queued_actions, action);
        if !self.queued_actions.is_empty() {
            // The rest is delivered on the next frames even without input.
            ui.ctx().request_repaint();
        }
        action
    }

    /// Draws the vertical tab sidebar into `ui` (whose `max_rect` is the whole sidebar column):
    /// the section tabs in a vertical scroll area, and the "Save log" button pinned below it,
    /// outside the scroll. Returns the save-log button rect, the anchor of its popup.
    fn show_sidebar(&mut self, ui: &mut Ui) -> egui::Rect {
        let column = ui.max_rect();
        let save_log_top = (column.bottom() - SAVE_LOG_BUTTON_HEIGHT).max(column.top());
        let tabs_bottom = (save_log_top - SIDEBAR_SAVE_LOG_GAP).max(column.top());
        let tabs_rect = egui::Rect::from_min_max(column.min, egui::pos2(column.right(), tabs_bottom));
        // Same horizontal inset as the scrolled tabs, so the button lines up with them.
        let save_log_rect = egui::Rect::from_min_max(egui::pos2(column.left(), save_log_top), column.max)
            .shrink2(egui::vec2(f32::from(SIDEBAR_CLIP_INSET), 0.0));

        let mut tabs_ui = ui.new_child(
            UiBuilder::new()
                .id_salt("launcher.settings.sidebar_tabs")
                .max_rect(tabs_rect)
                .layout(Layout::top_down(Align::Min)),
        );
        ScrollArea::vertical()
            .id_salt("launcher.settings.sidebar_scroll")
            .auto_shrink([false, false])
            // The scroll area clips to its inner rect INCLUDING this margin
            // (`egui-0.36.2/src/containers/scroll_area.rs:319`), which is what keeps the hover
            // expansion and the corner warning badge (they reach past the button's top-right
            // corner) from being cut off.
            .content_margin(Margin::symmetric(SIDEBAR_CLIP_INSET, SIDEBAR_CLIP_INSET))
            .show(&mut tabs_ui, |ui| {
                ui.spacing_mut().item_spacing.y = SIDEBAR_TAB_SPACING;
                // Built from the shared section registry (single source of truth for which
                // sections the launcher shows and in what order).
                for descriptor in sections_for(SettingsSurface::Launcher) {
                    let id = descriptor.id;
                    if id == SettingsSectionId::TorchUpgrade {
                        // The Torch-upgrade tab is dynamic: hidden when no AI is
                        // installed, and relabeled + highlighted by install type.
                        if let Some(label) = torch_upgrade_tab_label(self.ai_install_type) {
                            if self.ai_install_type == config::AiInstallType::Base {
                                self.show_tab_button_highlighted(ui, id, label);
                            } else {
                                self.show_tab_button(ui, id, label);
                            }
                        }
                    } else {
                        // All other sections use their static per-surface title key,
                        // resolved to the active locale at runtime (`t!` needs a literal).
                        let label = ms_i18n::resolve_key(title_key(
                            id,
                            SettingsSurface::Launcher,
                        ));
                        self.show_tab_button(ui, id, label);
                    }
                }
            });

        let mut save_log_ui = ui.new_child(
            UiBuilder::new()
                .id_salt("launcher.settings.save_log")
                .max_rect(save_log_rect)
                .layout(Layout::top_down(Align::Min)),
        );
        // One save at a time: the button stays disabled while the dialog or the copy runs.
        if self.log_save.busy() {
            save_log_ui.disable();
        }
        let response = show_two_line_button(
            &mut save_log_ui,
            t!("launcher.settings.save_log_button"),
            self.log_save.status.as_deref().unwrap_or(t!("launcher.settings.save_log_hint")),
            save_log_rect.size(),
            self.log_popup_open,
        );
        if response.clicked() {
            self.log_popup_open = !self.log_popup_open;
        }
        response.rect
    }

    fn show_tab_button(&mut self, ui: &mut Ui, tab: SettingsSectionId, label: &str) {
        self.show_tab_button_impl(ui, tab, label, false);
    }

    fn show_tab_button_highlighted(&mut self, ui: &mut Ui, tab: SettingsSectionId, label: &str) {
        self.show_tab_button_impl(ui, tab, label, true);
    }

    /// Draws one custom-painted sidebar tab, as wide as the sidebar. `highlighted` gives it
    /// the amber call-to-action look (the "upgrade to full" tab). A label wider than the tab
    /// scrolls as a marquee (`ms_widgets::paint_marquee_galley`). The section's worst settings
    /// warning, if any, is painted as a corner "!" badge after the label: paint only, the
    /// click rect is unchanged.
    fn show_tab_button_impl(
        &mut self,
        ui: &mut Ui,
        tab: SettingsSectionId,
        label: &str,
        highlighted: bool,
    ) {
        let selected = self.active_tab == tab;
        let fill = if selected {
            TAB_ACTIVE_FILL
        } else if highlighted {
            TAB_HIGHLIGHT_FILL
        } else {
            TAB_IDLE_FILL
        };
        let text_color = if selected {
            theme::TEXT_MAIN
        } else {
            theme::TEXT_MUTED
        };
        let desired_size = egui::vec2(ui.available_width(), SIDEBAR_TAB_HEIGHT);
        let (rect, response) = ui.allocate_exact_size(desired_size, Sense::click());
        let hovered = response.hovered();
        let draw_rect = if hovered {
            rect.expand(theme::BUTTON_HOVER_EXPANSION)
        } else {
            rect
        };
        ui.painter().rect(
            draw_rect,
            CornerRadius::same(10),
            fill,
            Stroke::new(
                1.0,
                if highlighted {
                    TAB_HIGHLIGHT_STROKE
                } else {
                    TAB_STROKE
                },
            ),
            egui::StrokeKind::Middle,
        );
        let galley = ui.painter().layout_no_wrap(label.to_owned(), FontId::proportional(14.0), text_color);
        paint_marquee_galley(
            ui,
            rect.shrink2(egui::vec2(TAB_LABEL_PADDING, 0.0)),
            galley,
            Align::Min,
            &MarqueeTiming::DEFAULT,
        );
        if let Some(level) = self.warnings.set().section_level(tab) {
            paint_corner_badge(ui.painter(), draw_rect, level);
        }
        if response.clicked() {
            self.active_tab = tab;
        }
    }

    fn show_save_log_popup(&mut self, ui: &mut Ui, button_rect: Option<egui::Rect>) {
        if !self.log_popup_open {
            return;
        }
        let Some(button_rect) = button_rect.filter(|rect| rect.is_finite()) else {
            self.log_popup_open = false;
            return;
        };

        const POPUP_WIDTH: f32 = 320.0;
        const POPUP_BUTTON_HEIGHT: f32 = 50.0;
        const POPUP_GAP: f32 = 8.0;

        let popup_height = POPUP_BUTTON_HEIGHT * 2.0 + POPUP_GAP + 24.0;
        let screen = ui.ctx().content_rect();
        // Left-aligned with the save-log button at the bottom of the sidebar and opened
        // above it; the popup is wider than the sidebar and extends to the right.
        let popup_x = button_rect.left()
            .clamp(screen.left() + 8.0, (screen.right() - POPUP_WIDTH - 8.0).max(screen.left() + 8.0));
        let popup_y = (button_rect.min.y - popup_height - POPUP_GAP).max(screen.top() + 8.0);
        let popup_pos = egui::pos2(popup_x, popup_y);

        let mut save_kind = None;
        let popup_response = Area::new("settings_save_log_popup".into())
            .order(Order::Foreground)
            .fixed_pos(popup_pos)
            .show(ui.ctx(), |ui| {
                Frame::new()
                    .fill(Color32::from_rgb(24, 24, 28))
                    .stroke(Stroke::new(1.0, theme::CARD_STROKE))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(egui::Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(POPUP_WIDTH);
                        ui.vertical(|ui| {
                            if show_two_line_button(
                                ui,
                                t!("launcher.settings.current_log_label"),
                                t!("launcher.settings.current_log_hint"),
                                egui::vec2(POPUP_WIDTH, POPUP_BUTTON_HEIGHT),
                                false,
                            )
                            .clicked()
                            {
                                save_kind = Some(LogKind::Current);
                            }
                            ui.add_space(POPUP_GAP);
                            if show_two_line_button(
                                ui,
                                t!("launcher.settings.previous_log_label"),
                                t!("launcher.settings.previous_log_hint"),
                                egui::vec2(POPUP_WIDTH, POPUP_BUTTON_HEIGHT),
                                false,
                            )
                            .clicked()
                            {
                                save_kind = Some(LogKind::Previous);
                            }
                        });
                    });
            });

        if let Some(kind) = save_kind {
            self.log_popup_open = false;
            self.save_log_file(kind, ui.ctx());
            return;
        }

        let clicked_outside = ui.ctx().input(|input| {
            input.pointer.any_pressed()
                && !button_rect.contains(input.pointer.interact_pos().unwrap_or_default())
                && !popup_response
                    .response
                    .rect
                    .contains(input.pointer.interact_pos().unwrap_or_default())
        });
        if clicked_outside {
            self.log_popup_open = false;
        }
    }

    /// Opens the save dialog for the selected runtime log without blocking; `poll_log_save`
    /// copies the log once a destination is chosen.
    ///
    /// Native only. The web twin reports that log export is unavailable (no OS
    /// save dialog / filesystem on web).
    #[cfg(not(target_arch = "wasm32"))]
    fn save_log_file(&mut self, kind: LogKind, ctx: &egui::Context) {
        if self.log_save.busy() {
            return;
        }
        // Checked before the dialog: without a session log there is nothing to save.
        if session_log_path(kind).is_none() {
            self.log_save.status = Some(no_session_log_status());
            return;
        }
        let label = match kind {
            LogKind::Current => "current",
            LogKind::Previous => "previous",
        };
        let timestamp = Local::now().format("%Y-%m-%d_%H-%M-%S");
        let request = FileDialogRequest::new(DialogKind::SaveFile)
            .suggested_name(format!("manhwastudio_{label}_log_{timestamp}.log"))
            .filter(t!("launcher.settings.log_files_filter"), &["log"]);
        let waker_ctx = ctx.clone();
        let dialog = file_dialog::request(request, Some(std::sync::Arc::new(move || waker_ctx.request_repaint())));
        self.log_save.status = None;
        self.log_save.dialog = Some((kind, dialog));
    }

    /// Advances the "Save log" flow: a chosen destination starts the copy worker, a cancel
    /// ends the flow silently, a dialog failure or a finished copy sets the status line.
    #[cfg(not(target_arch = "wasm32"))]
    fn poll_log_save(&mut self) {
        if let Some((kind, dialog)) = self.log_save.dialog.as_mut()
            && let Some(result) = dialog.poll()
        {
            let kind = *kind;
            self.log_save.dialog = None;
            match result {
                Ok(None) => {}
                Ok(Some(picked)) => match picked.into_save_target() {
                    Some(target) => self.spawn_log_copy(kind, target),
                    // `SaveFile` always yields `Picked::SaveTarget` (the seam's contract).
                    None => {
                        runtime_log::log_error("[launcher-settings] save-log dialog returned a result without a save target");
                        self.log_save.status = Some(t!("launcher.settings.log_save_failed_status").to_owned());
                    }
                },
                Err(err) => {
                    runtime_log::log_warn(format!("[launcher-settings] save-log dialog failed: {err:?}"));
                    self.log_save.status = Some(err.user_message());
                }
            }
        }
        if let Some(rx) = &self.log_save.copy {
            let outcome = match rx.try_recv() {
                Ok(Ok(file_name)) => tf!("launcher.settings.log_saved_status", name = file_name),
                Ok(Err(message)) => message,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    runtime_log::log_error("[launcher-settings] save-log worker ended without a result");
                    t!("launcher.settings.log_save_failed_status").to_owned()
                }
            };
            self.log_save.copy = None;
            self.log_save.status = Some(outcome);
        }
    }

    /// Copies the `kind` log into `target` on the `launcher-save-log` worker.
    #[cfg(not(target_arch = "wasm32"))]
    fn spawn_log_copy(&mut self, kind: LogKind, target: SaveTarget) {
        let Some(source_path) = session_log_path(kind) else {
            self.log_save.status = Some(no_session_log_status());
            return;
        };
        let (tx, rx) = mpsc::channel();
        let spawned = thread::Builder::new().name("launcher-save-log".to_string()).spawn(move || {
            if tx.send(copy_log_to_target(&source_path, target)).is_err() {
                runtime_log::log_warn("[launcher-settings] save-log result dropped: the settings page stopped polling");
            }
        });
        match spawned {
            Ok(_) => self.log_save.copy = Some(rx),
            Err(err) => {
                runtime_log::log_error(format!("[launcher-settings] failed to spawn the save-log worker: {err}"));
                self.log_save.status = Some(tf!("launcher.settings.log_save_error", err = err));
            }
        }
    }

    /// Web twin of `save_log_file`: no OS save dialog or filesystem on web.
    #[cfg(target_arch = "wasm32")]
    fn save_log_file(&mut self, _kind: LogKind, _ctx: &egui::Context) {
        runtime_log::log_error("Сохранение лога недоступно в веб-версии.".to_string());
    }

    fn show_ai_computations_tab(&mut self, ui: &mut Ui) -> Option<PageNavAction> {
        self.ensure_ai_probe_started(ui);
        let action = self.poll_ai_probe(ui);

        ui.horizontal(|ui| {
            ui.label(theme::status(
                t!("launcher.settings.ai_check_hint"),
                theme::TEXT_MUTED,
            ));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let enabled = !matches!(self.ai_probe.status, AiProbeStatus::Running);
                if theme::launcher_button(ui, t!("launcher.common.refresh_button"), Vec2::new(112.0, 34.0), enabled).clicked()
                {
                    self.start_ai_probe(ui);
                }
            });
        });

        ui.add_space(12.0);
        match &self.ai_probe.status {
            AiProbeStatus::Idle | AiProbeStatus::Running => {
                self.show_ai_package_card(ui, "PyTorch", AiPackageStatusView::Checking);
                ui.add_space(10.0);
                self.show_ai_package_card(ui, "ONNX Runtime", AiPackageStatusView::Checking);
            }
            AiProbeStatus::Ready(report) => {
                self.show_ai_package_card(ui, "PyTorch", AiPackageStatusView::Torch(&report.torch));
                ui.add_space(10.0);
                self.show_ai_package_card(
                    ui,
                    "ONNX Runtime",
                    AiPackageStatusView::OnnxRuntime(&report.onnxruntime),
                );
            }
            AiProbeStatus::Error(message) => {
                ui.label(theme::status(message, STATUS_ERROR));
            }
        }

        ui.add_space(28.0);
        ui.separator();
        ui.add_space(220.0);
        action
    }

    fn ensure_ai_probe_started(&mut self, ui: &Ui) {
        if matches!(self.ai_probe.status, AiProbeStatus::Idle) {
            self.start_ai_probe(ui);
        }
    }

    /// Starts the probe (`spawn_ai_computations_probe`) and a relay thread that waits for its
    /// report and reconciles the saved install type with it (`update_ai_install_type_from_probe`:
    /// a `user_config` read and write, so never on the GUI thread). A probe that ends without
    /// a report leaves the relay channel closed (`ai_env_no_response`); a refused relay thread
    /// is logged and shown as the probe's error.
    fn start_ai_probe(&mut self, ui: &Ui) {
        let probe_rx = spawn_ai_computations_probe(config::program_dir());
        let (tx, rx) = mpsc::channel();
        let spawned = thread::Builder::new().name("launcher-ai-probe-apply".to_string()).spawn(move || {
            // `Err` here means the probe ended without a report: dropping `tx` unsent closes the
            // channel, which the GUI reports as `ai_env_no_response`.
            let Ok(result) = probe_rx.recv() else {
                runtime_log::log_warn("[launcher-settings] AI computations probe ended without a report");
                return;
            };
            let outcome = result.map(|report| AiProbeOutcome {
                install_type_upgrade: update_ai_install_type_from_probe(&report),
                report,
            });
            if tx.send(outcome).is_err() {
                runtime_log::log_info("[launcher-settings] AI computations probe result dropped: the page no longer waits for it");
            }
        });
        match spawned {
            Ok(_detached) => {
                self.ai_probe.status = AiProbeStatus::Running;
                self.ai_probe.rx = Some(rx);
            }
            Err(err) => {
                runtime_log::log_error(format!("[launcher-settings] could not start the AI probe relay thread: {err}"));
                self.ai_probe.status = AiProbeStatus::Error(tf!("ai_install.probe_spawn_error", err = err));
                self.ai_probe.rx = None;
            }
        }
        ui.ctx().request_repaint();
    }

    fn poll_ai_probe(&mut self, ui: &Ui) -> Option<PageNavAction> {
        let rx = self.ai_probe.rx.take()?;

        let mut action = None;
        match rx.try_recv() {
            Ok(Ok(AiProbeOutcome { report, install_type_upgrade })) => {
                action = install_type_upgrade.map(PageNavAction::AiInstallTypeChanged);
                self.ai_probe.status = AiProbeStatus::Ready(report);
                ui.ctx().request_repaint();
            }
            Ok(Err(err)) => {
                runtime_log::log_error(format!(
                    "[launcher-settings] AI computations probe failed: {err}"
                ));
                self.ai_probe.status = AiProbeStatus::Error(err);
                ui.ctx().request_repaint();
            }
            Err(mpsc::TryRecvError::Empty) => {
                self.ai_probe.rx = Some(rx);
                ui.ctx().request_repaint();
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.ai_probe.status = AiProbeStatus::Error(
                    t!("launcher.settings.ai_env_no_response").to_string(),
                );
                ui.ctx().request_repaint();
            }
        }
        action
    }

    fn show_ai_package_card(&self, ui: &mut Ui, title: &str, status: AiPackageStatusView<'_>) {
        Frame::new()
            .fill(Color32::from_rgba_premultiplied(12, 12, 16, 168))
            .stroke(Stroke::new(1.0, theme::BUTTON_STROKE))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(egui::Margin::same(14))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(title)
                            .size(18.0)
                            .strong()
                            .color(theme::TEXT_MAIN),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| match status {
                        AiPackageStatusView::Checking => {
                            ui.label(theme::status(t!("launcher.settings.checking_status"), theme::TEXT_MUTED));
                        }
                        AiPackageStatusView::Torch(package)
                        | AiPackageStatusView::OnnxRuntime(package) => {
                            self.show_ai_package_version(ui, package);
                        }
                    });
                });
                ui.add_space(8.0);
                match status {
                    AiPackageStatusView::Checking => {
                        ui.label(theme::status(
                            t!("launcher.settings.compiled_support_checking"),
                            theme::TEXT_MUTED,
                        ));
                    }
                    AiPackageStatusView::Torch(package) => {
                        self.show_ai_package_support(ui, package.support.as_slice());
                    }
                    AiPackageStatusView::OnnxRuntime(package) => {
                        self.show_ai_package_support(ui, package.providers.as_slice());
                    }
                }
            });
    }

    fn show_ai_package_version(&self, ui: &mut Ui, package: &AiPackageProbe) {
        if package.installed {
            let label = package.version.as_deref().unwrap_or(t!("launcher.settings.version_unknown"));
            let color = if package.import_error.is_some() {
                STATUS_ERROR
            } else {
                theme::TEXT_MAIN
            };
            let response = ui.label(theme::status(label, color));
            if let Some(import_error) = &package.import_error {
                response.on_hover_text(import_error);
            }
        } else {
            ui.label(theme::status(t!("launcher.settings.not_installed"), STATUS_ERROR));
        }
    }

    fn show_ai_package_support(&self, ui: &mut Ui, values: &[String]) {
        let support_text = if values.is_empty() {
            t!("launcher.settings.not_determined_neuter").to_string()
        } else {
            values.join(", ")
        };
        ui.label(theme::status(
            &tf!("launcher.settings.compiled_support_status", support_text = support_text),
            theme::TEXT_MUTED,
        ));
    }

    /// Renders the PyTorch upgrade tab and drives the installer worker.
    ///
    /// Native only. The web twin renders an "unavailable on web" notice because
    /// the desktop installer subsystem is compiled out on wasm.
    #[cfg(not(target_arch = "wasm32"))]
    fn show_torch_upgrade_tab(&mut self, ui: &mut Ui) -> Option<PageNavAction> {
        self.poll_torch_upgrade(ui);
        let action = self
            .torch_upgrade
            .pending_ai_install_type_action
            .take()
            .map(PageNavAction::AiInstallTypeChanged);
        let installing_full_dependencies = self.ai_install_type == config::AiInstallType::Base;

        let description = if installing_full_dependencies {
            t!("launcher.settings.pytorch_choose_wheel_hint")
        } else {
            t!("launcher.settings.pytorch_choose_other_hint")
        };
        ui.label(theme::status(description, theme::TEXT_MUTED));
        ui.add_space(12.0);

        match self.torch_upgrade.status.clone() {
            TorchUpgradeStatus::Idle => {
                if theme::launcher_button(
                    ui,
                    t!("launcher.settings.check_pytorch_versions_button"),
                    Vec2::new(300.0, 36.0),
                    true,
                )
                .clicked()
                {
                    self.start_torch_upgrade_preflight(ui);
                }
            }
            TorchUpgradeStatus::Preparing => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(theme::status(
                        t!("launcher.settings.checking_gpu_status"),
                        theme::TEXT_MUTED,
                    ));
                });
            }
            TorchUpgradeStatus::Choice(_) => {
                // Another environment job (a dependencies repair) holds the slot: the choice stays
                // visible but cannot be confirmed until it ends; re-checked once a second.
                let busy = running_env_job();
                if let Some(running) = busy {
                    ui.label(theme::status(&env_maintenance::busy_message(EnvJobBusy { running }), STATUS_ERROR));
                    ui.ctx().request_repaint_after(std::time::Duration::from_secs(1));
                }
                // The surrounding match reads a per-frame clone of the status; draw the live
                // state so the user's pick persists across frames.
                let confirmed = ui
                    .add_enabled_ui(busy.is_none(), |ui| {
                        if let TorchUpgradeStatus::Choice(choice) = &mut self.torch_upgrade.status {
                            draw_torch_choice(ui, choice, t!("launcher.settings.install_pytorch_button"))
                        } else {
                            None
                        }
                    })
                    .inner;
                if let Some(selection) = confirmed {
                    self.start_torch_upgrade_install(ui, selection, installing_full_dependencies);
                }
            }
            TorchUpgradeStatus::Running => {
                self.torch_upgrade.console.draw(ui, TORCH_CONSOLE_ID);
            }
            TorchUpgradeStatus::Completed => {
                ui.label(theme::status(t!("launcher.settings.install_complete"), theme::TEXT_MAIN));
                self.torch_upgrade.console.draw(ui, TORCH_CONSOLE_ID);
                ui.add_space(8.0);
                if theme::launcher_button(ui, t!("launcher.settings.choose_other_version_button"), Vec2::new(230.0, 34.0), true)
                    .clicked()
                {
                    self.start_torch_upgrade_preflight(ui);
                }
            }
            TorchUpgradeStatus::Error(message) => {
                ui.label(theme::status(&message, STATUS_ERROR));
                self.torch_upgrade.console.draw(ui, TORCH_CONSOLE_ID);
                ui.add_space(8.0);
                if theme::launcher_button(ui, t!("launcher.settings.retry_button"), Vec2::new(140.0, 34.0), true).clicked()
                {
                    self.start_torch_upgrade_preflight(ui);
                }
            }
        }

        action
    }

    /// Web twin of `show_torch_upgrade_tab`: the desktop installer that performs
    /// PyTorch upgrades has no web counterpart.
    #[cfg(target_arch = "wasm32")]
    fn show_torch_upgrade_tab(&mut self, ui: &mut Ui) -> Option<PageNavAction> {
        ui.label(theme::status(
            t!("launcher.settings.pytorch_web_unsupported"),
            theme::TEXT_MUTED,
        ));
        None
    }

    /// Starts the `launcher-torch-upgrade-preflight` worker (GPU / driver probes). A refused
    /// thread is logged and shown as the tab's error.
    #[cfg(not(target_arch = "wasm32"))]
    fn start_torch_upgrade_preflight(&mut self, ui: &Ui) {
        let (tx, rx) = mpsc::channel();
        let spawned = thread::Builder::new()
            .name("launcher-torch-upgrade-preflight".to_string())
            .spawn(move || {
                if tx.send(InstallEvent::TorchPreflightReady(detect_torch_preflight())).is_err() {
                    runtime_log::log_info("[launcher-torch] preflight result dropped: the tab no longer waits for it");
                }
            });
        let console = InstallProgressView::new(t!("launcher.settings.stage_check_gpu"), t!("launcher.settings.stage_prepare_pytorch_choice"));
        let (status, rx) = match spawned {
            Ok(_detached) => (TorchUpgradeStatus::Preparing, Some(rx)),
            Err(err) => {
                runtime_log::log_error(format!("[launcher-torch] could not start the preflight worker: {err}"));
                (TorchUpgradeStatus::Error(tf!("launcher.settings.torch_preflight_start_error", err = err)), None)
            }
        };
        self.torch_upgrade = TorchUpgradeState { status, rx, job: None, pending_ai_install_type_action: None, console };
        ui.ctx().request_repaint();
    }

    /// Starts the install as an environment job (`env_maintenance`: slot here, backend lease on
    /// the job thread). A busy slot or a refused thread becomes the tab's error; nothing runs.
    #[cfg(not(target_arch = "wasm32"))]
    fn start_torch_upgrade_install(
        &mut self,
        ui: &Ui,
        selection: TorchInstallSelection,
        install_full_dependencies: bool,
    ) {
        let (tx, rx) = mpsc::channel();
        let root_dir = config::program_dir();
        let started = env_maintenance::start_env_job(
            EnvJobKind::TorchUpgrade,
            &self.ai_backend,
            "launcher-torch-upgrade-install",
            ui.ctx().clone(),
            // A Base install is persisted as Full here, on the job thread, so the config write
            // never runs on the GUI thread; the job's `Ok` means installed AND persisted.
            move |job| {
                run_torch_upgrade_worker(root_dir, selection, install_full_dependencies, job, &tx)?;
                if install_full_dependencies {
                    persist_full_install_type_after_upgrade()?;
                }
                Ok(())
            },
        );
        let upgrade = &mut self.torch_upgrade;
        upgrade.pending_ai_install_type_action = None;
        upgrade.console = InstallProgressView::new(t!("launcher.settings.stage_start_pytorch_install"), t!("launcher.settings.stage_install_started"));
        match started {
            Ok(job) => {
                upgrade.status = TorchUpgradeStatus::Running;
                upgrade.rx = Some(rx);
                upgrade.job = Some(job);
            }
            // Logged where it arose (the slot's busy warning, the spawn error).
            Err(err) => {
                upgrade.status = TorchUpgradeStatus::Error(err.user_message());
                upgrade.rx = None;
                upgrade.job = None;
            }
        }
        ui.ctx().request_repaint();
    }

    /// Applies the preflight answer, the install's progress and the install job's end. A worker
    /// that ended without answering (preflight or install) becomes an error, never a tab stuck
    /// in Preparing / Running.
    #[cfg(not(target_arch = "wasm32"))]
    fn poll_torch_upgrade(&mut self, ui: &Ui) {
        if self.torch_upgrade.rx.is_none() && self.torch_upgrade.job.is_none() {
            return;
        }
        // The job's answer is read BEFORE the events are drained: the worker sent every event
        // before it answered, so the drain below sees all of them.
        let finished = match self.torch_upgrade.job.as_ref().map(EnvJobHandle::poll) {
            Some(EnvJobPoll::Finished(result)) => Some(result),
            Some(EnvJobPoll::Running) | None => None,
        };
        self.drain_torch_upgrade_events();
        if let Some(result) = finished {
            self.torch_upgrade.job = None;
            self.torch_upgrade.rx = None;
            match result {
                Ok(Ok(())) => self.finish_torch_upgrade(),
                Ok(Err(message)) => self.torch_upgrade.status = TorchUpgradeStatus::Error(message),
                Err(err) => self.torch_upgrade.status = TorchUpgradeStatus::Error(err.user_message()),
            }
        }
        ui.ctx().request_repaint();
    }

    /// Drains the preflight / progress channel into the console and the preflight choice. The
    /// channel closes when its worker ends; only in `Preparing` is that a lost preflight.
    #[cfg(not(target_arch = "wasm32"))]
    fn drain_torch_upgrade_events(&mut self) {
        let Some(rx) = self.torch_upgrade.rx.take() else {
            return;
        };
        loop {
            let event = match rx.try_recv() {
                Ok(event) => event,
                Err(mpsc::TryRecvError::Empty) => {
                    self.torch_upgrade.rx = Some(rx);
                    break;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    if matches!(self.torch_upgrade.status, TorchUpgradeStatus::Preparing) {
                        runtime_log::log_error("[launcher-torch] the preflight worker ended without a result");
                        self.torch_upgrade.status = TorchUpgradeStatus::Error(t!("launcher.settings.torch_preflight_lost_error").to_string());
                    }
                    break;
                }
            };
            match self.torch_upgrade.console.apply(event) {
                None => {}
                Some(InstallEvent::TorchPreflightReady(TorchPreflightResult::Skip { reason })) => {
                    self.torch_upgrade.console.push_line(format!("[PyTorch] {reason}"));
                    self.torch_upgrade.status = TorchUpgradeStatus::Choice(TorchChoiceState::new(TorchChoicePrompt {
                        options: Vec::new(),
                        recommended_index: 0,
                        summary: reason,
                    }));
                    break;
                }
                Some(InstallEvent::TorchPreflightReady(TorchPreflightResult::Choose(prompt))) => {
                    self.torch_upgrade.console.set_overall_label(prompt.summary.clone());
                    self.torch_upgrade.status = TorchUpgradeStatus::Choice(TorchChoiceState::new(prompt));
                    break;
                }
                // The install answers through its environment job, never on this channel.
                Some(InstallEvent::Finished(result)) => {
                    runtime_log::log_warn(format!("[launcher-torch] unexpected Finished event ignored: {result:?}"));
                }
                // `apply` keeps every progress event.
                Some(InstallEvent::Step(_) | InstallEvent::ConsoleLine(_) | InstallEvent::Progress { .. }) => {}
            }
        }
    }

    /// A successful install: a `Base` install becomes `Full` (already persisted by the install
    /// job, see `start_torch_upgrade_install`; a failed persist arrived as the job's error), is
    /// reported to the launcher, and the tab shows Completed.
    #[cfg(not(target_arch = "wasm32"))]
    fn finish_torch_upgrade(&mut self) {
        if self.ai_install_type == config::AiInstallType::Base {
            self.ai_install_type = config::AiInstallType::Full;
            self.torch_upgrade.pending_ai_install_type_action = Some(config::AiInstallType::Full);
        }
        self.torch_upgrade.status = TorchUpgradeStatus::Completed;
        self.torch_upgrade.console.complete();
    }

    /// Decides whether the Python console is laid out pinned to the content column of height
    /// `content_height` (true) or inside the column scroll (false, a window too short for
    /// `CONSOLE_MIN_HEIGHT` plus the bottom block). Logs each change of the decision once.
    #[cfg(not(target_arch = "wasm32"))]
    fn python_console_layout_pinned(&mut self, content_height: f32) -> bool {
        let pinned = python_console_fits_pinned(content_height);
        if self.python_console.last_layout_pinned != Some(pinned) {
            self.python_console.last_layout_pinned = Some(pinned);
            if pinned {
                runtime_log::log_info(format!(
                    "[launcher-settings] python console pinned to the content column (height {content_height:.0} pt)"
                ));
            } else {
                runtime_log::log_info(format!(
                    "[launcher-settings] python console falls back to the scrolled layout: content height {content_height:.0} pt < {:.0} pt needed",
                    CONSOLE_MIN_HEIGHT + CONSOLE_BOTTOM_BLOCK_RESERVE
                ));
            }
        }
        pinned
    }

    /// Web twin: the web notice is a single label, it always stays in the column scroll.
    #[cfg(target_arch = "wasm32")]
    fn python_console_layout_pinned(&mut self, _content_height: f32) -> bool {
        false
    }

    /// Short-window fallback inside the content column scroll: the console layout gets a fixed
    /// block just tall enough for its minimum output frame plus the bottom block.
    #[cfg(not(target_arch = "wasm32"))]
    fn show_python_environment_tab_scrolled(&mut self, ui: &mut Ui) {
        let block_size = egui::vec2(ui.available_width(), CONSOLE_MIN_HEIGHT + CONSOLE_BOTTOM_BLOCK_RESERVE);
        // The child's max rect is exactly the block; the console layout claims all of it.
        ui.allocate_ui_with_layout(block_size, Layout::top_down(Align::Min), |ui| {
            self.show_python_environment_tab(ui);
        });
    }

    /// Web twin: the notice needs no fixed block.
    #[cfg(target_arch = "wasm32")]
    fn show_python_environment_tab_scrolled(&mut self, ui: &mut Ui) {
        self.show_python_environment_tab(ui);
    }

    /// Renders the interactive Python-environment console tab into the whole available rect
    /// of `ui`: the hint line, the command row and the Start / Stop row with its notice are laid
    /// out bottom-up (pinned to the bottom), the output frame fills the remaining height and
    /// scrolls its text inside, sticking to the bottom. The command row accepts input only
    /// while a session's shell runs.
    ///
    /// Native only: it spawns and talks to an OS shell. The web twin renders an
    /// "unavailable on web" notice.
    #[cfg(not(target_arch = "wasm32"))]
    fn show_python_environment_tab(&mut self, ui: &mut Ui) {
        self.poll_python_console(ui);
        let shell_running = self.python_console.session.as_ref().is_some_and(|session| session.is_started() && !session.is_stopping());

        let area = ui.available_rect_before_wrap();
        let mut bottom_ui = ui.new_child(
            UiBuilder::new()
                .id_salt("launcher.settings.console_bottom")
                .max_rect(area)
                .layout(Layout::bottom_up(Align::Min)),
        );
        bottom_ui.label(theme::footer(
            t!("launcher.settings.console_enter_hint"),
        ));
        bottom_ui.add_space(6.0);
        let row_size = egui::vec2(bottom_ui.available_width(), CONSOLE_INPUT_ROW_HEIGHT);
        bottom_ui.allocate_ui_with_layout(row_size, Layout::left_to_right(Align::Center), |ui| {
            let input_width = (ui.available_width() - 112.0).max(260.0);
            let response = ui.add_enabled_ui(shell_running, |ui| {
                ui.add_sized(
                [input_width, CONSOLE_INPUT_ROW_HEIGHT],
                TextEdit::multiline(&mut self.python_console.input)
                    .id_salt("launcher.settings.console_input")
                    .desired_rows(CONSOLE_INPUT_ROWS)
                    .font(TextStyle::Monospace)
                    .hint_text(t!("launcher.settings.console_command_placeholder")),
                )
            })
            .inner;
            let submit_from_button =
                theme::launcher_button(ui, t!("launcher.settings.console_send_button"), egui::vec2(100.0, 40.0), shell_running).clicked();
            let submit_from_key = shell_running
                && response.has_focus()
                && ui.input(|input| {
                    input.key_pressed(Key::Enter)
                        && !input.modifiers.ctrl
                        && !input.modifiers.command
                        && !input.modifiers.alt
                });
            if submit_from_key {
                trim_single_trailing_newline(&mut self.python_console.input);
            }
            if submit_from_button || submit_from_key {
                self.submit_python_console_command(ui);
                response.request_focus();
            }
        });
        bottom_ui.add_space(10.0);
        self.draw_python_console_controls(&mut bottom_ui);
        bottom_ui.add_space(12.0);

        // Whatever the bottom block left above it is the output frame. If the area is shorter
        // than the bottom block (only possible below the fallback threshold, where the caller
        // gives a fixed block), the frame collapses to the top edge instead of inverting.
        let output_bottom = bottom_ui.available_rect_before_wrap().bottom().clamp(area.top(), area.bottom());
        let output_rect = egui::Rect::from_min_max(area.min, egui::pos2(area.right(), output_bottom));
        let mut output_ui = ui.new_child(
            UiBuilder::new()
                .id_salt("launcher.settings.console_output")
                .max_rect(output_rect)
                .layout(Layout::top_down(Align::Min)),
        );
        Frame::new()
            .fill(Color32::from_rgba_premultiplied(12, 12, 16, 168))
            .stroke(Stroke::new(1.0, theme::BUTTON_STROKE))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(egui::Margin::same(14))
            .show(&mut output_ui, |ui| {
                let console_text_width = ui.available_width();
                // `auto_shrink(false)` makes the scroll viewport fill the frame's inner rect,
                // i.e. the whole remaining height.
                ScrollArea::vertical()
                    .id_salt("launcher.settings.console_output_scroll")
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_width(console_text_width);
                        ui.add(egui::Label::new(console_output_layout_job(
                            ui,
                            self.python_console.output.as_str(),
                            console_text_width,
                        )));
                    });
            });
        // The children do not move the parent's cursor; claim the whole area.
        ui.advance_cursor_after_rect(area);
    }

    /// Web twin of `show_python_environment_tab`: no OS shell exists on web.
    #[cfg(target_arch = "wasm32")]
    fn show_python_environment_tab(&mut self, ui: &mut Ui) {
        ui.label(theme::status(
            t!("launcher.settings.console_web_unsupported"),
            theme::TEXT_MUTED,
        ));
    }

    /// The Start / Stop row of the console (button plus the notice that the AI backend is
    /// stopped while the console runs) and the last refusal, drawn into the bottom-up block
    /// (added bottom first, so the error line sits under the notice and the button above).
    #[cfg(not(target_arch = "wasm32"))]
    fn draw_python_console_controls(&mut self, ui: &mut Ui) {
        if let Some(error) = &self.python_console.error {
            ui.label(theme::status(error, STATUS_ERROR));
        }
        ui.label(theme::footer(t!("launcher.settings.console_backend_stopped_hint")));
        ui.add_space(6.0);
        let stopping = self.python_console.session.as_ref().is_some_and(ConsoleSession::is_stopping);
        let (label, start) = match &self.python_console.session {
            None => (t!("launcher.settings.console_start_button"), true),
            Some(_) => (t!("launcher.settings.console_stop_button"), false),
        };
        let row_size = egui::vec2(ui.available_width(), 40.0);
        let clicked = ui
            .allocate_ui_with_layout(row_size, Layout::left_to_right(Align::Center), |ui| {
                theme::launcher_button(ui, label, egui::vec2(180.0, 40.0), !stopping).clicked()
            })
            .inner;
        if clicked {
            if start {
                self.start_python_console(ui);
            } else if let Some(session) = self.python_console.session.as_mut() {
                runtime_log::log_info("[launcher-settings] python console stop requested");
                session.stop();
                ui.ctx().request_repaint();
            }
        }
    }

    /// Starts a console session as an environment job: a busy slot (another job changes the
    /// environment) is refused here with that job's name and nothing starts; otherwise the
    /// job thread takes the backend lease and then spawns the shell. Never blocks.
    #[cfg(not(target_arch = "wasm32"))]
    fn start_python_console(&mut self, ui: &Ui) {
        self.python_console.error = None;
        let app_dir = config::program_dir();
        match ConsoleSession::start(&self.ai_backend, ui.ctx().clone(), move |event_tx| PythonConsoleRuntime::spawn(app_dir, event_tx)) {
            Ok(session) => {
                runtime_log::log_info("[launcher-settings] python console session started (waiting for the backend lease)");
                self.python_console.output.push_str(t!("launcher.settings.console_starting_status"));
                self.python_console.session = Some(session);
            }
            // Logged where it arose (the slot's busy warning, the spawn error).
            Err(err) => self.python_console.error = Some(err.user_message()),
        }
        ui.ctx().request_repaint();
    }

    /// Appends the session's output and, once it ended, its end line; the ended session is
    /// dropped (its lease and slot are already released when the end is visible).
    #[cfg(not(target_arch = "wasm32"))]
    fn poll_python_console(&mut self, ui: &Ui) {
        let Some(session) = self.python_console.session.as_mut() else {
            return;
        };
        let output = &mut self.python_console.output;
        let mut received_any = false;
        let polled = session.poll(|text| {
            received_any = true;
            output.push_str(text);
        });
        if let ConsoleSessionPoll::Finished(end) = polled {
            self.python_console.session = None;
            received_any = true;
            match end {
                Ok(ConsoleSessionEnd::Cancelled | ConsoleSessionEnd::Stopped) => output.push_str(t!("launcher.settings.console_stopped_status")),
                Ok(ConsoleSessionEnd::StartFailed(err)) => output.push_str(&tf!("launcher.settings.console_start_error", err = err)),
                Ok(ConsoleSessionEnd::Exited(status)) => output.push_str(&tf!("launcher.settings.shell_finished_status", status = status)),
                Ok(ConsoleSessionEnd::WaitFailed(err)) => output.push_str(&tf!("launcher.settings.shell_status_error", err = err)),
                // The lease was refused or the job thread died: the shell never ran or is gone.
                Err(err) => self.python_console.error = Some(err.user_message()),
            }
        }
        if received_any {
            ui.ctx().request_repaint();
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn submit_python_console_command(&mut self, ui: &Ui) {
        let command = self.python_console.input.trim_end().to_string();
        self.python_console.input.clear();
        if command.is_empty() {
            return;
        }

        self.python_console
            .output
            .push_str(&format!("> {command}\n"));

        let Some(session) = self.python_console.session.as_ref().filter(|session| session.is_started()) else {
            self.python_console
                .output
                .push_str(t!("launcher.settings.shell_not_started"));
            return;
        };
        if let Err(err) = session.send(command) {
            self.python_console
                .output
                .push_str(&tf!("launcher.settings.shell_send_error", err = err));
            runtime_log::log_error(format!(
                "[launcher-settings] failed to send python console command: {err}"
            ));
        } else {
            ui.ctx().request_repaint();
        }
    }

}

/// This process's own log file of `kind`: the slot's `last*.log` / `previous*.log`
/// (`ms_log::runtime_log::session_log_files`; a second running process has its own pair, so it
/// saves ITS logs, never the first process's). `None` when the session log was never started.
#[cfg(not(target_arch = "wasm32"))]
fn session_log_path(kind: LogKind) -> Option<PathBuf> {
    let files = runtime_log::session_log_files()?;
    Some(match kind {
        LogKind::Current => files.last.clone(),
        LogKind::Previous => files.previous.clone(),
    })
}

/// The status shown (and the line logged) when "Save log" finds no session log.
#[cfg(not(target_arch = "wasm32"))]
fn no_session_log_status() -> String {
    runtime_log::log_warn("[launcher-settings] save log: the session log was never started, nothing to save");
    t!("launcher.settings.log_not_started_error").to_owned()
}

/// Copies the log at `source` to `target`'s write path, then commits the target (only after
/// the complete copy). Returns the saved file name, or the localized error status; both
/// outcomes are logged with the paths. Blocking: worker only.
#[cfg(not(target_arch = "wasm32"))]
fn copy_log_to_target(source: &Path, target: SaveTarget) -> Result<String, String> {
    let write_path = target.write_path().to_path_buf();
    let display_name = target.display_name().to_owned();
    if let Err(err) = std::fs::copy(source, &write_path) {
        runtime_log::log_error(format!(
            "[launcher-settings] failed to save '{}' log to '{}': {err}",
            source.display(),
            write_path.display()
        ));
        return Err(tf!("launcher.settings.log_save_error", err = err));
    }
    if let Err(err) = target.commit() {
        runtime_log::log_error(format!(
            "[launcher-settings] failed to commit saved log '{}': {err:?}",
            write_path.display()
        ));
        return Err(tf!("launcher.settings.log_save_error", err = err.user_message()));
    }
    runtime_log::log_info(format!(
        "[launcher-settings] saved '{}' log to '{}'",
        source.display(),
        write_path.display()
    ));
    Ok(display_name)
}

fn show_two_line_button(
    ui: &mut Ui,
    title: &str,
    subtitle: &str,
    size: Vec2,
    active: bool,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let hovered = response.hovered();
    let fill = if active { TAB_ACTIVE_FILL } else { TAB_IDLE_FILL };
    let draw_rect = if hovered {
        rect.expand(theme::BUTTON_HOVER_EXPANSION)
    } else {
        rect
    };
    ui.painter().rect(
        draw_rect,
        CornerRadius::same(10),
        fill,
        Stroke::new(1.0, TAB_STROKE),
        egui::StrokeKind::Middle,
    );
    // Each line is centred when it fits and scrolls as a marquee when it does not (the
    // save-log hint is longer than the sidebar is wide in some locales).
    let text_rect = rect.shrink2(egui::vec2(TAB_LABEL_PADDING, 0.0));
    let center_y = rect.center().y;
    for (text, size, color, line_center_y) in [
        (title, 14.0, theme::TEXT_MAIN, center_y - 9.0),
        (subtitle, 11.0, theme::TEXT_MUTED, center_y + 9.0),
    ] {
        let galley = ui.painter().layout_no_wrap(text.to_owned(), FontId::proportional(size), color);
        let line_rect = egui::Rect::from_center_size(
            egui::pos2(text_rect.center().x, line_center_y),
            egui::vec2(text_rect.width(), galley.size().y),
        );
        paint_marquee_galley(ui, line_rect, galley, Align::Center, &MarqueeTiming::DEFAULT);
    }
    response
}

// Console text layout is only used by the native Python-console tab.
#[cfg(not(target_arch = "wasm32"))]
fn console_output_layout_job(ui: &Ui, output: &str, wrap_width: f32) -> egui::text::LayoutJob {
    let font_id = TextStyle::Monospace.resolve(ui.style());
    let mut job = egui::text::LayoutJob::simple(
        output.to_string(),
        font_id,
        theme::TEXT_MAIN,
        wrap_width.max(1.0),
    );
    job.wrap.break_anywhere = true;
    job
}

#[cfg(not(target_arch = "wasm32"))]
impl PythonConsoleRuntime {
    /// Starts the shell in `app_dir` with its I/O threads (output and I/O errors go to
    /// `event_tx`) and queues the bootstrap (UTF-8, cd, environment activation). Blocking
    /// (process spawn, environment detection): runs on the console session's job thread. A
    /// shell started but not bootstrapped is killed and reaped before the error returns.
    ///
    /// # Errors
    /// The localized reason the shell could not be started or bootstrapped.
    fn spawn(app_dir: PathBuf, event_tx: Sender<PythonConsoleEvent>) -> Result<Self, String> {
        let mut command = build_python_console_shell_command();
        apply_hidden_process_flags(&mut command);
        command
            .current_dir(&app_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut tree = ShellTree::spawn(command)
            .map_err(|err| tf!("launcher.settings.shell_start_env_error", err = err))?;
        // `Stdio::piped()` above makes all three present; still answered as an error, after
        // the shell is ended, so a missing pipe never leaves a running shell behind.
        let pipes = match tree.take_stdio() {
            (Some(stdin), Some(stdout), Some(stderr)) => Ok((stdin, stdout, stderr)),
            (None, _, _) => Err(t!("launcher.settings.shell_no_stdin").to_string()),
            (_, None, _) => Err(t!("launcher.settings.shell_no_stdout").to_string()),
            (_, _, None) => Err(t!("launcher.settings.shell_no_stderr").to_string()),
        };
        let (command_tx, command_rx) = mpsc::channel::<String>();
        let runtime = Self { tree, command_tx };
        let (stdin, stdout, stderr) = match pipes {
            Ok(pipes) => pipes,
            Err(err) => {
                let status = runtime.end_tree();
                runtime_log::log_info(format!("[launcher-settings] python console shell ended after a missing pipe: {status}"));
                return Err(err);
            }
        };

        spawn_console_writer_thread(stdin, command_rx, event_tx.clone());
        spawn_console_reader_thread(stdout, event_tx.clone(), false);
        spawn_console_reader_thread(stderr, event_tx, true);

        if let Err(err) = runtime.bootstrap(app_dir) {
            let status = runtime.end_tree();
            runtime_log::log_info(format!("[launcher-settings] python console shell ended after a failed bootstrap: {status}"));
            return Err(err);
        }
        Ok(runtime)
    }

    fn bootstrap(&self, app_dir: PathBuf) -> Result<(), String> {
        self.send_command(configure_shell_encoding_command())?;
        self.send_command(change_directory_command(&app_dir))?;
        match python_manager::detect_python_environment(&app_dir) {
            Ok(environment) => {
                runtime_log::log_info(format!(
                    "[launcher-settings] activating python environment in '{}'",
                    app_dir.display()
                ));
                for command in
                    python_manager::activation_commands(&environment, python_shell_kind())
                {
                    self.send_command(command)?;
                }
                self.send_command(python_manager::configure_pip_fallback_command(
                    python_shell_kind(),
                ))?;
                self.send_command(python_manager::python_ready_probe_command(
                    python_shell_kind(),
                ))?;
            }
            Err(err) => {
                runtime_log::log_warn(format!(
                    "[launcher-settings] python environment not found for console: {err}"
                ));
                self.send_command(shell_echo_command(&tf!("launcher.settings.python_env_not_found_error", err = err)))?;
            }
        }
        Ok(())
    }

    fn send_command(&self, command: String) -> Result<(), String> {
        self.command_tx
            .send(command)
            .map_err(|err| tf!("launcher.settings.shell_channel_closed_error", err = err))
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl ConsoleShell for PythonConsoleRuntime {
    fn send(&self, command: String) -> Result<(), String> {
        self.send_command(command)
    }

    fn has_exited(&mut self) -> Result<bool, String> {
        self.tree.has_exited()
    }

    fn end_tree(self) -> String {
        // Runs on the session's job thread; bounded (see `ShellTree::end`).
        self.tree.end()
    }

    fn killer(&self) -> Option<TreeKiller> {
        Some(self.tree.killer())
    }
}

/// Writes `install_type` to `user_config` (`General.ai_install_type`). Blocking document I/O:
/// call it only off the GUI thread.
///
/// # Errors
/// The config load or write failure.
#[cfg(not(target_arch = "wasm32"))]
fn persist_ai_install_type(install_type: config::AiInstallType) -> anyhow::Result<()> {
    let mut cfg = config::load_user_config()?;
    cfg.set_path(
        &["General", config::GENERAL_AI_INSTALL_TYPE_KEY],
        Value::String(install_type.as_str().to_string()),
    )?;
    Ok(())
}

/// The Torch-upgrade job's last step after a Base -> Full install: persists `Full`, logging a
/// failure with its cause. Runs on the job thread.
///
/// # Errors
/// The localized `install_saved_full_error` message, which the tab shows as its error.
#[cfg(not(target_arch = "wasm32"))]
fn persist_full_install_type_after_upgrade() -> Result<(), String> {
    persist_ai_install_type(config::AiInstallType::Full).map_err(|err| {
        runtime_log::log_error(format!(
            "[launcher-torch] PyTorch installed, but saving the AI install type 'full' to user_config failed: {err:#}"
        ));
        tf!("launcher.settings.install_saved_full_error", err = err)
    })
}

/// Persists `Full` as the AI install type when `report` shows a full AI install and the saved
/// type is not `Full` yet; returns `Some(Full)` exactly when it wrote. Blocking `user_config`
/// I/O: runs on the probe relay thread (`start_ai_probe`). A load or write failure is logged
/// and returns `None` (the page keeps the old type).
fn update_ai_install_type_from_probe(
    report: &AiComputationsReport,
) -> Option<config::AiInstallType> {
    if detect_ai_install_type_from_report(report) != config::AiInstallType::Full {
        return None;
    }

    let mut cfg = match config::load_user_config() {
        Ok(cfg) => cfg,
        Err(err) => {
            runtime_log::log_warn(format!(
                "[launcher-settings] failed to load user config for AI install type update: {err:#}"
            ));
            return None;
        }
    };
    if config::AiInstallType::from_user_settings(&cfg.data) == config::AiInstallType::Full {
        return None;
    }
    if let Err(err) = cfg.set_path(
        &["General", config::GENERAL_AI_INSTALL_TYPE_KEY],
        Value::String(config::AiInstallType::Full.as_str().to_string()),
    ) {
        runtime_log::log_warn(format!(
            "[launcher-settings] failed to persist AI install type upgrade to Full: {err:#}"
        ));
        return None;
    }
    Some(config::AiInstallType::Full)
}

// The following console/shell helpers exist only for the native Python console
// (OS shell spawning) and are compiled out on web.
#[cfg(not(target_arch = "wasm32"))]
fn spawn_console_writer_thread(
    stdin: std::process::ChildStdin,
    command_rx: Receiver<String>,
    event_tx: Sender<PythonConsoleEvent>,
) {
    thread::spawn(move || {
        let mut writer = BufWriter::new(stdin);
        for command in command_rx {
            if let Err(err) = writer.write_all(command.as_bytes()) {
                let _ = event_tx.send(PythonConsoleEvent::Error(tf!("launcher.settings.shell_write_error", err = err)));
                return;
            }
            if let Err(err) = writer.write_all(shell_line_ending().as_bytes()) {
                let _ = event_tx.send(PythonConsoleEvent::Error(tf!("launcher.settings.shell_newline_error", err = err)));
                return;
            }
            if let Err(err) = writer.flush() {
                let _ = event_tx.send(PythonConsoleEvent::Error(tf!("launcher.settings.shell_flush_error", err = err)));
                return;
            }
        }
    });
}

#[cfg(not(target_arch = "wasm32"))]
fn spawn_console_reader_thread(
    stream: impl std::io::Read + Send + 'static,
    event_tx: Sender<PythonConsoleEvent>,
    is_stderr: bool,
) {
    thread::spawn(move || {
        let mut reader = BufReader::new(stream);
        let mut buffer = Vec::new();
        loop {
            buffer.clear();
            match reader.read_until(b'\n', &mut buffer) {
                Ok(0) => return,
                Ok(_) => {
                    let text = String::from_utf8_lossy(&buffer).into_owned();
                    let payload = if is_stderr {
                        format!("[stderr] {text}")
                    } else {
                        text
                    };
                    if event_tx.send(PythonConsoleEvent::Output(payload)).is_err() {
                        return;
                    }
                }
                Err(err) => {
                    let _ = event_tx.send(PythonConsoleEvent::Error(tf!("launcher.settings.shell_read_error", err = err)));
                    return;
                }
            }
        }
    });
}

#[cfg(not(target_arch = "wasm32"))]
fn trim_single_trailing_newline(value: &mut String) {
    if value.ends_with("\r\n") {
        value.truncate(value.len().saturating_sub(2));
        return;
    }
    if value.ends_with('\n') {
        value.pop();
    }
}

#[cfg(all(not(target_arch = "wasm32"), target_os = "windows"))]
fn build_python_console_shell_command() -> Command {
    let mut command = Command::new("powershell");
    command
        .arg("-NoLogo")
        .arg("-NoExit")
        .arg("-ExecutionPolicy")
        .arg("Bypass");
    command
}

#[cfg(all(not(target_arch = "wasm32"), target_os = "windows"))]
fn configure_shell_encoding_command() -> String {
    "[Console]::InputEncoding = [System.Text.Encoding]::UTF8; [Console]::OutputEncoding = [System.Text.Encoding]::UTF8; $OutputEncoding = [System.Text.Encoding]::UTF8".to_string()
}

#[cfg(all(not(target_arch = "wasm32"), not(target_os = "windows")))]
fn configure_shell_encoding_command() -> String {
    "export LANG=C.UTF-8; export LC_ALL=C.UTF-8".to_string()
}

#[cfg(all(not(target_arch = "wasm32"), not(target_os = "windows")))]
fn build_python_console_shell_command() -> Command {
    Command::new("sh")
}

#[cfg(all(not(target_arch = "wasm32"), target_os = "windows"))]
fn apply_hidden_process_flags(command: &mut Command) {
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(all(not(target_arch = "wasm32"), not(target_os = "windows")))]
fn apply_hidden_process_flags(_command: &mut Command) {}

#[cfg(all(not(target_arch = "wasm32"), target_os = "windows"))]
fn shell_line_ending() -> &'static str {
    "\r\n"
}

#[cfg(all(not(target_arch = "wasm32"), not(target_os = "windows")))]
fn shell_line_ending() -> &'static str {
    "\n"
}

#[cfg(all(not(target_arch = "wasm32"), target_os = "windows"))]
fn change_directory_command(path: &Path) -> String {
    format!("Set-Location -LiteralPath '{}'", powershell_escape(path))
}

#[cfg(all(not(target_arch = "wasm32"), not(target_os = "windows")))]
fn change_directory_command(path: &Path) -> String {
    format!("cd '{}'", sh_escape(path))
}

#[cfg(all(not(target_arch = "wasm32"), target_os = "windows"))]
fn python_shell_kind() -> PythonShellKind {
    PythonShellKind::PowerShell
}

#[cfg(all(not(target_arch = "wasm32"), not(target_os = "windows")))]
fn python_shell_kind() -> PythonShellKind {
    PythonShellKind::PosixSh
}

#[cfg(all(not(target_arch = "wasm32"), target_os = "windows"))]
fn shell_echo_command(message: &str) -> String {
    format!("Write-Output '{}'", powershell_escape_str(message))
}

#[cfg(all(not(target_arch = "wasm32"), not(target_os = "windows")))]
fn shell_echo_command(message: &str) -> String {
    format!("printf '%s\n' '{}'", sh_escape_str(message))
}

#[cfg(all(not(target_arch = "wasm32"), target_os = "windows"))]
fn powershell_escape(path: &Path) -> String {
    powershell_escape_str(&path.to_string_lossy())
}

#[cfg(all(not(target_arch = "wasm32"), target_os = "windows"))]
fn powershell_escape_str(value: &str) -> String {
    value.replace('\'', "''")
}

#[cfg(all(not(target_arch = "wasm32"), not(target_os = "windows")))]
fn sh_escape(path: &Path) -> String {
    sh_escape_str(&path.to_string_lossy())
}

/// Queues the launcher actions a shared settings section reported this frame, in delivery
/// order: a saved projects root first, then a finished storage-mode switch (both must reach
/// `LauncherApp`; neither may overwrite the other).
fn queue_shared_outcome(queue: &mut VecDeque<PageNavAction>, projects_dir_saved: Option<PathBuf>, storage_mode_changed: Option<config::StorageMode>) {
    queue.extend(projects_dir_saved.map(PageNavAction::ProjectsRootChanged));
    queue.extend(storage_mode_changed.map(PageNavAction::StorageModeChanged));
}

/// The Torch-upgrade tab's sidebar label for `install_type`; `None` when the tab is hidden (no
/// AI installed). The one owner of that relabel: the Python dependencies tab names the tab by it.
pub(crate) fn torch_upgrade_tab_label(install_type: config::AiInstallType) -> Option<&'static str> {
    match install_type {
        config::AiInstallType::Base => Some(t!("launcher.settings.upgrade_to_full_button")),
        config::AiInstallType::Full => Some(t!("launcher.settings.install_other_pytorch_button")),
        config::AiInstallType::None => None,
    }
}

/// Width of the settings tab sidebar for a card body `region_width` points wide: a sixth of
/// it, clamped to `SIDEBAR_MIN_WIDTH..=SIDEBAR_MAX_WIDTH`, and never wider than the region
/// itself (0 for a degenerate region).
fn sidebar_width(region_width: f32) -> f32 {
    (region_width * SIDEBAR_WIDTH_FRACTION)
        .clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH)
        .min(region_width.max(0.0))
}

/// Whether a content column `content_height` pt tall fits the pinned Python console: the
/// minimum output frame plus the budgeted bottom block (command row and hint).
#[cfg(not(target_arch = "wasm32"))]
fn python_console_fits_pinned(content_height: f32) -> bool {
    content_height >= CONSOLE_MIN_HEIGHT + CONSOLE_BOTTOM_BLOCK_RESERVE
}

/// The one action `show` returns this frame: the oldest pending one. `frame_action` (this
/// frame's navigation or tab result) is appended behind the shared-section actions queued
/// earlier in the frame, so e.g. a saved projects root still reaches `LauncherApp` before a
/// Back navigation leaves the page. Nothing is dropped — the rest waits for later frames.
fn next_action(queue: &mut VecDeque<PageNavAction>, frame_action: Option<PageNavAction>) -> Option<PageNavAction> {
    queue.extend(frame_action);
    queue.pop_front()
}

#[cfg(all(not(target_arch = "wasm32"), not(target_os = "windows")))]
fn sh_escape_str(value: &str) -> String {
    value.replace('\'', r"'\''")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn saved_log_lands_at_the_target_and_reports_its_name() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let source = dir.path().join("last.log");
        std::fs::write(&source, b"log line").expect("write source log");
        let destination = dir.path().join("saved.log");
        assert_eq!(copy_log_to_target(&source, SaveTarget::for_test(destination.clone())), Ok("saved.log".to_owned()));
        assert_eq!(std::fs::read(&destination).expect("read saved log"), b"log line");
        let missing = dir.path().join("previous.log");
        assert!(copy_log_to_target(&missing, SaveTarget::for_test(dir.path().join("other.log"))).is_err());
    }

    #[test]
    fn a_projects_root_and_a_storage_switch_in_one_frame_are_both_delivered_in_order() {
        let mut queue = VecDeque::new();
        let root = PathBuf::from("projects");
        queue_shared_outcome(&mut queue, Some(root.clone()), Some(config::StorageMode::Dev));
        assert_eq!(next_action(&mut queue, Some(PageNavAction::BackToMain)), Some(PageNavAction::ProjectsRootChanged(root)));
        assert_eq!(next_action(&mut queue, None), Some(PageNavAction::StorageModeChanged(config::StorageMode::Dev)));
        assert_eq!(next_action(&mut queue, None), Some(PageNavAction::BackToMain));
        assert_eq!(next_action(&mut queue, None), None);
    }

    #[test]
    fn a_frame_without_shared_outcomes_returns_its_own_action_immediately() {
        let mut queue = VecDeque::new();
        queue_shared_outcome(&mut queue, None, None);
        assert_eq!(next_action(&mut queue, Some(PageNavAction::StartUpdate)), Some(PageNavAction::StartUpdate));
        assert!(queue.is_empty());
    }

    #[test]
    fn the_sidebar_is_a_sixth_of_the_card_clamped_and_never_wider_than_it() {
        assert_eq!(sidebar_width(1500.0), 250.0);
        assert_eq!(sidebar_width(700.0), SIDEBAR_MIN_WIDTH);
        assert_eq!(sidebar_width(3000.0), SIDEBAR_MAX_WIDTH);
        assert_eq!(sidebar_width(150.0), 150.0);
        assert_eq!(sidebar_width(-5.0), 0.0);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn the_python_console_pins_only_when_the_minimum_frame_and_bottom_block_fit() {
        let threshold = CONSOLE_MIN_HEIGHT + CONSOLE_BOTTOM_BLOCK_RESERVE;
        assert!(python_console_fits_pinned(threshold));
        assert!(python_console_fits_pinned(threshold + 300.0));
        assert!(!python_console_fits_pinned(threshold - 1.0));
        assert!(!python_console_fits_pinned(0.0));
        assert!(!python_console_fits_pinned(f32::NAN));
    }
}
