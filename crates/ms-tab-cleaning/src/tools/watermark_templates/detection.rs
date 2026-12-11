/*
File: crates/ms-tab-cleaning/src/tools/watermark_templates/detection.rs

Purpose:
The tool side of «Найти в главе»: the detection state of the «Водяные знаки» tool (idle, one
run in flight, a failure), the commands its panel buttons raise, the per-template result view
the template list shows (built from the tab's `WatermarkDetections`), every detection text, and
the marks of the stored results on the pages and on the canvas scrollbar.

Key structures:
- `DetectionState`: `Idle` / `Running` / `Failed`.
- `DetectCommand`: what a detection button asks the tool to do next frame.
- `RunView`: one stored run as a list row shows it (a per-frame snapshot, no lock held).
- `FoundMarks`: the stored copies without a removal layer as page marks and confidence labels
  (per page) and scrollbar marks, rebuilt only when either store's revision moves, outside the
  lock.

Key functions:
- `run_views()`: the snapshot of the stored runs.
- `draw_status()`: the running / failed block above the template list.
- `draw_run_summary()`: a template's result lines and «Очистить результаты».
- `found_page_mark()`, `found_label()`, `found_scroll_marks()`: copy placements as canvas marks
  and confidence labels (pure).

Notes:
- The detection never writes anything; image sets may run it.
- A run is shown as OUTDATED when the listed template's revision differs from the revision the
  run loaded (the template was extended or renamed since); it is never dropped automatically.
*/

use std::collections::{HashMap, HashSet};

use eframe::egui;
use ms_watermark::{DetectSetupError, TemplateId};

use super::detect_job::{DetectFailure, DetectJob, DetectPhase};
use super::marks::{ConfidenceLabel, MarkKind, PageMark};
use super::super::base::ToolScrollMark;
use crate::watermark_detections::{self as detections, CopyPlacement, DetectSkipReason, DetectSkippedPage, SharedWatermarkDetections, TemplateDetections};
use crate::watermark_removals::CopyKey;

/// A run in flight.
pub(super) struct DetectRun {
    /// The template searched for.
    pub(super) id: TemplateId,
    /// Its name when the run started (for the title).
    pub(super) name: String,
    pub(super) phase: DetectPhase,
    pub(super) job: DetectJob,
}

/// The tool's detection state; at most one run at a time.
#[derive(Default)]
pub(super) enum DetectionState {
    #[default]
    Idle,
    Running(Box<DetectRun>),
    /// The last run failed (user text); «Закрыть» returns to `Idle`.
    Failed { error: String },
}

impl DetectionState {
    /// The template a run is searching for now.
    pub(super) fn running_id(&self) -> Option<&TemplateId> {
        match self {
            Self::Running(run) => Some(&run.id),
            Self::Idle | Self::Failed { .. } => None,
        }
    }
}

/// What a detection button asks the tool to do (run in the next `draw_overlay_ui`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DetectCommand {
    /// «Найти в главе» on a template row.
    Start { id: TemplateId, name: String },
    /// «Остановить» on the running block.
    Cancel,
    /// «Очистить результаты» of a template's run.
    Clear(TemplateId),
    /// «Закрыть» on a failure.
    Dismiss,
}

/// One stored run as the list shows it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct RunView {
    pub(super) id: TemplateId,
    /// The template's name when the run loaded it.
    pub(super) name: String,
    /// The template's revision when the run loaded it.
    pub(super) revision: u64,
    pub(super) copies: usize,
    /// Pages holding at least one copy.
    pub(super) pages: usize,
    /// Pages the run went through (searched or skipped).
    pub(super) pages_total: usize,
    /// Run time in seconds.
    pub(super) seconds: f64,
    /// One text per skipped page.
    pub(super) skipped: Vec<String>,
    /// Searched pages whose clean overlay was not used (another size, unreadable).
    pub(super) clean_ignored: usize,
}

/// The snapshot of the stored runs (taken under a brief lock, drawn without it).
pub(super) fn run_views(runs: &[TemplateDetections]) -> Vec<RunView> {
    runs.iter()
        .map(|run| RunView {
            id: run.template_id.clone(),
            name: run.template_name.clone(),
            revision: run.template_revision,
            copies: run.copies.len(),
            pages: run.pages_with_copies(),
            pages_total: run.pages_total,
            seconds: run.elapsed.as_secs_f64(),
            skipped: run.skipped.iter().map(skip_text).collect(),
            clean_ignored: run.clean_notes.len(),
        })
        .collect()
}

