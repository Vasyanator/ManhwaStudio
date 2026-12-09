/*
File: crates/ms-tab-ps-editor/src/text_layers.rs

Purpose:
Read-only display of the typing tab's text/image overlays inside the PS editor, as "text layers".
The overlays are Text nodes of the shared `LayerDoc`; this module holds their PS-side runtime
(`PsTextLayer`: projected image + geometry, the doc-owned pin / text-group metadata, and the GPU
texture) and renders each overlay at its page-space placement through the PS viewport. It reads no
disk: runtimes are built from the doc by `doc_sync.rs` (`materialize_text_runtime_from_doc`,
`sync_view_from_doc`).

Why separate from `LayerStack`:
These layers are owned by the typing tab; here they are display-only. Keeping them out of
`LayerStack` means the raster invariants and tools (paint/cut/merge/reorder/stash) are untouched.
Model edits from the PS side route through the shared doc (`doc_sync.rs`, `history.rs`), never through this module.

Rendering mirrors the typing tab: an overlay with a mesh draws its textured `cols`×`rows` mesh
(absolute page-pixel control points mapped through the viewport), otherwise a plain affine quad.
The overlay is a grid of GPU tiles (`layer_render::LayerTiles` over `ms_widgets::tiled_image`),
never one texture: an imported image overlay can exceed the GPU's maximum texture side. A deformed
overlay is split per tile with the control-line rule (`DeformSubdivision::ControlLines`), so a
one-tile overlay draws exactly its control-point mesh.
The Transform tool's text drag (`selection_ops.rs`) routes the new placement through the doc and
the doc's inline text flush (`flush_text_page`); an overlay with its OWN mesh is not dragged here.

Notes:
An overlay's tile set owns the `TextureOptions` its tiles were uploaded with, so the tab-wide
«Сглаживание» toggle re-uploads them in place and the recorded mode can never drift from the
textures that survive a re-projection (`take_texture`, then the struct literal in `sync_view_from_doc`).
The pixel / geometry / texture fields are `pub(crate)` only so that projection can build the
runtime with a struct literal; every other edit goes through the methods (e.g. the scale clamp).
*/

use super::layer_render::LayerTiles;
use super::layers::LayerTransform;
use super::viewport::ViewTransform;
use ms_models::layer_model::geometry::mesh_bounds;
use ms_models::layer_model::manifest::DeformRec;
use eframe::egui::{self, Color32, ColorImage, Pos2, Vec2};
use ms_widgets::tiled_image::UploadBudget;

/// A typing-tab overlay shown read-only in the PS editor.
///
/// Built from the doc with a struct literal by `sync_view_from_doc` (pin / text-group metadata
/// preserved from the prior runtime, `texture` carried across when the node's pixels are
/// unchanged), or skeletal by [`PsTextLayer::meta_from_node`].
pub struct PsTextLayer {
    pub uid: String,
    pub name: String,
    pub visible: bool,
    /// Text group (Группа текста N) this overlay belongs to (typing tab's axis).
    pub layer_idx: u32,
    /// Unified PS-tree group membership (the `GroupRec.uid` it belongs to), independent of
    /// `layer_idx`. `None` when the overlay is not in any PS group.
    pub group_uid: Option<String>,
    /// Pinned overlays render as their own band at an explicit Z (not auto page-Y ordered).
    pub pinned: bool,
    /// The pin was set implicitly by PS grouping (vs. an explicit user pin).
    pub pinned_by_group: bool,
    /// Raw text string of the overlay (from the node's `render_data.text_params.text`), used to build
    /// a row preview label in the PS layers panel. Empty when the node carries no text.
    pub text_content: String,
    /// Projected overlay pixels. Read via `image()`; written only by the doc projection.
    pub(crate) image: ColorImage,
    /// Page-space placement. Read and edited via the accessor / move / rotate / scale methods.
    pub(crate) transform: LayerTransform,
    /// Perspective/bend deformation grid in page pixels (`cols`×`rows` control points), when the
    /// overlay was deformed in the typing tab. Absolute page positions — when present they drive
    /// rendering instead of the affine `transform`. Canonical `DeformRec` (shared with the layer
    /// model and the typing tab).
    pub(crate) deform: Option<DeformRec>,
    /// Lazily uploaded overlay tiles (`ms_widgets::tiled_image` through `LayerTiles`), which own
    /// the `TextureOptions` they were uploaded with.
    ///
    /// The options live INSIDE the tile set rather than in a separate field because the tiles are
    /// carried across re-projections by uid (`take_texture`): a mode recorded separately would
    /// desynchronise from the textures it describes. In egui 0.36 filtering is a property of the
    /// `TextureId`, so following the «Сглаживание» checkbox means re-uploading, not re-binding.
    pub(crate) texture: Option<LayerTiles>,
}

