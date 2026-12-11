/*
FILE OVERVIEW: crates/ms-models/src/clean_overlays_model.rs
Shared runtime model for clean overlays and action-side page cache.

Main items:
- `OverlayDelta`: changed page indexes / visibility since a consumer's known revision; read
  non-destructively (`delta_since`), so any number of canvas subscribers each get every change.
- `CleanOverlayDiffOp`: one committed overlay edit of one page as reversible tiled+zstd
  `RasterDiff`s, one per written rect (a `ms_actions::ReversibleAction` over `CleanOverlaysModel`).
- `CleanOverlaysModel`: shared storage for per-page clean overlays and cached source pages.

Core behavior:
- Keeps clean overlays in two synchronized CPU forms:
  `ColorImage` for canvas/UI sync and `image::RgbaImage` for export/save paths that must not depend
  on display textures or lose unsaved edits.
- Can accept a prebuilt overlay pair (`Arc<RgbaImage>` + `ColorImage`) from background workers,
  so expensive conversion work does not have to happen on the GUI thread.
- Stores optional source-page cache (`image::RgbaImage`) in the model, so heavy action images are
  shared between tabs instead of duplicated per-view.
- Bounds that source-page cache by explicit byte/item policy, LRU order, and optional page-window
  pins so project-wide memory policy can trim reconstructable decoded pages without affecting
  dirty overlay data.
- Keeps pages with no clean layer virtual (`None`) and treats fully transparent loaded clean layers
  as absent when they were not user edits, avoiding full transparent CPU images until tools
  materialize the page.
- Remembers the memory profile it was told about (`memory_profile`), so a consumer can budget its
  own user-editable state by the setting without a second push.
- Keeps undo/redo history for cleaning commits via `ms_actions::ActionHistory<CleanOverlayDiffOp>`:
  each edit is stored as a tiled, zstd-compressed, reversible straight-RGBA delta (`RasterDiff`),
  bounded by a 128-step count cap AND a per-memory-profile COMPRESSED byte budget; the redo branch
  is discarded after a new head commit. `replace_regions` writes several rects of one page as ONE
  entry (one undo step, one revision bump, one autosave action; later rects win on overlap).
  A region write may carry a caller STAMP
  (`replace_region_stamped`; the PS editor stamps its writes with the layer history clock) that
  `peek_undo_stamp` / `peek_redo_stamp` read back, so a caller can tell its own entries from other
  writers' and order them against another history.
- `detach_page_overlay` (page-manager clean management) selectively drops the detached page's
  undo/redo entries and bumps the page's detach generation; `OverlaySaveSnapshot` carries the
  generation so lock-free save writers (`save_overlay_snapshots_guarded`, the overlay autosave)
  discard in-flight snapshots of a detached page instead of resurrecting its PNG.
- `set_autosave_gate` installs the project's `AutosaveGate`; every save-dirtying edit (`mark_dirty`:
  one committed region / clear / snapshot apply / undo step) reports ONE action. The dirty set is
  the held state — the overlay autosave thread writes it only when the gate is due.
- Change delivery is per consumer: every page change stamps the page with the revision that
  carries it (`page_change_revisions`), `set_visible` stamps `visibility_revision`, and
  `delta_since(known)` reports what is newer than `known` without mutating anything. Nothing is
  drained, so the Cleaning and Typing canvases (and any later subscriber) cannot steal each
  other's changes.
- Supports "cache pages immediately" mode via `cache_pages_enabled`; when disabled, page cache can
  still be populated lazily for specific pages when needed by tools.

Threading note:
- Undo apply/record works on the straight-RGBA cache and mirrors changed pixels back into the
  `ColorImage`. Region/brush construction (`replace_region`) is bounded (per-region capture +
  compress) and cheap enough for the interactive path. The FULL-PAGE construction path
  (`apply_overlay_snapshot`: clear / quick-clean / large region-editor apply) still scans and
  zstd-compresses the whole page synchronously on the caller's thread; for those discrete one-shot
  actions this matches the pre-existing full-page behavior. Moving full-page construction to a
  worker is a planned follow-up (Phase 2c).
*/

use egui::ColorImage;
use image::RgbaImage;
use ms_actions::{
    ActionHistory, ApplyDirection, DirtyRect, RasterDiff, RasterDiffError, ReversibleAction,
};
use std::collections::{BTreeSet, HashSet};
use std::fmt;
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::autosave_gate::AutosaveGate;
use ms_page_ops::clean_binding::{clean_overlay_file_name, writer_clean_stem, FALLBACK_CLEAN_STEM};

use ms_memory::{
    CacheEvictionReport, CacheEvictionRequest, CacheReloadCost, CacheResourceInfo,
    CacheResourceKind, MemoryBudget, MemoryPressure, MemoryProfile,
};

/// Threshold below which LRU eviction of page cache entries is triggered (2 GiB).
const PAGE_CACHE_EVICT_FREE_RAM_THRESHOLD: u64 = 2 * 1024 * 1024 * 1024;
/// Most undo steps the clean-overlay history keeps (the byte budget may keep fewer); older
/// entries are dropped first. Public so a batch writer can tell the user how far back Ctrl+Z reaches.
pub const OVERLAY_HISTORY_LIMIT: usize = 128;
/// Tile edge (pixels) used to partition overlay `RasterDiff`s. Matches the 1024px
/// tiling already used elsewhere for dirty-tracking; a local const because the
/// existing constants are GPU-upload tile sizes not exported for reuse here.
const OVERLAY_HISTORY_TILE_SIDE: u32 = 1024;
const DEFAULT_PAGE_CACHE_BYTE_LIMIT: u64 = 512 * 1024 * 1024;
const DEFAULT_PAGE_CACHE_ITEM_LIMIT: usize = 64;
const LOW_PAGE_CACHE_ITEM_LIMIT: usize = 24;

/// A pixel rectangle in page coordinates: top-left `(x, y)` and size `w` x `h`.
///
/// No invariant is enforced: [`CleanOverlaysModel::replace_region`] clips it to the page and
/// rejects an empty or fully outside rect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegionPx {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageCacheWindow {
    pub center_idx: usize,
    pub radius: usize,
}

#[derive(Debug, Clone)]
pub struct PageCachePolicy {
    pub byte_limit: Option<u64>,
    pub item_limit: Option<usize>,
    pub pinned_window: Option<PageCacheWindow>,
}

impl Default for PageCachePolicy {
    fn default() -> Self {
        Self {
            byte_limit: Some(DEFAULT_PAGE_CACHE_BYTE_LIMIT),
            item_limit: Some(DEFAULT_PAGE_CACHE_ITEM_LIMIT),
            pinned_window: None,
        }
    }
}

impl PageCachePolicy {
    #[must_use]
    pub fn for_profile(profile: MemoryProfile, page_count: usize) -> Self {
        let budget = MemoryBudget::for_profile(profile);
        match profile {
            MemoryProfile::Minimal => Self {
                byte_limit: Some(budget.source_page_cpu_cache_bytes),
                item_limit: Some(0),
                pinned_window: None,
            },
            MemoryProfile::Low => Self {
                byte_limit: Some(budget.source_page_cpu_cache_bytes),
                item_limit: Some(LOW_PAGE_CACHE_ITEM_LIMIT.min(page_count)),
                pinned_window: None,
            },
            MemoryProfile::Medium => Self {
                byte_limit: Some(budget.source_page_cpu_cache_bytes),
                item_limit: Some(DEFAULT_PAGE_CACHE_ITEM_LIMIT.min(page_count)),
                pinned_window: None,
            },
            MemoryProfile::Maximum => Self {
                byte_limit: Some(budget.source_page_cpu_cache_bytes),
                item_limit: Some(page_count),
                pinned_window: None,
            },
        }
    }
}

/// What changed in a [`CleanOverlaysModel`] after a consumer's known revision
/// (see [`CleanOverlaysModel::delta_since`]).
///
/// Carries page INDEXES only, never pixels: a consumer re-reads the current image of each
/// page it actually caches, so a late-activating consumer does not clone every overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayDelta {
    /// The model revision this delta brings the consumer up to; store it as the new known revision.
    pub revision: u64,
    /// `Some(current visibility)` iff visibility changed after the known revision.
    pub visibility: Option<bool>,
    /// Ascending page indexes whose overlay changed after the known revision.
    pub changed: Vec<usize>,
}

/// Error raised while applying a `CleanOverlayDiffOp` to a `CleanOverlaysModel`.
///
/// Kept typed and panic-free: a missing/zero-sized target page and a raster
/// apply failure are the only failure modes, and both are surfaced to the caller
/// (which treats them as "nothing changed") rather than aborting.
#[derive(Debug)]
pub(crate) enum CleanOverlayDiffError {
    /// The target page index is out of range or has an unknown (zero) size, so the
    /// diff cannot be applied.
    PageUnavailable {
        /// The page index that could not be resolved.
        page_idx: usize,
    },
    /// The underlying `RasterDiff` operation failed (size mismatch, corrupt
    /// payload, ...).
    Raster(RasterDiffError),
}

impl fmt::Display for CleanOverlayDiffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CleanOverlayDiffError::PageUnavailable { page_idx } => {
                write!(f, "clean overlay page {page_idx} is unavailable for undo/redo")
            }
            CleanOverlayDiffError::Raster(err) => write!(f, "raster diff failed: {err}"),
        }
    }
}

impl std::error::Error for CleanOverlayDiffError {}

impl From<RasterDiffError> for CleanOverlayDiffError {
    fn from(err: RasterDiffError) -> Self {
        CleanOverlayDiffError::Raster(err)
    }
}

/// One committed clean-overlay edit of one page, stored as reversible tiled+zstd deltas.
///
/// `diffs` holds one non-empty delta per written rectangle, in WRITE order: a single-rect or
/// full-page edit has one, a grouped write ([`CleanOverlaysModel::replace_regions`]) one per rect.
/// Each delta was captured against the pixels left by the previous one, so `Forward` (redo) applies
/// them in order and `Reverse` (undo) in reverse order, which restores overlapping rects exactly.
/// The payload lives behind an `Arc` so `inverse()` (used on every undo) and the
/// redo path share it instead of deep-cloning the compressed tiles. `dir` selects
/// how [`RasterDiff::apply`] runs: `Forward` re-applies the edit (redo — adds the
/// delta), `Reverse` undoes it (subtracts the delta). A freshly RECORDED op always
/// has `dir == Forward`, matching the engine's semantics: `ActionHistory::undo`
/// runs `inverse()` (a `Reverse` op) to restore the pre-edit pixels, and `redo`
/// re-applies the original `Forward` op.
#[derive(Debug, Clone)]
pub(crate) struct CleanOverlayDiffOp {
    page_idx: usize,
    diffs: Arc<[RasterDiff]>,
    dir: ApplyDirection,
    label: String,
    /// The writer's ordering stamp (`replace_region_stamped`), `None` for an unstamped edit. Kept by
    /// `inverse`, so it reads the same on both stacks.
    stamp: Option<u64>,
}

impl ReversibleAction for CleanOverlayDiffOp {
    type Ctx = CleanOverlaysModel;
    type Err = CleanOverlayDiffError;

    fn apply(&mut self, ctx: &mut Self::Ctx) -> Result<(), Self::Err> {
        ctx.apply_raster_diffs(self.page_idx, &self.diffs, self.dir)
    }