/// The text of a page the run skipped (the build's skip texts, same meaning).
pub(super) fn skip_text(skipped: &DetectSkippedPage) -> String {
    let page = skipped.page_idx + 1;
    match &skipped.reason {
        DetectSkipReason::Decode(error) => tf!("cleaning.tools.watermark_templates.skip_decode_label", page = page, error = error),
        DetectSkipReason::PageTooWide { width } => tf!("cleaning.tools.watermark_templates.skip_too_wide_label", page = page, width = width),
        DetectSkipReason::OutOfMemory { bytes } => tf!("cleaning.tools.watermark_templates.skip_out_of_memory_label", page = page, mib = bytes.div_ceil(1024 * 1024)),
    }
}

/// The user text of a run that could not search template `name`.
pub(super) fn failure_text(name: &str, failure: &DetectFailure) -> String {
    match failure {
        DetectFailure::Store(error) => tf!("cleaning.tools.watermark_templates.detect_store_error", name = name, error = error),
        DetectFailure::Template(error) => tf!("cleaning.tools.watermark_templates.detect_template_error", name = name, error = error),
        DetectFailure::Setup(DetectSetupError::NoDetail) => tf!("cleaning.tools.watermark_templates.detect_no_detail_error", name = name),
        DetectFailure::Setup(DetectSetupError::TooFewCells { kept, needed }) => tf!("cleaning.tools.watermark_templates.detect_too_few_cells_error", name = name, kept = kept, needed = needed),
    }
}

/// The progress text of a run.
fn phase_text(phase: DetectPhase) -> String {
    match phase {
        DetectPhase::Starting => t!("cleaning.tools.watermark_templates.phase_starting_status").to_owned(),
        DetectPhase::Loading => t!("cleaning.tools.watermark_templates.phase_loading_status").to_owned(),
        DetectPhase::Scan { done, total } => tf!("cleaning.tools.watermark_templates.phase_scan_status", done = done, total = total),
    }
}

/// The running / failed block above the template list (nothing while idle).
pub(super) fn draw_status(ui: &mut egui::Ui, state: &DetectionState, command: &mut Option<DetectCommand>) {
    match state {
        DetectionState::Idle => {}
        DetectionState::Running(run) => {
            ui.strong(tf!("cleaning.tools.watermark_templates.detect_running_title", name = run.name));
            ui.add(egui::ProgressBar::new(run.phase.fraction()).text(phase_text(run.phase)));
            if ui.button(t!("cleaning.tools.watermark_templates.cancel_run_button")).clicked() {
                *command = Some(DetectCommand::Cancel);
            }
            ui.separator();
        }
        DetectionState::Failed { error } => {
            ui.colored_label(ms_theme::status::ERROR, error.as_str());
            if ui.button(t!("cleaning.tools.watermark_templates.close_button")).clicked() {
                *command = Some(DetectCommand::Dismiss);
            }
            ui.separator();
        }
    }
}

/// A template's result lines: counts and time, «устарело» when `current_revision` (the listed
/// template's; `None` = no longer listed) differs from the run's, one line for the pages whose
/// clean was not used, the skipped pages, and «Очистить результаты» (disabled with `clear_block`
/// as its reason when set: the template has unapplied removal layers).
pub(super) fn draw_run_summary(ui: &mut egui::Ui, run: &RunView, current_revision: Option<u64>, clear_block: Option<&str>, command: &mut Option<DetectCommand>) {
    let (text, partial) = summary_text(run);
    if partial {
        ui.colored_label(ms_theme::status::WARNING, text);
    } else {
        ui.label(text);
    }
    if current_revision.is_some_and(|revision| revision != run.revision) {
        ui.colored_label(ms_theme::status::WARNING, tf!("cleaning.tools.watermark_templates.detect_outdated_label", button = t!("cleaning.tools.watermark_templates.detect_button")));
    }
    if run.clean_ignored > 0 {
        ui.colored_label(ms_theme::status::WARNING, tp!("cleaning.tools.watermark_templates.detect_clean_ignored_label", run.clean_ignored));
    }
    for skipped in &run.skipped {
        ui.colored_label(ms_theme::status::WARNING, skipped.as_str());
    }
    let clear = ui.add_enabled(clear_block.is_none(), egui::Button::new(t!("cleaning.tools.watermark_templates.detect_clear_button")).small());
    let clear = match clear_block {
        Some(reason) => clear.on_disabled_hover_text(reason),
        None => clear,
    };
    if clear.clicked() {
        *command = Some(DetectCommand::Clear(run.id.clone()));
    }
}

