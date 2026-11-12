/*
File: region_edit_v2/variants.rs

Purpose:
The generation variants one region frame holds until «Применить» or «Отменить»: a repeated
«Обработать» adds a generation instead of replacing the pending result, one generation holds the
variants of one sequence of runs, and a switcher row shows one of them. This file owns the facts and every pure rule of that feature, so `host.rs` gains
hooks and no state machine, and `frame.rs` only draws what it is handed.

Key structures:
- `VariantPick`: what the switcher asked for (previous, next, a variant by flat index)
- `VariantPos`: where a flat index sits, as the label reads it («Генерация #X: N/Y»)
- `VariantOrder`: the pure step model, `(landed, planned)` per generation
- `VariantRow`: what the frame needs to draw the switcher for one frame, engine names included
  while the variants come from two or more engines
- `Variant`: one finished image, the catalog engine that produced it, plus what a raw one needs
  to be re-derived
- `VariantStore`: the variants of the frame, the shown one, and their memory
- `RunSequence`, `SequenceInput`: the runs of one «Обработать», from one captured input
- `ResolvedActions`: which of a frame's requested actions run

Key functions:
- `normalize_variant_count()`, `pinned_variant_seed()`: the rules every engine shares
- `next_run_bytes()`, `run_fits_budget()`: the memory budget arithmetic
- `resolve_actions()`: the one-frame conflict rules between cancel, a pick, apply and process

Notes:
Generation numbers are never stored: a generation's number is its index + 1 and it gets one when
its first variant lands, so a failed or cancelled run consumes none. Nothing but `clear` removes
a variant, so a flat index stays valid for the whole life of the store and a request queued one
frame late still means the variant the user saw. The host may switch the engine while variants are
held (an equal mask-layer count, `RegionEditHost::engine_switch_refusal`), so one store may mix
engines; each variant records its own. GUI-free apart from `ColorImage` as data.

Contracts (the host's side lives in `host.rs`):
- A repeated «Обработать» keeps what is pending and adds a generation, jumped to when it lands.
  The frame has ONE `ResultLayer` (one texture); the host shows a variant through `show_result`, a
  full upload sharing the pixels. «Применить» merges what is on screen and releases everything.
- One post-process worker, retargeted by lineage: a worker whose lineage is in the store belongs
  to the shown variant (`reconcile_postprocess` drops it otherwise); one whose lineage is not is
  LANDING, at most one exists and it outranks a re-derivation. Settling is one fact,
  `shown.stale(live)`, true in the very call a dial or a pick changes it, so «Применить» never
  opens on a picture the settings no longer describe.
- `Processing` over a result leaves it clear of the scrim with the row, «Сравнить» and «Скрыть
  рамку» live; «Применить» and «Стереть маску» are closed (`apply_result` and
  `clear_requested_mask` restate it). The mask stays locked while any result is held.
- «Отменить» has two meanings: with work in flight `cancel_work` stops it and keeps every finished
  variant (a landing derivation counts as unfinished); with none `cancel_run` drops them all. A
  frame never stays `Processing`: a failed load, run or landing releases it.
- The budget refuses, it never evicts: `MemoryBudget::region_variant_bytes` by the live memory
  profile, read per frame with `try_lock` (a worker may hold that mutex across a page clone, so a
  busy model keeps the last value); `budget_block_reason` closes «Обработать», charging the whole
  count and what the run keeps (`RunKeeps`: an overlay-marks raw generation holds two capture
  images); a first single run always fits; a running sequence is never re-checked.
- A sequence is the host's; an engine still does "one `start`, one image". `variant_count()` is
  read at «Обработать» and frozen in `RunSequence`; region, masks and marks are captured once per
  generation at hand-off (`SequenceInput`), so later runs need no load and see the same pixels.
  Parameters are NOT frozen (an engine reads its settings per `start`; accepted). `variant_index`
  moves only a pinned seed (`pinned_variant_seed`, wrapping inside the runtime's domain); a pinned
  seed with an unchanged click repeats the previous generation. The next run starts in
  `advance_sequence` after `land_variant` counted the last one (after its derivation), and
  `Processing` is held across the gap. The first variant opens the generation with Y = planned and
  is jumped to; later ones join without moving the view. `end_run` is the one way a run ends: it
  seals Y to what landed, so a failure, a refused start, a gate closed between variants (engine
  gate only: it stops rather than waits) or a cancel keeps what landed. Nothing advances while
  the tab is undrawn (the host is polled only from `draw_overlay_ui`), so the cloud engine never
  starts a paid request unattended.
- A cancelled run cannot land: `AiEngine::cancel` empties the engine's run slot and `poll` reads
  only that slot; the host keeps no run id of its own, so every engine must keep this.
- Variants survive an engine switch: the held variants, the shown variant's worker and the host's
  post-process settings are untouched; `Variant` keeps the engine's catalog index
  (`RunSequence::engine`, frozen at the press). `VariantStore::row` carries `engine_titles` only
  while two or more engines are mixed, and the label then reads «Генерация #X: N/Y · <engine>»
  (`variant_engine_label`); the combo truncates its selected text to its fixed width and shows the
  full label on hover.
*/

