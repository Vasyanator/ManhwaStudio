/*
FILE OVERVIEW: src/tabs/settings/mod.rs
Settings tab state and shared runtime for settings subpanes.

Main types:
- `SettingsTabState`: active-section state + the shared `AiBackendHandle` it renders
  the shared panels against, the `SharedSettingsPanels` container that owns the three
  cross-surface panel states (General / AiBackend / Tutorials), and the user-facing
  memory profile binding to `MemoryManager`.
- `SettingsTabSeed` / `SpellcheckWordsSeed`: the tab's construction-time and binding-time
  disk reads, done by `read_blocking` on a worker (the studio's open worker) so
  `SettingsTabState::from_seed` and `set_canvas_settings_binding` perform no I/O. A later
  dictionary change (words revision bump) re-reads `SpellcheckWordsSeed` on a short-lived
  worker (`SpellcheckWordsReload`, polled by `refresh_spellcheck_words_if_needed`).
- `TitleLayoutSeed`: the bound title's layout preset selection and kind plus the app-wide layout
  preset store, passed to the binding. The pane's title-kind row hands a changed kind to the studio
  through `take_title_kind_change`; the first-open prompt's choice comes in through
  `apply_title_kind_layout`. The preset picker itself is `canvas_layout_presets.rs`.
- The canvas pane re-reads `BubblesModel`'s canvas snapshot whenever its canvas revision moved
  (`refresh_canvas_settings_from_model`), so a value a canvas changed itself (the ribbon dock
  tab's «show bubbles» / opacity) is never overwritten by the pane's next publish. Its saver writes
  the canvas values through ms-canvas' ordered `save_newest_canvas_settings_to_*` (the model's
  newest snapshot under the file lock), so it and the canvas savers never leave an older one.

Section identity is the cross-surface `crate::settings_shared::SettingsSectionId`; the
tab bar and studio section order come from `settings_shared::sections_for(Studio)` and
labels from `settings_shared::title_key(id, Studio)`.

Flow:
- `draw`: renders the section switcher (from the shared registry) and dispatches. The
  shared sections (General / AiBackend / Tutorials) are rendered through
  `self.shared.draw(...)` with `warnings: None` (the studio shows no settings-warning
  badges and ignores the outcome's `changed_settings`); studio-only sections use this
  module's local renderers.
- The shared panels forward to the shared `crate::general_settings_panel` /
  `ms_settings_ui::ai_backend_panel` / `crate::tutorial` widgets over the app-global supervisor
  handle; the backend process/probe lifecycle itself lives in
  `crate::ai_backend_supervisor` (owned by `startup::run_native`, not by this tab).
*/

mod canvas_layout_presets;
mod canvas_ribbon;
mod general;
mod hotkeys;
// `impl ms_studio_tab::StudioTab` (empty: every hook keeps its no-op default).
mod studio_tab;
mod typesetting;

use crate::ai_backend_supervisor::AiBackendHandle;
use crate::bubble_status::BubbleStatusCondition;
use crate::canvas::{
    newest_shared_canvas_settings, save_newest_canvas_settings_to_project_file,
    save_newest_canvas_settings_to_user_file,
};
use crate::config;
use ms_input::InputRouter;
use crate::memory_manager::{MemoryManager, MemoryProfile};
use crate::models::bubbles_model::{BubblesModel, SharedCanvasSettings};
use crate::models::SessionCapabilities;
use crate::models::clean_overlays_model::CleanOverlaysModel;
use crate::project::{
    BuiltinLayoutPreset, CanvasLayout, CanvasLayoutPresets, ComicType, LayoutPresetSelection,
    save_comic_type_to_project_file, save_layout_preset_selection,
};
use crate::runtime_log;
use crate::settings_shared::{
    SettingsDeepLink, SettingsSectionId, SettingsSurface, SharedSettingsPanels,
};
use crate::widgets::{
    current_spellcheck_words_revision, load_custom_spellcheck_words, load_project_spellcheck_words,
    save_custom_spellcheck_words, save_project_spellcheck_words,
    set_project_spellcheck_settings_file,
};
// The font-settings block's per-list name switch: the UI type lives with the widget, its
// `user_config.json` load/save with the other settings-tab config IO in this file.
use typesetting::{FontListKind, FontNameDisplayMode, FontNameDisplayModes};
// `Context` is what turns the `Option` of `as_object_mut` into a typed anyhow error
// inside `config::update_user_config_file`'s mutator.
use anyhow::Context;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use ms_thread::{self as thread, JoinHandle};
use web_time::{Duration, Instant};

#[derive(Debug, Clone)]
pub(super) struct DraggedBubbleConditionNode {
    pub(super) rule_id: u64,
    pub(super) path: Vec<usize>,
    pub(super) payload: BubbleStatusCondition,
}

#[derive(Debug)]
pub(super) struct CanvasSettingsRuntime {
    pub(super) tx: Sender<Option<CanvasSettingsSaveRequest>>,
    pub(super) thread: JoinHandle<()>,
    /// Word lists the saver failed to write; the GUI re-marks them unsynced so the next save
    /// retries them.
    pub(super) word_failures: Receiver<WordListSaveFailure>,
}

/// Which spellcheck word list a save concerns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WordList {
    /// The shared (user-level) custom dictionary.
    Custom,
    /// The current project's word list.
    Project,
}

/// A word list the saver thread could not write, with the exact text it tried to write.
#[derive(Debug)]
pub(super) struct WordListSaveFailure {
    pub(super) list: WordList,
    pub(super) words: String,
}

/// One canvas-settings save for the settings saver thread.
///
/// The two spellcheck word lists are `Some` only when the editor's text differs from what
/// this editor last loaded or sent ([`words_to_send`]): both lists are also written by the
/// spellcheck context menu's own worker, so re-sending an unchanged in-memory copy with
/// every canvas-settings save would overwrite a word added there in the meantime.
#[derive(Debug, Clone)]
pub(super) struct CanvasSettingsSaveRequest {
    pub(super) snapshot: SharedCanvasSettings,
    /// The title's selected layout preset (`canvas.layout_preset`), written with every save.
    pub(super) layout_preset: LayoutPresetSelection,
    /// A title kind chosen in the pane since the previous request (`comic_type`); `None` = the
    /// kind did not change, nothing to write.
    pub(super) title_kind: Option<ComicType>,
    pub(super) custom_spellcheck_words: Option<String>,
    pub(super) project_spellcheck_words: Option<String>,
}

impl CanvasSettingsSaveRequest {
    /// Coalesces a queued request with a `newer` one: the newer snapshot and selection win, and a
    /// title kind or word list the newer request does not carry keeps this request's pending edit.
    fn absorb_newer(self, newer: Self) -> Self {
        Self {
            snapshot: newer.snapshot,
            layout_preset: newer.layout_preset,
            title_kind: newer.title_kind.or(self.title_kind),
            custom_spellcheck_words: newer.custom_spellcheck_words.or(self.custom_spellcheck_words),
            project_spellcheck_words: newer.project_spellcheck_words.or(self.project_spellcheck_words),
        }
    }
}

/// The word list to send with a save: `Some(current)` when it differs from `synced` (the
/// text this editor last loaded or sent; `None` = unknown, e.g. after a failed write), which
/// then becomes `current`; `None` otherwise.
fn words_to_send(current: &str, synced: &mut Option<String>) -> Option<String> {
    if synced.as_deref() == Some(current) {
        return None;
    }
    *synced = Some(current.to_owned());
    Some(current.to_owned())
}

/// The bound title's layout preset selection and kind as loaded
/// (`CanvasSettings::layout_preset`, `ProjectData::comic_type`) and the app-wide layout preset
/// store decoded from the pre-read `user_config` (`CanvasLayoutPresets::from_user_config`), handed
/// to [`SettingsTabState::set_canvas_settings_binding`].
#[derive(Debug, Clone, Default)]
pub struct TitleLayoutSeed {
    /// The selected layout preset (`canvas.layout_preset`).
    pub layout_preset: LayoutPresetSelection,
    /// The title kind (`comic_type`); `None` until the first-open prompt is answered.
    pub kind: Option<ComicType>,
    /// The app-wide layout presets (`user_config` `Canvas.layout_presets`).
    pub layout_presets: CanvasLayoutPresets,
    /// The `user_config` document preset operations persist to; `None` keeps them in memory
    /// (every test construction: a test must never write the real `user_config`).
    pub layout_preset_store: Option<PathBuf>,
}

/// The bound title's kind and layout preset selection as the canvas pane edits them, with the
/// two hand-offs of a kind chosen in the pane (one save request, one studio pickup). Pure state.
#[derive(Debug, Default)]
pub(super) struct TitleLayoutState {
    /// The selected layout preset (`canvas.layout_preset`), saved with every canvas-settings save.
    pub(super) layout_preset: LayoutPresetSelection,
    /// The title kind (`comic_type`) the «Тип тайтла» row shows.
    pub(super) kind: Option<ComicType>,
    /// A kind chosen in the pane and not yet handed to a save request.
    kind_unsaved: Option<ComicType>,
    /// A kind chosen in the pane and not yet taken by the studio.
    kind_change: Option<ComicType>,
}

