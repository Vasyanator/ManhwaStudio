/*
File: crates/ms-tab-cleaning/src/watermark_removals.rs

Purpose:
The Cleaning tab's in-memory REMOVAL LAYERS of the «Водяные знаки» tool: for every found copy
the user removed («Удалить знаки») one layer: an opaque cutout of the copy's area of the WORKING
PAGE `P` (the clean over the source, taken at removal time) with the removal applied (`R(P)` on
written pixels), drawn at alpha `keep` over the page until «Применить в клин» writes it into the clean layer (or «Отменить удаление»
drops it). Owned by the tab (`CleaningTabState::default` creates it beside `WatermarkDetections`
and hands it to the watermark tool).

Key structures:
- `CopyKey`: a copy's address in `WatermarkDetections` (template, run serial, copy id).
- `RemovalClass`: the UI class of a removed copy (uniform / textured / textured and cut).
- `CutState`: whether a removed copy's mark counts as cut (as classified, or cleared by the user
  with «Обработать как необрезанный»).
- `AreaPart`: one page's share of a copy's area (a seam copy has two).
- `CopyInputs`: what a removal of the copy needs again (template, the area's working page, the
  clean it was made from, window origin).
- `RemovalLayer`: one removed copy: class, parameters, parts, restored pixels, keep mask.
- `FailedCopy` / `RemovalFailure`: a copy the removal could not process, and why.
- `WatermarkRemovals`: the layers (store order = paint and apply order: a later layer wins on
  overlap), the last run's failures, a revision.

Notes:
- Nothing is persisted (user decision): the layers live as long as the tab instance, so a chapter
  switch, a page op (the studio rebuilds the tab) or a restart drops them. Known gap, see
  `tools/watermark_templates/removal/MODULE_README.md`.
- Area coordinates: the copy's window grown by `REMOVAL_MARGIN`, clipped to its page; a seam copy
  stacks the next page's rows under its own (`AreaPart::area_row0`). Page coordinates are DECODED
  page pixels.
- Pixel buffers are `Arc`s, so the GUI thread copies a layer's handles out under the lock and
  builds display images or apply chunks without it. The lock is taken only on the GUI thread and
  only briefly.
*/

use std::collections::{BTreeSet, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use image::{RgbImage, RgbaImage};
use ms_watermark::{Classification, CopyClass, PxRect, RemovalError, RemovalParams, RemovalPatch, Template, TemplateId};

/// The handle the tab hands to the watermark tool.
pub(crate) type SharedWatermarkRemovals = Arc<Mutex<WatermarkRemovals>>;

/// Locks `shared`. A poisoned lock is recovered: every change is one call that replaces whole
/// values (a layer, a list), so a panic elsewhere cannot leave a layer half-written.
pub(crate) fn lock(shared: &SharedWatermarkRemovals) -> MutexGuard<'_, WatermarkRemovals> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A found copy's address in `WatermarkDetections`: unique per stored run (`run_serial`), stable
/// for the run's lifetime (`copy_id`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct CopyKey {
    pub(crate) template_id: TemplateId,
    pub(crate) run_serial: u64,
    pub(crate) copy_id: u32,
}

/// The UI class of a removed copy (its scrollbar colour and panel count).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemovalClass {
    /// Uniform surroundings (cut or not): a plain fill by default.
    Uniform,
    /// Non-uniform surroundings, mark not cut.
    Textured,
    /// Non-uniform surroundings and the mark counts as cut (`CutState::is_cut`).
    TexturedCut,
}

impl RemovalClass {
    /// Every class, in panel order (`WatermarkRemovals::counts` indexes by it).
    pub(crate) const ALL: [Self; 3] = [Self::Uniform, Self::Textured, Self::TexturedCut];

    /// The class of a copy with `surroundings` whose mark counts as cut or not (`cut`).
    pub(crate) fn of(surroundings: CopyClass, cut: CutState) -> Self {
        match (surroundings, cut.is_cut()) {
            (CopyClass::Uniform, _) => Self::Uniform,
            (CopyClass::Textured, false) => Self::Textured,
            (CopyClass::Textured, true) => Self::TexturedCut,
        }
    }

    /// Position in `ALL`.
    pub(crate) fn index(self) -> usize {
        match self {
            Self::Uniform => 0,
            Self::Textured => 1,
            Self::TexturedCut => 2,
        }
    }

