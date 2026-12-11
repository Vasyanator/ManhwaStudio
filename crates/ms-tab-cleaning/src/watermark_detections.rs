/*
File: crates/ms-tab-cleaning/src/watermark_detections.rs

Purpose:
The Cleaning tab's in-memory record of where stored watermark templates were FOUND in the
open chapter: one run per template (the «Найти в главе» detection of the «Водяные знаки» tool),
each holding every found copy with everything a later cleaning step needs (page, page size,
window origin, the template's frame and cell grid, the per-cell verdict, the exact template the
run searched for). Owned by the tab
(`CleaningTabState::default` creates it and hands it to the tools that use it); the watermark
tool writes it, and any cleaning tool may read it.

Key structures:
- `WatermarkDetections`: the runs, keyed by template id (a new run of a template replaces its
  old one).
- `TemplateDetections`: one run — the template's id, name and revision at run time, the
  template itself (`Arc<Template>`), its frame and cell grid, the chapter key, the run serial,
  the found copies, the skipped pages, the pages whose clean was not used, and the run time.
- `DetectedCopy`: one found copy (`ms_watermark::Detection` + its stable `copy_id`, page index
  and decoded size).
- `CleanNote` / `DetectCleanNote`: why a page's clean overlay was not used by the run.
- `CopyPlacement`: where a copy sits (page, page size, window) and its confidence in whole
  percent — the compact snapshot a mark painter copies out under the lock and maps without it.
- `DetectSkippedPage` / `DetectSkipReason`: a page the run could not search, and why.
- `SharedWatermarkDetections`: the handle the tab hands out (`Arc<Mutex<_>>`).

Notes:
- Nothing is persisted: the records live as long as the tab's instance, so a chapter switch, a
  page op (the studio rebuilds the tab) or a restart drops them, and page renumbering can never
  leave a stale record behind.
- Coordinates are DECODED page pixels; `page_size` is the decoded size the copy was found on.
- The run searched each page AS THE CANVAS SHOWS IT (the clean over the source), so a copy
  already cleaned is not recorded; a page whose clean could not be used was searched on the
  source and is listed in `clean_notes`.
- A copy is addressed by `(template_id, run_serial, copy_id)`: `run_serial` is unique per stored
  run (taken from the store revision by `replace`), `copy_id` is the copy's index when the run
  was created and never changes, so a later `drop_copies` cannot hit a copy of a newer run.
- The lock is taken only on the GUI thread and only briefly: one change, a `revision` read, or
  one copy of the placements after a change (O(copies) plain values, never per frame); a worker never
  holds the handle, its result is applied by the GUI thread. Readers that derive something (the
  watermark tool's marks) rebuild it when `revision` moves, outside the lock.
*/

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ms_watermark::{Detection, Frame, GridCell, PxRect, Template, TemplateId};

/// The handle the tab hands to the tools that read or write the records.
pub(crate) type SharedWatermarkDetections = Arc<Mutex<WatermarkDetections>>;

/// Locks `shared`. A poisoned lock is recovered: the records are plain data replaced or removed
/// whole by single calls, so a panic elsewhere cannot leave one half-written.
pub(crate) fn lock(shared: &SharedWatermarkDetections) -> MutexGuard<'_, WatermarkDetections> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One copy of a template found on a page.
#[derive(Debug)]
pub(crate) struct DetectedCopy {
    /// The copy's index in its run when the run was created; stable for the run's lifetime
    /// (dropping other copies never renumbers it).
    pub(crate) copy_id: u32,
    /// Canvas page index (`Page::idx`).
    pub(crate) page_idx: usize,
    /// `[width, height]` of the decoded page the copy was found on.
    pub(crate) page_size: [u32; 2],
    /// The engine's verdict: window origin (page px), median / side / agreement numbers, and
    /// one `CellVerdict` per kept cell of the run's cell grid.
    pub(crate) detection: Detection,
}

impl DetectedCopy {
    /// Where the copy sits, for a run of `frame` windows, with its confidence.
    pub(crate) fn placement(&self, frame: Frame) -> CopyPlacement {
        CopyPlacement {
            page_idx: self.page_idx,
            page_size: self.page_size,
            window: PxRect { x: self.detection.x, y: self.detection.y, w: frame.w, h: frame.h },
            confidence_percent: confidence_percent(self.detection.confidence()),
        }
    }
}