    fn inverse(&self) -> Self {
        Self {
            page_idx: self.page_idx,
            diffs: Arc::clone(&self.diffs),
            dir: match self.dir {
                ApplyDirection::Forward => ApplyDirection::Reverse,
                ApplyDirection::Reverse => ApplyDirection::Forward,
            },
            label: self.label.clone(),
            stamp: self.stamp,
        }
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn weight(&self) -> usize {
        // Drives the history byte budget: the retained cost of this op is the
        // compressed tile payload of all its deltas (the `Arc`/String overhead is negligible).
        self.diffs.iter().map(RasterDiff::compressed_len).sum()
    }
}

/// One dirty overlay page captured for a background save pass.
///
/// `generation` is the page's detach generation at capture time
/// ([`CleanOverlaysModel::detach_page_overlay`] bumps it). A writer that
/// persists this snapshot without holding the model lock must re-check
/// [`CleanOverlaysModel::overlay_snapshot_is_current`] after writing and remove
/// the file when the check fails, so a concurrent detach can never be
/// resurrected by an in-flight save.
#[derive(Debug, Clone)]
pub struct OverlaySaveSnapshot {
    /// Page index in the model's page order.
    pub page_idx: usize,
    /// File stem (source page basename without extension, `writer_clean_stem`); the file is
    /// [`OverlaySaveSnapshot::file_name`].
    pub stem: String,
    /// Straight-alpha RGBA pixels, shared with the model.
    pub image: Arc<RgbaImage>,
    /// Detach generation of the page at capture time.
    pub generation: u64,
}

impl OverlaySaveSnapshot {
    /// The clean-overlay file name this snapshot is written as (`<stem>.png`), from the binding
    /// owner `ms_page_ops::clean_binding`; writers join it onto the target clean directory.
    #[must_use]
    pub fn file_name(&self) -> String {
        clean_overlay_file_name(&self.stem)
    }
}

#[derive(Debug)]
pub struct CleanOverlaysModel {
    overlays: Vec<Option<ColorImage>>,
    overlay_rgba_cache: Vec<Option<Arc<RgbaImage>>>,
    page_cache: Vec<Option<Arc<RgbaImage>>>,
    /// LRU access order for `page_cache` entries; least recently used index is at the front.
    page_cache_lru: Vec<usize>,
    page_cache_last_used: Vec<u64>,
    page_cache_clock: u64,
    page_cache_policy: PageCachePolicy,
    cache_pages_enabled: bool,
    basenames: Vec<String>,
    sizes: Vec<[usize; 2]>,
    visible: bool,
    updates_lock: usize,
    revision: u64,
    /// Per-page revision of the last overlay change (0 = never changed). Read by `delta_since`;
    /// never cleared, so every consumer sees each change regardless of read order.
    page_change_revisions: Vec<u64>,
    save_dirty_indexes: HashSet<usize>,
    /// Per-page detach generation. `detach_page_overlay` bumps it; save writers
    /// compare it against the generation captured in an [`OverlaySaveSnapshot`]
    /// to discard snapshots (and files written from them) that predate a detach.
    detach_generations: Vec<u64>,
    has_project_unsaved_changes: bool,
    /// Revision of the last visibility change (see `page_change_revisions` for the stamping rule).
    visibility_revision: u64,
    /// Unified undo/redo engine. Each entry is a reversible tiled+zstd overlay
    /// delta; bounded by `OVERLAY_HISTORY_LIMIT` steps and a per-profile
    /// compressed byte budget (see `set_memory_profile`).
    history: ActionHistory<CleanOverlayDiffOp>,
    /// The active memory profile, as last set by `set_memory_profile`; the default until the
    /// profile is known. Readers budget their own user-editable state by it.
    memory_profile: MemoryProfile,
    /// The project's autosave gate (`None` until `set_autosave_gate`): every save-dirtying edit
    /// reports one action to it; the overlay autosave thread polls it to decide when to write.
    autosave_gate: Option<Arc<AutosaveGate>>,
}

#[allow(dead_code)]
impl CleanOverlaysModel {
    /// Installs (or clears) the project's autosave gate. Afterwards every edit that marks a page
    /// save-dirty (one committed region / clear / snapshot apply / undo step) reports one action.
    pub fn set_autosave_gate(&mut self, gate: Option<Arc<AutosaveGate>>) {
        self.autosave_gate = gate;
    }

