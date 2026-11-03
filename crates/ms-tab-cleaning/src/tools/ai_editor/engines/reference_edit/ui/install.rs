/*
File: cleaning/tools/ai_editor/engines/reference_edit/ui/install.rs

Purpose:
«Установка модели» of the panel: the licence note of a model that has one (always visible, above
the fold), the two weight-format pickers («Формат весов» of
the DiT, «Веса текстового энкодера»; each row names its catalog download size and carries ✓
when `.status` found its file), the source-mode switch («Скачать для меня» / «Своя папка»), the
package folder row of manual mode, the catalog download block of download mode (repository,
licence page, destination, the parts present, the Hugging Face token row while a gated spec of
the bundle is not installed, and ONE pinned bundle download over the shared
`draw_ocr_model_download`), the residency line and «Выгрузить из памяти».

On Stable-Diffusion.cpp: the DiT picker lists only the formats sd.cpp runs
(`EngineDescriptor::dit_offered`) and shows the one a run uses, with one line when the stored
format falls back; the catalog block fetches the sd.cpp bundle (the descriptor's `bundle`, via
`ref_edit_catalog_bundle`); the backend's parts
list, residency and «Выгрузить из памяти» give way to the shared «Выгрузить модель» of the sd.cpp
worker process.

Key functions:
- `RefEditPanelCtx::draw_install_section()`, `draw_licence_note()`, `draw_format_pickers()`,
  `draw_source_mode_switch()`, `RefEditPanelCtx::draw_download_block()`

Notes:
The section starts folded and opens ITSELF once, on the first definite non-ready verdict, unless
the user already moved the fold (FLUX.2 klein's seeding rule); «Установить» on the readiness
line opens it on the frame it is pressed. Presence comes from the last `.status` answer, never a
filesystem probe (this runs on the GUI thread). The pickers are drawn in BOTH modes: in manual
mode a GGUF file is looked up at its catalog path under the chosen folder (plan D14). The token
is never formatted or logged here.
*/

use super::*;

