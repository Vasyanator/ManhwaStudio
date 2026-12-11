/*
File: crates/ms-tab-cleaning/src/tools/watermark_templates/removal/layers_view.rs

Purpose:
How the removal layers look on the canvas: one GPU-tiled image per (copy, page part) painted over
the page and its clean, the black-and-white corner brackets around each removed copy, and one
scrollbar mark per copy in its class colour. Also the snapshot the panel and the detection marks
read (counts, failures, which copies have a layer).

Key structures:
- `PartSnapshot`: one part's pixel handles, copied out under the store lock.
- `LayersView`: the part textures (`TiledLayer`), synced for the visible pages under a per-frame
  pixel budget, painted in store order.
- `RemovalMarks`: brackets per page, scrollbar marks, the keys and templates with a layer, the
  counts and failures; rebuilt when the store revision moves.

Key functions:
- `display_image()`: one part as a straight-alpha display image (the layer `R(P)` at alpha
  `keep`).

Notes:
- The layer is an opaque cutout of the working page with the removal applied: the display pixel
  is `R(P)` at alpha `keep`, painted over page + live clean (which show `P` while the clean is
  unchanged), so the screen shows `lerp(P, R(P), keep)` — exactly what «Применить в клин» writes
  (`apply::final_pixel`, pinned by the display == apply tests). No clean is recomposed here.
- Textures are named by content (template, run, copy, page), never by an instance counter.
- A part whose layer revision moved (brush, redo, clean refresh) marks its tiles dirty before
  the sync: a tiled sync uploads only missing or dirty tiles.
- GUI thread only; `paint` runs inside `CanvasView::draw` and touches only these caches.
*/

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use eframe::egui;
use ms_watermark::{PxRect, RemovalPatch, TemplateId};

use super::super::super::base::ToolScrollMark;
use super::super::super::tiled_layer::TiledLayer;
use super::super::marks;
use crate::watermark_detections::CopyPlacement;
use crate::watermark_removals::{self as removals, CopyInputs, CopyKey, FailedCopy, RemovalLayer, SharedWatermarkRemovals, WatermarkRemovals};

/// Most part pixels turned into display images per frame; the rest wait (repaint requested). A
/// part is the unit: one larger than the budget is still built alone in one frame. That is
/// bounded in practice: a part is at most one template window (≤ `MAX_FRAME_SIDE` per side) plus
/// `REMOVAL_MARGIN` on each side.
const DISPLAY_PX_PER_FRAME: usize = 16 * 1024 * 1024;

/// One part's pixel handles (no pixel is copied under the lock).
pub(super) struct PartSnapshot {
    pub(super) key: CopyKey,
    pub(super) page_idx: usize,
    pub(super) page_size: [u32; 2],
    pub(super) rect: PxRect,
    pub(super) area_row0: u32,
    pub(super) area_w: u32,
    pub(super) revision: u64,
    pub(super) patch: Arc<RemovalPatch>,
    pub(super) keep: Arc<Vec<u8>>,
    /// The layer's inputs (the apply reads the working page `P` and the clean it was made from).
    pub(super) inputs: Arc<CopyInputs>,
}

impl PartSnapshot {
    /// Every part of `layer` (handles only).
    pub(super) fn of(layer: &RemovalLayer) -> impl Iterator<Item = Self> + '_ {
        layer.parts.iter().map(|part| Self {
            key: layer.key.clone(),
            page_idx: part.page_idx,
            page_size: part.page_size,
            rect: part.rect,
            area_row0: part.area_row0,
            area_w: layer.area_size[0],
            revision: layer.revision,
            patch: Arc::clone(&layer.patch),
            keep: Arc::clone(&layer.keep),
            inputs: Arc::clone(&layer.inputs),
        })
    }
}