    pub fn new_from_pages(pages: &[PathBuf]) -> Self {
        let mut sorted_pages = pages.to_vec();
        sorted_pages.sort_by_key(|a| numeric_first_key(a));

        let mut basenames = Vec::with_capacity(sorted_pages.len());
        for page in &sorted_pages {
            let basename = page
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string();
            basenames.push(basename);
        }

        Self {
            overlays: vec![None; sorted_pages.len()],
            overlay_rgba_cache: vec![None; sorted_pages.len()],
            page_cache: vec![None; sorted_pages.len()],
            page_cache_lru: Vec::new(),
            page_cache_last_used: vec![0; sorted_pages.len()],
            page_cache_clock: 0,
            page_cache_policy: PageCachePolicy::default(),
            cache_pages_enabled: false,
            basenames,
            sizes: vec![[0, 0]; sorted_pages.len()],
            visible: true,
            updates_lock: 0,
            revision: 1,
            page_change_revisions: vec![0; sorted_pages.len()],
            save_dirty_indexes: HashSet::new(),
            detach_generations: vec![0; sorted_pages.len()],
            has_project_unsaved_changes: false,
            // Equal to the initial revision, so a fresh consumer (known revision 0) always learns
            // the visibility on its first sync.
            visibility_revision: 1,
            // Start with the count cap and a default (Medium-profile) byte budget;
            // `set_memory_profile` re-tunes the budget once the profile is known.
            history: ActionHistory::with_weight_budget(
                OVERLAY_HISTORY_LIMIT,
                MemoryBudget::for_profile(MemoryProfile::default()).clean_overlay_undo_bytes_usize(),
            ),
            memory_profile: MemoryProfile::default(),
            autosave_gate: None,
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn count(&self) -> usize {
        self.overlays.len()
    }

    /// The page size this model will normalize any overlay write for `idx` to, or `None` when no
    /// size is known yet (a never-written page, which adopts the writer's own size).
    ///
    /// This is the size REMEMBERED for the page, which outlives the materialized buffers: it stays
    /// set across `detach_page_overlay`, so it is the only reliable predictor of what
    /// `replace`/`replace_region` will scale an incoming chunk into. A caller that must not have its
    /// pixels rescaled has to compare against this, not against `get(idx).size` — a detached page
    /// has no `get` yet still normalizes to the remembered size.
    #[must_use]
    pub fn overlay_size(&self, idx: usize) -> Option<[usize; 2]> {
        match self.sizes.get(idx).copied() {
            Some([w, h]) if w > 0 && h > 0 => Some([w, h]),
            _ => None,
        }
    }

    pub fn get(&self, idx: usize) -> Option<&ColorImage> {
        self.overlays.get(idx).and_then(|x| x.as_ref())
    }

    pub fn overlay_rgba(&self, idx: usize) -> Option<Arc<RgbaImage>> {
        self.overlay_rgba_cache
            .get(idx)
            .and_then(|item| item.as_ref())
            .cloned()
    }

    pub fn is_overlay_virtual_absent(&self, idx: usize) -> bool {
        idx < self.overlays.len()
            && self.overlays[idx].is_none()
            && self.overlay_rgba_cache[idx].is_none()
            && !self.save_dirty_indexes.contains(&idx)
    }

    pub fn save_snapshots(&self) -> Vec<(String, Arc<RgbaImage>)> {
        let mut out = Vec::new();
        for (idx, cached) in self.overlay_rgba_cache.iter().enumerate() {
            let Some(image) = cached.as_ref() else {
                continue;
            };
            if image.width() == 0 || image.height() == 0 {
                continue;
            }
            let stem = self
                .basenames
                .get(idx)
                .map_or(FALLBACK_CLEAN_STEM, |n| writer_clean_stem(Path::new(n)))
                .to_string();
            out.push((stem, Arc::clone(image)));
        }
        out
    }

    /// The canvas "cache pages" setting. This model is its runtime owner: the studio seeds it at
    /// open, Settings and the canvases write it through [`Self::set_cache_pages_enabled`], and the
    /// studio's page-cache loader reads it here (never from one canvas's copy, which refreshes only
    /// while that canvas draws).
    #[must_use]
    pub fn cache_pages_enabled(&self) -> bool {
        self.cache_pages_enabled
    }

    pub fn set_cache_pages_enabled(&mut self, enabled: bool) {
        self.cache_pages_enabled = enabled;
        if !enabled {
            self.evict_page_cache_lru_until(u64::MAX, &BTreeSet::new(), false);
        }
    }

    /// The memory profile last set through [`Self::set_memory_profile`].
    #[must_use]
    pub fn memory_profile(&self) -> MemoryProfile {
        self.memory_profile
    }

    pub fn set_memory_profile(&mut self, profile: MemoryProfile) {
        self.memory_profile = profile;
        self.set_page_cache_policy(PageCachePolicy::for_profile(profile, self.page_cache.len()));
        // Re-tune the undo-history byte budget; enforced immediately (may evict
        // oldest entries), but always keeps at least one undoable step.
        let budget = MemoryBudget::for_profile(profile).clean_overlay_undo_bytes_usize();
        self.history.set_weight_budget(Some(budget));
    }

    pub fn set_page_cache_policy(&mut self, policy: PageCachePolicy) {
        self.page_cache_policy = policy;
        self.enforce_page_cache_policy();
    }

    pub fn configure_page_cache_limits(
        &mut self,
        byte_limit: Option<u64>,
        item_limit: Option<usize>,
    ) {
        self.page_cache_policy.byte_limit = byte_limit;
        self.page_cache_policy.item_limit = item_limit;
        self.enforce_page_cache_policy();
    }

    pub fn pin_page_cache_window(&mut self, center_idx: usize, radius: usize) {
        self.page_cache_policy.pinned_window = Some(PageCacheWindow { center_idx, radius });
        self.enforce_page_cache_policy();
    }

    pub fn clear_page_cache_window_pin(&mut self) {
        self.page_cache_policy.pinned_window = None;
        self.enforce_page_cache_policy();
    }

    pub fn page_cache_policy(&self) -> &PageCachePolicy {
        &self.page_cache_policy
    }

    pub fn page_cache_estimated_bytes(&self) -> u64 {
        self.page_cache
            .iter()
            .filter_map(|item| item.as_deref())
            .map(rgba_image_bytes)
            .sum()
    }

    pub fn memory_usage_snapshot(&self) -> Vec<CacheResourceInfo> {
        let mut out = Vec::new();
        for (idx, image) in self.page_cache.iter().enumerate() {
            let Some(image) = image.as_deref() else {
                continue;
            };
            out.push(CacheResourceInfo {
                id: format!("source-page-cpu:{idx}"),
                kind: CacheResourceKind::SourcePageCpu,
                page_idx: Some(idx),
                estimated_bytes: rgba_image_bytes(image),
                last_used_frame: self.page_cache_last_used.get(idx).copied().unwrap_or(0),
                reload_cost: CacheReloadCost::DecodeFromDisk,
                dirty: false,
                visible: self.is_page_cache_pinned(
                    idx,
                    self.page_cache_policy.pinned_window,
                    &BTreeSet::new(),
                ),
                reconstructable: true,
            });
        }
        for (idx, image) in self.overlay_rgba_cache.iter().enumerate() {
            let Some(image) = image.as_deref() else {
                continue;
            };
            let dirty = self.save_dirty_indexes.contains(&idx);
            out.push(CacheResourceInfo {
                id: format!("clean-overlay-cpu:{idx}"),
                kind: CacheResourceKind::CleanOverlayCpu,
                page_idx: Some(idx),
                estimated_bytes: rgba_image_bytes(image),
                last_used_frame: u64::MAX,
                reload_cost: if dirty {
                    CacheReloadCost::Expensive
                } else {
                    CacheReloadCost::DecodeFromDisk
                },
                dirty,
                visible: false,
                reconstructable: !dirty,
            });
        }
        out
    }

    pub fn evict_cache(&mut self, request: &CacheEvictionRequest) -> CacheEvictionReport {
        let mut report = CacheEvictionReport {
            resources: Vec::new(),
            estimated_freed_bytes: 0,
        };
        let target_bytes = match request.pressure {
            MemoryPressure::Normal if request.target_free_bytes == 0 => 0,
            MemoryPressure::Normal => request.target_free_bytes,
            MemoryPressure::Soft => request.target_free_bytes,
            MemoryPressure::Hard => request
                .target_free_bytes
                .max(self.page_cache_estimated_bytes() / 2),
            MemoryPressure::Critical => u64::MAX,
        };
        let protected_pages = self
            .combined_protected_pages(self.page_cache_policy.pinned_window, &request.pinned_pages);
        self.evict_page_cache_lru_until_with_report(
            target_bytes,
            &protected_pages,
            true,
            &mut report,
        );
        report
    }

    pub fn cached_page_rgba(&mut self, idx: usize) -> Option<Arc<RgbaImage>> {
        let image = self
            .page_cache
            .get(idx)
            .and_then(|item| item.as_ref())
            .cloned();
        if image.is_some() {
            self.lru_touch(idx);
        }
        image
    }

    pub fn has_cached_page_rgba(&self, idx: usize) -> bool {
        self.page_cache
            .get(idx)
            .and_then(|item| item.as_ref())
            .is_some()
    }

    pub fn store_cached_page_rgba(&mut self, idx: usize, image: RgbaImage) -> bool {
        self.store_cached_page_rgba_arc(idx, Arc::new(image))
    }

    pub fn store_cached_page_rgba_arc(&mut self, idx: usize, image: Arc<RgbaImage>) -> bool {
        if idx >= self.page_cache.len() {
            return false;
        }
        self.page_cache[idx] = Some(image);
        self.lru_touch(idx);
        self.enforce_page_cache_policy();
        self.maybe_evict_page_cache();
        true
    }

    /// Mark `idx` as most recently used in the LRU order.
    fn lru_touch(&mut self, idx: usize) {
        self.page_cache_clock = self.page_cache_clock.saturating_add(1);
        if let Some(last_used) = self.page_cache_last_used.get_mut(idx) {
            *last_used = self.page_cache_clock;
        }
        self.page_cache_lru.retain(|&i| i != idx);
        self.page_cache_lru.push(idx);
    }

    /// If free system RAM is below the threshold, evict the least recently used cached pages
    /// until memory pressure is relieved.
    fn maybe_evict_page_cache(&mut self) {
        if free_memory_bytes() >= PAGE_CACHE_EVICT_FREE_RAM_THRESHOLD {
            return;
        }
        let protected_pages =
            self.combined_protected_pages(self.page_cache_policy.pinned_window, &BTreeSet::new());
        self.evict_page_cache_lru_until(u64::MAX, &protected_pages, true);
    }

    fn enforce_page_cache_policy(&mut self) {
        let protected_pages =
            self.combined_protected_pages(self.page_cache_policy.pinned_window, &BTreeSet::new());
        if let Some(item_limit) = self.page_cache_policy.item_limit {
            while self.page_cache_item_count() > item_limit {
                if self
                    .evict_one_page_cache_lru(&protected_pages, true)
                    .is_none()
                {
                    break;
                }
            }
        }
        if let Some(byte_limit) = self.page_cache_policy.byte_limit {
            while self.page_cache_estimated_bytes() > byte_limit {
                if self
                    .evict_one_page_cache_lru(&protected_pages, true)
                    .is_none()
                {
                    break;
                }
            }
        }
    }

    fn page_cache_item_count(&self) -> usize {
        self.page_cache.iter().filter(|item| item.is_some()).count()
    }

    fn evict_page_cache_lru_until(
        &mut self,
        bytes_to_free: u64,
        protected_pages: &BTreeSet<usize>,
        respect_policy_pins: bool,
    ) -> u64 {
        let mut report = CacheEvictionReport::default();
        self.evict_page_cache_lru_until_with_report(
            bytes_to_free,
            protected_pages,
            respect_policy_pins,
            &mut report,
        );
        report.estimated_freed_bytes
    }

    fn evict_page_cache_lru_until_with_report(
        &mut self,
        bytes_to_free: u64,
        protected_pages: &BTreeSet<usize>,
        respect_policy_pins: bool,
        report: &mut CacheEvictionReport,
    ) {
        while bytes_to_free == u64::MAX || report.estimated_freed_bytes < bytes_to_free {
            let Some(evicted) = self.evict_one_page_cache_lru(protected_pages, respect_policy_pins)
            else {
                break;
            };
            report.estimated_freed_bytes = report
                .estimated_freed_bytes
                .saturating_add(evicted.estimated_bytes);
            report.resources.push(evicted);
        }
    }

    fn evict_one_page_cache_lru(
        &mut self,
        protected_pages: &BTreeSet<usize>,
        respect_policy_pins: bool,
    ) -> Option<CacheResourceInfo> {
        let mut skipped = Vec::new();
        while let Some(idx) = self.page_cache_lru.first().copied() {
            self.page_cache_lru.remove(0);
            if self
                .page_cache
                .get(idx)
                .and_then(|item| item.as_ref())
                .is_none()
            {
                continue;
            }
            if self.is_page_cache_pinned(idx, None, protected_pages)
                || (respect_policy_pins
                    && self.is_page_cache_pinned(
                        idx,
                        self.page_cache_policy.pinned_window,
                        protected_pages,
                    ))
            {
                skipped.push(idx);
                continue;
            }
            let Some(slot) = self.page_cache.get_mut(idx) else {
                continue;
            };
            let Some(image) = slot.take() else {
                continue;
            };
            for skipped_idx in skipped {
                self.page_cache_lru.push(skipped_idx);
            }
            return Some(CacheResourceInfo {
                id: format!("source-page-cpu:{idx}"),
                kind: CacheResourceKind::SourcePageCpu,
                page_idx: Some(idx),
                estimated_bytes: rgba_image_bytes(&image),
                last_used_frame: self.page_cache_last_used.get(idx).copied().unwrap_or(0),
                reload_cost: CacheReloadCost::DecodeFromDisk,
                dirty: false,
                visible: false,
                reconstructable: true,
            });
        }
        for skipped_idx in skipped {
            self.page_cache_lru.push(skipped_idx);
        }
        None
    }

    fn combined_protected_pages(
        &self,
        page_window: Option<PageCacheWindow>,
        protected_pages: &BTreeSet<usize>,
    ) -> BTreeSet<usize> {
        let mut out = protected_pages.clone();
        if let Some(window) = page_window {
            let start = window.center_idx.saturating_sub(window.radius);
            let end = window
                .center_idx
                .saturating_add(window.radius)
                .min(self.page_cache.len().saturating_sub(1));
            out.extend(start..=end);
        }
        out
    }

    fn is_page_cache_pinned(
        &self,
        idx: usize,
        window: Option<PageCacheWindow>,
        protected_pages: &BTreeSet<usize>,
    ) -> bool {
        if protected_pages.contains(&idx) {
            return true;
        }
        let Some(window) = window else {
            return false;
        };
        idx.abs_diff(window.center_idx) <= window.radius
    }

    pub fn replace(&mut self, idx: usize, img: &ColorImage) {
        let mut img = img.clone();
        if idx >= self.overlays.len() || img.size[0] == 0 || img.size[1] == 0 {
            return;
        }
        let [known_w, known_h] = self.sizes[idx];
        if known_w > 0 && known_h > 0 && img.size != [known_w, known_h] {
            img = resize_nearest(&img, known_w, known_h);
        }
        if self.sizes[idx][0] == 0 || self.sizes[idx][1] == 0 {
            self.sizes[idx] = img.size;
        }
        let rgba = Arc::new(color_image_to_rgba(&img));
        self.apply_overlay_snapshot(idx, img, rgba, true);
    }

    pub fn ensure_overlay(&mut self, idx: usize, size: [usize; 2]) -> bool {
        let Some(target_size) = self.normalized_overlay_size(idx, size) else {
            return false;
        };
        if self.ensure_overlay_storage(idx, target_size) {
            self.mark_dirty(idx);
        }
        true
    }

    /// Writes `chunk` into `region` of page `idx` as one committed, undoable edit.
    ///
    /// `size` is the writer's page size; the model normalizes it to the page's remembered size
    /// ([`Self::overlay_size`]) and materializes the overlay if needed. `region` is clipped to that
    /// size and `chunk` is scaled into the clipped rect. Returns `false` (nothing changed) for an
    /// empty `region` or `chunk`, an unknown page, or a rect fully outside the page.
    pub fn replace_region(
        &mut self,
        idx: usize,
        size: [usize; 2],
        region: RegionPx,
        chunk: &ColorImage,
    ) -> bool {
        self.replace_region_with_stamp(idx, size, region, chunk, None)
    }

    /// [`Self::replace_region`] whose history entry carries the caller's `stamp`, read back by
    /// [`Self::peek_undo_stamp`] / [`Self::peek_redo_stamp`] while the entry is on top of a stack.
    /// The PS editor stamps every `Клин` write with the layer history clock, so its one chronology
    /// can tell its own entries from other writers' and order them against the layer history.
    pub fn replace_region_stamped(
        &mut self,
        idx: usize,
        size: [usize; 2],
        region: RegionPx,
        chunk: &ColorImage,
        stamp: u64,
    ) -> bool {
        self.replace_region_with_stamp(idx, size, region, chunk, Some(stamp))
    }

    /// The stamp of the entry [`Self::undo_overlay_history`] would reverse, or `None` when there is
    /// none or it was recorded without a stamp (another writer's edit).
    #[must_use]
    pub fn peek_undo_stamp(&self) -> Option<u64> {
        self.history.peek_undo().and_then(|op| op.stamp)
    }

    /// Ends the redo future of the stamped writer: drops the first stamped entry in redo order and
    /// every entry after it, keeping the unstamped entries before it (they precede it in the edit
    /// chronology, so they stay valid). For the PS editor's new edit in its OTHER history (a layer
    /// edit), which must not let a later redo re-apply its own undone `Клин` stroke, while a
    /// cleaning-tab step that would be redone first survives. Returns whether anything was dropped.
    pub fn discard_stamped_redo(&mut self) -> bool {
        let Some(first) = self.history.redo_actions().position(|op| op.stamp.is_some()) else {
            return false;
        };
        self.history.truncate_redo(first);
        true
    }

    /// The stamp of the entry [`Self::redo_overlay_history`] would re-apply; see
    /// [`Self::peek_undo_stamp`].
    #[must_use]
    pub fn peek_redo_stamp(&self) -> Option<u64> {
        self.history.peek_redo().and_then(|op| op.stamp)
    }

    /// The shared body of [`Self::replace_region`] / [`Self::replace_region_stamped`]: the grouped
    /// write with one rect; `stamp` is the recorded entry's stamp.
    fn replace_region_with_stamp(
        &mut self,
        idx: usize,
        size: [usize; 2],
        region: RegionPx,
        chunk: &ColorImage,
        stamp: Option<u64>,
    ) -> bool {
        self.replace_regions_with_stamp(idx, size, &[(region, chunk)], stamp) > 0
    }

    /// Writes several `(region, chunk)` pairs into page `idx` as ONE committed edit: one undo step
    /// restores every rect, one redo re-applies them all, the revision moves once and the autosave
    /// gate counts one action.
    ///
    /// Per rect the semantics are exactly [`Self::replace_region`]'s: `size` is normalized to the
    /// page's remembered size and the overlay materialized (transparent) if absent; each region is
    /// clipped to that size and its chunk scaled into the clipped rect. A pair that
    /// `replace_region` would refuse (empty region or chunk, rect fully outside the page) is
    /// skipped; the others are still written. Rects are written in slice order, so where two
    /// overlap the LATER one wins. Returns how many rects were written; `0` means nothing changed
    /// and no history entry exists (empty slice, unknown page, every pair refused). The history
    /// entry's byte weight is the compressed size of every rect's delta.
    pub fn replace_regions(
        &mut self,
        idx: usize,
        size: [usize; 2],
        regions: &[(RegionPx, &ColorImage)],
    ) -> usize {
        self.replace_regions_with_stamp(idx, size, regions, None)
    }

    /// The shared body of the region writes; `stamp` is the recorded entry's stamp. See
    /// [`Self::replace_regions`] for the contract.
    fn replace_regions_with_stamp(
        &mut self,
        idx: usize,
        size: [usize; 2],
        regions: &[(RegionPx, &ColorImage)],
        stamp: Option<u64>,
    ) -> usize {
        let is_writable = |(region, chunk): &&(RegionPx, &ColorImage)| region.w > 0 && region.h > 0 && chunk.size[0] > 0 && chunk.size[1] > 0;
        if !regions.iter().any(|pair| is_writable(&pair)) {
            return 0;
        }
        let Some(target_size) = self.normalized_overlay_size(idx, size) else {
            return 0;
        };
        self.ensure_overlay_storage(idx, target_size);
        let mut diffs = Vec::new();
        let mut written = 0usize;
        for (region, chunk) in regions.iter().filter(is_writable) {
            let RegionPx { x, y, w, h } = *region;
            let x0 = x.min(target_size[0]);
            let y0 = y.min(target_size[1]);
            let x1 = x.saturating_add(w).min(target_size[0]);
            let y1 = y.saturating_add(h).min(target_size[1]);
            if x0 >= x1 || y0 >= y1 {
                continue;
            }
            let target_w = x1.saturating_sub(x0);
            let target_h = y1.saturating_sub(y0);
            // Capture the region's straight-RGBA pixels BEFORE mutating, so the
            // recorded diff can be reversed from live pixels (no second snapshot).
            let before_region = self.copy_region_rgba(idx, x0, y0, target_w, target_h);
            let Some(overlay) = self.overlays.get_mut(idx).and_then(|item| item.as_mut()) else {
                break;
            };
            blit_scaled_chunk_color_image(overlay, x0, y0, target_w, target_h, chunk);
            let Some(cache) = self
                .overlay_rgba_cache
                .get_mut(idx)
                .and_then(|item| item.as_mut())
            else {
                break;
            };
            let rgba = Arc::make_mut(cache);
            blit_scaled_chunk_rgba(rgba, x0, y0, target_w, target_h, chunk);
            written += 1;
            // Capture "after" from the same region; the delta of this rect is taken against the
            // pixels the previous rects left, which keeps reverse-order undo exact on overlaps.
            let after_region = self.copy_region_rgba(idx, x0, y0, target_w, target_h);
            if let Some(diff) = build_region_diff(
                idx,
                RegionPx { x: x0, y: y0, w: target_w, h: target_h },
                target_size,
                &before_region,
                &after_region,
            ) {
                diffs.push(diff);
            }
        }
        if written == 0 {
            return 0;
        }
        // A write that changed no pixel records nothing, so `can_undo` stays false for a no-op.
        if !diffs.is_empty() {
            self.history.record(CleanOverlayDiffOp {
                page_idx: idx,
                diffs: Arc::from(diffs),
                dir: ApplyDirection::Forward,
                label: overlay_edit_label(),
                stamp,
            });
        }
        self.mark_dirty(idx);
        written
    }

    pub fn replace_from_rgba(&mut self, idx: usize, mut image: RgbaImage) {
        if idx >= self.overlays.len() || image.width() == 0 || image.height() == 0 {
            return;
        }
        let [known_w, known_h] = self.sizes[idx];
        if known_w > 0
            && known_h > 0
            && (image.width() as usize != known_w || image.height() as usize != known_h)
        {
            image = image::imageops::resize(
                &image,
                known_w as u32,
                known_h as u32,
                image::imageops::FilterType::Nearest,
            );
        }
        let size = [image.width() as usize, image.height() as usize];
        if self.sizes[idx][0] == 0 || self.sizes[idx][1] == 0 {
            self.sizes[idx] = size;
        }
        let color_image = ColorImage::from_rgba_unmultiplied(size, image.as_raw());
        self.apply_overlay_snapshot(idx, color_image, Arc::new(image), true);
    }

    pub fn replace_prepared_overlay(
        &mut self,
        idx: usize,
        image: Arc<RgbaImage>,
        color_image: ColorImage,
    ) {
        self.replace_prepared_overlay_impl(idx, image, color_image, true);
    }

    pub fn load_prepared_overlay(
        &mut self,
        idx: usize,
        image: Arc<RgbaImage>,
        color_image: ColorImage,
    ) {
        self.replace_prepared_overlay_impl(idx, image, color_image, false);
    }

    fn replace_prepared_overlay_impl(
        &mut self,
        idx: usize,
        image: Arc<RgbaImage>,
        color_image: ColorImage,
        record_history: bool,
    ) {
        if idx >= self.overlays.len() || color_image.size[0] == 0 || color_image.size[1] == 0 {
            return;
        }
        if !record_history && rgba_is_fully_transparent(image.as_ref()) {
            if self.sizes[idx][0] == 0 || self.sizes[idx][1] == 0 {
                self.sizes[idx] = color_image.size;
            }
            let had_materialized_overlay =
                self.overlays[idx].is_some() || self.overlay_rgba_cache[idx].is_some();
            self.overlays[idx] = None;
            self.overlay_rgba_cache[idx] = None;
            if had_materialized_overlay {
                self.mark_runtime_changed(idx);
            }
            return;
        }
        let [known_w, known_h] = self.sizes[idx];
        if known_w > 0 && known_h > 0 && color_image.size != [known_w, known_h] {
            match Arc::try_unwrap(image) {
                Ok(mut image) => {
                    image = image::imageops::resize(
                        &image,
                        known_w as u32,
                        known_h as u32,
                        image::imageops::FilterType::Nearest,
                    );
                    let color =
                        ColorImage::from_rgba_unmultiplied([known_w, known_h], image.as_raw());
                    self.apply_overlay_snapshot(idx, color, Arc::new(image), record_history);
                }
                Err(shared) => {
                    let resized = image::imageops::resize(
                        shared.as_ref(),
                        known_w as u32,
                        known_h as u32,
                        image::imageops::FilterType::Nearest,
                    );
                    let color =
                        ColorImage::from_rgba_unmultiplied([known_w, known_h], resized.as_raw());
                    self.apply_overlay_snapshot(idx, color, Arc::new(resized), record_history);
                }
            }
            return;
        }
        if self.sizes[idx][0] == 0 || self.sizes[idx][1] == 0 {
            self.sizes[idx] = color_image.size;
        }
        self.apply_overlay_snapshot(idx, color_image, image, record_history);
    }

    pub fn clear(&mut self, idx: usize) {
        if idx >= self.overlays.len() {
            return;
        }
        let [w, h] = self.sizes[idx];
        if w == 0 || h == 0 {
            self.overlays[idx] = None;
            self.overlay_rgba_cache[idx] = None;
        } else {
            self.apply_overlay_snapshot(
                idx,
                transparent_overlay(w, h),
                Arc::new(RgbaImage::new(w as u32, h as u32)),
                true,
            );
            return;
        }
        self.mark_dirty(idx);
    }

    /// Detaches the clean layer from `idx` without creating an autosave deletion snapshot.
    ///
    /// Both synchronized representations become virtual-absent. This is intended for a workflow
    /// that has already moved or deleted (or is about to move) the backing file on a worker
    /// thread; it updates runtime subscribers but deliberately leaves the page out of the save
    /// dirty set. Two additional invalidations happen here:
    /// - the page's undo/redo history entries are removed SELECTIVELY (per-page raster diffs are
    ///   independent across pages, so other pages keep their history; a full `clear` would
    ///   needlessly destroy it). Otherwise an undo could re-materialize the page and a later
    ///   save would resurrect the trashed PNG;
    /// - the page's detach generation is bumped, invalidating any in-flight
    ///   [`OverlaySaveSnapshot`] so a concurrent autosave/save pass cannot rewrite the file.
    pub fn detach_page_overlay(&mut self, idx: usize) -> bool {
        if idx >= self.overlays.len() {
            return false;
        }
        self.history.retain(|op| op.page_idx != idx);
        if let Some(generation) = self.detach_generations.get_mut(idx) {
            *generation = generation.wrapping_add(1);
        }
        // Evaluate every removal independently: boolean short-circuiting here would leave the
        // RGBA half materialized whenever the `ColorImage` half existed.
        let had_color = self.overlays[idx].take().is_some();
        let had_rgba = self.overlay_rgba_cache[idx].take().is_some();
        let was_save_dirty = self.save_dirty_indexes.remove(&idx);
        let changed = had_color || had_rgba || was_save_dirty;
        if changed {
            self.mark_runtime_changed(idx);
        }
        changed
    }

    /// Returns true when `snapshot`'s page has NOT been detached since the snapshot was
    /// captured, i.e. a file written from it may be kept. A false result means the writer
    /// must discard the snapshot and remove any file it already wrote from it.
    #[must_use]
    pub fn overlay_snapshot_is_current(&self, snapshot: &OverlaySaveSnapshot) -> bool {
        self.detach_generations
            .get(snapshot.page_idx)
            .is_some_and(|generation| *generation == snapshot.generation)
    }

    pub fn can_undo_overlay_history(&self) -> bool {
        self.history.can_undo()
    }

    pub fn can_redo_overlay_history(&self) -> bool {
        self.history.can_redo()
    }

    pub fn undo_overlay_history(&mut self) -> bool {
        // Take-and-restore idiom: the ops' `Ctx` is `Self`, but `history` is a
        // field of `Self`, so `self.history.undo(self)` would double-borrow.
        // `mem::replace` moves the history out (cheap: it moves a VecDeque of
        // `Arc<RasterDiff>`, cloning no payloads) against a same-config empty
        // history, applies against `self`, then puts it back.
        let mut history = self.take_history();
        let result = history.undo(self);
        self.history = history;
        match result {
            Ok(changed) => changed,
            Err(err) => {
                eprintln!("Clean overlay undo failed: {err}");
                false
            }
        }
    }

    pub fn redo_overlay_history(&mut self) -> bool {
        // See `undo_overlay_history` for the take-and-restore rationale.
        let mut history = self.take_history();
        let result = history.redo(self);
        self.history = history;
        match result {
            Ok(changed) => changed,
            Err(err) => {
                eprintln!("Clean overlay redo failed: {err}");
                false
            }
        }
    }

    /// Move the undo history out of `self`, leaving an empty history that
    /// preserves the count limit and byte budget. Used only by the
    /// take-and-restore undo/redo idiom above; the caller MUST put a history
    /// back (normally the moved-out one) before returning.
    fn take_history(&mut self) -> ActionHistory<CleanOverlayDiffOp> {
        let limit = self.history.limit();
        let replacement = match self.history.weight_budget() {
            Some(budget) => ActionHistory::with_weight_budget(limit, budget),
            None => ActionHistory::new(limit),
        };
        mem::replace(&mut self.history, replacement)
    }

    pub fn set_visible(&mut self, visible: bool) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        self.visibility_revision = self.next_change_stamp();
        self.bump_revision_unless_locked();
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn lock_updates(&mut self) {
        self.updates_lock = self.updates_lock.saturating_add(1);
    }

    pub fn unlock_updates(&mut self) {
        if self.updates_lock > 0 {
            self.updates_lock -= 1;
        }
    }

    pub fn updates_locked(&self) -> bool {
        self.updates_lock > 0
    }

    /// Revision stamp of page `idx`'s last overlay change (0 = never changed), `None` when out of
    /// range. A consumer that records the stamp its own write produced can tell later whether the
    /// page still holds exactly that write. Changes made while updates are locked share one stamp.
    #[must_use]
    pub fn page_change_revision(&self, idx: usize) -> Option<u64> {
        self.page_change_revisions.get(idx).copied()
    }

    /// Reports what changed after `known_revision`, without mutating the model.
    ///
    /// Returns `None` when `known_revision` is the current revision. Otherwise returns the current
    /// revision, `Some(visible)` iff visibility changed after `known_revision`, and every page whose
    /// overlay changed after it. Each consumer keeps its own known revision (start at 0, store
    /// `delta.revision` after applying), so several consumers of one model all receive every
    /// change regardless of who reads first. A change made while updates are locked is reported
    /// once a later change bumps the revision.
    #[must_use]
    pub fn delta_since(&self, known_revision: u64) -> Option<OverlayDelta> {
        if known_revision == self.revision {
            return None;
        }
        let changed = self
            .page_change_revisions
            .iter()
            .enumerate()
            .filter(|(_, stamp)| **stamp > known_revision)
            .map(|(idx, _)| idx)
            .collect();
        let visibility = (self.visibility_revision > known_revision).then_some(self.visible);
        Some(OverlayDelta {
            revision: self.revision,
            visibility,
            changed,
        })
    }

    pub fn save_all(&self, clean_layers_dir: &Path) -> anyhow::Result<()> {
        // Routed through the storage seam so the web build persists overlays into
        // its in-memory/IndexedDB store instead of the desktop filesystem.
        let store = ms_storage::global::storage();
        let dir_str = clean_layers_dir.to_string_lossy();
        store.create_dir_all(dir_str.as_ref())?;
        for (stem, image) in self.save_snapshots() {
            let dst = clean_layers_dir.join(clean_overlay_file_name(&stem));
            let dst_str = dst.to_string_lossy();
            // Encode straight-alpha RGBA to PNG in memory (default encoder params,
            // identical to `RgbaImage::save`) before handing bytes to storage.
            let mut buf = Vec::new();
            image.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)?;
            store.write(dst_str.as_ref(), &buf)?;
        }
        Ok(())
    }

    /// Saves only the pages that have been modified since the last `save_dirty_to` call
    /// (tracked via `save_dirty_indexes`). Clears autosave dirty tracking after writing.
    /// The destination directory is created if it does not yet exist.
    pub fn save_dirty_to(&mut self, dir: &Path) -> anyhow::Result<()> {
        // Runs entirely under `&mut self`, so a detach cannot interleave and the
        // unguarded writer is race-free here.
        let snapshots = self.take_dirty_save_snapshots();
        if let Err(err) = save_overlay_snapshots_to(dir, &snapshots) {
            self.restore_dirty_save_snapshots(&snapshots);
            return Err(err);
        }
        Ok(())
    }

    /// Returns true when there are overlay pages modified since the last `save_dirty_to`.
    pub fn has_unsaved_overlay_changes(&self) -> bool {
        !self.save_dirty_indexes.is_empty()
    }

    pub fn has_project_unsaved_changes(&self) -> bool {
        self.has_project_unsaved_changes
    }

    pub fn mark_saved_to_project(&mut self) {
        self.has_project_unsaved_changes = false;
    }

    pub fn take_dirty_save_snapshots(&mut self) -> Vec<OverlaySaveSnapshot> {
        let dirty: Vec<usize> = self.save_dirty_indexes.drain().collect();
        dirty
            .into_iter()
            .filter_map(|idx| {
                let image = self.overlay_rgba_cache.get(idx).and_then(|x| x.as_ref())?;
                if image.width() == 0 || image.height() == 0 {
                    return None;
                }
                let stem = self
                    .basenames
                    .get(idx)
                    .map_or(FALLBACK_CLEAN_STEM, |n| writer_clean_stem(Path::new(n)))
                    .to_string();
                Some(OverlaySaveSnapshot {
                    page_idx: idx,
                    stem,
                    image: Arc::clone(image),
                    generation: self.detach_generations.get(idx).copied().unwrap_or(0),
                })
            })
            .collect()
    }

    /// Puts the dirty markers of failed-to-save snapshots back, so the next save pass
    /// retries them. Snapshots whose page was detached since capture are skipped: their
    /// pixels no longer exist in the model and re-marking the page would make the next
    /// save write a stale (pre-detach) file.
    pub fn restore_dirty_save_snapshots(&mut self, snapshots: &[OverlaySaveSnapshot]) {
        // Collected first: the filter closure borrows `self` immutably, which cannot
        // overlap the mutable borrow of `save_dirty_indexes` inside `extend`.
        let current: Vec<usize> = snapshots
            .iter()
            .filter(|snapshot| self.overlay_snapshot_is_current(snapshot))
            .map(|snapshot| snapshot.page_idx)
            .collect();
        self.save_dirty_indexes.extend(current);
    }

    /// Re-queues page `idx`'s CURRENT pixels for the next autosave/save pass without recording an
    /// edit: no undo entry, no revision bump (the pixels did not change). Returns `false`, doing
    /// nothing, when the page holds no pixels (virtual/out of range) — there is nothing to write.
    ///
    /// For a worker that just deleted the page's staged file while an edit may have re-materialized
    /// the page and already had its autosave taken (see the page manager's unlink): marking it again
    /// makes the next pass (or the exit flush) rewrite the file from the model.
    pub fn mark_overlay_needs_save(&mut self, idx: usize) -> bool {
        if self.overlay_rgba_cache.get(idx).is_none_or(Option::is_none) {
            return false;
        }
        self.save_dirty_indexes.insert(idx);
        self.has_project_unsaved_changes = true;
        if let Some(gate) = &self.autosave_gate {
            gate.note_action();
        }
        true
    }

    /// Marks page `idx` changed for the canvas AND for the next save, and reports one autosave action.
    /// Called once per committed edit (a stroke's scratch commit, a clear, a snapshot apply, an undo
    /// step) — each also records one undo entry — never per rendered frame of an uncommitted stroke.
    fn mark_dirty(&mut self, idx: usize) {
        self.stamp_page_change(idx);
        self.save_dirty_indexes.insert(idx);
        self.has_project_unsaved_changes = true;
        self.bump_revision_unless_locked();
        if let Some(gate) = &self.autosave_gate {
            gate.note_action();
        }
    }

    /// Marks page `idx` changed for canvas consumers only (no save, no autosave action).
    fn mark_runtime_changed(&mut self, idx: usize) {
        self.stamp_page_change(idx);
        self.bump_revision_unless_locked();
    }

    /// The revision that will carry a change recorded now: the one `bump_revision_unless_locked`
    /// is about to produce. Under `lock_updates` no bump happens, so the stamp stays ahead of the
    /// current revision and `delta_since` reports the change once a later change bumps it.
    fn next_change_stamp(&self) -> u64 {
        self.revision.saturating_add(1)
    }

    /// Records that page `idx` changed; must be followed by `bump_revision_unless_locked`.
    fn stamp_page_change(&mut self, idx: usize) {
        let stamp = self.next_change_stamp();
        if let Some(slot) = self.page_change_revisions.get_mut(idx) {
            *slot = stamp;
        }
    }

    fn bump_revision_unless_locked(&mut self) {
        if self.updates_lock == 0 {
            self.revision = self.revision.saturating_add(1);
        }
    }

    fn normalized_overlay_size(&mut self, idx: usize, size: [usize; 2]) -> Option<[usize; 2]> {
        if idx >= self.overlays.len() || size[0] == 0 || size[1] == 0 {
            return None;
        }
        let [known_w, known_h] = self.sizes[idx];
        let target = if known_w > 0 && known_h > 0 {
            [known_w, known_h]
        } else {
            size
        };
        if self.sizes[idx] == [0, 0] {
            self.sizes[idx] = target;
        }
        Some(target)
    }

    fn ensure_overlay_storage(&mut self, idx: usize, size: [usize; 2]) -> bool {
        let overlay_reset = self
            .overlays
            .get(idx)
            .and_then(|item| item.as_ref())
            .is_none_or(|image| image.size != size);
        if overlay_reset {
            self.overlays[idx] = Some(transparent_overlay(size[0], size[1]));
        }

        let cache_reset = self
            .overlay_rgba_cache
            .get(idx)
            .and_then(|item| item.as_ref())
            .is_none_or(|image| {
                image.width() as usize != size[0] || image.height() as usize != size[1]
            });
        if cache_reset {
            let rgba = self.overlays[idx]
                .as_ref()
                .filter(|image| image.size == size)
                .map(color_image_to_rgba)
                .unwrap_or_else(|| RgbaImage::new(size[0] as u32, size[1] as u32));
            self.overlay_rgba_cache[idx] = Some(Arc::new(rgba));
        }

        overlay_reset
    }

    fn apply_overlay_snapshot(
        &mut self,
        idx: usize,
        color_image: ColorImage,
        rgba_image: Arc<RgbaImage>,
        record_history: bool,
    ) {
        // Record the reversible full-page delta BEFORE overwriting the cache, so
        // "before" is the current page and "after" is the incoming image.
        if record_history {
            self.record_full_image_diff(idx, rgba_image.as_ref());
        }
        self.overlay_rgba_cache[idx] = Some(rgba_image);
        self.overlays[idx] = Some(color_image);
        if record_history {
            self.mark_dirty(idx);
        } else {
            self.mark_runtime_changed(idx);
        }
    }

    /// Apply the reversible overlay deltas of one history entry to page `page_idx` in `dir`,
    /// updating BOTH synchronized representations in lockstep. This is the only mutation path
    /// used by undo/redo. `Forward` applies `diffs` in slice order, `Reverse` in reverse order
    /// (each delta was captured after the previous one, see [`CleanOverlayDiffOp`]).
    ///
    /// The straight-RGBA cache is the primary buffer the `RasterDiff`s mutate; the
    /// `ColorImage` is then re-derived over the changed rects via
    /// `Color32::from_rgba_unmultiplied`, keeping the pair byte-consistent under
    /// the module's straight-vs-premultiplied convention
    /// (`to_srgba_unmultiplied(ColorImage) == rgba`). Marks the page dirty and
    /// bumps the revision ONCE per entry, exactly as a forward edit does.
    ///
    /// # Errors
    /// - [`CleanOverlayDiffError::PageUnavailable`] if the page is out of range,
    ///   has zero size, or has no materialized cache.
    /// - [`CleanOverlayDiffError::Raster`] if a delta cannot be applied (image
    ///   size mismatch / corrupt payload). The deltas applied before the failing one
    ///   stay applied, are mirrored into the `ColorImage` and mark the page dirty, so the
    ///   two representations never disagree.
    fn apply_raster_diffs(
        &mut self,
        page_idx: usize,
        diffs: &[RasterDiff],
        dir: ApplyDirection,
    ) -> Result<(), CleanOverlayDiffError> {
        let Some(size) = self.sizes.get(page_idx).copied() else {
            return Err(CleanOverlayDiffError::PageUnavailable { page_idx });
        };
        if size[0] == 0 || size[1] == 0 {
            return Err(CleanOverlayDiffError::PageUnavailable { page_idx });
        }
        // Guarantee both representations exist at the page size before applying.
        self.ensure_overlay_storage(page_idx, size);
        let Some(image_size) = usize_pair_to_u32(size) else {
            return Err(CleanOverlayDiffError::PageUnavailable { page_idx });
        };

        // 1) Apply the deltas to the straight-RGBA cache (primary buffer). A page
        //    resized since the edit surfaces as a `RasterDiff` size error here.
        let (dirty, failure) = {
            let Some(cache) = self
                .overlay_rgba_cache
                .get_mut(page_idx)
                .and_then(|item| item.as_mut())
            else {
                return Err(CleanOverlayDiffError::PageUnavailable { page_idx });
            };
            let rgba = Arc::make_mut(cache);
            let mut dirty = Vec::new();
            let mut failure = None;
            let ordered: Box<dyn Iterator<Item = &RasterDiff>> = match dir {
                ApplyDirection::Forward => Box::new(diffs.iter()),
                ApplyDirection::Reverse => Box::new(diffs.iter().rev()),
            };
            for diff in ordered {
                match diff.apply(rgba.as_mut(), image_size, dir) {
                    Ok(rects) => dirty.extend(rects),
                    Err(err) => {
                        failure = Some(err);
                        break;
                    }
                }
            }
            (dirty, failure)
        };
        if dirty.is_empty() {
            return failure.map_or(Ok(()), |err| Err(err.into()));
        }

        // 2) Mirror the changed pixels into the ColorImage. `overlay_rgba_cache`
        //    (read) and `overlays` (write) are DIFFERENT fields, so these disjoint
        //    borrows coexist.
        let Some(rgba) = self
            .overlay_rgba_cache
            .get(page_idx)
            .and_then(|item| item.as_ref())
        else {
            return Err(CleanOverlayDiffError::PageUnavailable { page_idx });
        };
        let Some(overlay) = self
            .overlays
            .get_mut(page_idx)
            .and_then(|item| item.as_mut())
        else {
            return Err(CleanOverlayDiffError::PageUnavailable { page_idx });
        };
        sync_color_image_from_rgba(overlay, rgba.as_ref(), &dirty);

        self.mark_dirty(page_idx);
        failure.map_or(Ok(()), |err| Err(err.into()))
    }

    /// Copy a region's straight-RGBA pixels out of the page cache, row-major over
    /// the `w`x`h` rect at `(x, y)`. Out-of-bounds or missing pixels read as fully
    /// transparent (zeros), matching the old delta's TRANSPARENT default.
    fn copy_region_rgba(&self, idx: usize, x: usize, y: usize, w: usize, h: usize) -> Vec<u8> {
        let mut out = vec![0u8; w.saturating_mul(h).saturating_mul(4)];
        let Some(image) = self.overlay_rgba_cache.get(idx).and_then(|item| item.as_ref()) else {
            return out;
        };
        let img_w = image.width() as usize;
        let img_h = image.height() as usize;
        let raw = image.as_raw();
        for row in 0..h {
            let src_y = y + row;
            if src_y >= img_h {
                break;
            }
            for col in 0..w {
                let src_x = x + col;
                if src_x >= img_w {
                    break;
                }
                let src_idx = (src_y * img_w + src_x) * 4;
                let dst_idx = (row * w + col) * 4;
                if let (Some(src), Some(dst)) = (
                    raw.get(src_idx..src_idx + 4),
                    out.get_mut(dst_idx..dst_idx + 4),
                ) {
                    dst.copy_from_slice(src);
                }
            }
        }
        out
    }

    /// Build and record a full-page overlay delta between the current page cache
    /// and the incoming `after` image. Skips recording when nothing changed.
    fn record_full_image_diff(&mut self, idx: usize, after: &RgbaImage) {
        let w = after.width();
        let h = after.height();
        if w == 0 || h == 0 {
            return;
        }
        let after_bytes = after.as_raw();
        // "Before" is the current straight-RGBA page; a missing or mismatched page
        // is treated as fully transparent (parity with the old delta which
        // defaulted absent pixels to TRANSPARENT).
        let fallback: Vec<u8>;
        let before_bytes: &[u8] =
            match self.overlay_rgba_cache.get(idx).and_then(|item| item.as_ref()) {
                Some(image) if image.width() == w && image.height() == h => image.as_raw(),
                _ => {
                    fallback = vec![0u8; after_bytes.len()];
                    &fallback
                }
            };
        match RasterDiff::from_rgba(before_bytes, after_bytes, [w, h], OVERLAY_HISTORY_TILE_SIDE) {
            Ok(diff) if diff.is_empty() => {}
            Ok(diff) => self.history.record(CleanOverlayDiffOp {
                page_idx: idx,
                diffs: Arc::from([diff]),
                dir: ApplyDirection::Forward,
                label: overlay_edit_label(),
                stamp: None,
            }),
            Err(err) => {
                eprintln!("Failed to build full-page clean overlay undo diff (page {idx}): {err}");
            }
        }
    }
}

/// Builds the region overlay delta of page `idx` from region-local `before`/`after` straight-RGBA
/// buffers; `region` is the rect in page pixels, `image_size` the page size. `None` when nothing
/// changed (a no-op edit records no history entry) or the delta cannot be built (logged).
fn build_region_diff(
    idx: usize,
    region: RegionPx,
    image_size: [usize; 2],
    before: &[u8],
    after: &[u8],
) -> Option<RasterDiff> {
    let (Some(origin), Some(region_dims), Some(dims)) = (
        usize_pair_to_u32([region.x, region.y]),
        usize_pair_to_u32([region.w, region.h]),
        usize_pair_to_u32(image_size),
    ) else {
        return None;
    };
    match RasterDiff::from_region_pixels(before, after, origin, region_dims, dims, OVERLAY_HISTORY_TILE_SIDE) {
        Ok(diff) if diff.is_empty() => None,
        Ok(diff) => Some(diff),
        Err(err) => {
            eprintln!("Failed to build region clean overlay undo diff (page {idx}): {err}");
            None
        }
    }
}

fn numeric_first_key(path: &Path) -> (u8, String, u8, String) {
    let base = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let ext_weight = match ext.as_str() {
        "png" => 0,
        "jpg" | "jpeg" => 1,
        _ => 2,
    };
    if stem.chars().all(|c| c.is_ascii_digit()) && !stem.is_empty() {
        let num = stem.parse::<u64>().unwrap_or(0);
        return (
            0,
            format!("{num:020}"),
            ext_weight,
            base.to_ascii_lowercase(),
        );
    }
    (
        1,
        stem.to_ascii_lowercase(),
        ext_weight,
        base.to_ascii_lowercase(),
    )
}

fn transparent_overlay(w: usize, h: usize) -> ColorImage {
    ColorImage::filled([w, h], egui::Color32::TRANSPARENT)
}

pub fn save_overlay_snapshots_to(
    dir: &Path,
    snapshots: &[OverlaySaveSnapshot],
) -> anyhow::Result<()> {
    if snapshots.is_empty() {
        return Ok(());
    }
    // Routed through the storage seam (web build writes to its virtual store).
    let store = ms_storage::global::storage();
    let dir_str = dir.to_string_lossy();
    store.create_dir_all(dir_str.as_ref())?;
    for snapshot in snapshots {
        let dst = dir.join(snapshot.file_name());
        let dst_str = dst.to_string_lossy();
        // Encode straight-alpha RGBA to PNG in memory (default encoder params,
        // identical to `RgbaImage::save`) before handing bytes to storage.
        let mut buf = Vec::new();
        snapshot
            .image
            .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)?;
        store.write(dst_str.as_ref(), &buf)?;
    }
    Ok(())
}

/// Writes `snapshots` to `dir/<stem>.png` like [`save_overlay_snapshots_to`], but guards
/// every page against a concurrent [`CleanOverlaysModel::detach_page_overlay`]: a page whose
/// detach generation moved on is skipped before writing, and re-checked under a short model
/// lock AFTER its write — a file written for a page detached mid-write is removed again, so
/// an in-flight save can never resurrect a detached clean layer. Use this from every writer
/// that persists snapshots without holding the model lock.
///
/// # Errors
/// Returns the first encode/write failure. A poisoned model lock aborts with an error before
/// any further writes (the guard cannot be evaluated).
pub fn save_overlay_snapshots_guarded(
    dir: &Path,
    snapshots: &[OverlaySaveSnapshot],
    model: &std::sync::Mutex<CleanOverlaysModel>,
) -> anyhow::Result<()> {
    if snapshots.is_empty() {
        return Ok(());
    }
    let store = ms_storage::global::storage();
    let dir_str = dir.to_string_lossy();
    store.create_dir_all(dir_str.as_ref())?;
    for snapshot in snapshots {
        // Cheap early skip: the page was already detached, do not even encode.
        {
            let guard = model
                .lock()
                .map_err(|_| anyhow::anyhow!("clean overlay model lock is poisoned"))?;
            if !guard.overlay_snapshot_is_current(snapshot) {
                continue;
            }
        }
        let dst = dir.join(snapshot.file_name());
        let dst_str = dst.to_string_lossy();
        let mut buf = Vec::new();
        snapshot
            .image
            .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)?;
        store.write(dst_str.as_ref(), &buf)?;
        // Post-write reconcile: a detach that raced the (lock-free) encode/write above
        // has already bumped the generation, so the file just written is stale.
        let stale = {
            let guard = model
                .lock()
                .map_err(|_| anyhow::anyhow!("clean overlay model lock is poisoned"))?;
            !guard.overlay_snapshot_is_current(snapshot)
        };
        if stale {
            // The detach worker may have trashed the file already; a missing file is fine.
            match store.remove_file(dst_str.as_ref()) {
                Ok(()) | Err(ms_storage::StorageError::NotFound(_)) => {}
                Err(err) => {
                    ms_log::runtime_log::log_warn(format!(
                        "[clean-overlays] could not remove stale overlay written during detach: {}: {err}",
                        dst.display()
                    ));
                }
            }
        }
    }
    Ok(())
}