use super::engine::EngineRunRequest;
use super::frame::FrameOutcome;
use super::host::MarksRestore;
use super::postprocess::{RawSource, RunCapture, image_bytes};
use eframe::egui::ColorImage;
use ms_region_postprocess::EffectiveSettings;
use std::sync::Arc;

/// Bytes per region pixel one final-pixels variant holds: its image.
const FINAL_BYTES_PER_PX: usize = 4;
/// Bytes per region pixel one raw variant holds: its shown image 4, the raw image 4, the run
/// mask 1 and a possible sample mask 1.
const RAW_VARIANT_BYTES_PER_PX: usize = 10;
/// Bytes per region pixel each image of a raw generation's capture holds, once per generation.
const RAW_CAPTURE_IMAGE_BYTES_PER_PX: usize = 4;

/// The largest number of variants one «Обработать» runs.
pub const MAX_VARIANT_COUNT: u32 = 8;
/// The number of variants a document without the setting reads as.
pub const DEFAULT_VARIANT_COUNT: u32 = 1;

/// `count` forced into `DEFAULT_VARIANT_COUNT..=MAX_VARIANT_COUNT`.
#[must_use]
pub fn normalize_variant_count(count: u32) -> u32 {
    count.clamp(DEFAULT_VARIANT_COUNT, MAX_VARIANT_COUNT)
}

/// The pinned seed of variant `index`: `seed + index`, wrapping inside `0..=max`, so a pinned seed
/// near the top of a domain stays legal for a runtime that refuses anything above `max`. Variant 0
/// runs the seed as typed, in or out of range: refusing that is the engine's gate. Pure.
#[must_use]
pub fn pinned_variant_seed(seed: u64, index: u32, max: u64) -> u64 {
    if index == 0 {
        return seed;
    }
    let span = u128::from(max) + 1;
    u64::try_from((u128::from(seed) + u128::from(index)) % span).unwrap_or(seed)
}

/// Where a flat variant index sits. All three numbers are 1-based, as the label prints them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VariantPos {
    /// The generation's number.
    pub generation: usize,
    /// The variant's number inside its generation.
    pub n: usize,
    /// How many variants the generation holds or is planned to hold.
    pub of: usize,
}

/// What the switcher asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VariantPick {
    /// The previous variant, wrapping to the last one.
    Prev,
    /// The next variant, wrapping to the first one.
    Next,
    /// The variant at this flat index.
    At(usize),
}

/// The pure step model of the switcher: `(landed, planned)` per generation.
///
/// Flat indices are stable: only the last generation ever grows, and nothing is removed but by
/// `clear`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VariantOrder {
    counts: Vec<(usize, usize)>,
}

impl VariantOrder {
    /// How many variants have landed.
    #[must_use]
    pub fn len(&self) -> usize {
        self.counts.iter().map(|&(landed, _)| landed).sum()
    }

    /// Opens a generation with its first variant landed. `planned` of less than one means one.
    fn push_generation(&mut self, planned: usize) {
        self.counts.push((1, planned.max(1)));
    }

    /// Lands one more variant in the last generation.
    fn push_to_last(&mut self) {
        match self.counts.last_mut() {
            Some((landed, _)) => *landed = landed.saturating_add(1),
            None => self.push_generation(1),
        }
    }

    /// Closes the last generation at what landed: a stopped sequence's Y shrinks.
    fn seal_last(&mut self) {
        if let Some((landed, planned)) = self.counts.last_mut() {
            *planned = *landed;
        }
    }

    /// Where flat index `flat` sits; `None` past the last landed variant. `of` is the larger of
    /// the planned and the landed count, so a generation still landing already reads its total.
    #[must_use]
    pub fn pos(&self, flat: usize) -> Option<VariantPos> {
        let mut first = 0usize;
        for (idx, &(landed, planned)) in self.counts.iter().enumerate() {
            let next = first.saturating_add(landed);
            if flat < next {
                return Some(VariantPos { generation: idx.saturating_add(1), n: (flat - first).saturating_add(1), of: planned.max(landed) });
            }
            first = next;
        }
        None
    }