/// The part as a display image (`rect` size, straight colour): a written pixel with `keep > 0`
/// is `R(P)` at alpha `keep`, every other pixel transparent.
pub(super) fn display_image(part: &PartSnapshot) -> egui::ColorImage {
    let (Ok(w), Ok(h)) = (usize::try_from(part.rect.w), usize::try_from(part.rect.h)) else {
        return egui::ColorImage::filled([0, 0], egui::Color32::TRANSPARENT);
    };
    let mut image = egui::ColorImage::filled([w, h], egui::Color32::TRANSPARENT);
    for (ry, row) in (0u32..).zip(image.pixels.chunks_mut(w.max(1))) {
        let ay = part.area_row0 + ry;
        for (ax, pixel) in (0u32..).zip(row.iter_mut()) {
            let Ok(index) = usize::try_from(u64::from(ay) * u64::from(part.area_w) + u64::from(ax)) else { continue };
            let keep = part.keep.get(index).copied().unwrap_or(0);
            if keep == 0 || !part.patch.written.get(index).copied().unwrap_or(false) {
                continue;
            }
            let Some(restored) = part.patch.restored.get_pixel_checked(ax, ay) else { continue };
            let [r, g, b] = restored.0;
            *pixel = egui::Color32::from_rgba_unmultiplied(r, g, b, keep);
        }
    }
    image
}

/// One part's texture.
struct PartTexture {
    revision: u64,
    page_size: [u32; 2],
    rect: PxRect,
    tiles: TiledLayer,
}

/// The parts' textures, synced for the visible pages.
#[derive(Default)]
pub(super) struct LayersView {
    textures: HashMap<(CopyKey, usize), PartTexture>,
    /// Paint order: (key, page) in store order (a later layer paints over an earlier one).
    order: Vec<(CopyKey, usize)>,
    /// What the last complete sync saw: store revision and visible pages (`None` = owed).
    synced: Option<(u64, Vec<usize>)>,
}

impl LayersView {
    /// Uploads the parts on the `visible` pages whose texture is missing or stale and drops the
    /// textures of parts gone from the store or on no page of `retain`. At most
    /// `DISPLAY_PX_PER_FRAME` part pixels are built per call, except that the first part is always
    /// built (see the constant). Returns whether
    /// parts still wait (the caller repaints).
    pub(super) fn sync(&mut self, ctx: &egui::Context, shared: &SharedWatermarkRemovals, visible: &HashSet<usize>, retain: &HashSet<usize>) -> bool {
        let mut visible_sorted: Vec<usize> = visible.iter().copied().collect();
        visible_sorted.sort_unstable();
        let (revision, stale) = {
            let store = removals::lock(shared);
            if self.synced.as_ref().is_some_and(|(revision, pages)| *revision == store.revision() && *pages == visible_sorted) {
                return false;
            }
            self.order.clear();
            let mut stale = Vec::new();
            for layer in store.layers() {
                for part in PartSnapshot::of(layer) {
                    let id = (part.key.clone(), part.page_idx);
                    if !retain.contains(&part.page_idx) && !visible.contains(&part.page_idx) {
                        continue;
                    }
                    self.order.push(id.clone());
                    let current = self.textures.get(&id).is_some_and(|texture| texture.revision == part.revision);
                    if visible.contains(&part.page_idx) && !current {
                        stale.push(part);
                    }
                }
            }
            (store.revision(), stale)
        };
        let live: HashSet<&(CopyKey, usize)> = self.order.iter().collect();
        self.textures.retain(|id, _| live.contains(id));
        let mut budget = DISPLAY_PX_PER_FRAME;
        let mut pending = false;
        for (n, part) in stale.into_iter().enumerate() {
            let pixels = usize::try_from(u64::from(part.rect.w) * u64::from(part.rect.h)).unwrap_or(usize::MAX);
            if n > 0 && pixels > budget {
                pending = true;
                continue;
            }
            budget = budget.saturating_sub(pixels);
            let image = display_image(&part);
            let id = (part.key.clone(), part.page_idx);
            let texture = self.textures.entry(id).or_insert_with(|| PartTexture {
                revision: 0,
                page_size: part.page_size,
                rect: part.rect,
                tiles: TiledLayer::new(texture_name(&part.key, part.page_idx), egui::TextureOptions::LINEAR),
            });
            // A sync uploads only tiles not resident yet or marked dirty: a part whose pixels
            // changed (brush, redo, clean refresh) must mark its tiles, or the GPU keeps the old ones.
            texture.tiles.image.mark_all_dirty();
            texture.tiles.sync_image(ctx, &image, || format!("watermark removal layer of copy {} on page {}", part.key.copy_id, part.page_idx));
            texture.revision = part.revision;
            texture.page_size = part.page_size;
            texture.rect = part.rect;
        }
        self.synced = (!pending).then_some((revision, visible_sorted));
        pending
    }