    /// The default parameters of a copy of this class (`RemovalParams::default_for` of the engine
    /// class it came from: fill for a uniform copy, inversion otherwise).
    pub(crate) fn default_params(self) -> RemovalParams {
        match self {
            Self::Uniform => RemovalParams::default_for(CopyClass::Uniform),
            Self::Textured | Self::TexturedCut => RemovalParams::default_for(CopyClass::Textured),
        }
    }

    /// The semantic canvas colour of the class (scrollbar mark, panel swatch).
    pub(crate) fn colour(self) -> eframe::egui::Color32 {
        match self {
            Self::Uniform => ms_theme::canvas::WM_REMOVED_UNIFORM,
            Self::Textured => ms_theme::canvas::WM_REMOVED_TEXTURED,
            Self::TexturedCut => ms_theme::canvas::WM_REMOVED_CUT,
        }
    }
}

/// Whether a removed copy's mark counts as cut. The flag drives only the UI class (scrollbar
/// colour, panel counts, the selected-copy line); it never changes pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CutState {
    /// The engine classified the mark as whole.
    Whole,
    /// The engine classified the mark as cut (`ms_watermark::classify`: the clean visibly covers
    /// part of it, or it reaches past its page).
    Cut,
    /// Classified as cut, but the user chose «Обработать как необрезанный»: counts as whole;
    /// «Обработать как обрезанный» returns it to `Cut`.
    ClearedByUser,
}

impl CutState {
    /// The state of a fresh classification.
    pub(crate) fn of(classification: &Classification) -> Self {
        if classification.cut { Self::Cut } else { Self::Whole }
    }

    /// Whether the mark counts as cut now.
    pub(crate) fn is_cut(self) -> bool {
        match self {
            Self::Cut => true,
            Self::Whole | Self::ClearedByUser => false,
        }
    }
}

/// One page's share of a copy's area: area rows `area_row0 .. area_row0 + rect.h` lie at `rect`
/// (page px) of page `page_idx`. Invariant: `rect` lies inside `page_size`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AreaPart {
    /// Canvas page index (`Page::idx`).
    pub(crate) page_idx: usize,
    /// `[width, height]` of the decoded page the part was cut from.
    pub(crate) page_size: [u32; 2],
    /// The part on its page, decoded page px.
    pub(crate) rect: PxRect,
    /// The area row of the part's first row.
    pub(crate) area_row0: u32,
    /// The page's clean held real pixels when the removal loaded it (a pixel with alpha > 0, or a
    /// clean of another size). «Применить в клин» refuses such a page while neither the canvas
    /// nor the model holds its clean (writing would replace the clean file with the patches alone).
    pub(crate) clean_pixels: bool,
}

/// What a later removal of the copy needs again (immutable; shared by the layer).
pub(crate) struct CopyInputs {
    /// The exact template the copy was found with (a parameter redo removes with it again).
    pub(crate) template: Arc<Template>,
    /// The area's WORKING PAGE `P`: the clean over the source at removal time
    /// (`ms_raster::straight_over_pixel`, as detection composites). A redo removes from it again,
    /// and «Применить в клин» writes `lerp(P, R(P), keep)`.
    pub(crate) page: RgbImage,
    /// The straight clean `P` was made from, area coordinates (`None`: the area had no clean).
    /// «Применить в клин» refuses the copy when the live clean differs from it on a shown pixel
    /// (the user edited the clean since: writing the stale `P` would undo that edit).
    pub(crate) clean: Option<RgbaImage>,
    /// The detected window origin in area coordinates.
    pub(crate) window: [u32; 2],
}

impl fmt::Debug for CopyInputs {
    /// Sizes only (`Template` has no `Debug`; pixels are not printed).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CopyInputs").field("page", &self.page.dimensions()).field("clean", &self.clean.as_ref().map(RgbaImage::dimensions)).field("window", &self.window).finish_non_exhaustive()
    }
}

