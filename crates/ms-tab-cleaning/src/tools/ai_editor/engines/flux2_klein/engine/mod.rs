/*
File: cleaning/tools/ai_editor/engines/flux2_klein/engine/mod.rs

Purpose:
The FLUX.2 klein engine itself: the state it owns between frames, its `AiEngine` contract
with the host, and the polling that keeps that state current. This file is the root of
the `engine` module; the long-operation plumbing it starts and drains lives in
`actions.rs` beside it.

Main responsibilities:
- own `Flux2KleinEngine` — the settings and their saver (the shared `SettingsSaver`), the
  cached `.status` catalog, the large-model forecast / caps / floor reset (the shared
  `ResourcesController`), the token field (`HfTokenControl`), the prompt library (the shared
  `PromptCacheController`), the progress, the session and every worker channel;
- implement `AiEngine`: the sections the host draws, the mask layer it declares, the
  frame constraints it validates against, the marks modes it accepts (a separate reference
  by preference, or composited onto the region — never a transparent layer), the run it
  starts and the poll it answers with;
- validate a run request and turn it into the run's pixels (`run_input`);
- keep the derived state honest between frames: reload the settings once, save them when
  they settle, re-query the catalog when the paths change, re-arm the forecast when the
  region SIZE settles, and cancel the run in flight when the region moves;
- answer the questions the panel gates on — `pipeline_busy`, `model_readiness`,
  `status_for_current_paths`, `prompt_cache_state`, `catalog_snapshot`;
- for both variants (their packages are pinned in the app's catalog): own the
  `OcrModelDownloadController` (`downloads`) and drive it every frame (`poll_catalog_bundle`:
  probes, the automatic adoption, the end of a job), probe the installed weight formats and
  the bf16 transformer layout on a worker (`poll_installed_formats`), fold a change of the
  weight selection — formats or encoder source (`fold_resources_and_formats`,
  `note_weight_formats_changed`) and apply the catalog block's click (`apply_catalog_action`);
- name the work that makes leaving this engine unsafe (`switch_block_reason`), which is
  what closes the host's engine picker while a catalog download, verify or automatic
  adoption is in flight (on the package bundle or on the 4B object-removal LoRA);
- drive the object-removal LoRA's own one-spec bundle (`object_remove_lora_snapshot`,
  `apply_object_remove_lora_action`) and refuse a run whose wanted LoRA is not installed
  (`object_remove_lora_run_block_reason`, in `run_block_reason` and `start`, both runtimes);
- hand the panel the host's marks facts and return its marks request
  (`draw_parameters`: `ParametersCtx` in, `ParametersRequest` out).

Key structures:
- `Flux2KleinEngine`

Key functions:
- `AiEngine::start()`, `AiEngine::poll()`, `AiEngine::draw_parameters()`,
  `AiEngine::marks_support()`, `Flux2KleinEngine::run_input()`
- `Flux2KleinEngine::{poll_catalog_bundle, poll_installed_formats, fold_resources_and_formats}`
- `same_region()`, `same_region_size()`

Submodules:
- `actions.rs`: the start/poll pairs of the long operations — component actions, the HF
  token, the translator, the file pickers and the prompt-cache jobs.
- `sdcpp.rs`: the Stable-Diffusion.cpp state — the file/device status worker and the
  two-stage sd.cpp run (`Flux2SdcppState`).

Runtime: `requires_torch()` and the run gate follow `settings.runtime()`
(`flux2_runtime_run_block_reason`); `start` dispatches to `start_sdcpp` on sd.cpp, `poll` drains
both runtimes, `cancel` and `set_region` cancel both, and the backend queries (`.status`, the
forecast, the prompt-cache listing) are armed on PyTorch only (`note_runtime_changed` re-arms
them).

Notes:
Nothing here blocks the GUI thread: every start hands its work to an `ms_thread` worker
and every poll only drains a channel. The frame rectangle, the painted mask and the
pending result belong to the HOST and reach this type only through `AiEngine`.
*/

use super::*;

// The start/poll pairs of every long operation this engine runs.
mod actions;
// The Stable-Diffusion.cpp half: file resolution worker and the two-stage run.
mod sdcpp;
use sdcpp::*;

// ---------------------------------------------------------------------------------------
// The engine
// ---------------------------------------------------------------------------------------

/// The FLUX.2 klein engine of the «ИИ-редактор области» tool.
///
/// Everything here is engine-owned state; the frame rectangle, the painted mask and the
/// pending result belong to the host and reach this type only through `AiEngine`.
pub struct Flux2KleinEngine {
    /// Which checkpoint this instance is. It is fixed at construction and never changes:
    /// the two variants are separate engines in the picker, each with its own settings
    /// file, its own model directory and its own catalog bundle.
    pub(super) variant: Flux2Variant,
    pub(super) session: Flux2SessionState,
    /// The frame rectangle the forecast and the status line describe, `None` while the tool
    /// has no frame. Published by the host through [`AiEngine::set_region`].
    pub(super) region: Option<OverlayRectPx>,
    /// A region SIZE change is waiting for the frame's geometry to settle before it arms the
    /// forecast. It cannot be re-derived by comparing rectangles on the settling frame: the
    /// rectangle usually does not change on the frame the pointer is released, so the size
    /// change would be forgotten and the forecast would never be re-armed.
    pub(super) region_resize_pending: bool,
    /// User-facing line about the last run, shown in this engine's own panel under the
    /// progress bar. `None` while a run is in flight and before the first one.
    ///
    /// It carries only what NO OTHER SURFACE says: finished, recovered from an
    /// out-of-memory failure, failed, cancelled. "The run has started" is deliberately not
    /// among them — the progress bar directly above, the host's panel status line and the
    /// frame's chrome all report a running job already, and a fourth copy of that sentence
    /// only cost vertical space. A starting run therefore CLEARS this slot rather than
    /// writing to it, so the previous run's outcome cannot linger over a new one.
    pub(super) run_status: Option<String>,
    /// Every model path, prompt and parameter. Replaced wholesale by the initial load, and
    /// only while `dirty` is clear — an edit the user has already made outranks the file.
    pub(super) settings: Flux2KleinSettings,
    /// Channel of the initial settings load, `None` once it has landed.
    pub(super) settings_rx: Option<Receiver<Flux2SettingsLoad>>,
    /// What was wrong with the settings file, shown at the top of the panel: a damaged file
    /// moved aside (cleared by the next edit) or one that could not be (kept: saving stays
    /// blocked for the session).
    pub(super) settings_problem: Option<SettingsProblem>,
    /// The settings file could not be read or moved aside: it is NEVER written this
    /// session, so nothing overwrites it.
    pub(super) settings_save_blocked: bool,
    /// Whether the initial load has landed. Gates saving: writing before it would overwrite
    /// the user's file with the in-memory defaults.
    pub(super) settings_loaded: bool,
    /// A selection event (`AiEngine::on_selected`) arrived while the settings load was still in
    /// flight: its runtime decision runs right after the load is applied
    /// ([`Self::poll_settings_load_with`]), on the FILE's runtime, never on the defaults.
    pub(super) selection_pending: bool,
    /// Raised by every parameter change, cleared when a save is started. It is also what
    /// makes a user edit outrank a settings load that lands afterwards
    /// ([`Self::poll_settings_load`]).
    pub(super) dirty: bool,
    /// The settings writer: the write in flight, its failure line and the retry backoff
    /// (the shared `SettingsSaver`). Its `write` is [`save_flux2_settings`] in the product; a
    /// test injects a failing one (it must never write the user's real file).
    pub(super) saver: SettingsSaver<Flux2KleinSettings>,
    /// Component catalog; `None` until the first `.status` answer.
    pub(super) status: Option<Flux2Status>,
    pub(super) status_rx: Option<Receiver<Result<Flux2Status, String>>>,
    pub(super) status_error: Option<String>,
    /// Arms exactly ONE `.status` query, so a failing query cannot spawn a thread per
    /// frame. Re-armed whenever the PROMPT changes too: the answer's `prompt_cached`
    /// is about the prompt that travelled with the question.
    pub(super) status_wanted: bool,
    /// The trimmed prompt the query currently in flight was asked about, moved into
    /// `status_prompt` when its answer lands.
    pub(super) status_query_prompt: Option<String>,
    /// The trimmed prompt `status` describes. The cache line is shown only while it
    /// still equals the prompt in the field — otherwise the answer is about a prompt
    /// the user has already edited away from, and the honest state is "not known yet".
    pub(super) status_prompt: Option<String>,
    /// The effective paths the query currently in flight was asked about, moved into
    /// `status_paths` when its answer lands. The exact counterpart of
    /// `status_query_prompt`: the catalog is an answer about THREE PATHS as much as it is
    /// one about a prompt.
    pub(super) status_query_paths: Option<Flux2EffectivePaths>,
    /// The effective paths `status` describes. The presence half of the catalog counts
    /// only while they still equal [`Flux2KleinSettings::effective_paths`] — otherwise the
    /// answer is about files the user has already typed away from, and the honest verdict
    /// is `Unknown` ([`flux2_status_for_paths`]).
    pub(super) status_paths: Option<Flux2EffectivePaths>,
    /// The model's prompt LIBRARY between frames (the shared controller): the one operation in
    /// flight (build / rename / export / import, one channel because only one can run), the
    /// `.list` query with its one-shot arming (re-armed after a build or an import, after a
    /// catalog job and whenever the encoder changes), the preset-name field, the export file
    /// captured when its dialog opened, the outcome lines and the session-only fold flag.
    pub(super) prompt_cache: PromptCacheController,
    /// The `large_models.profiles` forecast (at most one request in flight, latest wins) and
    /// its one-shot arming, the «Пределы» caps buffer with its debounced writer, and the
    /// learned-floor reset. Armed whenever a parameter changed and, for the geometry, only by
    /// a SETTLED region SIZE change ([`AiEngine::set_region`]), so the forecast follows the
    /// controls without flooding the IPC from scrolling or dragging.
    pub(super) resources: ResourcesController,
    /// Whether a mask pixel was painted, as the host reported it the last time it drew the
    /// panel's run options ([`AiEngine::draw_run_options`]). Only the forecast query reads
    /// it — whether «Внимание только к маске» is in effect moves the forecast — and a stale
    /// value costs at most one forecast; the RUN derives its mode from the mask it is handed.
    /// It goes stale whenever the panel is not drawn: while «Редактор области» is collapsed
    /// or hidden, painting or clearing the mask does not reach it, so a forecast
    /// dispatched by something else (a settled resize, a settings load) forecasts with the
    /// old attention-mask term until the panel is drawn again and the change re-arms the
    /// query. Bounded, accepted: one wrong forecast, never a wrong run.
    pub(super) mask_painted: bool,
    pub(super) unload_rx: Option<Receiver<Result<(), String>>>,
    pub(super) unload_status: Option<String>,
    /// The per-component action (load / unload / move / warm up) that may be in flight.
    /// One channel and one operation, like the prompt cache: it holds the backend's one
    /// pipeline and claims the shared progress bar.
    pub(super) component_action_rx: Option<Receiver<Result<Flux2ComponentSnapshot, String>>>,
    /// What the action in flight is, kept so its outcome can name the component the user
    /// pressed and the failure log can carry the wire pair. Taken when the answer lands.
    pub(super) component_action_pending: Option<(Flux2ComponentId, Flux2ComponentAction)>,
    /// User-facing line about the last component action, shown under the residency block.
    pub(super) component_action_status: Option<String>,
    /// The Hugging Face token field and its secret-store worker. The buffer is NEVER
    /// persisted and never sent anywhere on its own: it is only what «Сохранить» hands to the
    /// OS secret store, cleared as soon as the store accepts it.
    pub(super) hf_token: HfTokenControl,
    /// The line saying that a switch of the encoder source changed the stored encoder format
    /// (`Flux2KleinSettings::set_encoder_source`), shown under the toggle; cleared by the next
    /// switch that keeps the format. Session state.
    pub(super) encoder_format_notice: Option<String>,
    pub(super) translate_rx: Option<Receiver<Result<String, String>>>,
    pub(super) translate_status: Option<String>,
    /// The open file dialog and what it was opened for; at most one at a time.
    pub(super) picker: Option<(Flux2PickerPurpose, ms_platform::file_dialog::PendingDialog)>,
    pub(super) progress: Arc<Mutex<EngineProgress>>,
    pub(super) ai_backend_available: bool,
    /// Whether the FIRST definite model verdict has already chosen the initial state of
    /// «Установка модели».
    ///
    /// Session state, and it exists because the verdict is not known on the frame the
    /// panel first draws: `.status` has not answered yet, so a `default_open` read from
    /// the verdict would always see `Unknown` and open the section on every launch,
    /// including on a machine where everything is installed. The section therefore starts
    /// folded and is opened ONCE, on the first `Missing` that lands; a `Ready` seeds it
    /// without opening anything. After that the user's own clicks are the only thing that
    /// moves it — a section forced open per frame cannot be closed.
    pub(super) install_section_seeded: bool,
    /// The open state «Установка модели» was LEFT IN by the previous drawn frame; `None`
    /// before the first one.
    ///
    /// Session state, and it exists to tell the user's clicks apart from this file's own
    /// `set_open`: a state that differs from what was recorded can only have been moved by
    /// the header (or Escape), and that retires the one-shot seeding. Without it a user who
    /// opens and closes the section while the verdict is still `Unknown` — the whole window
    /// a slow `.status` leaves open — gets it forced open again by the first `Missing`.
    pub(super) install_section_open_prev: Option<bool>,
    /// The explicit catalog download of this variant's pinned package: status probes, the
    /// download / verify job (with the gated-repository access check) and the automatic
    /// adoption of an unmarked existing download, all on its own workers. Polled every frame
    /// by [`Self::poll_catalog_bundle`].
    ///
    /// `Some` for every engine the product builds ([`Self::new`]); `None` only in a TEST
    /// process (`user_data_suppressed_by_tests`), where a real controller could adopt — hash and mark — the developer's real model
    /// files (test hygiene: a test never writes a document the running program owns).
    pub(super) downloads: Option<OcrModelDownloadController>,
    /// The installed-formats probe in flight ([`probe_flux2_installed_formats`] on a worker);
    /// its answer goes into `settings.installed_formats`, which decides the wire's candidate
    /// lists.
    pub(super) installed_formats_rx: Option<Receiver<Flux2InstalledFormats>>,
    /// Arms exactly ONE installed-formats probe: on construction, after a catalog job ends, on
    /// a change of the weight selection and on the refresh button.
    pub(super) installed_formats_wanted: bool,
    /// Says when files on disk may have changed: a catalog job's end, or a store revision move.
    pub(super) catalog_watch: CatalogDiskWatch,
    /// The Stable-Diffusion.cpp state: resolved files, saved device, the run in flight.
    pub(super) sdcpp: Flux2SdcppState,
    /// Whether the PyTorch runtime is present, as the host pushes it every frame. Read by the
    /// run gate on PyTorch, which then names Stable-Diffusion.cpp as the way out.
    pub(super) torch_available: bool,
}

/// The 9B engine, i.e. [`Flux2KleinEngine::new`] with [`Flux2Variant::Klein9B`].
///
/// It exists because that variant is the historic one and every `..Default::default()` in
/// this module's tests means it. The picker builds BOTH engines through `new` and never
/// through this, so a second variant can never be reached by forgetting to pass one.
impl Default for Flux2KleinEngine {
    fn default() -> Self {
        Self::new(Flux2Variant::Klein9B)
    }
}