impl TitleLayoutState {
    /// The state of a freshly bound title with `layout_preset` selected and kind `kind`: nothing
    /// pending.
    fn bound(layout_preset: LayoutPresetSelection, kind: Option<ComicType>) -> Self {
        Self { layout_preset, kind, kind_unsaved: None, kind_change: None }
    }

    /// Records a kind chosen in the «Тип тайтла» row for one save and one studio pickup; the
    /// layout is not touched (kind and layout preset are independent). Returns whether it changed.
    pub(super) fn choose_kind(&mut self, kind: ComicType) -> bool {
        if self.kind == Some(kind) {
            return false;
        }
        self.kind = Some(kind);
        self.kind_unsaved = Some(kind);
        self.kind_change = Some(kind);
        true
    }

    /// Records the first-open prompt's kind (saved and picked up by the studio already) and
    /// returns its built-in preset (`None` for `Custom`).
    fn record_prompt_kind(&mut self, kind: ComicType) -> Option<BuiltinLayoutPreset> {
        self.kind = Some(kind);
        BuiltinLayoutPreset::for_kind(Some(kind))
    }

    /// Copies `layout` (the effective values of `preset`) into `settings` and selects `preset`.
    fn select_builtin(&mut self, preset: BuiltinLayoutPreset, layout: &CanvasLayout, settings: &mut SharedCanvasSettings) {
        settings.apply_layout(layout);
        self.layout_preset = LayoutPresetSelection::Builtin(preset);
    }

    /// The kind waiting for a save request, taken once.
    fn take_unsaved_kind(&mut self) -> Option<ComicType> {
        self.kind_unsaved.take()
    }

    /// The kind waiting for the studio, taken once.
    fn take_kind_change(&mut self) -> Option<ComicType> {
        self.kind_change.take()
    }
}

/// Copies `model`'s canvas snapshot into `settings` when the model's canvas revision differs from
/// `*seen` (the revision `settings` was last read at or written with), and records the revision.
fn adopt_newer_model_canvas(model: &BubblesModel, settings: &mut SharedCanvasSettings, seen: &mut u64) {
    let revision = model.canvas_revision();
    if revision != *seen {
        *settings = model.canvas_snapshot();
        *seen = revision;
    }
}

/// Reacts to a failed write of `failed`: when it is still the baseline (no newer text was
/// sent since), the baseline becomes unknown so the next save re-sends the list.
fn remark_unsynced_after_failure(synced: &mut Option<String>, failed: &str) {
    if synced.as_deref() == Some(failed) {
        *synced = None;
    }
}

#[derive(Debug)]
pub struct SettingsTabState {
    /// The currently displayed settings section (studio subset of the cross-surface
    /// `SettingsSectionId`). Only ids listed for `SettingsSurface::Studio` are ever
    /// set here; launcher-only ids are unreachable.
    active_pane: SettingsSectionId,
    user_settings_file: PathBuf,
    memory_manager: Arc<MemoryManager>,
    /// Container owning the three cross-surface "double-interface" panel states
    /// (General / AiBackend / Tutorials), the same states the launcher settings page
    /// embeds. See `crate::settings_shared::SharedSettingsPanels`. The `AiBackendHandle`
    /// is NOT owned here; it is passed into `shared.draw` by reference from
    /// `ai_backend_handle`.
    shared: SharedSettingsPanels,
    hanging_punctuation_input: String,
    saved_hanging_punctuation: String,
    project_settings_file: PathBuf,
    canvas_settings: SharedCanvasSettings,
    /// The bound title's kind and layout preset selection (not part of `SharedCanvasSettings`:
    /// only this pane edits them).
    title_layout: TitleLayoutState,
    /// The layout preset picker and the app-wide preset store (`canvas_layout_presets.rs`).
    layout_presets: canvas_layout_presets::LayoutPresetsPane,
    /// `BubblesModel::canvas_revision` of `canvas_settings` (0 = never read: the first draw pulls
    /// the model's snapshot).
    canvas_revision_seen: u64,
    bubbles_model: Option<Arc<Mutex<BubblesModel>>>,
    clean_overlays_model: Option<Arc<Mutex<CleanOverlaysModel>>>,
    canvas_settings_runtime: Option<CanvasSettingsRuntime>,
    spellcheck_custom_words: String,
    project_spellcheck_custom_words: String,
    /// The shared dictionary text as last loaded from or sent to disk by this editor
    /// (`None`: a write failed, re-send at the next save).
    spellcheck_custom_words_synced: Option<String>,
    /// The project word list as last loaded from or sent to disk by this editor
    /// (`None`: a write failed, re-send at the next save).
    project_spellcheck_words_synced: Option<String>,
    spellcheck_words_revision_seen: u64,
    /// The running background re-read of both word lists, started by
    /// `refresh_spellcheck_words_if_needed` when the words revision moved; `None` when idle.
    spellcheck_words_reload: Option<SpellcheckWordsReload>,
    ai_backend_handle: AiBackendHandle,
    dragged_bubble_condition_node: Option<DraggedBubbleConditionNode>,
    /// The Settings › Hotkeys pane (`hotkeys/`): search, capture chips, the override writer.
    hotkeys: hotkeys::HotkeysPane,
    /// Editor for per-effect-kind default parameters, shown in the "Тайп" pane.
    /// Self-contained typing-panel widget (double-interface pattern like
    /// `ai_backend_panel`): the effect model stays encapsulated behind this one
    /// public type; it reads/writes the runtime-global effect-defaults store and
    /// persists to `TextTab.effect_defaults` on its own background thread.
    effect_defaults_editor: crate::tabs::typing::EffectDefaultsEditorState,
    /// Editor for the "Настройки шрифтов" block, shown in the "Тайп" pane. Self-contained
    /// settings-local widget (double-interface pattern): it loads the font category
    /// lists off-thread, renders each font in its own typeface, and drives the
    /// runtime-global imported-fonts store for system-font import/removal — all through the
    /// `crate::tabs::typing::font_admin` facade, so settings needs no access to the private
    /// font model.
    font_settings_editor: typesetting::FontSettingsEditorState,
    /// Pending in-app deep-link reveal target set by [`SettingsTabState::navigate_to`].
    /// Consumed by the matching section draw (font-groups reveal in `draw_typesetting`)
    /// once the target block has actually RENDERED: while pending, the draw force-opens
    /// the target collapsed blocks and issues the scroll; the flag clears on the first
    /// frame the block draws (the font categories load asynchronously, so this may take a
    /// few frames on first visit), after which the user can freely collapse the blocks.
    pending_reveal: Option<SettingsDeepLink>,
    /// Give-up deadline for [`Self::pending_reveal`]: set lazily on the first frame the
    /// reveal has to WAIT for the async font-category load; if the target block still has
    /// not rendered by this instant, the pending reveal is abandoned so the force-open can
    /// never stick indefinitely. `None` while no wait is in progress.
    pending_reveal_expires: Option<Instant>,
    /// Deadline until which the freshly-revealed groups block is highlighted with an
    /// outline. Set when a reveal fires; `None` when no highlight is active. Uses
    /// `web_time::Instant` so it also works under wasm.
    reveal_highlight_until: Option<Instant>,
    /// `SessionCapabilities::project_settings` (`set_session_capabilities`): `false` in a
    /// single-image session, whose project is a throwaway scratch chapter — the canvas pane then
    /// hides the comic-type preset and the project word list.
    project_settings: bool,
}

impl Default for SettingsTabState {
    fn default() -> Self {
        Self::new(AiBackendHandle::disabled(), Arc::new(MemoryManager::default()))
    }
}

/// Everything [`SettingsTabState`] reads from disk at construction, read once by
/// [`SettingsTabSeed::read_blocking`] (on the studio's open worker) so the tab itself is built
/// on the GUI thread without I/O ([`SettingsTabState::from_seed`]).
#[derive(Debug)]
pub struct SettingsTabSeed {
    /// `user_config.json` path the tab writes its settings back to.
    user_settings_file: PathBuf,
    /// The font-settings lists' name-display switches (`TextTab.font_list_name_mode_*`).
    font_name_display_modes: FontNameDisplayModes,
    /// The cross-surface panels, seeded from `user_config.json` (and the locale folder scan)
    /// by `SharedSettingsPanels::new`; plain data, so building them off the GUI thread is safe.
    shared: SharedSettingsPanels,
}