    /// The flat index `pick` leads to from `flat`. `Prev` and `Next` wrap at both ends, like the
    /// combo's wheel; an `At` out of range stays on `flat`.
    #[must_use]
    pub fn step(&self, flat: usize, pick: VariantPick) -> usize {
        let len = self.len();
        if len == 0 {
            return flat;
        }
        match pick {
            VariantPick::Prev => flat.checked_sub(1).filter(|prev| *prev < len).unwrap_or(len - 1),
            VariantPick::Next => {
                let next = flat.saturating_add(1);
                if next < len { next } else { 0 }
            }
            VariantPick::At(index) => {
                if index < len { index } else { flat }
            }
        }
    }

    /// Whether the switcher exists: with one variant there is nothing to switch.
    #[must_use]
    pub fn row_shown(&self) -> bool {
        self.len() >= 2
    }
}

/// What the frame draws the switcher from, handed over once per frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariantRow {
    /// The variants as the label and the steps read them.
    pub order: VariantOrder,
    /// Flat index of the shown variant.
    pub shown: usize,
    /// The title of the engine that produced each variant, one per flat index. `Some` only while
    /// the held variants come from two or more engines: with one engine there is nothing to tell
    /// apart, and the label stays «Генерация #X: N/Y».
    pub engine_titles: Option<Vec<String>>,
}

/// One finished generation result.
#[derive(Debug)]
pub(super) struct Variant {
    /// What the frame shows for it. For a raw variant: the derivation `derived_for` describes.
    image: Arc<ColorImage>,
    /// What a re-derivation reads; `None` for final pixels, or after a failed re-derivation.
    raw: Option<Arc<RawSource>>,
    /// The settings `image` was derived with; `Some` exactly while `raw` is.
    derived_for: Option<EffectiveSettings>,
    /// The stream of images this variant belongs to (`ResultLayer::lineage`), which is also how
    /// the host's one worker names the variant it works on.
    lineage: Option<u64>,
    /// Index into the host's engine catalog of the engine whose run produced it. The catalog is
    /// built once per host and never reordered, so the index names one engine for the store's life.
    engine: usize,
}

impl Variant {
    /// A variant of final pixels, produced by catalog engine `engine`: it never follows the
    /// post-process settings.
    #[must_use]
    pub(super) fn final_pixels(image: Arc<ColorImage>, engine: usize) -> Self {
        Self { image, raw: None, derived_for: None, lineage: None, engine }
    }

    /// A raw variant of catalog engine `engine`: `image` is the derivation of `raw` with
    /// `effective`.
    #[must_use]
    pub(super) fn derived(image: Arc<ColorImage>, raw: Arc<RawSource>, effective: EffectiveSettings, lineage: u64, engine: usize) -> Self {
        Self { image, raw: Some(raw), derived_for: Some(effective), lineage: Some(lineage), engine }
    }

    /// The catalog index of the engine that produced this variant.
    #[must_use]
    pub(super) fn engine(&self) -> usize {
        self.engine
    }

    /// Whether the image no longer describes the `live` post-process settings (the host's, which
    /// always exist): a raw variant whose derivation used other values. This one fact is what
    /// closes «Применить» while the settings and the picture disagree
    /// (`RegionFrame::set_result_settling`). A final variant is never stale.
    #[must_use]
    pub(super) fn stale(&self, live: EffectiveSettings) -> bool {
        self.raw.is_some() && self.derived_for != Some(live)
    }

    /// The image to show.
    #[must_use]
    pub(super) fn image(&self) -> &Arc<ColorImage> {
        &self.image
    }

    /// What a re-derivation reads, `None` for a variant that cannot be re-derived.
    #[must_use]
    pub(super) fn raw(&self) -> Option<&Arc<RawSource>> {
        self.raw.as_ref()
    }

    /// The image stream of this variant.
    #[must_use]
    pub(super) fn lineage(&self) -> Option<u64> {
        self.lineage
    }

    /// Bytes this variant holds alone (a capture is counted by the store, once per run).
    #[must_use]
    fn bytes(&self) -> usize {
        let raw = self.raw.as_ref().map_or(0, |raw| raw.bytes());
        image_bytes(&self.image).saturating_add(raw)
    }
}

/// The variants one frame holds, in landing order, and which one it shows.
///
/// Empty exactly while the frame has no result of the host's. `shown` is a valid index whenever
/// a variant exists.
#[derive(Debug, Default)]
pub(super) struct VariantStore {
    variants: Vec<Variant>,
    order: VariantOrder,
    shown: usize,
    /// The captures of the generations held. Kept when a variant turns final: a slight
    /// over-count, on the safe side of a budget.
    base_bytes: usize,
}

