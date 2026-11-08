/*
File: crates/ms-models/src/layer_model/history/apply.rs

Purpose:
`ReversibleAction` for `LayerEditOp`: how each op drives the layer document to its recorded end
state, builds its inverse, names itself and weighs itself for the history byte budget.

Main responsibilities:
- one apply body per op variant, each validating its target BEFORE changing anything (so a refused
  op leaves the doc untouched) and bumping the page revision exactly once on success;
- leaving an `AppliedStep` on the doc after every successful apply (page, kind, touched uids and the
  page-persistence rule), which the undo / redo driver in `mod.rs` reads;
- the pixel core of `RasterPixels`: apply the delta to the raster's base pixels and mirror the changed
  rects into its display image;
- the transformation-layer steps, delegated to the doc's surface steps (`surface/doc_ops.rs`), with
  their refusals mapped onto `LayerEditError`.

Notes:
Ops reach the doc through its public mutators where one fits (`add_node_at_z`, `remove_node`,
`set_group_meta`, `set_node_geometry`) and through `node_mut` + `mark_page_changed` otherwise, so
every apply is one bump. Dirty epochs follow the same rule as the live mutators.
*/

use std::sync::Arc;

use eframe::egui::ColorImage;
use ms_actions::{ApplyDirection, DirtyRect, RasterDiffError, ReversibleAction};

use super::{AppliedStep, LayerEditError, LayerEditOp, LifecycleDir, PagePersist};
use crate::layer_model::surface::SurfaceEditError;
use crate::layer_model::layer_doc::{LayerDoc, LayerNode, NodeBody, NodeKind};
use crate::layer_model::saver::SaveKind;

impl ReversibleAction for LayerEditOp {
    type Ctx = LayerDoc;
    type Err = LayerEditError;

    fn apply(&mut self, doc: &mut LayerDoc) -> Result<(), LayerEditError> {
        let kind = self.kind();
        // A real `match` (no `_ =>`): a new variant must decide its apply and its persistence.
        let (page, uids, persist) = match self {
            LayerEditOp::Geometry { page, uid, after, .. } => {
                doc.set_node_geometry(*page, uid, after.clone())?;
                (*page, vec![uid.clone()], node_persist(doc, *page, uid))
            }
            LayerEditOp::Visibility { page, uid, after, .. } => {
                let after = *after;
                edit_node(doc, *page, uid, |node| node.visible = after)?;
                (*page, vec![uid.clone()], node_persist(doc, *page, uid))
            }
            LayerEditOp::Opacity { page, uid, after, .. } => {
                // Same clamp as `LayerDoc::set_opacity`; a recorded value already is in range.
                let after = after.clamp(0.0, 1.0);
                edit_node(doc, *page, uid, |node| node.opacity = after)?;
                (*page, vec![uid.clone()], node_persist(doc, *page, uid))
            }
            LayerEditOp::MaskClip { page, uid, after, .. } => {
                let after = *after;
                // A transformation layer has no mask clip: refuse before anything changes.
                if doc.page(*page).and_then(|p| p.nodes.iter().find(|n| n.uid == *uid)).is_some_and(|n| matches!(n.kind, NodeKind::Surface)) {
                    return Err(LayerEditError::KindMismatch { page: *page, uid: uid.clone() });
                }
                edit_node(doc, *page, uid, |node| {
                    match &mut node.body {
                        NodeBody::Raster { mask_clip, .. } | NodeBody::Text { mask_clip, .. } => *mask_clip = after,
                        // Excluded by the kind check above.
                        NodeBody::Surface(_) => {}
                    }
                    // The projecting tab re-clips and re-uploads on a generation change (as
                    // `LayerDoc::set_raster_mask_clip` does).
                    node.bump_generation();
                })?;
                (*page, vec![uid.clone()], node_persist(doc, *page, uid))
            }
            LayerEditOp::GroupMeta { page, group_uid, after, .. } => {
                require_resident(doc, *page)?;
                if !doc.set_group_meta(*page, group_uid, after.visible, after.opacity) {
                    return Err(LayerEditError::TargetGone { page: *page, uid: group_uid.clone() });
                }
                (*page, Vec::new(), PagePersist::WholePage)
            }
            LayerEditOp::ZOrder { page, after, .. } => {
                doc.restore_z_order(*page, after)?;
                let uids = after.iter().map(|slot| slot.uid.clone()).collect();
                (*page, uids, PagePersist::WholePageThenBandOrder)
            }
            LayerEditOp::NodeLifecycle { page, node, z, dir } => {
                let persist = apply_lifecycle(doc, *page, node, *z, *dir)?;
                (*page, vec![node.uid.clone()], persist)
            }
            LayerEditOp::RasterPixels { page, uid, diff, dir } => {
                apply_raster_pixels(doc, *page, uid, diff, *dir)?;
                (*page, vec![uid.clone()], PagePersist::WholePage)
            }
            LayerEditOp::SurfaceLifecycle { page, node, z, bound, dir } => {
                let mut uids = vec![node.uid.clone()];
                uids.extend(bound.iter().map(|b| b.uid.clone()));
                match dir {
                    LifecycleDir::Added => {
                        doc.restore_surface_step(*page, node, *z, bound).map_err(|err| surface_edit_error(*page, err))?;
                    }
                    LifecycleDir::Removed => {
                        doc.remove_surface_step(*page, &node.uid).map_err(|err| surface_edit_error(*page, err))?;
                    }
                }
                // The surface's Z joins the band order, and bound layers of both kinds changed.
                (*page, uids, PagePersist::WholePageThenBandOrder)
            }
            LayerEditOp::SurfaceGeometry { page, uid, after, bound_after, .. } => {
                doc.apply_surface_shape_step(*page, uid, after, bound_after)
                    .map_err(|err| surface_edit_error(*page, err))?;
                let mut uids = vec![uid.clone()];
                uids.extend(bound_after.iter().map(|b| b.uid.clone()));
                (*page, uids, PagePersist::WholePage)
            }
            LayerEditOp::SurfaceParams { page, uid, after, .. } => {
                doc.set_surface_params_step(*page, uid, after.clone())
                    .map_err(|err| surface_edit_error(*page, err))?;
                (*page, vec![uid.clone()], PagePersist::WholePage)
            }
        };
        doc.history_step = Some(AppliedStep { page, kind, uids, persist });
        Ok(())
    }