impl RefEditPanelCtx<'_> {
    /// Draws «Установка модели». `open_requested` is «Установить», pressed this frame above.
    pub(super) fn draw_install_section(&mut self, ui: &mut egui::Ui, open_requested: bool) {
        ui.separator();
        // Outside the fold: the section starts folded and stays so on an installed model, and the
        // terms must stay in sight whichever way it is folded and in either source mode.
        if let Some(licence) = &self.desc.licence {
            draw_licence_note(ui, licence);
        }
        let section_id = ui.make_persistent_id(self.desc.salt("install_section"));
        let mut section = egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), section_id, false);
        // A fold that differs from what the previous frame left is the user's own click; it
        // retires the one-shot seeding for good.
        let user_moved = self.install_section_open_prev.is_some_and(|prev| prev != section.is_open());
        if !*self.install_section_seeded {
            match self.install_verdict() {
                None => {}
                Some(true) => *self.install_section_seeded = true,
                Some(false) => {
                    if !user_moved {
                        section.set_open(true);
                    }
                    *self.install_section_seeded = true;
                }
            }
            if user_moved {
                *self.install_section_seeded = true;
            }
        }
        if open_requested {
            section.set_open(true);
        }
        *self.install_section_open_prev = Some(section.is_open());
        section
            .show_header(ui, |ui| {
                ui.label(t!("cleaning.tools.reference_edit.install_heading"));
            })
            .body(|ui| {
                draw_format_pickers(ui, self.desc, self.settings, self.current_status, &mut self.intents.settings_changed);
                draw_source_mode_switch(ui, self.desc, self.settings, &mut self.intents.settings_changed);
                match self.settings.source_mode() {
                    RefEditSourceMode::Manual => self.draw_model_root_row(ui),
                    RefEditSourceMode::Download => self.draw_download_block(ui),
                }
                ui.separator();
                match self.settings.runtime(self.desc) {
                    ImageEditRuntime::PyTorch => self.draw_residency(ui),
                    ImageEditRuntime::SdCpp => {
                        if draw_sdcpp_unload_button(ui, self.sdcpp_status.worker_running) {
                            self.intents.sdcpp_unload = true;
                        }
                    }
                }
            });
    }

    /// The package folder of manual mode: an editable path with a folder picker, and what the
    /// last answer says is inside it.
    fn draw_model_root_row(&mut self, ui: &mut egui::Ui) {
        ui.label(t!("cleaning.tools.reference_edit.model_root_label")).on_hover_text((self.desc.texts.package_hint)());
        ui.horizontal(|ui| {
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.settings.model_root)
                    .id_salt(self.desc.salt("model_root"))
                    .hint_text((self.desc.texts.model_root_placeholder)())
                    .desired_width(ui.available_width() - 32.0),
            );
            self.intents.settings_changed |= edit.on_hover_text((self.desc.texts.package_hint)()).changed();
            // A glyph is not prose; the meaning is on the hover.
            if ui.small_button("📁").on_hover_text(t!("cleaning.tools.reference_edit.browse_folder_tooltip")).clicked() {
                self.intents.picker = Some(RefEditPickerPurpose::ModelRoot);
            }
        });
        self.draw_package_parts(ui);
    }

    /// The three parts the selected formats need, each with its presence from the last answer
    /// about the current root; nothing is claimed without one. PyTorch only: on sd.cpp the files
    /// line of the readiness block is the answer (the backend's `.status` is not asked there).
    fn draw_package_parts(&mut self, ui: &mut egui::Ui) {
        if self.settings.runtime(self.desc) == ImageEditRuntime::SdCpp {
            return;
        }
        let format = self.settings.dit_format(self.desc);
        let encoder = self.settings.encoder_format(self.desc);
        let Some(status) = self.current_status.filter(|_| !matches!(self.readiness, RefEditModelReadiness::NoRoot | RefEditModelReadiness::RootNotAbsolute)) else {
            return;
        };
        for (part, present, reason) in [
            (RefEditPart::Dit(format), status.dit_available(format), status.dit(format).map_or("", |row| row.reason.as_str())),
            (RefEditPart::Autoencoder, status.ae_present, ""),
            (RefEditPart::TextEncoder(encoder), status.encoder_available(encoder), status.encoder_reason(encoder)),
        ] {
            ui.horizontal_wrapped(|ui| {
                let (mark, color) = if present { ("✓", ms_theme::status::SUCCESS) } else { ("✗", ms_theme::status::WARNING) };
                ui.colored_label(color, mark);
                let response = ui.small(part.label(self.desc));
                if !reason.is_empty() {
                    // The backend's own words: the technical half of the verdict.
                    response.on_hover_text(reason.to_string());
                }
            });
        }
    }

    /// The download mode's body: the gated repository and its licence page, where the files go,
    /// the parts present, the token row while a gated spec of the bundle is not installed, and
    /// the catalog download block of the selection's bundle.
    ///
    /// The app fetches the pinned files itself (resumable, access preflight, adoption of an
    /// existing tree by hash, verify); no backend method is involved. The block is skipped for
    /// the one frame in which the pickers have just moved the bundle away from the snapshot, so
    /// its click can only land on the bundle it shows.
    fn draw_download_block(&mut self, ui: &mut egui::Ui) {
        ui.small((self.desc.texts.download_hint)());
        ui.horizontal_wrapped(|ui| {
            ui.small(tf!("cleaning.tools.reference_edit.download_repo_status", repo = self.desc.repo));
            // A model with a licence note has its link at the head of the section; the bundle's own
            // block below links the repositories.
            if self.desc.licence.is_none() {
                ui.hyperlink_to(t!("cleaning.tools.reference_edit.licence_link"), ms_widgets::hf_access_hint::hf_repo_url(self.desc.repo));
            }
        });
        ui.label(t!("cleaning.tools.reference_edit.download_destination_label"));
        // A path is data: selectable so it can be copied, never translated.
        ui.add(egui::Label::new(egui::RichText::new(self.settings.effective_root(self.desc)).small()).selectable(true));
        self.draw_package_parts(ui);
        // The token is needed only to fetch from the gated BFL repository; once its specs of the
        // bundle are installed the row would ask for nothing. The per-repository access lines and
        // their links are the bundle block's own, below.
        if !self.gated_repos.is_empty() {
            let hint_salt = self.desc.salt("hf_access_hint");
            let hint = HfAccessHint::new(&hint_salt, token_save_button_label()).repo((self.desc.texts.title)(), self.desc.repo);
            draw_hf_token_row(
                ui,
                HfTokenView { state: self.hf_token_state, input: &mut *self.hf_token_input, status: self.hf_token_status, busy: self.hf_token_busy },
                &self.desc.salt("hf_token"),
                Some(hint),
                &mut self.intents.hf_token_action,
            );
        }
        let current = bundle_key(&ref_edit_catalog_bundle(self.desc, self.settings));
        if let Some(snapshot) = self.catalog_snapshot.filter(|snapshot| snapshot.bundle_key == current) {
            let clicked = draw_ocr_model_download(ui, snapshot);
            if clicked != ModelDownloadAction::None {
                self.intents.catalog_action = clicked;
            }
        }
    }

    /// Where the model sits in memory right now, and the button that frees it.
    fn draw_residency(&mut self, ui: &mut egui::Ui) {
        if let Some(status) = self.status {
            let place = |value: Option<&String>| value.map_or_else(|| t!("cleaning.tools.reference_edit.residency_none").to_string(), Clone::clone);
            if status.loaded || status.dit_device.is_some() || status.encoder_resident.is_some() {
                ui.small(tf!(
                    "cleaning.tools.reference_edit.residency_status",
                    dit = place(status.dit_device.as_ref()),
                    encoder = place(status.encoder_resident.as_ref())
                ));
            } else {
                ui.small(t!("cleaning.tools.reference_edit.residency_unloaded_status"));
            }
        }
        if gated_button(
            ui,
            self.ai_backend_available && !self.pipeline_busy,
            t!("cleaning.tools.reference_edit.unload_button"),
            (self.desc.texts.unload_hint)(),
            t!("cleaning.tools.reference_edit.unload_disabled_tooltip"),
        ) {
            self.intents.unload = true;
        }
        if let Some(text) = self.unload_status {
            ui.small(text);
        }
    }
}