impl PsTextLayer {
    /// Builds a skeletal `PsTextLayer` carrying only the PS-owned metadata of a doc Text node (pin /
    /// pinned_by_group / text-group `layer_idx` / unified `group_uid`). The image and geometry are
    /// placeholders, filled by the subsequent `sync_view_from_doc` projection from the doc (the source
    /// of truth). Used by `materialize_text_runtime_from_doc`; no disk is read.
    /// `text_content` starts empty (render_data is not available on this skeletal path); the projection
    /// fills it from the doc node.
    pub fn meta_from_node(
        uid: String,
        name: String,
        layer_idx: u32,
        group_uid: Option<String>,
        pinned: bool,
        pinned_by_group: bool,
    ) -> Self {
        Self {
            uid,
            name,
            visible: true,
            layer_idx,
            group_uid,
            pinned,
            pinned_by_group,
            text_content: String::new(),
            image: ColorImage::filled([1, 1], Color32::TRANSPARENT),
            transform: LayerTransform {
                center: Vec2::ZERO,
                rotation: 0.0,
                scale: 1.0,
            },
            deform: None,
            texture: None,
        }
    }

    /// The overlay's stable uid (durable identity across reloads/projections).
    pub fn uid(&self) -> &str {
        &self.uid
    }

    /// Takes the GPU tiles out (used to carry them across a re-projection by uid). The tiles carry
    /// the sampling mode they were uploaded with, so the mode always describes the textures.
    pub fn take_texture(&mut self) -> Option<LayerTiles> {
        self.texture.take()
    }

    /// Center of the overlay in page (world) pixels.
    pub fn center(&self) -> Vec2 {
        self.transform.center
    }

    /// Translates the overlay by `delta` page pixels (used for drag-to-move in the PS editor).
    pub fn translate(&mut self, delta: Vec2) {
        self.transform.center += delta;
    }

    /// True when the overlay carries a deform grid (perspective/bend). Such overlays are positioned
    /// by absolute mesh points, so PS affine drag/rotate/scale doesn't apply — edit them in typing.
    pub fn has_deform(&self) -> bool {
        self.deform.is_some()
    }

    /// Rotation in radians.
    pub fn rotation(&self) -> f32 {
        self.transform.rotation
    }

    /// Uniform scale factor.
    pub fn scale(&self) -> f32 {
        self.transform.scale
    }

    /// Rotates the overlay about its center by `delta` radians.
    pub fn rotate_by(&mut self, delta: f32) {
        self.transform.rotation += delta;
    }

    /// Multiplies the overlay's scale by `factor` (clamped to a small minimum).
    pub fn scale_by(&mut self, factor: f32) {
        self.transform.scale = (self.transform.scale * factor).max(0.02);
    }

    /// The overlay's placement, for rasterizing it into an owned raster layer.
    pub fn transform(&self) -> LayerTransform {
        self.transform
    }

    /// The overlay's rendered pixels, for rasterizing.
    pub fn image(&self) -> &ColorImage {
        &self.image
    }

    /// True when page-space point `world` falls inside the overlay's (transformed) image rect.
    pub fn contains_world(&self, world: Vec2) -> bool {
        let size = Vec2::new(self.image.size[0] as f32, self.image.size[1] as f32);
        let local_center = size * 0.5;
        let scale = if self.transform.scale.abs() < f32::EPSILON {
            f32::EPSILON
        } else {
            self.transform.scale
        };
        let (sin, cos) = (-self.transform.rotation).sin_cos();
        let d = world - self.transform.center;
        let unrotated = Vec2::new(d.x * cos - d.y * sin, d.x * sin + d.y * cos) / scale;
        let local = local_center + unrotated;
        local.x >= 0.0 && local.y >= 0.0 && local.x < size.x && local.y < size.y
    }

