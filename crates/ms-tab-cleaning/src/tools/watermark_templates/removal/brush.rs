/*
File: crates/ms-tab-cleaning/src/tools/watermark_templates/removal/brush.rs

Purpose:
The removal-layer brush of the «Водяные знаки» tool: a soft round brush that edits the KEEP mask
of the removal layers under it — hide the removal (show the original page there) or bring it
back, e.g. to fit a removal exactly to a mark that was cut by the clean earlier. Only `keep`
changes; the final pixel of a partly kept area is `apply::final_pixel` (display:
`layers_view::display_image`).

Key structures:
- `BrushTarget`: what a stroke does (the panel's choice; `ERASE_MODE` inverts it, sampled per
  segment).
- `BrushSettings`: the panel state (on / off, target, the shared `MaskBrush` radius).
- `BrushStroke`: one running stroke on one page: every layer it touched, with its mask before
  the stroke, the stroke's soft strength and the current mask.

Key functions:
- `blend_keep()`: one keep value after a stroke of some strength (the brush maths).
- `page_px()`: a screen position as DECODED page pixels (the brush never touches a canvas
  overlay; `ensure_hover_overlay` is not implemented by the tool).

Notes:
- Coordinates: stroke points are decoded page px (fractional); a layer part maps them to area
  px by its `rect` origin and `area_row0`. A stroke paints only the rows of the parts on its
  own page (a seam copy's other half is untouched; the stroke driver begins a new stroke when the
  pointer crosses onto the next page).
- The keep value is recomputed from a BASE mask and the stroke's maximum strength per pixel, so
  overlapping dabs never compound: hide `keep = base · (1 − s)`, show
  `keep = base + (255 − base) · s`. The base is the mask before the stroke; when the target flips
  mid-stroke (`ERASE_MODE` pressed or released: it is sampled latest-during-gesture, as on the
  other brushes) the stroke is rebased: base = the mask as painted so far, strength cleared, so
  what was painted stays and only the new segments do the new action. The history step still
  runs from the mask before the whole stroke.
- The brush may paint any area pixel: `keep` matters only where the removal wrote, and a later
  parameter redo that writes more pixels then honours the mask already painted.
- GUI thread; the store lock is held while one segment is painted (the lock is only ever taken
  on the GUI thread, briefly).
*/

use std::sync::Arc;

use eframe::egui::{self, Pos2};
use ms_tools::{MaskBrush, SoftDabSampling, SoftDabTip, paint_soft_line_mask};
use ms_watermark::PxRect;

use super::apply::intersect;
use super::history::{HistoryEntry, KeepChange};
use crate::watermark_removals::{CopyKey, WatermarkRemovals};

/// Opaque inner fraction of the brush radius (the rest fades out).
const BRUSH_HARDNESS: f32 = 0.7;

/// What a brush stroke does to the removal layers under it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum BrushTarget {
    /// Hide the removal: the original page shows again (keep -> 0).
    #[default]
    HideRemoval,
    /// Bring the removal back (keep -> 255).
    ShowRemoval,
}

impl BrushTarget {
    /// The target of a stroke whose `ERASE_MODE` sample is `erase` (it inverts the panel's
    /// choice).
    pub(super) fn for_stroke(self, erase: bool) -> Self {
        match (self, erase) {
            (Self::HideRemoval, false) | (Self::ShowRemoval, true) => Self::HideRemoval,
            (Self::ShowRemoval, false) | (Self::HideRemoval, true) => Self::ShowRemoval,
        }
    }
}

/// The brush panel state.
#[derive(Debug, Default)]
pub(super) struct BrushSettings {
    /// The brush mode is on (the tool publishes the brush contexts instead of the select state).
    pub(super) enabled: bool,
    pub(super) target: BrushTarget,
    /// Radius in decoded page px; also driven by the shared `brush.*` size actions.
    pub(super) brush: MaskBrush,
}