/// The licence line and its link. A click hands the URL to the default browser; a failure is logged
/// and shown under the line until a later click succeeds (`note_licence_open`).
fn draw_licence_note(ui: &mut egui::Ui, licence: &LicenceNote) {
    let error_id = ui.make_persistent_id("licence_link_error");
    let clicked = ui
        .horizontal_wrapped(|ui| {
            ui.small((licence.line)());
            ui.link(t!("cleaning.tools.reference_edit.licence_text_link")).clicked()
        })
        .inner;
    if clicked {
        note_licence_open(ui.ctx(), error_id, licence.url, ms_platform::shell_open::open_url(licence.url));
    }
    if let Some(message) = ui.ctx().data(|data| data.get_temp::<String>(error_id)) {
        ui.colored_label(ms_theme::status::ERROR, message);
    }
}

/// Records the outcome of opening the licence `url`: a success clears a shown error, a failure is
/// logged with its typed detail and kept in egui temp data under `error_id`.
fn note_licence_open(ctx: &egui::Context, error_id: egui::Id, url: &str, outcome: Result<(), ms_platform::shell_open::ShellOpenError>) {
    match outcome {
        Ok(()) => ctx.data_mut(|data| data.remove::<String>(error_id)),
        Err(err) => {
            ms_log::runtime_log::log_warn(format!("[cleaning] opening the licence page {url} failed: {err:?}"));
            let message = err.user_message();
            ctx.data_mut(|data| data.insert_temp(error_id, message));
        }
    }
}