/// The headline of a run and whether it is PARTIAL (some or all pages were skipped, so «not
/// found» would be a claim about pages never searched).
pub(super) fn summary_text(run: &RunView) -> (String, bool) {
    let seconds = format!("{:.1}", run.seconds);
    let searched = run.pages_total.saturating_sub(run.skipped.len());
    if searched == 0 && run.pages_total > 0 {
        return (t!("cleaning.tools.watermark_templates.detect_nothing_searched_label").to_owned(), true);
    }
    let partial = !run.skipped.is_empty();
    let headline = match (run.copies, partial) {
        (0, false) => tf!("cleaning.tools.watermark_templates.detect_none_label", seconds = seconds),
        (0, true) => tf!("cleaning.tools.watermark_templates.detect_none_searched_label", seconds = seconds),
        (_, _) => tf!(
            "cleaning.tools.watermark_templates.detect_summary_label",
            copies = tp!("cleaning.tools.watermark_templates.copies_count", run.copies),
            pages = tp!("cleaning.tools.watermark_templates.detect_pages_count", run.pages),
            seconds = seconds,
        ),
    };
    if !partial {
        return (headline, false);
    }
    let coverage = tf!(
        "cleaning.tools.watermark_templates.detect_partial_label",
        searched = searched,
        total = tp!("cleaning.tools.watermark_templates.detect_pages_of_total", run.pages_total),
    );
    (format!("{headline}\n{coverage}"), true)
}

/// A placement as a page mark: its window clipped to its page (a window may reach past the
/// page bottom into the next page); `None` when nothing of it lies on the page.
pub(super) fn found_page_mark(placement: &CopyPlacement) -> Option<PageMark> {
    Some(PageMark { page_idx: placement.page_idx, rect: placement.on_page()?, page_size: placement.page_size, kind: MarkKind::Found })
}

/// A placement's confidence label, under the same clipped box as its page mark; `None` when
/// nothing of the window lies on its page. The text is formatted in the active locale.
pub(super) fn found_label(placement: &CopyPlacement) -> Option<ConfidenceLabel> {
    let percent = placement.confidence_percent;
    Some(ConfidenceLabel { rect: placement.on_page()?, page_size: placement.page_size, percent, text: confidence_text(percent) })
}

/// The label text of a copy with `percent` confidence.
fn confidence_text(percent: u8) -> String {
    tf!("cleaning.tools.watermark_templates.detect_confidence_label", percent = percent)
}

/// Where every stored copy WITHOUT a removal layer (`removed`) sits, run by run.
fn placements_without_layers(runs: &[TemplateDetections], removed: &HashSet<CopyKey>) -> Vec<CopyPlacement> {
    runs.iter()
        .flat_map(|run| {
            run.copies
                .iter()
                .filter(|copy| removed.is_empty() || !removed.contains(&CopyKey { template_id: run.template_id.clone(), run_serial: run.run_serial, copy_id: copy.copy_id }))
                .map(|copy| copy.placement(run.frame))
        })
        .collect()
}

/// One scrollbar mark per placement, at its window's vertical centre.
pub(super) fn found_scroll_marks(placements: &[CopyPlacement]) -> Vec<ToolScrollMark> {
    placements
        .iter()
        .filter_map(|placement| Some(ToolScrollMark { page_idx: placement.page_idx, v: placement.centre_fraction()?, colour: MarkKind::Found.colour() }))
        .collect()
}

/// The stored copies WITHOUT a removal layer as ready marks (one owner of "which copies show as
/// found": a removed copy shows as its layer instead): marks and confidence labels per page for
/// `draw_page_marks`, one list for the scrollbar, and the counts the removal panel shows. Rebuilt
/// by `refresh` only when the detection store's or the removal store's revision moved (the label
/// texts also when the UI locale changed); painting reads it without touching a lock and without
/// formatting anything.
#[derive(Default)]
pub(super) struct FoundMarks {
    /// The detection and removal store revisions the marks were built at (`None` = never built).
    revision: Option<(u64, Option<u64>)>,
    /// Found copies without a layer.
    copies: usize,
    /// Stored detection runs.
    runs: usize,
    by_page: HashMap<usize, Vec<PageMark>>,
    labels: HashMap<usize, Vec<ConfidenceLabel>>,
    /// The locale the label texts were formatted in (`None` = never formatted).
    labels_locale: Option<ms_i18n::LocaleTag>,
    scroll: Vec<ToolScrollMark>,
}

