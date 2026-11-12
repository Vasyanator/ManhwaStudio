/*
File: cleaning/tools/ai_editor/engines/mask_inpaint/engine.rs

Purpose:
`MaskInpaintEngine`: the state one picker entry of the no-prompt mask-inpaint engine keeps, its
`AiEngine` contract with the «ИИ-редактор области» host, its parameter panel and the polling that
drains every worker channel it owns. Everything model-specific is read from its descriptor.

Main responsibilities:
- hold the settings (with the load-vs-edit rule), the settings saver, the run, the unload and,
  for a catalog descriptor, the download controller of its bundle;
- implement `AiEngine` — id, caption, section, constraints, the one mask layer, the switch gate (a
  model job on the own bundle), the run gate, the run and the per-frame `poll`;
- draw the pinned progress (the model download a run performs) and the panel body: the mask
  note, the model's note, the settings-file problems, the download block of a catalog model, the
  parameters, the unload button and the status lines.

Key structures:
- `MaskInpaintEngine`

Notes:
The mask is MANDATORY (`allows_empty_mask` is unconditionally `false`): it says what to remove, so
an empty one describes no work. `poll` is the only place the settings are written (the shared
`SettingsSaver`), which is why the host polls the selected engine every frame.
*/

use super::*;

/// One picker entry of the mask-inpaint engine: the descriptor's model, one run button.
///
/// Constructed once per session by `engines::all_engines`, so the constructor does no GUI-thread
/// I/O: the settings load is armed onto a worker.
pub(in crate::tools::ai_editor::engines) struct MaskInpaintEngine {
    desc: &'static MaskInpaintDescriptor,
    /// The parameters. Replaced by the initial load only while `dirty` is clear — an edit the
    /// user has already made outranks the file.
    settings: MaskInpaintSettings,
    /// Channel of the initial settings load, `None` once it has landed.
    settings_rx: Option<Receiver<MaskInpaintSettingsLoad>>,
    /// Whether the initial load has landed. Gates saving: writing before it would overwrite the
    /// user's file with the in-memory defaults.
    settings_loaded: bool,
    /// What the load found wrong with the file, for the panel; a moved-aside notice retires on
    /// the first edit.
    settings_problem: Option<SettingsProblem>,
    /// The file could not be read or moved aside: it is never written this session.
    settings_save_blocked: bool,
    /// Raised by every parameter change, cleared when a save starts.
    dirty: bool,
    /// The settings writer (quiet-time debounce, one write at a time, retry, teardown flush).
    saver: SettingsSaver<MaskInpaintSettings>,
    /// The run in flight, `None` when idle. Dropping it (cancel, engine drop) stops a model
    /// download the run performs.
    run_rx: Option<EngineRunJob>,
    /// The engine's own status line under the parameters.
    run_status: Option<String>,
    /// Channel of the unload call in flight.
    unload_rx: Option<Receiver<Result<(), String>>>,
    /// What the last unload attempt reported.
    unload_status: Option<String>,
    /// The catalog specs of a `ModelSource::Catalog` descriptor (`ModelSource::catalog_bundle`);
    /// empty for a main-repository one.
    bundle: Vec<&'static ExternalModelSpec>,
    /// The explicit download of `bundle`: status probes, the download / verify job and the
    /// automatic adoption of unmarked files, all on the job service's workers; polled every
    /// frame. The controller itself re-probes on a model-store revision move (a delete in
    /// Settings), and nothing else here derives from those files: a run resolves them on its
    /// worker.
    ///
    /// `Some` only for a catalog descriptor in the product build; `None` in a TEST process
    /// (`user_data_suppressed_by_tests`), where a real controller could adopt — hash and mark —
    /// the developer's real model files.
    downloads: Option<OcrModelDownloadController>,
}