impl VariantStore {
    /// Opens a new generation with `variant` as its first image and jumps to it; returns its
    /// flat index. `planned` is how many variants the generation is expected to hold.
    pub(super) fn push_generation(&mut self, variant: Variant, planned: usize) -> usize {
        if let Some(raw) = variant.raw() {
            self.base_bytes = self.base_bytes.saturating_add(raw.base_bytes());
        }
        self.variants.push(variant);
        self.order.push_generation(planned);
        self.shown = self.variants.len() - 1;
        self.shown
    }

    /// Adds `variant` to the last generation without moving `shown`: only a generation's first
    /// variant is jumped to. Its capture is the generation's, already counted.
    pub(super) fn push_to_last(&mut self, variant: Variant) {
        self.variants.push(variant);
        self.order.push_to_last();
    }

    /// Closes the last generation at what landed.
    pub(super) fn seal_last(&mut self) {
        self.order.seal_last();
    }

    /// Moves `shown` as `pick` says. Returns whether it changed.
    pub(super) fn pick(&mut self, pick: VariantPick) -> bool {
        let next = self.order.step(self.shown, pick);
        let changed = next != self.shown;
        self.shown = next;
        changed
    }

    /// The variant on screen.
    #[must_use]
    pub(super) fn shown(&self) -> Option<&Variant> {
        self.variants.get(self.shown)
    }

    /// Flat index of the variant on screen.
    #[must_use]
    pub(super) fn shown_index(&self) -> Option<usize> {
        (!self.is_empty()).then_some(self.shown)
    }

    /// Flat index of the variant of image stream `lineage`.
    #[must_use]
    pub(super) fn index_of(&self, lineage: u64) -> Option<usize> {
        self.variants.iter().position(|variant| variant.lineage == Some(lineage))
    }

    /// Records a finished re-derivation of the variant at `index`.
    pub(super) fn record_derivation(&mut self, index: usize, image: Arc<ColorImage>, effective: EffectiveSettings) {
        if let Some(variant) = self.variants.get_mut(index) {
            variant.image = image;
            variant.derived_for = Some(effective);
        }
    }

    /// Makes the variant at `index` final: it keeps its last image and stops following the
    /// post-process settings. What a failed re-derivation leaves behind.
    pub(super) fn make_final(&mut self, index: usize) {
        if let Some(variant) = self.variants.get_mut(index) {
            variant.raw = None;
            variant.derived_for = None;
        }
    }

    /// Drops every variant. The only removal there is.
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    /// Whether no variant is held.
    #[must_use]
    pub(super) fn is_empty(&self) -> bool {
        self.variants.is_empty()
    }

    /// Bytes the store holds. A scan of the few variants a frame holds, cheap enough per frame.
    #[must_use]
    pub(super) fn bytes(&self) -> usize {
        self.variants.iter().fold(self.base_bytes, |sum, variant| sum.saturating_add(variant.bytes()))
    }

    /// The switcher's data, `None` while there is nothing to switch. `title_of` names a catalog
    /// engine; it is asked only while the variants come from two or more engines
    /// (`VariantRow::engine_titles`), once per variant.
    #[must_use]
    pub(super) fn row(&self, title_of: impl Fn(usize) -> String) -> Option<VariantRow> {
        if !self.order.row_shown() {
            return None;
        }
        let first = self.variants.first().map(Variant::engine);
        let mixed = self.variants.iter().any(|variant| Some(variant.engine) != first);
        let engine_titles = mixed.then(|| self.variants.iter().map(|variant| title_of(variant.engine)).collect());
        Some(VariantRow { order: self.order.clone(), shown: self.shown, engine_titles })
    }
}

/// What the runs after the first of a sequence are started from: one capture per generation, so
/// a later variant sees the region the first one saw whatever the overlay does meanwhile.
#[derive(Debug, Clone)]
pub(super) struct SequenceInput {
    /// The first run's request; a later run is this with its own `variant_index`.
    pub(super) template: EngineRunRequest,
    /// What a raw answer of any run of the generation is composited over.
    pub(super) capture: Option<Arc<RunCapture>>,
    /// What takes the marks back out of a final-pixels answer of any run.
    pub(super) restore: Option<Arc<MarksRestore>>,
}

/// The runs of one «Обработать»: how many are planned (frozen at the press), how many landed, the
/// input the later ones share and the engine they all run on.
#[derive(Debug)]
pub(super) struct RunSequence {
    planned: u32,
    landed: u32,
    input: Option<SequenceInput>,
    next_due: bool,
    /// Catalog index of the engine selected at the press: every variant of the sequence records
    /// it. The host refuses an engine switch while a sequence runs, so it is also the selected one.
    engine: usize,
}

impl RunSequence {
    /// A sequence of `planned` runs (already normalized by the caller) on catalog engine `engine`.
    #[must_use]
    pub(super) fn new(planned: u32, engine: usize) -> Self {
        Self { planned, landed: 0, input: None, next_due: false, engine }
    }