impl Flux2KleinEngine {
    /// Builds the engine for one checkpoint and starts reading THAT variant's settings
    /// file on a worker thread.
    ///
    /// The variant is the only difference between the two instances the picker offers, and
    /// it is stamped into the in-memory settings straight away so that everything derived
    /// from them — the three model paths, the settings file a save lands in, the catalog
    /// bundle — describes this checkpoint even before the load returns.
    /// Visibility: the ENGINE CATALOG and nothing wider. `pub(super)` — the module's
    /// declared ceiling — would stop at `flux2_klein` and reject `all_engines`, which lives
    /// one level further out in `engines`; naming that module keeps the constructor as
    /// narrow as it can be while still reachable from the one place that builds an engine.
    #[must_use]
    pub(in crate::tools::ai_editor::engines) fn new(variant: Flux2Variant) -> Self {
        let mut engine = Self::at_rest();
        engine.variant = variant;
        engine.settings.variant = variant.wire().to_string();
        // Both variants download through the app's catalog. A test process gets no controller:
        // its automatic adoption would hash and mark the developer's real model files.
        if !user_data_suppressed_by_tests() {
            engine.downloads = Some(OcrModelDownloadController::new());
            engine.installed_formats_wanted = true;
        }
        engine.request_settings_load();
        engine
    }

    /// The engine's fields before anything is started: no channels, no cached answers,
    /// the 9B variant and default settings.
    ///
    /// Split out of [`Self::new`] so `Default` and `new` cannot drift, and so a test can
    /// build an engine without a settings-load worker behind it.
    fn at_rest() -> Self {
        Self {
            variant: Flux2Variant::Klein9B,
            session: Flux2SessionState::default(),
            region: None,
            region_resize_pending: false,
            run_status: None,
            settings: Flux2KleinSettings::default(),
            settings_rx: None,
            settings_problem: None,
            settings_save_blocked: false,
            settings_loaded: false,
            selection_pending: false,
            dirty: false,
            saver: SettingsSaver::new(save_flux2_settings, FLUX2_LOG_LABEL),
            status: None,
            status_rx: None,
            status_error: None,
            status_wanted: true,
            status_query_prompt: None,
            status_prompt: None,
            status_query_paths: None,
            status_paths: None,
            prompt_cache: PromptCacheController::default(),
            resources: ResourcesController::new(FLUX2_LARGE_MODEL, FLUX2_LOG_LABEL),
            unload_rx: None,
            unload_status: None,
            component_action_rx: None,
            component_action_pending: None,
            component_action_status: None,
            hf_token: HfTokenControl::default(),
            encoder_format_notice: None,
            translate_rx: None,
            translate_status: None,
            picker: None,
            progress: Arc::new(Mutex::new(EngineProgress::default())),
            mask_painted: false,
            ai_backend_available: false,
            install_section_seeded: false,
            install_section_open_prev: None,
            downloads: None,
            installed_formats_rx: None,
            installed_formats_wanted: false,
            catalog_watch: CatalogDiskWatch::default(),
            sdcpp: Flux2SdcppState::default(),
            torch_available: false,
        }
    }

    /// Reads THIS variant's settings file on a worker thread (never on the GUI thread).
    pub(super) fn request_settings_load(&mut self) {
        let variant = self.variant;
        let (tx, rx) = mpsc::channel();
        self.settings_rx = Some(rx);
        thread::spawn(move || {
            let _ = tx.send(load_flux2_settings(variant));
        });
    }

    /// Applies a finished settings load — UNLESS the user has already edited something, in
    /// which case the edit wins and the load is discarded.
    ///
    /// THE USER ALWAYS WINS, and this is the one place that decides it. The host draws an
    /// engine's panel body earlier in the frame than it polls that engine, so a value changed
    /// in the frames between construction and the load landing would otherwise be replaced by
    /// the file, silently. `dirty` is an exact witness of that case: nothing can clear it
    /// before the load lands, because [`Self::poll_and_maybe_save`] refuses to write until
    /// `settings_loaded` is set.
    ///
    /// The cost of choosing the edit is that the DISCARDED file is discarded whole — the
    /// fields the user did not touch keep their defaults and the save that follows writes
    /// them back. That is the accepted price of never losing a visible edit; per-field
    /// merging would need per-field dirt, which nothing else here has a use for. The load is
    /// still marked complete either way, so persistence unblocks and the surviving edit is
    /// what reaches the file.
    ///
    /// The memory forecast is re-armed only when the load actually replaced the settings: a
    /// discarded document changes nothing, and the edit that outranked it armed the forecast
    /// through [`Self::note_settings_changed`] already. A MIGRATED document marks the
    /// settings dirty, so it is written back once without the retired placement fields.
    ///
    /// A damaged settings file is reported (`settings_problem`) and, when it could not be
    /// moved aside, blocks saving for the session whichever document wins.
    ///
    /// A disconnected channel keeps the in-memory settings and unblocks saving, so a crashed
    /// loader cannot freeze persistence forever.
    ///
    /// A selection event deferred while the load was in flight (`selection_pending`) is decided
    /// right after the load completes, against this moment's capabilities.
    pub(super) fn poll_settings_load(&mut self) {
        self.poll_settings_load_with(AiCaps::current);
    }

    /// [`Self::poll_settings_load`] with the capability source of a deferred selection decision
    /// injected (tests pass a fixed snapshot; production reads `AiCaps::current`).
    pub(super) fn poll_settings_load_with(&mut self, caps: impl FnOnce() -> AiCaps) {
        self.receive_settings_load_with(None, caps);
    }

    /// [`Self::poll_settings_load_with`], blocking at most `wait` for a load still in flight
    /// (the teardown flush passes `teardown_load_wait`; `None` never blocks). Same edit-wins
    /// rule, same deferred selection decision.
    fn receive_settings_load_with(&mut self, wait: Option<Duration>, caps: impl FnOnce() -> AiCaps) {
        let Some(rx) = self.settings_rx.as_ref() else {
            return;
        };
        match take_settings_load(rx, wait, FLUX2_LOG_LABEL) {
            SettingsLoadAnswer::Landed(load) => {
                self.settings_save_blocked = load.save_blocked();
                self.settings_problem = load.problem.clone();
                if !self.dirty {
                    let mut settings = load.settings;
                    // Runtime state, never in the file: the probe's answer outlives the load.
                    settings.installed_formats = std::mem::take(&mut self.settings.installed_formats);
                    self.settings = settings;
                    self.resources.arm();
                    self.dirty = load.migrated;
                }
                self.settings_loaded = true;
                self.settings_rx = None;
            }
            SettingsLoadAnswer::Pending => return,
            SettingsLoadAnswer::Lost => {
                self.settings_loaded = true;
                self.settings_rx = None;
                // The file was never read: the in-memory settings are DEFAULTS, and a switch
                // decided on them would be saved over that file. The deferred event is dropped;
                // the next selection decides on what the session then holds.
                self.selection_pending = false;
            }
        }
        if std::mem::take(&mut self.selection_pending) {
            self.decide_runtime_on_selection(&caps());
        }
    }

    /// The selection-time runtime decision on LOADED settings: leaves an out-of-reach PyTorch
    /// for sd.cpp (the shared `sdcpp_auto_switch` rule) through the path a click on the switch
    /// takes, and logs it.
    fn decide_runtime_on_selection(&mut self, caps: &AiCaps) {
        if sdcpp_auto_switch(self.settings.runtime(), caps, sdcpp_route_available(), self.runtime_switch_block_reason().is_some()) {
            log_sdcpp_auto_switch(self.id());
            self.switch_runtime(ImageEditRuntime::SdCpp);
        }
    }

    /// Writes dirty settings on a worker thread, at most one save in flight, and never
    /// before the initial load finished (which would clobber the file).
    ///
    /// It is driven from [`AiEngine::poll`] and from nowhere else, which is why the host must
    /// poll the selected engine EVERY frame, panel visible or not: without that call nothing
    /// ever writes the settings file and every model path, memory step and prompt is lost on
    /// exit, with no error anywhere.
    ///
    /// A settings file that could not be read or moved aside is never written: the edits
    /// stay in memory (`dirty` kept) and the panel says why.
    ///
    /// A change is written only once it stayed unchanged for the shared
    /// `SETTINGS_SAVE_DEBOUNCE` (a dragged dial changes it every frame); [`AiEngine::poll`]
    /// wakes the GUI when that quiet time ends (`saver.wake_after`). A value still owed when
    /// the engine is dropped is flushed by the saver on a worker.
    ///
    /// A FAILED write is not success: `dirty` is restored, the localized reason is shown
    /// (`saver.error`), and the next attempt waits the shared `save_retry_delay` (2 s
    /// doubling to 60 s). A successful write clears all of it. `now` is the poll's clock.
    pub(super) fn poll_and_maybe_save(&mut self, now: Instant) {
        self.saver.poll(
            now,
            SaveGate { dirty: &mut self.dirty, loaded: self.settings_loaded, blocked: self.settings_save_blocked },
            &self.settings,
            |err| tf!("cleaning.tools.flux2_klein.settings_save_error", err = err),
        );
    }

