/*
File: crates/ms-tab-cleaning/src/tools/watermark_templates/detect_job.rs

Purpose:
The «Найти в главе» job of the «Водяные знаки» tool: on one worker (`job_worker`), load a
stored template, prepare its detection form and search every page of the chapter in order for
copies on ANY background — each page AS THE CANVAS SHOWS IT (its clean over the source,
`page_source`), so a copy already cleaned is not found — dropping the copies a page seam found
twice. Nothing is written: the
run goes back to the GUI, which stores it in the tab's `WatermarkDetections`.

Key structures:
- `DetectInput`: the GUI-thread snapshot a run works from.
- `DetectPhase`: progress; `DetectEnd`: done / cancelled / failed; `DetectFailure`: why a run
  could not start searching.
- `DetectJob`: the running worker (poll, cancel, join on drop).

Key functions:
- `run_detect()`: the worker body (synchronous; the tests drive it directly too).

Notes:
- Memory: at most TWO composited pages held across steps — the page being searched and the
  next one, which is the search's context below the page seam and becomes the searched page of
  the next step (each page is loaded once; the composite is built in the source's buffer, and
  the clean `Arc` is released right after).
- A page whose clean cannot be used (another size, unreadable) is searched on its source and
  listed in the run's `clean_notes`.
- Copies get `copy_id` = their index in the run, in the order they are recorded.
- Seam duplicates: a copy crossing a page seam can be found from both pages; the engine's
  `drop_seam_duplicates` keeps the earlier page's copy. It is fed the page above's RAW list (as
  `detect_page` returned it, before that page's own deduplication); the deduplicated list is
  what is stored. Only ADJACENT pages are compared: a skipped page breaks the chain.
- A page that cannot be decoded or that the engine refuses is SKIPPED and listed; a template
  that cannot be loaded or prepared fails the run. Cancel is checked between pages and inside
  `detect_page`.
- Logs (`[cleaning::watermark_templates]`): start, finish with counts and time, every skip and
  failure.
*/

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use image::RgbImage;
use ms_log::runtime_log;
use ms_watermark::{DetectError, DetectSetupError, DetectTemplate, Detection, StoreError, TemplateError, TemplateId, TemplateStore, detect_page, drop_seam_duplicates};

use super::build_job::ratio;
use super::job_worker::JobWorker;
use super::page_source::{ChapterPages, PageSource, load_page};
use super::store_jobs::LOG_TAG;
use crate::watermark_detections::{CleanNote, DetectCleanNote, DetectSkipReason, DetectSkippedPage, DetectedCopy, TemplateDetections};

/// What a run works from (snapshotted on the GUI thread).
#[derive(Clone)]
pub(super) struct DetectInput {
    /// `session::chapter_key` of the open chapter.
    pub(super) chapter: String,
    pub(super) store_root: PathBuf,
    pub(super) id: TemplateId,
    /// Every page of the chapter, in order, with the canvas's clean model.
    pub(super) pages: ChapterPages,
}

/// Progress of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DetectPhase {
    /// The worker started.
    Starting,
    /// The template is being loaded and prepared.
    Loading,
    /// Chapter pages searched (`done` of `total`).
    Scan { done: usize, total: usize },
}

impl DetectPhase {
    /// The progress bar's fraction in `0..=1`.
    pub(super) fn fraction(self) -> f32 {
        match self {
            Self::Starting | Self::Loading => 0.0,
            Self::Scan { done, total } => {
                if total == 0 {
                    1.0
                } else {
                    ratio(done.min(total), total)
                }
            }
        }
    }
}