    /// The catalog index of the engine the sequence runs on.
    #[must_use]
    pub(super) fn engine(&self) -> usize {
        self.engine
    }

    /// How many runs were planned.
    #[must_use]
    pub(super) fn planned(&self) -> u32 {
        self.planned
    }

    /// How many variants have landed.
    #[must_use]
    pub(super) fn landed(&self) -> u32 {
        self.landed
    }

    /// Whether nothing landed yet: the next variant opens the generation.
    #[must_use]
    pub(super) fn is_first(&self) -> bool {
        self.landed == 0
    }

    /// Whether the next run should start now.
    #[must_use]
    pub(super) fn next_due(&self) -> bool {
        self.next_due
    }

    /// Keeps the input of the later runs.
    pub(super) fn keep_input(&mut self, input: SequenceInput) {
        self.input = Some(input);
    }

    /// Counts a landed variant. Returns whether another run is due.
    pub(super) fn note_landed(&mut self) -> bool {
        self.landed = self.landed.saturating_add(1);
        self.next_due = self.landed < self.planned;
        self.next_due
    }

    /// The next run's input, its request carrying its index, and clears `next_due`. The last run
    /// takes the input itself, which saves it one copy of the region. `None` without an input.
    pub(super) fn next_request(&mut self) -> Option<SequenceInput> {
        self.next_due = false;
        let last = self.landed.saturating_add(1) >= self.planned;
        let mut input = if last { self.input.take()? } else { self.input.clone()? };
        input.template.variant_index = self.landed;
        Some(input)
    }
}

/// What a run's answers keep, which is what the budget charges for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RunKeeps {
    /// Final pixels: the image alone.
    FinalPixels,
    /// A raw answer: its buffers, and a capture of the unmarked region.
    Raw,
    /// A raw answer of an overlay-marks run: as `Raw`, and the capture also keeps the marked
    /// region the model was sent (`RunCapture::sent`).
    RawMarked,
}

/// Bytes a run of `count` variants of a `w x h` region will add: the variant's buffers per
/// variant, plus the one capture a raw generation shares. Mirrors `VariantStore::bytes`.
/// Saturating. Pure.
#[must_use]
pub(super) fn next_run_bytes(w: usize, h: usize, keeps: RunKeeps, count: usize) -> usize {
    let area = w.saturating_mul(h);
    let (per_variant, capture_images) = match keeps {
        RunKeeps::FinalPixels => (FINAL_BYTES_PER_PX, 0),
        RunKeeps::Raw => (RAW_VARIANT_BYTES_PER_PX, 1),
        RunKeeps::RawMarked => (RAW_VARIANT_BYTES_PER_PX, 2),
    };
    let capture = area.saturating_mul(RAW_CAPTURE_IMAGE_BYTES_PER_PX).saturating_mul(capture_images);
    area.saturating_mul(per_variant).saturating_mul(count).saturating_add(capture)
}

/// Whether a run adding `next` bytes may start beside `held` under `budget`. A first single run
/// (`held == 0 && count == 1`) always fits: a frame too large for the budget can still produce
/// one result, which is what it could always do. Pure.
#[must_use]
pub(super) fn run_fits_budget(held: usize, next: usize, budget: usize, count: usize) -> bool {
    (held == 0 && count == 1) || held.saturating_add(next) <= budget
}

/// Which actions of one frame's outcome run. Each of the four is also what the host performs,
/// in the order of the fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ResolvedActions {
    pub(super) cancel: bool,
    pub(super) pick: Option<VariantPick>,
    pub(super) apply: bool,
    pub(super) process: bool,
}

/// Resolves the actions two surfaces (the chrome and the dock panel) may have requested in one
/// frame, where `FrameButtons` no longer makes them mutually exclusive: «Обработать» is open
/// beside «Применить» and «Отменить» while a result is held.
///
/// A cancel drops process and apply. A pick drops apply: the user did not see what would be
/// merged. Apply drops process: a run under a frame that is being released would answer about
/// nothing. A cancel with no work in flight discards every variant, so a pick has nothing to
/// land on and goes too; a cancel that only stops a run leaves the pick standing. Pure.
#[must_use]
pub(super) fn resolve_actions(outcome: FrameOutcome, work_in_flight: bool) -> ResolvedActions {
    let cancel = outcome.cancel_requested;
    let pick = outcome.variant.filter(|_| !cancel || work_in_flight);
    let apply = outcome.apply_requested && !cancel && pick.is_none();
    let process = outcome.process_requested && !cancel && !apply;
    ResolvedActions { cancel, pick, apply, process }
}