    /// The image's four corners in page (world) pixels, through the layer transform.
    fn world_corners(&self) -> [Pos2; 4] {
        let size = Vec2::new(self.image.size[0] as f32, self.image.size[1] as f32);
        let place = overlay_placer(&self.transform, self.image.size);
        [
            place(0.0, 0.0),
            place(size.x, 0.0),
            place(size.x, size.y),
            place(0.0, size.y),
        ]
    }

    /// The overlay's page-space outline, used to build a canvas selection ("выделить слой полностью")
    /// for a text layer. For a deformed overlay (perspective/bend) it returns the axis-aligned bbox over
    /// the deform control points as a 4-point rectangle; otherwise the (possibly rotated/scaled) affine
    /// image quad. Empty deform points fall back to the affine quad. The AABB (not the mesh outline)
    /// is this tab's deliberate hit-outline choice; the bounds themselves come from the shared
    /// geometry owner (`layer_model::geometry::mesh_bounds`).
    pub fn footprint_polygon(&self) -> Vec<(f32, f32)> {
        if let Some(([min_x, min_y], [max_x, max_y])) = self.deform.as_ref().and_then(mesh_bounds) {
            return vec![
                (min_x, min_y),
                (max_x, min_y),
                (max_x, max_y),
                (min_x, max_y),
            ];
        }
        self.world_corners().iter().map(|p| (p.x, p.y)).collect()
    }

    /// Draws the overlay through the viewport, uploading its tiles on first use. When a valid deform
    /// grid is present (perspective/bend from the typing tab), it renders the textured `cols`×`rows`
    /// control-point mesh, tinted by `opacity` (0..=1, from the unified group fold); otherwise —
    /// also for a degenerate grid — the affine quad, whose vertices are WHITE (that path has never
    /// applied the opacity).
    ///
    /// The overlay is a grid of GPU tiles (`LayerTiles`, at most 1024 px a side), never one texture:
    /// an imported picture can be far taller than the GPU's maximum texture side. Pending tiles
    /// upload whole in this call (no budget: an overlay appears complete), cropped from `image`
    /// only when they need it, so a steady frame copies no pixels. A grid that cannot be built is
    /// logged once by the tiled-image owner (through `LayerTiles::upload_budgeted`) and nothing is
    /// drawn.
    ///
    /// `options` is the tab-wide sampling mode («Сглаживание»): text overlays follow the same
    /// checkbox as the layer tiles so a magnified page reads consistently. A change re-uploads this
    /// overlay's tiles in place — filtering belongs to the `TextureId` in egui 0.36.
    pub fn draw(
        &mut self,
        ctx: &egui::Context,
        painter: &egui::Painter,
        view: &ViewTransform,
        opacity: f32,
        options: egui::TextureOptions,
    ) {
        if !self.visible {
            return;
        }
        let Self { uid, image, transform, deform, texture, .. } = self;
        let tiles = texture.get_or_insert_with(|| LayerTiles::new(format!("ps_text_{uid}")));
        tiles.set_options(options);
        tiles.upload_budgeted(ctx, image, &mut UploadBudget::unlimited());
        if let Some(grid) = deform.as_ref() {
            // Clamped to [0, 1] and scaled to [0, 255] before the cast, so the conversion is exact.
            let tint = Color32::from_white_alpha((opacity.clamp(0.0, 1.0) * 255.0).round() as u8);
            if tiles.paint_control_mesh(painter, view, grid, tint) {
                return;
            }
        }
        let place = overlay_placer(transform, image.size);
        tiles.paint_mapped(painter, |px| view.world_to_screen(place(px.x, px.y)), Color32::WHITE);
    }
}