impl SettingsTabSeed {
    /// Reads the seed: the font-list name modes and the shared panels'
    /// startup state. Blocking document reads; never on the GUI thread of a running window.
    #[must_use]
    pub fn read_blocking() -> Self {
        let user_settings_file = config::user_config_path();
        // Interface preference of the font-settings lists; read here (once) so the widget
        // itself performs no I/O and still knows where to write a change back to.
        let font_name_display_modes = load_font_name_display_modes(&user_settings_file);
        let shared = SharedSettingsPanels::new(
            #[cfg(feature = "tutorial")]
            crate::tutorial::shared_progress(),
        );
        Self { user_settings_file, font_name_display_modes, shared }
    }
}

/// The two spellcheck word lists the canvas pane edits, read once by
/// [`SpellcheckWordsSeed::read_blocking`] (off the GUI thread) and installed by
/// [`SettingsTabState::set_canvas_settings_binding`].
#[derive(Debug, Clone)]
pub struct SpellcheckWordsSeed {
    /// The shared (user-level) custom dictionary, newline-joined ("" when unreadable, logged).
    custom: String,
    /// The project word list of the bound settings file ("" when unreadable, logged).
    project: String,
    /// `current_spellcheck_words_revision()` taken BEFORE both reads: a list written after it
    /// bumps the revision, so the tab reloads instead of keeping a stale copy.
    revision: u64,
}

impl SpellcheckWordsSeed {
    /// Reads both word lists for the project whose settings document is
    /// `project_settings_file`. Blocking file / document reads; a failure is logged and reads
    /// as an empty list (the tab's long-standing fallback).
    #[must_use]
    pub fn read_blocking(project_settings_file: &Path) -> Self {
        let revision = current_spellcheck_words_revision();
        let custom = load_custom_spellcheck_words().unwrap_or_else(|err| {
            runtime_log::log_warn(format!(
                "[settings] failed to load custom spellcheck dictionary: {err}"
            ));
            String::new()
        });
        let project = load_project_spellcheck_words(project_settings_file).unwrap_or_else(|err| {
            runtime_log::log_warn(format!(
                "[settings] failed to load project spellcheck words '{}': {err}",
                project_settings_file.display()
            ));
            String::new()
        });
        Self { custom, project, revision }
    }
}

impl SettingsTabState {
    /// Reads its seed on the calling thread ([`SettingsTabSeed::read_blocking`]) and builds the
    /// tab ([`Self::from_seed`]).
    pub fn new(ai_backend_handle: AiBackendHandle, memory_manager: Arc<MemoryManager>) -> Self {
        Self::from_seed(SettingsTabSeed::read_blocking(), ai_backend_handle, memory_manager)
    }

    /// Builds the tab from an already read `seed`: no file or document I/O. Applies the seeded
    /// memory profile to `memory_manager`.
    pub fn from_seed(seed: SettingsTabSeed, ai_backend_handle: AiBackendHandle, memory_manager: Arc<MemoryManager>) -> Self {
        let SettingsTabSeed { user_settings_file, font_name_display_modes, shared } = seed;
        let font_settings_file = user_settings_file.clone();
        let hotkeys = hotkeys::HotkeysPane::new(user_settings_file.clone());
        // Seed the runtime memory profile from the shared general panel (loaded from
        // config), the same value the shared widget starts with.
        memory_manager.set_profile(shared.memory_profile());
        // Триггерит ленивую загрузку набора из конфига и даёт текущее значение.
        let hanging_punctuation = crate::text_punctuation::hanging_punctuation_string();

        Self {
            active_pane: SettingsSectionId::General,
            user_settings_file,
            memory_manager,
            shared,
            hanging_punctuation_input: hanging_punctuation.clone(),
            saved_hanging_punctuation: hanging_punctuation,
            project_settings_file: PathBuf::new(),
            canvas_settings: SharedCanvasSettings::default(),
            title_layout: TitleLayoutState::default(),
            layout_presets: canvas_layout_presets::LayoutPresetsPane::default(),
            canvas_revision_seen: 0,
            bubbles_model: None,
            clean_overlays_model: None,
            canvas_settings_runtime: None,
            spellcheck_custom_words: String::new(),
            project_spellcheck_custom_words: String::new(),
            spellcheck_custom_words_synced: Some(String::new()),
            project_spellcheck_words_synced: Some(String::new()),
            spellcheck_words_revision_seen: current_spellcheck_words_revision(),
            spellcheck_words_reload: None,
            ai_backend_handle,
            dragged_bubble_condition_node: None,
            hotkeys,
            effect_defaults_editor: crate::tabs::typing::EffectDefaultsEditorState::new(),
            font_settings_editor: typesetting::FontSettingsEditorState::new(
                font_settings_file,
                font_name_display_modes,
            ),
            pending_reveal: None,
            pending_reveal_expires: None,
            reveal_highlight_until: None,
            project_settings: true,
        }
    }

    /// Applies an in-app settings deep link: selects the target section and stashes a
    /// pending reveal that the section's own draw consumes once the target block has
    /// rendered (force-opens the relevant collapsed blocks, scrolls to them, and
    /// highlights them for ~2 seconds).
    ///
    /// This does NOT switch the active app tab; the caller (`studio.rs`) is responsible for
    /// flipping to the settings tab after calling this.
    pub fn navigate_to(&mut self, link: SettingsDeepLink) {
        match link {
            SettingsDeepLink::TypesettingFontGroups => {
                self.active_pane = SettingsSectionId::Typesetting;
                self.pending_reveal = Some(link);
                self.pending_reveal_expires = None;
            }
        }
    }
}

impl SettingsTabState {
    /// Binds the canvas pane to a project: its settings document `project_settings_file`, the
    /// starting canvas settings, the title's selected layout preset and kind plus the app-wide
    /// preset store and where its operations persist (`title`), the two
    /// shared models, and the spellcheck word lists `words` pre-read for that same document
    /// ([`SpellcheckWordsSeed::read_blocking`]). Sets the process-global project spellcheck target
    /// and (re)starts the canvas-settings saver thread; no file or document read here.
    pub fn set_canvas_settings_binding(
        &mut self,
        project_settings_file: PathBuf,
        initial_canvas_settings: SharedCanvasSettings,
        title: TitleLayoutSeed,
        bubbles_model: Arc<Mutex<BubblesModel>>,
        clean_overlays_model: Arc<Mutex<CleanOverlaysModel>>,
        words: SpellcheckWordsSeed,
    ) {
        // The previous saver (a re-binding) is told to stop and NOT joined here, on the GUI thread:
        // the new saver joins it first (`spawn_canvas_settings_save_worker`), so its final save
        // still lands before any write of the new binding.
        let predecessor = self.canvas_settings_runtime.take().map(stop_canvas_settings_saver);

        self.project_settings_file = project_settings_file.clone();
        self.canvas_settings = initial_canvas_settings;
        // Re-read from the model on the first draw (its revision is unknown here).
        self.canvas_revision_seen = 0;
        let TitleLayoutSeed { layout_preset, kind, layout_presets, layout_preset_store } = title;
        self.title_layout = TitleLayoutState::bound(layout_preset, kind);
        self.layout_presets.rebind(layout_presets, layout_preset_store, &mut self.title_layout.layout_preset);
        set_project_spellcheck_settings_file(Some(project_settings_file.clone()));
        // A re-read still running was asked for the previous binding's settings file.
        self.spellcheck_words_reload = None;
        self.install_spellcheck_words(words);
        self.bubbles_model = Some(bubbles_model);
        self.clean_overlays_model = Some(clean_overlays_model);
        self.apply_memory_profile_to_runtime(self.shared.memory_profile());
        self.canvas_settings_runtime = Some(spawn_canvas_settings_save_worker(
            self.user_settings_file.clone(),
            project_settings_file,
            self.bubbles_model.clone(),
            predecessor,
        ));
    }

    /// Sets what the open session offers (`SessionMode::capabilities` in the root). Call once, after
    /// [`Self::set_canvas_settings_binding`]: without `project_settings` (a single-image session,
    /// whose bound "project" is the scratch chapter) the spellcheck context menu loses its "add to
    /// the project dictionary" target, and the canvas pane hides the comic-type preset and the
    /// project word list (plan `dev-docs/single_image_mode_plan.md`, WP-2.4). User-level settings
    /// stay editable.
    pub fn set_session_capabilities(&mut self, caps: SessionCapabilities) {
        self.project_settings = caps.project_settings;
        if !caps.project_settings {
            set_project_spellcheck_settings_file(None);
        }
    }