/// One removed copy, shown over its page(s) until applied or discarded.
#[derive(Debug)]
pub(crate) struct RemovalLayer {
    pub(crate) key: CopyKey,
    /// Canvas page index of the copy's own page.
    pub(crate) page_idx: usize,
    /// `[width, height]` of the copy's own decoded page.
    pub(crate) page_size: [u32; 2],
    /// The full detected window on its own page, decoded px (it may reach past the page bottom
    /// into the next page).
    pub(crate) window: PxRect,
    /// The engine's surroundings class (fixed at removal time).
    pub(crate) surroundings: CopyClass,
    /// Whether the mark counts as cut (the classification, or the user's override).
    pub(crate) cut: CutState,
    /// The parameters `patch` was made with (the per-copy editor shows and edits them).
    pub(crate) params: RemovalParams,
    pub(crate) inputs: Arc<CopyInputs>,
    /// `[width, height]` of the area.
    pub(crate) area_size: [u32; 2],
    /// The area on its page(s), 1..=2 entries in page order (an applied page's part is removed).
    pub(crate) parts: Vec<AreaPart>,
    /// Restored working-page pixels `R(P)` and the written set, area coordinates.
    pub(crate) patch: Arc<RemovalPatch>,
    /// Per area pixel: the layer's alpha, 255 = the removal is shown, 0 = the original `P` (the
    /// removal brush edits it;
    /// only `patch.written` pixels are ever shown, so the brush may paint any pixel and a later
    /// parameter redo that writes more pixels keeps the user's mask).
    pub(crate) keep: Arc<Vec<u8>>,
    /// Moves on any change to `patch`, `keep` or `parts` (display caches compare it;
    /// a `cut` change moves only the store revision: no pixel changes).
    pub(crate) revision: u64,
}

impl RemovalLayer {
    /// The UI class: the surroundings with the current cut state.
    pub(crate) fn class(&self) -> RemovalClass {
        RemovalClass::of(self.surroundings, self.cut)
    }
}

/// Why a copy could not be removed. Display texts are diagnostic (logs); the panel localizes.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RemovalFailure {
    /// The copy's page could not be decoded (the decoder's message).
    PageUnreadable(String),
    /// The page decodes to another size than the one the copy was found on.
    PageChanged { recorded: [u32; 2], decoded: [u32; 2] },
    /// The page under a seam copy could not be decoded.
    NextPageUnreadable { page_idx: usize, error: String },
    /// The page under a seam copy has another width than the copy's page.
    NextPageWidth { page_idx: usize, width: u32, expected: u32 },
    /// The run's memory budget for area buffers was used up.
    MemoryBudget,
    /// The engine refused the copy.
    Engine(RemovalError),
}

impl fmt::Display for RemovalFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PageUnreadable(error) => write!(f, "page unreadable: {error}"),
            Self::PageChanged { recorded, decoded } => write!(f, "page changed: found on {}x{}, now {}x{}", recorded[0], recorded[1], decoded[0], decoded[1]),
            Self::NextPageUnreadable { page_idx, error } => write!(f, "next page {page_idx} unreadable: {error}"),
            Self::NextPageWidth { page_idx, width, expected } => write!(f, "next page {page_idx} is {width} px wide, expected {expected}"),
            Self::MemoryBudget => write!(f, "removal memory budget used up"),
            Self::Engine(error) => write!(f, "engine: {error}"),
        }
    }
}

/// A copy the last removal run could not process.
#[derive(Debug, Clone)]
pub(crate) struct FailedCopy {
    /// The copy's own page.
    pub(crate) page_idx: usize,
    pub(crate) reason: RemovalFailure,
}

/// The tab's removal layers and the last run's failures.
#[derive(Debug, Default)]
pub(crate) struct WatermarkRemovals {
    layers: Vec<RemovalLayer>,
    failed: Vec<FailedCopy>,
    /// Moves on every change; also the source of layer revisions (so they never repeat).
    revision: u64,
}

impl WatermarkRemovals {
    /// A new empty store behind the shared handle.
    pub(crate) fn shared() -> SharedWatermarkRemovals {
        Arc::new(Mutex::new(Self::default()))
    }

    /// Moves on every change: a reader caching something derived rebuilds it when this moved.
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    /// Every layer, in store order (paint and apply order: a later layer wins on overlap).
    pub(crate) fn layers(&self) -> &[RemovalLayer] {
        &self.layers
    }

    /// The last run's failed copies.
    pub(crate) fn failed(&self) -> &[FailedCopy] {
        &self.failed
    }

    /// How many layers per `RemovalClass` (indexed by `RemovalClass::index`).
    pub(crate) fn counts(&self) -> [usize; 3] {
        let mut counts = [0; 3];
        for layer in &self.layers {
            counts[layer.class().index()] += 1;
        }
        counts
    }

    /// Whether any layer belongs to a copy of template `id` (its re-detection and «Очистить
    /// результаты» are refused then: either would orphan the layers' copies).
    pub(crate) fn has_template(&self, id: &TemplateId) -> bool {
        self.layers.iter().any(|layer| &layer.key.template_id == id)
    }

