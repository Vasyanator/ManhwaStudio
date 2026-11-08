/*
File: crates/ms-tab-ps-editor/src/edit_op.rs

Purpose:
The PS editor's side of the chapter's shared layer history (`ms_models::layer_model::history`):
building the pixel delta a raster edit records, and the localized caption of a history step.

Key functions:
- `raster_pixels_diff`: the region-bounded `RasterDiff` of a just-applied pixel edit of a user
  raster, built from the layer's `base_image` (before) and `image` (after).
- `whole_image_diff`: the whole-image delta of an edit with no known layer-grid region (a cut).
- `copy_region_premul`: extract a region-local premultiplied-RGBA8 buffer from a `ColorImage`.
- `layer_edit_kind_label`: the localized caption of a `LayerEditKind`.

Notes:
The history itself, its ops and their apply / persistence live in `ms-models`; this tab only records
ops into it and re-projects after an undo (`history.rs`). `Клин` strokes are not doc ops: they are
recorded by `CleanOverlaysModel::replace_region_stamped` in the clean model's own history.

Alpha convention: `Layer.image` / `base_image` are `egui::ColorImage` = premultiplied `Color32`, the
same bytes the doc raster's BASE image holds (`ColorImage::as_raw`), which is what a
`LayerEditOp::RasterPixels` delta is defined over.
*/

use eframe::egui::ColorImage;
use ms_actions::RasterDiff;
use ms_models::layer_model::history::LayerEditKind;

use super::layers::Layer;
use super::raster_ops::usize_pair_to_u32;
use super::{PS_UNDO_TILE_SIDE, tools};

/// The reversible delta of a pixel edit ALREADY applied to `layer.image`, bounded by `region` (the
/// edit's rect in the layer's own pixel grid, inclusive bounds, clamped to the image). Its "before" is
/// `layer.base_image`, which still holds the pre-edit pixels until the edit is pushed onward, so this
/// must be called before that push.
///
/// Returns `None` when the clamped region is empty, the edit changed nothing (an empty diff), or the
/// diff could not be built (logged; the edit stands but is not undoable).
pub(crate) fn raster_pixels_diff(layer: &Layer, region: tools::DirtyRect, page_idx: usize) -> Option<RasterDiff> {
    let size = layer.image.size;
    let max_x = size[0].checked_sub(1)?;
    let max_y = size[1].checked_sub(1)?;
    let x0 = region.min_x.min(max_x);
    let y0 = region.min_y.min(max_y);
    let x1 = region.max_x.min(max_x);
    let y1 = region.max_y.min(max_y);
    if x1 < x0 || y1 < y0 {
        return None;
    }
    let w = x1 - x0 + 1;
    let h = y1 - y0 + 1;
    let before = copy_region_premul(&layer.base_image, x0, y0, w, h);
    let after = copy_region_premul(&layer.image, x0, y0, w, h);
    let (Some(origin), Some(extent), Some(image_size)) =
        (usize_pair_to_u32([x0, y0]), usize_pair_to_u32([w, h]), usize_pair_to_u32(size))
    else {
        return None;
    };
    match RasterDiff::from_region_pixels(&before, &after, origin, extent, image_size, PS_UNDO_TILE_SIDE) {
        Ok(diff) if diff.is_empty() => None,
        Ok(diff) => Some(diff),
        Err(err) => {
            ms_log::runtime_log::log_warn(format!(
                "[ps_editor] building the pixel undo diff of layer {} on page {page_idx} failed: {err}; \
                 the edit is kept but cannot be undone",
                layer.uid
            ));
            None
        }
    }
}

/// The whole-image delta from `before` to `after` (both a raster's premultiplied base pixels), for an
/// edit whose changed region is not known in the layer's own grid (a cut through a transformed
/// layer). Tiles that did not change carry nothing. `None` when nothing changed, or when the two
/// sizes differ or the diff cannot be built (logged; the edit stands but is not undoable).
pub(crate) fn whole_image_diff(before: &ColorImage, after: &ColorImage, page_idx: usize, uid: &str) -> Option<RasterDiff> {
    let size = usize_pair_to_u32(after.size)?;
    if before.size != after.size {
        ms_log::runtime_log::log_warn(format!(
            "[ps_editor] pixel undo of {uid} on page {page_idx} not recorded: its size changed from {}x{} to {}x{}",
            before.size[0], before.size[1], after.size[0], after.size[1]
        ));
        return None;
    }
    match RasterDiff::from_rgba(before.as_raw(), after.as_raw(), size, PS_UNDO_TILE_SIDE) {
        Ok(diff) if diff.is_empty() => None,
        Ok(diff) => Some(diff),
        Err(err) => {
            ms_log::runtime_log::log_warn(format!(
                "[ps_editor] building the pixel undo diff of {uid} on page {page_idx} failed: {err}; \
                 the edit is kept but cannot be undone"
            ));
            None
        }
    }
}