/// The two weight-format pickers: «Формат весов» (the DiT; the memory widget's format rows
/// change the same setting from the forecast's side) and «Веса текстового энкодера». What the
/// run loads AND what the catalog bundle fetches. Each row is captioned by
/// `ref_edit_dit_format_row` / `ref_edit_encoder_format_row` (name, catalog size, ✓ from `status`, the
/// answer about the CURRENT root) and hovered by its format hint.
///
/// The DiT rows are the selected runtime's (`EngineDescriptor::dit_offered`) and the closed combo
/// shows the format a run USES (`run_dit_format`); on sd.cpp a stored format it cannot run stays
/// stored (it returns with PyTorch) and one line under the picker says which format runs
/// instead (`ref_edit_sdcpp_format_fallback_line`). Picking a row stores it.
///
/// `WheelComboBox` with a fixed `id_salt` each, never `egui::ComboBox` and never an id from the
/// localized caption (`egui-docs/04-widgets.md` §0.2, `05-ids-and-i18n.md` §2).
fn draw_format_pickers(ui: &mut egui::Ui, desc: &EngineDescriptor, settings: &mut RefEditSettings, status: Option<&RefEditStatus>, changed: &mut bool) {
    let used = settings.run_dit_format(desc);
    let mut format = used;
    ui.horizontal_wrapped(|ui| {
        ui.label(t!("cleaning.tools.reference_edit.format_label")).on_hover_text(t!("cleaning.tools.reference_edit.dit_format_picker_hint"));
        WheelComboBox::from_id_salt(desc.salt("format"))
            .selected_text(ref_edit_dit_format_row(desc, format, status))
            .show_ui(ui, |ui| {
                for &candidate in desc.dit_offered(settings.runtime(desc)) {
                    ui.selectable_value(&mut format, candidate, ref_edit_dit_format_row(desc, candidate, status)).on_hover_text((desc.dit_hint)(candidate));
                }
            })
            .response
            .on_hover_text((desc.dit_hint)(format));
    });
    // Only a real pick is stored: showing the fallback must not overwrite the stored format.
    if format != used {
        settings.format = format.wire.to_string();
        *changed = true;
    }
    if let Some(line) = ref_edit_sdcpp_format_fallback_line(desc, settings) {
        ui.small(line);
    }
    let mut encoder = settings.encoder_format(desc);
    ui.horizontal_wrapped(|ui| {
        ui.label(t!("cleaning.tools.reference_edit.text_encoder_format_label")).on_hover_text(t!("cleaning.tools.reference_edit.text_encoder_format_hint"));
        WheelComboBox::from_id_salt(desc.salt("text_encoder_format"))
            .selected_text(ref_edit_encoder_format_row(desc, encoder, status))
            .show_ui(ui, |ui| {
                for &candidate in (desc.encoder_formats)() {
                    ui.selectable_value(&mut encoder, candidate, ref_edit_encoder_format_row(desc, candidate, status)).on_hover_text(ref_edit_encoder_format_hint(desc, candidate));
                }
            })
            .response
            .on_hover_text(ref_edit_encoder_format_hint(desc, encoder));
    });
    if encoder.wire != settings.text_encoder_format {
        settings.text_encoder_format = encoder.wire.to_string();
        *changed = true;
    }
}

/// The source-mode switch: two toggle buttons (FLUX.2 klein's idiom), each under a stable salt
/// — the mode's token — so a language switch cannot change which button egui sees.
fn draw_source_mode_switch(ui: &mut egui::Ui, desc: &EngineDescriptor, settings: &mut RefEditSettings, changed: &mut bool) {
    let active = settings.source_mode();
    let mut picked = None;
    ui.label(t!("cleaning.tools.reference_edit.source_mode_label"));
    ui.horizontal_wrapped(|ui| {
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        for mode in RefEditSourceMode::all() {
            let response = ui.push_id(mode.wire(), |ui| ui.add(egui::Button::new(mode.label()).selected(mode == active))).inner;
            if response.on_hover_text(mode.hint(desc)).clicked() {
                picked = Some(mode);
            }
        }
    });
    if let Some(mode) = picked
        && mode != active
    {
        settings.source_mode = mode.wire().to_string();
        *changed = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A failed open keeps the localized error under the id, a later success clears it.
    #[test]
    fn a_failed_licence_open_is_kept_until_a_later_click_succeeds() {
        let _locale = english();
        let ctx = egui::Context::default();
        let id = egui::Id::new("licence_error");
        let source = std::io::Error::new(std::io::ErrorKind::NotFound, "no handler");
        note_licence_open(&ctx, id, "https://example.com/licence", Err(ms_platform::shell_open::ShellOpenError::Spawn { target: "https://example.com/licence".to_string(), is_dir: false, source }));
        let shown = ctx.data(|data| data.get_temp::<String>(id)).expect("the error is kept");
        assert!(shown.contains("https://example.com/licence"), "{shown}");
        note_licence_open(&ctx, id, "https://example.com/licence", Ok(()));
        assert!(ctx.data(|data| data.get_temp::<String>(id)).is_none());
    }
}
