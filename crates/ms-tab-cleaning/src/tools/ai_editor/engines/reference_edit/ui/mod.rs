/*
File: cleaning/tools/ai_editor/engines/reference_edit/ui/mod.rs

Purpose:
The parameter panel of the reference-edit engine: the panel BODY and its order, and the root of
the `ui` module whose siblings draw the folded sections.

Main responsibilities:
- own `RefEditPanelCtx` (everything the panel reads or mutates for exactly one frame) and
  `RefEditPanelIntents` (what the controls ask the engine to do, folded after the frame);
- draw the body in its ORDER: the settings-file notice, the runtime switch (PyTorch /
  Stable-Diffusion.cpp, the shared `draw_runtime_switch`; closed with the reason while a job of
  either runtime runs), the prompt block (the field, right under it the «через энкодер» switches
  on PyTorch for a model that has them, then the
  preset name with «Кэшировать» / «Переименовать», the one cache line — the images-in-the-encoder
  line in its place in that mode — the «Библиотека промптов» toggle and fold, all the shared
  `../../shared/prompt_cache_ui.rs` block fed with the engine's context; on sd.cpp, or for a model
  without a library, no library part), «Референсы» (not drawn when the model takes none), steps
  (a fixed count draws no slider) and seed, the readiness line (on sd.cpp: the shared runtime line,
  then the files line), then the sibling folds «Установка модели» (`install.rs`),
  «Память и скорость» (the shared `large_model_resources` widget with the DiT format rows and
  «Энкодер на CPU», then the shared text-encoder format rows; on sd.cpp replaced by the shared
  «Stable-Diffusion.cpp» options) and «Для экспертов»
  (`advanced.rs`), the mask note, and last the shared
  «Постобработка» section (`shared::draw_postprocess_section`, bottom-docked).
- hide, never fake, what sd.cpp does not have: the prompt library, the «через энкодер» switches, the AE
  dtype, the fp8 path, the memory widget and the backend's `.unload`; and whatever the descriptor
  names no capability for.

Key structures:
- `RefEditPanelCtx`, `RefEditPanelIntents`

Key functions:
- `RefEditPanelCtx::draw()` and the per-block methods
- `ref_edit_apply_encoder_pick()`: stores a picked encoder row (known wire ids only)

Notes:
FLUX.2 klein's rule: what is touched per edit (prompt, references, steps, seed) is never folded;
what is set once per machine always is. The panel decides nothing a test would assert — the
lines come from `../decisions.rs` and the shared `prompt_cache_gates` / `prompt_cache_line`, the
state belongs to `../engine/`. No literals: every text is a `cleaning.tools.reference_edit.*` or a
shared `cleaning.tools.prompt_library.*` key, or the descriptor's `EngineTexts` when it names the
model; a `cleaning.tools.flux3_klein.*` key is read only behind the descriptor capability that
only FLUX.3 declares (the closed «через энкодер» switches: `encoder_images` without a vision
file); localized collapsibles carry stable salts, all derived from `EngineDescriptor::salt`.
*/

use super::*;
use crate::tools::ai_editor::large_model_resources::draw_encoder_formats;

// «Установка модели»: the two weight-format pickers, source mode, package folder or the catalog
// download block, residency, unload (an inherent `impl RefEditPanelCtx` block, so nothing to
// import).
mod install;
// «Для экспертов».
mod advanced;
use advanced::*;

/// What the panel's controls asked for this frame, folded by `ReferenceEditEngine::apply_intents`.
#[derive(Debug, Default)]
pub(super) struct RefEditPanelIntents {
    /// A persisted value changed (a save is owed, the forecast re-armed).
    pub(super) settings_changed: bool,
    /// Only a «Постобработка» value changed: a save is owed, the forecast and `.status` are
    /// not re-asked (`ReferenceEditEngine::note_postprocess_changed`).
    pub(super) postprocess_changed: bool,
    /// Only the «Нет» stash (`uncached_prompt`) moved: a save is owed, nothing else.
    pub(super) uncached_changed: bool,
    /// «Обновить»: re-ask `.status`.
    pub(super) want_status: bool,
    /// «Обновить»: the forecast's machine may have changed outside the app.
    pub(super) want_forecast: bool,
    /// What the user did in the memory widget.
    pub(super) resources_actions: Vec<ResourcesAction>,
    /// «Выгрузить из памяти» (the backend's `.unload`, PyTorch).
    pub(super) unload: bool,
    /// «Выгрузить модель» of the sd.cpp worker process (`spawn_sdcpp_unload`).
    pub(super) sdcpp_unload: bool,
    /// A file dialog to open.
    pub(super) picker: Option<RefEditPickerPurpose>,
    /// A reference to drop (its index).
    pub(super) remove_reference: Option<usize>,
    /// «Убрать все».
    pub(super) clear_references: bool,
    pub(super) hf_token_action: Option<HfTokenAction>,
    /// The catalog download block's click (download / verify / cancel).
    pub(super) catalog_action: ModelDownloadAction,
    /// The one prompt-library control pressed this frame («Кэшировать», «Переименовать»,
    /// «Экспорт», «Импорт»).
    pub(super) prompt_cache_action: Option<PromptCacheAction>,
}