/// Extracts a region-local, row-major premultiplied-RGBA8 buffer (`w*h*4` bytes)
/// from `image` at `(x, y)`. Used to build a bounded region [`RasterDiff`] over just
/// an edit's dirty union. Out-of-bounds rows/cols read as transparent zeros.
pub(crate) fn copy_region_premul(
    image: &ColorImage,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
) -> Vec<u8> {
    let iw = image.size[0];
    let ih = image.size[1];
    let raw = image.as_raw();
    let mut out = vec![0u8; w.saturating_mul(h).saturating_mul(4)];
    let cols = w.min(iw.saturating_sub(x));
    if cols == 0 {
        return out;
    }
    for row in 0..h {
        let sy = y + row;
        if sy >= ih {
            break;
        }
        let src = (sy * iw + x) * 4;
        let dst = row * w * 4;
        let (Some(src_slice), Some(dst_slice)) = (
            raw.get(src..src + cols * 4),
            out.get_mut(dst..dst + cols * 4),
        ) else {
            continue;
        };
        dst_slice.copy_from_slice(src_slice);
    }
    out
}

/// The localized caption of a layer-history step of `kind`. The shared history carries edits of
/// both tabs, so every kind has a caption here, including ones this tab never records (mask clip,
/// layer order). A pixel edit has one generic caption: the tool that made it is not recorded.
#[must_use]
pub(crate) fn layer_edit_kind_label(kind: LayerEditKind) -> &'static str {
    match kind {
        LayerEditKind::Geometry => t!("ps_editor.edit_op.layer_transform"),
        LayerEditKind::Visibility => t!("ps_editor.edit_op.layer_visibility"),
        LayerEditKind::Opacity => t!("ps_editor.edit_op.layer_opacity"),
        LayerEditKind::MaskClip => t!("ps_editor.edit_op.layer_mask_clip"),
        LayerEditKind::GroupVisibility => t!("ps_editor.edit_op.group_visibility"),
        LayerEditKind::GroupOpacity => t!("ps_editor.edit_op.group_opacity"),
        LayerEditKind::ZOrder => t!("ps_editor.edit_op.layer_order"),
        LayerEditKind::AddLayer => t!("ps_editor.edit_op.add_layer"),
        LayerEditKind::DeleteLayer => t!("ps_editor.edit_op.delete_layer"),
        LayerEditKind::RasterPixels => t!("ps_editor.edit_op.layer_pixels"),
        // Recorded only by the typing tab's transformation-layer panel; PS never edits one, but the
        // shared history may hold the step on top. A surface's add / delete / outline steps carry
        // the generic `AddLayer` / `DeleteLayer` / `Geometry` kinds above.
        LayerEditKind::SurfaceParams => t!("ps_editor.edit_op.surface_params"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layers::LayerStack;
    use eframe::egui::Color32;
    use ms_actions::ApplyDirection;

    /// Builds a stack with one editable raster layer of `size`, returning its id.
    fn raster_stack(size: [usize; 2]) -> (LayerStack, u64) {
        let img = ColorImage::filled(size, Color32::TRANSPARENT);
        let mut stack = LayerStack::new(0, size, img.clone(), img);
        let id = stack.add_raster_layer();
        (stack, id)
    }

    /// The region diff reverses exactly the painted pixels: applied in reverse to the edited bytes it
    /// restores the pre-edit `base_image`, and forward again it reproduces the edit.
    #[test]
    fn the_region_diff_round_trips_the_painted_pixels() {
        let size = [16, 16];
        let (mut stack, id) = raster_stack(size);
        let layer = stack.layer_mut(id).expect("raster resident");
        for row in 6..10 {
            for col in 5..9 {
                layer.image.pixels[row * size[0] + col] = Color32::BLUE;
            }
        }
        let region = tools::DirtyRect { min_x: 5, min_y: 6, max_x: 8, max_y: 9 };
        let diff = raster_pixels_diff(layer, region, 0).expect("a real edit yields a diff");

        let mut bytes = layer.image.as_raw().to_vec();
        diff.apply(&mut bytes, [16, 16], ApplyDirection::Reverse).expect("reverse applies");
        assert_eq!(bytes, layer.base_image.as_raw(), "reverse restores the pre-edit pixels");
        diff.apply(&mut bytes, [16, 16], ApplyDirection::Forward).expect("forward applies");
        assert_eq!(bytes, layer.image.as_raw(), "forward reproduces the edit");
    }

    /// An edit that changed nothing records no step.
    #[test]
    fn an_unchanged_region_yields_no_diff() {
        let (stack, id) = raster_stack([4, 4]);
        let layer = stack.layer(id).expect("raster resident");
        let region = tools::DirtyRect { min_x: 0, min_y: 0, max_x: 3, max_y: 3 };
        assert!(raster_pixels_diff(layer, region, 0).is_none(), "identical before/after");
    }

    /// Every kind of the shared history has a non-empty caption.
    #[test]
    fn every_history_kind_has_a_caption() {
        for kind in [
            LayerEditKind::Geometry,
            LayerEditKind::Visibility,
            LayerEditKind::Opacity,
            LayerEditKind::MaskClip,
            LayerEditKind::GroupVisibility,
            LayerEditKind::GroupOpacity,
            LayerEditKind::ZOrder,
            LayerEditKind::AddLayer,
            LayerEditKind::DeleteLayer,
            LayerEditKind::RasterPixels,
            LayerEditKind::SurfaceParams,
        ] {
            assert!(!layer_edit_kind_label(kind).is_empty(), "{kind:?}");
        }
    }
}