    /// Polls the `.status` query and arms a new one when it is wanted, the backend is
    /// reachable and nothing else is running.
    pub(super) fn poll_and_maybe_query_status(&mut self) {
        if let Some(rx) = self.status_rx.as_ref() {
            match rx.try_recv() {
                Ok(Ok(status)) => {
                    self.status = Some(status);
                    self.status_error = None;
                    self.status_rx = None;
                    // The answer describes the prompt AND the paths that travelled with the
                    // question, either of which may already be several keystrokes behind
                    // the fields.
                    self.status_prompt = self.status_query_prompt.take();
                    self.status_paths = self.status_query_paths.take();
                }
                Ok(Err(err)) => {
                    self.status_error = Some(err);
                    self.status_rx = None;
                    self.status_query_prompt = None;
                    self.status_query_paths = None;
                }
                Err(TryRecvError::Disconnected) => {
                    self.status_rx = None;
                    self.status_query_prompt = None;
                    self.status_query_paths = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if self.status_wanted
            && self.ai_backend_available
            // `.status` is a question about the Python backend's model: not asked while the
            // engine runs on Stable-Diffusion.cpp (re-armed by the switch back).
            && self.settings.runtime() == ImageEditRuntime::PyTorch
            && self.status_rx.is_none()
            // A prompt-cache build holds the backend for as long as an encoder read takes,
            // and a component action for as long; asking about the catalog meanwhile only
            // queues a call behind it.
            // `.status` itself takes the lock a generation holds for its whole run, which
            // is also why the residency block reports `components_busy` instead of waiting.
            && !self.pipeline_busy()
        {
            self.status_wanted = false;
            // The catalog is a question ABOUT the paths in the settings, so they go
            // with the query; without them the backend answers about whatever it used
            // last, i.e. about nothing until a generation has succeeded. The PROMPT
            // travels for the same reason: `prompt_cached` is an answer about one
            // specific prompt, not about the tool in general. The mode goes as `false`:
            // there is no mask behind a catalog query, and the backend's own `.status`
            // probe forces the same value for the same reason.
            let normalized = self.settings.normalized();
            let params = normalized.to_params(false);
            self.status_query_prompt = Some(self.settings.prompt.trim().to_string());
            // Taken from the SAME value that built the params, so what is recorded is
            // literally what went on the wire and the guard below cannot compare the
            // answer against paths it was never asked about.
            self.status_query_paths = Some(normalized.effective_paths());
            let (tx, rx) = mpsc::channel();
            self.status_rx = Some(rx);
            thread::spawn(move || {
                let _ = tx.send(fetch_flux2_status(&params));
            });
        }
    }

    /// Whether the backend holds the embeddings of the prompt CURRENTLY in the field.
    ///
    /// `None` means "not known yet": no `.status` answer, an answer about a different
    /// prompt (the user has typed since), or a backend that does not report the field.
    /// A neutral line is shown for all three — reporting "not cached" for a question
    /// nobody has answered yet would be a guess, and the wrong one most of the time.
    pub(super) fn prompt_cache_state(&self) -> Option<bool> {
        prompt_cache_state_for(
            self.status_prompt.as_deref(),
            self.status.as_ref().and_then(|status| status.prompt_cached),
            &self.settings.prompt,
        )
    }

    /// The entry `.status` named for the prompt CURRENTLY in the field (the one a run would
    /// use), under the same guard as [`Self::prompt_cache_state`]: an answer about another
    /// prompt names nothing.
    pub(super) fn prompt_cache_status_entry(&self) -> Option<&PromptLibraryEntry> {
        self.prompt_cache_state()?;
        self.status.as_ref()?.prompt_cache_entry.as_ref()
    }

    /// The `.status` catalog, but only while it still describes the paths a run would use.
    ///
    /// THE accessor every presence judgement goes through, exactly as
    /// [`Self::prompt_cache_state`] is the one for the cache half of the same answer.
    /// The raw `status` field stays available for what is genuinely about the machine
    /// rather than about the paths — the residency block, the device line, the totals.
    pub(super) fn status_for_current_paths(&self) -> Option<&Flux2Status> {
        flux2_status_for_paths(
            self.status.as_ref(),
            self.status_paths.as_ref(),
            &self.settings.effective_paths(),
        )
    }

    /// THE verdict on whether the model is installed, guarded against a stale catalog.
    ///
    /// Both consumers — the panel's readiness line and the run gate — read this rather
    /// than calling [`flux2_model_readiness`] with the raw `status`, so an answer about
    /// paths the user has already edited away from can never refuse a run.
    pub(super) fn model_readiness(&self) -> Flux2ModelReadiness {
        flux2_model_readiness(
            &self.settings,
            self.status_for_current_paths(),
            self.prompt_cache_state(),
        )
    }

    /// Records a parameter change and re-arms the background answers it invalidated.
    ///
    /// The memory forecast is re-armed as a whole, because any parameter can move it (the
    /// «Постобработка» values are the host's, not this engine's settings). The
    /// `.status` catalog is re-asked only when the change moved the EFFECTIVE PATHS: the
    /// catalog is an answer about exactly those three paths, so a change that leaves them
    /// alone cannot make it stale — and arming unconditionally would fire an IPC per frame
    /// of a dragged wheel. A typed or pasted path correction reaches the backend through
    /// here; only the folder picker arms the query on its own.
    ///
    /// The one-off "the damaged file was moved aside" notice retires with the first edit;
    /// a blocked save keeps its line.
    pub(super) fn note_settings_changed(&mut self) {
        self.dirty = true;
        if matches!(self.settings_problem, Some(SettingsProblem::MovedAside(_))) {
            self.settings_problem = None;
        }
        self.resources.arm();
        if flux2_status_paths_stale(
            &self.settings.effective_paths(),
            self.status_paths.as_ref(),
            self.status_query_paths.as_ref(),
        ) {
            self.status_wanted = true;
        }
    }

    /// Drains the forecast query and asks the next question when one is armed
    /// ([`ResourcesController::poll_query`]). `region` is the frame rectangle's size; the
    /// engine's gate is a reachable backend and no long operation holding it.
    pub(super) fn poll_and_maybe_query_profiles(&mut self, region: Option<[usize; 2]>) {
        // The forecast is the Python backend's: not asked on Stable-Diffusion.cpp.
        let gate_open = self.ai_backend_available && !self.pipeline_busy() && self.settings.runtime() == ImageEditRuntime::PyTorch;
        let Self { resources, settings, mask_painted, .. } = self;
        resources.poll_query(region, gate_open, |size| Self::profiles_request(settings, *mask_painted, size));
    }

    /// The forecast question for the current settings and a `size` region.
    ///
    /// The forecast is about memory, which the working mode barely moves: the peak is set by
    /// the weights and the region size, not by which pixels the mask permits. The one
    /// exception is the prompt-attention mask, counted while it is in effect.
    ///
    /// An associated function over the two fields it reads (`settings`, `mask_painted`), so
    /// the query can be built while `resources` is borrowed mutably.
    pub(super) fn profiles_request(settings: &Flux2KleinSettings, mask_painted: bool, size: [usize; 2]) -> ProfilesRequest {
        let normalized = settings.normalized();
        let side = |px: usize| u32::try_from(px).unwrap_or(u32::MAX);
        ProfilesRequest {
            model: FLUX2_LARGE_MODEL.to_string(),
            params: normalized.to_profiles_params(mask_painted),
            region: [side(size[0]), side(size[1])],
            steps: Some(normalized.steps),
            // No top-level format: the backend plans the format the params SELECT
            // (`transformer_format` / `*_formats`, sent only while the weight formats are in
            // effect), so the answer describes the run these params would start.
            format: None,
            choice: normalized.step_choice(),
            // FLUX.2 conditions on no reference images of its own: no `shape.references`.
            references: Vec::new(),
        }
    }

    /// Marks the held forecast stale and re-arms it: the machine changed under it (a run
    /// finished, weights moved, the caps or the learned floor changed, the backend came back).
    pub(super) fn invalidate_forecast(&mut self) {
        self.resources.invalidate();
    }

    /// The download block's view of the catalog bundle the current selection needs
    /// ([`flux2_catalog_bundle`]); `None` without a controller (a test build) or outside
    /// download mode.
    pub(super) fn catalog_snapshot(&self) -> Option<OcrModelPanelSnapshot> {
        let downloads = self.downloads.as_ref()?;
        let bundle = flux2_catalog_bundle(&self.settings);
        (!bundle.is_empty()).then(|| downloads.panel_snapshot(&bundle))
    }

    /// Drives the catalog download every frame, panel visible or not: probes the current
    /// bundle's never-probed specs (which also registers it for the automatic adoption),
    /// applies the controller's worker events, notices the end of a catalog job and runs the
    /// installed-formats probe. Returns `true` while the GUI must keep repainting.
    ///
    /// A job's end (download, verify or adoption of ANY bundle) or a moved store revision (a
    /// delete, a job seen elsewhere) means files on disk may have
    /// changed: the installed formats, the `.status` catalog, the forecast and the prompt-cache
    /// listing (the encoder family follows the encoder files) are all asked again.
    pub(super) fn poll_catalog_bundle(&mut self) -> bool {
        let bundle = flux2_catalog_bundle(&self.settings);
        let Some(downloads) = self.downloads.as_mut() else {
            return false;
        };
        downloads.probe_unknown(&bundle);
        // The object-removal LoRA is its own bundle, probed only while the user wants it: its
        // row in the panel needs the state, the run gate does not (`installed_formats`).
        if self.settings.object_remove_lora_wanted() {
            downloads.probe_unknown(&FLUX2_OBJECT_REMOVE_LORA_BUNDLE);
        }
        let mut repaint = downloads.poll() || downloads.is_active();
        // An empty bundle (manual mode) still sees another bundle's job as `other_download`,
        // so a download left running across a mode switch is not missed.
        let running = catalog_job_running(&downloads.panel_snapshot(&bundle));
        if self.catalog_watch.disk_may_have_changed(running) {
            self.installed_formats_wanted = true;
            self.sdcpp.want_resolve();
            self.status_wanted = true;
            self.prompt_cache.arm_list();
            self.invalidate_forecast();
        }
        repaint |= self.poll_installed_formats();
        repaint
    }

    /// Drains the installed-formats probe into `settings.installed_formats` and starts the
    /// next one when armed. A changed answer re-arms the forecast (the candidate lists it sends,
    /// `format_candidates`, follow it) and, when the probed bf16 transformer layout moved the
    /// effective paths, the `.status` catalog too (the bundle follows on its own: the next
    /// `poll_catalog_bundle` probes the new one). Returns `true` while a probe is in flight.
    pub(super) fn poll_installed_formats(&mut self) -> bool {
        if let Some(rx) = self.installed_formats_rx.as_ref() {
            match rx.try_recv() {
                Ok(found) => {
                    self.installed_formats_rx = None;
                    if found != self.settings.installed_formats {
                        self.settings.installed_formats = found;
                        self.resources.arm();
                        if flux2_status_paths_stale(&self.settings.effective_paths(), self.status_paths.as_ref(), self.status_query_paths.as_ref()) {
                            self.status_wanted = true;
                        }
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.installed_formats_rx = None;
                    ms_log::runtime_log::log_warn(format!(
                        "[cleaning] FLUX.2 klein {}: the installed-formats probe ended without an answer; the candidate lists keep the previous set",
                        self.variant.wire()
                    ));
                }
            }
        }
        if self.installed_formats_wanted && self.installed_formats_rx.is_none() && self.downloads.is_some() {
            self.installed_formats_wanted = false;
            let variant = self.variant;
            let root = config::side_models_dir();
            let (tx, rx) = mpsc::channel();
            self.installed_formats_rx = Some(rx);
            // Stat-only, but still filesystem I/O: never on the GUI thread.
            thread::spawn(move || {
                // A closed channel means the engine was dropped meanwhile: nobody reads it.
                let _ = tx.send(probe_flux2_installed_formats(&root, variant));
            });
        }
        self.installed_formats_rx.is_some()
    }

    /// Folds what the memory widget did this frame and reacts to a change of the weight
    /// selection made anywhere in the panel (the two pickers, a format row of either axis, a
    /// format suggestion, the uncensored toggle).
    ///
    /// The widget already wrote a picked step pair (and a picked transformer row) into the
    /// settings it was handed; a suggestion is written here, and the caps and the floor reset
    /// go to the controller. The transformer format is handed to the fold only while the
    /// weight formats are in effect (download mode) — in manual mode a format action is
    /// logged and ignored. `selection_before` is the selection the frame began with: a change
    /// saves the setting and re-arms the status and the forecast (the settings-change path)
    /// plus the bundle probe ([`Self::note_weight_formats_changed`]).
    pub(super) fn fold_resources_and_formats(
        &mut self,
        actions: Vec<ResourcesAction>,
        selection_before: Flux2WeightSelection,
    ) {
        let mut choice = self.settings.step_choice();
        let before = choice;
        let transformer_format = self.settings.weight_formats_in_effect().then_some(&mut self.settings.transformer_format);
        let mut resources_changed = self.resources.fold(actions, &mut choice, transformer_format);
        if choice != before {
            resources_changed |= self.settings.set_step_choice(choice);
        }
        if resources_changed {
            self.note_settings_changed();
        }
        let selection_after = self.settings.weight_selection();
        if selection_after != selection_before {
            let encoder_changed = selection_after.source != selection_before.source || selection_after.text_encoder != selection_before.text_encoder;
            self.note_weight_formats_changed(encoder_changed);
        }
    }

    /// Re-asks everything the weight selection decides on the disk side: the new bundle's
    /// status (even specs probed before: the user may have changed the disk), the installed
    /// formats, and, when the ENCODER (its source or format) moved, the prompt-cache listing
    /// (its family follows the encoder files). The forecast and `.status` were re-armed by the
    /// settings change itself.
    pub(super) fn note_weight_formats_changed(&mut self, encoder_changed: bool) {
        let bundle = flux2_catalog_bundle(&self.settings);
        if let Some(downloads) = self.downloads.as_mut()
            && !bundle.is_empty()
        {
            downloads.request_bundle_status(&bundle);
        }
        self.installed_formats_wanted = true;
        if encoder_changed {
            self.prompt_cache.arm_list();
        }
    }

    /// Applies a click of the catalog download block to the bundle the current selection
    /// needs. The block is drawn only while its snapshot describes that very bundle, so the
    /// action can never land on another one.
    pub(super) fn apply_catalog_action(&mut self, action: ModelDownloadAction) {
        let bundle = flux2_catalog_bundle(&self.settings);
        let Some(downloads) = self.downloads.as_mut() else {
            return;
        };
        match action {
            ModelDownloadAction::Download => downloads.start_download(&bundle),
            ModelDownloadAction::Verify => downloads.start_verify(&bundle),
            ModelDownloadAction::Cancel => downloads.cancel(),
            ModelDownloadAction::None => {}
        }
    }

    /// The object-removal LoRA's download row ([`FLUX2_OBJECT_REMOVE_LORA_BUNDLE`]); `None`
    /// without a controller (a test build) or while the LoRA is not wanted.
    pub(super) fn object_remove_lora_snapshot(&self) -> Option<OcrModelPanelSnapshot> {
        let downloads = self.downloads.as_ref()?;
        self.settings.object_remove_lora_wanted().then(|| downloads.panel_snapshot(&FLUX2_OBJECT_REMOVE_LORA_BUNDLE))
    }

    /// Applies a click of the LoRA's download row to the LoRA's own bundle.
    pub(super) fn apply_object_remove_lora_action(&mut self, action: ModelDownloadAction) {
        let Some(downloads) = self.downloads.as_mut() else {
            return;
        };
        match action {
            ModelDownloadAction::Download => downloads.start_download(&FLUX2_OBJECT_REMOVE_LORA_BUNDLE),
            ModelDownloadAction::Verify => downloads.start_verify(&FLUX2_OBJECT_REMOVE_LORA_BUNDLE),
            ModelDownloadAction::Cancel => downloads.cancel(),
            ModelDownloadAction::None => {}
        }
    }

    /// The run gate's LoRA half ([`object_remove_lora_block_reason`]), on both runtimes: the
    /// LoRA is wanted and the last probe did not see it installed. The refusal names the
    /// download button its row offers, or — before the row has a state, or in a test build —
    /// the plain "Download (size)" caption of the LoRA.
    pub(super) fn object_remove_lora_run_block_reason(&self) -> Option<String> {
        object_remove_lora_block_reason(self.settings.object_remove_lora_wanted(), self.settings.installed_formats.object_remove_lora, || {
            self.object_remove_lora_snapshot()
                .as_ref()
                .and_then(offered_download_label)
                .unwrap_or_else(|| download_button_label(FLUX2_OBJECT_REMOVE_LORA_BUNDLE.iter().fold(0_u64, |total, spec| total.saturating_add(spec.total_bytes()))))
        })
    }

    /// Drains the unload channel into the status line under the parameter section.
    pub(super) fn poll_unload(&mut self) {
        let Some(rx) = self.unload_rx.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(())) => {
                self.unload_rx = None;
                self.unload_status =
                    Some(t!("cleaning.tools.flux2_klein.unload_done_status").to_string());
                // The pipeline is gone, so the resident/device fields of the catalog
                // are stale.
                self.status_wanted = true;
            }
            Ok(Err(err)) => {
                self.unload_rx = None;
                self.unload_status = Some(tf!("cleaning.inpaint.unload_error", err = err));
            }
            Err(TryRecvError::Disconnected) => self.unload_rx = None,
            Err(TryRecvError::Empty) => {}
        }
    }

    /// Whether one of the three long operations holds the backend's pipeline and the
    /// shared progress bar. See [`flux2_pipeline_busy`] for why all three count.
    pub(super) fn pipeline_busy(&self) -> bool {
        flux2_pipeline_busy(
            self.session.run_rx.is_some(),
            self.prompt_cache.busy(),
            self.component_action_rx.is_some(),
        ) || self.session.abandoned.busy()
    }

    /// The same rule with the GENERATION taken out: true while an operation OTHER than a
    /// run holds the pipeline.
    ///
    /// This is what the run gate reads. It cannot read [`Self::pipeline_busy`], which is
    /// true during a run and would make the run button explain itself away mid-run; and it
    /// must not read nothing, because a generation started under a `.prompt_cache.build` or
    /// a `.component_action` would queue behind it and steal its progress bar.
    ///
    /// A CANCELLED run whose worker has not ended counts too: it still holds the backend, and
    /// a run started now would queue behind it (`session.abandoned`).
    pub(super) fn non_run_pipeline_busy(&self) -> bool {
        flux2_pipeline_busy(
            false,
            self.prompt_cache.busy(),
            self.component_action_rx.is_some(),
        ) || self.session.abandoned.busy()
    }

    /// Starts a run on Stable-Diffusion.cpp: the sd.cpp gate, the request's own checks
    /// ([`Self::run_input`]), then the two-stage run with the resolved files.
    ///
    /// # Errors
    /// The gate's reason, or whatever `run_input` refuses the request for.
    fn start_sdcpp(&mut self, request: EngineRunRequest) -> Result<(), String> {
        if let Some(reason) = self.sdcpp_run_block_reason() {
            return Err(reason);
        }
        // `Some(Ok(_))` is what the gate just let through; any other answer would have refused.
        let Some(Ok(files)) = self.sdcpp.files_for(&self.settings).cloned() else {
            return Err(t!("cleaning.tools.flux2_klein.sdcpp_files_checking_status").to_string());
        };
        let variant = request.variant_index;
        let input = Self::run_input(request)?;
        self.sdcpp.start(input, self.settings.for_variant(variant, FLUX2_SDCPP_SEED_MAX).normalized(), files)?;
        self.run_status = None;
        Ok(())
    }

    /// The kind of the model job running on the current selection's bundle; another model's job
    /// (a process-wide slot, a Settings download say) answers `None`.
    fn own_catalog_job(&self) -> Option<JobKind> {
        self.downloads.as_ref()?.running_job_on(&flux2_catalog_bundle(&self.settings))
    }

    /// Why the PyTorch / Stable-Diffusion.cpp switch is closed: a catalog job on this engine's
    /// bundle, or any operation of either runtime in flight
    /// ([`flux2_runtime_switch_block_reason`]).
    pub(super) fn runtime_switch_block_reason(&self) -> Option<String> {
        flux2_runtime_switch_block_reason(
            catalog_switch_block_reason(self.own_catalog_job()),
            self.pipeline_busy(),
            self.sdcpp.busy(),
        )
    }

    /// The readiness of the sd.cpp runtime for this engine: the process-global status (one
    /// short lock), the `--no-ai` / platform gate and the saved device the status worker read.
    pub(super) fn sdcpp_readiness(&self) -> SdCppReadiness {
        SdCppReadiness::of(&ms_sdcpp::snapshot(), AiRouteKind::SdCpp.availability(&ms_local_ai::local_ai::process()), self.sdcpp.device())
    }

    /// The run gate on Stable-Diffusion.cpp ([`flux2_sdcpp_run_block_reason`]): a cancelled
    /// sd.cpp run still ending (a run in flight is the host's own lock), the readiness, the
    /// resolved files, the prompt; then a pinned seed sd.cpp cannot take
    /// ([`flux2_sdcpp_seed_block_reason`]).
    pub(super) fn sdcpp_run_block_reason(&self) -> Option<String> {
        flux2_sdcpp_run_block_reason(self.sdcpp.abandoned.busy(), &self.sdcpp_readiness(), self.sdcpp.files_for(&self.settings), &self.settings.prompt)
            .or_else(|| flux2_sdcpp_seed_block_reason(&self.settings))
    }

    /// Moves the runtime to `runtime` the way a click on the panel's switch does: the settings
    /// change (saved) and `note_runtime_changed`. Used by the automatic switch
    /// (`AiEngine::on_selected`); the panel's click takes the same two steps after its draw.
    fn switch_runtime(&mut self, runtime: ImageEditRuntime) {
        if self.settings.set_runtime(runtime) {
            self.note_settings_changed();
            self.note_runtime_changed();
        }
    }

    /// Re-arms what the runtime switch changed: back on PyTorch the backend's answers
    /// (`.status`, the forecast, the prompt-cache listing) are asked again; either way the
    /// catalog bundle (it follows the runtime) is re-probed, and on sd.cpp its files resolved.
    pub(super) fn note_runtime_changed(&mut self) {
        match self.settings.runtime() {
            ImageEditRuntime::PyTorch => {
                self.status_wanted = true;
                self.invalidate_forecast();
                self.prompt_cache.arm_list();
            }
            ImageEditRuntime::SdCpp => self.sdcpp.want_resolve(),
        }
        self.note_weight_formats_changed(false);
    }

    /// Size requirements this engine imposes on the frame rectangle, in source page pixels.
    ///
    /// Not a `const`: `max_area` is a `u64` and the limit is declared in `usize`, and a
    /// saturating widening is not available in a constant. Saturating rather than panicking
    /// keeps the comparison monotonic on a target where the two widths differ.
    pub(super) fn frame_constraints() -> FrameConstraints {
        FrameConstraints {
            multiple: FLUX2_SELECTION_MULTIPLE,
            min_side: FLUX2_MIN_SELECTION_PX,
            max_area: Some(u64::try_from(FLUX2_MAX_SELECTION_AREA_PX2).unwrap_or(u64::MAX)),
            aspect: Some(AspectLimit::symmetric(FLUX2_MAX_SELECTION_ASPECT)),
            ..FrameConstraints::UNCONSTRAINED
        }
    }

    /// Region size the forecast and the status line describe, `None` without a frame.
    pub(super) fn region_size(&self) -> Option<[usize; 2]> {
        self.region.map(|rect| [rect.w, rect.h])
    }

    /// Turns the host's request into the pixels one run sends, or refuses it.
    ///
    /// The size guarantees of `EngineRunRequest` are CHECKED rather than trusted: a request
    /// whose region, mask or marks reference does not match `rect_px` would otherwise be
    /// encoded onto the wire and rejected by the backend with a message about the protocol
    /// instead of about the region. The user-facing refusal names the region; the numbers
    /// go to the log.
    ///
    /// `RunMarks::Reference` becomes the run's extra reference image; `RunMarks::Layer`
    /// cannot reach this engine by contract (`marks_support` does not offer it), so a host
    /// that sends one anyway is refused and logged rather than having its marks silently
    /// dropped. The working mode is decided here too, through [`mask_for_run`].
    ///
    /// # Errors
    /// Returns a localized message when the region, the masks or the marks reference do
    /// not match `rect_px`, when the marks arrive as a transparent layer, or when the
    /// region size breaks a model constraint.
    pub(super) fn run_input(request: EngineRunRequest) -> Result<Flux2RunInput, String> {
        let EngineRunRequest {
            page_idx,
            rect_px,
            region,
            masks,
            marks,
            variant_index: _,
        } = request;
        let reference = match marks {
            RunMarks::None => None,
            RunMarks::Reference(reference) => Some(reference),
            RunMarks::Layer(layer) => {
                ms_log::runtime_log::log_error(format!(
                    "[cleaning] FLUX.2 klein was handed the marks as a transparent {}x{} layer, which it does not support (marks_support offers SeparateReference and OverlayOnRegion only): page {page_idx}, rect {}x{} at ({}, {}); run refused",
                    layer.width(),
                    layer.height(),
                    rect_px.w,
                    rect_px.h,
                    rect_px.x,
                    rect_px.y
                ));
                return Err(t!("cleaning.tools.area_editor.marks_mode_unsupported_hint").to_string());
            }
        };
        let size = [rect_px.w, rect_px.h];
        let expected_bytes = rect_px.w.saturating_mul(rect_px.h);
        let mask_ok = masks.len() == 1 && masks[0].len() == expected_bytes;
        let reference_ok = reference.as_ref().is_none_or(|reference| reference.size == size);
        if region.size != size || !mask_ok || !reference_ok {
            ms_log::runtime_log::log_warn(format!(
                "[cleaning] FLUX.2 klein run request does not match the frame: page {page_idx}, rect {}x{} at ({}, {}), region {}x{}, {} mask layer(s) of {:?} bytes, expected {expected_bytes}, marks reference {:?}",
                rect_px.w,
                rect_px.h,
                rect_px.x,
                rect_px.y,
                region.size[0],
                region.size[1],
                masks.len(),
                masks.iter().map(Vec::len).collect::<Vec<_>>(),
                reference.as_ref().map(|reference| reference.size)
            ));
            return Err(t!("cleaning.region.invalid_selection_size_error").to_string());
        }
        // Re-validated here as well as on the worker: the frame snaps to the same
        // constraints, but a host that hands over another size must be told which rule it
        // broke rather than have the backend refuse the blob.
        if let Some(reason) = region_block_reason(size) {
            return Err(reason);
        }
        // The mode is decided HERE, from the mask the host handed over, and nowhere else:
        // an empty layer becomes the solid buffer the whole-region mode requires, while a
        // painted one travels verbatim. The host's layer is never overwritten either way.
        let (mask, whole_region) = mask_for_run(&masks[0]);
        Ok(Flux2RunInput {
            region,
            reference,
            mask,
            whole_region,
            mask_size: size,
        })
    }
}

/// Whether two frame rectangles describe the same region.
///
/// `OverlayRectPx` derives no `PartialEq`, and adding one to the canvas types for this
/// engine alone is not this module's call.
pub(super) fn same_region(a: Option<&OverlayRectPx>, b: Option<&OverlayRectPx>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.x == b.x && a.y == b.y && a.w == b.w && a.h == b.h,
        (Some(_), None) | (None, Some(_)) => false,
    }
}

/// Whether two frame rectangles describe the same region SIZE.
///
/// Separate from [`same_region`] because the memory forecast is a question about the SIZE
/// alone: a rectangle that only moved forecasts identically, and asking the backend again
/// would be a round trip per scrolled pixel.
pub(super) fn same_region_size(a: Option<&OverlayRectPx>, b: Option<&OverlayRectPx>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.w == b.w && a.h == b.h,
        (Some(_), None) | (None, Some(_)) => false,
    }
}