impl MaskInpaintEngine {
    /// Builds the entry of `desc` and arms its settings load on a worker.
    #[must_use]
    pub(in crate::tools::ai_editor::engines) fn new(desc: &'static MaskInpaintDescriptor) -> Self {
        let mut engine = Self {
            desc,
            settings: MaskInpaintSettings::default(),
            settings_rx: None,
            settings_loaded: false,
            settings_problem: None,
            settings_save_blocked: false,
            dirty: false,
            saver: SettingsSaver::new(desc.save_settings, desc.log_label),
            run_rx: None,
            run_status: None,
            unload_rx: None,
            unload_status: None,
            bundle: desc.source.catalog_bundle(),
            downloads: None,
        };
        // A test process (`user_data_suppressed_by_tests`) gets no controller (see `downloads`); a main-repo model has no bundle.
        if !user_data_suppressed_by_tests() && !engine.bundle.is_empty() {
            engine.downloads = Some(OcrModelDownloadController::new());
        }
        engine.request_settings_load();
        engine
    }

    /// Reads the settings file on a worker thread (never on the GUI thread).
    fn request_settings_load(&mut self) {
        let (tx, rx) = mpsc::channel();
        self.settings_rx = Some(rx);
        let desc = self.desc;
        thread::spawn(move || {
            // A failed send means the engine was dropped meanwhile: nobody waits for the answer.
            let _send_result = tx.send(load_mask_inpaint_settings(desc));
        });
    }

    /// Applies a finished settings load — its values UNLESS the user has already edited
    /// something (the edit wins, the loaded document is dropped whole), its problem and save
    /// block always.
    ///
    /// The host draws an engine's panel earlier in a frame than it polls it, so an edit made
    /// before the load lands would otherwise be replaced silently; `dirty` witnesses exactly
    /// that, because nothing clears it before `settings_loaded` is set. A disconnected channel
    /// keeps the in-memory settings and unblocks saving, so a crashed loader cannot freeze
    /// persistence forever.
    fn poll_settings_load(&mut self) {
        self.receive_settings_load(None);
    }

    /// [`Self::poll_settings_load`], blocking at most `wait` for a load still in flight (the
    /// teardown flush passes `teardown_load_wait`; `None` never blocks). Same edit-wins rule.
    fn receive_settings_load(&mut self, wait: Option<Duration>) {
        let Some(rx) = self.settings_rx.as_ref() else {
            return;
        };
        match take_settings_load(rx, wait, self.desc.log_label) {
            SettingsLoadAnswer::Landed(load) => {
                self.settings_save_blocked = load.save_blocked();
                self.settings_problem = load.problem;
                if !self.dirty {
                    self.settings = load.settings;
                }
                self.settings_loaded = true;
                self.settings_rx = None;
            }
            SettingsLoadAnswer::Pending => {}
            SettingsLoadAnswer::Lost => {
                self.settings_loaded = true;
                self.settings_rx = None;
            }
        }
    }

    /// Drives the shared `SettingsSaver` (see its `poll`); `now` is the poll's clock.
    fn poll_and_maybe_save(&mut self, now: Instant) {
        let gate = SaveGate { dirty: &mut self.dirty, loaded: self.settings_loaded, blocked: self.settings_save_blocked };
        self.saver.poll(now, gate, &self.settings, str::to_string);
    }

    /// Marks the settings dirty so a save is owed, and retires a one-off moved-aside notice.
    fn note_settings_changed(&mut self) {
        self.dirty = true;
        if matches!(self.settings_problem, Some(SettingsProblem::MovedAside(_))) {
            self.settings_problem = None;
        }
    }

