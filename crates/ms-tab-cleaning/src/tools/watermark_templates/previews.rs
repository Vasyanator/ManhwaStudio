/*
File: crates/ms-tab-cleaning/src/tools/watermark_templates/previews.rs

Purpose:
The GPU side of the template previews: turns the worker's `LibraryRow`s into the panel's
`PanelRow`s, uploading each decoded preview once as a texture NAMED BY CONTENT
(`wm_tpl_preview:{id}:{revision}`; ARCHITECTURE §3: every `StudioApp` shares one
`egui::Context`, so a name must never come from an instance counter).

Key structures:
- `PreviewTextures`: the live handles, keyed by texture name (a `TextureHandle` frees its
  texture on drop, so the tool keeps them for as long as the rows show them).

Notes:
Runs on the GUI thread from `draw_overlay_ui`; the pixels were decoded and downscaled to at most
`store_jobs::PREVIEW_MAX_SIDE_PX` on the worker, so one `load_texture` per preview is provably
within any backend's texture limit.
*/

use std::collections::HashMap;

use eframe::egui;
use ms_watermark::TemplateId;

use super::panel::PanelRow;
use super::store_jobs::LibraryRow;

/// The texture name of a template's preview at one revision.
pub(super) fn preview_texture_name(id: &TemplateId, revision: u64) -> String {
    format!("wm_tpl_preview:{id}:{revision}")
}

/// The preview textures the panel currently shows.
#[derive(Default)]
pub(super) struct PreviewTextures {
    by_name: HashMap<String, egui::TextureHandle>,
}

impl PreviewTextures {
    /// Converts a fresh listing into panel rows. A preview whose template id and revision are
    /// unchanged keeps its texture (no re-upload); new ones are uploaded; textures of rows that
    /// are gone (or changed revision) are released.
    pub(super) fn rebuild(&mut self, ctx: &egui::Context, rows: Vec<LibraryRow>) -> Vec<PanelRow> {
        let mut previous = std::mem::take(&mut self.by_name);
        rows.into_iter()
            .map(|row| match row {
                LibraryRow::Template { summary, preview } => {
                    let name = preview_texture_name(&summary.id, summary.revision);
                    let texture = previous
                        .remove(&name)
                        .or_else(|| preview.map(|image| ctx.load_texture(name.clone(), image, egui::TextureOptions::LINEAR)));
                    if let Some(texture) = &texture {
                        self.by_name.insert(name, texture.clone());
                    }
                    PanelRow::Template { summary, texture }
                }
                LibraryRow::Broken { folder, id, error_text } => PanelRow::Broken { folder, id, error_text },
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_texture_name_is_the_template_content() {
        let id = TemplateId::parse("0123456789abcdef0123456789abcdef").expect("a valid id");
        assert_eq!(preview_texture_name(&id, 7), "wm_tpl_preview:0123456789abcdef0123456789abcdef:7");
    }
}