impl FoundMarks {
    /// Rebuilds the marks when the detection store changed since the last build, or the removal
    /// store did (`removed` = the copies with a layer, at removal revision `removed_revision`);
    /// returns whether it did. The lock is held for the revision read and, after a change, one
    /// copy of the placements of the copies without a layer; the marks are built after it is
    /// released. Without a change, the label texts are re-formatted when the UI locale differs
    /// from the one they were formatted in (not reported: a locale switch repaints the UI).
    pub(super) fn refresh(&mut self, shared: &SharedWatermarkDetections, removed: &HashSet<CopyKey>, removed_revision: Option<u64>) -> bool {
        let locale = ms_i18n::active_locale();
        let placements = {
            let store = detections::lock(shared);
            let revision = (store.revision(), removed_revision);
            if self.revision == Some(revision) {
                None
            } else {
                self.revision = Some(revision);
                self.runs = store.runs().len();
                Some(placements_without_layers(store.runs(), removed))
            }
        };
        let Some(placements) = placements else {
            if self.labels_locale.as_ref() != Some(&locale) {
                for label in self.labels.values_mut().flatten() {
                    label.text = confidence_text(label.percent);
                }
                self.labels_locale = Some(locale);
            }
            return false;
        };
        self.by_page.clear();
        self.labels.clear();
        for placement in &placements {
            if let Some(mark) = found_page_mark(placement) {
                self.by_page.entry(mark.page_idx).or_default().push(mark);
            }
            if let Some(label) = found_label(placement) {
                self.labels.entry(placement.page_idx).or_default().push(label);
            }
        }
        self.labels_locale = Some(locale);
        self.scroll = found_scroll_marks(&placements);
        self.copies = placements.len();
        true
    }

    /// Found copies without a removal layer.
    pub(super) fn copies(&self) -> usize {
        self.copies
    }

    /// Stored detection runs (an empty run counts: its template was searched).
    pub(super) fn runs(&self) -> usize {
        self.runs
    }

    /// The marks of page `page_idx`.
    pub(super) fn page(&self, page_idx: usize) -> &[PageMark] {
        self.by_page.get(&page_idx).map_or(&[], Vec::as_slice)
    }

    /// The confidence labels of page `page_idx`.
    pub(super) fn labels(&self, page_idx: usize) -> &[ConfidenceLabel] {
        self.labels.get(&page_idx).map_or(&[], Vec::as_slice)
    }

