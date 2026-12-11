/*
File: crates/ms-tab-cleaning/src/tools/watermark_templates/removal/job.rs

Purpose:
The «Удалить знаки» job of the «Водяные знаки» tool: on one worker (`job_worker`), go through the
pages holding the requested copies in order, load each page as the canvas shows it
(`page_source`), cut every copy's AREA (window ± `REMOVAL_MARGIN`, clipped to the page; a seam
copy also takes the next page's rows), composite the area's WORKING PAGE `P` (clean over source),
classify it and remove it from `P` with the engine (`ms_watermark::{classify, remove_copy}`), and
hand the finished removal layers back to the GUI.
Nothing is written anywhere.

Key structures:
- `CopyRequest`: one copy to remove (snapshotted from `WatermarkDetections` on the GUI thread).
- `RemovalInput`: the chapter's pages and the copies.
- `RemovalPhase`: progress; `RemovalEnd`: done / cancelled; `RemovalOutput`: layers + failures.
- `RemovalJob`: the running worker (poll, cancel, join on drop).
- `RedoJob`: one per-copy parameter redo («Пересчитать») on its own worker.

Key functions:
- `run_removal()`: the worker body (synchronous; the tests drive it directly).
- `redo_copy()`: the redo body (the copy's stored area, edited parameters).

Notes:
- Memory: at most TWO decoded pages (the page of the copies and the next one for seam copies,
  which becomes the next step's page), plus the area buffers of the finished layers, bounded by
  `REMOVAL_BYTES_BUDGET` (`AREA_BYTES_PER_PX` per area pixel); a copy past the budget fails.
- A per-copy problem (page changed size, seam page unreadable or of another width, budget, engine
  refusal) fails that copy only, with a reason and a log line; the run continues. A page that
  cannot be decoded fails its copies.
- Cancel is checked before each page and every 16 copies.
- Logs (`[cleaning::watermark_templates]`): start, finish (counts per class, failed, time), each
  failure.
*/

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use image::{RgbImage, RgbaImage};
use ms_log::runtime_log;
use ms_watermark::constants::REMOVAL_MARGIN;
use ms_watermark::{PxRect, RemovalArea, RemovalError, RemovalParams, RemovalPatch, Template, classify, remove_copy};

use super::super::job_worker::{JobLost, JobPoll, JobWorker};
use super::super::page_source::{ChapterPages, SeenPage, load_page};
use super::super::store_jobs::LOG_TAG;
use crate::watermark_detections::CleanNote;
use crate::watermark_removals::{AreaPart, CopyInputs, CopyKey, CutState, FailedCopy, RemovalFailure, RemovalLayer};

/// Bytes one area pixel costs while its layer lives: working page (3) + the clean it was made
/// from (4) + restored (3) + written (1) + keep (1). The source is dropped after classification.
pub(super) const AREA_BYTES_PER_PX: u64 = 12;

/// Most area bytes one run keeps (1 GiB): copies past it fail with `RemovalFailure::MemoryBudget`.
pub(super) const REMOVAL_BYTES_BUDGET: u64 = 1 << 30;

/// Copies processed between two cancel checks inside a page.
const CANCEL_EVERY: usize = 16;

/// One copy to remove.
pub(super) struct CopyRequest {
    pub(super) key: CopyKey,
    /// The exact template the copy was found with.
    pub(super) template: Arc<Template>,
    /// Canvas page index of the copy's page.
    pub(super) page_idx: usize,
    /// `[width, height]` of the decoded page the copy was found on.
    pub(super) page_size: [u32; 2],
    /// The detected window, page px (it may reach past the page bottom into the next page).
    pub(super) window: PxRect,
}

/// What a run works from (snapshotted on the GUI thread).
pub(super) struct RemovalInput {
    pub(super) pages: ChapterPages,
    pub(super) copies: Vec<CopyRequest>,
    /// Most area bytes the run keeps (`REMOVAL_BYTES_BUDGET`; tests pass a small one).
    pub(super) budget: u64,
}

/// Progress of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RemovalPhase {
    Starting,
    /// `done` of `total` pages with copies processed.
    Pages { done: usize, total: usize },
}

impl RemovalPhase {
    /// The progress bar fraction.
    pub(super) fn fraction(self) -> f32 {
        match self {
            Self::Starting => 0.0,
            Self::Pages { done, total } => super::super::build_job::ratio(done, total),
        }
    }
}

/// A finished run.
#[derive(Debug)]
pub(super) struct RemovalOutput {
    /// The removal layers, in request order.
    pub(super) layers: Vec<RemovalLayer>,
    pub(super) failed: Vec<FailedCopy>,
}

/// How a run ended.
#[derive(Debug)]
pub(super) enum RemovalEnd {
    Done(Box<RemovalOutput>),
    Cancelled,
}

/// A running removal.
pub(super) struct RemovalJob {
    worker: JobWorker<RemovalPhase, RemovalEnd>,
}