/// One keep value after a stroke of strength `strength` (`0..=1`) over `before`.
#[must_use]
pub(super) fn blend_keep(before: u8, strength: f32, target: BrushTarget) -> u8 {
    let s = strength.clamp(0.0, 1.0);
    let before = f32::from(before);
    let value = match target {
        BrushTarget::HideRemoval => before * (1.0 - s),
        BrushTarget::ShowRemoval => before + (255.0 - before) * s,
    };
    // Exact: a convex mix of values in 0..=255, rounded and clamped, fits `u8`.
    value.round().clamp(0.0, 255.0) as u8
}

/// `scene_pos` (screen) as decoded page px of a page laid out at `page_rect` (screen) whose
/// decoded size is `page_size`. `None` for an empty page or rect. Not clamped: a dab centre just
/// past the page edge still reaches pixels inside it.
#[must_use]
pub(super) fn page_px(scene_pos: Pos2, page_rect: egui::Rect, page_size: [u32; 2]) -> Option<Pos2> {
    if page_size[0] == 0 || page_size[1] == 0 || page_rect.width() <= 0.0 || page_rect.height() <= 0.0 {
        return None;
    }
    let (w, h) = (exact_f32(page_size[0]), exact_f32(page_size[1]));
    Some(egui::pos2((scene_pos.x - page_rect.left()) / page_rect.width() * w, (scene_pos.y - page_rect.top()) / page_rect.height() * h))
}

/// `value` as `f32`: page and area coordinates stay below `ms_raster::page_limits`, far inside
/// the integers `f32` holds exactly (2^24).
pub(super) fn exact_f32(value: u32) -> f32 {
    // Exact for every page coordinate (see above); the cast is the conversion itself.
    value as f32
}

/// One part of a touched layer on the stroke's page.
#[derive(Debug, Clone, Copy)]
struct PagePart {
    rect: PxRect,
    area_row0: u32,
}

/// One layer a stroke touched.
struct StrokeLayer {
    key: CopyKey,
    area_size: [u32; 2],
    parts: Vec<PagePart>,
    /// The mask before the stroke (the history step's `before`).
    before: Arc<Vec<u8>>,
    /// The mask the current target's segments are computed from (`before`, or the painted mask
    /// at the last target flip).
    base: Arc<Vec<u8>>,
    /// The stroke's strength per area pixel since the last rebase (max over its dabs).
    strength: Vec<f32>,
    /// The mask as the stroke made it so far.
    current: Vec<u8>,
    /// The handle last written into the store (the history's `after`).
    published: Arc<Vec<u8>>,
}

/// One running stroke on page `page_idx` (see the file header).
pub(super) struct BrushStroke {
    page_idx: usize,
    target: BrushTarget,
    layers: Vec<StrokeLayer>,
}

impl BrushStroke {
    /// A stroke on page `page_idx` whose first segment does `target`.
    pub(super) fn new(page_idx: usize, target: BrushTarget) -> Self {
        Self { page_idx, target, layers: Vec::new() }
    }

    /// The stroke's page.
    pub(super) fn page_idx(&self) -> usize {
        self.page_idx
    }