    /// Draws the settings tab. `input` is the studio's input router: the hotkeys pane lists and
    /// edits its bindings (an edit applies from the next frame).
    pub fn draw(&mut self, ui: &mut egui::Ui, input: &mut InputRouter) {
        let process_running = self.ai_backend_handle.process_snapshot().running();
        ui.heading(t!("settings.nav.title"));
        ui.horizontal_wrapped(|ui| {
            // Section list + order come from the shared registry (studio subset). The
            // label is the surface-specific localization key resolved at runtime, since
            // the key is dynamic (`title_key` is not a `t!` literal).
            for descriptor in crate::settings_shared::sections_for(SettingsSurface::Studio) {
                let id = descriptor.id;
                let key = crate::settings_shared::title_key(id, SettingsSurface::Studio);
                let label = ms_i18n::lookup(key).unwrap_or(key);
                if ui.selectable_label(self.active_pane == id, label).clicked() {
                    self.active_pane = id;
                }
            }
        });
        ui.separator();

        // A binding capture suppresses every input of the studio while it runs: it must never
        // outlive the Hotkeys pane, so any other section ends it.
        if self.active_pane != SettingsSectionId::Hotkeys {
            self.hotkeys.cancel_capture(input);
        }
        match self.active_pane {
            SettingsSectionId::General => self.draw_general(ui),
            SettingsSectionId::CanvasRibbon => self.draw_canvas_ribbon(ui),
            SettingsSectionId::Typesetting => {
                // The rotation-mode chooser names the Typing rotate axis by its current binding.
                let rotate_binding = input.registry().label(crate::tabs::typing::LAYER_ROTATE_ACTION);
                self.draw_typesetting(ui, &rotate_binding);
            }
            SettingsSectionId::AiBackend => {
                // Studio wraps the shared AI backend panel in a scroll area (it is
                // taller than the settings viewport, like the launcher settings page);
                // `auto_shrink` off so it fills the available space. The section is
                // shared and produces no studio runtime outcome, so its result is
                // intentionally discarded.
                egui::ScrollArea::vertical()
                    .id_salt("settings_ai_backend_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let _ = self.shared.draw(
                            SettingsSectionId::AiBackend,
                            ui,
                            SettingsSurface::Studio,
                            &self.ai_backend_handle,
                            None,
                        );
                    });
            }
            SettingsSectionId::Models => {
                // Wrapped like the AI backend pane: the model tree is taller than the viewport.
                // Shared, and it produces no studio runtime outcome.
                egui::ScrollArea::vertical()
                    .id_salt("settings_models_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let _ = self.shared.draw(
                            SettingsSectionId::Models,
                            ui,
                            SettingsSurface::Studio,
                            &self.ai_backend_handle,
                            None,
                        );
                    });
            }
            SettingsSectionId::Hotkeys => self.draw_hotkeys(ui, input),
            #[cfg(feature = "tutorial")]
            SettingsSectionId::Tutorials => {
                // Shared tutorials pane; no studio runtime outcome to apply.
                let _ = self.shared.draw(
                    SettingsSectionId::Tutorials,
                    ui,
                    SettingsSurface::Studio,
                    &self.ai_backend_handle,
                    None,
                );
            }
            // Launcher-only sections can never be the studio's active pane: the tab bar
            // only offers `sections_for(Studio)`, and `active_pane` is only ever set to
            // one of those ids. Kept exhaustive (no `_ =>`) so a new section forces a
            // decision here.
            SettingsSectionId::SystemInfo
            | SettingsSectionId::AiComputations
            | SettingsSectionId::TorchUpgrade
            | SettingsSectionId::PythonEnvironment
            | SettingsSectionId::SystemRegistration
            | SettingsSectionId::PythonDependencies => {
                debug_assert!(
                    false,
                    "studio settings active_pane is a launcher-only section: {:?}",
                    self.active_pane
                );
            }
        }

        let repaint_after = if process_running {
            Duration::from_millis(120)
        } else {
            Duration::from_millis(350)
        };
        ui.ctx().request_repaint_after(repaint_after);
    }
}

impl SettingsTabState {
    /// Publishes the pane's canvas settings: into `BubblesModel` (adopting its new canvas revision,
    /// so the pane does not re-read its own write), the page-cache flag into `CleanOverlaysModel`,
    /// and a save request (values, layout preset selection, a pending kind, changed word lists)
    /// to the saver thread.
    fn publish_canvas_settings(&mut self) {
        if let Some(model) = self.bubbles_model.as_ref() {
            match model.lock() {
                Ok(mut guard) => {
                    guard.set_canvas_settings(self.canvas_settings.clone());
                    self.canvas_revision_seen = guard.canvas_revision();
                }
                Err(_) => runtime_log::log_warn(
                    "[settings] failed to lock BubblesModel while publishing canvas settings",
                ),
            }
        }

        if let Some(model) = self.clean_overlays_model.as_ref() {
            match model.lock() {
                Ok(mut guard) => guard.set_cache_pages_enabled(self.canvas_settings.cache_pages),
                Err(_) => runtime_log::log_warn(
                    "[settings] failed to lock CleanOverlaysModel while syncing cache_pages",
                ),
            }
        }

        if let Some(runtime) = self.canvas_settings_runtime.as_ref() {
            // Failed word-list writes reported since the last save are re-sent with this one.
            for failure in runtime.word_failures.try_iter() {
                let synced = match failure.list {
                    WordList::Custom => &mut self.spellcheck_custom_words_synced,
                    WordList::Project => &mut self.project_spellcheck_words_synced,
                };
                remark_unsynced_after_failure(synced, &failure.words);
            }
            let request = CanvasSettingsSaveRequest {
                snapshot: self.canvas_settings.clone(),
                layout_preset: self.title_layout.layout_preset.clone(),
                title_kind: self.title_layout.take_unsaved_kind(),
                custom_spellcheck_words: words_to_send(&self.spellcheck_custom_words, &mut self.spellcheck_custom_words_synced),
                project_spellcheck_words: words_to_send(&self.project_spellcheck_custom_words, &mut self.project_spellcheck_words_synced),
            };
            if runtime.tx.send(Some(request)).is_err() {
                runtime_log::log_error("[settings] canvas settings saver thread is gone; this save was not written");
            }
        }
    }

    /// Re-reads `BubblesModel`'s canvas snapshot into the pane when the model's canvas revision
    /// moved since the pane last read or wrote it: every canvas publishes its own edits there (the
    /// ribbon dock tab's «show bubbles» and opacity, the canvas' normalization), and the pane
    /// publishes its WHOLE snapshot, so a stale copy would overwrite them. Call before any pane
    /// edit. A poisoned lock keeps the pane's copy (logged). GUI thread, no I/O, one short lock.
    fn refresh_canvas_settings_from_model(&mut self) {
        let Some(model) = self.bubbles_model.as_ref() else {
            return;
        };
        match model.lock() {
            Ok(guard) => adopt_newer_model_canvas(&guard, &mut self.canvas_settings, &mut self.canvas_revision_seen),
            Err(_) => runtime_log::log_warn("[settings] failed to lock BubblesModel while refreshing the canvas settings; the pane keeps its own copy"),
        }
    }

    /// The comic-type prompt's choice `kind`, already saved as the title kind: applies the kind's
    /// built-in layout preset — its EFFECTIVE values, the user's override included — to the
    /// shared canvas settings (refreshed from `BubblesModel` first), selects that preset and
    /// publishes the result (model, overlays, saver). `Custom` has no preset: only the kind is
    /// recorded. GUI thread, no I/O.
    pub fn apply_title_kind_layout(&mut self, kind: ComicType) {
        let Some(preset) = self.title_layout.record_prompt_kind(kind) else {
            return;
        };
        self.refresh_canvas_settings_from_model();
        let layout = self.layout_presets.effective_builtin(preset);
        self.title_layout.select_builtin(preset, &layout, &mut self.canvas_settings);
        self.layout_presets.sync_picker(&self.title_layout.layout_preset);
        self.publish_canvas_settings();
    }

    /// The title kind chosen in this pane since the last call, for the studio to record in its
    /// in-memory project (NeuroLate's automatic type and the PDF re-pagination default read it).
    pub fn take_title_kind_change(&mut self) -> Option<ComicType> {
        self.title_layout.take_kind_change()
    }

    pub(super) fn apply_memory_profile_to_runtime(&self, profile: MemoryProfile) {
        self.memory_manager.set_profile(profile);
        if let Some(model) = self.clean_overlays_model.as_ref() {
            match model.lock() {
                Ok(mut guard) => guard.set_memory_profile(profile),
                Err(_) => runtime_log::log_warn(
                    "[settings] failed to lock CleanOverlaysModel while applying memory profile",
                ),
            }
        }
    }

    /// Installs both word lists of `words` as the editor's text and as what it last loaded
    /// (nothing to re-send), and records the revision they were read at. No I/O.
    fn install_spellcheck_words(&mut self, words: SpellcheckWordsSeed) {
        let SpellcheckWordsSeed { custom, project, revision } = words;
        self.spellcheck_custom_words = custom;
        self.project_spellcheck_custom_words = project;
        self.spellcheck_custom_words_synced = Some(self.spellcheck_custom_words.clone());
        self.project_spellcheck_words_synced = Some(self.project_spellcheck_custom_words.clone());
        self.spellcheck_words_revision_seen = revision;
    }