impl RemovalJob {
    /// Starts `input` on a worker.
    ///
    /// # Errors
    /// The OS refused the thread.
    pub(super) fn start(input: RemovalInput) -> std::io::Result<Self> {
        let worker = JobWorker::start("watermark removal", "ms-wm-remove", move |cancel, progress| run_removal(input, cancel, progress))?;
        Ok(Self { worker })
    }

    /// Test seam: a job whose worker died without answering.
    #[cfg(test)]
    pub(super) fn lost() -> Self {
        Self { worker: JobWorker::lost("watermark removal") }
    }

    /// Asks the worker to stop.
    pub(super) fn cancel(&self) {
        self.worker.cancel();
    }

    /// The latest progress and the end, if they arrived.
    pub(super) fn poll(&mut self) -> JobPoll<RemovalPhase, RemovalEnd> {
        self.worker.poll()
    }
}

/// The worker body: every requested copy, page by page (see the file header).
pub(super) fn run_removal(input: RemovalInput, cancel: &AtomicBool, progress: &mut dyn FnMut(RemovalPhase)) -> RemovalEnd {
    let started = Instant::now();
    let RemovalInput { pages, mut copies, budget } = input;
    // Page order (stable: the detection's order within a page is kept, so is the store order).
    copies.sort_by_key(|copy| copy.page_idx);
    let total = count_pages(&copies);
    runtime_log::log_info(format!("{LOG_TAG} removal started: {} copies on {total} pages", copies.len()));
    progress(RemovalPhase::Starting);
    let mut cache = PageCache::default();
    let mut layers = Vec::new();
    let mut failed = Vec::new();
    let mut budget_used = 0u64;
    let mut done = 0;
    let mut index = 0;
    while index < copies.len() {
        if cancel.load(Ordering::Relaxed) {
            runtime_log::log_info(format!("{LOG_TAG} removal cancelled after {done} of {total} pages"));
            return RemovalEnd::Cancelled;
        }
        progress(RemovalPhase::Pages { done, total });
        let page_idx = copies[index].page_idx;
        let end = copies[index..].iter().position(|copy| copy.page_idx != page_idx).map_or(copies.len(), |n| index + n);
        cache.retain_from(page_idx);
        for (n, copy) in copies[index..end].iter().enumerate() {
            if n > 0 && n % CANCEL_EVERY == 0 && cancel.load(Ordering::Relaxed) {
                runtime_log::log_info(format!("{LOG_TAG} removal cancelled on page {page_idx}"));
                return RemovalEnd::Cancelled;
            }
            match remove_one(copy, &pages, &mut cache, &mut budget_used, budget) {
                Ok(layer) => layers.push(layer),
                Err(reason) => {
                    runtime_log::log_warn(format!("{LOG_TAG} copy {} of template {} (run {}) on page {page_idx} not removed: {reason}", copy.key.copy_id, copy.key.template_id.as_str(), copy.key.run_serial));
                    failed.push(FailedCopy { page_idx, reason });
                }
            }
        }
        done += 1;
        index = end;
    }
    progress(RemovalPhase::Pages { done, total });
    let elapsed = started.elapsed();
    let mut counts = [0usize; 3];
    for layer in &layers {
        counts[layer.class().index()] += 1;
    }
    runtime_log::log_info(format!(
        "{LOG_TAG} removal finished: {} layers (uniform {}, textured {}, textured cut {}), {} failed, {} MiB of areas, {:.1} s",
        layers.len(),
        counts[0],
        counts[1],
        counts[2],
        failed.len(),
        budget_used / (1024 * 1024),
        elapsed.as_secs_f64(),
    ));
    RemovalEnd::Done(Box::new(RemovalOutput { layers, failed }))
}

/// How many distinct pages hold copies (`copies` sorted by page).
fn count_pages(copies: &[CopyRequest]) -> usize {
    copies.windows(2).filter(|pair| pair[0].page_idx != pair[1].page_idx).count() + usize::from(!copies.is_empty())
}

/// One loaded page and whether its clean holds real pixels (see `clean_holds_pixels`).
struct LoadedPage {
    page: SeenPage,
    clean_pixels: bool,
}

/// Whether a page's clean holds pixels a later write must preserve: the clean used has a pixel
/// with alpha > 0, or a clean of another size exists (it cannot be used, but it is the user's
/// data). A fully transparent clean (the model keeps it virtual-absent) and an undecodable file
/// hold nothing to lose, so «Применить в клин» does not refuse their pages.
fn clean_holds_pixels(page: &SeenPage) -> bool {
    page.clean().is_some_and(|clean| clean.pixels().any(|pixel| pixel[3] > 0)) || matches!(page.note(), Some(CleanNote::SizeMismatch { .. }))
}

/// The loaded pages (at most two: the current page and the next one).
#[derive(Default)]
struct PageCache {
    pages: Vec<(usize, Result<LoadedPage, String>)>,
}

impl PageCache {
    /// Drops every page before `page_idx`.
    fn retain_from(&mut self, page_idx: usize) {
        self.pages.retain(|(idx, _)| *idx >= page_idx);
    }