impl AiEngine for Flux2KleinEngine {
    /// The value the shared `SettingsSaver` still owes, written now on the teardown worker. A
    /// settings load still in flight is awaited first while an edit is owed (bounded, the
    /// shared `teardown_load_wait`) and applied under the edit-wins rule, so its gate is the real
    /// one and an edit made before it landed is written instead of dropped.
    fn flush_settings_blocking(&mut self) {
        self.receive_settings_load_with(teardown_load_wait(self.dirty), AiCaps::current);
        self.saver.flush_blocking(
            SaveGate { dirty: &mut self.dirty, loaded: self.settings_loaded, blocked: self.settings_save_blocked },
            &self.settings,
        );
    }

    fn id(&self) -> &'static str {
        self.variant.engine_id()
    }

    fn title(&self) -> String {
        self.variant.title().to_string()
    }

    fn section(&self) -> EngineSection {
        EngineSection::WithPrompt
    }

    /// Only the PyTorch runtime needs Torch; on Stable-Diffusion.cpp the host's Torch rule
    /// does not apply.
    fn requires_torch(&self) -> bool {
        self.settings.runtime() == ImageEditRuntime::PyTorch
    }

    /// PyTorch or Stable-Diffusion.cpp, whichever the switch shows: the picker button is open
    /// while either runtime is available (`AiCaps` folds `--no-ai`, the platform and the sd.cpp
    /// install into the sd.cpp half).
    fn ai_requirement(&self) -> Option<AiRequirement> {
        Some(AiRequirement::TorchOrSdcpp)
    }

    /// Decides the runtime on the user's selection ([`Self::decide_runtime_on_selection`]) —
    /// but NEVER on settings that have not been loaded: the in-memory defaults say PyTorch, and
    /// a change made now would mark them dirty and make the late load discard the user's file.
    /// While the load is in flight the event is remembered and decided when it lands.
    fn on_selected(&mut self, caps: &AiCaps) {
        self.poll_settings_load();
        if self.settings_rx.is_some() {
            self.selection_pending = true;
            return;
        }
        self.decide_runtime_on_selection(caps);
    }

    fn constraints(&self) -> FrameConstraints {
        Self::frame_constraints()
    }

    /// ONE layer: the area the model is allowed to change. A second layer would have no
    /// meaning on the wire — the request carries exactly one mask.
    fn mask_layers(&self) -> Vec<MaskLayerSpec> {
        vec![MaskLayerSpec {
            tint: FLUX2_MASK_TINT,
            label_key: "cleaning.tools.flux2_klein.mask_heading",
        }]
    }

    /// Unconditionally `true`: an empty mask is not a missing input here, it is the
    /// whole-region MODE ([`mask_for_run`] turns it into a solid mask at run time). There
    /// is no parameter left that could make it `false`, so the host's per-frame re-read
    /// costs nothing and simply keeps agreeing with this.
    fn allows_empty_mask(&self) -> bool {
        true
    }

    /// A separate reference is preferred: the region stays clean and the marks travel as
    /// diffusers' `image_reference`, one extra condition image beside the region the
    /// pipeline already conditions on. Compositing onto the region is offered too. A
    /// transparent layer is NOT: the pipeline converts every condition image to RGB, so the
    /// alpha that makes it a layer would be flattened away before the model saw it.
    fn marks_support(&self) -> MarksSupport {
        MarksSupport::new(MarksMode::SeparateReference).with(MarksMode::OverlayOnRegion)
    }

    /// Always `true`: every run answers RAW pixels (`EnginePoll::DoneRaw`), and the host
    /// finishes them with its own «Постобработка» settings.
    fn answers_raw(&self) -> bool {
        true
    }

    /// The panel body ([`Flux2PanelCtx::draw`]). The only thing it asks of the host is the
    /// marks mode and colour the object-removal LoRA's «Применить» sets.
    fn draw_parameters(&mut self, ui: &mut egui::Ui, host: ParametersCtx<'_>) -> ParametersRequest {
        let mut host_request = ParametersRequest::default();
        let mut settings_changed = false;
        let mut want_status = false;
        let mut want_forecast = false;
        let mut resources_actions: Vec<ResourcesAction> = Vec::new();
        let mut unload_requested = false;
        let mut translate_requested = false;
        let mut prompt_cache_action: Option<PromptCacheAction> = None;
        let mut component_action: Option<(Flux2ComponentId, Flux2ComponentAction)> = None;
        let mut picker_requested: Option<Flux2PickerPurpose> = None;
        let mut hf_token_action: Option<HfTokenAction> = None;
        // Read before the destructure: it is a process-wide global, not a field the
        // context can borrow.
        let hf_token_state = ms_sysprobe::hf_token::hf_token_state();
        // Copied out before the destructure borrows `self` apart: the panel needs it in
        // several blocks and it is `Copy`.
        let variant = self.variant;
        // Read before the destructure below borrows `settings` apart: the cache state is
        // derived from `status` AND `settings`, so it cannot be computed while both are
        // held by the context.
        let prompt_cache_state = self.prompt_cache_state();
        // Same reason: the entry `.status` named for the typed prompt (guarded the same way).
        let prompt_cache_status_entry = self.prompt_cache_status_entry().cloned();
        // A change of the «Нет» stash owes a save and re-asks nothing.
        let mut uncached_changed = false;
        // Same reason, and the staleness guard it applies reads `status_paths`, which the
        // destructure below does not hand out: the panel gets the finished verdict.
        let readiness = self.model_readiness();
        // Same reason, and it reads three receivers the destructure hands out separately.
        let pipeline_busy = self.pipeline_busy();
        let region = self.region_size();
        // The catalog download block (download mode): its snapshot is taken here, before the
        // format combos or the toggle may move the bundle this frame; the block is drawn only
        // while the snapshot still describes the bundle the selection needs.
        let catalog_snapshot = self.catalog_snapshot();
        let bundle_missing = catalog_snapshot.as_ref().is_some_and(|snapshot| catalog_bundle_missing(&snapshot.state));
        let mut catalog_action = ModelDownloadAction::None;
        // The object-removal LoRA's own row (4B, switch on), taken before the switch may move.
        let object_remove_lora_snapshot = self.object_remove_lora_snapshot();
        let mut object_remove_lora_action = ModelDownloadAction::None;
        // The gated repositories the token row is drawn for: those of the bundle's specs the
        // controller has not seen installed (its last probe; nothing here touches the disk).
        let gated_repos = catalog_gated_repos_missing(&flux2_catalog_bundle(&self.settings), |spec| {
            self.downloads.as_ref().is_some_and(|downloads| matches!(downloads.state_for(spec.id), OcrModelDownloadState::Installed))
        });
        let selection_before = self.settings.weight_selection();
        // The runtime switch and the sd.cpp blocks: read before the destructure (they combine
        // several fields and process-global answers). The status snapshot is one short lock.
        let runtime_before = self.settings.runtime();
        let runtime_switch_blocked = self.runtime_switch_block_reason();
        let pytorch_unavailable = pytorch_unavailable_reason(&AiCaps::current());
        let sdcpp_status = ms_sdcpp::snapshot();
        let sdcpp_local = AiRouteKind::SdCpp.availability(&ms_local_ai::local_ai::process());
        let sdcpp_device = self.sdcpp.device().cloned();
        let sdcpp_files = self.sdcpp.files_for(&self.settings).cloned();
        let mut sdcpp_unload_requested = false;
        let sdcpp_run_busy = self.sdcpp.busy();
        {
            let Self {
                settings,
                status,
                status_error,
                resources,
                settings_problem,
                saver,
                unload_status,
                component_action_status,
                translate_status,
                translate_rx,
                prompt_cache,
                install_section_seeded,
                install_section_open_prev,
                hf_token,
                encoder_format_notice,
                ai_backend_available,
                ..
            } = self;
            let mut panel = Flux2PanelCtx {
                variant,
                settings,
                status: status.as_ref(),
                status_error: status_error.as_deref(),
                resources: resources.view(*ai_backend_available),
                settings_problem: settings_problem.as_ref(),
                save_error: saver.error.as_deref(),
                unload_status,
                component_action_status: component_action_status.as_deref(),
                pipeline_busy,
                translate_status: translate_status.as_deref(),
                translate_busy: translate_rx.is_some(),
                prompt_cache_state,
                prompt_cache_status_entry: prompt_cache_status_entry.as_ref(),
                prompt_cache,
                install_section_seeded,
                install_section_open_prev,
                readiness,
                hf_token_state,
                hf_token_busy: hf_token.busy(),
                hf_token_input: &mut hf_token.input,
                hf_token_status: hf_token.status.as_deref(),
                gated_repos: &gated_repos,
                encoder_format_notice,
                ai_backend_available: *ai_backend_available,
                settings_changed: &mut settings_changed,
                uncached_changed: &mut uncached_changed,
                want_status: &mut want_status,
                want_forecast: &mut want_forecast,
                resources_actions: &mut resources_actions,
                unload_requested: &mut unload_requested,
                translate_requested: &mut translate_requested,
                prompt_cache_action: &mut prompt_cache_action,
                component_action: &mut component_action,
                picker_requested: &mut picker_requested,
                hf_token_action: &mut hf_token_action,
                catalog_snapshot: catalog_snapshot.as_ref(),
                bundle_missing,
                catalog_action: &mut catalog_action,
                host,
                host_request: &mut host_request,
                object_remove_lora_snapshot: object_remove_lora_snapshot.as_ref(),
                object_remove_lora_action: &mut object_remove_lora_action,
                sdcpp: Flux2SdcppPanel {
                    // Drawn where the platform has sd.cpp, or to switch BACK from a file that
                    // selects it where it does not.
                    offered: sdcpp_route_available() || runtime_before == ImageEditRuntime::SdCpp,
                    switch_blocked: runtime_switch_blocked.as_deref(),
                    pytorch_unavailable,
                    run_busy: sdcpp_run_busy,
                    status: &sdcpp_status,
                    local: sdcpp_local,
                    device: sdcpp_device.as_ref(),
                    files: sdcpp_files.as_ref(),
                    unload_requested: &mut sdcpp_unload_requested,
                },
            };
            // Both variants draw the SAME body, so every widget id in it would be shared
            // between the two engine instances — the same fold, the same text cursor, the
            // same combo popup state. They are never drawn in the same frame, so this is
            // not an id CLASH, but it would carry one engine's UI state into the other's
            // panel. One salt over the whole body namespaces all of them at once
            // (`egui-docs/05-ids-and-i18n.md` §2).
            ui.push_id(variant.wire(), |ui| panel.draw(ui, region));
        }

        if settings_changed {
            self.note_settings_changed();
        } else if uncached_changed {
            // Only the «Нет» stash moved (it follows the typed text): a save, nothing else.
            self.dirty = true;
        }
        if self.settings.runtime() != runtime_before {
            self.note_runtime_changed();
        }
        if sdcpp_unload_requested {
            spawn_sdcpp_unload();
        }
        if want_status {
            self.status_wanted = true;
        }
        if want_forecast && self.settings.runtime() == ImageEditRuntime::SdCpp {
            // The refresh button of the sd.cpp line: the files and the runtime's status are
            // asked again (the catalog re-probe below applies too).
            self.sdcpp.want_resolve();
            ms_sdcpp::request_refresh();
        }
        if want_forecast {
            // The refresh button: the staleness it exists for is caused outside the app (another
            // process took memory), so the same question must be asked again.
            self.invalidate_forecast();
            // …and so are files that appeared on disk: the catalog bundle and the installed
            // formats are re-probed too.
            if let Some(downloads) = self.downloads.as_mut() {
                downloads.request_bundle_status(&flux2_catalog_bundle(&self.settings));
                self.installed_formats_wanted = true;
            }
        }
        self.fold_resources_and_formats(resources_actions, selection_before);
        self.apply_catalog_action(catalog_action);
        self.apply_object_remove_lora_action(object_remove_lora_action);
        if translate_requested {
            self.start_translate();
        }
        match prompt_cache_action {
            Some(PromptCacheAction::Build) => self.start_prompt_cache_build(false),
            Some(PromptCacheAction::Rename) => self.start_prompt_cache_build(true),
            // The dialog is opened here and the entry's file is captured with it, so a prompt
            // changed while it is open cannot redirect the export to another entry.
            Some(PromptCacheAction::Export) => {
                if self.prompt_cache.arm_export(&self.settings.prompt) {
                    self.start_picker(Flux2PickerPurpose::PromptCacheExport);
                }
            }
            Some(PromptCacheAction::Import) => {
                self.start_picker(Flux2PickerPurpose::PromptCacheImport);
            }
            None => {}
        }
        if let Some((id, action)) = component_action {
            self.start_component_action(id, action);
        }
        if let Some(action) = hf_token_action {
            self.hf_token.apply(action);
        }
        if let Some(purpose) = picker_requested {
            self.start_picker(purpose);
        }
        if unload_requested && self.unload_rx.is_none() {
            let (tx, rx) = mpsc::channel();
            self.unload_rx = Some(rx);
            thread::spawn(move || {
                let _ = tx.send(unload_flux2_klein());
            });
            self.unload_status =
                Some(t!("cleaning.tools.flux2_klein.unload_requested_status").to_string());
        }
        host_request
    }

    /// Only the engine's own half of the gate — the shared pipeline, the model paths and
    /// the prompt. The rectangle is already validated against [`Self::constraints`] by the
    /// frame, and the non-empty-mask rule is [`Self::allows_empty_mask`].
    ///
    /// The pipeline check comes first and reads [`Self::non_run_pipeline_busy`], not
    /// [`Self::pipeline_busy`]: a generation must not report itself as the reason it
    /// cannot start, while a `.prompt_cache.build` or a `.component_action` genuinely blocks
    /// the next one — it holds the backend's one pipeline and the single progress bar a
    /// starting run would steal.
    /// The progress every long operation of this engine shares and the last run's outcome,
    /// pinned above the parameters.
    fn draw_progress(&mut self, ui: &mut egui::Ui) {
        draw_flux2_progress_section(ui, &self.progress, self.run_status.as_deref());
    }

    /// «Вариантов за запуск» on both runtimes, then «Внимание только к маске», pinned under
    /// «Обработать». A change of the painted state re-arms the forecast while the option is on,
    /// because it moves the attention-mask term.
    fn draw_run_options(&mut self, ui: &mut egui::Ui, ctx: RunOptionsCtx) {
        if draw_variant_count(ui, &mut self.settings.variant_count) {
            self.note_settings_changed();
        }
        // A diffusers attention option: Stable-Diffusion.cpp has no counterpart, so nothing is
        // drawn there.
        if self.settings.runtime() == ImageEditRuntime::SdCpp {
            return;
        }
        if self.mask_painted != ctx.mask_painted {
            self.mask_painted = ctx.mask_painted;
            if self.settings.text_attention_in_mask {
                self.resources.arm();
            }
        }
        // Same per-variant id namespace as the parameter body.
        let changed = ui
            .push_id(self.variant.wire(), |ui| {
                draw_flux2_run_options(ui, &mut self.settings.text_attention_in_mask, ctx)
            })
            .inner;
        if changed {
            self.note_settings_changed();
        }
    }

    /// By runtime ([`flux2_runtime_run_block_reason`]): PyTorch without Torch names
    /// Stable-Diffusion.cpp as the way out; PyTorch otherwise is the backend gate below; sd.cpp
    /// is [`Flux2KleinEngine::sdcpp_run_block_reason`].
    fn run_block_reason(&self) -> Option<String> {
        flux2_runtime_run_block_reason(
            self.settings.runtime(),
            self.torch_available,
            sdcpp_route_available(),
            || {
                if self.non_run_pipeline_busy() {
                    return Some(t!("cleaning.tools.flux2_klein.pipeline_busy_error").to_string());
                }
                // The GUARDED catalog: an answer about paths the user has already corrected must
                // not refuse the run its correction just made possible.
                flux2_run_block_reason(&self.settings, self.status_for_current_paths(), self.prompt_cache_state())
            },
            || self.sdcpp_run_block_reason(),
        )
        // Either runtime: a wanted LoRA that is not installed is never run without.
        .or_else(|| self.object_remove_lora_run_block_reason())
    }

    /// Refuses the switch while a model job runs on THIS engine's bundle (download, verify or
    /// automatic adoption, [`catalog_switch_block_reason`]): no frame state describes it, and
    /// this panel is where it shows its progress and its cancel. Another model's job does not
    /// close it: the job service runs one at a time and outlives this engine.
    ///
    /// A generation, a `.prompt_cache.build` and a `.component_action` are NOT here: the
    /// first locks the frame, which is the picker's other gate, and the other two are the
    /// backend's one pipeline, which the newly selected engine would queue behind rather
    /// than duplicate.
    ///
    /// An sd.cpp run in flight or a cancelled one still ending also closes it: the sd.cpp
    /// service runs one generation at a time, so the other engine's run would be refused as
    /// busy while this one finishes unseen.
    ///
    /// A job on the object-removal LoRA closes it too: its progress and cancel are in this
    /// panel's LoRA row.
    fn switch_block_reason(&self) -> Option<String> {
        catalog_switch_block_reason(self.own_catalog_job())
            .or_else(|| catalog_switch_block_reason(self.downloads.as_ref()?.running_job_on(&FLUX2_OBJECT_REMOVE_LORA_BUNDLE)))
            .or_else(|| self.sdcpp.busy().then(|| t!("cleaning.tools.flux2_klein.sdcpp_busy_error").to_string()))
    }

    /// Validates the host's request and starts the run.
    ///
    /// Everything about the request itself is checked by [`Flux2KleinEngine::run_input`];
    /// this adds the engine-state gate and the bookkeeping a started run owes.
    ///
    /// # Errors
    /// Returns a localized message when a run or another long operation is in flight, or
    /// whatever [`Flux2KleinEngine::run_input`] refuses the request for.
    fn start(&mut self, request: EngineRunRequest) -> Result<(), String> {
        // Re-checked per run (the host checked it at «Обработать»): a variant of a sequence
        // must not run without a LoRA that went missing meanwhile.
        if let Some(reason) = self.object_remove_lora_run_block_reason() {
            return Err(reason);
        }
        if self.settings.runtime() == ImageEditRuntime::SdCpp {
            return self.start_sdcpp(request);
        }
        // Checked before anything is encoded: the backend has ONE pipeline, so a run
        // started under a prompt-cache build or a component action would queue behind it for
        // as long as it lasts AND steal its progress bar.
        if self.non_run_pipeline_busy() {
            return Err(t!("cleaning.tools.flux2_klein.pipeline_busy_error").to_string());
        }
        let variant = request.variant_index;
        let input = Self::run_input(request)?;
        self.session.start_run(input, &self.settings.for_variant(variant, u64::MAX), &self.progress)?;
        // A run may have to load weights it did not have; the catalog and the forecast are
        // stale afterwards.
        self.status_wanted = true;
        self.resources.arm();
        // CLEARED, not set to «идёт обработка»: that sentence is already on screen three
        // times over — the progress bar this line sits under, the host's panel status line
        // and the frame's own chrome — and a fourth copy only pushed the panel down. What
        // the slot must not do is keep showing the PREVIOUS run's outcome while a new one
        // is in flight, which is what setting it to `None` here prevents.
        self.run_status = None;
        Ok(())
    }

    fn variant_count(&self) -> u32 {
        normalize_variant_count(self.settings.variant_count)
    }

    /// Drains every channel the engine owns and reports the run.
    ///
    /// Called whether the parameter panel is drawn or not, which is why all the polling
    /// lives here: a finished run must land even while the panel is closed.
    fn poll(&mut self, ctx: &egui::Context) -> EnginePoll {
        // A cancelled worker that has not ended keeps the pipeline busy and wakes the GUI
        // until it does, so the gate reopens without user input.
        if self.session.abandoned.poll() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        self.poll_settings_load();
        self.poll_and_maybe_query_status();
        self.poll_unload();
        self.poll_component_action();
        self.poll_translate();
        self.poll_prompt_cache();
        self.poll_and_maybe_query_prompt_cache_list();
        self.poll_hf_token();
        self.poll_picker();
        // The catalog download's probes, job and adoption, and the installed-formats probe.
        if self.poll_catalog_bundle() {
            ctx.request_repaint();
        }

        self.resources.poll_side_jobs(Instant::now());

        // The sd.cpp status worker runs only while that runtime is selected (it stats the model
        // files and reads `user_config`); the status revision re-reads the saved device.
        if self.sdcpp.abandoned.poll() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        if self.settings.runtime() == ImageEditRuntime::SdCpp {
            self.sdcpp.poll_resolve(&self.settings, ms_sdcpp::snapshot().revision);
        }
        let sdcpp_run = self.sdcpp.poll_run(&self.settings.sdcpp.normalized(), &self.progress, &mut self.run_status);

        let mut settings_changed = false;
        let pytorch_run = self.session.poll_run(
            &mut self.settings,
            &mut settings_changed,
            &mut self.run_status,
        );
        // At most one runtime has a run: the switch is closed while either has one.
        let run = match pytorch_run {
            Flux2RunPoll::Idle => sdcpp_run,
            other => other,
        };
        if settings_changed {
            self.note_settings_changed();
        }
        if matches!(run, Flux2RunPoll::Done(_) | Flux2RunPoll::Failed(_)) {
            // A finished run loaded weights, may have degraded and taught the backend a floor:
            // every held forecast describes a machine that no longer exists.
            self.invalidate_forecast();
        }

        let region = self.region_size();
        self.poll_and_maybe_query_profiles(region);
        let now = Instant::now();
        self.poll_and_maybe_save(now);
        // A cap edit waits for its quiet time with no input event to wake the GUI.
        if self.resources.wants_repaint() {
            ctx.request_repaint_after(LIMITS_EDIT_DEBOUNCE);
        }
        // So does a settings change (its save debounce), a failed save's retry and a write in
        // flight: the saver says exactly when it needs the next poll.
        if let Some(after) = self.saver.wake_after(now) {
            ctx.request_repaint_after(after);
        }

        match run {
            Flux2RunPoll::Idle => EnginePoll::Idle,
            Flux2RunPoll::Running => {
                // The progress bar moves on backend frames, not on user input, so the GUI
                // has to be woken even when nothing is touched.
                ctx.request_repaint();
                EnginePoll::Running
            }
            // RAW pixels: the host composites, feathers and colour-matches them with its own
            // live «Постобработка» settings (protocol 17 moved all of that out of the backend).
            Flux2RunPoll::Done(raw) => EnginePoll::DoneRaw(raw),
            Flux2RunPoll::Failed(err) => EnginePoll::Failed(err),
        }
    }

    fn cancel(&mut self) {
        // Both, not short-circuited: at most one has a run, and each cancel is a no-op without.
        let pytorch = self.session.cancel_run(&self.progress);
        let sdcpp = self.sdcpp.cancel();
        if pytorch || sdcpp {
            self.run_status =
                Some(t!("cleaning.mask_editor.processing_cancelled_status").to_string());
        }
    }

    /// A backend that came (back) up answers about a fresh process: the forecast is asked
    /// again.
    fn set_backend_available(&mut self, available: bool) {
        if available && !self.ai_backend_available {
            self.invalidate_forecast();
        }
        self.ai_backend_available = available;
    }

    /// Stored for the run gate: on PyTorch without Torch the engine's own refusal names
    /// Stable-Diffusion.cpp as the way out, which the host's generic Torch line cannot.
    fn set_torch_available(&mut self, available: bool) {
        self.torch_available = available;
    }

    /// Publishes the frame rectangle, and arms the memory forecast only on a SETTLED SIZE
    /// change.
    ///
    /// The rectangle itself is stored unconditionally, so the status line keeps printing the
    /// live size while the user drags. The forecast round trip is what is gated, on two
    /// rules that are one bug each if dropped:
    /// - the forecast depends on the SIZE alone, so a pure position change arms nothing —
    ///   the host pushes this every frame and the frame's keep-in-view clamp moves the
    ///   rectangle whenever the canvas is scrolled, which used to re-arm the forecast
    ///   continuously;
    /// - a resize drag publishes a new size every rendered frame, so the change is held in
    ///   `region_resize_pending` until `geometry_settled` — one request when the handle is
    ///   released, no matter how many sizes the drag passed through.
    ///
    /// The cancel half stays keyed to the rectangle's IDENTITY: a rectangle that moved
    /// describes another part of the page, so a run in flight would answer about the
    /// previous one.
    /// In practice it fires only on a deliberate move — a frame holding a run or a result is
    /// locked and neither the user nor the keep-in-view clamp moves it — but the engine
    /// cannot see the frame's lock and must not depend on it.
    fn set_region(&mut self, region: Option<OverlayRectPx>, geometry_settled: bool) {
        if !same_region_size(self.region.as_ref(), region.as_ref()) {
            self.region_resize_pending = true;
        }
        if !same_region(self.region.as_ref(), region.as_ref()) {
            self.region = region;
            let pytorch = self.session.cancel_run(&self.progress);
            let sdcpp = self.sdcpp.cancel();
            if pytorch || sdcpp {
                self.run_status =
                    Some(t!("cleaning.mask_editor.processing_cancelled_status").to_string());
            }
        }
        if self.region_resize_pending && geometry_settled {
            self.region_resize_pending = false;
            self.resources.arm();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use crate::tools::region_edit_v2::engine_settings::settings_save_due;

    /// A run in flight describes the rectangle it started from, so a frame that moves or
    /// resizes cancels it. `same_region` is what decides that, because `OverlayRectPx`
    /// derives no `PartialEq` to lean on.
    #[test]
    fn a_moved_or_resized_frame_is_a_new_region() {
        let rect = |x, y, w, h| OverlayRectPx { x, y, w, h };
        assert!(same_region(None, None));
        assert!(same_region(Some(&rect(1, 2, 64, 64)), Some(&rect(1, 2, 64, 64))));
        assert!(
            !same_region(Some(&rect(1, 2, 64, 64)), Some(&rect(1, 3, 64, 64))),
            "a move is a new region even at the same size"
        );
        assert!(
            !same_region(Some(&rect(1, 2, 64, 64)), Some(&rect(1, 2, 64, 80))),
            "a resize is a new region"
        );
        assert!(!same_region(Some(&rect(1, 2, 64, 64)), None));
    }

    /// Only a running catalog job closes the engine picker
    /// ([`catalog_switch_block_reason`], tested per job kind in `../shared/catalog_download.rs`): an idle
    /// engine blocks nothing.
    #[test]
    fn an_idle_engine_and_a_generation_do_not_close_the_engine_picker() {
        let engine = Flux2KleinEngine::default();
        assert!(engine.switch_block_reason().is_none(), "an idle engine blocks nothing");

        // A generation is NOT one of them: the frame lock is the picker's gate for that, and
        // restating it here would close the picker twice for one reason.
        let (_run_tx, run_rx) = mpsc::channel();
        let mut engine = Flux2KleinEngine::default();
        engine.session.run_rx = Some(run_rx);
        assert!(engine.switch_block_reason().is_none());
    }

    /// Torch is required only on PyTorch; the engine offers a Torch-free runtime wherever the
    /// platform has sd.cpp; PyTorch without Torch is refused with the sd.cpp hint.
    #[test]
    fn requires_torch_follows_the_runtime() {
        let mut engine = Flux2KleinEngine { settings: runnable_settings(), ..Flux2KleinEngine::at_rest() };
        assert!(engine.requires_torch());
        engine.set_torch_available(false);
        assert!(engine.run_block_reason().is_some(), "PyTorch without Torch is refused by the engine");
        engine.settings.set_runtime(ImageEditRuntime::SdCpp);
        assert!(!engine.requires_torch());
        assert_eq!(engine.ai_requirement(), Some(AiRequirement::TorchOrSdcpp), "the picker gate covers both runtimes");
    }

    /// Selecting the engine without PyTorch moves it to sd.cpp where sd.cpp is offered, and the
    /// move is a settings change (saved like a click); with PyTorch, or while the switch is
    /// blocked, nothing moves.
    #[test]
    fn selecting_without_pytorch_switches_to_sdcpp() {
        let no_torch = AiCaps { backend: Some(true), torch: Some(false), ort: None, sdcpp: None, backend_starting: false };
        let torch = AiCaps { torch: Some(true), ..no_torch };

        let mut engine = Flux2KleinEngine { settings: runnable_settings(), ..Flux2KleinEngine::at_rest() };
        engine.on_selected(&torch);
        assert_eq!(engine.settings.runtime(), ImageEditRuntime::PyTorch, "PyTorch is available");

        engine.on_selected(&no_torch);
        let expected = if sdcpp_route_available() { ImageEditRuntime::SdCpp } else { ImageEditRuntime::PyTorch };
        assert_eq!(engine.settings.runtime(), expected);
        if sdcpp_route_available() {
            assert!(engine.dirty, "the automatic switch is saved like a click");
        }
    }

    /// Switching back to PyTorch re-asks the backend's answers; the runtime switch is closed
    /// while either runtime has an operation, and an sd.cpp run in flight closes the picker.
    #[test]
    fn the_runtime_switch_rearms_and_is_closed_while_busy() {
        let mut engine = Flux2KleinEngine { status_wanted: false, ..Flux2KleinEngine::at_rest() };
        engine.settings.set_runtime(ImageEditRuntime::SdCpp);
        engine.note_runtime_changed();
        assert!(!engine.status_wanted, "sd.cpp asks the backend nothing");
        engine.settings.set_runtime(ImageEditRuntime::PyTorch);
        engine.note_runtime_changed();
        assert!(engine.status_wanted, "back on PyTorch `.status` is asked again");

        assert!(engine.runtime_switch_block_reason().is_none());
        let (_run_tx, run_rx) = mpsc::channel();
        engine.session.run_rx = Some(run_rx);
        assert!(engine.runtime_switch_block_reason().is_some(), "a PyTorch run closes the switch");
        engine.session.run_rx = None;
        let (_prep_tx, prep_rx) = mpsc::channel();
        engine.sdcpp.run = Some(Flux2SdcppRun::Preparing(prep_rx));
        assert!(engine.runtime_switch_block_reason().is_some(), "an sd.cpp run closes the switch");
        assert!(engine.switch_block_reason().is_some(), "and the engine picker");
        engine.cancel();
        assert!(engine.sdcpp.run.is_none(), "cancel reaches the sd.cpp run");
    }

    /// The engine keeps a change pending rather than dropping it while a save cannot run yet,
    /// so nothing is lost between the parameter edit and the initial load landing.
    #[test]
    fn a_change_made_before_the_initial_load_is_kept_pending() {
        let mut engine = Flux2KleinEngine { settings_loaded: false, dirty: true, ..Default::default() };
        engine.poll_and_maybe_save(Instant::now());
        assert!(engine.dirty, "the change must survive until it can be written");
        assert!(engine.saver.rx.is_none(), "and no writer may have been started");
    }

    /// An edit made before the load lands survives it: the file is discarded, the edit stays,
    /// and persistence is unblocked so the edit is what gets written.
    #[test]
    fn an_edit_made_before_the_load_lands_survives_it() {
        // A load that has NOT landed yet, whose payload differs from what the user picks.
        let (tx, rx) = mpsc::channel();
        let mut engine = Flux2KleinEngine {
            settings_rx: Some(rx),
            settings_loaded: false,
            dirty: false,
            ..Flux2KleinEngine::default()
        };
        let from_file = Flux2KleinSettings { steps: FLUX2_STEPS_MAX, ..runnable_settings() };

        // The user edits in the same frame, BEFORE the poll that drains the channel.
        engine.settings.steps = FLUX2_STEPS_MIN;
        engine.note_settings_changed();

        assert!(tx.send(plain_load(from_file)).is_ok(), "the test channel must accept the settings");
        engine.poll_settings_load();

        assert_eq!(
            engine.settings.steps, FLUX2_STEPS_MIN,
            "the load must not overwrite an edit the user already made"
        );
        assert!(engine.settings_loaded, "the load is complete either way: saving is unblocked");
        assert!(engine.dirty, "the edit is still pending a write");
        // The save GATE is asserted rather than driven: `poll_and_maybe_save` would write
        // the real settings file of whoever runs the test suite.
        assert!(
            settings_save_due(engine.dirty, engine.settings_loaded, engine.saver.rx.is_some()),
            "the surviving edit is what gets written next"
        );
    }

    /// S-129: a teardown that begins before the settings load landed waits for it (bounded),
    /// keeps the edit made before it (the edit wins) and WRITES that edit — not drops it because
    /// the saver refuses to write before the load. The load lands only after the flush started.
    #[test]
    fn a_teardown_that_beats_the_load_still_writes_the_edit() {
        static WRITES: std::sync::Mutex<Vec<Flux2KleinSettings>> = std::sync::Mutex::new(Vec::new());
        fn record(settings: &Flux2KleinSettings) -> Result<(), String> {
            WRITES.lock().map_err(|err| err.to_string())?.push(settings.clone());
            Ok(())
        }
        let (tx, rx) = mpsc::channel();
        let mut engine = Flux2KleinEngine {
            settings_rx: Some(rx),
            settings_loaded: false,
            dirty: false,
            ..Flux2KleinEngine::default()
        };
        engine.saver = SettingsSaver::new(record, "test");
        engine.settings.steps = FLUX2_STEPS_MIN;
        engine.note_settings_changed();
        let from_file = plain_load(Flux2KleinSettings { steps: FLUX2_STEPS_MAX, ..runnable_settings() });
        let late_loader = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            tx.send(from_file).is_ok()
        });
        engine.flush_settings_blocking();
        assert!(late_loader.join().expect("the late loader thread ran"), "the engine still listened for the load");
        let writes = WRITES.lock().expect("the test log");
        assert_eq!(writes.len(), 1, "the edit is written once, synchronously, at teardown");
        assert_eq!(writes[0].steps, FLUX2_STEPS_MIN, "the edit, not the file, is written");
        assert!(engine.settings_loaded && !engine.dirty, "the load was taken and nothing is owed any more");
    }

    /// With nothing edited, the load applies as it always did.
    #[test]
    fn a_load_applies_when_the_user_has_changed_nothing() {
        let (tx, rx) = mpsc::channel();
        let mut engine = Flux2KleinEngine {
            settings_rx: Some(rx),
            settings_loaded: false,
            dirty: false,
            ..Flux2KleinEngine::default()
        };

        let from_file = Flux2KleinSettings { steps: FLUX2_STEPS_MAX, ..runnable_settings() };
        assert!(tx.send(plain_load(from_file)).is_ok(), "the test channel must accept the settings");
        engine.poll_settings_load();

        assert_eq!(engine.settings.steps, FLUX2_STEPS_MAX);
        assert!(engine.settings_loaded);
    }

    /// The host pushes the rectangle EVERY frame, and the frame's keep-in-view clamp moves it
    /// whenever the canvas is scrolled — so a position change must cost nothing. It used to
    /// arm one forecast round trip per scrolled frame.
    #[test]
    fn a_position_only_change_does_not_arm_the_forecast() {
        let mut engine = engine_with_settled_region();
        engine.set_region(region_rect(64, 32, 128, 128), true);
        assert!(!engine.resources.wanted, "the forecast depends on the size alone");
        assert!(
            engine.region.is_some_and(|rect| rect.x == 64 && rect.y == 32),
            "the rectangle itself must still follow the frame, so the status line stays live"
        );
    }

    /// A resize drag publishes a new size on every rendered frame; querying the backend on
    /// each of them would be one IPC round trip per frame.
    #[test]
    fn a_size_change_while_the_geometry_is_unsettled_does_not_arm_the_forecast() {
        let mut engine = engine_with_settled_region();
        engine.set_region(region_rect(0, 0, 192, 128), false);
        assert!(!engine.resources.wanted, "nothing may be queried mid-gesture");
        assert!(
            engine.region.is_some_and(|rect| rect.w == 192),
            "the dragged size must still be displayed"
        );
    }

    /// The rule the user asked for: one forecast per finished resize.
    #[test]
    fn a_settled_size_change_arms_the_forecast_exactly_once() {
        let mut engine = engine_with_settled_region();
        engine.set_region(region_rect(0, 0, 192, 128), true);
        assert!(engine.resources.wanted, "a settled resize must re-arm the forecast");
        engine.resources.wanted = false;
        // The host keeps pushing the same rectangle every frame afterwards.
        engine.set_region(region_rect(0, 0, 192, 128), true);
        assert!(!engine.resources.wanted, "the arming must not repeat on the next frames");
    }

    /// The sizes a drag passes through are one change, not many: the pending flag survives
    /// the release frame, on which the rectangle usually no longer moves at all.
    #[test]
    fn the_sizes_of_one_drag_arm_the_forecast_once_on_release() {
        let mut engine = engine_with_settled_region();
        engine.set_region(region_rect(0, 0, 160, 128), false);
        engine.set_region(region_rect(0, 0, 192, 128), false);
        assert!(!engine.resources.wanted, "still mid-drag");
        // The release frame carries the same rectangle as the last dragged one.
        engine.set_region(region_rect(0, 0, 192, 128), true);
        assert!(engine.resources.wanted, "the finished resize must arm the forecast");
        engine.resources.wanted = false;
        engine.set_region(region_rect(0, 0, 192, 128), true);
        assert!(!engine.resources.wanted, "and exactly once");
    }

    /// The setter runs every frame with an unchanged rectangle for as long as the user does
    /// nothing at all.
    #[test]
    fn an_unchanged_rectangle_arms_nothing() {
        let mut engine = engine_with_settled_region();
        for _ in 0..3 {
            engine.set_region(region_rect(0, 0, 128, 128), true);
        }
        assert!(!engine.resources.wanted, "an idle frame must be silent");
    }

    /// A load as the worker sends it for a healthy, current document.
    fn plain_load(settings: Flux2KleinSettings) -> Flux2SettingsLoad {
        Flux2SettingsLoad { settings, migrated: false, problem: None }
    }

    /// A selection before the settings load landed is decided AFTER it, on the file: the file's
    /// fields survive and only the runtime moves (where sd.cpp is offered).
    #[test]
    fn a_selection_before_the_load_keeps_the_file() {
        let no_torch = AiCaps { backend: Some(false), torch: None, ort: None, sdcpp: None, backend_starting: false };
        let (tx, rx) = mpsc::channel();
        let mut engine = Flux2KleinEngine { settings_rx: Some(rx), ..Flux2KleinEngine::at_rest() };
        let from_file = Flux2KleinSettings { steps: FLUX2_STEPS_MAX, ..runnable_settings() };
        assert_eq!(from_file.runtime(), ImageEditRuntime::PyTorch);

        engine.on_selected(&no_torch);
        assert!(engine.selection_pending, "no decision on unloaded settings");
        assert!(!engine.dirty, "nothing may outrank the file before it landed");
        assert_eq!(engine.settings.runtime(), ImageEditRuntime::PyTorch);

        assert!(tx.send(plain_load(from_file.clone())).is_ok(), "the test channel must accept the settings");
        engine.poll_settings_load_with(|| no_torch);
        assert!(engine.settings_loaded && !engine.selection_pending);
        assert_eq!(engine.settings.steps, FLUX2_STEPS_MAX, "the file's fields survive");
        let expected = if sdcpp_route_available() { ImageEditRuntime::SdCpp } else { ImageEditRuntime::PyTorch };
        assert_eq!(engine.settings.runtime(), expected);
        assert_eq!(engine.dirty, sdcpp_route_available(), "written once, only for the switch");
    }

    /// A loader that died without answering leaves the DEFAULTS in memory: the deferred
    /// selection is dropped, nothing switches and nothing is owed a write.
    #[test]
    fn a_selection_before_a_dead_loader_decides_nothing() {
        let no_torch = AiCaps { backend: Some(false), torch: None, ort: None, sdcpp: None, backend_starting: false };
        let (tx, rx) = mpsc::channel::<Flux2SettingsLoad>();
        let mut engine = Flux2KleinEngine { settings_rx: Some(rx), ..Flux2KleinEngine::at_rest() };
        engine.on_selected(&no_torch);
        assert!(engine.selection_pending);
        drop(tx);
        engine.poll_settings_load_with(|| no_torch);
        assert!(engine.settings_loaded && !engine.selection_pending);
        assert_eq!(engine.settings.runtime(), ImageEditRuntime::PyTorch, "no decision on defaults");
        assert!(!engine.dirty, "nothing may be written over an unread file");
    }

    /// A file that already selects sd.cpp causes no switch and no write.
    #[test]
    fn a_selection_before_a_load_saying_sdcpp_changes_nothing() {
        let no_torch = AiCaps { backend: Some(false), torch: None, ort: None, sdcpp: None, backend_starting: false };
        let (tx, rx) = mpsc::channel();
        let mut engine = Flux2KleinEngine { settings_rx: Some(rx), ..Flux2KleinEngine::at_rest() };
        let mut from_file = runnable_settings();
        from_file.set_runtime(ImageEditRuntime::SdCpp);

        engine.on_selected(&no_torch);
        assert!(tx.send(plain_load(from_file)).is_ok(), "the test channel must accept the settings");
        engine.poll_settings_load_with(|| no_torch);
        assert_eq!(engine.settings.runtime(), ImageEditRuntime::SdCpp);
        assert!(!engine.dirty, "nothing to write");
    }

    /// A migrated document is written back once (dirty), without the retired fields.
    #[test]
    fn a_migrated_load_is_written_back_once() {
        let (tx, rx) = mpsc::channel();
        let mut engine = Flux2KleinEngine { settings_rx: Some(rx), ..Flux2KleinEngine::default() };
        let load = Flux2SettingsLoad { migrated: true, ..plain_load(runnable_settings()) };
        assert!(tx.send(load).is_ok(), "the test channel must accept the load");
        engine.poll_settings_load();
        assert!(engine.dirty, "the migrated document owes one save");
        assert!(settings_save_due(engine.dirty, engine.settings_loaded, engine.saver.rx.is_some()));
    }

    /// A settings file that could be neither read nor moved aside is never written: the save
    /// stays pending and no writer starts, edits or not.
    #[test]
    fn a_blocked_settings_file_is_never_saved() {
        let (tx, rx) = mpsc::channel();
        let mut engine = Flux2KleinEngine { settings_rx: Some(rx), ..Flux2KleinEngine::default() };
        let load = Flux2SettingsLoad {
            problem: Some(SettingsProblem::SaveBlocked("denied".to_string())),
            ..plain_load(runnable_settings())
        };
        assert!(tx.send(load).is_ok(), "the test channel must accept the load");
        engine.poll_settings_load();
        assert!(engine.settings_save_blocked);
        engine.settings.steps += 1;
        engine.note_settings_changed();
        engine.poll_and_maybe_save(Instant::now());
        assert!(engine.saver.rx.is_none(), "no writer may touch the damaged file");
        assert!(engine.dirty, "the edit is kept in memory");
        assert!(
            matches!(engine.settings_problem, Some(SettingsProblem::SaveBlocked(_))),
            "the blocked line stays: it is not a one-off notice"
        );
    }

    /// A failed write is not success: the edit stays pending, the error is visible, the retry
    /// waits for its backoff, and a later success clears everything. Every write waits out
    /// the save debounce first. The clock is explicit; only the worker's answer is awaited.
    #[test]
    fn a_failed_save_keeps_the_edit_pending_and_retries_later() {
        fn failing(_: &Flux2KleinSettings) -> Result<(), String> {
            Err("disk full".to_string())
        }
        fn succeeding(_: &Flux2KleinSettings) -> Result<(), String> {
            Ok(())
        }
        fn drain(engine: &mut Flux2KleinEngine, now: Instant) {
            for _ in 0..2000 {
                engine.poll_and_maybe_save(now);
                if engine.saver.rx.is_none() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            panic!("the settings writer never answered");
        }
        let start = Instant::now();
        let settled = start + SETTINGS_SAVE_DEBOUNCE;
        let mut engine = Flux2KleinEngine { settings_loaded: true, dirty: true, saver: SettingsSaver::new(failing, "test"), ..Flux2KleinEngine::default() };
        engine.poll_and_maybe_save(start);
        assert!(engine.saver.rx.is_none(), "no write inside the quiet time");
        engine.poll_and_maybe_save(settled);
        assert!(engine.saver.rx.is_some(), "the write started once the value settled");
        drain(&mut engine, settled);
        assert!(engine.dirty, "the unsaved edit is still pending");
        assert!(engine.saver.error.is_some(), "and the failure is visible");
        assert_eq!(engine.saver.failures, 1);
        assert!(engine.saver.retry_at.is_some());
        engine.poll_and_maybe_save(settled + Duration::from_secs(1));
        assert!(engine.saver.rx.is_none(), "no retry before the backoff elapsed");

        // The backoff elapses; the next attempt succeeds and clears the failure state.
        let retried = settled + save_retry_delay(1);
        engine.saver.write = succeeding;
        engine.poll_and_maybe_save(retried);
        assert!(engine.saver.rx.is_some(), "retried once the backoff elapsed");
        drain(&mut engine, retried);
        assert!(!engine.dirty);
        assert!(engine.saver.error.is_none() && engine.saver.retry_at.is_none());
        assert_eq!(engine.saver.failures, 0);
    }

    /// The moved-aside notice is a one-off: the first edit retires it.
    #[test]
    fn the_moved_aside_notice_retires_with_the_first_edit() {
        let mut engine = Flux2KleinEngine {
            settings_problem: Some(SettingsProblem::MovedAside(PathBuf::from("/tmp/x.malformed-1.json"))),
            ..Flux2KleinEngine::default()
        };
        engine.note_settings_changed();
        assert!(engine.settings_problem.is_none());
    }

    /// The forecast question carries the adapter name, the region, the steps and the user's
    /// step pair; FLUX.2 never names a format.
    #[test]
    fn the_forecast_request_describes_the_current_settings() {
        let mut engine = Flux2KleinEngine { settings: runnable_settings(), ..Flux2KleinEngine::default() };
        engine.settings.set_step_choice(StepChoice { vram: VramStep::Half, ram: RamStep::Run });
        let req = Flux2KleinEngine::profiles_request(&engine.settings, engine.mask_painted, [512, 768]);
        assert_eq!(req.model, "flux2_klein");
        assert_eq!(req.region, [512, 768]);
        assert_eq!(req.steps, Some(4));
        assert_eq!(req.format, None);
        assert_eq!(req.choice, StepChoice { vram: VramStep::Half, ram: RamStep::Run });
        assert_eq!(req.params["vram_step"], json!("half"));
    }

    /// A backend that comes (back) up invalidates the held forecast and re-arms it.
    #[test]
    fn a_reconnect_rearms_the_forecast() {
        let mut engine = engine_with_settled_region();
        engine.ai_backend_available = false;
        engine.set_backend_available(true);
        assert!(engine.resources.wanted);
        engine.resources.wanted = false;
        engine.set_backend_available(true);
        assert!(!engine.resources.wanted, "staying connected is not a reconnect");
    }

    /// Regression guard for the fix above: gating the GEOMETRY must not disarm the forecast
    /// as a whole. Everything that is not the rectangle still arms it — here the settings
    /// load, which carries the memory steps and the model paths.
    #[test]
    fn a_settings_change_still_arms_the_forecast() {
        let (tx, rx) = mpsc::channel();
        assert!(tx.send(plain_load(runnable_settings())).is_ok(), "the test channel must accept the settings");
        let mut engine = Flux2KleinEngine {
            settings_rx: Some(rx),
            // `resources.wanted` starts unarmed: only the load below may arm it.
            ..Flux2KleinEngine::default()
        };
        engine.poll_settings_load();
        assert!(engine.settings_loaded, "the load must have landed");
        assert!(engine.resources.wanted, "loaded settings describe another forecast");
    }

    /// The host promises that the region and every mask buffer are exactly `rect_px`.
    /// The engine CHECKS that promise: a mismatch would otherwise be encoded and refused
    /// by the backend with a message about the protocol instead of about the region.
    #[test]
    fn a_run_request_that_does_not_match_the_frame_is_refused() {
        let mut engine = Flux2KleinEngine {
            settings: runnable_settings(),
            ..Flux2KleinEngine::default()
        };
        let rect = OverlayRectPx {
            x: 0,
            y: 0,
            w: 128,
            h: 128,
        };
        let region = || egui::ColorImage::filled([128, 128], Color32::WHITE);
        let mask = || vec![255u8; 128 * 128];
        let request = |rect_px, region, masks| EngineRunRequest {
            page_idx: 3,
            rect_px,
            region,
            masks,
            marks: RunMarks::None,
            variant_index: 0,
        };

        assert!(
            engine
                .start(request(
                    rect,
                    egui::ColorImage::filled([64, 128], Color32::WHITE),
                    vec![mask()]
                ))
                .is_err(),
            "a region of another size"
        );
        assert!(
            engine.start(request(rect, region(), Vec::new())).is_err(),
            "no mask layer at all"
        );
        assert!(
            engine
                .start(request(rect, region(), vec![mask(), mask()]))
                .is_err(),
            "more layers than the one this engine declares"
        );
        assert!(
            engine
                .start(request(rect, region(), vec![vec![255u8; 128 * 64]]))
                .is_err(),
            "a mask of the wrong length"
        );
        // A rectangle that breaks a model constraint is refused too, even when the region
        // and the mask agree with it: `region_block_reason` is the wire's last guard.
        let steep = OverlayRectPx {
            x: 0,
            y: 0,
            w: 120,
            h: 128,
        };
        assert!(
            engine
                .start(request(
                    steep,
                    egui::ColorImage::filled([120, 128], Color32::WHITE),
                    vec![vec![255u8; 120 * 128]]
                ))
                .is_err(),
            "120 is not a multiple of 16"
        );
    }

    /// Both FLUX.2 klein engines prefer the separate reference, also accept the marks
    /// composited onto the region, and never a transparent layer — diffusers converts every
    /// condition image to RGB, so the layer's alpha would be gone before the model saw it.
    #[test]
    fn marks_travel_as_a_separate_reference_by_preference_and_never_as_a_layer() {
        for variant in Flux2Variant::all() {
            let support = Flux2KleinEngine::new(variant).marks_support();
            assert_eq!(support.preferred(), MarksMode::SeparateReference, "{variant:?}");
            assert!(support.supports(MarksMode::OverlayOnRegion), "{variant:?}");
            assert!(!support.supports(MarksMode::TransparentLayer), "{variant:?}");
        }
    }

    fn marks_request(marks: RunMarks) -> EngineRunRequest {
        EngineRunRequest {
            page_idx: 1,
            rect_px: OverlayRectPx {
                x: 16,
                y: 32,
                w: 128,
                h: 128,
            },
            region: egui::ColorImage::filled([128, 128], Color32::WHITE),
            masks: vec![vec![255u8; 128 * 128]],
            marks,
            variant_index: 0,
        }
    }

    /// `Layer` is unreachable by contract; a host that sends one anyway gets a refusal it
    /// can show, and no run starts — the marks are never silently dropped.
    #[test]
    fn marks_handed_over_as_a_layer_are_refused_and_start_nothing() {
        let mut engine = Flux2KleinEngine {
            settings: runnable_settings(),
            ..Flux2KleinEngine::default()
        };
        let layer = image::RgbaImage::new(128, 128);
        assert_eq!(
            engine.start(marks_request(RunMarks::Layer(layer))).err(),
            Some(t!("cleaning.tools.area_editor.marks_mode_unsupported_hint").to_string())
        );
        assert!(engine.session.run_rx.is_none(), "a refused request starts no worker");
    }

    /// A 4B engine whose object-removal LoRA is wanted, `installed` as the probe saw it.
    fn lora_engine(installed: bool, runtime: ImageEditRuntime) -> Flux2KleinEngine {
        let mut settings = Flux2KleinSettings { variant: Flux2Variant::Klein4B.wire().to_string(), object_remove_lora: true, ..runnable_settings() };
        settings.installed_formats.object_remove_lora = installed;
        settings.runtime = runtime.wire().to_string();
        Flux2KleinEngine { variant: Flux2Variant::Klein4B, settings, ..Flux2KleinEngine::default() }
    }

    /// A wanted LoRA that is not installed refuses the run on BOTH runtimes, at the gate and
    /// again at `start`, naming the download button; installed (or not wanted) it refuses
    /// nothing of its own.
    #[test]
    fn a_wanted_lora_that_is_missing_refuses_the_run_on_both_runtimes() {
        let _locale = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Err(err) = ms_i18n::set_locale(&ms_i18n::LocaleTag::english()) {
            panic!("embedded English catalog must load: {err}");
        }
        let caption = download_button_label(FLUX2_OBJECT_REMOVE_LORA_BUNDLE[0].total_bytes());
        for runtime in [ImageEditRuntime::PyTorch, ImageEditRuntime::SdCpp] {
            let mut missing = lora_engine(false, runtime);
            let refusal = missing.object_remove_lora_run_block_reason();
            assert!(refusal.as_deref().is_some_and(|text| text.contains(&caption)), "{runtime:?}: names the button: {refusal:?}");
            assert!(missing.run_block_reason().is_some(), "{runtime:?}: the gate refuses");
            assert_eq!(missing.start(marks_request(RunMarks::None)).err(), refusal, "{runtime:?}: start refuses with the same text");
            assert!(missing.session.run_rx.is_none(), "a refused run starts no worker");

            assert_eq!(lora_engine(true, runtime).object_remove_lora_run_block_reason(), None, "{runtime:?}");
            let mut off = lora_engine(false, runtime);
            off.settings.object_remove_lora = false;
            assert_eq!(off.object_remove_lora_run_block_reason(), None, "{runtime:?}");
        }
    }

    /// The reference is what the run SENDS: it reaches the wire input untouched beside a
    /// region that stays clean, and the wire packs it as the third blob segment
    /// (`wire::tests`). Its size is checked like the region's.
    #[test]
    fn a_marks_reference_reaches_the_run_input_and_must_be_the_region_size() {
        let reference = egui::ColorImage::filled([128, 128], Color32::RED);
        let input = Flux2KleinEngine::run_input(marks_request(RunMarks::Reference(reference.clone())))
            .expect("a region-sized reference is a valid request");
        assert_eq!(input.reference.as_ref().map(|image| &image.pixels), Some(&reference.pixels));
        assert!(
            input.region.pixels.iter().all(|pixel| *pixel == Color32::WHITE),
            "the region the model edits stays clean"
        );
        assert_eq!(input.mask_size, [128, 128]);

        let without = Flux2KleinEngine::run_input(marks_request(RunMarks::None))
            .expect("no marks is a valid request");
        assert!(without.reference.is_none());

        let wrong = egui::ColorImage::filled([128, 64], Color32::RED);
        assert_eq!(
            Flux2KleinEngine::run_input(marks_request(RunMarks::Reference(wrong))).err(),
            Some(t!("cleaning.region.invalid_selection_size_error").to_string())
        );
    }

    /// The empty-mask rule LEFT the engine's gate in the port: the host's frame enforces
    /// it and asks the engine only whether an empty mask is meaningful at all. It always
    /// is here, and no setting may make it otherwise. Everything else the gate used to
    /// refuse is refused exactly as before.
    #[test]
    fn an_empty_mask_is_always_a_legal_run_for_this_engine() {
        let mut engine = Flux2KleinEngine {
            settings: runnable_settings(),
            // The host pushes the Torch flag every frame; a PyTorch engine without it refuses.
            torch_available: true,
            ..Flux2KleinEngine::default()
        };
        assert!(
            engine.allows_empty_mask(),
            "nothing painted is the whole-region mode, not a missing input"
        );
        assert!(
            engine.run_block_reason().is_none(),
            "with paths and a prompt the engine's own half of the gate is clear"
        );
        // Every parameter the panel offers, at a value away from its default: none of
        // them may turn the empty-mask answer back into a refusal.
        engine.settings.mask_dilate_px = 0;
        engine.settings.set_step_choice(StepChoice { vram: VramStep::Min, ram: RamStep::Min });
        assert!(engine.allows_empty_mask(), "no parameter may gate the empty-mask rule");

        // Every other gate still applies.
        engine.settings.prompt = "   ".to_string();
        assert!(engine.run_block_reason().is_some(), "a blank prompt still blocks");
        engine.settings = Flux2KleinSettings {
            vae_path: String::new(),
            ..runnable_settings()
        };
        assert!(engine.run_block_reason().is_some(), "a missing path still blocks");
        assert!(engine.allows_empty_mask(), "a blocked run is still a maskless one");
    }

    /// The other half of the same fix: the guard makes a stale answer harmless, and this
    /// makes a fresh one actually arrive. Only a change of the EFFECTIVE PATHS re-asks —
    /// the catalog says nothing about the other parameters, and arming on every edit would
    /// put an IPC on every frame of a dragged wheel.
    #[test]
    fn a_path_change_arms_a_fresh_catalog_query() {
        let asked_about = runnable_settings().effective_paths();
        let engine_at_rest = || Flux2KleinEngine {
            settings: runnable_settings(),
            settings_loaded: true,
            status: Some(status_with_present(&FLUX2_ALL_COMPONENTS)),
            status_paths: Some(asked_about.clone()),
            status_wanted: false,
            // `resources.wanted` starts unarmed, like `status_wanted` above.
            dirty: false,
            ..Flux2KleinEngine::default()
        };

        // A typed path correction: the answer in hand is about the old file.
        let mut typed = engine_at_rest();
        typed.settings.transformer_path = "/models/flux2-corrected.safetensors".to_string();
        typed.note_settings_changed();
        assert!(typed.dirty && typed.resources.wanted);
        assert!(
            typed.status_wanted,
            "a typed path must re-ask the catalog — only the picker armed it before"
        );

        // A parameter the catalog knows nothing about: the forecast moves, the catalog
        // does not.
        let mut steps = engine_at_rest();
        steps.settings.steps += 1;
        steps.note_settings_changed();
        assert!(steps.dirty && steps.resources.wanted);
        assert!(
            !steps.status_wanted,
            "a parameter that leaves the paths alone must not re-ask the catalog"
        );

        // A query for exactly these paths is already on the wire: arming again would only
        // send a duplicate behind it.
        let mut in_flight = engine_at_rest();
        in_flight.status_paths = None;
        in_flight.settings.transformer_path = "/models/flux2-corrected.safetensors".to_string();
        in_flight.status_query_paths = Some(in_flight.settings.effective_paths());
        in_flight.note_settings_changed();
        assert!(!in_flight.status_wanted);

        // The switch to download mode changes all three derived paths at once.
        let mut mode = engine_at_rest();
        mode.settings.source_mode = Flux2SourceMode::Download.wire().to_string();
        mode.note_settings_changed();
        assert!(mode.status_wanted);
    }

    #[test]
    fn a_generation_closes_the_prompt_cache_controls_just_as_a_cache_job_does() {
        // The gate has always documented that `busy` covers a generation too; the panel
        // used to pass only the prompt-cache receiver, which left «Кэшировать» clickable
        // in the middle of a run — and it would have stolen the run's progress bar.
        let mut engine = Flux2KleinEngine::default();
        assert!(!engine.pipeline_busy());
        let settings = cacheable_settings();
        let gates = |busy| prompt_cache_gates(&flux2_cache_context(&settings), None, "", Some(false), Some(true), true, busy);
        let open = gates(engine.pipeline_busy());
        assert!(open.build == CacheButton::Cache && open.import);

        // Each of the three long operations closes them, and each on its own.
        let (_run_tx, run_rx) = mpsc::channel();
        engine.session.run_rx = Some(run_rx);
        assert!(engine.pipeline_busy(), "a generation holds the pipeline");
        assert_eq!(
            gates(engine.pipeline_busy()),
            PromptCacheGates { build: CacheButton::Closed(CacheBlock::NotReady), export: false, import: false }
        );
        engine.session.run_rx = None;

        let (_action_tx, action_rx) = mpsc::channel();
        engine.component_action_rx = Some(action_rx);
        assert!(
            engine.pipeline_busy(),
            "a component action holds it for as long as a cache build does"
        );
        engine.component_action_rx = None;

        let (_cache_tx, cache_rx) = mpsc::channel();
        engine.prompt_cache.rx = Some(cache_rx);
        assert!(engine.pipeline_busy());
    }

    /// A component action claims the shared bar, so it must count towards the same busy rule
    /// the other long operations do — and it must ALSO block a generation, which is what
    /// `non_run_pipeline_busy` exists for.
    #[test]
    fn a_component_action_holds_the_pipeline_exactly_as_the_other_long_operations_do() {
        // The pure rule first, one flag at a time.
        assert!(!flux2_pipeline_busy(false, false, false));
        assert!(flux2_pipeline_busy(false, false, true));
        assert!(flux2_pipeline_busy(false, true, false));
        assert!(flux2_pipeline_busy(true, false, false));

        let mut engine = Flux2KleinEngine {
            settings: runnable_settings(),
            settings_loaded: true,
            torch_available: true,
            ..Flux2KleinEngine::default()
        };
        assert!(!engine.pipeline_busy());
        assert!(!engine.non_run_pipeline_busy());
        assert!(
            engine.run_block_reason().is_none(),
            "a configured engine with nothing running must be runnable"
        );

        let (_action_tx, action_rx) = mpsc::channel();
        engine.component_action_rx = Some(action_rx);
        assert!(engine.pipeline_busy(), "a component action holds the pipeline");
        assert!(
            engine.non_run_pipeline_busy(),
            "and it is not a generation, so it blocks one"
        );
        assert_eq!(
            engine.run_block_reason(),
            Some(t!("cleaning.tools.flux2_klein.pipeline_busy_error").to_string()),
            "«Обработать» must say the pipeline is busy, not that a path is missing"
        );
        // The prompt-cache controls close on the same rule, on a real receiver.
        let settings = cacheable_settings();
        let gates = prompt_cache_gates(&flux2_cache_context(&settings), None, "", Some(false), Some(true), true, engine.pipeline_busy());
        assert_eq!(
            gates,
            PromptCacheGates { build: CacheButton::Closed(CacheBlock::NotReady), export: false, import: false }
        );
        engine.component_action_rx = None;

        // A GENERATION is the one holder that must not report itself as the reason it
        // cannot start: the frame owns that state.
        let (_run_tx, run_rx) = mpsc::channel();
        engine.session.run_rx = Some(run_rx);
        assert!(engine.pipeline_busy());
        assert!(!engine.non_run_pipeline_busy());
        assert!(engine.run_block_reason().is_none());
    }


    /// An engine of `variant` in download mode whose catalog answer describes its current
    /// paths, with nothing armed; no download controller (a test build never builds one).
    fn download_engine(variant: Flux2Variant, source: Flux2EncoderSource, transformer: Flux2WeightFormat, text_encoder: Flux2WeightFormat) -> Flux2KleinEngine {
        let settings = Flux2KleinSettings {
            variant: variant.wire().to_string(),
            source_mode: Flux2SourceMode::Download.wire().to_string(),
            uncensored_text_encoder: source == Flux2EncoderSource::Uncensored,
            transformer_format: transformer.wire().to_string(),
            text_encoder_format: text_encoder.wire().to_string(),
            ..runnable_settings()
        };
        let asked_about = settings.effective_paths();
        Flux2KleinEngine {
            variant,
            settings,
            settings_loaded: true,
            status_paths: Some(asked_about),
            status_wanted: false,
            prompt_cache: PromptCacheController { list_wanted: false, ..PromptCacheController::default() },
            installed_formats_wanted: false,
            dirty: false,
            ..Flux2KleinEngine::default()
        }
    }

    /// A 4B engine in download mode on the stock encoder.
    fn catalog_engine(transformer: Flux2WeightFormat, text_encoder: Flux2WeightFormat) -> Flux2KleinEngine {
        download_engine(Flux2Variant::Klein4B, Flux2EncoderSource::Stock, transformer, text_encoder)
    }

    /// The selection a frame began with: the given formats on the stock encoder.
    fn stock_selection(transformer: Flux2WeightFormat, text_encoder: Flux2WeightFormat) -> Flux2WeightSelection {
        Flux2WeightSelection { transformer, source: Flux2EncoderSource::Stock, text_encoder }
    }

    /// A transformer format row picked in «Память и скорость» (the widget writes it and
    /// reports `ApplyFormat`) is saved, moves the derived path and so re-asks `.status` and
    /// the forecast; the prompt-cache listing stays, because the encoder did not change.
    #[test]
    fn a_picked_transformer_format_row_is_saved_and_rearms_status_and_forecast() {
        let mut engine = catalog_engine(Flux2WeightFormat::Bf16, Flux2WeightFormat::Bf16);
        engine.settings.transformer_format = Flux2WeightFormat::Q80.wire().to_string();
        engine.fold_resources_and_formats(
            vec![ResourcesAction::ApplyFormat(Flux2WeightFormat::Q80.wire().to_string())],
            stock_selection(Flux2WeightFormat::Bf16, Flux2WeightFormat::Bf16),
        );
        assert_eq!(engine.settings.weight_format(Flux2WeightAxis::Transformer), Flux2WeightFormat::Q80);
        assert!(engine.dirty && engine.resources.wanted, "a save is owed and the forecast re-armed");
        assert!(engine.status_wanted, "the transformer path moved to the GGUF file");
        assert!(engine.installed_formats_wanted, "the installed formats are probed again");
        assert!(!engine.prompt_cache.list_wanted, "the encoder family did not change");
    }

    /// A backend format SUGGESTION is written by the fold itself (the widget does not).
    #[test]
    fn a_format_suggestion_is_written_into_the_transformer_setting() {
        let mut engine = catalog_engine(Flux2WeightFormat::Bf16, Flux2WeightFormat::Bf16);
        engine.fold_resources_and_formats(
            vec![ResourcesAction::ApplyFormat(Flux2WeightFormat::Q4KM.wire().to_string())],
            stock_selection(Flux2WeightFormat::Bf16, Flux2WeightFormat::Bf16),
        );
        assert_eq!(engine.settings.weight_format(Flux2WeightAxis::Transformer), Flux2WeightFormat::Q4KM);
        assert!(engine.dirty && engine.status_wanted);
    }

    /// An encoder format change (the picker or an encoder row, both raising the panel's
    /// settings change) also re-asks the prompt-cache listing: the encoder family follows the
    /// encoder file.
    #[test]
    fn an_encoder_format_change_also_rearms_the_prompt_cache_listing() {
        let mut engine = catalog_engine(Flux2WeightFormat::Bf16, Flux2WeightFormat::Bf16);
        engine.settings.text_encoder_format = Flux2WeightFormat::Q80.wire().to_string();
        engine.note_settings_changed();
        engine.fold_resources_and_formats(Vec::new(), stock_selection(Flux2WeightFormat::Bf16, Flux2WeightFormat::Bf16));
        assert!(engine.prompt_cache.list_wanted && engine.status_wanted && engine.resources.wanted);
    }

    /// 9B downloads from the catalog too: in download mode a format action is applied, and
    /// the uncensored toggle (a source change, even with the format kept) moves the encoder
    /// path and re-asks the status, the forecast, the installed formats and the prompt-cache
    /// listing.
    #[test]
    fn nine_b_applies_format_actions_and_the_toggle_rearms_the_encoder_answers() {
        let mut engine = download_engine(Flux2Variant::Klein9B, Flux2EncoderSource::Stock, Flux2WeightFormat::Bf16, Flux2WeightFormat::Bf16);
        engine.fold_resources_and_formats(
            vec![ResourcesAction::ApplyFormat(Flux2WeightFormat::Q80.wire().to_string())],
            stock_selection(Flux2WeightFormat::Bf16, Flux2WeightFormat::Bf16),
        );
        assert_eq!(engine.settings.weight_format(Flux2WeightAxis::Transformer), Flux2WeightFormat::Q80);
        assert!(engine.dirty);

        let mut toggled = download_engine(Flux2Variant::Klein9B, Flux2EncoderSource::Stock, Flux2WeightFormat::Bf16, Flux2WeightFormat::Bf16);
        let before = toggled.settings.weight_selection();
        assert_eq!(toggled.settings.set_encoder_source(Flux2EncoderSource::Uncensored), None, "bf16 is offered for both sources");
        toggled.note_settings_changed();
        toggled.fold_resources_and_formats(Vec::new(), before);
        assert!(toggled.status_wanted, "the encoder path moved to text_encoder_uncensored/");
        assert!(toggled.resources.wanted && toggled.installed_formats_wanted && toggled.prompt_cache.list_wanted);
        assert!(toggled.downloads.is_none() && toggled.catalog_snapshot().is_none(), "a test build has no controller");
    }

    /// The installed formats are runtime state: a settings load (which replaces the settings
    /// wholesale) keeps them, and a probe answer that changes them re-arms the forecast, whose
    /// candidate lists follow them — and `.status` when the probed bf16 transformer layout
    /// moved the effective paths.
    #[test]
    fn the_installed_formats_survive_a_settings_load_and_a_changed_probe_rearms_the_forecast() {
        let mut installed = Flux2InstalledFormats::default();
        installed.insert(Flux2WeightAxis::Transformer, Flux2EncoderSource::Stock, Flux2WeightFormat::Q80);

        let (tx, rx) = mpsc::channel();
        assert!(tx.send(plain_load(runnable_settings())).is_ok(), "the test channel must accept the settings");
        let mut loading = Flux2KleinEngine { settings_rx: Some(rx), ..Flux2KleinEngine::default() };
        loading.settings.installed_formats = installed.clone();
        loading.poll_settings_load();
        assert!(loading.settings_loaded);
        assert_eq!(loading.settings.installed_formats, installed);

        let (tx, rx) = mpsc::channel();
        assert!(tx.send(installed.clone()).is_ok(), "the test channel must accept the probe answer");
        let mut probed = Flux2KleinEngine { installed_formats_rx: Some(rx), ..Flux2KleinEngine::default() };
        assert!(!probed.resources.wanted);
        assert!(!probed.poll_installed_formats(), "the probe has landed");
        assert_eq!(probed.settings.installed_formats, installed);
        assert!(probed.resources.wanted, "the candidate lists changed");

        // A legacy 9B install: the layout moves the bf16 transformer path, so `.status` is
        // asked about the folder that is really there.
        let mut legacy = download_engine(Flux2Variant::Klein9B, Flux2EncoderSource::Stock, Flux2WeightFormat::Bf16, Flux2WeightFormat::Bf16);
        let mut found = Flux2InstalledFormats::default();
        found.transformer_layout = Flux2TransformerLayout::LegacyDiffusers;
        let (tx, rx) = mpsc::channel();
        assert!(tx.send(found).is_ok(), "the test channel must accept the probe answer");
        legacy.installed_formats_rx = Some(rx);
        assert!(!legacy.poll_installed_formats());
        assert!(legacy.status_wanted, "the derived transformer path moved to transformer/");
        assert!(legacy.settings.effective_paths().transformer.ends_with("transformer"));
    }
}