    /// Drains the unload call and writes its outcome into the panel's status slot.
    fn poll_unload(&mut self) {
        let Some(rx) = self.unload_rx.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(())) => {
                self.unload_status = Some(tf!("cleaning.tools.mask_inpaint.unload_requested_status", model = (self.desc.title)()));
                self.unload_rx = None;
            }
            Ok(Err(err)) => {
                self.unload_status = Some(tf!("cleaning.inpaint.unload_error", err = err));
                self.unload_rx = None;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => self.unload_rx = None,
        }
    }

    /// Asks the backend to drop the model, on a worker.
    fn request_unload(&mut self) {
        if self.unload_rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.unload_rx = Some(rx);
        let desc = self.desc;
        thread::spawn(move || {
            // A failed send means the engine was dropped meanwhile: nobody waits for the answer.
            let _send_result = tx.send(unload_mask_inpaint(desc));
        });
    }

    /// A failed write (retried), a damaged file moved aside, or a file that blocks saving.
    fn draw_settings_problem(&self, ui: &mut egui::Ui) {
        let model = (self.desc.title)();
        if let Some(error) = self.saver.error.as_ref() {
            ui.colored_label(ms_theme::status::ERROR, error.as_str());
        }
        match &self.settings_problem {
            None => {}
            Some(SettingsProblem::MovedAside(path)) => {
                ui.colored_label(ms_theme::status::WARNING, tf!("cleaning.tools.mask_inpaint.settings_moved_aside_status", model = model, path = path.display()));
            }
            Some(SettingsProblem::SaveBlocked(reason)) => {
                ui.colored_label(ms_theme::status::ERROR, tf!("cleaning.tools.mask_inpaint.settings_save_blocked_status", model = model, err = reason));
            }
        }
    }

    /// Drives the catalog download every frame, panel visible or not: probes the bundle's
    /// never-probed specs (which also registers it for the automatic adoption) and applies the
    /// controller's worker events. Returns `true` while the GUI must keep repainting.
    fn poll_catalog_bundle(&mut self) -> bool {
        let Some(downloads) = self.downloads.as_mut() else {
            return false;
        };
        downloads.probe_unknown(&self.bundle);
        downloads.poll() || downloads.is_active()
    }

    /// The download block of a catalog model (state, size, download / resume / verify / cancel)
    /// and the click it returned, applied to this engine's bundle. Draws nothing without a
    /// controller.
    fn draw_catalog_download(&mut self, ui: &mut egui::Ui) {
        let Some(downloads) = self.downloads.as_mut() else {
            return;
        };
        match draw_ocr_model_download(ui, &downloads.panel_snapshot(&self.bundle)) {
            ModelDownloadAction::Download => downloads.start_download(&self.bundle),
            ModelDownloadAction::Verify => downloads.start_verify(&self.bundle),
            ModelDownloadAction::Cancel => downloads.cancel(),
            ModelDownloadAction::None => {}
        }
    }

    /// Draws one slider per descriptor parameter and reports whether one changed.
    fn draw_params(&mut self, ui: &mut egui::Ui) -> bool {
        let mut changed = false;
        for param in self.desc.params {
            let mut value = self.settings.value(param);
            let response = ui.add(WheelSlider::new(&mut value, param.min..=param.max).text((param.label)())).on_hover_text((param.hint)());
            if response.changed() {
                self.settings.set_value(param, value);
                changed = true;
            }
        }
        changed
    }
}

impl AiEngine for MaskInpaintEngine {
    /// The value the settings saver still owes, written now on the teardown worker. A settings
    /// load still in flight is awaited first while an edit is owed (bounded, the shared
    /// `teardown_load_wait`) and applied under the edit-wins rule, so its gate is the real one
    /// and an edit made before it landed is written instead of dropped.
    fn flush_settings_blocking(&mut self) {
        self.receive_settings_load(teardown_load_wait(self.dirty));
        let gate = SaveGate { dirty: &mut self.dirty, loaded: self.settings_loaded, blocked: self.settings_save_blocked };
        self.saver.flush_blocking(gate, &self.settings);
    }