    /// Paints the part textures of page `page_idx` shown in `image_rect`, in store order.
    pub(super) fn paint(&mut self, painter: &egui::Painter, page_idx: usize, image_rect: egui::Rect) {
        for id in self.order.iter().filter(|(_, page)| *page == page_idx) {
            let Some(texture) = self.textures.get_mut(id) else { continue };
            if let Some(screen) = marks::mark_screen_rect(image_rect, texture.page_size, texture.rect) {
                texture.tiles.paint(painter, screen);
            }
        }
    }

    /// Drops every texture (the layers were discarded); the next sync rebuilds what exists.
    pub(super) fn clear(&mut self) {
        self.textures.clear();
        self.order.clear();
        self.synced = None;
    }
}

/// The texture name of a part: its copy and page (content identity, stable across instances).
fn texture_name(key: &CopyKey, page_idx: usize) -> String {
    format!("wm_removal:{}:{}:{}:{page_idx}", key.template_id.as_str(), key.run_serial, key.copy_id)
}

/// Corner brackets of one copy on one page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Bracket {
    /// The copy's window on this page, decoded px.
    pub(super) rect: PxRect,
    pub(super) page_size: [u32; 2],
    /// Whether the window's top corners lie on this page (a seam copy's lower half has none).
    pub(super) top: bool,
    /// Whether the window's bottom corners lie on this page.
    pub(super) bottom: bool,
}

/// The brackets of `layer` on each page it still has a part on.
pub(super) fn brackets_of(layer: &RemovalLayer) -> Vec<(usize, Bracket)> {
    let window = layer.window;
    let [page_w, page_h] = layer.page_size;
    let width = window.w.min(page_w.saturating_sub(window.x));
    let window_bottom = window.y.saturating_add(window.h);
    let mut out = Vec::new();
    for part in &layer.parts {
        if part.page_idx == layer.page_idx {
            let h = window.h.min(page_h.saturating_sub(window.y));
            if width > 0 && h > 0 {
                out.push((part.page_idx, Bracket { rect: PxRect { w: width, h, ..window }, page_size: layer.page_size, top: true, bottom: window_bottom <= page_h }));
            }
        } else {
            let h = window_bottom.saturating_sub(page_h).min(part.page_size[1]);
            if width > 0 && h > 0 {
                out.push((part.page_idx, Bracket { rect: PxRect { x: window.x, y: 0, w: width, h }, page_size: part.page_size, top: false, bottom: true }));
            }
        }
    }
    out
}

/// The layers as ready marks and the panel's summary; rebuilt only when the store revision moved.
#[derive(Default)]
pub(in crate::tools::watermark_templates) struct RemovalMarks {
    revision: Option<u64>,
    brackets: HashMap<usize, Vec<Bracket>>,
    scroll: Vec<ToolScrollMark>,
    keys: HashSet<CopyKey>,
    templates: HashSet<TemplateId>,
    counts: [usize; 3],
    pages: usize,
    failed: Vec<FailedCopy>,
}