/// Everything the panel may read or mutate, borrowed for one frame.
pub(super) struct RefEditPanelCtx<'a> {
    /// The model the panel draws.
    pub(super) desc: &'static EngineDescriptor,
    pub(super) settings: &'a mut RefEditSettings,
    /// The seed field's text (blank = random).
    pub(super) seed_input: &'a mut String,
    /// The seed the last finished run used.
    pub(super) last_seed: Option<u64>,
    /// The last `.status` answer (raw: the residency line is about the machine, not the root).
    pub(super) status: Option<&'a RefEditStatus>,
    /// The same answer only while it describes the current root (presence marks, format rows).
    pub(super) current_status: Option<&'a RefEditStatus>,
    pub(super) status_error: Option<&'a str>,
    /// THE model verdict, already guarded against a stale answer.
    pub(super) readiness: RefEditModelReadiness,
    pub(super) resources: ResourcesView<'a>,
    pub(super) references: &'a RefEditReferences,
    /// Picked files are being read.
    pub(super) references_busy: bool,
    pub(super) references_errors: &'a [String],
    pub(super) settings_problem: Option<&'a SettingsProblem>,
    pub(super) save_error: Option<&'a str>,
    pub(super) unload_status: Option<&'a str>,
    pub(super) hf_token_state: ms_sysprobe::hf_token::HfTokenState,
    pub(super) hf_token_input: &'a mut String,
    pub(super) hf_token_status: Option<&'a str>,
    pub(super) hf_token_busy: bool,
    /// The gated repositories of the current bundle not known to be installed
    /// (`catalog_gated_repos_missing`); the token row is drawn while it is non-empty.
    pub(super) gated_repos: &'a [&'static str],
    /// The catalog block's state for the bundle the selection needed when the frame began
    /// (download mode, `ReferenceEditEngine::catalog_snapshot`); `None` otherwise or in a test build.
    pub(super) catalog_snapshot: Option<&'a OcrModelPanelSnapshot>,
    /// The catalog bundle is known to be incomplete: the readiness line says so.
    pub(super) bundle_missing: bool,
    pub(super) ai_backend_available: bool,
    /// A run or a prompt-cache operation holds the backend and the bar
    /// (`ReferenceEditEngine::pipeline_busy`): every prompt-library control waits for it.
    pub(super) pipeline_busy: bool,
    /// The model's prompt library (the shared controller): the listing, the name field, the
    /// outcome lines and the session-only «Библиотека промптов» fold flag.
    pub(super) prompt_cache: &'a mut PromptCacheController,
    /// Three-state `.status` answer for the prompt in the field (`Some(true)` served from the
    /// cache, `Some(false)` not, `None` not known), guarded to the prompt it was asked about.
    pub(super) prompt_cache_state: Option<bool>,
    /// The entry `.status` named for that prompt (same guard): the encoder the line names first.
    pub(super) prompt_cache_status_entry: Option<&'a PromptLibraryEntry>,
    /// The process-global Stable-Diffusion.cpp status snapshot of this frame.
    pub(super) sdcpp_status: &'a ms_sdcpp::SdCppStatus,
    /// The `--no-ai` / platform gate of the sd.cpp route.
    pub(super) sdcpp_local: Result<(), ms_local_ai::local_ai::LocalAiOff>,
    /// The device saved for sd.cpp, as the files worker last read it (`None` = not read yet).
    pub(super) sdcpp_device: Option<&'a ms_config::SdCppDeviceChoice>,
    /// What is known about the sd.cpp files of the current selection.
    pub(super) sdcpp_files: RefEditSdcppFilesState,
    /// Why the runtime switch is closed (`ReferenceEditEngine::runtime_switch_block_reason`).
    pub(super) runtime_switch_block: Option<&'a str>,
    /// Why the PyTorch side alone is closed (PyTorch unavailable, `pytorch_unavailable_reason`).
    pub(super) pytorch_unavailable: Option<&'static str>,
    /// Whether the runtime switch is drawn (the sd.cpp route is available, or it is selected).
    pub(super) show_runtime_switch: bool,
    pub(super) install_section_seeded: &'a mut bool,
    pub(super) install_section_open_prev: &'a mut Option<bool>,
    pub(super) intents: &'a mut RefEditPanelIntents,
}