    fn id(&self) -> &'static str {
        self.desc.id
    }

    fn title(&self) -> String {
        (self.desc.title)().to_string()
    }

    /// «Без промпта»: every model here takes an image and a mask and nothing else.
    fn section(&self) -> EngineSection {
        EngineSection::WithoutPrompt
    }

    fn requires_torch(&self) -> bool {
        true
    }

    /// The descriptor's frame; [`AiEngine::start`] re-checks the size it is handed against it.
    fn constraints(&self) -> FrameConstraints {
        self.desc.frame
    }

    /// ONE layer: the area to REMOVE. Each request carries exactly one mask.
    fn mask_layers(&self) -> Vec<MaskLayerSpec> {
        vec![MaskLayerSpec { tint: self.desc.mask_tint, label_key: MASK_LABEL_KEY }]
    }

    /// Unconditionally `false`: the mask says WHAT TO REMOVE, so an empty one describes no work.
    fn allows_empty_mask(&self) -> bool {
        false
    }

    /// The model's download while the run performs it; nothing otherwise.
    fn draw_progress(&mut self, ui: &mut egui::Ui) {
        if let Some(event) = self.run_rx.as_ref().and_then(EngineRunJob::download) {
            draw_model_download_status(ui, event);
        }
    }

    fn draw_parameters(&mut self, ui: &mut egui::Ui, _ctx: ParametersCtx<'_>) -> ParametersRequest {
        let model = (self.desc.title)();
        // The mask MEANING, stated in the engine's own body: the prompt engines share the frame
        // and the brush with the opposite meaning.
        ui.small(tf!("cleaning.tools.mask_inpaint.mask_meaning_hint", model = model));
        if let Some(note) = self.desc.note {
            ui.small(note());
        }
        self.draw_settings_problem(ui);
        ui.separator();
        // Above the parameters, as in the other catalog panels: a run refuses until it is done.
        if self.downloads.is_some() {
            self.draw_catalog_download(ui);
            ui.separator();
        }

        let mut changed = false;
        egui::CollapsingHeader::new(tf!("cleaning.tools.mask_inpaint.params_heading", model = model))
            .id_salt(self.desc.salt("params"))
            .default_open(true)
            .show(ui, |ui| {
                changed = self.draw_params(ui);
            });

        ui.separator();
        let unload_clicked = ui
            .add_enabled(self.unload_rx.is_none(), egui::Button::new(tf!("cleaning.tools.mask_inpaint.unload_button", model = model)).small())
            .clicked();
        if let Some(status) = self.unload_status.as_ref() {
            ui.small(status);
        }
        if let Some(status) = self.run_status.as_ref() {
            ui.small(status);
        }

        if unload_clicked {
            self.request_unload();
        }
        if changed {
            self.note_settings_changed();
        }
        // This engine asks nothing of the host's marks.
        ParametersRequest::default()
    }

    /// Refuses the switch while a model job (download, verify, automatic adoption, a delete from
    /// Settings) runs on THIS engine's bundle: this panel is where it shows its progress and its
    /// cancel. Another model's job does not close it. A main-repo model never blocks.
    fn switch_block_reason(&self) -> Option<String> {
        catalog_switch_block_reason(self.downloads.as_ref()?.running_job_on(&self.bundle))
    }

    /// The engine's own half of the run gate: only a run already in flight. The rectangle, the
    /// non-empty mask and the PyTorch requirement are the host's.
    fn run_block_reason(&self) -> Option<String> {
        self.run_rx.is_some().then(|| t!("cleaning.mask_editor.processing_already_running_status").to_string())
    }

    /// Starts one pass on a worker thread, which also ensures (and may download) the model.
    ///
    /// # Errors
    /// A localized message when a run is already in flight, when the region is empty, when the
    /// mask does not match the region the host declared, or when the region violates the
    /// descriptor's frame.
    fn start(&mut self, request: EngineRunRequest) -> Result<(), String> {
        if self.run_rx.is_some() {
            return Err(t!("cleaning.mask_editor.processing_already_running_status").to_string());
        }
        let (width, height) = (request.rect_px.w, request.rect_px.h);
        if width == 0 || height == 0 {
            return Err(t!("cleaning.inpaint.size_mismatch_error").to_string());
        }
        // Re-validated rather than trusted: a request that fails is refused here instead of
        // being encoded onto the wire.
        if request.region.size != [width, height] {
            return Err(t!("cleaning.inpaint.size_mismatch_error").to_string());
        }
        let [mask] = request.masks.as_slice() else {
            return Err(t!("cleaning.inpaint.size_mismatch_error").to_string());
        };
        if mask.len() != width.saturating_mul(height) {
            return Err(t!("cleaning.inpaint.size_mismatch_error").to_string());
        }
        if let Some(refusal) = region_size_refusal(width, height, &self.desc.frame) {
            return Err(refusal);
        }

        let desc = self.desc;
        let settings = self.settings.clone();
        let mask = mask.clone();
        let region = request.region;
        self.run_rx = Some(EngineRunJob::spawn(move |downloads| run_mask_inpaint(desc, &region, &mask, &settings, downloads)));
        // Cleared: the host's panel line and the frame chrome already say a run is in flight;
        // the PREVIOUS run's outcome must not linger under the new one.
        self.run_status = None;
        Ok(())
    }

    fn poll(&mut self, ctx: &egui::Context) -> EnginePoll {
        let now = Instant::now();
        self.poll_settings_load();
        self.poll_unload();
        self.poll_and_maybe_save(now);
        if let Some(after) = self.saver.wake_after(now) {
            ctx.request_repaint_after(after);
        }
        if self.poll_catalog_bundle() {
            ctx.request_repaint();
        }

        let Some(job) = self.run_rx.as_mut() else {
            return EnginePoll::Idle;
        };
        match job.try_finished() {
            Ok(Ok(image)) => {
                self.run_rx = None;
                self.run_status = Some(t!("cleaning.mask_editor.processing_done_status").to_string());
                EnginePoll::Done(image)
            }
            Ok(Err(err)) => {
                self.run_rx = None;
                let message = tf!("cleaning.mask_editor.processing_error", err = err);
                self.run_status = Some(message.clone());
                EnginePoll::Failed(message)
            }
            Err(TryRecvError::Empty) => {
                // The answer arrives on a worker, so the GUI has to be woken for it.
                ctx.request_repaint();
                EnginePoll::Running
            }
            Err(TryRecvError::Disconnected) => {
                self.run_rx = None;
                let message = t!("cleaning.mask_editor.processing_thread_crashed_error").to_string();
                self.run_status = Some(message.clone());
                EnginePoll::Failed(message)
            }
        }
    }

    /// Detaches the run in flight: its answer is dropped and dropping the job stops a model
    /// download it still performs. The backend finishes the pass: the plain call exposes no
    /// request id to cancel.
    fn cancel(&mut self) {
        if self.run_rx.take().is_some() {
            self.run_status = Some(t!("cleaning.mask_editor.processing_cancelled_status").to_string());
        }
    }

    /// Deliberately empty: a call made while the backend is down fails with the unified offline
    /// message.
    fn set_backend_available(&mut self, _available: bool) {}

    /// Deliberately empty: the host's run gate applies the PyTorch requirement itself.
    fn set_torch_available(&mut self, _available: bool) {}

    /// Deliberately empty: nothing in the panel depends on the rectangle before a run.
    fn set_region(&mut self, _region: Option<OverlayRectPx>, _geometry_settled: bool) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::region_edit_v2::engine::RunMarks;
    use crate::tools::region_edit_v2::engine_settings::settings_save_due;

    /// Whether `key` exists in the EMBEDDED English catalog (the tracked file, not the
    /// process-global active catalog another test may or may not have installed).
    fn embedded_en_catalog_has(key: &str) -> bool {
        ms_i18n::catalog::embedded_locales()
            .iter()
            .find(|(tag, _)| *tag == "en")
            .and_then(|(_, source)| serde_json::from_str::<Value>(source).ok())
            .is_some_and(|value| value.get(key).is_some())
    }

    fn request(w: usize, h: usize, masks: Vec<Vec<u8>>) -> EngineRunRequest {
        EngineRunRequest {
            page_idx: 0,
            rect_px: OverlayRectPx { x: 0, y: 0, w, h },
            region: egui::ColorImage::new([w, h], vec![Color32::BLACK; w * h]),
            masks,
            marks: RunMarks::None,
            variant_index: 0,
        }
    }

    #[test]
    fn the_aot_entry_requires_a_mask_and_lives_in_the_no_prompt_section() {
        let engine = MaskInpaintEngine::new(&AOT);
        assert_eq!(engine.id(), "aot");
        assert!(!engine.title().is_empty());
        assert_eq!(engine.section(), EngineSection::WithoutPrompt);
        assert!(engine.requires_torch());
        assert!(!engine.allows_empty_mask(), "the mask says what to REMOVE");
        assert!(!engine.answers_raw(), "the backend composites inside the mask: final pixels");
        let layers = engine.mask_layers();
        assert_eq!(layers.len(), 1, "one mask travels per request");
        assert_eq!(layers[0].tint, ms_theme::canvas::MASK_TINT);
        assert!(embedded_en_catalog_has(layers[0].label_key));
    }

    /// A catalog entry knows its bundle, but a test build builds no controller (it could adopt
    /// the developer's real files), so at rest it blocks neither the picker nor a run.
    #[test]
    fn a_catalog_entry_carries_its_bundle_and_no_controller_in_a_test_build() {
        for desc in [&ZITS, &ZITS_PP] {
            let engine = MaskInpaintEngine::new(desc);
            assert_eq!(engine.bundle.len(), desc.source.catalog_bundle().len());
            assert!(!engine.bundle.is_empty(), "{}", desc.id);
            assert!(engine.downloads.is_none(), "{}: no controller in a test build", desc.id);
            assert!(engine.switch_block_reason().is_none());
            assert!(engine.run_block_reason().is_none());
            assert_eq!(engine.section(), EngineSection::WithoutPrompt);
            assert!(!engine.allows_empty_mask());
        }
        assert!(MaskInpaintEngine::new(&AOT).bundle.is_empty(), "a main-repo model has no download block");
    }

    /// A grid of 8 with a shortest side of 8, and no area or aspect cap (the legacy AOT tool's).
    #[test]
    fn the_aot_constraints_are_a_grid_of_8_with_no_area_or_aspect_cap() {
        let constraints = MaskInpaintEngine::new(&AOT).constraints();
        assert_eq!(constraints.multiple, 8);
        assert_eq!(constraints.min_side, 8);
        assert!(constraints.max_area.is_none());
        assert!(constraints.aspect.is_none());
    }

    /// A malformed request is refused by `start`, and a refusal leaves no run behind.
    #[test]
    fn start_refuses_a_request_whose_sizes_do_not_agree() {
        let mut engine = MaskInpaintEngine::new(&AOT);
        assert!(engine.start(request(8, 8, vec![vec![0u8; 8]])).is_err(), "short mask");
        assert!(engine.start(request(8, 8, vec![vec![0u8; 64], vec![0u8; 64]])).is_err(), "two layers");
        let mut wrong_region = request(8, 8, vec![vec![0u8; 64]]);
        wrong_region.region = egui::ColorImage::new([4, 4], vec![Color32::BLACK; 16]);
        assert!(engine.start(wrong_region).is_err(), "region of another size");
        assert!(engine.start(request(0, 0, vec![Vec::new()])).is_err(), "empty rectangle");
        assert!(engine.run_rx.is_none(), "a refused start must leave no run behind");
    }

    /// A region off the declared grid is refused by `start`, not encoded onto the wire.
    #[test]
    fn start_refuses_a_region_that_violates_the_declared_constraints() {
        for (w, h) in [(7usize, 8usize), (9, 16)] {
            let mut engine = MaskInpaintEngine::new(&AOT);
            assert!(engine.start(request(w, h, vec![vec![255u8; w * h]])).is_err(), "{w}x{h} is off the grid of 8");
            assert!(engine.run_rx.is_none());
        }
    }

    /// The run gate closes only on a run in flight; cancel releases it and stops the download.
    #[test]
    fn the_run_gate_reports_only_a_run_in_flight_and_cancel_stops_the_download() {
        let mut engine = MaskInpaintEngine::new(&AOT);
        assert!(engine.run_block_reason().is_none());
        let (job, _tx, download_cancel) = EngineRunJob::for_test();
        engine.run_rx = Some(job);
        assert!(engine.run_block_reason().is_some());
        engine.cancel();
        assert!(engine.run_block_reason().is_none(), "cancel releases the gate");
        assert!(engine.run_status.is_some(), "cancel says so in the status slot");
        assert!(download_cancel.load(std::sync::atomic::Ordering::Relaxed), "cancel stops the run's model download");
    }

    /// An edit made before the load lands survives it, and saving is unblocked for it.
    #[test]
    fn an_edit_made_before_the_load_lands_survives_it() {
        let mut engine = MaskInpaintEngine::new(&AOT);
        let (tx, rx) = mpsc::channel();
        engine.settings_rx = Some(rx);
        engine.settings_loaded = false;
        engine.dirty = false;
        let param = &AOT.params[0];

        engine.settings.set_value(param, param.min);
        engine.note_settings_changed();
        let from_file: MaskInpaintSettings = serde_json::from_value(json!({ "inpaint_size": param.max })).expect("settings");
        tx.send(MaskInpaintSettingsLoad { settings: from_file, problem: None }).expect("the engine listens");
        engine.poll_settings_load();

        assert_eq!(engine.settings.value(param), param.min, "the load must not overwrite an edit");
        assert!(engine.settings_loaded && engine.dirty);
        assert!(settings_save_due(engine.dirty, engine.settings_loaded, engine.saver.rx.is_some()), "the edit is what gets written next");
    }

    /// S-129: a teardown that begins before the settings load landed waits for it (bounded),
    /// keeps the edit made before it (the edit wins) and WRITES that edit — not drops it because
    /// the saver refuses to write before the load. The load lands only after the flush started.
    #[test]
    fn a_teardown_that_beats_the_load_still_writes_the_edit() {
        static WRITES: std::sync::Mutex<Vec<MaskInpaintSettings>> = std::sync::Mutex::new(Vec::new());
        fn record(settings: &MaskInpaintSettings) -> Result<(), String> {
            WRITES.lock().map_err(|err| err.to_string())?.push(settings.clone());
            Ok(())
        }
        let mut engine = MaskInpaintEngine::new(&AOT);
        let (tx, rx) = mpsc::channel();
        engine.settings_rx = Some(rx);
        engine.settings_loaded = false;
        engine.dirty = false;
        let param = &AOT.params[0];
        engine.saver = SettingsSaver::new(record, "test");
        engine.settings.set_value(param, param.min);
        engine.note_settings_changed();
        let from_file = MaskInpaintSettingsLoad { settings: serde_json::from_value(json!({ "inpaint_size": param.max })).expect("settings"), problem: None };
        let late_loader = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            tx.send(from_file).is_ok()
        });
        engine.flush_settings_blocking();
        assert!(late_loader.join().expect("the late loader thread ran"), "the engine still listened for the load");
        let writes = WRITES.lock().expect("the test log");
        assert_eq!(writes.len(), 1, "the edit is written once, synchronously, at teardown");
        assert_eq!(writes[0].value(param), param.min, "the edit, not the file, is written");
        assert!(engine.settings_loaded && !engine.dirty, "the load was taken and nothing is owed any more");
    }

    /// With nothing edited the load applies, and a save-blocking problem blocks the gate.
    #[test]
    fn a_load_applies_when_the_user_has_changed_nothing() {
        let mut engine = MaskInpaintEngine::new(&AOT);
        let (tx, rx) = mpsc::channel();
        engine.settings_rx = Some(rx);
        engine.settings_loaded = false;
        engine.dirty = false;
        let param = &AOT.params[0];
        let from_file: MaskInpaintSettings = serde_json::from_value(json!({ "inpaint_size": 1024 })).expect("settings");
        tx.send(MaskInpaintSettingsLoad { settings: from_file, problem: Some(SettingsProblem::SaveBlocked("denied".to_string())) }).expect("the engine listens");
        engine.poll_settings_load();
        assert_eq!(engine.settings.value(param), 1024);
        assert!(engine.settings_loaded);
        assert!(engine.settings_save_blocked, "an unreadable file is never written");
    }

    /// Nothing is written before the initial load has landed; the change stays owed.
    #[test]
    fn settings_are_never_saved_before_the_load_lands() {
        let mut engine = MaskInpaintEngine::new(&AOT);
        engine.settings_loaded = false;
        engine.note_settings_changed();
        engine.poll_and_maybe_save(Instant::now() + Duration::from_secs(60));
        assert!(engine.saver.rx.is_none(), "saving the defaults before the load would clobber the user's file");
        assert!(engine.dirty, "the change is still pending, not lost");
    }

    /// The first edit retires a one-off moved-aside notice; a save block stays.
    #[test]
    fn an_edit_retires_the_moved_aside_notice() {
        let mut engine = MaskInpaintEngine::new(&AOT);
        engine.settings_problem = Some(SettingsProblem::MovedAside(PathBuf::from("/home/u/fictional/aot.malformed-1.json")));
        engine.note_settings_changed();
        assert!(engine.settings_problem.is_none());
        engine.settings_problem = Some(SettingsProblem::SaveBlocked("denied".to_string()));
        engine.note_settings_changed();
        assert!(engine.settings_problem.is_some());
    }
}