    /// Paints the segment `from` -> `to` (decoded page px) doing `target` with a brush of `radius`
    /// px into every layer with a part on the stroke's page under it, and writes the changed masks
    /// into `store`. A `target` other than the last segment's rebases the stroke first (see the
    /// file header). Returns whether some layer changed.
    pub(super) fn paint(&mut self, store: &mut WatermarkRemovals, from: Pos2, to: Pos2, radius: usize, target: BrushTarget) -> bool {
        if target != self.target {
            self.target = target;
            for layer in &mut self.layers {
                layer.base = Arc::new(layer.current.clone());
                layer.strength.fill(0.0);
            }
        }
        let reach = f32::from(u16::try_from(radius.max(1)).unwrap_or(u16::MAX)) + 1.0;
        let Some(footprint) = segment_box(from, to, reach) else { return false };
        self.adopt_layers(store, footprint);
        let tip = SoftDabTip { radius: i32::try_from(radius.max(1)).unwrap_or(i32::MAX), hardness: BRUSH_HARDNESS, sampling: SoftDabSampling::Coverage };
        let mut changed = false;
        for layer in &mut self.layers {
            let mut touched = false;
            for part in layer.parts.clone() {
                let Some(meet) = intersect(footprint, part.rect) else { continue };
                // Pixel centres sit at integer coordinates of the dab painter: shift by half a pixel.
                let shift = |p: Pos2| egui::pos2(p.x - exact_f32(part.rect.x) - 0.5, p.y - exact_f32(part.rect.y) + exact_f32(part.area_row0) - 0.5);
                paint_part(layer, &part, meet, shift(from), shift(to), tip, self.target);
                touched = true;
            }
            if touched && layer.current.as_slice() != layer.published.as_slice() {
                let next = Arc::new(layer.current.clone());
                if store.set_keep(&layer.key, Arc::clone(&next)) {
                    layer.published = next;
                    changed = true;
                }
            }
        }
        changed
    }

    /// Joins every layer with a part on the stroke's page that meets `footprint` and is not in
    /// the stroke yet (its mask now is the stroke's `before`).
    fn adopt_layers(&mut self, store: &WatermarkRemovals, footprint: PxRect) {
        for layer in store.layers() {
            if self.layers.iter().any(|known| known.key == layer.key) {
                continue;
            }
            let parts: Vec<PagePart> = layer.parts.iter().filter(|part| part.page_idx == self.page_idx).map(|part| PagePart { rect: part.rect, area_row0: part.area_row0 }).collect();
            if !parts.iter().any(|part| intersect(footprint, part.rect).is_some()) {
                continue;
            }
            let pixels = layer.keep.len();
            self.layers.push(StrokeLayer {
                key: layer.key.clone(),
                area_size: layer.area_size,
                parts,
                before: Arc::clone(&layer.keep),
                base: Arc::clone(&layer.keep),
                strength: vec![0.0; pixels],
                current: layer.keep.as_ref().clone(),
                published: Arc::clone(&layer.keep),
            });
        }
    }

    /// Ends the stroke: the history step of every layer it changed (`None`: nothing changed).
    pub(super) fn finish(self) -> Option<HistoryEntry> {
        let changes: Vec<KeepChange> = self
            .layers
            .into_iter()
            .filter(|layer| !Arc::ptr_eq(&layer.before, &layer.published))
            .map(|layer| KeepChange { key: layer.key, before: layer.before, after: layer.published })
            .collect();
        (!changes.is_empty()).then_some(HistoryEntry::Keep(changes))
    }

    /// Ends the stroke without its result: every touched layer gets its mask back.
    pub(super) fn cancel(self, store: &mut WatermarkRemovals) {
        for layer in self.layers {
            if !Arc::ptr_eq(&layer.before, &layer.published) {
                store.set_keep(&layer.key, layer.before);
            }
        }
    }
}

/// The page-px box (inclusive of partly covered pixels) the segment `from` -> `to` reaches with
/// `reach` px around it; `None` when it lies wholly above or left of the page.
fn segment_box(from: Pos2, to: Pos2, reach: f32) -> Option<PxRect> {
    let x0 = (from.x.min(to.x) - reach).floor().max(0.0);
    let y0 = (from.y.min(to.y) - reach).floor().max(0.0);
    let x1 = (from.x.max(to.x) + reach).ceil();
    let y1 = (from.y.max(to.y) + reach).ceil();
    if !(x1 > x0 && y1 > y0) || !x0.is_finite() || !y1.is_finite() {
        return None;
    }
    // Clamped above to the u32 range: page coordinates are far below it.
    let to_u32 = |v: f32| v.clamp(0.0, u32::MAX as f32) as u32;
    let (x0, y0, x1, y1) = (to_u32(x0), to_u32(y0), to_u32(x1), to_u32(y1));
    Some(PxRect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 })
}