/// Why a run could not search.
#[derive(Debug, thiserror::Error)]
pub(super) enum DetectFailure {
    /// The template could not be loaded.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The stored library yields no template.
    #[error(transparent)]
    Template(#[from] TemplateError),
    /// The template has no form detection can search for.
    #[error(transparent)]
    Setup(#[from] DetectSetupError),
}

/// How a run ended.
pub(super) enum DetectEnd {
    Done(Box<TemplateDetections>),
    /// The cancel flag was set; nothing was produced.
    Cancelled,
    Failed(DetectFailure),
}

/// What one poll of a run found.
pub(super) type DetectPoll = super::job_worker::JobPoll<DetectPhase, DetectEnd>;

/// A running detection.
pub(super) struct DetectJob(JobWorker<DetectPhase, DetectEnd>);

impl DetectJob {
    /// Starts `input` on a worker.
    ///
    /// # Errors
    /// The OS refused the thread.
    pub(super) fn start(input: DetectInput) -> std::io::Result<Self> {
        JobWorker::start("detection", "cleaning-wm-detect", move |cancel, progress| run_detect(input, cancel, progress)).map(Self)
    }

    /// Test seam: a run whose worker died without answering.
    #[cfg(test)]
    pub(super) fn lost() -> Self {
        Self(JobWorker::lost("detection"))
    }

    /// Asks the worker to stop; it answers `DetectEnd::Cancelled` at its next check.
    pub(super) fn cancel(&self) {
        self.0.cancel();
    }

    /// Drains the worker's messages.
    pub(super) fn poll(&mut self) -> DetectPoll {
        self.0.poll()
    }
}

/// The worker body: runs `input` to its end, reporting progress through `progress`.
pub(super) fn run_detect(input: DetectInput, cancel: &AtomicBool, progress: &mut dyn FnMut(DetectPhase)) -> DetectEnd {
    progress(DetectPhase::Starting);
    let started = Instant::now();
    let DetectInput { chapter, store_root, id, pages } = input;
    runtime_log::log_info(format!("{LOG_TAG} detection of {id} started: chapter {chapter}, {} page(s) (root {})", pages.pages.len(), store_root.display()));
    match detect_chapter(&chapter, &store_root, &id, &pages, cancel, progress) {
        Ok(Some(mut run)) => {
            run.elapsed = started.elapsed();
            runtime_log::log_info(format!(
                "{LOG_TAG} detection of {id} finished: {} copy(ies) on {} page(s), {} page(s) skipped, clean not used on {} page(s), {:.1} s",
                run.copies.len(),
                run.pages_with_copies(),
                run.skipped.len(),
                run.clean_notes.len(),
                run.elapsed.as_secs_f64()
            ));
            DetectEnd::Done(Box::new(run))
        }
        Ok(None) => {
            runtime_log::log_info(format!("{LOG_TAG} detection of {id} cancelled"));
            DetectEnd::Cancelled
        }
        Err(failure) => {
            runtime_log::log_warn(format!("{LOG_TAG} detection of {id} failed: {failure}"));
            DetectEnd::Failed(failure)
        }
    }
}

/// Loads and prepares the template, then searches every page. `Ok(None)` = cancelled.
fn detect_chapter(chapter: &str, store_root: &std::path::Path, id: &TemplateId, chapter_pages: &ChapterPages, cancel: &AtomicBool, progress: &mut dyn FnMut(DetectPhase)) -> Result<Option<TemplateDetections>, DetectFailure> {
    progress(DetectPhase::Loading);
    let pages = chapter_pages.pages.as_slice();
    let stored = TemplateStore::new(store_root.to_path_buf()).load(id)?;
    let template = Arc::new(stored.library.template()?);
    drop(stored.library);
    let detect = DetectTemplate::new(&template)?;
    let frame = detect.frame();
    let mut run = TemplateDetections {
        template_id: id.clone(),
        template_name: stored.summary.name,
        template_revision: stored.summary.revision,
        template,
        run_serial: 0,
        frame,
        cell_grid: detect.cell_grid().to_vec(),
        chapter: chapter.to_owned(),
        pages_total: pages.len(),
        copies: Vec::new(),
        skipped: Vec::new(),
        clean_notes: Vec::new(),
        elapsed: std::time::Duration::ZERO,
    };
    progress(DetectPhase::Scan { done: 0, total: pages.len() });
    // The next page, decoded one step ahead: the current page's context below its seam, then
    // the current page of the next step.
    let mut lookahead: Option<Result<(RgbImage, Option<CleanNote>), String>> = None;
    // The previous page's detections EXACTLY as `detect_page` returned them (before its own
    // seam deduplication: the engine's contract for `drop_seam_duplicates`) and its height,
    // while it is the page directly above the current one.
    let mut previous: Option<(Vec<Detection>, u32)> = None;
    for (index, spec) in pages.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let current = lookahead.take().unwrap_or_else(|| composite(chapter_pages, spec));
        let page = match current {
            Ok((page, note)) => {
                if let Some(note) = note {
                    run.clean_notes.push(DetectCleanNote { page_idx: spec.page_idx, note });
                }
                page
            }
            Err(error) => {
                skip(&mut run, spec, DetectSkipReason::Decode(error));
                previous = None;
                progress(DetectPhase::Scan { done: index + 1, total: pages.len() });
                continue;
            }
        };
        let next = pages.get(index + 1).map(|next| composite(chapter_pages, next));
        let context = next.as_ref().and_then(|next| next.as_ref().ok()).map(|(next, _)| next);
        match detect_page(&detect, &page, context, cancel) {
            Ok(found) => {
                let raw = found.detections;
                let mut kept = raw.clone();
                if let Some((above, above_height)) = previous.take() {
                    let dropped = drop_seam_duplicates(frame, &above, above_height, &mut kept);
                    if dropped > 0 {
                        runtime_log::log_info(format!("{LOG_TAG} page {}: {dropped} copy(ies) already found across the seam above", spec.page_idx));
                    }
                }
                let page_size = [page.width(), page.height()];
                for detection in kept {
                    // `copy_id` is the copy's index in the run; a run of more than `u32::MAX`
                    // copies cannot exist (every copy is a window of page pixels under the page
                    // limits), so running out of ids only stops recording, with a log line.
                    let Ok(copy_id) = u32::try_from(run.copies.len()) else {
                        runtime_log::log_error(format!("{LOG_TAG} page {}: copy ids exhausted, further copies not recorded", spec.page_idx));
                        break;
                    };
                    run.copies.push(DetectedCopy { copy_id, page_idx: spec.page_idx, page_size, detection });
                }
                previous = Some((raw, page.height()));
            }
            Err(DetectError::Cancelled) => return Ok(None),
            Err(DetectError::PageTooWideForBudget { width, .. }) => {
                skip(&mut run, spec, DetectSkipReason::PageTooWide { width });
                previous = None;
            }
            Err(DetectError::OutOfMemory { bytes }) => {
                skip(&mut run, spec, DetectSkipReason::OutOfMemory { bytes });
                previous = None;
            }
        }
        drop(page);
        lookahead = next;
        progress(DetectPhase::Scan { done: index + 1, total: pages.len() });
    }
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    Ok(Some(run))
}

/// Loads one page as the canvas shows it (`page_source::load_page`) and keeps only its composite
/// and clean note; the error is the source decoder's message.
fn composite(pages: &ChapterPages, spec: &PageSource) -> Result<(RgbImage, Option<CleanNote>), String> {
    load_page(pages, spec).map(super::page_source::SeenPage::into_composite)
}

/// Records a skipped page.
fn skip(run: &mut TemplateDetections, spec: &PageSource, reason: DetectSkipReason) {
    runtime_log::log_warn(format!("{LOG_TAG} detection: page {} skipped ({}): {reason:?}", spec.page_idx, spec.path.display()));
    run.skipped.push(DetectSkippedPage { page_idx: spec.page_idx, reason });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    use ms_watermark::{CopyWindow, Frame, Library, LibraryConstants, PageKey, PxRect, RefKind};

    use ms_models::clean_overlays_model::CleanOverlaysModel;

    use super::super::build_job::tests::chapter;
    use super::super::build_job::{JobEnd, JobInput, PageSpec, run_job};
    use super::super::page_source::tests::clean_paths_in;
    use super::super::store_jobs::tests::ScratchRoot;

    /// The synthetic chapter's template, built from its picks and stored under a scratch root.
    fn stored_template(tag: &str) -> (ScratchRoot, TemplateId) {
        let chapter = chapter(&format!("{tag}-build"));
        let JobEnd::Done(output) = run_job(JobInput::Build { chapter: "t/c".to_owned(), picks: chapter.picks.clone(), pages: chapter.pages.clone() }, &AtomicBool::new(false), &mut |_| {}) else {
            panic!("the synthetic chapter builds")
        };
        let root = ScratchRoot::new(&format!("{tag}-store"));
        let created = TemplateStore::new(root.0.clone()).create("mark", &output.library).expect("the template is stored");
        (root, created.id)
    }

    /// `pages` as page sources whose clean files (never written) sit next to each page.
    fn sources(pages: Vec<PageSpec>) -> Vec<PageSource> {
        pages
            .into_iter()
            .map(|PageSpec { page_idx, path }| {
                let dir = path.parent().map(std::path::Path::to_path_buf).unwrap_or_default();
                PageSource { page_idx, clean_paths: clean_paths_in(&dir, page_idx), path }
            })
            .collect()
    }

    /// A run over `pages` with no clean anywhere.
    fn input(store: &ScratchRoot, id: &TemplateId, pages: Vec<PageSpec>) -> DetectInput {
        input_with(store, id, ChapterPages::new(sources(pages), None))
    }

    fn input_with(store: &ScratchRoot, id: &TemplateId, pages: ChapterPages) -> DetectInput {
        DetectInput { chapter: "t/c".to_owned(), store_root: store.0.clone(), id: id.clone(), pages }
    }

    /// Frame of the sharp test mark.
    const SHARP: Frame = Frame { w: 60, h: 40 };
    /// Clear margin of the sharp mark inside its frame.
    const SHARP_MARGIN: u32 = 6;
    /// Size of the sharp chapter's pages.
    const PAGE: [u32; 2] = [690, 450];

    /// Opacity of the sharp mark at window pixel `(x, y)`: 3 px blocks switched on by a hash
    /// inside the margin — a text-like, non-periodic pattern, so a shifted window scores low (the
    /// smooth mark of the build fixture is too shift-tolerant for the detector's peak test).
    fn sharp_alpha(x: u32, y: u32) -> f64 {
        if x < SHARP_MARGIN || y < SHARP_MARGIN || x >= SHARP.w - SHARP_MARGIN || y >= SHARP.h - SHARP_MARGIN {
            return 0.0;
        }
        let hash = ((x / 3).wrapping_mul(73_856_093) ^ (y / 3).wrapping_mul(19_349_663) ^ 83_492_791) % 7;
        if hash < 3 { 0.35 } else { 0.0 }
    }

    /// Premultiplied colour of the sharp mark: light blocks with dark ones mixed in (a mark of one
    /// colour would make the template degenerate over a background of that colour).
    fn sharp_colour(x: u32, y: u32) -> f64 {
        let dark = ((x / 3) * 5 + (y / 3) * 3 + 1).is_multiple_of(4);
        sharp_alpha(x, y) * if dark { 30.0 } else { 220.0 }
    }

    /// Composites the sharp mark with its window origin at `origin` (the part off the page is
    /// dropped): `round(m + (1 − a)·page)`.
    fn paste_sharp(page: &mut RgbImage, origin: [i64; 2]) {
        for wy in 0..SHARP.h {
            for wx in 0..SHARP.w {
                let (Ok(px), Ok(py)) = (u32::try_from(origin[0] + i64::from(wx)), u32::try_from(origin[1] + i64::from(wy))) else { continue };
                if px >= page.width() || py >= page.height() {
                    continue;
                }
                let (alpha, mark) = (sharp_alpha(wx, wy), sharp_colour(wx, wy));
                let under = page.get_pixel(px, py).0;
                page.put_pixel(px, py, image::Rgb(under.map(|v| blend(mark, alpha, v))));
            }
        }
    }

    /// `round(mark + (1 − alpha)·under)`, a convex blend of 0..=255 values, as `u8`.
    fn blend(mark: f64, alpha: f64, under: u8) -> u8 {
        let value = (mark + (1.0 - alpha) * f64::from(under)).round();
        (0..=255u8).find(|&candidate| f64::from(candidate) >= value).unwrap_or(u8::MAX)
    }

    /// A white page with a black patch (`x 380..580, y 170..310`).
    fn sharp_page() -> RgbImage {
        RgbImage::from_fn(PAGE[0], PAGE[1], |x, y| if (380..580).contains(&x) && (170..310).contains(&y) { image::Rgb([0, 0, 0]) } else { image::Rgb([255, 255, 255]) })
    }

    /// The sharp mark's template, built the way the app builds one (copies over four flat
    /// backgrounds offered to a library), stored under a scratch root.
    fn stored_sharp_template(tag: &str) -> (ScratchRoot, TemplateId) {
        let mut library = Library::new(SHARP, LibraryConstants::default()).expect("the sharp frame is valid");
        for (page, bg) in (0u32..).zip([[255u8, 255, 255], [0, 0, 0], [128, 128, 128], [111, 64, 64]]) {
            let window = RgbImage::from_fn(SHARP.w, SHARP.h, |x, y| image::Rgb(bg.map(|v| blend(sharp_colour(x, y), sharp_alpha(x, y), v))));
            let copy = CopyWindow { key: PageKey { chapter: "c1".to_owned(), page }, x: 0, y: 0, kind: RefKind::Pick, window, bg: bg.map(f64::from) };
            library.offer(copy).expect("a copy of the sharp frame is accepted");
        }
        let root = ScratchRoot::new(&format!("{tag}-store"));
        let created = TemplateStore::new(root.0.clone()).create("mark", &library).expect("the template is stored");
        (root, created.id)
    }

    /// Copies on page 0 (two on white, one on the black patch).
    const PAGE0: [[i64; 2]; 3] = [[100, 60], [400, 60], [450, 220]];
    /// Copies on page 1 (one on white, one on the black patch).
    const PAGE1: [[i64; 2]; 2] = [[150, 100], [420, 230]];
    /// A copy crossing the seam between pages 0 and 1: its window starts 20 px above page 0's
    /// bottom and its lower half lies at the top of page 1.
    const SEAM_X: i64 = 200;

    /// The two pages of the sharp chapter, written under `root`.
    fn sharp_chapter(root: &ScratchRoot) -> Vec<PageSpec> {
        std::fs::create_dir_all(&root.0).expect("the scratch root is creatable");
        let seam_y = i64::from(PAGE[1]) - 20;
        let mut first = sharp_page();
        for origin in PAGE0 {
            paste_sharp(&mut first, origin);
        }
        paste_sharp(&mut first, [SEAM_X, seam_y]);
        let mut second = sharp_page();
        for origin in PAGE1 {
            paste_sharp(&mut second, origin);
        }
        paste_sharp(&mut second, [SEAM_X, seam_y - i64::from(PAGE[1])]);
        let paths = [root.0.join("001.png"), root.0.join("002.png")];
        first.save(&paths[0]).expect("page 1 is writable");
        second.save(&paths[1]).expect("page 2 is writable");
        paths.into_iter().enumerate().map(|(page_idx, path)| PageSpec { page_idx, path }).collect()
    }

    /// The window origins found on page `page_idx`.
    fn found_on(run: &TemplateDetections, page_idx: usize) -> BTreeSet<[i64; 2]> {
        run.copies.iter().filter(|copy| copy.page_idx == page_idx).map(|copy| [i64::from(copy.detection.x), i64::from(copy.detection.y)]).collect()
    }

    #[test]
    fn a_detection_finds_every_copy_once_at_its_position() {
        let (store, id) = stored_sharp_template("detect");
        let pages_root = ScratchRoot::new("detect-pages");
        let pages = sharp_chapter(&pages_root);
        let mut phases = Vec::new();
        let end = run_detect(input(&store, &id, pages), &AtomicBool::new(false), &mut |phase| phases.push(phase));
        let DetectEnd::Done(run) = end else { panic!("the stored template is detected") };
        assert_eq!(run.template_id, id);
        assert_eq!(run.template_name, "mark");
        assert_eq!(run.template_revision, 1);
        assert_eq!(run.frame, SHARP);
        assert!(run.skipped.is_empty(), "{:?}", run.skipped);
        // Page 0 holds its three copies and the seam copy (found from page 0 with page 1 as its
        // context); page 1 holds only its own two: the seam copy is not counted twice.
        let seam_y = i64::from(PAGE[1]) - 20;
        let expected0: BTreeSet<[i64; 2]> = PAGE0.into_iter().chain([[SEAM_X, seam_y]]).collect();
        assert_eq!(found_on(&run, 0), expected0);
        assert_eq!(found_on(&run, 1), PAGE1.into_iter().collect::<BTreeSet<_>>());
        assert_eq!(run.copies.len(), 6);
        assert_eq!(run.pages_with_copies(), 2);
        assert!(run.copies.iter().all(|copy| copy.page_size == PAGE));
        let seam = run.copies.iter().find(|copy| i64::from(copy.detection.y) == seam_y).expect("the seam copy is found");
        assert!(seam.detection.extends_below);
        assert_eq!(seam.placement(run.frame).on_page(), Some(PxRect { x: 200, y: 430, w: 60, h: 20 }), "its mark is clipped to page 0");
        assert_eq!(phases.last(), Some(&DetectPhase::Scan { done: 2, total: 2 }));
        assert!(run.clean_notes.is_empty());
        let ids: Vec<u32> = run.copies.iter().map(|copy| copy.copy_id).collect();
        assert_eq!(ids, (0..6).collect::<Vec<u32>>(), "copy ids are the run indexes");
    }

    /// A page-0 clean (straight RGBA, page size) that is transparent except for an opaque white
    /// rectangle over the window of the copy at `PAGE0[0]`.
    fn clean_over_first_copy() -> image::RgbaImage {
        let [x0, y0] = PAGE0[0].map(|v| u32::try_from(v).expect("a page coordinate"));
        image::RgbaImage::from_fn(PAGE[0], PAGE[1], |x, y| {
            let covered = (x0..x0 + SHARP.w).contains(&x) && (y0..y0 + SHARP.h).contains(&y);
            image::Rgba(if covered { [255, 255, 255, 255] } else { [0, 0, 0, 0] })
        })
    }

    /// The copies of the sharp chapter's page 0 other than `PAGE0[0]`, with the seam copy.
    fn page0_without_first() -> BTreeSet<[i64; 2]> {
        let seam_y = i64::from(PAGE[1]) - 20;
        PAGE0.into_iter().skip(1).chain([[SEAM_X, seam_y]]).collect()
    }

    /// A model of the sharp chapter's two pages holding `overlay` for page 0.
    fn model_with(pages: &[PageSource], overlay: image::RgbaImage) -> Arc<std::sync::Mutex<CleanOverlaysModel>> {
        let paths: Vec<PathBuf> = pages.iter().map(|page| page.path.clone()).collect();
        let mut model = CleanOverlaysModel::new_from_pages(&paths);
        model.replace_from_rgba(0, overlay);
        Arc::new(std::sync::Mutex::new(model))
    }

    #[test]
    fn a_copy_under_an_opaque_clean_in_the_model_is_not_found() {
        let (store, id) = stored_sharp_template("detect-clean-model");
        let pages_root = ScratchRoot::new("detect-clean-model-pages");
        let pages = sources(sharp_chapter(&pages_root));
        let model = model_with(&pages, clean_over_first_copy());
        let DetectEnd::Done(run) = run_detect(input_with(&store, &id, ChapterPages::new(pages, Some(model))), &AtomicBool::new(false), &mut |_| {}) else { panic!("the run completes") };
        assert_eq!(found_on(&run, 0), page0_without_first(), "the cleaned copy is gone, the others stay");
        assert_eq!(found_on(&run, 1), PAGE1.into_iter().collect::<BTreeSet<_>>());
        assert!(run.clean_notes.is_empty());
    }

    #[test]
    fn a_copy_under_an_opaque_staged_clean_file_is_not_found() {
        let (store, id) = stored_sharp_template("detect-clean-file");
        let pages_root = ScratchRoot::new("detect-clean-file-pages");
        let pages = sources(sharp_chapter(&pages_root));
        let staged = &pages[0].clean_paths.staged;
        std::fs::create_dir_all(staged.parent().expect("the staged path has a parent")).expect("the staged dir is creatable");
        clean_over_first_copy().save(staged).expect("the staged clean is writable");
        // An empty model (no overlay of page 0 in memory): the staged file is the clean.
        let empty = Arc::new(std::sync::Mutex::new(CleanOverlaysModel::new_from_pages(&pages.iter().map(|page| page.path.clone()).collect::<Vec<_>>())));
        let DetectEnd::Done(run) = run_detect(input_with(&store, &id, ChapterPages::new(pages, Some(empty))), &AtomicBool::new(false), &mut |_| {}) else { panic!("the run completes") };
        assert_eq!(found_on(&run, 0), page0_without_first());
        assert!(run.clean_notes.is_empty());
    }

    #[test]
    fn a_clean_of_another_size_is_ignored_and_noted() {
        let (store, id) = stored_sharp_template("detect-clean-size");
        let pages_root = ScratchRoot::new("detect-clean-size-pages");
        let pages = sources(sharp_chapter(&pages_root));
        let model = model_with(&pages, image::RgbaImage::from_pixel(PAGE[0] / 2, PAGE[1] / 2, image::Rgba([255, 255, 255, 255])));
        let DetectEnd::Done(run) = run_detect(input_with(&store, &id, ChapterPages::new(pages, Some(model))), &AtomicBool::new(false), &mut |_| {}) else { panic!("the run completes") };
        let seam_y = i64::from(PAGE[1]) - 20;
        let expected0: BTreeSet<[i64; 2]> = PAGE0.into_iter().chain([[SEAM_X, seam_y]]).collect();
        assert_eq!(found_on(&run, 0), expected0, "searched on the source");
        assert_eq!(run.clean_notes.len(), 1);
        assert_eq!(run.clean_notes[0].page_idx, 0);
        assert_eq!(run.clean_notes[0].note, CleanNote::SizeMismatch { clean: [PAGE[0] / 2, PAGE[1] / 2], page: PAGE });
    }

    #[test]
    fn an_unreadable_page_is_skipped_and_listed() {
        let (store, id) = stored_template("detect-skip");
        let chapter = chapter("detect-skip-pages");
        let mut pages = chapter.pages.clone();
        pages.insert(1, PageSpec { page_idx: 7, path: chapter.root.0.join("missing.png") });
        let DetectEnd::Done(run) = run_detect(input(&store, &id, pages), &AtomicBool::new(false), &mut |_| {}) else { panic!("the run survives a missing page") };
        assert_eq!(run.skipped.len(), 1);
        assert_eq!(run.skipped[0].page_idx, 7);
        assert!(matches!(run.skipped[0].reason, DetectSkipReason::Decode(_)));
    }

    #[test]
    fn a_missing_template_fails_the_run() {
        let store = ScratchRoot::new("detect-missing");
        let id = TemplateId::parse("0123456789abcdef0123456789abcdef").expect("a valid id");
        let end = run_detect(input(&store, &id, Vec::new()), &AtomicBool::new(false), &mut |_| {});
        assert!(matches!(end, DetectEnd::Failed(DetectFailure::Store(_))));
    }

    #[test]
    fn a_cancelled_run_produces_nothing() {
        let (store, id) = stored_template("detect-cancel");
        let chapter = chapter("detect-cancel-pages");
        let end = run_detect(input(&store, &id, chapter.pages.clone()), &AtomicBool::new(true), &mut |_| {});
        assert!(matches!(end, DetectEnd::Cancelled));
    }

    #[test]
    fn a_dead_worker_is_reported_lost() {
        let mut job = DetectJob::lost();
        assert!(matches!(job.poll().end, Some(Err(super::super::job_worker::JobLost))));
    }

    #[test]
    fn the_progress_fraction_follows_the_pages() {
        assert!(DetectPhase::Loading.fraction().abs() < f32::EPSILON);
        assert!((DetectPhase::Scan { done: 1, total: 4 }.fraction() - 0.25).abs() < 1e-6);
        assert!((DetectPhase::Scan { done: 0, total: 0 }.fraction() - 1.0).abs() < f32::EPSILON);
    }
}