fn color_image_to_rgba(image: &ColorImage) -> image::RgbaImage {
    let mut raw = Vec::with_capacity(image.pixels.len() * 4);
    for px in &image.pixels {
        raw.extend_from_slice(&px.to_srgba_unmultiplied());
    }
    image::RgbaImage::from_raw(image.size[0] as u32, image.size[1] as u32, raw)
        .unwrap_or_else(|| image::RgbaImage::new(image.size[0] as u32, image.size[1] as u32))
}

fn rgba_image_bytes(image: &RgbaImage) -> u64 {
    u64::from(image.width())
        .saturating_mul(u64::from(image.height()))
        .saturating_mul(4)
}

fn rgba_is_fully_transparent(image: &RgbaImage) -> bool {
    image.as_raw().as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 0)
}

fn write_color32_as_straight_rgba(raw: &mut [u8], raw_idx: usize, color: egui::Color32) {
    if raw_idx.saturating_add(3) >= raw.len() {
        return;
    }
    let [r, g, b, a] = color.to_srgba_unmultiplied();
    raw[raw_idx] = r;
    raw[raw_idx + 1] = g;
    raw[raw_idx + 2] = b;
    raw[raw_idx + 3] = a;
}

/// Convert a `[usize; 2]` pixel pair into a `[u32; 2]`, or `None` if either
/// component exceeds `u32` (unreachable for realistic image dimensions). Keeps the
/// raster-diff conversions free of lossy `as` casts.
fn usize_pair_to_u32(pair: [usize; 2]) -> Option<[u32; 2]> {
    Some([
        u32::try_from(pair[0]).ok()?,
        u32::try_from(pair[1]).ok()?,
    ])
}