/// The map from overlay image px `(lx, ly)` to page (world) px through `transform`, for an image of
/// `size` (`[width, height]`): scale and rotate about the image centre, then translate to
/// `transform.center`. The one formula of the overlay's affine placement (outline and draw).
fn overlay_placer(transform: &LayerTransform, size: [usize; 2]) -> impl Fn(f32, f32) -> Pos2 + '_ {
    // Image sides are far below f32's 2^24 integer-exact range, so `usize as f32` is lossless.
    let local_center = Vec2::new(size[0] as f32, size[1] as f32) * 0.5;
    let (sin, cos) = transform.rotation.sin_cos();
    move |lx: f32, ly: f32| {
        let v = (Vec2::new(lx, ly) - local_center) * transform.scale;
        let rotated = Vec2::new(v.x * cos - v.y * sin, v.x * sin + v.y * cos);
        (transform.center + rotated).to_pos2()
    }
}

// NOTE: PS no longer reads or writes `text_info.json`, and reads no `layers.json` text metadata either.
// Text layers are projected from the shared `LayerDoc` (`sync_view_from_doc`), with the PS-owned
// pin/group metadata taken from the doc node (`materialize_text_runtime_from_doc` in `doc_sync.rs`). The
// former `text_info.json` readers/writers (`read_text_info_array` / `load_png` / `persist_overlay_transform` / `delete_overlay`) were removed
// across Phases A4–A5 and D. The doc's `decode_page_payload` is the only reader of the legacy file, and
// only for un-migrated chapters.


#[cfg(test)]
mod tests {
    use super::*;

    fn layer_with(deform: Option<DeformRec>) -> PsTextLayer {
        let mut layer = PsTextLayer::meta_from_node("u".into(), "n".into(), 0, None, false, false);
        layer.image = ColorImage::filled([40, 20], Color32::WHITE);
        layer.transform = LayerTransform { center: Vec2::new(100.0, 50.0), rotation: 0.0, scale: 1.0 };
        layer.deform = deform;
        layer
    }

    /// A deformed overlay's outline is the axis-aligned box over its control points (a PS hit-test
    /// choice, not the mesh outline).
    #[test]
    fn deformed_footprint_is_the_control_point_aabb() {
        let deform = DeformRec {
            cols: 2,
            rows: 2,
            points_px: vec![[10.5, 20.25], [300.75, 15.0], [5.0, 400.5], [310.0, 390.0]],
        };
        assert_eq!(
            layer_with(Some(deform)).footprint_polygon(),
            vec![(5.0, 15.0), (310.0, 15.0), (310.0, 400.5), (5.0, 400.5)]
        );
    }

    /// No deform, or an empty one, falls back to the affine image quad (clockwise from top-left).
    #[test]
    fn affine_footprint_is_the_image_quad() {
        let want = vec![(80.0, 40.0), (120.0, 40.0), (120.0, 60.0), (80.0, 60.0)];
        assert_eq!(layer_with(None).footprint_polygon(), want);
        let empty = DeformRec { cols: 2, rows: 2, points_px: Vec::new() };
        assert_eq!(layer_with(Some(empty)).footprint_polygon(), want);
    }

    // ---- Characterization of the overlay draw (one-tile shapes, sampling switch) ----

    use egui::epaint::Vertex;
    use egui::{Mesh, Rect};