    /// Page `page_idx`, loaded on first use; `None` when the chapter has no such page.
    fn get(&mut self, pages: &ChapterPages, page_idx: usize) -> Option<&Result<LoadedPage, String>> {
        if !self.pages.iter().any(|(idx, _)| *idx == page_idx) {
            let spec = pages.pages.iter().find(|spec| spec.page_idx == page_idx)?;
            let loaded = load_page(pages, spec).map(|page| LoadedPage { clean_pixels: clean_holds_pixels(&page), page });
            self.pages.push((page_idx, loaded));
        }
        self.pages.iter().find(|(idx, _)| *idx == page_idx).map(|(_, page)| page)
    }
}

/// `[x, y]` -> row-major area index.
fn widen(value: u32) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

/// The rows of a seam copy's area that lie on the next page.
struct NextRows {
    page_idx: usize,
    /// `[width, height]` of the decoded next page.
    page_size: [u32; 2],
    source: RgbImage,
    clean: Option<RgbaImage>,
    /// The next page's clean holds real pixels (`clean_holds_pixels`).
    clean_pixels: bool,
}

/// Removes one copy: cuts its area from its page (and the next page for a seam copy), classifies
/// and removes it.
fn remove_one(copy: &CopyRequest, pages: &ChapterPages, cache: &mut PageCache, budget_used: &mut u64, budget: u64) -> Result<RemovalLayer, RemovalFailure> {
    let own = match cache.get(pages, copy.page_idx) {
        Some(Ok(loaded)) => loaded,
        Some(Err(error)) => return Err(RemovalFailure::PageUnreadable(error.clone())),
        None => return Err(RemovalFailure::PageUnreadable(format!("page {} is not in the chapter", copy.page_idx))),
    };
    let own_clean_pixels = own.clean_pixels;
    let own = &own.page;
    let [page_w, page_h] = [own.source().width(), own.source().height()];
    if [page_w, page_h] != copy.page_size {
        return Err(RemovalFailure::PageChanged { recorded: copy.page_size, decoded: [page_w, page_h] });
    }
    let window = copy.window;
    let x0 = window.x.saturating_sub(REMOVAL_MARGIN);
    let x1 = window.x.saturating_add(window.w).saturating_add(REMOVAL_MARGIN).min(page_w);
    let y0 = window.y.saturating_sub(REMOVAL_MARGIN).min(page_h);
    let y_end = window.y.saturating_add(window.h).saturating_add(REMOVAL_MARGIN);
    let own_rows = y_end.min(page_h).saturating_sub(y0);
    // The next page's rows are needed as soon as anything the removal may write (window +
    // REMOVAL_MARGIN: offset and fill dilation) reaches past the page bottom. Whether the MARK is
    // cut by an edge or the seam is the engine's rule (`classify` with `own_rows`).
    let reaches_below = y_end > page_h;
    if x1 <= x0 || own_rows == 0 || window.x >= page_w || window.y >= page_h {
        // Detection never records such a window; refused rather than cut to nothing.
        return Err(RemovalFailure::PageChanged { recorded: copy.page_size, decoded: [page_w, page_h] });
    }
    let area_w = x1 - x0;
    // The page under the copy when its written extent reaches past the page bottom. The last page
    // of the chapter has none: the area is clipped there.
    let own_source = crop_rgb(own.source(), x0, y0, area_w, own_rows);
    let own_clean = own.clean().map(|clean| crop_rgba(clean, x0, y0, area_w, own_rows));
    let mut next: Option<NextRows> = None;
    if reaches_below {
        let next_idx = copy.page_idx + 1;
        match cache.get(pages, next_idx) {
            None => {}
            Some(Err(error)) => return Err(RemovalFailure::NextPageUnreadable { page_idx: next_idx, error: error.clone() }),
            Some(Ok(loaded)) => {
                let page = &loaded.page;
                let [w, h] = [page.source().width(), page.source().height()];
                if w != page_w {
                    return Err(RemovalFailure::NextPageWidth { page_idx: next_idx, width: w, expected: page_w });
                }
                let rows = (y_end - page_h).min(h);
                if rows > 0 {
                    next = Some(NextRows { page_idx: next_idx, page_size: [w, h], source: crop_rgb(page.source(), x0, 0, area_w, rows), clean: page.clean().map(|clean| crop_rgba(clean, x0, 0, area_w, rows)), clean_pixels: loaded.clean_pixels });
                }
            }
        }
    }
    let next_rows = next.as_ref().map_or(0, |next| next.source.height());
    let area_h = own_rows + next_rows;
    let bytes = u64::from(area_w) * u64::from(area_h) * AREA_BYTES_PER_PX;
    if budget_used.saturating_add(bytes) > budget {
        return Err(RemovalFailure::MemoryBudget);
    }
    let source = stack_rgb(own_source, next.as_ref().map(|next| &next.source));
    let clean = stack_clean(own_clean, next.as_ref().map(|next| next.clean.as_ref()), [area_w, own_rows, next_rows]);
    let area_window = [window.x - x0, window.y - y0];
    let page = working_page(&source, clean.as_ref());
    let area = RemovalArea { page: &page, window: area_window };
    // The source under the clean only judges the cut (does the clean visibly change the mark?).
    let classification = classify(&copy.template, &area, clean.as_ref().map(|_| &source), own_rows).map_err(RemovalFailure::Engine)?;
    let params = RemovalParams::default_for(classification.class);
    let patch = remove_copy(&copy.template, &area, params).map_err(RemovalFailure::Engine)?;
    *budget_used += bytes;
    let mut parts = vec![AreaPart { page_idx: copy.page_idx, page_size: copy.page_size, rect: PxRect { x: x0, y: y0, w: area_w, h: own_rows }, area_row0: 0, clean_pixels: own_clean_pixels }];
    if let Some(NextRows { page_idx, page_size, clean_pixels, .. }) = next {
        parts.push(AreaPart { page_idx, page_size, rect: PxRect { x: x0, y: 0, w: area_w, h: next_rows }, area_row0: own_rows, clean_pixels });
    }
    let keep = vec![u8::MAX; widen(area_w) * widen(area_h)];
    Ok(RemovalLayer {
        key: copy.key.clone(),
        page_idx: copy.page_idx,
        page_size: copy.page_size,
        window,
        surroundings: classification.class,
        cut: CutState::of(&classification),
        params,
        inputs: Arc::new(CopyInputs { template: Arc::clone(&copy.template), page, clean, window: area_window }),
        area_size: [area_w, area_h],
        parts,
        patch: Arc::new(patch),
        keep: Arc::new(keep),
        revision: 0,
    })
}