/// Fixed label for clean-overlay undo entries (not currently surfaced in the UI;
/// present for history/logging parity with the unified action system).
fn overlay_edit_label() -> String {
    "clean overlay edit".to_string()
}


/// Re-derive the `ColorImage` pixels over the changed `dirty` rects from the
/// straight-RGBA cache, keeping the two representations byte-consistent.
///
/// Uses `Color32::from_rgba_unmultiplied`, the inverse of the
/// `to_srgba_unmultiplied` used to build the RGBA cache, so
/// `to_srgba_unmultiplied(result) == rgba` holds for every synced pixel (the
/// module's dual-representation invariant). Out-of-bounds rects are clamped, never
/// panicking.
fn sync_color_image_from_rgba(overlay: &mut ColorImage, rgba: &RgbaImage, dirty: &[DirtyRect]) {
    let ow = overlay.size[0];
    let oh = overlay.size[1];
    let iw = rgba.width() as usize;
    let ih = rgba.height() as usize;
    let raw = rgba.as_raw();
    for rect in dirty {
        let ox = rect.origin_px[0] as usize;
        let oy = rect.origin_px[1] as usize;
        let rw = rect.size_px[0] as usize;
        let rh = rect.size_px[1] as usize;
        for row in 0..rh {
            let y = oy + row;
            if y >= oh || y >= ih {
                break;
            }
            for col in 0..rw {
                let x = ox + col;
                if x >= ow || x >= iw {
                    break;
                }
                let src_idx = (y * iw + x) * 4;
                let Some(px) = raw.get(src_idx..src_idx + 4) else {
                    continue;
                };
                let color = egui::Color32::from_rgba_unmultiplied(px[0], px[1], px[2], px[3]);
                if let Some(dst) = overlay.pixels.get_mut(y * ow + x) {
                    *dst = color;
                }
            }
        }
    }
}