    /// Every page some layer part lies on, ascending.
    pub(crate) fn pages(&self) -> BTreeSet<usize> {
        self.layers.iter().flat_map(|layer| layer.parts.iter().map(|part| part.page_idx)).collect()
    }

    fn bump(&mut self) -> u64 {
        self.revision += 1;
        self.revision
    }

    /// Adds a run's `layers` after the existing ones (a layer of an already stored key replaces
    /// it in place) and makes `failed` the shown failures. Each added layer gets a fresh revision.
    pub(crate) fn append(&mut self, layers: Vec<RemovalLayer>, failed: Vec<FailedCopy>) {
        for mut layer in layers {
            layer.revision = self.bump();
            match self.layers.iter_mut().find(|old| old.key == layer.key) {
                Some(old) => *old = layer,
                None => self.layers.push(layer),
            }
        }
        self.failed = failed;
        self.bump();
    }

    /// The layer of `key`, if it exists.
    pub(crate) fn layer(&self, key: &CopyKey) -> Option<&RemovalLayer> {
        self.layers.iter().find(|layer| &layer.key == key)
    }

    /// Replaces the keep mask of layer `key` (brush stroke, local undo / redo) and moves its
    /// revision. `false` (nothing changed) when no such layer exists or `keep` is not one value
    /// per area pixel.
    pub(crate) fn set_keep(&mut self, key: &CopyKey, keep: Arc<Vec<u8>>) -> bool {
        let revision = self.revision + 1;
        let Some(layer) = self.layers.iter_mut().find(|layer| &layer.key == key) else {
            return false;
        };
        if keep.len() != layer.keep.len() {
            return false;
        }
        layer.keep = keep;
        layer.revision = revision;
        self.revision = revision;
        true
    }

    /// Replaces the parameters and the restored pixels of layer `key` (a parameter redo, its local
    /// undo / redo); the keep mask is kept. `false` (nothing changed) when no such layer exists or
    /// `patch` does not cover the layer's area.
    pub(crate) fn set_patch(&mut self, key: &CopyKey, params: RemovalParams, patch: Arc<RemovalPatch>) -> bool {
        let revision = self.revision + 1;
        let Some(layer) = self.layers.iter_mut().find(|layer| &layer.key == key) else {
            return false;
        };
        if patch.restored.dimensions() != (layer.area_size[0], layer.area_size[1]) || patch.written.len() != layer.keep.len() {
            return false;
        }
        layer.params = params;
        layer.patch = patch;
        layer.revision = revision;
        self.revision = revision;
        true
    }

    /// Sets whether layer `key`'s mark counts as cut («Обработать как необрезанный» /
    /// «… как обрезанный», their local undo / redo) and moves the store revision (the marks and
    /// counts follow it; the layer revision stays: no pixel changes). `false` (nothing changed)
    /// when no such layer exists or it already holds `cut`.
    pub(crate) fn set_cut(&mut self, key: &CopyKey, cut: CutState) -> bool {
        let Some(layer) = self.layers.iter_mut().find(|layer| &layer.key == key) else {
            return false;
        };
        if layer.cut == cut {
            return false;
        }
        layer.cut = cut;
        self.bump();
        true
    }

    /// Drops every part on page `page_idx` (that page was applied) except those of the layers in
    /// `kept` (copies the apply left out, e.g. a seam copy whose other page was refused); a layer
    /// left without parts is dropped. Returns the keys of the layers dropped that way (fully
    /// applied copies).
    pub(crate) fn remove_page_parts(&mut self, page_idx: usize, kept: &HashSet<CopyKey>) -> Vec<CopyKey> {
        let mut changed = false;
        let mut applied = Vec::new();
        let revision = self.revision + 1;
        self.layers.retain_mut(|layer| {
            if kept.contains(&layer.key) {
                return true;
            }
            let before = layer.parts.len();
            layer.parts.retain(|part| part.page_idx != page_idx);
            if layer.parts.len() == before {
                return true;
            }
            changed = true;
            layer.revision = revision;
            if layer.parts.is_empty() {
                applied.push(layer.key.clone());
                false
            } else {
                true
            }
        });
        if changed {
            self.revision = revision;
        }
        applied
    }