/// Paints one segment into `layer`'s strength mask (`from` / `to` in area px) and recomputes the
/// keep values of the area pixels under `meet` (page px, inside `part`).
fn paint_part(layer: &mut StrokeLayer, part: &PagePart, meet: PxRect, from: Pos2, to: Pos2, tip: SoftDabTip, target: BrushTarget) {
    let [area_w, area_h] = layer.area_size.map(|side| usize::try_from(side).unwrap_or(0));
    paint_soft_line_mask(&mut layer.strength, [area_w, area_h], from, to, tip);
    for py in meet.y..meet.y + meet.h {
        let ay = py - part.rect.y + part.area_row0;
        for px in meet.x..meet.x + meet.w {
            let ax = px - part.rect.x;
            let Ok(index) = usize::try_from(u64::from(ay) * u64::from(layer.area_size[0]) + u64::from(ax)) else { continue };
            let (Some(&strength), Some(&base), Some(slot)) = (layer.strength.get(index), layer.base.get(index), layer.current.get_mut(index)) else { continue };
            *slot = blend_keep(base, strength, target);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watermark_removals::RemovalClass;
    use crate::watermark_removals::tests::{key, layer};

    fn rect(x: u32, y: u32, w: u32, h: u32) -> PxRect {
        PxRect { x, y, w, h }
    }

    #[test]
    fn the_keep_maths_hides_and_shows_without_compounding() {
        assert_eq!(blend_keep(255, 1.0, BrushTarget::HideRemoval), 0);
        assert_eq!(blend_keep(255, 0.5, BrushTarget::HideRemoval), 128);
        assert_eq!(blend_keep(0, 1.0, BrushTarget::ShowRemoval), 255);
        assert_eq!(blend_keep(100, 0.5, BrushTarget::ShowRemoval), 178);
        assert_eq!(blend_keep(77, 0.0, BrushTarget::HideRemoval), 77, "no strength, no change");
        assert_eq!(BrushTarget::HideRemoval.for_stroke(true), BrushTarget::ShowRemoval, "erase inverts");
        assert_eq!(BrushTarget::ShowRemoval.for_stroke(true), BrushTarget::HideRemoval);
        assert_eq!(BrushTarget::ShowRemoval.for_stroke(false), BrushTarget::ShowRemoval);
    }

    #[test]
    fn a_screen_point_maps_to_decoded_page_px() {
        let page = egui::Rect::from_min_size(egui::pos2(100.0, 50.0), egui::vec2(500.0, 1000.0));
        let p = page_px(egui::pos2(350.0, 550.0), page, [1000, 2000]).expect("a laid-out page");
        assert!((p.x - 500.0).abs() < 1e-3 && (p.y - 1000.0).abs() < 1e-3, "{p:?}");
        assert!(page_px(egui::pos2(0.0, 0.0), page, [0, 10]).is_none());
    }

    /// A 20 × 20 layer at page (10, 10) on page 0 and a seam layer whose second part is on page 1.
    fn store() -> WatermarkRemovals {
        let mut store = WatermarkRemovals::default();
        store.append(
            vec![
                layer(key(0), RemovalClass::Textured, [20, 20], &[(0, rect(10, 10, 20, 20))], [1, 1, 1]),
                layer(key(1), RemovalClass::Textured, [20, 20], &[(0, rect(10, 90, 20, 10)), (1, rect(10, 0, 20, 10))], [1, 1, 1]),
            ],
            Vec::new(),
        );
        store
    }

    #[test]
    fn a_hide_stroke_lowers_keep_under_it_only_and_finishes_into_one_step() {
        let mut store = store();
        let mut stroke = BrushStroke::new(0, BrushTarget::HideRemoval);
        assert!(stroke.paint(&mut store, egui::pos2(20.0, 20.0), egui::pos2(20.0, 20.0), 3, BrushTarget::HideRemoval));
        let keep = &store.layer(&key(0)).expect("a layer").keep;
        assert_eq!(keep[10 * 20 + 10], 0, "the dab centre is hidden");
        assert_eq!(keep[0], 255, "far from the dab nothing changed");
        assert_eq!(*store.layer(&key(1)).expect("a layer").keep, vec![255u8; 400], "the other layer is not under the brush");
        let entry = stroke.finish().expect("a change");
        assert_eq!(entry.keys(), [key(0)]);
    }

    /// The erase mode flips mid-stroke: what was hidden stays hidden, the new segments bring the
    /// removal back where they pass, and the history step runs from the mask before the stroke.
    #[test]
    fn a_target_flip_mid_stroke_keeps_what_was_painted() {
        let mut store = store();
        let mut stroke = BrushStroke::new(0, BrushTarget::HideRemoval);
        stroke.paint(&mut store, egui::pos2(12.0, 20.0), egui::pos2(18.0, 20.0), 2, BrushTarget::HideRemoval);
        stroke.paint(&mut store, egui::pos2(18.0, 20.0), egui::pos2(26.0, 20.0), 2, BrushTarget::HideRemoval);
        let keep = |store: &WatermarkRemovals, x: usize| store.layer(&key(0)).expect("a layer").keep[10 * 20 + x];
        assert_eq!((keep(&store, 2), keep(&store, 14)), (0, 0), "hidden along the line");
        // Shift pressed: the next segment shows again, only where it passes.
        stroke.paint(&mut store, egui::pos2(26.0, 20.0), egui::pos2(26.0, 20.0), 2, BrushTarget::ShowRemoval);
        assert_eq!(keep(&store, 16), 255, "the new segment shows the removal again");
        assert_eq!(keep(&store, 2), 0, "the start of the stroke stays hidden");
        let Some(HistoryEntry::Keep(changes)) = stroke.finish() else { panic!("a keep step") };
        assert_eq!(*changes[0].before, vec![255u8; 400], "the step runs from the mask before the stroke");
    }

    #[test]
    fn a_stroke_on_one_page_leaves_the_seam_halfs_other_rows() {
        let mut store = store();
        let mut stroke = BrushStroke::new(1, BrushTarget::HideRemoval);
        // Page 1 row 0 = area row 10 of the seam layer; a big brush at the page top.
        assert!(stroke.paint(&mut store, egui::pos2(20.0, 0.0), egui::pos2(20.0, 0.0), 8, BrushTarget::HideRemoval));
        let keep = &store.layer(&key(1)).expect("a layer").keep;
        assert!(keep[10 * 20 + 10] < 255, "the page-1 rows changed");
        assert!(keep[..10 * 20].iter().all(|&k| k == 255), "the page-0 rows of the area are not painted from page 1");
    }

    #[test]
    fn a_cancelled_stroke_restores_the_mask_and_a_show_stroke_brings_it_back() {
        let mut store = store();
        let mut stroke = BrushStroke::new(0, BrushTarget::HideRemoval);
        stroke.paint(&mut store, egui::pos2(15.0, 15.0), egui::pos2(25.0, 25.0), 4, BrushTarget::HideRemoval);
        assert!(store.layer(&key(0)).expect("a layer").keep.contains(&0));
        stroke.cancel(&mut store);
        assert_eq!(*store.layer(&key(0)).expect("a layer").keep, vec![255u8; 400], "cancel restores");
        store.set_keep(&key(0), Arc::new(vec![0; 400]));
        let mut show = BrushStroke::new(0, BrushTarget::ShowRemoval);
        show.paint(&mut store, egui::pos2(20.0, 20.0), egui::pos2(20.0, 20.0), 3, BrushTarget::ShowRemoval);
        assert_eq!(store.layer(&key(0)).expect("a layer").keep[10 * 20 + 10], 255);
        assert!(BrushStroke::new(0, BrushTarget::ShowRemoval).finish().is_none(), "an empty stroke records nothing");
    }
}