#[cfg(test)]
mod tests {
    use super::super::engine::{RawRegionResult, RunMarks};
    use super::*;
    use ms_canvas::OverlayRectPx;
    use eframe::egui::Color32;
    use ms_region_postprocess::PostprocessSettings;

    /// A store order with one generation per entry of `planned`, the first variant of each landed.
    fn order(planned: &[usize]) -> VariantOrder {
        let mut order = VariantOrder::default();
        for &count in planned {
            order.push_generation(count);
        }
        order
    }

    fn image(side: usize) -> Arc<ColorImage> {
        Arc::new(ColorImage::filled([side, side], Color32::WHITE))
    }

    /// A raw source over `side x side` buffers, optionally with a marked capture.
    fn raw_source(side: usize, marked: bool) -> Arc<RawSource> {
        let original = ColorImage::filled([side, side], Color32::GRAY);
        let sent = marked.then(|| original.clone());
        let raw = RawRegionResult { image: ColorImage::filled([side, side], Color32::RED), mask: vec![255; side * side], sample_mask: None, whole_region: false };
        Arc::new(RawSource::new(Arc::new(RunCapture::new(original, sent)), raw))
    }

    fn settings(feather: u32) -> EffectiveSettings {
        PostprocessSettings { mask_feather_px: feather, ..PostprocessSettings::default() }.effective()
    }

    /// The title a test row gives catalog engine `index`.
    fn engine_title(index: usize) -> String {
        format!("engine {index}")
    }

    fn raw_variant(side: usize, lineage: u64) -> Variant {
        Variant::derived(image(side), raw_source(side, false), settings(1), lineage, 0)
    }

    #[test]
    fn the_count_is_clamped() {
        assert_eq!(normalize_variant_count(0), 1);
        assert_eq!(normalize_variant_count(1), 1);
        assert_eq!(normalize_variant_count(8), 8);
        assert_eq!(normalize_variant_count(9), 8);
    }

    #[test]
    fn a_seed_adds_its_index() {
        assert_eq!(pinned_variant_seed(42, 0, u64::MAX), 42);
        assert_eq!(pinned_variant_seed(42, 3, u64::MAX), 45);
    }

    #[test]
    fn a_seed_wraps_inside_its_domain() {
        assert_eq!(pinned_variant_seed(u64::MAX, 1, u64::MAX), 0);
        let max = i64::MAX.unsigned_abs();
        assert_eq!(pinned_variant_seed(max, 0, max), max);
        assert_eq!(pinned_variant_seed(max, 1, max), 0, "never above what sd.cpp takes");
        assert_eq!(pinned_variant_seed(max - 1, 3, max), 1);
        assert_eq!(pinned_variant_seed(u64::MAX, 0, max), u64::MAX, "the first variant leaves the refusal to the gate");
    }

    #[test]
    fn a_sealed_generation_shrinks_y() {
        let mut store = VariantStore::default();
        store.push_generation(Variant::final_pixels(image(2), 0), 4);
        store.push_to_last(Variant::final_pixels(image(2), 0));
        assert_eq!(store.row(engine_title).and_then(|row| row.order.pos(1)), Some(VariantPos { generation: 1, n: 2, of: 4 }));
        store.seal_last();
        assert_eq!(store.row(engine_title).and_then(|row| row.order.pos(1)), Some(VariantPos { generation: 1, n: 2, of: 2 }));
    }

    #[test]
    fn planned_y_shows_before_the_variants_land() {
        let mut store = VariantStore::default();
        store.push_generation(Variant::final_pixels(image(2), 0), 4);
        assert!(store.row(engine_title).is_none(), "one variant needs no switcher, whatever is planned");
        store.push_to_last(Variant::final_pixels(image(2), 0));
        let row = store.row(engine_title).expect("two variants");
        assert_eq!((row.shown, row.order.pos(0)), (0, Some(VariantPos { generation: 1, n: 1, of: 4 })), "a later variant does not jump");
    }

    /// Each later run gets the first run's pixels and its own index, and the last one takes the
    /// input instead of copying it.
    #[test]
    fn the_next_request_carries_its_index_and_the_same_region() {
        let region = ColorImage::filled([2, 2], Color32::RED);
        let template = EngineRunRequest { page_idx: 3, rect_px: OverlayRectPx { x: 1, y: 2, w: 2, h: 2 }, region: region.clone(), masks: vec![vec![255; 4]], marks: RunMarks::None, variant_index: 0 };
        let mut sequence = RunSequence::new(3, 0);
        assert!(sequence.is_first());
        sequence.keep_input(SequenceInput { template, capture: None, restore: None });
        assert!(sequence.note_landed());
        assert!(sequence.next_due());
        let second = sequence.next_request().expect("input kept").template;
        assert!(!sequence.next_due());
        assert_eq!((second.variant_index, second.page_idx, second.region.pixels.clone()), (1, 3, region.pixels.clone()));
        assert!(sequence.note_landed());
        let third = sequence.next_request().expect("input kept").template;
        assert_eq!(third.variant_index, 2);
        assert!(sequence.next_request().is_none(), "the last run took the input");
        assert!(!sequence.note_landed());
        assert_eq!((sequence.landed(), sequence.planned()), (3, 3));
    }