impl RemovalMarks {
    /// Rebuilds from the store when its revision moved; returns whether it did. The lock is held
    /// while the marks are built (O(layers) plain values; only after a change).
    pub(super) fn refresh(&mut self, shared: &SharedWatermarkRemovals) -> bool {
        let store = removals::lock(shared);
        if self.revision == Some(store.revision()) {
            return false;
        }
        self.rebuild(&store);
        true
    }

    fn rebuild(&mut self, store: &WatermarkRemovals) {
        self.revision = Some(store.revision());
        self.brackets.clear();
        self.scroll.clear();
        self.keys.clear();
        self.templates.clear();
        for layer in store.layers() {
            for (page, bracket) in brackets_of(layer) {
                self.brackets.entry(page).or_default().push(bracket);
            }
            let placement = CopyPlacement { page_idx: layer.page_idx, page_size: layer.page_size, window: layer.window, confidence_percent: 0 };
            if let Some(v) = placement.centre_fraction() {
                self.scroll.push(ToolScrollMark { page_idx: layer.page_idx, v, colour: layer.class().colour() });
            }
            self.keys.insert(layer.key.clone());
            self.templates.insert(layer.key.template_id.clone());
        }
        self.counts = store.counts();
        self.pages = store.pages().len();
        self.failed = store.failed().to_vec();
    }

    /// The store revision the marks show (`None` before the first refresh).
    pub(in crate::tools::watermark_templates) fn revision(&self) -> Option<u64> {
        self.revision
    }

    /// The brackets of page `page_idx`.
    pub(super) fn brackets(&self, page_idx: usize) -> &[Bracket] {
        self.brackets.get(&page_idx).map_or(&[], Vec::as_slice)
    }

    /// One scrollbar mark per layer.
    pub(super) fn scroll(&self) -> &[ToolScrollMark] {
        &self.scroll
    }

    /// The copies that have a layer.
    pub(in crate::tools::watermark_templates) fn keys(&self) -> &HashSet<CopyKey> {
        &self.keys
    }

    /// The templates some layer belongs to.
    pub(in crate::tools::watermark_templates) fn templates(&self) -> &HashSet<TemplateId> {
        &self.templates
    }

    /// Layers per class (`RemovalClass::index`).
    pub(super) fn counts(&self) -> [usize; 3] {
        self.counts
    }

    /// Pages holding some layer part.
    pub(super) fn pages(&self) -> usize {
        self.pages
    }

