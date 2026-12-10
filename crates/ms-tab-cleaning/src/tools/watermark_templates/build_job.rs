/*
File: crates/ms-tab-cleaning/src/tools/watermark_templates/build_job.rs

Purpose:
The build and extension jobs of the «Водяные знаки» tool, on one `ms_thread` worker each:
- BUILD: cut each pick's context from its page, `build_initial`, then search the chapter;
- EXTEND: load a stored template, then search the chapter.
Both then `grow` the library, recompute the template and render its previews. Nothing is
written: the result goes back to the GUI, and only the user's «Сохранить» stores it.

Key structures:
- `JobInput` (+ `PickSpec`, `PageSpec`): the GUI-thread snapshot a job works from.
- `Phase`: progress events; `JobEnd`: done / cancelled / failed; `JobFailure`: typed failures.
- `JobOutput`, `BuildReport`, `SkippedPage`: what the result view shows and saves.
- `BuildJob`: the running worker (poll, cancel, join on drop).

Key functions:
- `run_job()`: the worker body (synchronous; the tests drive it directly too).

Notes:
- Memory: ONE decoded page at a time (a build decodes each pick page once, for all its picks).
  Pool windows found across pages are bounded by BYTES: at most `POOL_BYTES_BUDGET` of windows
  (and never more than `MAX_POOL`), keeping the flattest after every page (a stable sort by
  `flat_std` + truncate, the order `grow` uses, so the copies it would offer are exactly the
  ones kept); the number dropped is reported. The grown library goes back as an `Arc`, so the
  GUI never copies it.
- A page that cannot be decoded, has no `u32` page number or whose prefilter is ineffective is
  SKIPPED and reported; a pick page that cannot be read or changed size since the pick, and
  every engine error, ends the job (`JobFailure`). Cancel is checked between pages and inside
  `scan_page`.
- Logs (`[cleaning::watermark_templates]`): start, finish with counts, every skip and failure.
*/

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

use eframe::egui;
use ms_log::runtime_log;
use ms_page_ops::page_decode::open_page_image;
use ms_thread::JoinHandle;
use ms_watermark::constants::MAX_POOL;
use ms_watermark::Frame;
use ms_watermark::{
    BuildError, BuildWarning, FoundCopy, FoundVerdict, Library, LibraryConstants, LibraryError, OfferOutcome, PageKey, PickBackground, PickInput, PxRect, ScanError, SearchSetupError,
    SearchTemplate, StoreError, TemplateError, TemplateId, TemplateStore, build_initial, grow, pick_context_rect, render_previews, scan_page,
};

use super::marks::{MarkKind, PageMark};
use super::store_jobs::LOG_TAG;

/// Largest total size of the pool windows a job holds across pages, in bytes (512 MiB). A
/// window is `frame.w · frame.h · 3` bytes, so a large mark keeps fewer copies than
/// `MAX_POOL`; real chapters have about one copy per page, far below either bound.
pub(super) const POOL_BYTES_BUDGET: usize = 512 * 1024 * 1024;

/// One pick of a build, as the session holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PickSpec {
    /// Canvas page index (`Page::idx`).
    pub(super) page_idx: usize,
    /// The page file.
    pub(super) path: PathBuf,
    /// The pick rect, decoded page px.
    pub(super) rect: PxRect,
    /// The decoded page size at pick time; a different size at build time fails the build.
    pub(super) page_size: [u32; 2],
}

/// One page of the chapter to search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PageSpec {
    /// Canvas page index (`Page::idx`), also the stored page number.
    pub(super) page_idx: usize,
    pub(super) path: PathBuf,
}

/// What a job works from (snapshotted on the GUI thread).
#[derive(Debug, Clone)]
pub(super) enum JobInput {
    /// A new template from picks.
    Build { chapter: String, picks: Vec<PickSpec>, pages: Vec<PageSpec> },
    /// More copies for a stored template.
    Extend { chapter: String, store_root: PathBuf, id: TemplateId, pages: Vec<PageSpec> },
}

/// Progress of a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    /// The worker started.
    Starting,
    /// Pick pages read (`done` of `total`).
    Picks { done: usize, total: usize },
    /// The stored template is being loaded (extension).
    Loading,
    /// Chapter pages searched (`done` of `total`).
    Scan { done: usize, total: usize },
    /// Growth, template and previews.
    Finishing,
}