    /// Drops every layer and failure («Отменить удаление»).
    pub(crate) fn clear(&mut self) {
        if !self.layers.is_empty() || !self.failed.is_empty() {
            self.layers.clear();
            self.failed.clear();
            self.bump();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const ID_A: &str = "0123456789abcdef0123456789abcdef";

    /// The key of copy `copy_id` of run 1 of template `ID_A`.
    pub(crate) fn key(copy_id: u32) -> CopyKey {
        CopyKey { template_id: TemplateId::parse(ID_A).expect("a valid id"), run_serial: 1, copy_id }
    }

    /// A layer of `class` whose `area_size` area lies at `rects` (one part per `(page, rect)`,
    /// stacked), every pixel written with `restored`, keep 255, no clean.
    pub(crate) fn layer(key: CopyKey, class: RemovalClass, area_size: [u32; 2], rects: &[(usize, PxRect)], restored: [u8; 3]) -> RemovalLayer {
        let (copy_class, cut) = match class {
            RemovalClass::Uniform => (CopyClass::Uniform, CutState::Whole),
            RemovalClass::Textured => (CopyClass::Textured, CutState::Whole),
            RemovalClass::TexturedCut => (CopyClass::Textured, CutState::Cut),
        };
        let mut row = 0;
        let parts = rects
            .iter()
            .map(|&(page_idx, rect)| {
                let part = AreaPart { page_idx, page_size: [100, 100], rect, area_row0: row, clean_pixels: false };
                row += rect.h;
                part
            })
            .collect();
        let pixels = usize::try_from(area_size[0] * area_size[1]).expect("a small test area");
        let template = crate::watermark_detections::tests::test_template();
        RemovalLayer {
            key,
            page_idx: rects.first().map_or(0, |&(page, _)| page),
            page_size: [100, 100],
            window: rects.first().map_or(PxRect { x: 0, y: 0, w: 1, h: 1 }, |&(_, rect)| rect),
            surroundings: copy_class,
            cut,
            params: RemovalParams::default_for(copy_class),
            inputs: Arc::new(CopyInputs { template: Arc::new(template), page: RgbImage::from_pixel(area_size[0], area_size[1], image::Rgb([9, 9, 9])), clean: None, window: [0, 0] }),
            area_size,
            parts,
            patch: Arc::new(RemovalPatch { restored: RgbImage::from_pixel(area_size[0], area_size[1], image::Rgb(restored)), written: vec![true; pixels] }),
            keep: Arc::new(vec![u8::MAX; pixels]),
            revision: 0,
        }
    }

    fn rect(x: u32, y: u32, w: u32, h: u32) -> PxRect {
        PxRect { x, y, w, h }
    }

    #[test]
    fn counts_follow_the_classes_and_keys_are_found() {
        let mut store = WatermarkRemovals::default();
        store.append(
            vec![
                layer(key(0), RemovalClass::Uniform, [4, 4], &[(0, rect(0, 0, 4, 4))], [1, 1, 1]),
                layer(key(1), RemovalClass::TexturedCut, [4, 4], &[(1, rect(0, 0, 4, 4))], [1, 1, 1]),
                layer(key(2), RemovalClass::TexturedCut, [4, 4], &[(1, rect(5, 5, 4, 4))], [1, 1, 1]),
            ],
            Vec::new(),
        );
        assert_eq!(store.counts(), [1, 0, 2]);
        assert!(store.has_template(&key(0).template_id));
        assert_eq!(store.pages().into_iter().collect::<Vec<_>>(), [0, 1]);
        let revisions: Vec<u64> = store.layers().iter().map(|layer| layer.revision).collect();
        assert_eq!(revisions, [1, 2, 3], "every added layer gets a fresh revision");
    }

    #[test]
    fn the_class_follows_surroundings_and_cut() {
        let at = |class, cut| RemovalClass::of(class, CutState::of(&Classification { class, cut, flat_std: 0.0, flat_max: 0.0 }));
        assert_eq!(at(CopyClass::Uniform, true), RemovalClass::Uniform, "a uniform copy is uniform cut or not");
        assert_eq!(at(CopyClass::Textured, false), RemovalClass::Textured);
        assert_eq!(at(CopyClass::Textured, true), RemovalClass::TexturedCut);
    }

    #[test]
    fn applying_a_page_drops_its_parts_and_reports_whole_copies() {
        let mut store = WatermarkRemovals::default();
        // Copy 0 crosses the seam of pages 0 / 1; copy 1 lies on page 1 only; copy 2 on page 2.
        store.append(
            vec![
                layer(key(0), RemovalClass::Textured, [4, 8], &[(0, rect(0, 96, 4, 4)), (1, rect(0, 0, 4, 4))], [1, 1, 1]),
                layer(key(1), RemovalClass::Textured, [4, 4], &[(1, rect(10, 10, 4, 4))], [1, 1, 1]),
                layer(key(2), RemovalClass::Uniform, [4, 4], &[(2, rect(0, 0, 4, 4))], [1, 1, 1]),
            ],
            Vec::new(),
        );
        let before = store.revision();
        assert_eq!(store.remove_page_parts(1, &HashSet::new()), [key(1)], "only copy 1 lies wholly on page 1");
        assert!(store.revision() > before);
        assert_eq!(store.layers().len(), 2);
        assert_eq!(store.layers()[0].parts.len(), 1, "the seam copy keeps its page-0 part");
        assert_eq!(store.layers()[0].parts[0].page_idx, 0);
        let revision = store.revision();
        assert!(store.remove_page_parts(5, &HashSet::new()).is_empty());
        assert_eq!(store.revision(), revision, "nothing on the page, nothing changed");
        let kept: HashSet<CopyKey> = [key(0)].into();
        assert!(store.remove_page_parts(0, &kept).is_empty(), "a kept copy keeps its part");
        assert_eq!(store.layers()[0].parts.len(), 1);
        assert_eq!(store.remove_page_parts(0, &HashSet::new()), [key(0)]);
        store.clear();
        assert!(store.layers().is_empty());
    }

    #[test]
    fn keep_and_patch_edits_check_their_size_and_move_the_revision() {
        let mut store = WatermarkRemovals::default();
        store.append(vec![layer(key(0), RemovalClass::Textured, [2, 2], &[(0, rect(0, 0, 2, 2))], [1, 1, 1])], Vec::new());
        let before = store.layers()[0].revision;
        assert!(!store.set_keep(&key(0), Arc::new(vec![0; 3])), "a mask of another size is refused");
        assert!(store.set_keep(&key(0), Arc::new(vec![0; 4])));
        assert!(store.layers()[0].revision > before);
        assert!(!store.set_keep(&key(9), Arc::new(vec![0; 4])), "no such layer");
        let params = RemovalParams { strength: 1.1, ..RemovalClass::Textured.default_params() };
        let wrong = Arc::new(RemovalPatch { restored: RgbImage::new(3, 2), written: vec![false; 6] });
        assert!(!store.set_patch(&key(0), params, wrong), "a patch of another area is refused");
        let patch = Arc::new(RemovalPatch { restored: RgbImage::new(2, 2), written: vec![false; 4] });
        assert!(store.set_patch(&key(0), params, patch));
        assert_eq!(store.layer(&key(0)).map(|layer| (layer.params, layer.keep.as_slice().to_vec())), Some((params, vec![0; 4])), "the mask stays");
        assert_eq!(RemovalClass::Uniform.default_params(), RemovalParams::default_for(CopyClass::Uniform));
        assert_eq!(RemovalClass::TexturedCut.default_params(), RemovalParams::default_for(CopyClass::Textured));
    }

    #[test]
    fn a_cut_override_changes_the_class_and_the_store_revision_only() {
        let mut store = WatermarkRemovals::default();
        store.append(
            vec![layer(key(0), RemovalClass::TexturedCut, [2, 2], &[(0, rect(0, 0, 2, 2))], [1, 1, 1]), layer(key(1), RemovalClass::Uniform, [2, 2], &[(0, rect(5, 5, 2, 2))], [1, 1, 1])],
            Vec::new(),
        );
        store.set_cut(&key(1), CutState::Cut);
        assert_eq!(store.counts(), [1, 0, 1]);
        let (revision, layer_revision) = (store.revision(), store.layers()[0].revision);
        assert!(store.set_cut(&key(0), CutState::ClearedByUser));
        assert_eq!(store.layers()[0].class(), RemovalClass::Textured);
        assert_eq!(store.counts(), [1, 1, 0]);
        assert!(store.revision() > revision, "the marks follow the store revision");
        assert_eq!(store.layers()[0].revision, layer_revision, "no pixel changed");
        assert!(!store.set_cut(&key(0), CutState::ClearedByUser), "already cleared");
        assert!(!store.set_cut(&key(9), CutState::Cut), "no such layer");
        assert!(store.set_cut(&key(1), CutState::ClearedByUser));
        assert_eq!(store.layers()[1].class(), RemovalClass::Uniform, "a uniform copy stays uniform");
        assert!(!CutState::ClearedByUser.is_cut() && CutState::Cut.is_cut() && !CutState::Whole.is_cut());
    }
}