    /// Keeps the canvas pane's word lists in step with the disk when another writer (the
    /// spellcheck context menu's worker) bumped the words revision: installs a finished
    /// background re-read, or starts one ([`SpellcheckWordsSeed::read_blocking`] on a worker)
    /// when the revision moved past the last one read. GUI thread, no I/O; the pane's periodic
    /// repaint picks the answer up. A re-read is installed whole, exactly like the synchronous
    /// reload it replaces; the revision it carries was taken before its reads, so a list written
    /// meanwhile triggers the next re-read.
    fn refresh_spellcheck_words_if_needed(&mut self) {
        if let Some(reload) = self.spellcheck_words_reload.as_ref() {
            match reload.rx.try_recv() {
                Ok(words) => {
                    self.spellcheck_words_reload = None;
                    self.install_spellcheck_words(words);
                }
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    // The worker died without answering. Treat its revision as seen so a reader
                    // that keeps failing is not respawned every frame; the next bump retries.
                    let revision = reload.revision;
                    self.spellcheck_words_reload = None;
                    self.spellcheck_words_revision_seen = revision;
                    runtime_log::log_error(format!(
                        "[settings] the spellcheck word-list reader ended without an answer; the lists shown may be stale until the next dictionary change.\nRevision: {revision}"
                    ));
                    return;
                }
            }
        }
        let current_revision = current_spellcheck_words_revision();
        if current_revision == self.spellcheck_words_revision_seen {
            return;
        }
        let (tx, rx) = mpsc::channel::<SpellcheckWordsSeed>();
        let project_settings_file = self.project_settings_file.clone();
        let spawned = thread::Builder::new().name("settings-spellcheck-words-read".to_owned()).spawn(move || {
            // A closed receiver only means the tab or its binding is gone; nothing waits for it.
            if tx.send(SpellcheckWordsSeed::read_blocking(&project_settings_file)).is_err() {
                runtime_log::log_info("[settings] spellcheck word-list re-read finished after its tab moved on; discarded");
            }
        });
        match spawned {
            // Detached: it answers only through `rx` and ends right after.
            Ok(_detached) => self.spellcheck_words_reload = Some(SpellcheckWordsReload { rx, revision: current_revision }),
            Err(err) => {
                // Not retried every frame: the next dictionary change tries again.
                self.spellcheck_words_revision_seen = current_revision;
                runtime_log::log_error(format!(
                    "[settings] could not start the spellcheck word-list reader thread; the lists shown may be stale until the next dictionary change. Possible cause: the OS thread limit or low memory.\nError: {err}"
                ));
            }
        }
    }
}

/// A background re-read of both spellcheck word lists (see
/// `SettingsTabState::refresh_spellcheck_words_if_needed`).
#[derive(Debug)]
struct SpellcheckWordsReload {
    /// The worker's single answer.
    rx: Receiver<SpellcheckWordsSeed>,
    /// The words revision that triggered the read.
    revision: u64,
}

impl Drop for SettingsTabState {
    /// Stops the canvas-settings saver and waits for its final coalesced save. The tab is owned by
    /// `StudioApp`, which is dropped on the shell's teardown worker (`src/shell/closing.rs`), so
    /// this join does not run on the GUI thread.
    fn drop(&mut self) {
        set_project_spellcheck_settings_file(None);
        if let Some(runtime) = self.canvas_settings_runtime.take() {
            join_canvas_settings_saver(stop_canvas_settings_saver(runtime));
        }
    }
}

/// Tells a canvas-settings saver to stop after the requests already queued (its loop saves them
/// first, see `run_canvas_settings_saver`) and returns its thread handle for the caller to join
/// off the GUI thread. A saver that is already gone is logged; its handle is still returned.
fn stop_canvas_settings_saver(runtime: CanvasSettingsRuntime) -> JoinHandle<()> {
    if runtime.tx.send(None).is_err() {
        runtime_log::log_warn("[settings] the canvas settings saver had already stopped before its stop signal; a save queued since may not have been written");
    }
    runtime.thread
}

/// Joins a stopped canvas-settings saver (blocking: worker threads only), logging a saver that
/// panicked (its last save may be missing).
fn join_canvas_settings_saver(thread: JoinHandle<()>) {
    if thread.join().is_err() {
        runtime_log::log_error("[settings] the canvas settings saver thread panicked; its last canvas settings save may be missing");
    }
}

/// Spawns the settings saver thread: it persists each (coalesced) canvas-settings request
/// to the project and user config and writes the word lists a request carries, reporting a
/// failed word-list write on `word_failures` so the GUI retries it with the next save.
/// `predecessor` is a previous binding's saver, already told to stop: the new thread joins it
/// before its first save, so the old binding's final write never lands after a newer one.
///
/// The canvas values are written through the ordered `save_newest_canvas_settings_to_*` writers:
/// each stores `bubbles_model`'s newest shared snapshot, read under the target file's lock, so this
/// saver and every canvas' saver never leave an older snapshot on disk. The pane's own edit is in
/// that snapshot because `publish_canvas_settings` sets the model BEFORE queueing the request;
/// without a model (or with a poisoned lock) the request's snapshot is written.
fn spawn_canvas_settings_save_worker(
    user_settings_file: PathBuf,
    project_settings_file: PathBuf,
    bubbles_model: Option<Arc<Mutex<BubblesModel>>>,
    predecessor: Option<JoinHandle<()>>,
) -> CanvasSettingsRuntime {
    let (tx, rx) = mpsc::channel::<Option<CanvasSettingsSaveRequest>>();
    let (failure_tx, word_failures) = mpsc::channel::<WordListSaveFailure>();
    let thread = thread::spawn(move || {
        if let Some(previous) = predecessor {
            join_canvas_settings_saver(previous);
        }
        let report_failure = |list: WordList, words: &str| {
            // A closed receiver only means the settings tab is gone; nobody is left to retry.
            if failure_tx.send(WordListSaveFailure { list, words: words.to_owned() }).is_err() {
                runtime_log::log_warn("[settings] word-list save failure has no receiver; it will not be retried");
            }
        };
        run_canvas_settings_saver(&rx, |latest| {
            if !project_settings_file.as_os_str().is_empty() {
                if let Err(err) = save_newest_canvas_settings_to_project_file(&project_settings_file, || {
                    newest_shared_canvas_settings(bubbles_model.as_deref(), &latest.snapshot, &project_settings_file)
                }) {
                    runtime_log::log_error(format!(
                        "[settings] failed to persist project canvas settings {}; error={err}",
                        project_settings_file.display()
                    ));
                }

                if let Err(err) =
                    save_layout_preset_selection(&project_settings_file, &latest.layout_preset, ms_docstore::Durability::Contents)
                {
                    runtime_log::log_error(format!(
                        "[settings] failed to persist the layout preset selection {:?} to {}; error={err}",
                        latest.layout_preset,
                        project_settings_file.display()
                    ));
                }

                if let Some(kind) = latest.title_kind
                    && let Err(err) = save_comic_type_to_project_file(&project_settings_file, kind, ms_docstore::Durability::Contents)
                {
                    runtime_log::log_error(format!(
                        "[settings] failed to persist comic_type='{}' to {}; the in-session kind is kept, the title reopens with its previous kind; error={err}",
                        kind.as_config_str(),
                        project_settings_file.display()
                    ));
                }
            }

            if let Err(err) = save_newest_canvas_settings_to_user_file(&user_settings_file, || {
                newest_shared_canvas_settings(bubbles_model.as_deref(), &latest.snapshot, &user_settings_file)
            }) {
                runtime_log::log_error(format!(
                    "[settings] failed to persist user canvas settings {}; error={err}",
                    user_settings_file.display()
                ));
            }

            if let Some(words) = &latest.custom_spellcheck_words
                && let Err(err) = save_custom_spellcheck_words(words)
            {
                runtime_log::log_error(format!(
                    "[settings] failed to persist custom spellcheck dictionary; it is retried with the next settings save; error={err}"
                ));
                report_failure(WordList::Custom, words);
            }

            if !project_settings_file.as_os_str().is_empty()
                && let Some(words) = &latest.project_spellcheck_words
                && let Err(err) = save_project_spellcheck_words(&project_settings_file, words)
            {
                runtime_log::log_error(format!(
                    "[settings] failed to persist project spellcheck words '{}'; it is retried with the next settings save; error={err}",
                    project_settings_file.display()
                ));
                report_failure(WordList::Project, words);
            }
        });
    });

    CanvasSettingsRuntime { tx, thread, word_failures }
}