    fn inverse(&self) -> Self {
        match self {
            LayerEditOp::Geometry { page, uid, before, after } => LayerEditOp::Geometry {
                page: *page,
                uid: uid.clone(),
                before: after.clone(),
                after: before.clone(),
            },
            LayerEditOp::Visibility { page, uid, before, after } => LayerEditOp::Visibility {
                page: *page,
                uid: uid.clone(),
                before: *after,
                after: *before,
            },
            LayerEditOp::Opacity { page, uid, before, after } => LayerEditOp::Opacity {
                page: *page,
                uid: uid.clone(),
                before: *after,
                after: *before,
            },
            LayerEditOp::MaskClip { page, uid, before, after } => LayerEditOp::MaskClip {
                page: *page,
                uid: uid.clone(),
                before: *after,
                after: *before,
            },
            LayerEditOp::GroupMeta { page, group_uid, before, after } => LayerEditOp::GroupMeta {
                page: *page,
                group_uid: group_uid.clone(),
                before: *after,
                after: *before,
            },
            LayerEditOp::ZOrder { page, before, after } => LayerEditOp::ZOrder {
                page: *page,
                before: after.clone(),
                after: before.clone(),
            },
            LayerEditOp::NodeLifecycle { page, node, z, dir } => LayerEditOp::NodeLifecycle {
                page: *page,
                node: Arc::clone(node),
                z: *z,
                dir: dir.flipped(),
            },
            LayerEditOp::RasterPixels { page, uid, diff, dir } => LayerEditOp::RasterPixels {
                page: *page,
                uid: uid.clone(),
                diff: Arc::clone(diff),
                dir: match dir {
                    ApplyDirection::Forward => ApplyDirection::Reverse,
                    ApplyDirection::Reverse => ApplyDirection::Forward,
                },
            },
            LayerEditOp::SurfaceLifecycle { page, node, z, bound, dir } => LayerEditOp::SurfaceLifecycle {
                page: *page,
                node: Arc::clone(node),
                z: *z,
                bound: Arc::clone(bound),
                dir: dir.flipped(),
            },
            LayerEditOp::SurfaceGeometry { page, uid, before, after, bound_before, bound_after } => LayerEditOp::SurfaceGeometry {
                page: *page,
                uid: uid.clone(),
                before: after.clone(),
                after: before.clone(),
                bound_before: Arc::clone(bound_after),
                bound_after: Arc::clone(bound_before),
            },
            LayerEditOp::SurfaceParams { page, uid, before, after } => LayerEditOp::SurfaceParams {
                page: *page,
                uid: uid.clone(),
                before: after.clone(),
                after: before.clone(),
            },
        }
    }