impl Phase {
    /// The progress bar's fraction in `0..=1`: picks take the first tenth, the search the
    /// next 85 %.
    pub(super) fn fraction(self) -> f32 {
        let part = |done: usize, total: usize| if total == 0 { 1.0 } else { ratio(done.min(total), total) };
        match self {
            Self::Starting | Self::Loading => 0.0,
            Self::Picks { done, total } => 0.1 * part(done, total),
            // Capped: `0.1 + 0.85` rounds above `0.95` in f32, and progress never goes back.
            Self::Scan { done, total } => (0.1 + 0.85 * part(done, total)).min(0.95),
            Self::Finishing => 0.95,
        }
    }
}

/// `done / total` as `f32` (both are page counts, far below `f32`'s exact integer range).
fn ratio(done: usize, total: usize) -> f32 {
    let to_f32 = |v: usize| u16::try_from(v).map_or(f32::from(u16::MAX), f32::from);
    to_f32(done) / to_f32(total).max(1.0)
}

/// Why a page was skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SkipReason {
    /// The page could not be decoded (the decoder's message).
    Decode(String),
    /// The page index does not fit the stored page number.
    PageNumber,
    /// Too many positions passed the prefilter.
    PrefilterIneffective { survivors: usize, limit: usize },
    /// The page is too wide for the search's band memory budget.
    PageTooWide { width: u32 },
    /// The search's band memory could not be allocated.
    OutOfMemory { bytes: usize },
}

/// A page the search skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SkippedPage {
    pub(super) page_idx: usize,
    pub(super) reason: SkipReason,
}

/// One background group of the result.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct GroupRow {
    pub(super) bg: [f64; 3],
    pub(super) n: u32,
    pub(super) side: PickBackground,
}

/// What a job did, for the result view.
#[derive(Debug, Clone, Default)]
pub(super) struct BuildReport {
    /// Found copies that opened a new group.
    pub(super) new_groups: usize,
    /// Found copies merged into a group.
    pub(super) merged: usize,
    /// Found copies refused because their group is full or the library holds its maximum of
    /// groups (`OfferOutcome::GroupLimit`).
    pub(super) full: usize,
    /// Found copies refused as already accepted.
    pub(super) duplicate: usize,
    /// Found copies whose surroundings are not flat.
    pub(super) not_flat: usize,
    /// Flat copies beyond `pool_cap`, never offered.
    pub(super) pool_dropped: usize,
    /// How many pool windows the job kept at most (`POOL_BYTES_BUDGET` / window size, at most
    /// `MAX_POOL`).
    pub(super) pool_cap: usize,
    pub(super) skipped: Vec<SkippedPage>,
    /// Build warnings (picks) and the library's composition warnings.
    pub(super) warnings: Vec<BuildWarning>,
    /// The groups of the grown library.
    pub(super) groups: Vec<GroupRow>,
}

impl BuildReport {
    /// Found copies the library accepted.
    pub(super) fn accepted(&self) -> usize {
        self.new_groups + self.merged
    }
}

/// The previews of the result, ready to upload.
pub(super) struct PreviewImages {
    pub(super) mark: egui::ColorImage,
    pub(super) alpha: egui::ColorImage,
}

/// A finished job's result.
pub(super) struct JobOutput {
    /// The grown library (not stored); shared with the result view and the save request.
    pub(super) library: Arc<Library>,
    /// The revision of the loaded template (extension only): the save's optimistic check.
    pub(super) loaded_revision: Option<u64>,
    pub(super) report: BuildReport,
    pub(super) previews: PreviewImages,
    /// Pick windows and every found copy, for the canvas.
    pub(super) marks: Vec<PageMark>,
}