/// `confidence` (`Detection::confidence`, `0..=1`) as a whole percent, rounded half away from
/// zero; a NaN reads as 0.
pub(crate) fn confidence_percent(confidence: f32) -> u8 {
    let percent = (confidence * 100.0).round();
    if percent.is_nan() {
        return 0;
    }
    // Exact: `percent` is an integer-valued float clamped to `0..=100`, inside `u8`.
    percent.clamp(0.0, 100.0) as u8
}

/// Resolution of `CopyPlacement::centre_fraction` (steps per page height).
const FRACTION_STEPS: u16 = u16::MAX;

/// Where one found copy sits: the compact, copyable part of a `DetectedCopy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CopyPlacement {
    /// Canvas page index (`Page::idx`).
    pub(crate) page_idx: usize,
    /// `[width, height]` of the decoded page.
    pub(crate) page_size: [u32; 2],
    /// The full window in decoded page px (it may reach past the page bottom into the next
    /// page: `Detection::extends_below`).
    pub(crate) window: PxRect,
    /// `Detection::confidence` in whole percent (`0..=100`), the number shown under the mark.
    pub(crate) confidence_percent: u8,
}

impl CopyPlacement {
    /// The part of the window that lies on its own page, or `None` when nothing does.
    pub(crate) fn on_page(&self) -> Option<PxRect> {
        let window = self.window;
        let [page_w, page_h] = self.page_size;
        let w = window.w.min(page_w.checked_sub(window.x)?);
        let h = window.h.min(page_h.checked_sub(window.y)?);
        (w > 0 && h > 0).then_some(PxRect { w, h, ..window })
    }

    /// The window's vertical centre as a fraction of its page's height, clamped to `0..=1` and
    /// rounded to `1 / 65535` (the scrollbar mark position); `None` for an empty page.
    pub(crate) fn centre_fraction(&self) -> Option<f32> {
        let page_h = u64::from(self.page_size[1]);
        if page_h == 0 {
            return None;
        }
        // Integer maths on twice the centre (`2·y + h`), rounded, then a lossless `u16 -> f32`.
        let centre_twice = 2 * u64::from(self.window.y) + u64::from(self.window.h);
        let steps = (centre_twice * u64::from(FRACTION_STEPS) + page_h) / (2 * page_h);
        let steps = u16::try_from(steps).unwrap_or(FRACTION_STEPS);
        Some(f32::from(steps) / f32::from(FRACTION_STEPS))
    }
}

/// Why a page was not searched.
#[derive(Debug)]
pub(crate) enum DetectSkipReason {
    /// The page could not be decoded (the decoder's message).
    Decode(String),
    /// The page is too wide for the search's memory budget (`DetectError::PageTooWideForBudget`).
    PageTooWide { width: u32 },
    /// The search's memory could not be allocated (`DetectError::OutOfMemory`).
    OutOfMemory { bytes: usize },
}

/// A page the run could not search.
#[derive(Debug)]
pub(crate) struct DetectSkippedPage {
    pub(crate) page_idx: usize,
    pub(crate) reason: DetectSkipReason,
}

/// Why a page's clean overlay was not used (the page was searched on its source alone).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CleanNote {
    /// The clean (`[width, height]`) differs in size from the decoded page.
    SizeMismatch { clean: [u32; 2], page: [u32; 2] },
    /// The clean file could not be read or decoded (diagnostic text, for the log).
    Unreadable(String),
}

impl fmt::Display for CleanNote {
    /// Diagnostic (English) text for log lines; the UI shows only a count.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SizeMismatch { clean, page } => write!(f, "clean is {}x{}, page is {}x{}", clean[0], clean[1], page[0], page[1]),
            Self::Unreadable(error) => write!(f, "clean unreadable: {error}"),
        }
    }
}

/// A searched page whose clean overlay was not used. The panel shows only their count (the
/// reasons are logged when the page loads).
#[derive(Debug)]
#[cfg_attr(not(test), expect(dead_code, reason = "page and reason are record data for the planned watermark-removal panel (WP-T2/T3 name the pages); remove this expect when it reads them"))]
pub(crate) struct DetectCleanNote {
    pub(crate) page_idx: usize,
    pub(crate) note: CleanNote,
}