    fn label(&self) -> &str {
        self.kind().label_id()
    }

    fn weight(&self) -> usize {
        match self {
            LayerEditOp::Geometry { before, after, .. } => before.weight().saturating_add(after.weight()),
            LayerEditOp::ZOrder { before, after, .. } => {
                let slot = std::mem::size_of::<super::ZSlot>();
                before.len().saturating_add(after.len()).saturating_mul(slot)
            }
            // A retained node's uncompressed pixels dominate (a deleted large raster must count).
            LayerEditOp::NodeLifecycle { node, .. } => node_pixel_bytes(node),
            // The compressed tile payload; the `Arc` overhead is negligible.
            LayerEditOp::RasterPixels { diff, .. } => diff.compressed_len(),
            // The bound layers' meshes dominate.
            LayerEditOp::SurfaceLifecycle { node, bound, .. } => {
                bound.iter().fold(node_pixel_bytes(node), |sum, b| sum.saturating_add(b.geometry.weight()))
            }
            LayerEditOp::SurfaceGeometry { before, after, bound_before, bound_after, .. } => {
                let point = std::mem::size_of::<[f32; 2]>();
                let polygons = before.source.points.len().saturating_add(after.source.points.len()).saturating_mul(point);
                bound_before.iter().chain(bound_after.iter()).fold(polygons, |sum, b| sum.saturating_add(b.geometry.weight()))
            }
            LayerEditOp::SurfaceParams { .. } => 0,
            LayerEditOp::Visibility { .. }
            | LayerEditOp::Opacity { .. }
            | LayerEditOp::MaskClip { .. }
            | LayerEditOp::GroupMeta { .. } => 0,
        }
    }
}

/// `Err(NotResident)` unless `page` is resident.
fn require_resident(doc: &LayerDoc, page: usize) -> Result<(), LayerEditError> {
    if doc.page(page).is_some() {
        Ok(())
    } else {
        Err(LayerEditError::NotResident { page })
    }
}

/// Runs `edit` on the node `uid` of `page` and bumps the page once.
///
/// # Errors
/// `NotResident` / `TargetGone` before anything changed.
fn edit_node(doc: &mut LayerDoc, page: usize, uid: &str, edit: impl FnOnce(&mut LayerNode)) -> Result<(), LayerEditError> {
    require_resident(doc, page)?;
    let node = doc
        .node_mut(page, uid)
        .ok_or_else(|| LayerEditError::TargetGone { page, uid: uid.to_owned() })?;
    edit(node);
    doc.mark_page_changed(page);
    Ok(())
}

/// The save a field edit of node `uid` needs: text-only for a text node (the text writer owns its
/// placement, eye, opacity and clip), whole-page for a raster. The node exists (the apply just
/// edited it); should it not, the whole-page save is the one that covers both kinds.
fn node_persist(doc: &LayerDoc, page: usize, uid: &str) -> PagePersist {
    let is_text = doc
        .page(page)
        .and_then(|p| p.nodes.iter().find(|n| n.uid == uid))
        .is_some_and(|n| matches!(n.kind, NodeKind::Text));
    if is_text { PagePersist::Text } else { PagePersist::WholePage }
}

/// Uncompressed bytes of every image a node holds (`Color32` is 4 bytes); a transformation layer's
/// outline points instead (it holds no pixels).
fn node_pixel_bytes(node: &LayerNode) -> usize {
    let pixels = match &node.body {
        NodeBody::Raster { base_image, display_image, .. } => {
            base_image.pixels.len().saturating_add(display_image.pixels.len())
        }
        NodeBody::Text { image, .. } => image.pixels.len(),
        NodeBody::Surface(body) => return body.outline_px.len().saturating_mul(std::mem::size_of::<[f32; 2]>()),
    };
    pixels.saturating_mul(4)
}