impl RefEditPanelCtx<'_> {
    /// Draws the scrolled body in its designed order (see the file header).
    pub(super) fn draw(&mut self, ui: &mut egui::Ui) {
        self.draw_settings_problem(ui);
        self.draw_runtime_row(ui);
        self.draw_prompt(ui);
        self.draw_references(ui);
        self.draw_steps_and_seed(ui);
        let install_requested = match self.settings.runtime(self.desc) {
            ImageEditRuntime::PyTorch => self.draw_readiness(ui),
            ImageEditRuntime::SdCpp => self.draw_sdcpp_readiness_block(ui),
        };
        self.draw_install_section(ui, install_requested);
        match self.settings.runtime(self.desc) {
            ImageEditRuntime::PyTorch => self.draw_memory_section(ui),
            ImageEditRuntime::SdCpp => {
                // The shared options widget draws no heading: the section titles it, closed by
                // default like the «Память и скорость» section it replaces.
                let options = &mut self.settings.sdcpp;
                let changed = &mut self.intents.settings_changed;
                let desc = self.desc;
                RegionEditToolBase::draw_region_editor_collapsible_section(ui, desc.salt("sdcpp"), t!("cleaning.tools.sdcpp.options_heading"), false, |ui| {
                    *changed |= draw_sdcpp_options(ui, options, &desc.salt("sdcpp_options"));
                });
            }
        }
        draw_advanced_section(ui, self.desc, self.settings, &mut self.intents.settings_changed);
        ui.separator();
        ui.small((self.desc.texts.mask_hint)());
        // LAST: the shared section docks at the bottom of the body's free room. A change is a
        // save like any other edit (but no forecast question); the host re-derives a pending
        // result from it every frame.
        self.intents.postprocess_changed |= draw_postprocess_section(ui, self.desc.salt_stem, &mut self.settings.postprocess);
    }

    /// A failed write (retried), a damaged file moved aside, or a file that blocks saving.
    fn draw_settings_problem(&mut self, ui: &mut egui::Ui) {
        if let Some(error) = self.save_error {
            ui.colored_label(ms_theme::status::ERROR, error);
        }
        match self.settings_problem {
            None => {}
            Some(SettingsProblem::MovedAside(path)) => {
                ui.colored_label(ms_theme::status::WARNING, (self.desc.texts.settings_error)(SettingsText::MovedAside, &path.display()));
            }
            Some(SettingsProblem::SaveBlocked(reason)) => {
                ui.colored_label(ms_theme::status::ERROR, (self.desc.texts.settings_error)(SettingsText::SaveBlocked, &reason));
            }
        }
    }

    /// The PyTorch / Stable-Diffusion.cpp switch at the top of the body (the shared widget under
    /// a fixed salt), closed with the reason while a job of either runtime runs. A change is a
    /// settings change: saved, and the engine re-probes the bundle the new runtime needs.
    fn draw_runtime_row(&mut self, ui: &mut egui::Ui) {
        if !self.show_runtime_switch {
            return;
        }
        let mut runtime = self.settings.runtime(self.desc);
        if draw_runtime_switch(ui, &mut runtime, self.runtime_switch_block, self.pytorch_unavailable, &self.desc.salt("runtime")) {
            self.settings.runtime = runtime.wire().to_string();
            self.intents.settings_changed = true;
        }
    }

    /// Whether «Установка модели» has a definite verdict to seed its fold with: `None` = not
    /// known yet, `Some(true)` = ready, `Some(false)` = something to install or fix. PyTorch reads
    /// the `.status` verdict, sd.cpp the files state.
    pub(super) fn install_verdict(&self) -> Option<bool> {
        match self.settings.runtime(self.desc) {
            ImageEditRuntime::PyTorch => match self.readiness {
                RefEditModelReadiness::Unknown => None,
                RefEditModelReadiness::Ready => Some(true),
                RefEditModelReadiness::Missing(_) | RefEditModelReadiness::NoRoot | RefEditModelReadiness::RootNotAbsolute => Some(false),
            },
            ImageEditRuntime::SdCpp => match self.sdcpp_files {
                RefEditSdcppFilesState::Checking => None,
                RefEditSdcppFilesState::Ready => Some(true),
                RefEditSdcppFilesState::Refused(_) => Some(false),
            },
        }
    }

    /// The prompt block, FLUX.2 klein's UX: the field (one, in any language — the encoder is
    /// multilingual), the preset name with «Кэшировать» / «Переименовать», the one line about
    /// the cache, the «Библиотека промптов» toggle and its fold.
    ///
    /// The field is MATCHED against the model's library every frame: a typed text equal to a
    /// preset's (after trimming) is that preset — the name field shows its name, the line names
    /// the encoder of the entry a run will use — and a text no preset holds is kept as the «Нет»
    /// stash (`track_uncached`). An edit (typed or picked) is a settings change; the engine
    /// re-asks `.status` from it (`note_settings_changed`: `prompt_cached` is about one prompt).
    /// While an image goes to the encoder (`text_mode_in_effect` false) the library serves
    /// nothing: «Кэшировать» is closed with that reason (`ref_edit_cache_context`) and the
    /// images-in-the-encoder line takes the cache line's place; the library still picks, exports
    /// and imports texts.
    ///
    /// The «через энкодер» switches sit right under the field (`draw_encoder_images`), on
    /// PyTorch only. On Stable-Diffusion.cpp, and for a model without a library, no library part
    /// is drawn: the library is the backend's capability.
    fn draw_prompt(&mut self, ui: &mut egui::Ui) {
        ui.separator();
        let desc = self.desc;
        ui.label(t!("cleaning.tools.reference_edit.prompt_label")).on_hover_text((desc.texts.prompt_tooltip)());
        self.intents.settings_changed |= ui
            .add(
                egui::TextEdit::multiline(&mut self.settings.prompt)
                    .id_salt(desc.salt("prompt"))
                    .hint_text((desc.texts.prompt_hint)())
                    .desired_rows(3),
            )
            .changed();
        if self.settings.runtime(desc) == ImageEditRuntime::PyTorch {
            self.draw_encoder_images(ui);
        }
        let Some(library) = desc.prompt_library.filter(|_| self.settings.runtime(desc) == ImageEditRuntime::PyTorch) else {
            return;
        };
        self.intents.uncached_changed |= track_uncached(&mut self.settings.uncached_prompt, self.prompt_cache.library.as_ref(), &self.settings.prompt);
        {
            let ctl = &mut *self.prompt_cache;
            let hit = ctl.library.as_ref().and_then(|listing| listing.text_for(&self.settings.prompt));
            sync_preset_name(&mut ctl.name_input, &mut ctl.name_synced_for, hit);
        }
        let text_encoder_available = self.text_encoder_available();
        let hit = self.prompt_cache.hit(&self.settings.prompt);
        // NOT the cache job alone: a run holds the same pipeline and the same progress bar.
        let gates = prompt_cache_gates(
            &ref_edit_cache_context(desc, library, self.settings),
            hit,
            &self.prompt_cache.name_input,
            self.prompt_cache_state,
            text_encoder_available,
            self.ai_backend_available,
            self.pipeline_busy,
        );
        let caption = |entry: &PromptLibraryEntry| ref_edit_encoder_caption(desc, entry);
        let line = prompt_cache_line(hit.map(|text| &text.selected), self.prompt_cache_status_entry, self.prompt_cache_state, text_encoder_available, &caption);
        let salts = (desc.salt("prompt_cache_name"), desc.salt("prompt_library"));
        if let Some(action) = draw_cache_row(ui, &mut self.prompt_cache_view(&gates, &caption, &salts)) {
            self.intents.prompt_cache_action = Some(action);
        }
        if self.settings.text_mode_in_effect(desc) {
            draw_prompt_cache_line(ui, &line);
        } else {
            ui.small(t!("cleaning.tools.reference_edit.prompt_cache_images_status"));
        }
        draw_prompt_library_toggle(ui, &mut self.prompt_cache.library_open);
        if self.prompt_cache.library_open {
            let output = draw_prompt_cache_library(ui, &mut self.prompt_cache_view(&gates, &caption, &salts));
            if output.prompt_changed {
                self.intents.settings_changed = true;
            }
            if let Some(action) = output.action {
                self.intents.prompt_cache_action = Some(action);
            }
        }
    }

    /// The «через энкодер» switches under the prompt: the region one, and the references one for
    /// a model that takes extra references (it also covers the marks reference). Not drawn for a
    /// model without them. While the selected encoder cannot see images
    /// (`encoder_images_allowed` false: FLUX.3's GGUF encoder) both are closed and show the
    /// EFFECTIVE value — off, what `normalized()` sends — while the stored choices are left
    /// untouched and come back with an encoder that sees images; the reason is on hover AND in a
    /// line under them. A flip is a settings change: saved, the forecast and `.status` re-asked.
    fn draw_encoder_images(&mut self, ui: &mut egui::Ui) {
        let desc = self.desc;
        if desc.encoder_images.is_none() {
            return;
        }
        let references = desc.max_extra_references > 0;
        if self.settings.encoder_images_allowed(desc) {
            self.intents.settings_changed |= ui
                .checkbox(&mut self.settings.region_to_encoder, t!("cleaning.tools.reference_edit.region_to_encoder_label"))
                .on_hover_text(t!("cleaning.tools.reference_edit.region_to_encoder_hint"))
                .changed();
            if references {
                self.intents.settings_changed |= ui
                    .checkbox(&mut self.settings.references_to_encoder, t!("cleaning.tools.reference_edit.references_to_encoder_label"))
                    .on_hover_text(t!("cleaning.tools.reference_edit.references_to_encoder_hint"))
                    .changed();
            }
            return;
        }
        // Only a descriptor without a vision file reaches here (FLUX.3): the reason is its key.
        let mut effective = false;
        ui.add_enabled(false, egui::Checkbox::new(&mut effective, t!("cleaning.tools.reference_edit.region_to_encoder_label")))
            .on_disabled_hover_text(t!("cleaning.tools.flux3_klein.vl_refs_gguf_disabled_hint"));
        if references {
            ui.add_enabled(false, egui::Checkbox::new(&mut effective, t!("cleaning.tools.reference_edit.references_to_encoder_label")))
                .on_disabled_hover_text(t!("cleaning.tools.flux3_klein.vl_refs_gguf_disabled_hint"));
        }
        ui.small(t!("cleaning.tools.flux3_klein.vl_refs_gguf_disabled_hint"));
    }

    /// The shared prompt-cache block's borrow for one draw call: the controller, the prompt
    /// field and the «Нет» stash, with the engine's encoder `caption` and its two stable id
    /// `salts` (name field, library; never localized: the name field's text cursor and the
    /// picker's popup live under them). This engine has no notes of its own (no legacy migration).
    fn prompt_cache_view<'b>(&'b mut self, gates: &'b PromptCacheGates, caption: &'b dyn Fn(&PromptLibraryEntry) -> String, salts: &'b (String, String)) -> PromptCacheBlockView<'b> {
        PromptCacheBlockView {
            ctl: &mut *self.prompt_cache,
            prompt: &mut self.settings.prompt,
            uncached: &self.settings.uncached_prompt,
            gates,
            caption,
            name_id_salt: &salts.0,
            library_id_salt: &salts.1,
            notes: &[],
        }
    }

    /// Whether the selected text encoder is on this machine, as the backend reports it: the
    /// guarded `.status` row of the selected format first (re-asked on every selection change),
    /// the library listing's own answer as the fallback while `.status` is outstanding. `None`
    /// claims nothing.
    fn text_encoder_available(&self) -> Option<bool> {
        self.current_status
            .map(|status| status.encoder_available(self.settings.encoder_format(self.desc)))
            .or_else(|| self.prompt_cache.library.as_ref().and_then(|library| library.text_encoder_available))
    }

    /// «Референсы»: the extra images (name, size, remove), «Добавить» / «Убрать все», the count
    /// out of the maximum, and why the last picked files were not all added. Not drawn for a model
    /// that takes no extra reference.
    fn draw_references(&mut self, ui: &mut egui::Ui) {
        if self.desc.max_extra_references == 0 {
            return;
        }
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            ui.label(tf!("cleaning.tools.reference_edit.references_heading", count = self.references.items.len(), max = self.desc.max_extra_references))
                .on_hover_text(t!("cleaning.tools.reference_edit.references_tooltip"));
            if gated_button(
                ui,
                self.references.free_slots() > 0 && !self.references_busy,
                t!("cleaning.tools.reference_edit.references_add_button"),
                t!("cleaning.tools.reference_edit.references_add_tooltip"),
                t!("cleaning.tools.reference_edit.references_add_disabled_tooltip"),
            ) {
                self.intents.picker = Some(RefEditPickerPurpose::References);
            }
            if !self.references.items.is_empty()
                && ui.small_button(t!("cleaning.tools.reference_edit.references_clear_button")).on_hover_text(t!("cleaning.tools.reference_edit.references_clear_tooltip")).clicked()
            {
                self.intents.clear_references = true;
            }
            if self.references_busy {
                ui.spinner();
            }
        });
        for (index, reference) in self.references.items.iter().enumerate() {
            ui.horizontal(|ui| {
                // The glyph is not prose; its meaning is on the hover.
                if ui.small_button("✖").on_hover_text(t!("cleaning.tools.reference_edit.references_remove_tooltip")).clicked() {
                    self.intents.remove_reference = Some(index);
                }
                // A file name and a size are data, not prose.
                ui.small(format!("{}. {} — {}×{}", index + 1, reference.name, reference.size[0], reference.size[1]));
            });
        }
        for error in self.references_errors {
            ui.colored_label(ms_theme::status::ERROR, error);
        }
    }

    /// The steps and the seed — touched between two runs of the same prompt, so never folded. A
    /// fixed step count draws no slider.
    fn draw_steps_and_seed(&mut self, ui: &mut egui::Ui) {
        ui.separator();
        let steps = self.desc.steps;
        if steps.is_range() {
            self.intents.settings_changed |= ui
                .add(WheelSlider::new(&mut self.settings.steps, steps.min..=steps.max).text(t!("cleaning.common.steps_label")))
                .on_hover_text((self.desc.texts.steps_hint)())
                .changed();
        }
        ui.horizontal(|ui| {
            ui.label(t!("cleaning.tools.reference_edit.seed_label")).on_hover_text(t!("cleaning.tools.reference_edit.seed_hint"));
            let edit = ui.add(
                egui::TextEdit::singleline(self.seed_input)
                    .id_salt(self.desc.salt("seed"))
                    .hint_text(t!("cleaning.tools.reference_edit.seed_random_hint"))
                    .desired_width(180.0),
            );
            if edit.on_hover_text(t!("cleaning.tools.reference_edit.seed_hint")).changed()
                && let Some(seed) = parse_seed_input(self.seed_input).seed()
                && seed != self.settings.seed
            {
                self.settings.seed = seed;
                self.intents.settings_changed = true;
            }
        });
        if parse_seed_input(self.seed_input) == RefEditSeedInput::Invalid {
            ui.colored_label(ms_theme::status::ERROR, t!("cleaning.tools.reference_edit.seed_invalid_error"));
        }
        if let Some(last) = self.last_seed {
            ui.horizontal_wrapped(|ui| {
                ui.small(tf!("cleaning.tools.reference_edit.last_seed_status", seed = last));
                if self.settings.seed != Some(last)
                    && ui.small_button(t!("cleaning.tools.reference_edit.reuse_seed_button")).on_hover_text(t!("cleaning.tools.reference_edit.reuse_seed_tooltip")).clicked()
                {
                    *self.seed_input = last.to_string();
                    self.settings.seed = Some(last);
                    self.intents.settings_changed = true;
                }
            });
        }
    }

    /// The ONE line about whether the model is installed, with «Установить» while something
    /// is missing and «Обновить» always. Returns whether «Установить» was pressed.
    fn draw_readiness(&mut self, ui: &mut egui::Ui) -> bool {
        ui.separator();
        let memory = match self.readiness {
            RefEditModelReadiness::Ready => self
                .resources
                .profiles
                .and_then(|profiles| forecast_line(profiles).map(|line| RefEditMemorySummary { line, fits: profiles.selected.fits })),
            RefEditModelReadiness::Missing(_) | RefEditModelReadiness::NoRoot | RefEditModelReadiness::RootNotAbsolute | RefEditModelReadiness::Unknown => None,
        };
        let line = ref_edit_readiness_line(self.desc, &self.readiness, self.bundle_missing, memory);
        let install_requested = self.draw_readiness_line(ui, &line);
        if let Some(error) = self.status_error {
            ui.colored_label(ms_theme::status::ERROR, tf!("cleaning.tools.reference_edit.status_error", err = error));
        }
        install_requested
    }

    /// The readiness of the Stable-Diffusion.cpp runtime: the shared runtime line (installed,
    /// host requirement, device, version), then the ONE line about the selection's files with
    /// «Установить» while something is missing and «Обновить» always (it re-checks the files and
    /// the runtime). Returns whether «Установить» was pressed.
    fn draw_sdcpp_readiness_block(&mut self, ui: &mut egui::Ui) -> bool {
        ui.separator();
        draw_sdcpp_readiness(ui, self.sdcpp_status, self.sdcpp_local, self.sdcpp_device);
        let line = ref_edit_sdcpp_readiness_line(&self.sdcpp_files, self.bundle_missing);
        self.draw_readiness_line(ui, &line)
    }

    /// One readiness line in its tone, with «Установить» when it offers it and «Обновить».
    /// Returns whether «Установить» was pressed.
    fn draw_readiness_line(&mut self, ui: &mut egui::Ui, line: &RefEditReadinessLine) -> bool {
        let mut install_requested = false;
        ui.horizontal_wrapped(|ui| {
            match line.tone() {
                RefEditLineTone::Ok => {
                    ui.colored_label(ms_theme::status::SUCCESS, line.text());
                }
                RefEditLineTone::Warn => {
                    ui.colored_label(ms_theme::status::WARNING, line.text());
                }
                RefEditLineTone::Neutral => {
                    ui.small(line.text());
                }
            }
            if line.offers_install()
                && ui.small_button(t!("cleaning.tools.reference_edit.install_button")).on_hover_text(t!("cleaning.tools.reference_edit.install_hint")).clicked()
            {
                install_requested = true;
            }
            if ui.small_button(t!("cleaning.tools.reference_edit.refresh_state_button")).on_hover_text(t!("cleaning.tools.reference_edit.refresh_state_hint")).clicked() {
                self.intents.want_status = true;
                self.intents.want_forecast = true;
            }
        });
        install_requested
    }

    /// «Память и скорость»: the shared two-axis widget with the DiT format rows and
    /// «Энкодер на CPU», and the text encoder's format rows right under it
    /// (`draw_encoder_formats`, FLUX.2 klein's layout; drawn only when the answer carries two
    /// rows or more). A picked encoder row is stored through [`ref_edit_apply_encoder_pick`] and
    /// raises `settings_changed`, which saves it and re-arms the forecast, `.status` and the
    /// catalog bundle probe (`ReferenceEditEngine::fold_panel_frame`). Folded by default; the
    /// forecast is on the readiness line already.
    fn draw_memory_section(&mut self, ui: &mut egui::Ui) {
        let desc = self.desc;
        let settings = &mut *self.settings;
        let intents = &mut *self.intents;
        let resources = &mut self.resources;
        RegionEditToolBase::draw_region_editor_collapsible_section(ui, desc.salt("memory"), t!("cleaning.tools.reference_edit.memory_heading"), false, |ui| {
            // Copied out before `reborrow` hands the view to the widget.
            let profiles = resources.profiles;
            let mut choice = settings.step_choice();
            let actions = draw_large_model_resources(
                ui,
                &desc.salt("resources"),
                &mut choice,
                Some(&mut settings.format),
                Some(&mut settings.encoder_on_cpu),
                resources.reborrow(),
            );
            if actions.contains(&ResourcesAction::StepsChanged) {
                intents.settings_changed |= settings.set_step_choice(choice);
            }
            intents.resources_actions.extend(actions);
            if let Some(profiles) = profiles {
                // The widget marks the row of the NORMALIZED choice: a stored id the vocabulary
                // does not know reads as the default encoder everywhere else too.
                let mut encoder = settings.encoder_format(desc).wire.to_string();
                if let Some(picked) = draw_encoder_formats(ui, profiles, &mut encoder) {
                    intents.settings_changed |= ref_edit_apply_encoder_pick(desc, settings, &picked);
                }
            }
        });
    }
}