/// The saver loop: blocks for a request, coalesces every request already queued behind it
/// ([`CanvasSettingsSaveRequest::absorb_newer`]) and hands the result to `save`. A `None`
/// (shutdown / rebind) or a closed channel ends the loop — but a `None` found while
/// coalescing ends it only AFTER the requests merged before it were saved, so the final
/// save before a shutdown is never dropped.
fn run_canvas_settings_saver(rx: &Receiver<Option<CanvasSettingsSaveRequest>>, mut save: impl FnMut(&CanvasSettingsSaveRequest)) {
    while let Ok(first) = rx.recv() {
        let Some(mut latest) = first else {
            break;
        };
        let mut stop = false;
        while let Ok(next) = rx.try_recv() {
            match next {
                Some(request) => latest = latest.absorb_newer(request),
                None => {
                    stop = true;
                    break;
                }
            }
        }
        save(&latest);
        if stop {
            break;
        }
    }
}

/// Upserts one string value `section.key = value` into `user_config.json`, preserving every
/// other key, in ONE serialized read-modify-write ([`config::update_user_config_file`]: atomic
/// replace, serialized with every other config writer). A non-object `section` value is replaced
/// by a fresh object. A malformed existing document is reported and left untouched.
///
/// Performs synchronous disk I/O — call it from a worker thread, never from the GUI thread.
///
/// # Errors
/// A user-facing string with the read/parse/write failure and the path.
fn upsert_user_config_string(
    user_settings_file: &Path,
    section: &str,
    key: &str,
    value: &str,
) -> Result<(), String> {
    config::update_user_config_file(user_settings_file, |root| {
        // `update_user_config_file` guarantees an object root before the mutator runs.
        let root_obj = root
            .as_object_mut()
            .context(t!("settings.config_io.prepare_root_error").to_string())?;
        let mut section_obj = root_obj
            .get(section)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        section_obj.insert(key.to_string(), Value::String(value.to_string()));
        root_obj.insert(section.to_string(), Value::Object(section_obj));
        Ok(())
    })
    .map_err(|err| format!("{err:#}"))
}

/// Reads the `user_config.json` root for a best-effort preference lookup: a missing,
/// unreadable or malformed document yields `None` (the caller then uses its default).
fn read_user_config_root_or_none(user_settings_file: &Path) -> Option<Value> {
    read_user_config_root(user_settings_file).ok()
}

/// Reads every switchable font surface's name-display mode from `user_config.json`
/// (`TextTab.font_list_name_mode_folder` / `…_imported` / `…_group`).
///
/// A missing file, unparsable JSON, an absent key or an unrecognized token all yield
/// [`FontNameDisplayMode::Custom`] for that surface — the historical behavior. It performs one
/// blocking read, so call it at construction
/// time or off the GUI thread, never per frame.
#[must_use]
pub(super) fn load_font_name_display_modes(user_settings_file: &Path) -> FontNameDisplayModes {
    let Some(payload) = read_user_config_root_or_none(user_settings_file) else {
        return FontNameDisplayModes::default();
    };
    let text_tab = payload.get("TextTab").and_then(Value::as_object);
    let mode_of = |list: FontListKind| -> FontNameDisplayMode {
        text_tab
            .and_then(|obj| obj.get(list.config_key()))
            .and_then(Value::as_str)
            .and_then(FontNameDisplayMode::from_config_str)
            .unwrap_or_default()
    };
    FontNameDisplayModes {
        folder: mode_of(FontListKind::Folder),
        imported: mode_of(FontListKind::Imported),
        group: mode_of(FontListKind::Group),
    }
}

/// Persists ONE font surface's name-display mode under its `TextTab` key in
/// `user_config.json`, preserving every other key.
///
/// One serialized read-modify-write (see [`upsert_user_config_string`]), so a background
/// save never clobbers a concurrent one. Performs synchronous disk I/O — call it from a
/// worker thread, never from the GUI thread.
///
/// # Errors
/// A user-facing error string describing what failed; a malformed file is left untouched.
pub(super) fn save_font_name_display_mode(
    user_settings_file: &Path,
    list: FontListKind,
    mode: FontNameDisplayMode,
) -> Result<(), String> {
    upsert_user_config_string(user_settings_file, "TextTab", list.config_key(), mode.as_config_str())
}

/// Persists the rotation Ctrl+wheel mode to `TextTab.rotation_ctrl_wheel_mode` in
/// `user_config.json` (one serialized read-modify-write, other keys preserved). Worker
/// thread only.
///
/// # Errors
/// A user-facing error string; a malformed file is reported and left untouched.
pub(super) fn save_rotation_ctrl_wheel_mode(
    user_settings_file: &Path,
    mode: crate::tabs::typing::rotation_ctrl_wheel::RotationCtrlWheelMode,
) -> Result<(), String> {
    upsert_user_config_string(user_settings_file, "TextTab", config::TEXT_TAB_ROTATION_CTRL_WHEEL_MODE_KEY, mode.as_config_str())
}

// The `General.ort_load_state` crash guard (`mark_ort_load_attempted` /
// `mark_ort_load_succeeded` / `reset_ort_load_guard`, plus the shared
// `read_user_config_root` the section writers of this module use) is DECLARED in
// `ms_config::ort_load_guard`. It had to move down: its writer is the native ONNX
// Runtime loader (crate `ms-native-runtime`), which may not depend on this tab, while
// its reader (`config::read_ort_load_guard`) was already in `ms-config`. The only
// surface offering the "Повторить попытку ORT" control is the AI-backend panel (crate
// `ms-settings-ui`), which calls `ms_config::ort_load_guard::reset_ort_load_guard`
// directly — nothing here re-exports it any more.
use config::ort_load_guard::read_user_config_root;

// The `user_config.json` section writers this surface shares with the AI-backend panel
// and the general pane (`save_text_language`, `save_ai_runtime`,
// `save_onnx_provider_device`, `save_onnx_build`, `save_max_loaded_models`) are DECLARED
// in `ms-config`, next to `save_advanced_form_search_params`. They had to move down:
// those two panels live in `ms-settings-ui`, are shared with the launcher's settings
// page, and may not depend on this tab. `save_hanging_punctuation` moved with them (same
// family, same file) and is re-exported here because the typesetting pane still calls it.
pub(super) use config::save_hanging_punctuation;


#[cfg(test)]
mod font_name_mode_tests {
    use super::*;
    use std::fs;

    /// Reads back a written config file as JSON.
    fn read_root(path: &Path) -> Value {
        let raw = fs::read_to_string(path).expect("config file written");
        serde_json::from_str::<Value>(&raw).expect("config file is valid json")
    }

    #[test]
    fn missing_config_reads_as_the_default_mode() {
        let temp = tempfile::tempdir().expect("temp dir");
        // Nothing written yet: both lists must read as the historical behavior.
        let path = temp.path().join("user_config.json");
        assert_eq!(
            load_font_name_display_modes(&path),
            FontNameDisplayModes::default()
        );
        assert_eq!(
            load_font_name_display_modes(&path).folder,
            FontNameDisplayMode::Custom
        );
    }

    #[test]
    fn unparsable_or_unknown_values_read_as_the_default_mode() {
        let temp = tempfile::tempdir().expect("temp dir");
        let path = temp.path().join("user_config.json");

        fs::write(&path, "{ this is not json").expect("write garbage");
        assert_eq!(
            load_font_name_display_modes(&path),
            FontNameDisplayModes::default()
        );

        fs::write(
            &path,
            r#"{"TextTab":{"font_list_name_mode_folder":"postscript"}}"#,
        )
        .expect("write unknown token");
        assert_eq!(
            load_font_name_display_modes(&path),
            FontNameDisplayModes::default()
        );
    }

    #[test]
    fn each_list_persists_its_own_mode_independently() {
        let temp = tempfile::tempdir().expect("temp dir");
        let path = temp.path().join("user_config.json");

        save_font_name_display_mode(&path, FontListKind::Imported, FontNameDisplayMode::Identity)
            .expect("save imported mode");
        let modes = load_font_name_display_modes(&path);
        assert_eq!(modes.imported, FontNameDisplayMode::Identity);
        // The other surfaces keep the default until they are switched themselves.
        assert_eq!(modes.folder, FontNameDisplayMode::Custom);
        assert_eq!(modes.group, FontNameDisplayMode::Custom);

        save_font_name_display_mode(&path, FontListKind::Folder, FontNameDisplayMode::Identity)
            .expect("save folder mode");
        let modes = load_font_name_display_modes(&path);
        assert_eq!(modes.folder, FontNameDisplayMode::Identity);
        assert_eq!(modes.imported, FontNameDisplayMode::Identity);
        assert_eq!(modes.group, FontNameDisplayMode::Custom);

        // Switching back is persisted too (the value is written, not just added once).
        save_font_name_display_mode(&path, FontListKind::Folder, FontNameDisplayMode::Custom)
            .expect("save folder mode back");
        let modes = load_font_name_display_modes(&path);
        assert_eq!(modes.folder, FontNameDisplayMode::Custom);
        assert_eq!(modes.imported, FontNameDisplayMode::Identity);
    }