    fn char_view() -> ViewTransform {
        ViewTransform { viewport_rect: Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 400.0)), zoom: 1.5, center_world: Vec2::new(30.0, -12.0) }
    }

    /// Draws `layer` in one headless frame; returns the emitted meshes and the texture deltas
    /// (texture id, options, whole-texture?) queued during that frame.
    fn draw_frame(ctx: &egui::Context, layer: &mut PsTextLayer, opacity: f32, options: egui::TextureOptions) -> (Vec<Mesh>, Vec<(egui::TextureId, egui::TextureOptions, bool)>) {
        let view = char_view();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            layer.draw(ui.ctx(), ui.painter(), &view, opacity, options);
        });
        let meshes = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Mesh(mesh) => Some((**mesh).clone()),
                _ => None,
            })
            .collect();
        let deltas = output
            .textures_delta
            .set
            .iter()
            .flat_map(|(id, list)| list.iter().map(move |delta| (*id, delta.options, delta.pos.is_none())))
            .collect();
        output.drop_without_applying_deltas();
        (meshes, deltas)
    }

    fn char_overlay(deform: Option<DeformRec>) -> PsTextLayer {
        let mut layer = PsTextLayer::meta_from_node("char".into(), "n".into(), 0, None, false, false);
        layer.image = ColorImage::filled([40, 20], Color32::WHITE);
        layer.transform = LayerTransform { center: Vec2::new(100.25, 50.5), rotation: 0.4, scale: 1.3 };
        layer.deform = deform;
        layer
    }

    /// One-tile affine overlay: the legacy quad (corners through the overlay transform, uv
    /// `(0,0)(1,0)(1,1)(0,1)`, triangles `(0,1,2)(0,2,3)`, colour WHITE — the affine path has never
    /// applied the opacity tint).
    #[test]
    fn a_one_tile_affine_overlay_draws_the_legacy_quad() {
        let ctx = egui::Context::default();
        let mut layer = char_overlay(None);
        let (meshes, _) = draw_frame(&ctx, &mut layer, 0.5, egui::TextureOptions::LINEAR);
        let view = char_view();
        let (sin, cos) = 0.4_f32.sin_cos();
        let place = |lx: f32, ly: f32| {
            let v = (Vec2::new(lx, ly) - Vec2::new(20.0, 10.0)) * 1.3;
            view.world_to_screen((Vec2::new(100.25, 50.5) + Vec2::new(v.x * cos - v.y * sin, v.x * sin + v.y * cos)).to_pos2())
        };
        let corners = [place(0.0, 0.0), place(40.0, 0.0), place(40.0, 20.0), place(0.0, 20.0)];
        let uvs = [Pos2::new(0.0, 0.0), Pos2::new(1.0, 0.0), Pos2::new(1.0, 1.0), Pos2::new(0.0, 1.0)];
        let expected: Vec<Vertex> = corners.into_iter().zip(uvs).map(|(pos, uv)| Vertex { pos, uv, color: Color32::WHITE }).collect();
        assert_eq!(meshes.len(), 1);
        assert_eq!(meshes[0].vertices, expected);
        assert_eq!(meshes[0].indices, vec![0, 1, 2, 0, 2, 3]);
    }

    /// One-tile deformed overlay: the legacy control-point mesh (vertex k = control point k mapped
    /// through the view, uv `(col / (cols - 1), row / (rows - 1))`, the opacity tint).
    #[test]
    fn a_one_tile_deformed_overlay_draws_the_legacy_control_mesh() {
        let ctx = egui::Context::default();
        let deform = DeformRec {
            cols: 3,
            rows: 2,
            points_px: vec![[10.5, 20.25], [40.0, 18.0], [80.75, 15.0], [5.0, 60.5], [41.0, 66.0], [90.0, 70.0]],
        };
        let mut layer = char_overlay(Some(deform.clone()));
        let (meshes, _) = draw_frame(&ctx, &mut layer, 0.6, egui::TextureOptions::LINEAR);
        let view = char_view();
        let tint = Color32::from_white_alpha((0.6_f32 * 255.0).round() as u8);
        let mut expected = Vec::new();
        for row in 0..2 {
            for col in 0..3 {
                let p = deform.points_px[row * 3 + col];
                let uv = Pos2::new(col as f32 / 2.0, row as f32 / 1.0);
                expected.push(Vertex { pos: view.world_to_screen(Pos2::new(p[0], p[1])), uv, color: tint });
            }
        }
        assert_eq!(meshes.len(), 1);
        assert_eq!(meshes[0].vertices, expected);
        assert_eq!(meshes[0].indices, vec![0, 1, 3, 3, 1, 4, 1, 2, 4, 4, 2, 5]);
    }

    /// The first draw uploads the overlay; an unchanged mode uploads nothing; a sampling switch
    /// re-uploads the SAME texture in place with the new options.
    #[test]
    fn a_sampling_switch_re_uploads_the_overlay_in_place() {
        let ctx = egui::Context::default();
        let mut layer = char_overlay(None);
        let (meshes, deltas) = draw_frame(&ctx, &mut layer, 1.0, egui::TextureOptions::LINEAR);
        let id = meshes[0].texture_id;
        assert_eq!(deltas.iter().filter(|(d, ..)| *d == id).copied().collect::<Vec<_>>(), vec![(id, egui::TextureOptions::LINEAR, true)]);
        let (meshes, deltas) = draw_frame(&ctx, &mut layer, 1.0, egui::TextureOptions::LINEAR);
        assert_eq!(meshes[0].texture_id, id);
        assert!(deltas.iter().all(|(d, ..)| *d != id), "an unchanged mode uploads nothing");
        let (meshes, deltas) = draw_frame(&ctx, &mut layer, 1.0, egui::TextureOptions::NEAREST);
        assert_eq!(meshes[0].texture_id, id, "re-uploaded in place");
        assert_eq!(deltas.iter().filter(|(d, ..)| *d == id).copied().collect::<Vec<_>>(), vec![(id, egui::TextureOptions::NEAREST, true)]);
    }

    /// Sides of every full-texture upload queued in this frame for a texture the meshes use.
    fn uploaded_sides(ctx: &egui::Context, layer: &mut PsTextLayer) -> (usize, Vec<[usize; 2]>) {
        let view = char_view();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            layer.draw(ui.ctx(), ui.painter(), &view, 1.0, egui::TextureOptions::LINEAR);
        });
        let ids: Vec<egui::TextureId> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Mesh(mesh) => Some(mesh.texture_id),
                _ => None,
            })
            .collect();
        let sides = output
            .textures_delta
            .set
            .iter()
            .filter(|(id, _)| ids.contains(id))
            .flat_map(|(_, list)| list.iter().map(|delta| delta.image.size()))
            .collect();
        output.drop_without_applying_deltas();
        (ids.len(), sides)
    }

    /// A tall imported image overlay (800x17000, far above the 2048 guaranteed texture side) is
    /// drawn as tiles of at most 1024 px a side, affine or deformed — never as one texture.
    #[test]
    fn a_tall_overlay_is_tiled_with_no_tile_above_1024() {
        let ctx = egui::Context::default();
        let mut layer = char_overlay(None);
        layer.image = ColorImage::filled([800, 17000], Color32::WHITE);
        let (meshes, sides) = uploaded_sides(&ctx, &mut layer);
        assert_eq!(meshes, 17, "ceil(17000 / 1024) tiles of one column");
        assert_eq!(sides.len(), 17);
        assert!(sides.iter().all(|side| side[0] <= 1024 && side[1] <= 1024), "{sides:?}");

        let mut deformed = char_overlay(Some(DeformRec {
            cols: 2,
            rows: 3,
            points_px: vec![[0.0, 0.0], [800.0, 10.0], [5.0, 8500.0], [805.0, 8490.0], [0.0, 17000.0], [800.0, 17010.0]],
        }));
        deformed.image = ColorImage::filled([800, 17000], Color32::WHITE);
        let (meshes, sides) = uploaded_sides(&ctx, &mut deformed);
        assert_eq!(meshes, 17);
        assert!(sides.iter().all(|side| side[0] <= 1024 && side[1] <= 1024), "{sides:?}");
    }

    /// A degenerate deform (point count other than `cols * rows`) draws the affine quad instead of
    /// indexing out of range.
    #[test]
    fn a_degenerate_overlay_mesh_falls_back_to_the_affine_quad() {
        let ctx = egui::Context::default();
        let mut affine = char_overlay(None);
        let (expected, _) = draw_frame(&ctx, &mut affine, 0.5, egui::TextureOptions::LINEAR);
        let mut broken = char_overlay(Some(DeformRec { cols: 3, rows: 2, points_px: vec![[1.0, 2.0]] }));
        let (meshes, _) = draw_frame(&ctx, &mut broken, 0.5, egui::TextureOptions::LINEAR);
        assert_eq!(meshes.len(), 1);
        assert_eq!(meshes[0].vertices, expected[0].vertices);
        assert_eq!(meshes[0].indices, expected[0].indices);
    }
}