    #[test]
    fn the_label_position_follows_the_generations() {
        let order = VariantOrder { counts: vec![(2, 2), (1, 4)] };
        assert_eq!(order.pos(0), Some(VariantPos { generation: 1, n: 1, of: 2 }));
        assert_eq!(order.pos(1), Some(VariantPos { generation: 1, n: 2, of: 2 }));
        assert_eq!(order.pos(2), Some(VariantPos { generation: 2, n: 1, of: 4 }), "a planned total reads before it lands");
        assert_eq!(order.pos(3), None);
    }

    #[test]
    fn steps_wrap_at_both_ends() {
        let order = order(&[1, 1, 1]);
        assert_eq!(order.step(0, VariantPick::Prev), 2);
        assert_eq!(order.step(2, VariantPick::Next), 0);
        assert_eq!(order.step(1, VariantPick::Prev), 0);
        assert_eq!(order.step(1, VariantPick::Next), 2);
    }

    #[test]
    fn at_out_of_range_stays() {
        let order = order(&[1, 1]);
        assert_eq!(order.step(1, VariantPick::At(0)), 0);
        assert_eq!(order.step(1, VariantPick::At(2)), 1);
        assert_eq!(VariantOrder::default().step(0, VariantPick::Next), 0, "nothing to step over");
    }

    #[test]
    fn the_row_needs_two_variants() {
        assert!(!order(&[]).row_shown());
        assert!(!order(&[1]).row_shown());
        assert!(order(&[1, 1]).row_shown());
        let mut store = VariantStore::default();
        store.push_generation(Variant::final_pixels(image(2), 0), 1);
        assert_eq!(store.row(engine_title), None);
        store.push_generation(Variant::final_pixels(image(2), 0), 1);
        assert_eq!(store.row(engine_title), Some(VariantRow { order: order(&[1, 1]), shown: 1, engine_titles: None }));
    }

    /// The engine names appear only while the variants come from two or more engines, one per
    /// flat index, in landing order.
    #[test]
    fn engine_titles_appear_only_for_mixed_engines() {
        let mut store = VariantStore::default();
        store.push_generation(Variant::final_pixels(image(2), 3), 2);
        store.push_to_last(Variant::final_pixels(image(2), 3));
        assert_eq!(store.row(engine_title).and_then(|row| row.engine_titles), None, "one engine: nothing to tell apart");
        store.push_generation(raw_variant(2, 7), 1);
        assert_eq!(store.shown().map(Variant::engine), Some(0));
        let titles = store.row(engine_title).and_then(|row| row.engine_titles);
        assert_eq!(titles, Some(vec!["engine 3".to_string(), "engine 3".to_string(), "engine 0".to_string()]));
        store.clear();
        store.push_generation(Variant::final_pixels(image(2), 1), 1);
        store.push_generation(Variant::final_pixels(image(2), 1), 1);
        assert_eq!(store.row(engine_title).and_then(|row| row.engine_titles), None, "a cleared store starts over");
    }

    /// A sequence keeps the engine it was opened on.
    #[test]
    fn a_sequence_remembers_its_engine() {
        assert_eq!(RunSequence::new(2, 5).engine(), 5);
    }

    /// A request queued one frame before a generation landed still means the same variant.
    #[test]
    fn flat_indices_survive_appending() {
        let mut order = order(&[1, 1]);
        let before = order.pos(1);
        order.push_generation(1);
        assert_eq!(order.pos(1), before);
    }

    #[test]
    fn a_new_generation_jumps_to_its_first_variant() {
        let mut store = VariantStore::default();
        assert_eq!(store.push_generation(Variant::final_pixels(image(2), 0), 1), 0);
        assert_eq!(store.push_generation(Variant::final_pixels(image(2), 0), 1), 1);
        assert!(store.pick(VariantPick::At(0)));
        assert_eq!(store.shown_index(), Some(0));
        assert_eq!(store.push_generation(Variant::final_pixels(image(2), 0), 1), 2);
        assert_eq!(store.shown_index(), Some(2), "wherever the user stood");
        assert!(!store.pick(VariantPick::At(2)), "the same variant is no change");
    }