fn blit_scaled_chunk_color_image(
    dst: &mut ColorImage,
    target_x: usize,
    target_y: usize,
    target_w: usize,
    target_h: usize,
    chunk: &ColorImage,
) {
    if target_w == 0 || target_h == 0 || chunk.size[0] == 0 || chunk.size[1] == 0 {
        return;
    }
    let dst_w = dst.size[0];
    let dst_h = dst.size[1];
    for y in 0..target_h {
        let src_y = (y * chunk.size[1] / target_h).min(chunk.size[1] - 1);
        let dst_y = target_y + y;
        if dst_y >= dst_h {
            break;
        }
        for x in 0..target_w {
            let src_x = (x * chunk.size[0] / target_w).min(chunk.size[0] - 1);
            let dst_x = target_x + x;
            if dst_x >= dst_w {
                break;
            }
            let src_idx = src_y.saturating_mul(chunk.size[0]).saturating_add(src_x);
            let dst_idx = dst_y.saturating_mul(dst_w).saturating_add(dst_x);
            if let (Some(src_px), Some(dst_px)) =
                (chunk.pixels.get(src_idx), dst.pixels.get_mut(dst_idx))
            {
                *dst_px = *src_px;
            }
        }
    }
}

fn blit_scaled_chunk_rgba(
    dst: &mut RgbaImage,
    target_x: usize,
    target_y: usize,
    target_w: usize,
    target_h: usize,
    chunk: &ColorImage,
) {
    if target_w == 0 || target_h == 0 || chunk.size[0] == 0 || chunk.size[1] == 0 {
        return;
    }
    let dst_w = dst.width() as usize;
    let dst_h = dst.height() as usize;
    let raw = dst.as_mut();
    for y in 0..target_h {
        let src_y = (y * chunk.size[1] / target_h).min(chunk.size[1] - 1);
        let dst_y = target_y + y;
        if dst_y >= dst_h {
            break;
        }
        for x in 0..target_w {
            let src_x = (x * chunk.size[0] / target_w).min(chunk.size[0] - 1);
            let dst_x = target_x + x;
            if dst_x >= dst_w {
                break;
            }
            let src_idx = src_y.saturating_mul(chunk.size[0]).saturating_add(src_x);
            let Some(src_px) = chunk.pixels.get(src_idx) else {
                continue;
            };
            let dst_idx = dst_y
                .saturating_mul(dst_w)
                .saturating_add(dst_x)
                .saturating_mul(4);
            if dst_idx.saturating_add(3) >= raw.len() {
                continue;
            }
            write_color32_as_straight_rgba(raw, dst_idx, *src_px);
        }
    }
}

fn resize_nearest(src: &ColorImage, dst_w: usize, dst_h: usize) -> ColorImage {
    if src.size[0] == 0 || src.size[1] == 0 || dst_w == 0 || dst_h == 0 {
        return ColorImage::filled([dst_w.max(1), dst_h.max(1)], egui::Color32::TRANSPARENT);
    }
    let src_w = src.size[0];
    let src_h = src.size[1];
    let mut out = ColorImage::filled([dst_w, dst_h], egui::Color32::TRANSPARENT);
    for y in 0..dst_h {
        let sy = y.saturating_mul(src_h) / dst_h;
        for x in 0..dst_w {
            let sx = x.saturating_mul(src_w) / dst_w;
            let sidx = sy.saturating_mul(src_w).saturating_add(sx);
            let didx = y.saturating_mul(dst_w).saturating_add(x);
            if let (Some(src_px), Some(dst_px)) = (src.pixels.get(sidx), out.pixels.get_mut(didx)) {
                *dst_px = *src_px;
            }
        }
    }
    out
}