/// Maps a refused surface step on `page` onto the history's error vocabulary: residency, target and
/// kind failures keep their own variants (so a gone target is skipped like any other), the rest
/// become `LayerEditError::Surface`.
fn surface_edit_error(page: usize, err: SurfaceEditError) -> LayerEditError {
    match err {
        SurfaceEditError::NotResident { page } => LayerEditError::NotResident { page },
        SurfaceEditError::TargetGone { page, uid } => LayerEditError::TargetGone { page, uid },
        SurfaceEditError::NotASurface { page, uid } => LayerEditError::KindMismatch { page, uid },
        SurfaceEditError::Conflict { page, uid } => LayerEditError::Conflict { page, uid },
        err @ (SurfaceEditError::Inert { .. }
        | SurfaceEditError::Outline(_)
        | SurfaceEditError::Mapping(_)
        | SurfaceEditError::BoundLayerBeyondHorizon { .. }) => {
            LayerEditError::Surface { page, source: err }
        }
    }
}

/// Realizes a lifecycle op: `Added` re-inserts a copy of the recorded node at its recorded `z`,
/// `Removed` deletes the node with its uid. Returns the page persistence the step needs.
///
/// A re-added node is marked `pixels_dirty` (its PNG was pruned with the deletion; a text re-encodes
/// its render) and gets a fresh generation, so every texture cache re-uploads it. When its recorded
/// `z` is taken (an unrecorded add since), the occupant and every node above move one step up.
///
/// # Errors
/// `NotResident`; `Conflict` when the uid is already on the page (or the re-rank would overflow
/// `u32`); `TargetGone` when the node to remove is absent. Nothing changed in each case.
fn apply_lifecycle(
    doc: &mut LayerDoc,
    page: usize,
    node: &Arc<LayerNode>,
    z: u32,
    dir: LifecycleDir,
) -> Result<PagePersist, LayerEditError> {
    let doc_page = doc.page(page).ok_or(LayerEditError::NotResident { page })?;
    // A transformation layer's lifecycle carries its bindings (`SurfaceLifecycle`); a plain node
    // lifecycle of one would drop or leave them dangling.
    if matches!(node.kind, NodeKind::Surface) {
        return Err(LayerEditError::KindMismatch { page, uid: node.uid.clone() });
    }
    let exists = doc_page.nodes.iter().any(|n| n.uid == node.uid);
    match dir {
        LifecycleDir::Added => {
            if exists {
                return Err(LayerEditError::Conflict { page, uid: node.uid.clone() });
            }
            // A node added outside the history since (a tab's unrecorded add lands on the freed top
            // Z) holds the slot: re-rank it and everything above one step up, so the re-added node
            // takes its recorded place in the stack instead of failing the step.
            if doc_page.nodes.iter().any(|n| n.z == z) && !doc.make_room_at_z(page, z) {
                return Err(LayerEditError::Conflict { page, uid: node.uid.clone() });
            }
            let mut fresh = LayerNode::clone(node);
            fresh.pixels_dirty = true;
            fresh.bump_generation();
            // A binding to a surface that is no longer on the page (or is inert) reads as unbound,
            // the decoder's dangling-binding rule: the layer comes back flat at its placement (a
            // materialization keeps the flat centre / rotation / scale in `transform`).
            if let Some(binding) = &fresh.surface_binding {
                let surface_active = doc
                    .page(page)
                    .and_then(|p| p.nodes.iter().find(|n| n.uid == binding.surface_uid))
                    .and_then(LayerNode::surface_body)
                    .and_then(crate::layer_model::surface::SurfaceBody::active_homography)
                    .is_some();
                if !surface_active {
                    ms_log::runtime_log::log_warn(format!(
                        "[layer_model] re-adding layer '{}' on page {page}: its transformation layer '{}' is gone; restored unbound",
                        fresh.uid, binding.surface_uid
                    ));
                    fresh.surface_binding = None;
                    fresh.deform = None;
                }
            }
            if !doc.add_node_at_z(page, fresh, z) {
                return Err(LayerEditError::NotResident { page });
            }
            Ok(PagePersist::WholePageThenBandOrder)
        }
        LifecycleDir::Removed => {
            if !exists || !doc.remove_node(page, &node.uid) {
                return Err(LayerEditError::TargetGone { page, uid: node.uid.clone() });
            }
            Ok(match node.kind {
                NodeKind::Raster => PagePersist::WholePageDroppingRaster(node.uid.clone()),
                NodeKind::Text => PagePersist::Text,
                // Refused at the top of this function.
                NodeKind::Surface => PagePersist::WholePageThenBandOrder,
            })
        }
    }
}

