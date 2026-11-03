/*
File: cleaning/tools/ai_editor/engines/reference_edit/ui/advanced.rs

Purpose:
«Для экспертов» of the panel: the switches set once per machine or per page, each drawn only
when the descriptor's `ExpertCaps` names it (no switch at all: no section) —
«Автоэнкодер в bfloat16», the fp8 matmul path (fp8r only) and «Ограничить референсы». On
Stable-Diffusion.cpp only «Ограничить референсы» is drawn (the engine downscales the references
itself there); the two PyTorch switches are hidden, their stored values kept. Which images the
text encoder sees is not here: the «через энкодер» switches sit under the prompt (`mod.rs`,
`draw_encoder_images`). The composite's feather and colour match are not here:
they are the shared «Постобработка» section (`../../shared/postprocess_section.rs`) drawn last
in the body by `mod.rs`.

Key functions:
- `draw_advanced_section()`

Notes:
Folded by default. Every control writes the persisted settings and raises `changed`; nothing
here decides anything (the wire values are `RefEditSettings::to_params`). Project widgets
only (`WheelComboBox`).
*/

use super::*;

/// Draws «Для экспертов». `changed` is raised when a persisted value moved.
pub(super) fn draw_advanced_section(ui: &mut egui::Ui, desc: &EngineDescriptor, settings: &mut RefEditSettings, changed: &mut bool) {
    if !desc.expert.any() {
        return;
    }
    RegionEditToolBase::draw_region_editor_collapsible_section(ui, desc.salt("advanced"), t!("cleaning.tools.reference_edit.advanced_heading"), false, |ui| {
        if settings.runtime(desc) == ImageEditRuntime::PyTorch {
            draw_pytorch_switches(ui, desc, settings, changed);
        }
        if desc.expert.reference_cap {
            draw_reference_cap(ui, desc, settings, changed);
        }
    });
}

/// The PyTorch-only switches: the AE dtype and the fp8 path.
fn draw_pytorch_switches(ui: &mut egui::Ui, desc: &EngineDescriptor, settings: &mut RefEditSettings, changed: &mut bool) {
    if desc.expert.ae_dtype {
        *changed |= ui
            .checkbox(&mut settings.ae_bf16, t!("cleaning.tools.flux3_klein.ae_bf16_label"))
            .on_hover_text(t!("cleaning.tools.flux3_klein.ae_bf16_hint"))
            .changed();
    }
    // The fp8 path exists only for the fp8r weights; for the others it is not drawn at all
    // (and `to_params` sends `auto`), while the stored choice waits for fp8r to come back.
    if desc.expert.fp8_compute && settings.dit_format(desc).wire == REF_EDIT_FP8_FORMAT {
        let mut path = RefEditFp8Compute::from_wire(&settings.fp8_compute);
        ui.horizontal_wrapped(|ui| {
            ui.label(t!("cleaning.tools.flux3_klein.fp8_compute_label")).on_hover_text(t!("cleaning.tools.flux3_klein.fp8_compute_hint"));
            WheelComboBox::from_id_salt(desc.salt("fp8_compute"))
                .selected_text(path.label())
                .show_ui(ui, |ui| {
                    for candidate in RefEditFp8Compute::all() {
                        ui.selectable_value(&mut path, candidate, candidate.label());
                    }
                })
                .response
                .on_hover_text(t!("cleaning.tools.flux3_klein.fp8_compute_hint"));
        });
        if path.wire() != settings.fp8_compute {
            settings.fp8_compute = path.wire().to_string();
            *changed = true;
        }
    }
}

/// «Ограничить референсы»: the area budget of every reference (both runtimes).
fn draw_reference_cap(ui: &mut egui::Ui, desc: &EngineDescriptor, settings: &mut RefEditSettings, changed: &mut bool) {
    let mut cap = if REF_EDIT_REFERENCE_CAP_SIDES.contains(&settings.reference_max_side) { settings.reference_max_side } else { 0 };
    let cap_label = |side: u32| {
        if side == 0 {
            t!("cleaning.tools.flux3_klein.reference_cap_off").to_string()
        } else {
            tf!("cleaning.tools.flux3_klein.reference_cap_side", side = side)
        }
    };
    ui.horizontal_wrapped(|ui| {
        ui.label(t!("cleaning.tools.flux3_klein.reference_cap_label")).on_hover_text(t!("cleaning.tools.flux3_klein.reference_cap_hint"));
        WheelComboBox::from_id_salt(desc.salt("reference_cap"))
            .selected_text(cap_label(cap))
            .show_ui(ui, |ui| {
                for side in REF_EDIT_REFERENCE_CAP_SIDES {
                    ui.selectable_value(&mut cap, side, cap_label(side));
                }
            })
            .response
            .on_hover_text(t!("cleaning.tools.flux3_klein.reference_cap_hint"));
    });
    if cap != settings.reference_max_side {
        settings.reference_max_side = cap;
        *changed = true;
    }
}