/// Stores the text-encoder format picked in the forecast's encoder rows. Returns whether the
/// setting changed (the caller raises `settings_changed`).
///
/// The row ids are the backend's echo of the candidates the params sent (`FormatChoice::wire`); an
/// id outside that vocabulary is a contract drift: it is logged and never stored, so the settings
/// file only ever holds a known format.
pub(super) fn ref_edit_apply_encoder_pick(desc: &EngineDescriptor, settings: &mut RefEditSettings, picked: &str) -> bool {
    let Some(format) = desc.encoder_choice(picked) else {
        ms_log::runtime_log::log_warn(format!("[cleaning] {} forecast offered an unknown text-encoder format `{picked}`; the selection is kept", desc.log_label));
        return false;
    };
    if settings.text_encoder_format == format.wire {
        return false;
    }
    settings.text_encoder_format = format.wire.to_string();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picked encoder row is stored as its wire id and reports a change once; re-picking the
    /// stored format changes nothing, and an id outside the vocabulary is never stored.
    #[test]
    fn a_picked_encoder_row_is_stored_only_when_known_and_new() {
        let mut settings = RefEditSettings::default();
        assert_eq!(settings.encoder_format(&FLUX3), flux3_encoder(Flux3EncoderFormat::Bf16));
        assert!(ref_edit_apply_encoder_pick(&FLUX3, &mut settings, Flux3EncoderFormat::Q80.wire()));
        assert_eq!(settings.encoder_format(&FLUX3), flux3_encoder(Flux3EncoderFormat::Q80));
        assert_eq!(settings.text_encoder_format, "q8_0");
        assert!(!ref_edit_apply_encoder_pick(&FLUX3, &mut settings, "q8_0"), "the stored format again is no change");
        assert!(!ref_edit_apply_encoder_pick(&FLUX3, &mut settings, "q2_k"), "an unknown id is refused");
        assert_eq!(settings.text_encoder_format, "q8_0", "and never stored");
        // A legacy, unknown stored value is replaced by any known pick (bf16 included).
        settings.text_encoder_format = "legacy".to_string();
        assert!(ref_edit_apply_encoder_pick(&FLUX3, &mut settings, "bf16"));
        assert_eq!(settings.text_encoder_format, "bf16");
    }

    /// Every key this panel and its decisions spell (and the shared «Постобработка» section's)
    /// exists in BOTH reference catalogs (en and ru; es / fr / pt fall back to en) with the
    /// placeholders the code fills, and the two texts of a placeholder key agree on them. A `t!` call cannot check this: a unit test
    /// runs with no catalog loaded. The retired download keys and the old ids of the neutral keys
    /// are absent everywhere, and no neutral text speaks of FLUX: every engine of this host reads them.
    #[test]
    fn the_reference_catalogs_carry_every_flux3_key() {
        let neutral: Vec<(&str, &[&str])> = REF_EDIT_PLAIN_KEYS.iter().map(|key| (*key, &[][..])).chain(REF_EDIT_PLACEHOLDER_KEYS.iter().copied()).collect();
        let stages = || REF_EDIT_STAGES.iter().map(|stage| format!("stage_{stage}"));
        let mut keys: Vec<(String, &[&str])> = neutral.iter().map(|(key, placeholders)| (format!("cleaning.tools.reference_edit.{key}"), *placeholders)).collect();
        keys.extend(stages().map(|stage| (format!("cleaning.tools.reference_edit.{stage}"), &[][..])));
        let neutral_count = keys.len();
        keys.extend(FLUX3_PLAIN_KEYS.iter().map(|key| (format!("cleaning.tools.flux3_klein.{key}"), &[][..])));
        keys.extend(FLUX3_PLACEHOLDER_KEYS.iter().map(|(key, placeholders)| (format!("cleaning.tools.flux3_klein.{key}"), *placeholders)));
        keys.extend(POSTPROCESS_KEYS.iter().map(|key| ((*key).to_string(), &[][..])));
        for (tag, source) in ms_i18n::embedded_locales().iter().filter(|(tag, _)| matches!(*tag, "en" | "ru")) {
            let catalog: Value = serde_json::from_str(source).unwrap_or_else(|error| panic!("locale `{tag}` is not valid JSON: {error}"));
            for (index, (key, placeholders)) in keys.iter().enumerate() {
                let text = catalog.get(key).and_then(Value::as_str).unwrap_or_else(|| panic!("locale `{tag}` lacks `{key}`"));
                assert!(!text.trim().is_empty(), "locale `{tag}`: `{key}` is empty");
                for placeholder in *placeholders {
                    assert!(text.contains(placeholder), "locale `{tag}`: `{key}` must carry `{placeholder}`");
                }
                assert!(index >= neutral_count || !text.to_lowercase().contains("flux"), "locale `{tag}`: the neutral `{key}` speaks of FLUX");
            }
        }
        // The retired backend download's keys and the neutral keys' old ids are gone from EVERY
        // shipped catalog.
        let gone = REF_EDIT_RETIRED_KEYS.iter().map(ToString::to_string).chain(neutral.iter().map(|(key, _)| (*key).to_string())).chain(stages());
        let gone: Vec<String> = gone.map(|key| format!("cleaning.tools.flux3_klein.{key}")).collect();
        for (tag, source) in ms_i18n::embedded_locales() {
            let catalog: Value = serde_json::from_str(source).unwrap_or_else(|error| panic!("locale `{tag}` is not valid JSON: {error}"));
            for key in &gone {
                assert!(catalog.get(key).is_none(), "locale `{tag}` still carries the retired `{key}`");
            }
        }
    }
}