    /// The scrollbar marks.
    pub(super) fn scroll(&self) -> &[ToolScrollMark] {
        &self.scroll
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watermark_detections::WatermarkDetections;
    use crate::watermark_detections::tests::{copy_at, run_of};
    use ms_watermark::PxRect;

    const ID_A: &str = "0123456789abcdef0123456789abcdef";
    const ID_B: &str = "fedcba9876543210fedcba9876543210";

    #[test]
    fn found_copies_mark_their_own_page_clipped() {
        let shared = WatermarkDetections::shared();
        detections::lock(&shared).replace(run_of(ID_A, vec![copy_at(0, [100, 100], 10, 90), copy_at(1, [100, 100], 5, 5)]));
        let mut marks = FoundMarks::default();
        assert!(marks.refresh(&shared, &HashSet::new(), None));
        assert_eq!(marks.page(0), &[PageMark { page_idx: 0, rect: PxRect { x: 10, y: 90, w: 40, h: 10 }, page_size: [100, 100], kind: MarkKind::Found }]);
        assert_eq!(marks.page(1).len(), 1);
        assert!(marks.page(2).is_empty());
    }

    #[test]
    fn every_found_copy_carries_its_confidence_label() {
        let _guard = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let tag = ms_i18n::LocaleTag::parse("en").expect("the `en` tag parses");
        ms_i18n::set_locale(&tag).expect("the embedded English catalog installs");
        let shared = WatermarkDetections::shared();
        let mut weak = copy_at(0, [100, 100], 10, 90);
        weak.detection.agree = 0.874;
        detections::lock(&shared).replace(run_of(ID_A, vec![weak, copy_at(2, [100, 100], 0, 0), copy_at(3, [100, 100], 0, 100)]));
        let mut marks = FoundMarks::default();
        assert!(marks.refresh(&shared, &HashSet::new(), None));
        let label = ConfidenceLabel { rect: PxRect { x: 10, y: 90, w: 40, h: 10 }, page_size: [100, 100], percent: 87, text: "Confidence 87%".to_owned() };
        assert_eq!(marks.labels(0), &[label], "the label sits under the box clipped to its page");
        assert_eq!(marks.labels(2).iter().map(|label| label.percent).collect::<Vec<_>>(), [100]);
        assert!(marks.labels(3).is_empty(), "nothing of the window on its page: no mark, no label");
        assert!(marks.page(3).is_empty());
    }

    #[test]
    fn every_found_copy_has_one_scrollbar_mark_at_its_centre() {
        let shared = WatermarkDetections::shared();
        detections::lock(&shared).replace(run_of(ID_A, vec![copy_at(0, [100, 200], 0, 90)]));
        detections::lock(&shared).replace(run_of(ID_B, vec![copy_at(3, [100, 100], 0, 0)]));
        let mut marks = FoundMarks::default();
        marks.refresh(&shared, &HashSet::new(), None);
        let scroll = marks.scroll();
        assert_eq!(scroll.len(), 2);
        assert_eq!(scroll[0].page_idx, 0);
        assert!((scroll[0].v - 0.5).abs() < 1e-4);
        assert_eq!(scroll[1].page_idx, 3);
        assert!((scroll[1].v - 0.1).abs() < 1e-4);
        assert!(scroll.iter().all(|mark| mark.colour == ms_theme::canvas::FOUND));
    }

    #[test]
    fn the_marks_are_rebuilt_only_after_a_store_change() {
        let shared = WatermarkDetections::shared();
        let mut marks = FoundMarks::default();
        assert!(marks.refresh(&shared, &HashSet::new(), None), "the first refresh builds");
        assert!(!marks.refresh(&shared, &HashSet::new(), None), "nothing changed");
        detections::lock(&shared).replace(run_of(ID_A, vec![copy_at(0, [100, 100], 0, 0)]));
        assert!(marks.refresh(&shared, &HashSet::new(), None));
        assert_eq!(marks.scroll().len(), 1);
        detections::lock(&shared).remove(&TemplateId::parse(ID_A).expect("a valid id"));
        assert!(marks.refresh(&shared, &HashSet::new(), None));
        assert!(marks.scroll().is_empty() && marks.page(0).is_empty());
    }

    #[test]
    fn a_removed_copy_is_no_longer_marked_as_found() {
        let shared = WatermarkDetections::shared();
        detections::lock(&shared).replace(run_of(ID_A, vec![copy_at(0, [100, 100], 0, 0), copy_at(0, [100, 100], 50, 50)]));
        let serial = detections::lock(&shared).runs()[0].run_serial;
        let mut marks = FoundMarks::default();
        assert!(marks.refresh(&shared, &HashSet::new(), Some(0)));
        assert_eq!((marks.copies(), marks.runs()), (2, 1));
        let removed: HashSet<CopyKey> = [CopyKey { template_id: TemplateId::parse(ID_A).expect("a valid id"), run_serial: serial, copy_id: 1 }].into();
        assert!(!marks.refresh(&shared, &removed, Some(0)), "same revisions: no rebuild");
        assert!(marks.refresh(&shared, &removed, Some(1)), "a removal store change rebuilds");
        assert_eq!(marks.copies(), 1);
        assert_eq!(marks.page(0).len(), 1);
        assert_eq!(marks.scroll().len(), 1);
    }

    fn view(copies: usize, pages_total: usize, skipped: usize) -> RunView {
        RunView {
            id: TemplateId::parse(ID_A).expect("a valid id"),
            name: "mark".to_owned(),
            revision: 1,
            copies,
            pages: usize::from(copies > 0),
            pages_total,
            seconds: 1.0,
            skipped: vec!["skipped".to_owned(); skipped],
            clean_ignored: 0,
        }
    }

    #[test]
    fn a_partial_or_empty_search_is_not_reported_as_not_found() {
        let _guard = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let tag = ms_i18n::LocaleTag::parse("en").expect("the `en` tag parses");
        ms_i18n::set_locale(&tag).expect("the embedded English catalog installs");
        assert_eq!(summary_text(&view(0, 4, 0)), (tf!("cleaning.tools.watermark_templates.detect_none_label", seconds = "1.0"), false));
        let (text, partial) = summary_text(&view(0, 4, 4));
        assert!(partial);
        assert_eq!(text, t!("cleaning.tools.watermark_templates.detect_nothing_searched_label"));
        let (text, partial) = summary_text(&view(0, 4, 1));
        assert!(partial);
        assert!(text.starts_with(&tf!("cleaning.tools.watermark_templates.detect_none_searched_label", seconds = "1.0")), "{text}");
        assert!(text.ends_with("Only 3 of 4 pages were searched; the skipped pages are listed below."), "{text}");
        let (text, partial) = summary_text(&view(2, 4, 1));
        assert!(partial && text.contains("Only 3 of 4 pages"), "{text}");
        assert!(!summary_text(&view(2, 4, 0)).1);
    }
}