    /// The last run's failures.
    pub(super) fn failed(&self) -> &[FailedCopy] {
        &self.failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watermark_removals::tests::{key, layer};
    use crate::watermark_removals::{RemovalClass, WatermarkRemovals};
    use image::RgbaImage;

    fn rect(x: u32, y: u32, w: u32, h: u32) -> PxRect {
        PxRect { x, y, w, h }
    }

    #[test]
    fn a_seam_copy_has_its_top_corners_on_its_page_and_its_bottom_ones_below() {
        let mut seam = layer(key(0), RemovalClass::Textured, [32, 24], &[(0, rect(24, 88, 32, 12)), (1, rect(24, 0, 32, 12))], [1, 1, 1]);
        seam.window = rect(30, 94, 20, 12);
        let brackets = brackets_of(&seam);
        assert_eq!(brackets.len(), 2);
        assert_eq!(brackets[0], (0, Bracket { rect: rect(30, 94, 20, 6), page_size: [100, 100], top: true, bottom: false }));
        assert_eq!(brackets[1], (1, Bracket { rect: rect(30, 0, 20, 6), page_size: [100, 100], top: false, bottom: true }));
        // Its page-0 part applied: only the lower half remains.
        seam.parts.remove(0);
        assert_eq!(brackets_of(&seam).len(), 1);
        let inside = layer(key(1), RemovalClass::Uniform, [4, 4], &[(2, rect(10, 10, 4, 4))], [1, 1, 1]);
        assert_eq!(brackets_of(&inside), [(2, Bracket { rect: rect(10, 10, 4, 4), page_size: [100, 100], top: true, bottom: true })]);
    }

    #[test]
    fn the_marks_carry_one_scroll_mark_per_copy_in_its_class_colour() {
        let shared = WatermarkRemovals::shared();
        let mut marks = RemovalMarks::default();
        assert!(marks.refresh(&shared));
        assert!(!marks.refresh(&shared), "nothing changed");
        removals::lock(&shared).append(
            vec![
                layer(key(0), RemovalClass::Uniform, [4, 4], &[(0, rect(0, 48, 4, 4))], [1, 1, 1]),
                layer(key(1), RemovalClass::TexturedCut, [4, 4], &[(3, rect(0, 0, 4, 4))], [1, 1, 1]),
            ],
            Vec::new(),
        );
        assert!(marks.refresh(&shared));
        let colours: Vec<_> = marks.scroll().iter().map(|mark| (mark.page_idx, mark.colour)).collect();
        assert_eq!(colours, [(0, ms_theme::canvas::WM_REMOVED_UNIFORM), (3, ms_theme::canvas::WM_REMOVED_CUT)]);
        assert!((marks.scroll()[0].v - 0.5).abs() < 1e-4, "window centre on its page");
        assert!(marks.keys().contains(&key(1)));
        assert_eq!(marks.counts(), [1, 0, 1]);
        assert_eq!(marks.pages(), 2);
        assert_eq!(marks.brackets(3).len(), 1);
    }

    /// Upload deltas queued for every part texture of `view` (cleared afterwards: no painter
    /// applies them here).
    fn queued(ctx: &egui::Context, view: &LayersView) -> usize {
        let mut delta = ctx.tex_manager().write().take_delta();
        let mut count = 0;
        for texture in view.textures.values() {
            let Some(tiled) = texture.tiles.image.texture() else { continue };
            count += (0..tiled.grid().len()).filter(|&index| tiled.texture(index).is_some_and(|handle| delta.set.contains_key(&handle.id()))).count();
        }
        delta.clear();
        count
    }

    /// A part whose layer changed (here its keep mask, as the brush does) is re-uploaded; an
    /// unchanged store uploads nothing.
    #[test]
    fn a_changed_part_re_uploads_and_an_unchanged_one_does_not() {
        let ctx = egui::Context::default();
        let shared = WatermarkRemovals::shared();
        removals::lock(&shared).append(vec![layer(key(0), RemovalClass::Textured, [8, 8], &[(0, rect(0, 0, 8, 8))], [1, 1, 1])], Vec::new());
        let pages: HashSet<usize> = [0].into();
        let mut view = LayersView::default();
        assert!(!view.sync(&ctx, &shared, &pages, &pages), "nothing waits");
        assert_eq!(queued(&ctx, &view), 1, "the first sync uploads the part");
        removals::lock(&shared).set_keep(&key(0), Arc::new(vec![0; 64]));
        view.sync(&ctx, &shared, &pages, &pages);
        assert_eq!(queued(&ctx, &view), 1, "a changed layer re-uploads its tiles");
        view.sync(&ctx, &shared, &pages, &pages);
        assert_eq!(queued(&ctx, &view), 0, "nothing changed: nothing uploaded");
    }

    #[test]
    fn the_display_image_shows_written_kept_pixels_only() {
        let mut part = layer(key(0), RemovalClass::Textured, [2, 4], &[(0, rect(0, 0, 2, 2)), (1, rect(0, 0, 2, 2))], [100, 150, 200]);
        let mut written = vec![true; 8];
        written[2] = false; // area (0, 1)
        let mut keep = vec![255u8; 8];
        keep[5] = 0; // area (1, 2)
        keep[6] = 128; // area (0, 3)
        part.patch = Arc::new(RemovalPatch { restored: part.patch.restored.clone(), written });
        part.keep = Arc::new(keep);
        let snapshots: Vec<PartSnapshot> = PartSnapshot::of(&part).collect();
        let top = display_image(&snapshots[0]);
        assert_eq!(top.pixels[0], egui::Color32::from_rgb(100, 150, 200));
        assert_eq!(top.pixels[2], egui::Color32::TRANSPARENT, "not written");
        let bottom = display_image(&snapshots[1]);
        assert_eq!(bottom.pixels[1], egui::Color32::TRANSPARENT, "keep 0");
        assert_eq!(bottom.pixels[2], egui::Color32::from_rgba_unmultiplied(100, 150, 200, 128), "partial keep: alpha");
        assert_eq!(bottom.pixels[3], egui::Color32::from_rgb(100, 150, 200), "no clean on top: the clean is inside P");
    }

    /// The real display (`display_image` drawn over page + clean) and the real apply
    /// (`compose_chunk` over the page) agree: the job's `P` per column is the source with no
    /// clean, a translucent clean, an opaque clean; per row keep 255, 128, 0.
    #[test]
    fn display_and_apply_agree_for_every_clean_and_keep() {
        let source_px = [120u8, 90, 60];
        let restored_px = [200u8, 180, 160];
        let clean = RgbaImage::from_fn(3, 3, |x, _| match x {
            0 => image::Rgba([0, 0, 0, 0]),
            1 => image::Rgba([10, 200, 10, 100]),
            _ => image::Rgba([255, 255, 255, 255]),
        });
        let mut page = image::RgbImage::from_pixel(3, 3, image::Rgb(source_px));
        for (pixel, cover) in page.pixels_mut().zip(clean.pixels()) {
            let [r, g, b, _] = ms_raster::straight_over_pixel([pixel[0], pixel[1], pixel[2], 255], cover.0);
            *pixel = image::Rgb([r, g, b]);
        }
        let mut part = layer(key(0), RemovalClass::Textured, [3, 3], &[(0, rect(0, 0, 3, 3))], restored_px);
        part.inputs = Arc::new(CopyInputs { template: Arc::clone(&part.inputs.template), page, clean: Some(clean.clone()), window: [0, 0] });
        part.keep = Arc::new([255u8, 255, 255, 128, 128, 128, 0, 0, 0].to_vec());
        let snapshot = PartSnapshot::of(&part).next().expect("one part");
        let display = display_image(&snapshot);
        let overlay = egui::ColorImage::from_rgba_unmultiplied([3, 3], clean.as_raw());
        let pixels = super::super::apply::PartPixels { rect: snapshot.rect, area_row0: 0, area_w: 3, restored: &snapshot.patch.restored, written: &snapshot.patch.written, keep: &snapshot.keep, page: &snapshot.inputs.page };
        assert!(!super::super::apply::part_clean_moved(&pixels, snapshot.inputs.clean.as_ref(), Some(&overlay)), "the live clean is the job's");
        let applied = super::super::apply::compose_chunk(Some(&overlay), snapshot.rect, &[pixels]);
        let over = |base: [f32; 3], top: egui::Color32| -> [f32; 3] {
            let [r, g, b, a] = top.to_srgba_unmultiplied();
            let a = f32::from(a) / 255.0;
            [f32::from(r) * a + base[0] * (1.0 - a), f32::from(g) * a + base[1] * (1.0 - a), f32::from(b) * a + base[2] * (1.0 - a)]
        };
        let source = source_px.map(f32::from);
        for (i, (&shown, &written)) in display.pixels.iter().zip(&applied.pixels).enumerate() {
            let on_screen = over(over(source, overlay.pixels[i]), shown);
            let after_apply = over(source, written);
            for c in 0..3 {
                assert!((on_screen[c] - after_apply[c]).abs() <= 2.0, "pixel {i}: display {on_screen:?} vs applied {after_apply:?}");
            }
        }
        assert_eq!(applied.pixels[2], egui::Color32::from_rgb(200, 180, 160), "keep 255 under an opaque clean: the restore, no clean on top");
        assert_eq!(applied.pixels[8], overlay.pixels[8], "keep 0: the overlay pixel is untouched");
    }
}