    #[test]
    fn the_group_editor_mode_persists_separately_from_both_lists() {
        let temp = tempfile::tempdir().expect("temp dir");
        let path = temp.path().join("user_config.json");

        save_font_name_display_mode(&path, FontListKind::Group, FontNameDisplayMode::Identity)
            .expect("save group mode");
        let modes = load_font_name_display_modes(&path);
        assert_eq!(modes.group, FontNameDisplayMode::Identity);
        // The group-editor window has its own key: neither category list moved with it.
        assert_eq!(modes.folder, FontNameDisplayMode::Custom);
        assert_eq!(modes.imported, FontNameDisplayMode::Custom);

        // And switching a list back does not disturb the group window's stored choice.
        save_font_name_display_mode(&path, FontListKind::Folder, FontNameDisplayMode::Identity)
            .expect("save folder mode");
        let modes = load_font_name_display_modes(&path);
        assert_eq!(modes.group, FontNameDisplayMode::Identity);
        assert_eq!(modes.folder, FontNameDisplayMode::Identity);

        save_font_name_display_mode(&path, FontListKind::Group, FontNameDisplayMode::Custom)
            .expect("save group mode back");
        let modes = load_font_name_display_modes(&path);
        assert_eq!(modes.group, FontNameDisplayMode::Custom);
        assert_eq!(modes.folder, FontNameDisplayMode::Identity);
    }

    #[test]
    fn saving_a_mode_preserves_unrelated_config_keys() {
        let temp = tempfile::tempdir().expect("temp dir");
        let path = temp.path().join("user_config.json");
        fs::write(
            &path,
            r#"{"General":{"ui_language":"ru"},"TextTab":{"hanging_punctuation":",."}}"#,
        )
        .expect("write seed config");

        save_font_name_display_mode(&path, FontListKind::Folder, FontNameDisplayMode::Identity)
            .expect("save folder mode");

        let root = read_root(&path);
        assert_eq!(
            root.get("General")
                .and_then(Value::as_object)
                .and_then(|general| general.get("ui_language"))
                .and_then(Value::as_str),
            Some("ru")
        );
        let text_tab = root
            .get("TextTab")
            .and_then(Value::as_object)
            .expect("TextTab object");
        assert_eq!(
            text_tab.get("hanging_punctuation").and_then(Value::as_str),
            Some(",.")
        );
        assert_eq!(
            text_tab
                .get(FontListKind::Folder.config_key())
                .and_then(Value::as_str),
            Some(FontNameDisplayMode::Identity.as_config_str())
        );
    }
}

#[cfg(test)]
mod section_writer_tests {
    use super::*;
    use std::fs;

    /// Declared behavior change: these writers used to degrade an unparsable file to `{}` and
    /// write it back, destroying every other setting. Now the error is reported and the file
    /// is left byte-for-byte unchanged.
    #[test]
    fn a_malformed_config_is_reported_and_left_untouched() {
        let temp = tempfile::tempdir().expect("temp dir");
        let path = temp.path().join("user_config.json");
        let malformed = r#"{"General":{"ui_language":"ru"},"TextTab":{"#;
        fs::write(&path, malformed).expect("write malformed config");

        save_rotation_ctrl_wheel_mode(&path, crate::tabs::typing::rotation_ctrl_wheel::RotationCtrlWheelMode::Raster)
            .expect_err("rotation writer must not overwrite");
        save_font_name_display_mode(&path, FontListKind::Folder, FontNameDisplayMode::Identity).expect_err("name-mode writer must not overwrite");
        assert_eq!(fs::read_to_string(&path).expect("file still present"), malformed);
        // Readers fall back to their defaults.
        assert_eq!(load_font_name_display_modes(&path), FontNameDisplayModes::default());
    }
}

#[cfg(test)]
mod advanced_form_search_save_tests {
    use super::*;
    use std::fs;
    use crate::tabs::typing::advanced_form_params::AdvancedFormParams;

    /// Reads back a written config file as JSON.
    fn read_root(path: &Path) -> Value {
        let raw = fs::read_to_string(path).expect("config file written");
        serde_json::from_str::<Value>(&raw).expect("config file is valid json")
    }

    /// The knobs of a hand-picked, non-default setting, so the assertions cannot pass
    /// on the defaults by accident.
    fn tuned_params() -> AdvancedFormParams {
        AdvancedFormParams {
            per_bucket: 7,
            narrow_slots: 3,
            filters_prune: false,
            ..AdvancedFormParams::default()
        }
    }

    #[test]
    fn saving_the_knobs_preserves_every_unrelated_key() {
        let temp = tempfile::tempdir().expect("temp dir");
        let path = temp.path().join("user_config.json");
        fs::write(
            &path,
            r#"{"General":{"ui_language":"ru"},"TextTab":{"hanging_punctuation":",."}}"#,
        )
        .expect("write seed config");

        config::save_advanced_form_search_params(&path, tuned_params().to_config_value())
            .expect("save the knobs");

        let root = read_root(&path);
        assert_eq!(
            root.get("General")
                .and_then(Value::as_object)
                .and_then(|general| general.get("ui_language"))
                .and_then(Value::as_str),
            Some("ru")
        );
        let text_tab = root
            .get("TextTab")
            .and_then(Value::as_object)
            .expect("TextTab object");
        assert_eq!(
            text_tab.get("hanging_punctuation").and_then(Value::as_str),
            Some(",."),
            "a sibling TextTab key must survive the write"
        );
        let stored = text_tab
            .get(config::TEXT_TAB_ADVANCED_FORM_SEARCH_KEY)
            .expect("the knobs object");
        assert_eq!(
            AdvancedFormParams::from_config_value(stored),
            tuned_params(),
            "the object must round-trip through the file"
        );
    }

    /// A malformed `user_config.json` must be REPORTED, never replaced: the previous
    /// recipe degraded an unparsable root to an empty object and then wrote it back,
    /// destroying every unrelated setting (and the ORT load-guard marker) because one
    /// knob moved.
    #[test]
    fn a_malformed_config_is_reported_and_left_untouched() {
        let temp = tempfile::tempdir().expect("temp dir");
        let path = temp.path().join("user_config.json");
        let malformed = r#"{"General":{"ui_language":"ru"},"TextTab":{"#;
        fs::write(&path, malformed).expect("write malformed config");

        let error =
            config::save_advanced_form_search_params(&path, tuned_params().to_config_value())
                .expect_err("a malformed config must not be overwritten");
        assert!(
            error.contains("parse"),
            "the error must name the parse failure, got: {error}"
        );
        assert_eq!(
            fs::read_to_string(&path).expect("the file must still be there"),
            malformed,
            "not one byte of the user's file may change"
        );
    }
}

#[cfg(test)]
mod spellcheck_words_save_tests {
    use super::*;

    fn request(custom: Option<&str>, project: Option<&str>) -> CanvasSettingsSaveRequest {
        CanvasSettingsSaveRequest {
            snapshot: SharedCanvasSettings::default(),
            layout_preset: LayoutPresetSelection::None,
            title_kind: None,
            custom_spellcheck_words: custom.map(str::to_owned),
            project_spellcheck_words: project.map(str::to_owned),
        }
    }

    /// The race this guards against: the editor loaded "alpha", the spellcheck context menu
    /// then persisted "beta" through its own worker, and an unrelated canvas-settings save
    /// follows before the editor refreshed. The unchanged editor text must not be sent, so
    /// the added word survives on disk.
    #[test]
    fn an_unchanged_editor_sends_no_word_list() {
        let mut synced = Some("alpha".to_owned());
        assert_eq!(words_to_send("alpha", &mut synced), None);
        assert_eq!(synced.as_deref(), Some("alpha"));
    }

    #[test]
    fn an_edited_list_is_sent_once_and_becomes_the_baseline() {
        let mut synced = Some("alpha".to_owned());
        assert_eq!(words_to_send("alpha\ngamma", &mut synced).as_deref(), Some("alpha\ngamma"));
        assert_eq!(synced.as_deref(), Some("alpha\ngamma"));
        assert_eq!(words_to_send("alpha\ngamma", &mut synced), None, "a second save of the same text is not re-sent");
    }

    /// A title kind chosen once survives coalescing with later requests that carry none, a newer
    /// kind wins, and the newest selection wins.
    #[test]
    fn coalescing_keeps_a_pending_title_kind() {
        let with = |kind: Option<ComicType>, preset: LayoutPresetSelection| CanvasSettingsSaveRequest { title_kind: kind, layout_preset: preset, ..request(None, None) };
        let merged = with(Some(ComicType::Ribbon), LayoutPresetSelection::None).absorb_newer(with(None, LayoutPresetSelection::Builtin(BuiltinLayoutPreset::Pages)));
        assert_eq!(merged.title_kind, Some(ComicType::Ribbon));
        assert_eq!(merged.layout_preset, LayoutPresetSelection::Builtin(BuiltinLayoutPreset::Pages));
        let newer = with(Some(ComicType::Ribbon), LayoutPresetSelection::None).absorb_newer(with(Some(ComicType::Pages), LayoutPresetSelection::None));
        assert_eq!(newer.title_kind, Some(ComicType::Pages));
    }

