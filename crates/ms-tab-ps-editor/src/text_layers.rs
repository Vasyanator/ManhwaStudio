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
The Transform tool's text drag (`selection_ops.rs`) routes the new placement through the doc and
the doc's inline text flush (`flush_text_page`); an overlay with its OWN mesh is not dragged here.

Notes:
An overlay's GPU handle is stored together with the `TextureOptions` it was uploaded with, so the
tab-wide «Сглаживание» toggle can re-upload it and the recorded mode can never drift from the
handle that survives a re-projection (`take_texture`, then the struct literal in `sync_view_from_doc`).
The pixel / geometry / texture fields are `pub(crate)` only so that projection can build the
runtime with a struct literal; every other edit goes through the methods (e.g. the scale clamp).
*/

use super::layers::LayerTransform;
use super::viewport::ViewTransform;
use ms_models::layer_model::geometry::mesh_bounds;
use ms_models::layer_model::manifest::DeformRec;
use eframe::egui::{self, Color32, ColorImage, Pos2, Vec2};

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
    /// Lazily uploaded overlay texture together with the `TextureOptions` it was uploaded with.
    ///
    /// The options are stored NEXT TO the handle rather than in a separate field because the handle
    /// is carried across re-projections by uid (`take_texture`): a mode recorded separately would
    /// desynchronise from the handle it describes. In egui 0.35 filtering is a property of the
    /// `TextureId`, so following the «Сглаживание» checkbox means re-uploading, not re-binding.
    pub(crate) texture: Option<(egui::TextureHandle, egui::TextureOptions)>,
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

    /// Takes the GPU texture handle and its sampling mode out (used to carry them across a
    /// re-projection by uid). The pair travels together so the recorded mode always describes the
    /// handle it is stored with.
    pub fn take_texture(&mut self) -> Option<(egui::TextureHandle, egui::TextureOptions)> {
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
        let local_center = size * 0.5;
        let (sin, cos) = self.transform.rotation.sin_cos();
        let place = |lx: f32, ly: f32| {
            let v = (Vec2::new(lx, ly) - local_center) * self.transform.scale;
            let rotated = Vec2::new(v.x * cos - v.y * sin, v.x * sin + v.y * cos);
            (self.transform.center + rotated).to_pos2()
        };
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

    /// Draws the overlay through the viewport, lazily uploading its texture. When a deform grid is
    /// present (perspective/bend from the typing tab), it renders the textured `cols`×`rows` mesh;
    /// otherwise a simple affine quad. `opacity` (0..=1, from the unified group fold) modulates the
    /// whole overlay via the mesh vertex tint.
    ///
    /// `options` is the tab-wide sampling mode («Сглаживание»): text overlays follow the same
    /// checkbox as the layer tiles so a magnified page reads consistently. A change re-uploads this
    /// overlay's single texture — filtering belongs to the `TextureId` in egui 0.35, and an overlay
    /// is small enough that the re-upload is unnoticeable (unlike a page-sized layer, which is why
    /// `TiledTexture` spreads its own re-upload over a budget).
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
        let tint = Color32::from_white_alpha((opacity.clamp(0.0, 1.0) * 255.0).round() as u8);
        let texture_id = match &mut self.texture {
            Some((handle, current)) => {
                if *current != options {
                    handle.set(self.image.clone(), options);
                    *current = options;
                }
                handle.id()
            }
            slot @ None => {
                let handle =
                    ctx.load_texture(format!("ps_text_{}", self.uid), self.image.clone(), options);
                let id = handle.id();
                *slot = Some((handle, options));
                id
            }
        };

        let mut mesh = egui::Mesh::with_texture(texture_id);
        if let Some(grid) = &self.deform {
            // Deform grid: control points are absolute page pixels; map each to screen and stitch
            // the cols×rows grid into triangles with bilinear UVs.
            let (cols, rows) = (grid.cols, grid.rows);
            for row in 0..rows {
                let t = row as f32 / (rows - 1) as f32;
                for col in 0..cols {
                    let s = col as f32 / (cols - 1) as f32;
                    let p = grid.points_px[row * cols + col];
                    mesh.vertices.push(egui::epaint::Vertex {
                        pos: view.world_to_screen(Pos2::new(p[0], p[1])),
                        uv: Pos2::new(s, t),
                        color: tint,
                    });
                }
            }
            for row in 0..(rows - 1) {
                for col in 0..(cols - 1) {
                    let i0 = (row * cols + col) as u32;
                    let i2 = ((row + 1) * cols + col) as u32;
                    mesh.add_triangle(i0, i0 + 1, i2);
                    mesh.add_triangle(i2, i0 + 1, i2 + 1);
                }
            }
        } else {
            let corners = self.world_corners();
            let uv = [
                Pos2::new(0.0, 0.0),
                Pos2::new(1.0, 0.0),
                Pos2::new(1.0, 1.0),
                Pos2::new(0.0, 1.0),
            ];
            for i in 0..4 {
                mesh.vertices.push(egui::epaint::Vertex {
                    pos: view.world_to_screen(corners[i]),
                    uv: uv[i],
                    color: Color32::WHITE,
                });
            }
            mesh.indices = vec![0, 1, 2, 0, 2, 3];
        }
        painter.add(egui::Shape::mesh(mesh));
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
}