/// Why a job failed.
#[derive(Debug, thiserror::Error)]
pub(super) enum JobFailure {
    /// A pick's page could not be decoded.
    #[error("pick page {page_idx} cannot be read: {error}")]
    PickPageDecode { page_idx: usize, error: String },
    /// A pick's page has another size than at pick time.
    #[error("pick page {page_idx} changed size since the pick")]
    PickPageChanged { page_idx: usize },
    /// A pick's page index does not fit the stored page number.
    #[error("pick page {page_idx} has no valid page number")]
    PageNumber { page_idx: usize },
    #[error(transparent)]
    Build(#[from] BuildError),
    #[error(transparent)]
    Template(#[from] TemplateError),
    #[error(transparent)]
    Search(#[from] SearchSetupError),
    #[error(transparent)]
    Library(#[from] LibraryError),
    /// Loading the template to extend failed.
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// How a job ended.
pub(super) enum JobEnd {
    Done(Box<JobOutput>),
    /// The cancel flag was set; nothing was produced.
    Cancelled,
    Failed(JobFailure),
}

/// One worker message.
enum JobEvent {
    Progress(Phase),
    End(JobEnd),
}

/// The worker ended without an answer (it panicked); the details are in the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct JobLost;

/// What one poll found.
pub(super) struct JobPoll {
    /// The latest progress, if any arrived.
    pub(super) phase: Option<Phase>,
    /// The job's end, if it arrived (or the worker died).
    pub(super) end: Option<Result<JobEnd, JobLost>>,
}

/// A running build or extension.
pub(super) struct BuildJob {
    rx: Receiver<JobEvent>,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl BuildJob {
    /// Starts `input` on a worker.
    ///
    /// # Errors
    /// The OS refused the thread.
    pub(super) fn start(input: JobInput) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let handle = ms_thread::Builder::new().name("cleaning-wm-build".to_owned()).spawn(move || {
            let end = run_job(input, &worker_cancel, &mut |phase| send(&tx, JobEvent::Progress(phase)));
            send(&tx, JobEvent::End(end));
        })?;
        Ok(Self { rx, cancel, handle: Some(handle) })
    }

    /// Test seam: a job whose worker died without answering.
    #[cfg(test)]
    pub(super) fn lost() -> Self {
        let (tx, rx) = mpsc::channel();
        drop(tx);
        Self { rx, cancel: Arc::new(AtomicBool::new(false)), handle: None }
    }

    /// Asks the worker to stop; it answers `JobEnd::Cancelled` at its next check.
    pub(super) fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Drains the worker's messages.
    pub(super) fn poll(&mut self) -> JobPoll {
        let mut phase = None;
        loop {
            match self.rx.try_recv() {
                Ok(JobEvent::Progress(next)) => phase = Some(next),
                Ok(JobEvent::End(end)) => {
                    self.join();
                    return JobPoll { phase, end: Some(Ok(end)) };
                }
                Err(TryRecvError::Empty) => return JobPoll { phase, end: None },
                Err(TryRecvError::Disconnected) => {
                    self.join();
                    runtime_log::log_error(format!("{LOG_TAG} template build worker ended without an answer"));
                    return JobPoll { phase, end: Some(Err(JobLost)) };
                }
            }
        }
    }

    /// Joins the worker (it has sent its last message or died); a panic is logged.
    fn join(&mut self) {
        if let Some(handle) = self.handle.take()
            && handle.join().is_err()
        {
            runtime_log::log_error(format!("{LOG_TAG} template build worker panicked"));
        }
    }
}

impl Drop for BuildJob {
    /// Cancels and joins a job still running: the worker checks the flag between pages and
    /// inside each page scan, so the wait is at most one page decode. Runs at studio teardown,
    /// on the teardown worker.
    fn drop(&mut self) {
        self.cancel();
        self.join();
    }
}

/// Sends one event; a closed channel means the tool was dropped (its `Drop` joins the worker
/// after cancelling it), so the event is only logged.
fn send(tx: &Sender<JobEvent>, event: JobEvent) {
    if tx.send(event).is_err() {
        runtime_log::log_info(format!("{LOG_TAG} template build message discarded: the tool is gone"));
    }
}

/// The worker body: runs `input` to its end, reporting progress through `progress`.
pub(super) fn run_job(input: JobInput, cancel: &AtomicBool, progress: &mut dyn FnMut(Phase)) -> JobEnd {
    progress(Phase::Starting);
    let (label, result) = match input {
        JobInput::Build { chapter, picks, pages } => {
            runtime_log::log_info(format!("{LOG_TAG} build started: chapter {chapter}, {} pick(s), {} page(s)", picks.len(), pages.len()));
            ("build", run_build(&chapter, &picks, &pages, cancel, progress))
        }
        JobInput::Extend { chapter, store_root, id, pages } => {
            runtime_log::log_info(format!("{LOG_TAG} extension of {id} started: chapter {chapter}, {} page(s) (root {})", pages.len(), store_root.display()));
            ("extension", run_extend(&chapter, &store_root, &id, &pages, cancel, progress))
        }
    };
    match result {
        Ok(Some(output)) => {
            let report = &output.report;
            runtime_log::log_info(format!(
                "{LOG_TAG} {label} finished: {} accepted ({} new group(s)), {} duplicate, {} full, {} not flat, {} pool dropped, {} page(s) skipped, {} group(s)",
                report.accepted(),
                report.new_groups,
                report.duplicate,
                report.full,
                report.not_flat,
                report.pool_dropped,
                report.skipped.len(),
                report.groups.len()
            ));
            JobEnd::Done(Box::new(output))
        }
        Ok(None) => {
            runtime_log::log_info(format!("{LOG_TAG} {label} cancelled"));
            JobEnd::Cancelled
        }
        Err(failure) => {
            runtime_log::log_warn(format!("{LOG_TAG} {label} failed: {failure}"));
            JobEnd::Failed(failure)
        }
    }
}

/// `Ok(None)` = cancelled.
type StepResult<T> = Result<Option<T>, JobFailure>;

/// The build: picks -> initial library -> search -> growth.
fn run_build(chapter: &str, picks: &[PickSpec], pages: &[PageSpec], cancel: &AtomicBool, progress: &mut dyn FnMut(Phase)) -> StepResult<JobOutput> {
    let rects: Vec<PxRect> = picks.iter().map(|pick| pick.rect).collect();
    let mut inputs: Vec<Option<PickInput>> = vec![None; picks.len()];
    let mut done = 0;
    // One decode per pick PAGE (in first-pick order), all of that page's picks cut from it,
    // then the page is dropped: still one decoded page at a time.
    for (first, pick) in picks.iter().enumerate() {
        if inputs[first].is_some() {
            continue;
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let page = open_page_image(&pick.path).map_err(|err| JobFailure::PickPageDecode { page_idx: pick.page_idx, error: err.to_string() })?.into_rgb8();
        let (page_w, page_h) = page.dimensions();
        for (index, same) in picks.iter().enumerate().skip(first).filter(|(_, other)| other.path == pick.path) {
            if [page_w, page_h] != same.page_size {
                return Err(JobFailure::PickPageChanged { page_idx: same.page_idx });
            }
            let page_no = u32::try_from(same.page_idx).map_err(|_| JobFailure::PageNumber { page_idx: same.page_idx })?;
            let context = pick_context_rect(&rects, index, page_w, page_h).map_err(|source| BuildError::Pick { pick: index, source })?;
            inputs[index] = Some(PickInput {
                key: PageKey { chapter: chapter.to_owned(), page: page_no },
                page_w,
                page_h,
                rect: same.rect,
                context: image::imageops::crop_imm(&page, context.x, context.y, context.w, context.h).to_image(),
                context_origin: [context.x, context.y],
            });
            done += 1;
            progress(Phase::Picks { done, total: picks.len() });
        }
    }
    // Every slot was filled: each pick's own path matches it in the loop above.
    let inputs: Vec<PickInput> = inputs.into_iter().flatten().collect();
    let initial = build_initial(&inputs, LibraryConstants::default())?;
    drop(inputs);
    let frame = initial.library.frame();
    let mut marks: Vec<PageMark> = picks
        .iter()
        .zip(&initial.pick_origins)
        .map(|(pick, &[x, y])| PageMark { page_idx: pick.page_idx, rect: PxRect { x, y, w: frame.w, h: frame.h }, page_size: pick.page_size, kind: MarkKind::Pick })
        .collect();
    let Some(mut output) = search_and_grow(chapter, initial.library, pages, cancel, progress)? else { return Ok(None) };
    // Pick warnings first, then the grown library's own (the initial library's composition
    // warning is superseded by the grown one).
    let pick_warnings = initial.warnings.into_iter().filter(|warning| !matches!(warning, BuildWarning::Library(_)));
    output.report.warnings = pick_warnings.chain(output.report.warnings).collect();
    marks.append(&mut output.marks);
    output.marks = marks;
    Ok(Some(output))
}

/// The extension: load -> search -> growth.
fn run_extend(chapter: &str, store_root: &std::path::Path, id: &TemplateId, pages: &[PageSpec], cancel: &AtomicBool, progress: &mut dyn FnMut(Phase)) -> StepResult<JobOutput> {
    progress(Phase::Loading);
    let stored = TemplateStore::new(store_root.to_path_buf()).load(id)?;
    let revision = stored.summary.revision;
    let Some(mut output) = search_and_grow(chapter, stored.library, pages, cancel, progress)? else { return Ok(None) };
    output.loaded_revision = Some(revision);
    Ok(Some(output))
}

/// Searches every page for the library's template, grows the library and renders the result.
fn search_and_grow(chapter: &str, mut library: Library, pages: &[PageSpec], cancel: &AtomicBool, progress: &mut dyn FnMut(Phase)) -> StepResult<JobOutput> {
    let template = library.template()?;
    let search = SearchTemplate::new(&template)?;
    drop(template);
    let mut report = BuildReport::default();
    let pool_cap = pool_capacity(library.frame());
    report.pool_cap = pool_cap;
    let mut pool: Vec<FoundCopy> = Vec::new();
    let mut not_flat: Vec<FoundCopy> = Vec::new();
    // Page number -> (canvas index, decoded size), for the marks.
    let mut page_sizes: HashMap<u32, (usize, [u32; 2])> = HashMap::new();
    progress(Phase::Scan { done: 0, total: pages.len() });
    for (done, spec) in pages.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let Ok(page_no) = u32::try_from(spec.page_idx) else {
            skip(&mut report, spec, SkipReason::PageNumber);
            continue;
        };
        let page = match open_page_image(&spec.path) {
            Ok(image) => image.into_rgb8(),
            Err(err) => {
                skip(&mut report, spec, SkipReason::Decode(err.to_string()));
                continue;
            }
        };
        page_sizes.insert(page_no, (spec.page_idx, [page.width(), page.height()]));
        match scan_page(&search, &PageKey { chapter: chapter.to_owned(), page: page_no }, &page, cancel) {
            Ok(scan) => {
                for copy in scan.found {
                    match copy.verdict {
                        FoundVerdict::Pool => pool.push(copy),
                        FoundVerdict::NotFlat => not_flat.push(copy),
                    }
                }
                report.pool_dropped += bound_pool(&mut pool, pool_cap);
            }
            Err(ScanError::Cancelled) => return Ok(None),
            Err(ScanError::PrefilterIneffective { survivors, limit }) => skip(&mut report, spec, SkipReason::PrefilterIneffective { survivors, limit }),
            Err(ScanError::PageTooWideForBudget { width, .. }) => skip(&mut report, spec, SkipReason::PageTooWide { width }),
            Err(ScanError::OutOfMemory { bytes }) => skip(&mut report, spec, SkipReason::OutOfMemory { bytes }),
        }
        drop(page);
        progress(Phase::Scan { done: done + 1, total: pages.len() });
    }
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    progress(Phase::Finishing);
    let frame = library.frame();
    let mark_of = |copy: &FoundCopy, kind: MarkKind| {
        page_sizes.get(&copy.key.page).map(|&(page_idx, page_size)| PageMark { page_idx, rect: PxRect { x: copy.x, y: copy.y, w: frame.w, h: frame.h }, page_size, kind })
    };
    let mut marks: Vec<PageMark> = not_flat.iter().filter_map(|copy| mark_of(copy, MarkKind::NotFlat)).collect();
    report.not_flat = not_flat.len();
    drop(not_flat);
    let growth = grow(&mut library, pool)?;
    for (copy, outcome) in &growth.offers {
        let kind = match outcome {
            OfferOutcome::NewGroup { .. } => {
                report.new_groups += 1;
                MarkKind::Accepted
            }
            OfferOutcome::Merged { .. } => {
                report.merged += 1;
                MarkKind::Accepted
            }
            // The engine's group cap refuses like a full group (no new group, nothing changed).
            OfferOutcome::Full { .. } | OfferOutcome::GroupLimit => {
                report.full += 1;
                MarkKind::Refused
            }
            OfferOutcome::Duplicate { .. } => {
                report.duplicate += 1;
                MarkKind::Refused
            }
        };
        marks.extend(mark_of(copy, kind));
    }
    let template = library.template()?;
    let previews = render_previews(&template);
    report.warnings = library.warnings().into_iter().map(BuildWarning::Library).collect();
    report.groups = library.groups().iter().map(|group| GroupRow { bg: group.bg(), n: group.n(), side: PickBackground::from_background(group.bg()) }).collect();
    let previews = PreviewImages { mark: to_color_image_rgb(&previews.mark_on_grey), alpha: to_color_image_gray(&previews.alpha) };
    Ok(Some(JobOutput { library: Arc::new(library), loaded_revision: None, report, previews, marks }))
}

/// Records a skipped page.
fn skip(report: &mut BuildReport, spec: &PageSpec, reason: SkipReason) {
    runtime_log::log_warn(format!("{LOG_TAG} page {} skipped ({}): {reason:?}", spec.page_idx, spec.path.display()));
    report.skipped.push(SkippedPage { page_idx: spec.page_idx, reason });
}

/// How many pool windows of a `frame` library fit `POOL_BYTES_BUDGET` (at least one, at most
/// `MAX_POOL`).
fn pool_capacity(frame: Frame) -> usize {
    let window_bytes = usize::try_from(frame.w)
        .ok()
        .zip(usize::try_from(frame.h).ok())
        .and_then(|(w, h)| w.checked_mul(h)?.checked_mul(3))
        .unwrap_or(usize::MAX)
        .max(1);
    (POOL_BYTES_BUDGET / window_bytes).clamp(1, MAX_POOL)
}

/// Keeps the `cap` flattest pool copies (stable: equal flatness keeps scan order, as in
/// `grow`); returns how many were dropped.
fn bound_pool(pool: &mut Vec<FoundCopy>, cap: usize) -> usize {
    if pool.len() <= cap {
        return 0;
    }
    pool.sort_by(|a, b| a.flat_std.total_cmp(&b.flat_std));
    let dropped = pool.len() - cap;
    pool.truncate(cap);
    dropped
}

/// An RGB preview as an egui image (previews are at most 256 px per side).
fn to_color_image_rgb(image: &image::RgbImage) -> egui::ColorImage {
    let size = [usize::try_from(image.width()).unwrap_or(0), usize::try_from(image.height()).unwrap_or(0)];
    // `size` matches the buffer whenever the sides fit `usize` (always: previews are at most
    // 256 px); a mismatch could only come from a 16-bit `usize`, where the zero size and the
    // buffer disagree and `from_rgb` would panic, so fall back to an empty image there.
    if size[0].saturating_mul(size[1]).saturating_mul(3) != image.as_raw().len() {
        return egui::ColorImage::filled([0, 0], egui::Color32::TRANSPARENT);
    }
    egui::ColorImage::from_rgb(size, image.as_raw())
}

/// A grey preview as an egui image (see `to_color_image_rgb`).
fn to_color_image_gray(image: &image::GrayImage) -> egui::ColorImage {
    let size = [usize::try_from(image.width()).unwrap_or(0), usize::try_from(image.height()).unwrap_or(0)];
    if size[0].saturating_mul(size[1]) != image.as_raw().len() {
        return egui::ColorImage::filled([0, 0], egui::Color32::TRANSPARENT);
    }
    egui::ColorImage::from_gray(size, image.as_raw())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    use super::super::store_jobs::tests::ScratchRoot;

    /// Frame of the synthetic mark.
    const FRAME_W: u32 = 60;
    const FRAME_H: u32 = 40;
    /// Clear margin of the mark inside its frame.
    const MARGIN: u32 = 6;
    const WHITE: [u8; 3] = [250, 250, 250];
    const BLACK: [u8; 3] = [6, 6, 6];

    /// Opacity of mark pixel `(x, y)`, channel `c`: 0 in the margin, a smooth 0.21-0.35 bump
    /// inside (the engine's own synthetic mark, re-rendered here).
    fn alpha(x: u32, y: u32, c: usize) -> f64 {
        if x < MARGIN || y < MARGIN || x >= FRAME_W - MARGIN || y >= FRAME_H - MARGIN {
            return 0.0;
        }
        let u = f64::from(x - MARGIN) / f64::from(FRAME_W - 2 * MARGIN - 1);
        let v = f64::from(y - MARGIN) / f64::from(FRAME_H - 2 * MARGIN - 1);
        let bump = (std::f64::consts::PI * u).sin() * (std::f64::consts::PI * v).sin();
        0.35 * (0.6 + 0.4 * bump) * [1.0, 0.97, 0.94][c]
    }

    /// Premultiplied colour: a dark 2 px outline, a light fill (a mark of mixed colour, which
    /// the dark re-alignment needs).
    fn mark(x: u32, y: u32, c: usize) -> f64 {
        let outline = x < MARGIN + 2 || y < MARGIN + 2 || x + MARGIN + 2 >= FRAME_W || y + MARGIN + 2 >= FRAME_H;
        let colour = if outline { [40.0, 40.0, 40.0] } else { [220.0, 216.0, 212.0] };
        alpha(x, y, c) * colour[c]
    }

    /// Composites the mark with its window at `origin`.
    fn paste(page: &mut image::RgbImage, origin: [u32; 2]) {
        for wy in 0..FRAME_H {
            for wx in 0..FRAME_W {
                let (px, py) = (origin[0] + wx, origin[1] + wy);
                let under = page.get_pixel(px, py).0;
                let out: [u8; 3] = std::array::from_fn(|c| {
                    let value = (mark(wx, wy, c) + (1.0 - alpha(wx, wy, c)) * f64::from(under[c])).round().clamp(0.0, 255.0);
                    // Exact: rounded and clamped to 0..=255 just above.
                    value as u8
                });
                page.put_pixel(px, py, image::Rgb(out));
            }
        }
    }

    /// A 690 × 800 white page with a black patch at (380, 260) 200 × 160 and the mark at each
    /// of `origins`.
    fn page(origins: &[[u32; 2]]) -> image::RgbImage {
        let mut page = image::RgbImage::from_pixel(690, 800, image::Rgb(WHITE));
        for y in 260..420 {
            for x in 380..580 {
                page.put_pixel(x, y, image::Rgb(BLACK));
            }
        }
        for &origin in origins {
            paste(&mut page, origin);
        }
        page
    }

    /// An 80 × 60 pick around the copy at `origin`, starting `(dx, dy)` before it.
    fn around(origin: [u32; 2], dx: u32, dy: u32) -> PxRect {
        PxRect { x: origin[0] - dx, y: origin[1] - dy, w: 80, h: 60 }
    }

    /// Two synthetic pages on disk: page 0 with three copies (two on white, one on black)
    /// picked by the user, page 1 with two more copies (one on white, one on black).
    pub(in crate::tools::watermark_templates) struct Chapter {
        pub(in crate::tools::watermark_templates) root: ScratchRoot,
        pub(in crate::tools::watermark_templates) picks: Vec<PickSpec>,
        pub(in crate::tools::watermark_templates) pages: Vec<PageSpec>,
    }

    pub(in crate::tools::watermark_templates) fn chapter(tag: &str) -> Chapter {
        let root = ScratchRoot::new(tag);
        std::fs::create_dir_all(&root.0).expect("the scratch root is creatable");
        let first = root.0.join("001.png");
        let second = root.0.join("002.png");
        page(&[[100, 60], [400, 60], [450, 320]]).save(&first).expect("page 1 is writable");
        page(&[[150, 600], [420, 300]]).save(&second).expect("page 2 is writable");
        let pick = |rect| PickSpec { page_idx: 0, path: first.clone(), rect, page_size: [690, 800] };
        let picks = vec![pick(around([100, 60], 10, 10)), pick(around([400, 60], 14, 7)), pick(around([450, 320], 8, 12))];
        let pages = vec![PageSpec { page_idx: 0, path: first }, PageSpec { page_idx: 1, path: second }];
        Chapter { root, picks, pages }
    }

    #[test]
    fn a_build_runs_end_to_end_with_progress() {
        let chapter = chapter("build");
        let mut job = BuildJob::start(JobInput::Build { chapter: "t/c".to_owned(), picks: chapter.picks.clone(), pages: chapter.pages.clone() }).expect("the worker starts");
        let deadline = Instant::now() + Duration::from_secs(120);
        let mut phases = Vec::new();
        let end = loop {
            assert!(Instant::now() < deadline, "the build did not finish in time");
            let poll = job.poll();
            phases.extend(poll.phase);
            if let Some(end) = poll.end {
                break end.expect("the worker answers");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let JobEnd::Done(output) = end else { panic!("the synthetic chapter builds") };
        assert!(!phases.is_empty(), "progress is reported");
        let report = &output.report;
        // Page 0's three copies are the picks (duplicates of their refs); page 1 adds two.
        assert_eq!(report.duplicate, 3, "{report:?}");
        assert_eq!(report.accepted(), 2, "{report:?}");
        assert!(report.skipped.is_empty());
        assert_eq!(output.library.refs().len(), 5);
        assert_eq!(output.loaded_revision, None);
        assert_eq!(output.marks.iter().filter(|mark| mark.kind == MarkKind::Pick).count(), 3);
        assert_eq!(output.marks.iter().filter(|mark| mark.kind == MarkKind::Accepted && mark.page_idx == 1).count(), 2);
        assert!(output.previews.mark.size[0] > 0 && output.previews.alpha.size[0] > 0);
    }

    #[test]
    fn a_cancelled_build_produces_nothing() {
        let chapter = chapter("cancel");
        let cancel = AtomicBool::new(true);
        let mut phases = Vec::new();
        let end = run_job(JobInput::Build { chapter: "t/c".to_owned(), picks: chapter.picks.clone(), pages: chapter.pages.clone() }, &cancel, &mut |phase| phases.push(phase));
        assert!(matches!(end, JobEnd::Cancelled));
        assert_eq!(phases, [Phase::Starting]);
    }

    #[test]
    fn a_cancel_between_pages_stops_the_search() {
        let chapter = chapter("cancel-mid");
        let cancel = AtomicBool::new(false);
        let mut phases = Vec::new();
        let end = run_job(JobInput::Build { chapter: "t/c".to_owned(), picks: chapter.picks.clone(), pages: chapter.pages.clone() }, &cancel, &mut |phase| {
            if phase == (Phase::Scan { done: 1, total: 2 }) {
                cancel.store(true, Ordering::Relaxed);
            }
            phases.push(phase);
        });
        assert!(matches!(end, JobEnd::Cancelled));
        assert_eq!(phases.last(), Some(&Phase::Scan { done: 1, total: 2 }), "the second page is never searched: {phases:?}");
    }

    #[test]
    fn dropping_a_running_job_cancels_and_joins_it() {
        let chapter = chapter("drop");
        let started = Instant::now();
        let job = BuildJob::start(JobInput::Build { chapter: "t/c".to_owned(), picks: chapter.picks.clone(), pages: chapter.pages.clone() }).expect("the worker starts");
        drop(job);
        // The drop returned: the worker was cancelled and joined (no detached thread, no panic).
        assert!(started.elapsed() < Duration::from_secs(120));
    }

    #[test]
    fn a_dead_worker_is_reported_lost() {
        let mut job = BuildJob::lost();
        assert!(matches!(job.poll().end, Some(Err(JobLost))));
    }

    #[test]
    fn the_pool_is_capped_by_bytes() {
        assert_eq!(pool_capacity(Frame { w: 177, h: 147 }), MAX_POOL, "a typical mark keeps the count cap");
        assert_eq!(pool_capacity(Frame { w: 1100, h: 1100 }), POOL_BYTES_BUDGET / (1100 * 1100 * 3));
        assert_eq!(pool_capacity(Frame { w: 0, h: 0 }), MAX_POOL.min(POOL_BYTES_BUDGET), "a degenerate frame never divides by zero");
    }

    #[test]
    fn an_unreadable_page_is_skipped_and_reported() {
        let chapter = chapter("skip");
        let mut pages = chapter.pages.clone();
        pages.push(PageSpec { page_idx: 2, path: chapter.root.0.join("missing.png") });
        let end = run_job(JobInput::Build { chapter: "t/c".to_owned(), picks: chapter.picks.clone(), pages }, &AtomicBool::new(false), &mut |_| {});
        let JobEnd::Done(output) = end else { panic!("the build succeeds without the missing page") };
        assert_eq!(output.report.skipped.len(), 1);
        assert_eq!(output.report.skipped[0].page_idx, 2);
        assert!(matches!(output.report.skipped[0].reason, SkipReason::Decode(_)));
    }

    #[test]
    fn a_pick_page_of_another_size_fails_the_build() {
        let chapter = chapter("changed");
        let mut picks = chapter.picks.clone();
        picks[1].page_size = [100, 100];
        let end = run_job(JobInput::Build { chapter: "t/c".to_owned(), picks, pages: chapter.pages.clone() }, &AtomicBool::new(false), &mut |_| {});
        assert!(matches!(end, JobEnd::Failed(JobFailure::PickPageChanged { page_idx: 0 })));
    }

    #[test]
    fn the_progress_fraction_is_monotonic() {
        let fractions = [Phase::Starting, Phase::Picks { done: 1, total: 3 }, Phase::Picks { done: 3, total: 3 }, Phase::Scan { done: 0, total: 2 }, Phase::Scan { done: 2, total: 2 }, Phase::Finishing].map(Phase::fraction);
        assert!(fractions.windows(2).all(|pair| pair[0] <= pair[1]), "{fractions:?}");
        assert!((Phase::Scan { done: 0, total: 0 }.fraction() - 0.95).abs() < 1e-6);
    }
}