/// Returns the amount of free (available) RAM in bytes.
///
/// The value comes from the one host-RAM owner, `ms_memory::current_memory_availability`
/// (no subprocess on any platform, so it is cheap enough for the per-page GUI-thread
/// eviction path). Returns `u64::MAX` where the value cannot be determined, which
/// callers treat as "no free-memory limit".
fn free_memory_bytes() -> u64 {
    ms_memory::current_memory_availability().map_or(u64::MAX, |memory| memory.available_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn single_page_model() -> CleanOverlaysModel {
        CleanOverlaysModel::new_from_pages(&[PathBuf::from("001.png")])
    }

    fn multi_page_model(count: usize) -> CleanOverlaysModel {
        let pages = (0..count)
            .map(|idx| PathBuf::from(format!("{idx:03}.png")))
            .collect::<Vec<_>>();
        CleanOverlaysModel::new_from_pages(&pages)
    }

    #[test]
    fn color_image_to_rgba_writes_straight_alpha_rgb() {
        let mut image = ColorImage::filled([1, 1], egui::Color32::TRANSPARENT);
        image.pixels[0] = egui::Color32::from_rgba_unmultiplied(255, 255, 255, 128);

        let rgba = color_image_to_rgba(&image);

        assert_eq!(rgba.as_raw().as_slice(), &[255, 255, 255, 128]);
    }

    /// Discarding the stamped redo future keeps an unstamped step that is redone before it and drops
    /// the stamped step and everything after it.
    #[test]
    fn discard_stamped_redo_keeps_earlier_unstamped_steps() {
        let mut model = single_page_model();
        let region = RegionPx { x: 0, y: 0, w: 1, h: 1 };
        assert!(model.replace_region(0, [1, 1], region, &ColorImage::filled([1, 1], egui::Color32::RED)));
        assert!(model.replace_region_stamped(0, [1, 1], region, &ColorImage::filled([1, 1], egui::Color32::BLUE), 3));
        assert!(model.undo_overlay_history());
        assert!(model.undo_overlay_history());
        assert!(model.discard_stamped_redo());
        assert!(model.redo_overlay_history(), "the unstamped step undone last is still redoable");
        assert!(!model.redo_overlay_history(), "the stamped step is gone");
        assert!(!model.discard_stamped_redo(), "nothing stamped is left");
    }

    /// A stamped write is read back on top of the undo stack, then of the redo stack after an undo;
    /// an unstamped write on top reads as no stamp.
    #[test]
    fn a_stamped_region_write_peeks_its_stamp_on_both_stacks() {
        let mut model = single_page_model();
        let chunk = ColorImage::filled([1, 1], egui::Color32::RED);
        let region = RegionPx { x: 0, y: 0, w: 1, h: 1 };
        assert!(model.replace_region_stamped(0, [1, 1], region, &chunk, 7));
        assert_eq!(model.peek_undo_stamp(), Some(7));
        assert!(model.undo_overlay_history());
        assert_eq!(model.peek_undo_stamp(), None);
        assert_eq!(model.peek_redo_stamp(), Some(7), "the undone entry keeps its stamp");
        assert!(model.redo_overlay_history());
        let other = ColorImage::filled([1, 1], egui::Color32::BLUE);
        assert!(model.replace_region(0, [1, 1], region, &other));
        assert!(model.can_undo_overlay_history());
        assert_eq!(model.peek_undo_stamp(), None, "another writer's entry carries no stamp");
    }

    #[test]
    fn replace_region_updates_save_cache_with_straight_alpha_rgb() {
        let mut model = single_page_model();
        let chunk = ColorImage::filled(
            [1, 1],
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 128),
        );

        assert!(model.replace_region(0, [1, 1], RegionPx { x: 0, y: 0, w: 1, h: 1 }, &chunk));

        let Some(rgba) = model.overlay_rgba(0) else {
            panic!("overlay rgba cache was not populated");
        };
        assert_eq!(rgba.as_raw().as_slice(), &[255, 255, 255, 128]);
    }

    #[test]
    fn overlay_history_keeps_straight_alpha_save_cache_after_redo() {
        let mut model = single_page_model();
        let chunk = ColorImage::filled(
            [1, 1],
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 128),
        );

        assert!(model.replace_region(0, [1, 1], RegionPx { x: 0, y: 0, w: 1, h: 1 }, &chunk));
        assert!(model.undo_overlay_history());
        assert!(model.redo_overlay_history());

        let Some(color_image) = model.get(0) else {
            panic!("overlay color image was not populated");
        };
        assert_eq!(
            color_image.pixels[0].to_srgba_unmultiplied(),
            [255, 255, 255, 128]
        );
        let Some(rgba) = model.overlay_rgba(0) else {
            panic!("overlay rgba cache was not populated");
        };
        assert_eq!(rgba.as_raw().as_slice(), &[255, 255, 255, 128]);
    }

    fn solid_chunk(r: u8, g: u8, b: u8, a: u8) -> ColorImage {
        ColorImage::filled([1, 1], egui::Color32::from_rgba_unmultiplied(r, g, b, a))
    }

    #[test]
    fn region_edit_syncs_both_reps_and_round_trips() {
        let mut model = single_page_model();
        let chunk = solid_chunk(255, 255, 255, 255);
        assert!(model.get(0).is_none());

        // Forward edit mutates BOTH representations.
        assert!(model.replace_region(0, [2, 2], RegionPx { x: 0, y: 0, w: 1, h: 1 }, &chunk));
        let Some(color) = model.get(0) else {
            panic!("overlay color image was not populated");
        };
        assert_eq!(color.pixels[0].to_srgba_unmultiplied(), [255, 255, 255, 255]);
        let Some(rgba) = model.overlay_rgba(0) else {
            panic!("overlay rgba cache was not populated");
        };
        assert_eq!(&rgba.as_raw()[0..4], &[255, 255, 255, 255]);
        assert!(model.can_undo_overlay_history());

        // Undo restores BOTH to the pre-edit transparent pixels.
        assert!(model.undo_overlay_history());
        let Some(color) = model.get(0) else {
            panic!("overlay color image missing after undo");
        };
        assert_eq!(color.pixels[0], egui::Color32::TRANSPARENT);
        let Some(rgba) = model.overlay_rgba(0) else {
            panic!("overlay rgba cache missing after undo");
        };
        assert_eq!(&rgba.as_raw()[0..4], &[0, 0, 0, 0]);

        // Redo restores BOTH to the post-edit pixels.
        assert!(model.redo_overlay_history());
        let Some(color) = model.get(0) else {
            panic!("overlay color image missing after redo");
        };
        assert_eq!(color.pixels[0].to_srgba_unmultiplied(), [255, 255, 255, 255]);
        let Some(rgba) = model.overlay_rgba(0) else {
            panic!("overlay rgba cache missing after redo");
        };
        assert_eq!(&rgba.as_raw()[0..4], &[255, 255, 255, 255]);
    }

    #[test]
    fn full_replace_snapshot_round_trips_both_reps() {
        let mut model = single_page_model();
        let mut white = RgbaImage::new(2, 2);
        for px in white.pixels_mut() {
            *px = image::Rgba([255, 255, 255, 255]);
        }
        model.replace_from_rgba(0, white);
        assert!(model.can_undo_overlay_history());

        assert!(model.undo_overlay_history());
        let Some(rgba) = model.overlay_rgba(0) else {
            panic!("overlay rgba cache missing after undo");
        };
        assert!(rgba.as_raw().iter().all(|&b| b == 0));
        let Some(color) = model.get(0) else {
            panic!("overlay color image missing after undo");
        };
        assert!(color.pixels.iter().all(|px| *px == egui::Color32::TRANSPARENT));

        assert!(model.redo_overlay_history());
        let Some(rgba) = model.overlay_rgba(0) else {
            panic!("overlay rgba cache missing after redo");
        };
        assert!(rgba.as_raw().iter().all(|&b| b == 255));
    }

    #[test]
    fn identical_region_edit_is_not_recorded() {
        let mut model = single_page_model();
        assert!(model.ensure_overlay(0, [2, 2]));
        let transparent = ColorImage::filled([2, 2], egui::Color32::TRANSPARENT);
        // Overwriting transparent with transparent changes nothing.
        assert!(model.replace_region(0, [2, 2], RegionPx { x: 0, y: 0, w: 2, h: 2 }, &transparent));
        assert!(!model.can_undo_overlay_history());
    }

    #[test]
    fn new_edit_truncates_redo_branch() {
        let mut model = single_page_model();
        let a = solid_chunk(255, 0, 0, 255);
        let b = solid_chunk(0, 255, 0, 255);
        let c = solid_chunk(0, 0, 255, 255);
        assert!(model.replace_region(0, [4, 4], RegionPx { x: 0, y: 0, w: 1, h: 1 }, &a));
        assert!(model.replace_region(0, [4, 4], RegionPx { x: 0, y: 0, w: 1, h: 1 }, &b));
        assert!(model.undo_overlay_history());
        assert!(model.can_redo_overlay_history());
        // A fresh commit abandons the redoable future.
        assert!(model.replace_region(0, [4, 4], RegionPx { x: 1, y: 1, w: 1, h: 1 }, &c));
        assert!(!model.can_redo_overlay_history());
    }

    #[test]
    fn tiny_weight_budget_evicts_oldest_but_keeps_one() {
        let mut model = single_page_model();
        // A budget far below any single compressed diff exercises eviction while
        // the `len > 1` guard keeps the newest step undoable.
        model.history.set_weight_budget(Some(4));
        for color in [
            solid_chunk(255, 0, 0, 255),
            solid_chunk(0, 255, 0, 255),
            solid_chunk(0, 0, 255, 255),
        ] {
            assert!(model.replace_region(0, [4, 4], RegionPx { x: 0, y: 0, w: 1, h: 1 }, &color));
        }
        assert!(model.can_undo_overlay_history());
        assert_eq!(model.history.undo_len(), 1);
        assert!(model.history.undo_weight() > 4);
    }

    #[test]
    fn loaded_transparent_overlay_stays_virtual_absent() {
        let mut model = single_page_model();
        let rgba = Arc::new(RgbaImage::new(2, 2));
        let color = ColorImage::filled([2, 2], egui::Color32::TRANSPARENT);

        model.load_prepared_overlay(0, rgba, color);

        assert!(model.is_overlay_virtual_absent(0));
        assert!(model.get(0).is_none());
        assert!(model.overlay_rgba(0).is_none());
        assert!(model.save_snapshots().is_empty());
    }

    #[test]
    fn edited_empty_overlay_materializes_and_is_dirty() {
        let mut model = single_page_model();

        assert!(model.ensure_overlay(0, [2, 2]));

        assert!(!model.is_overlay_virtual_absent(0));
        assert!(model.get(0).is_some());
        assert!(model.overlay_rgba(0).is_some());
        assert!(model.has_unsaved_overlay_changes());
    }

    #[test]
    fn detach_overlay_restores_virtual_absence_without_save_dirty() {
        let mut model = single_page_model();
        model.replace_from_rgba(0, RgbaImage::new(4, 4));
        assert!(model.save_dirty_indexes.contains(&0));
        assert!(model.detach_page_overlay(0));
        assert!(model.is_overlay_virtual_absent(0));
        assert!(!model.save_dirty_indexes.contains(&0));
    }

    #[test]
    fn mark_overlay_needs_save_requeues_only_pages_with_pixels() {
        let mut model = multi_page_model(2);
        model.replace_from_rgba(0, opaque_image(4));
        let revision = model.revision();
        let can_undo = model.can_undo_overlay_history();
        assert_eq!(model.take_dirty_save_snapshots().len(), 1);
        assert!(!model.has_unsaved_overlay_changes());

        assert!(model.mark_overlay_needs_save(0));
        assert_eq!(model.revision(), revision, "no pixel change, no revision bump");
        assert_eq!(model.can_undo_overlay_history(), can_undo, "no undo entry is recorded");
        let snapshots = model.take_dirty_save_snapshots();
        assert_eq!(snapshots.iter().map(|snapshot| snapshot.page_idx).collect::<Vec<_>>(), [0]);

        assert!(!model.mark_overlay_needs_save(1), "a virtual page has nothing to write");
        assert!(!model.mark_overlay_needs_save(2), "out of range");
        assert!(!model.has_unsaved_overlay_changes());
    }

    fn opaque_image(side: u32) -> RgbaImage {
        let mut image = RgbaImage::new(side, side);
        for px in image.pixels_mut() {
            *px = image::Rgba([255, 255, 255, 255]);
        }
        image
    }

    #[test]
    fn undo_after_detach_does_not_rematerialize_page() {
        let mut model = single_page_model();
        model.replace_from_rgba(0, opaque_image(4));
        assert!(model.can_undo_overlay_history());

        assert!(model.detach_page_overlay(0));

        // The page's history entries are gone: undo has nothing to replay, so a
        // later save cannot recreate the trashed PNG.
        assert!(!model.can_undo_overlay_history());
        assert!(!model.undo_overlay_history());
        assert!(model.is_overlay_virtual_absent(0));
        assert!(model.take_dirty_save_snapshots().is_empty());
    }

    #[test]
    fn detach_invalidates_history_selectively_per_page() {
        let mut model = multi_page_model(2);
        model.replace_from_rgba(0, opaque_image(4));
        model.replace_from_rgba(1, opaque_image(4));

        assert!(model.detach_page_overlay(0));

        // Page 1 keeps its undo step; undoing it must not touch the detached page.
        assert!(model.can_undo_overlay_history());
        assert!(model.undo_overlay_history());
        assert!(model.is_overlay_virtual_absent(0));
    }

    #[test]
    fn detach_invalidates_in_flight_save_snapshots() {
        let mut model = single_page_model();
        model.replace_from_rgba(0, opaque_image(4));
        let snapshots = model.take_dirty_save_snapshots();
        assert_eq!(snapshots.len(), 1);
        assert!(model.overlay_snapshot_is_current(&snapshots[0]));

        assert!(model.detach_page_overlay(0));

        assert!(!model.overlay_snapshot_is_current(&snapshots[0]));
        // The failure-path restore must skip the stale snapshot so the next save
        // pass does not resurrect the detached page.
        model.restore_dirty_save_snapshots(&snapshots);
        assert!(model.take_dirty_save_snapshots().is_empty());
    }

    #[test]
    fn guarded_save_does_not_resurrect_detached_page() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("staging");
        let model = std::sync::Mutex::new(single_page_model());
        let file = dir.join("001.png");

        // Deterministic model of the race: snapshots taken BEFORE the detach, the
        // write attempted AFTER it — the guarded writer must leave no file behind.
        let snapshots = {
            let mut guard = model.lock().expect("model lock");
            guard.replace_from_rgba(0, opaque_image(4));
            guard.take_dirty_save_snapshots()
        };
        assert_eq!(snapshots.len(), 1);
        assert!(model.lock().expect("model lock").detach_page_overlay(0));
        save_overlay_snapshots_guarded(&dir, &snapshots, &model)?;
        assert!(!file.exists(), "stale snapshot must not be persisted");

        // A snapshot taken after a re-attach carries the new generation and is written.
        let snapshots = {
            let mut guard = model.lock().expect("model lock");
            guard.replace_from_rgba(0, opaque_image(4));
            guard.take_dirty_save_snapshots()
        };
        save_overlay_snapshots_guarded(&dir, &snapshots, &model)?;
        assert!(file.exists(), "current snapshot must be persisted");
        Ok(())
    }

    #[test]
    fn page_cache_item_limit_evicts_lru_but_keeps_pinned_window() {
        let mut model = multi_page_model(4);
        model.set_page_cache_policy(PageCachePolicy {
            byte_limit: None,
            item_limit: Some(2),
            pinned_window: Some(PageCacheWindow {
                center_idx: 0,
                radius: 0,
            }),
        });

        for idx in 0..4 {
            assert!(model.store_cached_page_rgba(idx, RgbaImage::new(1, 1)));
        }

        assert!(model.has_cached_page_rgba(0));
        assert!(!model.has_cached_page_rgba(1));
        assert!(!model.has_cached_page_rgba(2));
        assert!(model.has_cached_page_rgba(3));
    }

    #[test]
    fn the_memory_profile_is_kept() {
        let mut model = multi_page_model(1);
        assert_eq!(model.memory_profile(), MemoryProfile::default());
        model.set_memory_profile(MemoryProfile::Maximum);
        assert_eq!(model.memory_profile(), MemoryProfile::Maximum);
    }

    #[test]
    fn cache_eviction_request_reports_source_page_bytes() {
        let mut model = multi_page_model(3);
        model.set_page_cache_policy(PageCachePolicy {
            byte_limit: None,
            item_limit: None,
            pinned_window: None,
        });
        assert!(model.store_cached_page_rgba(0, RgbaImage::new(2, 2)));
        assert!(model.store_cached_page_rgba(1, RgbaImage::new(2, 2)));
        assert!(model.cached_page_rgba(0).is_some());

        let mut request = CacheEvictionRequest {
            profile: MemoryProfile::Medium,
            pressure: MemoryPressure::Soft,
            target_free_bytes: 16,
            pinned_pages: BTreeSet::new(),
        };
        request.pinned_pages.insert(1);
        let report = model.evict_cache(&request);

        assert_eq!(report.estimated_freed_bytes, 16);
        assert_eq!(report.resources.len(), 1);
        assert_eq!(report.resources[0].page_idx, Some(0));
        assert!(!model.has_cached_page_rgba(0));
        assert!(model.has_cached_page_rgba(1));
    }

    fn opaque_pixel() -> ColorImage {
        ColorImage::filled([1, 1], egui::Color32::from_rgba_unmultiplied(10, 20, 30, 255))
    }

    /// Applies a delta the way a consumer does and returns its pages; panics when nothing changed.
    fn consume(model: &CleanOverlaysModel, known: &mut u64) -> Vec<usize> {
        let Some(delta) = model.delta_since(*known) else {
            panic!("expected a delta after known revision {known}");
        };
        *known = delta.revision;
        delta.changed
    }

    #[test]
    fn delta_since_delivers_same_pages_to_every_consumer_regardless_of_read_order() {
        let mut model = multi_page_model(4);
        let mut cleaning = model.revision();
        let mut typing = model.revision();

        assert!(model.replace_region(1, [1, 1], RegionPx { x: 0, y: 0, w: 1, h: 1 }, &opaque_pixel()));
        assert!(model.replace_region(3, [1, 1], RegionPx { x: 0, y: 0, w: 1, h: 1 }, &opaque_pixel()));

        assert_eq!(consume(&model, &mut cleaning), vec![1, 3]);
        assert_eq!(consume(&model, &mut typing), vec![1, 3], "first reader must not drain the second");
        assert_eq!(cleaning, typing);
    }

    #[test]
    fn delta_since_delivers_undo_to_a_consumer_that_has_not_seen_the_edits() {
        let mut model = multi_page_model(3);
        let mut cleaning = model.revision();
        let mut typing = model.revision();

        assert!(model.replace_region(2, [1, 1], RegionPx { x: 0, y: 0, w: 1, h: 1 }, &opaque_pixel()));
        assert_eq!(consume(&model, &mut cleaning), vec![2]);
        assert!(model.undo_overlay_history());
        assert_eq!(consume(&model, &mut cleaning), vec![2]);

        assert_eq!(consume(&model, &mut typing), vec![2]);
        assert!(model.delta_since(typing).is_none());
        assert!(model.delta_since(cleaning).is_none());
    }

    #[test]
    fn delta_since_reports_only_pages_changed_after_the_known_revision() {
        let mut model = multi_page_model(3);
        let mut early = model.revision();
        assert!(model.replace_region(0, [1, 1], RegionPx { x: 0, y: 0, w: 1, h: 1 }, &opaque_pixel()));
        let mut late = model.revision();
        assert!(model.replace_region(1, [1, 1], RegionPx { x: 0, y: 0, w: 1, h: 1 }, &opaque_pixel()));

        assert_eq!(consume(&model, &mut late), vec![1]);
        assert_eq!(consume(&model, &mut early), vec![0, 1]);
    }

    #[test]
    fn delta_since_reports_visibility_change_to_every_consumer() {
        let mut model = multi_page_model(2);
        let fresh = model.delta_since(0);
        assert_eq!(fresh.map(|delta| delta.visibility), Some(Some(true)), "a fresh consumer learns the visibility");

        let known = model.revision();
        model.set_visible(false);
        for _consumer in 0..2 {
            let Some(delta) = model.delta_since(known) else {
                panic!("visibility change must produce a delta");
            };
            assert_eq!(delta.visibility, Some(false));
            assert!(delta.changed.is_empty());
        }

        let after_visibility = model.revision();
        assert!(model.replace_region(0, [1, 1], RegionPx { x: 0, y: 0, w: 1, h: 1 }, &opaque_pixel()));
        let Some(delta) = model.delta_since(after_visibility) else {
            panic!("page change must produce a delta");
        };
        assert_eq!(delta.visibility, None, "visibility did not change after the known revision");
    }

    #[test]
    fn delta_since_is_none_without_changes_and_does_not_mutate() {
        let mut model = multi_page_model(2);
        let known = model.revision();
        assert!(model.delta_since(known).is_none());
        model.set_visible(true);
        assert!(model.delta_since(known).is_none(), "setting the same visibility is not a change");

        assert!(model.replace_region(0, [1, 1], RegionPx { x: 0, y: 0, w: 1, h: 1 }, &opaque_pixel()));
        let first = model.delta_since(known);
        assert_eq!(model.delta_since(known), first, "reading a delta must not consume it");
    }

    #[test]
    fn delta_since_reports_runtime_only_changes() {
        let mut model = multi_page_model(2);
        let known = model.revision();
        assert!(model.replace_region(1, [1, 1], RegionPx { x: 0, y: 0, w: 1, h: 1 }, &opaque_pixel()));
        let mut after_edit = model.revision();
        assert!(model.detach_page_overlay(1));
        assert_eq!(consume(&model, &mut after_edit), vec![1]);
        assert!(model.get(1).is_none());
        assert_eq!(model.delta_since(known).map(|delta| delta.changed), Some(vec![1]));
    }

    #[test]
    fn locked_change_is_reported_with_the_next_revision_bump() {
        let mut model = multi_page_model(3);
        let mut known = model.revision();
        model.lock_updates();
        assert!(model.replace_region(0, [1, 1], RegionPx { x: 0, y: 0, w: 1, h: 1 }, &opaque_pixel()));
        assert!(model.delta_since(known).is_none(), "no revision bump while locked");
        model.unlock_updates();
        assert!(model.replace_region(2, [1, 1], RegionPx { x: 0, y: 0, w: 1, h: 1 }, &opaque_pixel()));
        assert_eq!(consume(&model, &mut known), vec![0, 2]);
    }

    /// A `w`x`h` chunk whose pixel `(x, y)` is opaque with a colour derived from its position and
    /// `seed`, so a wrongly placed or scaled blit shows up in a pixel comparison. Opaque, so the
    /// premultiplied `ColorImage` round-trips through straight RGBA exactly.
    fn patterned_chunk(w: usize, h: usize, seed: u8) -> ColorImage {
        let mut image = ColorImage::filled([w, h], egui::Color32::TRANSPARENT);
        for y in 0..h {
            for x in 0..w {
                let r = u8::try_from(x % 251).unwrap_or(0).wrapping_add(seed);
                let g = u8::try_from(y % 251).unwrap_or(0).wrapping_mul(3);
                image.pixels[y * w + x] = egui::Color32::from_rgba_unmultiplied(r, g, seed, 255);
            }
        }
        image
    }

    fn rgba_bytes(model: &CleanOverlaysModel, idx: usize) -> Vec<u8> {
        match model.overlay_rgba(idx) {
            Some(image) => image.as_raw().clone(),
            None => panic!("overlay rgba cache of page {idx} is missing"),
        }
    }

    fn color_pixels(model: &CleanOverlaysModel, idx: usize) -> Vec<egui::Color32> {
        match model.get(idx) {
            Some(image) => image.pixels.clone(),
            None => panic!("overlay color image of page {idx} is missing"),
        }
    }

    #[test]
    fn grouped_write_is_one_undo_step_for_every_rect() {
        let mut model = single_page_model();
        let a = patterned_chunk(3, 2, 10);
        let b = patterned_chunk(2, 3, 90);
        let regions = [
            (RegionPx { x: 0, y: 0, w: 3, h: 2 }, &a),
            (RegionPx { x: 5, y: 4, w: 2, h: 3 }, &b),
        ];
        assert_eq!(model.replace_regions(0, [8, 8], &regions), 2);
        assert_eq!(model.history.undo_len(), 1, "one grouped write is one history entry");
        let after_rgba = rgba_bytes(&model, 0);
        let after_color = color_pixels(&model, 0);

        assert!(model.undo_overlay_history());
        assert!(rgba_bytes(&model, 0).iter().all(|&byte| byte == 0), "one undo restores every rect");
        assert!(color_pixels(&model, 0).iter().all(|px| *px == egui::Color32::TRANSPARENT));
        assert!(!model.can_undo_overlay_history());

        assert!(model.redo_overlay_history());
        assert_eq!(rgba_bytes(&model, 0), after_rgba, "one redo re-applies every rect");
        assert_eq!(color_pixels(&model, 0), after_color);
    }

    #[test]
    fn grouped_write_matches_sequential_single_writes_including_overlap() {
        let a = patterned_chunk(4, 4, 1);
        let b = patterned_chunk(4, 4, 120);
        let c = patterned_chunk(2, 2, 200);
        // `b` overlaps `a` (later wins), `c` is scaled into a 3x3 rect and clipped at the edge.
        let regions = [
            (RegionPx { x: 1, y: 1, w: 4, h: 4 }, &a),
            (RegionPx { x: 3, y: 3, w: 4, h: 4 }, &b),
            (RegionPx { x: 8, y: 0, w: 3, h: 3 }, &c),
        ];
        let mut grouped = single_page_model();
        let mut sequential = single_page_model();
        // Pre-existing pixels, so undo must restore content rather than transparency.
        let base = patterned_chunk(10, 10, 33);
        for model in [&mut grouped, &mut sequential] {
            assert!(model.replace_region(0, [10, 10], RegionPx { x: 0, y: 0, w: 10, h: 10 }, &base));
        }
        let base_rgba = rgba_bytes(&grouped, 0);
        let base_color = color_pixels(&grouped, 0);

        assert_eq!(grouped.replace_regions(0, [10, 10], &regions), 3);
        for (region, chunk) in regions {
            assert!(sequential.replace_region(0, [10, 10], region, chunk));
        }
        assert_eq!(rgba_bytes(&grouped, 0), rgba_bytes(&sequential, 0));
        assert_eq!(color_pixels(&grouped, 0), color_pixels(&sequential, 0));

        // Undo of the grouped entry restores the overlapped area exactly (reverse-order deltas).
        assert!(grouped.undo_overlay_history());
        assert_eq!(rgba_bytes(&grouped, 0), base_rgba);
        assert_eq!(color_pixels(&grouped, 0), base_color);
    }

    #[test]
    fn grouped_write_bumps_revision_and_dirties_once() {
        let mut model = multi_page_model(2);
        let known = model.revision();
        let chunk = opaque_pixel();
        let regions = [
            (RegionPx { x: 0, y: 0, w: 1, h: 1 }, &chunk),
            (RegionPx { x: 2, y: 2, w: 1, h: 1 }, &chunk),
            (RegionPx { x: 3, y: 0, w: 1, h: 1 }, &chunk),
        ];
        assert_eq!(model.replace_regions(1, [4, 4], &regions), 3);
        assert_eq!(model.revision(), known + 1, "the revision moves once per grouped write");
        assert_eq!(model.delta_since(known).map(|delta| delta.changed), Some(vec![1]));
        assert!(model.has_unsaved_overlay_changes());

        let before_undo = model.revision();
        assert!(model.undo_overlay_history());
        assert_eq!(model.revision(), before_undo + 1, "the revision moves once per grouped undo");
    }

    #[test]
    fn grouped_write_clips_and_skips_unwritable_rects() {
        let mut model = single_page_model();
        let chunk = opaque_pixel();
        let empty = ColorImage::filled([0, 0], egui::Color32::TRANSPARENT);
        let regions = [
            (RegionPx { x: 10, y: 10, w: 2, h: 2 }, &chunk),
            (RegionPx { x: 0, y: 0, w: 0, h: 3 }, &chunk),
            (RegionPx { x: 0, y: 0, w: 1, h: 1 }, &empty),
            (RegionPx { x: 3, y: 3, w: 5, h: 5 }, &chunk),
        ];
        assert_eq!(model.replace_regions(0, [4, 4], &regions), 1, "only the partly inside rect is written");
        let rgba = rgba_bytes(&model, 0);
        // The clipped rect covers exactly pixel (3, 3) of the 4x4 page.
        for (pixel_idx, px) in rgba.as_chunks::<4>().0.iter().enumerate() {
            let expected_opaque = pixel_idx == 3 * 4 + 3;
            assert_eq!(px[3] == 255, expected_opaque, "pixel {pixel_idx}");
        }

        let outside_only = [(RegionPx { x: 10, y: 10, w: 2, h: 2 }, &chunk)];
        let revision = model.revision();
        assert_eq!(model.replace_regions(0, [4, 4], &outside_only), 0);
        assert_eq!(model.revision(), revision, "a fully refused write changes nothing");
        assert_eq!(model.history.undo_len(), 1);
    }

    #[test]
    fn grouped_write_of_no_rects_is_a_no_op() {
        let mut model = single_page_model();
        let revision = model.revision();
        assert_eq!(model.replace_regions(0, [4, 4], &[]), 0);
        assert_eq!(model.revision(), revision);
        assert!(!model.can_undo_overlay_history());
        assert!(model.get(0).is_none(), "an empty write materializes nothing");
        assert!(!model.has_unsaved_overlay_changes());
        let chunk = opaque_pixel();
        assert_eq!(model.replace_regions(5, [4, 4], &[(RegionPx { x: 0, y: 0, w: 1, h: 1 }, &chunk)]), 0, "unknown page");
    }

    #[test]
    fn grouped_write_weight_covers_every_rect() {
        let a = patterned_chunk(16, 16, 7);
        let b = patterned_chunk(16, 16, 77);
        let first = [(RegionPx { x: 0, y: 0, w: 16, h: 16 }, &a)];
        let second = [(RegionPx { x: 32, y: 32, w: 16, h: 16 }, &b)];
        let mut only_first = single_page_model();
        assert_eq!(only_first.replace_regions(0, [64, 64], &first), 1);
        let mut only_second = single_page_model();
        assert_eq!(only_second.replace_regions(0, [64, 64], &second), 1);
        let mut both = single_page_model();
        assert_eq!(both.replace_regions(0, [64, 64], &[first[0], second[0]]), 2);
        assert_eq!(both.history.undo_weight(), only_first.history.undo_weight() + only_second.history.undo_weight());
    }

    #[test]
    fn identical_grouped_write_is_not_recorded_but_written() {
        let mut model = single_page_model();
        assert!(model.ensure_overlay(0, [2, 2]));
        let transparent = ColorImage::filled([1, 1], egui::Color32::TRANSPARENT);
        let regions = [
            (RegionPx { x: 0, y: 0, w: 1, h: 1 }, &transparent),
            (RegionPx { x: 1, y: 1, w: 1, h: 1 }, &transparent),
        ];
        assert_eq!(model.replace_regions(0, [2, 2], &regions), 2);
        assert!(!model.can_undo_overlay_history());
    }
}