    /// Choosing a kind marks it for one save and one studio hand-off; re-choosing it is a no-op.
    #[test]
    fn choosing_a_title_kind_is_saved_and_handed_over_once() {
        let mut state = TitleLayoutState::bound(LayoutPresetSelection::None, Some(ComicType::Pages));
        assert!(!state.choose_kind(ComicType::Pages));
        assert!(state.choose_kind(ComicType::Ribbon));
        assert!(!state.choose_kind(ComicType::Ribbon));
        assert_eq!(state.take_kind_change(), Some(ComicType::Ribbon));
        assert_eq!(state.take_kind_change(), None);
        assert_eq!(state.take_unsaved_kind(), Some(ComicType::Ribbon));
        assert_eq!(state.take_unsaved_kind(), None);
        assert_eq!(state.layout_preset, LayoutPresetSelection::None, "the kind does not touch the selection");
    }

    /// The prompt's kind is recorded without a hand-off and names its preset; selecting a
    /// built-in copies the values it is given (its effective values).
    #[test]
    fn the_prompt_kind_selects_its_preset() {
        let mut state = TitleLayoutState::default();
        let mut settings = SharedCanvasSettings::default();
        let Some(preset) = state.record_prompt_kind(ComicType::Ribbon) else {
            panic!("ribbon has a preset");
        };
        let edited = CanvasLayout { page_spacing_px: 12, ..preset.factory() };
        state.select_builtin(preset, &edited, &mut settings);
        assert_eq!(settings.layout(), edited);
        assert_eq!(state.layout_preset, LayoutPresetSelection::Builtin(BuiltinLayoutPreset::Webtoon));
        assert_eq!(state.kind, Some(ComicType::Ribbon));
        assert_eq!(state.record_prompt_kind(ComicType::Custom), None);
        assert_eq!(state.kind, Some(ComicType::Custom));
        assert_eq!((state.take_kind_change(), state.take_unsaved_kind()), (None, None), "the prompt saves and hands over the kind itself");
    }

    /// S-110: the pane's saver writes the shared model's newest canvas settings, not the older
    /// snapshot its request carries (another canvas published after the pane queued the save), to
    /// both the title file and `user_config`. Scratch files only.
    #[test]
    fn the_pane_saver_writes_the_models_newest_canvas_settings() {
        let dir = tempfile::tempdir().unwrap_or_else(|err| panic!("test temp dir could not be created: {err}"));
        let project_file = dir.path().join("settings.json");
        let user_file = dir.path().join("user_config.json");
        let older = SharedCanvasSettings { show_bubbles: false, cache_pages: false, ..SharedCanvasSettings::default() };
        let mut model = BubblesModel::new_with_staging_probe(Vec::new(), dir.path().join("bubbles.json"), dir.path().join("unsaved_bubbles.json"), older.clone(), None, false);
        // The newer publish (show / cache back on) lands in the model after the pane queued `older`.
        model.set_canvas_settings(SharedCanvasSettings::default());
        let model = Arc::new(Mutex::new(model));

        let runtime = spawn_canvas_settings_save_worker(user_file.clone(), project_file.clone(), Some(Arc::clone(&model)), None);
        assert!(runtime.tx.send(Some(CanvasSettingsSaveRequest { snapshot: older, ..request(None, None) })).is_ok(), "the saver is running");
        join_canvas_settings_saver(stop_canvas_settings_saver(runtime));

        let read = |path: &Path| -> Value {
            let raw = std::fs::read_to_string(path).unwrap_or_else(|err| panic!("{} was not written: {err}", path.display()));
            serde_json::from_str(&raw).unwrap_or_else(|err| panic!("{} is not JSON: {err}", path.display()))
        };
        let project = read(&project_file);
        assert_eq!(project["canvas"]["show_bubbles"], Value::Bool(true));
        assert_eq!(project["canvas"]["cache_pages"], Value::Bool(true));
        assert_eq!(read(&user_file)["Canvas"]["cache_pages"], Value::Bool(true));
    }

    /// A value a canvas published itself (the ribbon dock tab's «show bubbles») reaches the pane's
    /// copy before the pane's next edit, and the pane's own write is not re-read.
    #[test]
    fn the_pane_adopts_canvas_edits_before_its_next_publish() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut model = BubblesModel::new_with_staging_probe(Vec::new(), dir.path().join("bubbles.json"), dir.path().join("unsaved_bubbles.json"), SharedCanvasSettings::default(), None, false);
        let mut pane = SharedCanvasSettings::default();
        let mut seen = 0;
        adopt_newer_model_canvas(&model, &mut pane, &mut seen);
        assert_eq!(seen, model.canvas_revision());

        // A canvas hides the bubbles and publishes.
        let mut canvas = model.canvas_snapshot();
        canvas.show_bubbles = false;
        model.set_canvas_settings(canvas);
        adopt_newer_model_canvas(&model, &mut pane, &mut seen);
        assert!(!pane.show_bubbles, "the canvas edit is adopted");

        // The pane edits and publishes; its write is not read back over a newer local edit.
        pane.aside_scale_pct = 150;
        model.set_canvas_settings(pane.clone());
        seen = model.canvas_revision();
        pane.aside_scale_pct = 160;
        adopt_newer_model_canvas(&model, &mut pane, &mut seen);
        assert_eq!(pane.aside_scale_pct, 160);
        assert!(!pane.show_bubbles);
    }

    /// The bubble order has no Settings control: the pane's whole-snapshot publish carries the
    /// value the Composition panel set, adopted before the pane's edit.
    #[test]
    fn the_panes_publish_keeps_the_bubble_order() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut model = BubblesModel::new_with_staging_probe(Vec::new(), dir.path().join("bubbles.json"), dir.path().join("unsaved_bubbles.json"), SharedCanvasSettings::default(), None, false);
        let mut pane = SharedCanvasSettings::default();
        let mut seen = 0;
        adopt_newer_model_canvas(&model, &mut pane, &mut seen);

        let mut canvas = model.canvas_snapshot();
        canvas.bubble_order_mode = ms_project::BubbleOrderMode::Order;
        model.set_canvas_settings(canvas);

        adopt_newer_model_canvas(&model, &mut pane, &mut seen);
        pane.aside_scale_pct = 150;
        model.set_canvas_settings(pane.clone());
        assert_eq!(model.canvas_snapshot().bubble_order_mode, ms_project::BubbleOrderMode::Order);
    }

    #[test]
    fn coalescing_keeps_a_pending_edit_the_newer_request_does_not_carry() {
        let merged = request(Some("shared edit"), None).absorb_newer(request(None, Some("project edit")));
        assert_eq!(merged.custom_spellcheck_words.as_deref(), Some("shared edit"));
        assert_eq!(merged.project_spellcheck_words.as_deref(), Some("project edit"));
        let newest = request(Some("old"), None).absorb_newer(request(Some("new"), None));
        assert_eq!(newest.custom_spellcheck_words.as_deref(), Some("new"));
    }

    /// A request queued together with the shutdown signal (persist, then drop) must still be
    /// written: the shutdown is honored only after the coalesced save.
    #[test]
    fn a_shutdown_queued_behind_saves_writes_the_coalesced_request_first() {
        let (tx, rx) = mpsc::channel();
        for request in [request(Some("first"), None), request(None, Some("project")), request(Some("last"), None)] {
            tx.send(Some(request)).expect("receiver alive");
        }
        tx.send(None).expect("receiver alive");
        // Anything after the stop signal belongs to no one and is not saved.
        tx.send(Some(request(Some("after stop"), None))).expect("receiver alive");
        let mut saved = Vec::new();
        run_canvas_settings_saver(&rx, |latest| saved.push((latest.custom_spellcheck_words.clone(), latest.project_spellcheck_words.clone())));
        assert_eq!(saved, vec![(Some("last".to_owned()), Some("project".to_owned()))]);
    }

    #[test]
    fn a_failed_write_makes_the_next_save_resend_the_list() {
        let mut synced = Some("alpha".to_owned());
        assert_eq!(words_to_send("alpha\nbeta", &mut synced).as_deref(), Some("alpha\nbeta"));
        // The saver reports that "alpha\nbeta" could not be written.
        remark_unsynced_after_failure(&mut synced, "alpha\nbeta");
        assert_eq!(words_to_send("alpha\nbeta", &mut synced).as_deref(), Some("alpha\nbeta"), "the unchanged list is retried");
        assert_eq!(words_to_send("alpha\nbeta", &mut synced), None, "and not re-sent once more");
        // A failure of an OLDER text does not disturb a newer baseline.
        remark_unsynced_after_failure(&mut synced, "alpha");
        assert_eq!(synced.as_deref(), Some("alpha\nbeta"));
    }
}