/// One parameter redo of a removed copy («Пересчитать»): `remove_copy` on the copy's stored
/// inputs with edited parameters, on its own worker. Answers `Ok(patch)` or the engine's refusal.
pub(super) struct RedoJob {
    worker: JobWorker<(), Result<RemovalPatch, RemovalError>>,
}

impl RedoJob {
    /// Starts the redo of `inputs` with `params` on a worker.
    ///
    /// # Errors
    /// The OS refused the thread.
    pub(super) fn start(inputs: Arc<CopyInputs>, params: RemovalParams) -> std::io::Result<Self> {
        let worker = JobWorker::start("watermark removal redo", "ms-wm-redo", move |_cancel, _progress| redo_copy(&inputs, params))?;
        Ok(Self { worker })
    }

    /// Test seam: a redo whose worker died without answering.
    #[cfg(test)]
    pub(super) fn lost() -> Self {
        Self { worker: JobWorker::lost("watermark removal redo") }
    }

    /// The answer, if it arrived (or the worker died).
    pub(super) fn poll(&mut self) -> Option<Result<Result<RemovalPatch, RemovalError>, JobLost>> {
        self.worker.poll().end
    }
}

/// The redo body: the copy's working page as it was cut at removal time (the same `P` the run
/// removed from), `params`.
///
/// # Errors
/// The engine's `RemovalError` (bad parameters, no background for a fill, …).
pub(super) fn redo_copy(inputs: &CopyInputs, params: RemovalParams) -> Result<RemovalPatch, RemovalError> {
    let area = RemovalArea { page: &inputs.page, window: inputs.window };
    remove_copy(&inputs.template, &area, params)
}

/// The working page `P` of an area: `clean` over `source`, per pixel
/// `ms_raster::straight_over_pixel` — exactly what `ms_raster::straight_rgba_over_rgb` (detection's
/// composite, `page_source`) computes, written infallibly since both buffers have the area's size
/// by construction (`stack_clean`). Without a clean, the source itself.
fn working_page(source: &RgbImage, clean: Option<&RgbaImage>) -> RgbImage {
    let Some(clean) = clean else { return source.clone() };
    let mut page = source.clone();
    for (pixel, cover) in page.pixels_mut().zip(clean.pixels()) {
        let [r, g, b, _] = ms_raster::straight_over_pixel([pixel[0], pixel[1], pixel[2], u8::MAX], cover.0);
        *pixel = image::Rgb([r, g, b]);
    }
    page
}

/// The `w × h` RGB crop of `image` at `(x, y)` (inside the image by the caller's clipping).
fn crop_rgb(image: &RgbImage, x: u32, y: u32, w: u32, h: u32) -> RgbImage {
    image::imageops::crop_imm(image, x, y, w, h).to_image()
}

/// The `w × h` RGBA crop of `image` at `(x, y)`.
fn crop_rgba(image: &RgbaImage, x: u32, y: u32, w: u32, h: u32) -> RgbaImage {
    image::imageops::crop_imm(image, x, y, w, h).to_image()
}

/// `top` with `bottom` stacked under it (same width by the caller's check).
fn stack_rgb(top: RgbImage, bottom: Option<&RgbImage>) -> RgbImage {
    let Some(bottom) = bottom else { return top };
    let mut raw = top.into_raw();
    raw.extend_from_slice(bottom.as_raw());
    let height = u32::try_from(raw.len() / (widen(bottom.width()) * 3).max(1)).unwrap_or(0);
    RgbImage::from_raw(bottom.width(), height, raw).unwrap_or_else(|| RgbImage::new(bottom.width(), 0))
}