/// One detection run of one template over the chapter. `Debug` is written by hand
/// (`ms_watermark::Template` has none); it leaves out the template, the cell grid and the
/// chapter key.
pub(crate) struct TemplateDetections {
    pub(crate) template_id: TemplateId,
    /// The template's name when the run loaded it.
    pub(crate) template_name: String,
    /// The template's revision when the run loaded it; a later revision makes the run outdated.
    pub(crate) template_revision: u64,
    /// The exact template the run searched for (a later store change does not alter it).
    pub(crate) template: Arc<Template>,
    /// Unique per stored run: set by `WatermarkDetections::replace` (0 before).
    pub(crate) run_serial: u64,
    /// The template's frame: every window is this size.
    pub(crate) frame: Frame,
    /// Every cell of the template's grid (row-major, frame px, `kept` marked); each copy's
    /// `cells` follow the kept cells in this order.
    #[expect(dead_code, reason = "record data for the planned watermark-cleaning tool (user requirement: a run carries everything a later cleaning step needs); remove this expect when that tool reads it")]
    pub(crate) cell_grid: Vec<GridCell>,
    /// `session::chapter_key` of the searched chapter.
    #[expect(dead_code, reason = "record data for the planned watermark-cleaning tool (user requirement: a run carries everything a later cleaning step needs); remove this expect when that tool reads it")]
    pub(crate) chapter: String,
    /// How many pages the run went through (searched or skipped).
    pub(crate) pages_total: usize,
    /// Every found copy, in page order, then the engine's order within a page.
    pub(crate) copies: Vec<DetectedCopy>,
    pub(crate) skipped: Vec<DetectSkippedPage>,
    /// Searched pages whose clean overlay was not used, in page order.
    pub(crate) clean_notes: Vec<DetectCleanNote>,
    /// Wall time of the run.
    pub(crate) elapsed: Duration,
}

impl fmt::Debug for TemplateDetections {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TemplateDetections")
            .field("template_id", &self.template_id)
            .field("template_name", &self.template_name)
            .field("template_revision", &self.template_revision)
            .field("run_serial", &self.run_serial)
            .field("frame", &self.frame)
            .field("pages_total", &self.pages_total)
            .field("copies", &self.copies)
            .field("skipped", &self.skipped)
            .field("clean_notes", &self.clean_notes)
            .field("elapsed", &self.elapsed)
            .finish_non_exhaustive()
    }
}

impl TemplateDetections {
    /// How many distinct pages hold at least one copy.
    pub(crate) fn pages_with_copies(&self) -> usize {
        // `copies` is in page order, so counting page changes counts distinct pages.
        let mut pages = 0;
        let mut last = None;
        for copy in &self.copies {
            if last != Some(copy.page_idx) {
                pages += 1;
                last = Some(copy.page_idx);
            }
        }
        pages
    }
}

/// The tab's detection records: at most one run per template.
#[derive(Debug, Default)]
pub(crate) struct WatermarkDetections {
    runs: Vec<TemplateDetections>,
    /// Moves on every change.
    revision: u64,
}

impl WatermarkDetections {
    /// A new empty store behind the shared handle.
    pub(crate) fn shared() -> SharedWatermarkDetections {
        Arc::new(Mutex::new(Self::default()))
    }

    /// Moves on every change (`replace`, a successful `remove`): a reader caching something
    /// derived from the runs rebuilds it when this differs from the value it was built at.
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    /// Where every stored copy sits, run by run (a copy of plain values). Test-only: the watermark
    /// tool's marks skip copies with a removal layer and read the runs directly.
    #[cfg(test)]
    pub(crate) fn placements(&self) -> Vec<CopyPlacement> {
        self.runs.iter().flat_map(|run| run.copies.iter().map(|copy| copy.placement(run.frame))).collect()
    }

    /// Every run, in the order they were first stored.
    pub(crate) fn runs(&self) -> &[TemplateDetections] {
        &self.runs
    }

    /// Stores `run`, replacing the template's previous run in place, and assigns its
    /// `run_serial` (the new revision, so serials never repeat).
    pub(crate) fn replace(&mut self, mut run: TemplateDetections) {
        run.run_serial = self.revision + 1;
        match self.runs.iter_mut().find(|old| old.template_id == run.template_id) {
            Some(old) => *old = run,
            None => self.runs.push(run),
        }
        self.revision += 1;
    }