    #[test]
    fn clear_is_the_only_removal() {
        let mut store = VariantStore::default();
        store.push_generation(raw_variant(2, 7), 1);
        store.push_generation(Variant::final_pixels(image(2), 0), 1);
        store.make_final(0);
        assert_eq!(store.row(engine_title).map(|row| row.order.len()), Some(2), "turning final removes nothing");
        store.clear();
        assert!(store.is_empty());
        assert_eq!((store.shown_index(), store.bytes()), (None, 0));
        assert!(store.shown().is_none());
    }

    #[test]
    fn a_raw_variant_is_stale_only_against_other_live_settings() {
        let mut store = VariantStore::default();
        store.push_generation(raw_variant(2, 7), 1);
        let variant = store.shown().expect("just pushed");
        assert!(!variant.stale(settings(1)));
        assert!(variant.stale(settings(3)));
        store.record_derivation(0, image(2), settings(3));
        let variant = store.shown().expect("still there");
        assert!(!variant.stale(settings(3)), "the new derivation describes the new settings");
        assert!(variant.stale(settings(1)));
    }

    #[test]
    fn a_final_variant_is_never_stale() {
        assert!(!Variant::final_pixels(image(2), 0).stale(settings(3)));
        let mut store = VariantStore::default();
        store.push_generation(raw_variant(2, 7), 1);
        store.make_final(0);
        let variant = store.shown().expect("kept");
        assert!(!variant.stale(settings(3)), "a failed re-derivation leaves a final variant");
        assert!(variant.raw().is_none());
        assert_eq!(store.index_of(7), Some(0), "it still answers to its stream");
    }

    #[test]
    fn bytes_count_every_variant_and_each_base_once() {
        let mut store = VariantStore::default();
        assert_eq!(store.bytes(), 0);
        store.push_generation(Variant::final_pixels(image(2), 0), 1);
        assert_eq!(store.bytes(), 16, "final pixels: 4 B/px");
        let variant = Variant::derived(image(2), raw_source(2, true), settings(1), 1, 0);
        store.push_generation(variant, 1);
        // Shown 16 + raw image 16 + mask 4, plus the capture: original 16 + sent 16.
        assert_eq!(store.bytes(), 16 + 16 + 16 + 4 + 16 + 16);
    }

    #[test]
    fn next_run_bytes_saturates() {
        assert_eq!(next_run_bytes(2, 3, RunKeeps::FinalPixels, 2), 48);
        assert_eq!(next_run_bytes(2, 3, RunKeeps::Raw, 2), 6 * 10 * 2 + 6 * 4, "one base per generation");
        assert_eq!(next_run_bytes(2, 3, RunKeeps::RawMarked, 2), 6 * 10 * 2 + 6 * 4 * 2, "an overlay run keeps two images, once");
        assert_eq!(next_run_bytes(usize::MAX, usize::MAX, RunKeeps::RawMarked, 8), usize::MAX);
    }

    #[test]
    fn a_first_single_run_always_fits() {
        assert!(run_fits_budget(0, 1000, 10, 1));
        assert!(!run_fits_budget(0, 1000, 10, 2), "several variants are charged in full");
        assert!(!run_fits_budget(1, 1000, 10, 1));
        assert!(run_fits_budget(5, 5, 10, 1), "the budget itself still fits");
        assert!(!run_fits_budget(usize::MAX, 1, usize::MAX - 1, 1), "saturates rather than wraps");
    }

    fn outcome(cancel: bool, pick: Option<VariantPick>, apply: bool, process: bool) -> FrameOutcome {
        FrameOutcome { cancel_requested: cancel, variant: pick, apply_requested: apply, process_requested: process, ..FrameOutcome::default() }
    }

    #[test]
    fn cancel_outranks_process_and_apply() {
        let resolved = resolve_actions(outcome(true, None, true, true), true);
        assert_eq!(resolved, ResolvedActions { cancel: true, pick: None, apply: false, process: false });
    }

    #[test]
    fn a_pick_drops_the_apply_of_its_frame() {
        let resolved = resolve_actions(outcome(false, Some(VariantPick::Next), true, false), false);
        assert_eq!(resolved, ResolvedActions { cancel: false, pick: Some(VariantPick::Next), apply: false, process: false });
    }

    #[test]
    fn apply_outranks_process() {
        let resolved = resolve_actions(outcome(false, None, true, true), false);
        assert_eq!(resolved, ResolvedActions { cancel: false, pick: None, apply: true, process: false });
    }

    #[test]
    fn a_cancel_with_no_work_drops_the_pick() {
        let pick = Some(VariantPick::At(1));
        assert_eq!(resolve_actions(outcome(true, pick, false, false), false).pick, None, "everything is being discarded");
        assert_eq!(resolve_actions(outcome(true, pick, false, false), true).pick, pick, "only the run stops");
    }
}