/// The area clean: the own rows' clean over the next page's (transparent where a page has none);
/// `None` when neither page has one. `size` = `[width, own rows, next rows]`.
fn stack_clean(top: Option<RgbaImage>, bottom: Option<Option<&RgbaImage>>, size: [u32; 3]) -> Option<RgbaImage> {
    let bottom = bottom.flatten();
    if top.is_none() && bottom.is_none() {
        return None;
    }
    let [w, own_rows, next_rows] = size;
    let mut area = RgbaImage::new(w, own_rows + next_rows);
    if let Some(top) = top {
        image::imageops::replace(&mut area, &top, 0, 0);
    }
    if let Some(bottom) = bottom {
        image::imageops::replace(&mut area, bottom, 0, i64::from(own_rows));
    }
    Some(area)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    use ms_watermark::{Frame, TemplateId};

    use crate::watermark_removals::RemovalClass;

    use super::super::super::page_source::PageSource;
    use super::super::super::page_source::tests::clean_paths_in;
    use super::super::super::store_jobs::tests::ScratchRoot;

    /// Template frame of the tests.
    pub(in crate::tools::watermark_templates) const FRAME: Frame = Frame { w: 20, h: 12 };

    /// A 20 × 12 template: a 12 × 6 core (x 4..16, y 3..9) of opacity 0.3 and colour 200.
    pub(in crate::tools::watermark_templates) fn template() -> Template {
        template_with_rows(3..9)
    }

    /// A 20 × 12 template whose core (x 4..16) covers the window rows `rows`.
    fn template_with_rows(rows: std::ops::Range<u32>) -> Template {
        let mut m = Vec::new();
        let mut a = Vec::new();
        for y in 0..FRAME.h {
            for x in 0..FRAME.w {
                let alpha = if (4..16).contains(&x) && rows.contains(&y) { 0.3 } else { 0.0 };
                for _ in 0..3 {
                    a.push(alpha);
                    m.push(alpha * 200.0);
                }
            }
        }
        Template::from_parts(FRAME, m, a).expect("a valid synthetic template")
    }

    /// Pastes the template at `origin` (the part past the page is dropped).
    fn paste(page: &mut RgbImage, template: &Template, origin: [u32; 2]) {
        let (m, a) = (template.m(), template.a());
        for ty in 0..FRAME.h {
            for tx in 0..FRAME.w {
                let (x, y) = (origin[0] + tx, origin[1] + ty);
                if x >= page.width() || y >= page.height() {
                    continue;
                }
                let t = widen(ty * FRAME.w + tx) * 3;
                let under = page.get_pixel(x, y).0;
                page.put_pixel(x, y, image::Rgb(std::array::from_fn(|c| to_u8(m[t + c] + (1.0 - a[t + c]) * f32::from(under[c])))));
            }
        }
    }

    /// A chapter under `root`: one PNG per entry of `pages` (`[w, h]`, textured or flat), with
    /// the template pasted at each origin of `marks` (`(page, origin)`; an origin may reach past
    /// the page bottom: the rest goes onto the next page).
    pub(in crate::tools::watermark_templates) fn chapter(root: &ScratchRoot, pages: &[([u32; 2], bool)], marks: &[(usize, [u32; 2])]) -> ChapterPages {
        chapter_with(root, &template(), pages, marks)
    }

    /// `chapter` with the copies of `template`.
    fn chapter_with(root: &ScratchRoot, template: &Template, pages: &[([u32; 2], bool)], marks: &[(usize, [u32; 2])]) -> ChapterPages {
        std::fs::create_dir_all(&root.0).expect("the scratch root is creatable");
        let mut images: Vec<RgbImage> = pages
            .iter()
            .map(|&([w, h], textured)| RgbImage::from_fn(w, h, |x, y| if textured { image::Rgb([u8::try_from((x * 7 + y * 13) % 200).unwrap_or(0) + 20; 3]) } else { image::Rgb([230, 230, 230]) }))
            .collect();
        for &(page, origin) in marks {
            paste(&mut images[page], template, origin);
            let page_h = images[page].height();
            if origin[1] + FRAME.h > page_h && page + 1 < images.len() {
                // The window rows past the seam, onto the top of the next page.
                for y in page_h..(origin[1] + FRAME.h) {
                    for x in origin[0]..(origin[0] + FRAME.w).min(images[page + 1].width()) {
                        let under = images[page + 1].get_pixel(x, y - page_h).0;
                        let blended = blend_like(template, origin, x, y, under);
                        images[page + 1].put_pixel(x, y - page_h, image::Rgb(blended));
                    }
                }
            }
        }
        let sources = images
            .iter()
            .enumerate()
            .map(|(page_idx, image)| {
                let path = root.0.join(format!("{page_idx:03}.png"));
                image.save(&path).expect("the page is writable");
                PageSource { page_idx, path, clean_paths: clean_paths_in(&root.0, page_idx) }
            })
            .collect();
        ChapterPages::new(sources, None)
    }

    /// The template blended over `under` at tall-page pixel `(x, y)` for a window at `origin`.
    fn blend_like(template: &Template, origin: [u32; 2], x: u32, y: u32, under: [u8; 3]) -> [u8; 3] {
        let (tx, ty) = (x.wrapping_sub(origin[0]), y.wrapping_sub(origin[1]));
        if tx >= FRAME.w || ty >= FRAME.h {
            return under;
        }
        let t = widen(ty * FRAME.w + tx) * 3;
        let (m, a) = (template.m(), template.a());
        std::array::from_fn(|c| to_u8(m[t + c] + (1.0 - a[t + c]) * f32::from(under[c])))
    }

    /// `value` rounded and clamped to a byte.
    fn to_u8(value: f32) -> u8 {
        // Exact: rounded and clamped to `0..=255` first.
        value.round().clamp(0.0, 255.0) as u8
    }

    /// The request of copy `copy_id` at `origin` on page `page_idx` of a `page_size` page.
    pub(in crate::tools::watermark_templates) fn request(copy_id: u32, page_idx: usize, page_size: [u32; 2], origin: [u32; 2]) -> CopyRequest {
        CopyRequest {
            key: CopyKey { template_id: TemplateId::parse("0123456789abcdef0123456789abcdef").expect("a valid id"), run_serial: 1, copy_id },
            template: Arc::new(template()),
            page_idx,
            page_size,
            window: PxRect { x: origin[0], y: origin[1], w: FRAME.w, h: FRAME.h },
        }
    }

    fn run(input: RemovalInput) -> RemovalOutput {
        match run_removal(input, &AtomicBool::new(false), &mut |_| {}) {
            RemovalEnd::Done(output) => *output,
            RemovalEnd::Cancelled => panic!("not cancelled"),
        }
    }

    #[test]
    fn copies_are_classified_and_removed_page_by_page() {
        let root = ScratchRoot::new("removal-classes");
        let pages = chapter(&root, &[([100, 80], false), ([100, 80], true)], &[(0, [30, 30]), (1, [40, 20])]);
        let output = run(RemovalInput { pages, budget: REMOVAL_BYTES_BUDGET, copies: vec![request(1, 1, [100, 80], [40, 20]), request(0, 0, [100, 80], [30, 30])] });
        assert!(output.failed.is_empty(), "{:?}", output.failed);
        assert_eq!(output.layers.len(), 2);
        let [flat, textured] = [&output.layers[0], &output.layers[1]];
        assert_eq!(flat.key.copy_id, 0, "page order");
        assert_eq!(flat.class(), RemovalClass::Uniform);
        assert_eq!(textured.class(), RemovalClass::Textured);
        // The fill restores the flat page exactly under the mark core.
        let part = flat.parts[0];
        assert_eq!(part.rect, PxRect { x: 24, y: 24, w: 32, h: 24 }, "window ± margin");
        let core = flat.patch.restored.get_pixel(30 - 24 + 8, 30 - 24 + 5).0;
        assert_eq!(core, [230, 230, 230]);
        assert!(flat.keep.iter().all(|&k| k == 255));
    }

    /// A redo with the parameters the run used reproduces its pixels; other parameters change
    /// them, and an invalid set is the engine's refusal.
    #[test]
    fn a_redo_reproduces_the_run_and_follows_new_parameters() {
        let root = ScratchRoot::new("removal-redo");
        let pages = chapter(&root, &[([100, 80], false), ([100, 80], true)], &[(0, [30, 30]), (1, [40, 20])]);
        let output = run(RemovalInput { pages, budget: REMOVAL_BYTES_BUDGET, copies: vec![request(0, 0, [100, 80], [30, 30]), request(1, 1, [100, 80], [40, 20])] });
        for layer in &output.layers {
            let again = redo_copy(&layer.inputs, layer.params).expect("the run's parameters are valid");
            assert_eq!(again.restored, layer.patch.restored, "copy {}", layer.key.copy_id);
            assert_eq!(again.written, layer.patch.written);
        }
        let textured = &output.layers[1];
        let stronger = RemovalParams { strength: 1.3, ..textured.params };
        let redone = redo_copy(&textured.inputs, stronger).expect("valid");
        assert_ne!(redone.restored, textured.patch.restored, "a stronger inversion restores other pixels");
        let fill = RemovalParams { uniform_fill: true, fill_dilate: 3, ..textured.params };
        let filled = redo_copy(&textured.inputs, fill).expect("valid");
        assert!(filled.written.iter().filter(|&&w| w).count() > textured.patch.written.iter().filter(|&&w| w).count(), "a dilated fill writes more pixels");
        assert!(matches!(redo_copy(&textured.inputs, RemovalParams { dx: 9, ..textured.params }), Err(RemovalError::BadParams { .. })));
    }

    #[test]
    fn a_seam_copy_takes_the_next_pages_rows_as_a_second_part() {
        let root = ScratchRoot::new("removal-seam");
        let pages = chapter(&root, &[([100, 50], false), ([100, 60], false)], &[(0, [30, 44])]);
        let output = run(RemovalInput { pages, budget: REMOVAL_BYTES_BUDGET, copies: vec![request(0, 0, [100, 50], [30, 44])] });
        assert!(output.failed.is_empty(), "{:?}", output.failed);
        let layer = &output.layers[0];
        assert_eq!(layer.parts.len(), 2);
        assert_eq!(layer.parts[0].rect, PxRect { x: 24, y: 38, w: 32, h: 12 });
        assert_eq!(layer.parts[1].page_idx, 1);
        assert_eq!(layer.parts[1].page_size, [100, 60]);
        // Window rows 44..56 + margin 6 -> rows 50..62 of the tall stack = next page rows 0..12.
        assert_eq!(layer.parts[1].rect, PxRect { x: 24, y: 0, w: 32, h: 12 });
        assert_eq!(layer.parts[1].area_row0, 12);
        assert_eq!(layer.area_size, [32, 24]);
        assert_eq!(layer.class(), RemovalClass::Uniform, "uniform whether cut or not");
        assert_eq!(layer.cut, CutState::Cut, "the core (window rows 47..53) crosses the seam at 50");
    }

    /// The cut flag follows the MARK at a seam: a window whose transparent rows (core rows 3..9 of
    /// 12) cross the seam is not cut; one whose core crosses it is.
    #[test]
    fn a_seam_copy_is_cut_only_when_its_mark_crosses_the_seam() {
        let root = ScratchRoot::new("removal-seam-cut");
        // Copy 0: window rows 40..52 on a 50-row page, core rows 43..49 stay on the page.
        // Copy 1: window rows 44..56, core rows 47..53 cross the seam at 50.
        let pages = chapter(&root, &[([100, 50], true), ([100, 60], true)], &[(0, [10, 40]), (0, [60, 44])]);
        let output = run(RemovalInput { pages, budget: REMOVAL_BYTES_BUDGET, copies: vec![request(0, 0, [100, 50], [10, 40]), request(1, 0, [100, 50], [60, 44])] });
        assert!(output.failed.is_empty(), "{:?}", output.failed);
        let classes: Vec<(u32, RemovalClass)> = output.layers.iter().map(|layer| (layer.key.copy_id, layer.class())).collect();
        assert_eq!(classes, vec![(0, RemovalClass::Textured), (1, RemovalClass::TexturedCut)]);
    }

    /// The fill dilation writes up to `REMOVAL_MARGIN` past the window: a copy whose window ends
    /// exactly at the page bottom still takes the next page's top rows, and its fill reaches row 0
    /// there. Not cut: the window itself stays on its page.
    #[test]
    fn a_window_ending_at_the_page_bottom_fills_the_next_pages_top_row() {
        let root = ScratchRoot::new("removal-seam-margin");
        let template = template_with_rows(3..12);
        let pages = chapter_with(&root, &template, &[([100, 50], false), ([100, 60], false)], &[(0, [30, 38])]);
        let mut copy = request(0, 0, [100, 50], [30, 38]);
        copy.template = Arc::new(template);
        let output = run(RemovalInput { pages, budget: REMOVAL_BYTES_BUDGET, copies: vec![copy] });
        assert!(output.failed.is_empty(), "{:?}", output.failed);
        let layer = &output.layers[0];
        assert_eq!(layer.class(), RemovalClass::Uniform);
        assert_eq!(layer.parts.len(), 2, "the margin reaches the next page");
        let next = layer.parts[1];
        assert_eq!((next.page_idx, next.rect, next.area_row0), (1, PxRect { x: 24, y: 0, w: 32, h: REMOVAL_MARGIN }, 18));
        let width = widen(layer.area_size[0]);
        // Area column of window x 10 (inside the core); area row 18 = next page row 0.
        let index = 18 * width + (30 - 24 + 10);
        assert!(layer.patch.written[index], "the dilated fill writes the next page's top row");
        assert!(!layer.patch.written[19 * width + (30 - 24 + 10)], "dilation 1 reaches one row only");
    }

    /// Only a clean holding real pixels marks the page for the «not loaded» refusal: an opaque
    /// pixel does, a fully transparent clean or an undecodable file does not.
    #[test]
    fn only_a_clean_with_pixels_is_recorded_as_holding_pixels() {
        let cases: [(&str, Option<image::Rgba<u8>>, bool); 3] = [("opaque", Some(image::Rgba([1, 2, 3, 255])), true), ("transparent", Some(image::Rgba([0, 0, 0, 0])), false), ("corrupt", None, false)];
        for (tag, pixel, expected) in cases {
            let root = ScratchRoot::new(&format!("removal-clean-{tag}"));
            let pages = chapter(&root, &[([100, 80], false)], &[(0, [30, 30])]);
            let staged = clean_paths_in(&root.0, 0).staged;
            std::fs::create_dir_all(staged.parent().expect("the staged path has a parent")).expect("the staged dir is creatable");
            let mut bytes = Vec::new();
            let mut clean = RgbaImage::new(100, 80);
            if let Some(pixel) = pixel {
                clean.put_pixel(0, 0, pixel);
            }
            clean.write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png).expect("encodes");
            if pixel.is_none() {
                // A valid header of the page's size followed by garbage: bound, then undecodable.
                bytes.truncate(40);
            }
            std::fs::write(&staged, &bytes).expect("the staged clean is writable");
            let output = run(RemovalInput { pages, budget: REMOVAL_BYTES_BUDGET, copies: vec![request(0, 0, [100, 80], [30, 30])] });
            assert_eq!(output.layers[0].parts[0].clean_pixels, expected, "{tag}");
        }
    }

    /// The layer works on the WORKING PAGE (clean over source): a clean that copies the source
    /// over the mark leaves the copy whole (the user's screenshot case), one painted over the mark
    /// makes it cut, and in both `CopyInputs::page` is the composite and `clean` the job's clean.
    #[test]
    fn a_copy_is_removed_from_the_working_page() {
        for (tag, paint_white, cut) in [("copy", false, CutState::Whole), ("paint", true, CutState::Cut)] {
            let root = ScratchRoot::new(&format!("removal-working-page-{tag}"));
            let pages = chapter(&root, &[([100, 80], true)], &[(0, [30, 30])]);
            let source = image::open(&pages.pages[0].path).expect("the page decodes").to_rgb8();
            // An opaque clean over the window's left half (core columns 4..10 included).
            let clean = RgbaImage::from_fn(100, 80, |x, y| {
                if !(30..40).contains(&x) || !(30..42).contains(&y) {
                    return image::Rgba([0, 0, 0, 0]);
                }
                let [r, g, b] = if paint_white { [255; 3] } else { source.get_pixel(x, y).0 };
                image::Rgba([r, g, b, 255])
            });
            let staged = clean_paths_in(&root.0, 0).staged;
            std::fs::create_dir_all(staged.parent().expect("the staged path has a parent")).expect("the staged dir is creatable");
            clean.save(&staged).expect("the staged clean is writable");
            let output = run(RemovalInput { pages, budget: REMOVAL_BYTES_BUDGET, copies: vec![request(0, 0, [100, 80], [30, 30])] });
            assert!(output.failed.is_empty(), "{tag}: {:?}", output.failed);
            let layer = &output.layers[0];
            assert_eq!(layer.cut, cut, "{tag}");
            // Area origin is page (24, 24): page (34, 35) is a core pixel under the clean.
            let expected = if paint_white { [255; 3] } else { source.get_pixel(34, 35).0 };
            assert_eq!(layer.inputs.page.get_pixel(10, 11).0, expected, "{tag}: P is the clean over the source");
            assert_eq!(layer.inputs.clean.as_ref().map(|clean| clean.get_pixel(10, 11).0[3]), Some(255), "{tag}: the job's clean is kept");
        }
    }

    #[test]
    fn a_page_of_another_size_fails_its_copy_and_the_run_goes_on() {
        let root = ScratchRoot::new("removal-changed");
        let pages = chapter(&root, &[([100, 80], false), ([100, 80], false)], &[(0, [30, 30]), (1, [30, 30])]);
        let output = run(RemovalInput { pages, budget: REMOVAL_BYTES_BUDGET, copies: vec![request(0, 0, [120, 80], [30, 30]), request(1, 1, [100, 80], [30, 30])] });
        assert_eq!(output.layers.len(), 1);
        assert_eq!(output.failed.len(), 1);
        assert_eq!(output.failed[0].reason, RemovalFailure::PageChanged { recorded: [120, 80], decoded: [100, 80] });
    }

    #[test]
    fn copies_past_the_budget_fail() {
        let root = ScratchRoot::new("removal-budget");
        let pages = chapter(&root, &[([100, 80], false)], &[(0, [10, 10]), (0, [50, 40])]);
        // One 32 × 24 area costs 9216 bytes: a budget of 10 000 holds exactly one.
        let output = run(RemovalInput { pages, budget: 10_000, copies: vec![request(0, 0, [100, 80], [10, 10]), request(1, 0, [100, 80], [50, 40])] });
        assert_eq!(output.layers.len(), 1);
        assert_eq!(output.failed.len(), 1);
        assert_eq!(output.failed[0].reason, RemovalFailure::MemoryBudget);
    }

    #[test]
    fn a_cancelled_run_answers_cancelled() {
        let root = ScratchRoot::new("removal-cancel");
        let pages = chapter(&root, &[([100, 80], false)], &[(0, [30, 30])]);
        let end = run_removal(RemovalInput { pages, budget: REMOVAL_BYTES_BUDGET, copies: vec![request(0, 0, [100, 80], [30, 30])] }, &AtomicBool::new(true), &mut |_| {});
        assert!(matches!(end, RemovalEnd::Cancelled));
    }

    #[test]
    fn an_unreadable_page_fails_its_copies() {
        let root = ScratchRoot::new("removal-unreadable");
        std::fs::create_dir_all(&root.0).expect("the scratch root is creatable");
        let spec = PageSource { page_idx: 0, path: root.0.join("missing.png"), clean_paths: clean_paths_in(&root.0, 0) };
        let output = run(RemovalInput { pages: ChapterPages::new(vec![spec], None), budget: REMOVAL_BYTES_BUDGET, copies: vec![request(0, 0, [100, 80], [30, 30])] });
        assert!(matches!(output.failed[0].reason, RemovalFailure::PageUnreadable(_)));
    }
}