    /// Drops the run of template `id`; returns whether there was one.
    pub(crate) fn remove(&mut self, id: &TemplateId) -> bool {
        let before = self.runs.len();
        self.runs.retain(|run| &run.template_id != id);
        let removed = self.runs.len() != before;
        if removed {
            self.revision += 1;
        }
        removed
    }

    /// Drops the copies `ids` (`DetectedCopy::copy_id`) of template `template_id`'s run
    /// `run_serial`; a run left without copies by this call is dropped too. Returns how many
    /// copies were dropped (0 when the run is not stored any more, e.g. replaced by a newer run).
    /// The revision moves when anything was dropped.
    pub(crate) fn drop_copies(&mut self, template_id: &TemplateId, run_serial: u64, ids: &[u32]) -> usize {
        let Some(position) = self.runs.iter().position(|run| &run.template_id == template_id && run.run_serial == run_serial) else {
            return 0;
        };
        let run = &mut self.runs[position];
        let before = run.copies.len();
        run.copies.retain(|copy| !ids.contains(&copy.copy_id));
        let dropped = before - run.copies.len();
        if dropped > 0 {
            if run.copies.is_empty() {
                self.runs.remove(position);
            }
            self.revision += 1;
        }
        dropped
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A copy at `(x, y)` on page `page_idx` of a `page_size` page (no cells).
    pub(crate) fn copy_at(page_idx: usize, page_size: [u32; 2], x: u32, y: u32) -> DetectedCopy {
        let detection = Detection { x, y, median: 1.0, side: 0.0, agree: 1.0, informative: 6, matched: 0.5, extends_below: false, cells: Vec::new() };
        DetectedCopy { copy_id: 0, page_idx, page_size, detection }
    }

    /// A run of template `id` holding `copies` (renumbered `0..`) with a 40 × 20 frame.
    pub(crate) fn run_of(id: &str, mut copies: Vec<DetectedCopy>) -> TemplateDetections {
        for (copy_id, copy) in (0u32..).zip(copies.iter_mut()) {
            copy.copy_id = copy_id;
        }
        TemplateDetections {
            template_id: TemplateId::parse(id).expect("a valid id"),
            template_name: "mark".to_owned(),
            template_revision: 1,
            template: Arc::new(test_template()),
            run_serial: 0,
            frame: Frame { w: 40, h: 20 },
            cell_grid: Vec::new(),
            chapter: "t/c".to_owned(),
            pages_total: 3,
            copies,
            skipped: Vec::new(),
            clean_notes: Vec::new(),
            elapsed: Duration::ZERO,
        }
    }

    /// A blank (fully transparent) template of the test frame, 40 × 20.
    pub(crate) fn test_template() -> Template {
        let values = 40 * 20 * 3;
        Template::from_parts(Frame { w: 40, h: 20 }, vec![0.0; values], vec![0.0; values]).expect("a valid blank template")
    }

    const ID_A: &str = "0123456789abcdef0123456789abcdef";
    const ID_B: &str = "fedcba9876543210fedcba9876543210";

    #[test]
    fn a_window_past_the_page_bottom_is_clipped_to_the_page() {
        let frame = Frame { w: 40, h: 20 };
        let inside = copy_at(0, [100, 100], 10, 30).placement(frame);
        assert_eq!(inside.on_page(), Some(PxRect { x: 10, y: 30, w: 40, h: 20 }));
        let crossing = copy_at(0, [100, 100], 70, 90).placement(frame);
        assert_eq!(crossing.window, PxRect { x: 70, y: 90, w: 40, h: 20 });
        assert_eq!(crossing.on_page(), Some(PxRect { x: 70, y: 90, w: 30, h: 10 }));
        assert_eq!(copy_at(0, [100, 100], 10, 100).placement(frame).on_page(), None, "nothing left on the page");
    }

    #[test]
    fn the_placement_carries_the_confidence_in_whole_percent() {
        let mut copy = copy_at(0, [100, 100], 0, 0);
        copy.detection.agree = 0.874;
        assert_eq!(copy.placement(Frame { w: 40, h: 20 }).confidence_percent, 87);
        assert_eq!(confidence_percent(0.736), 74, "rounded, not truncated");
        assert_eq!(confidence_percent(1.0), 100);
        assert_eq!(confidence_percent(f32::NAN), 0);
    }

    #[test]
    fn the_scrollbar_position_is_the_window_centre_clamped() {
        let frame = Frame { w: 40, h: 20 };
        let centre = copy_at(0, [100, 200], 0, 90).placement(frame).centre_fraction().expect("a sized page");
        assert!((centre - 0.5).abs() < 1e-4, "{centre}");
        let past = copy_at(0, [100, 200], 0, 199).placement(frame).centre_fraction().expect("a sized page");
        assert!((past - 1.0).abs() < f32::EPSILON, "clamped to the page: {past}");
        assert_eq!(copy_at(0, [100, 0], 0, 0).placement(frame).centre_fraction(), None);
    }

    #[test]
    fn a_new_run_replaces_the_templates_old_one() {
        let mut store = WatermarkDetections::default();
        assert_eq!(store.revision(), 0);
        store.replace(run_of(ID_A, vec![copy_at(0, [100, 100], 0, 0)]));
        assert_eq!(store.revision(), 1);
        store.replace(run_of(ID_B, Vec::new()));
        store.replace(run_of(ID_A, vec![copy_at(1, [100, 100], 0, 0), copy_at(1, [100, 100], 50, 50), copy_at(2, [100, 100], 0, 0)]));
        assert_eq!(store.runs().len(), 2);
        assert_eq!(store.runs()[0].template_id.as_str(), ID_A, "replaced in place");
        assert_eq!(store.runs()[0].copies.len(), 3);
        assert_eq!(store.runs()[0].pages_with_copies(), 2);
        assert_eq!(store.placements().len(), 3);
        assert_eq!(store.revision(), 3);
        assert!(store.remove(&TemplateId::parse(ID_A).expect("a valid id")));
        assert!(!store.remove(&TemplateId::parse(ID_A).expect("a valid id")));
        assert_eq!(store.revision(), 4, "a remove of nothing changes nothing");
        assert_eq!(store.runs().len(), 1);
        assert!(store.placements().is_empty());
    }

    #[test]
    fn every_stored_run_gets_a_new_serial() {
        let mut store = WatermarkDetections::default();
        store.replace(run_of(ID_A, Vec::new()));
        store.replace(run_of(ID_B, Vec::new()));
        store.replace(run_of(ID_A, Vec::new()));
        let serials: Vec<u64> = store.runs().iter().map(|run| run.run_serial).collect();
        assert_eq!(serials, [3, 2], "the replaced run took a fresh serial");
    }

    #[test]
    fn dropped_copies_leave_the_run_and_ids_stay_stable() {
        let id = TemplateId::parse(ID_A).expect("a valid id");
        let mut store = WatermarkDetections::default();
        store.replace(run_of(ID_A, vec![copy_at(0, [100, 100], 0, 0), copy_at(0, [100, 100], 50, 0), copy_at(1, [100, 100], 0, 0)]));
        let serial = store.runs()[0].run_serial;
        let revision = store.revision();
        assert_eq!(store.drop_copies(&id, serial + 1, &[0]), 0, "another run's serial drops nothing");
        assert_eq!(store.drop_copies(&TemplateId::parse(ID_B).expect("a valid id"), serial, &[0]), 0);
        assert_eq!(store.drop_copies(&id, serial, &[7]), 0, "an unknown copy drops nothing");
        assert_eq!(store.revision(), revision, "nothing dropped, nothing changed");
        assert_eq!(store.drop_copies(&id, serial, &[1]), 1);
        assert_eq!(store.revision(), revision + 1);
        let ids: Vec<u32> = store.runs()[0].copies.iter().map(|copy| copy.copy_id).collect();
        assert_eq!(ids, [0, 2], "the remaining copies keep their ids");
        assert_eq!(store.drop_copies(&id, serial, &[0, 2]), 2);
        assert!(store.runs().is_empty(), "a run left empty is dropped");
        assert_eq!(store.revision(), revision + 2);
        assert_eq!(store.drop_copies(&id, serial, &[0]), 0);
    }
}