/// Applies a pixel delta to the raster `uid`'s base image and keeps its display image equal to it.
///
/// A pixel-edited raster carries no effects chain (a paint drops it, `LayerNode::pixels_dirty`), so
/// a still-present chain is dropped here and the display becomes the base, exactly as the PS
/// editor's pixel undo always did. Marks the node `pixels_dirty`, bumps its generation, the page
/// revision and the raster dirty epoch.
///
/// # Errors
/// `NotResident` / `TargetGone` / `KindMismatch` before anything changed; `Raster` per
/// [`LayerEditError::Raster`].
fn apply_raster_pixels(
    doc: &mut LayerDoc,
    page: usize,
    uid: &str,
    diff: &ms_actions::RasterDiff,
    dir: ApplyDirection,
) -> Result<(), LayerEditError> {
    require_resident(doc, page)?;
    let node = doc
        .node_mut(page, uid)
        .ok_or_else(|| LayerEditError::TargetGone { page, uid: uid.to_owned() })?;
    let NodeBody::Raster { base_image, display_image, effects, .. } = &mut node.body else {
        return Err(LayerEditError::KindMismatch { page, uid: uid.to_owned() });
    };
    let raster_err = |source| LayerEditError::Raster { page, uid: uid.to_owned(), source };
    let size = [
        u32::try_from(base_image.size[0]).map_err(|_| raster_err(RasterDiffError::DimensionOverflow))?,
        u32::try_from(base_image.size[1]).map_err(|_| raster_err(RasterDiffError::DimensionOverflow))?,
    ];
    let applied = diff.apply(base_image.as_raw_mut(), size, dir);
    let touched = match &applied {
        Ok(_) => true,
        // Both checks run before the first byte is written.
        Err(RasterDiffError::ImageSizeMismatch { .. } | RasterDiffError::BufferLengthMismatch { .. }) => false,
        // A corrupt payload fails mid-way: the tiles before it are applied.
        Err(
            RasterDiffError::Decode
            | RasterDiffError::TileOutOfBounds
            | RasterDiffError::DimensionOverflow
            | RasterDiffError::InvalidTileSide
            | RasterDiffError::Compression,
        ) => true,
    };
    if touched {
        match &applied {
            Ok(dirty) if effects.is_empty() && display_image.size == base_image.size => {
                mirror_rects(base_image, display_image, dirty);
            }
            Ok(_) | Err(_) => {
                effects.clear();
                *display_image = base_image.clone();
            }
        }
        node.pixels_dirty = true;
        node.bump_generation();
        doc.mark_page_changed(page);
        doc.bump_dirty_epoch(page, SaveKind::Raster);
    }
    applied.map(|_| ()).map_err(raster_err)
}

/// Copies `src` pixels into `dst` over each rect (both images have the same size; rects outside
/// are clamped).
fn mirror_rects(src: &ColorImage, dst: &mut ColorImage, rects: &[DirtyRect]) {
    let [width, height] = src.size;
    for rect in rects {
        let (Ok(x0), Ok(y0), Ok(w), Ok(h)) = (
            usize::try_from(rect.origin_px[0]),
            usize::try_from(rect.origin_px[1]),
            usize::try_from(rect.size_px[0]),
            usize::try_from(rect.size_px[1]),
        ) else {
            continue;
        };
        let cols = w.min(width.saturating_sub(x0));
        if cols == 0 {
            continue;
        }
        for y in y0..y0.saturating_add(h).min(height) {
            let start = y * width + x0;
            let range = start..start + cols;
            if let (Some(from), Some(to)) = (src.pixels.get(range.clone()), dst.pixels.get_mut(range)) {
                to.copy_from_slice(from);
            }
        }
    }
}
