/*
File: crates/ms-launcher/src/new_project/stitching.rs

Purpose:
Background stitch/split pipeline for the New Project launcher window and the batch stitch node.

Main responsibilities:
- the one owner of the width decision of every stitch entry (stitch only, auto cut, manual-cut
  preview, uneven-bottoms merge, cut like a reference): pages of one width are stitched as they
  are; pages of different widths are never rescaled silently, they follow the request's
  `WidthMismatchPolicy` (`resolve_widths`): `Refuse` stops the run with a `WidthMismatch` (the
  window asks the user, the batch node fails naming the pages), `Scale` resamples every page
  proportionally to the most common / widest / narrowest width, `Split` cuts the sequence at every
  width change into same-width segments that are processed independently, outputs in order (a
  requested part count is for the whole chapter, shared by segment height: `distribute_parts`);
  cut like a reference takes `ReferenceWidthPolicy`, which has no split;
- stitch the pages of one segment into one tape by stacking them edge to edge
  (`concat_vertical`); stitching never searches for overlaps, trims or blends, so the tape height
  is the sum of the page heights and every tape row is a source row;
- compute recommended cut positions on that tape (`plan_cuts`: cost-scored greedy cuts moved to
  uniform bands, then a hard cap so EVERY piece, the last one included, is at most the requested
  height) and support manual cut apply;
- cut the ribbon pages that are too tall (or too large in area) to be valid pages into valid
  pages in place (`StitchRequest::CutOversizedPages`, `cut_oversized_page`, bounded by
  `max_page_height_for_width`);
- selectively stack adjacent pages whose bottom edge does not look like a safe cut band;
- cut a tape like a reference chapter (`cut_like_reference`, top-offset auto-alignment);
- keep long-running image processing off the GUI thread;
- keep every cut page a valid page: the cut height of a segment is at most the tallest valid page
  for its width (`max_page_height_for_width`); a segment wider than the page side limit is
  refused (vertical cuts cannot narrow it), and an uneven-bottoms merge is checked by
  `check_stitch_page_size`;
- decode reference pages through `ms_page_ops::page_decode` (page limits).

Key structures:
- StitchController
- StitchRequest
- StitchOptions
- WidthMismatchPolicy / WidthTarget / WidthMismatch
- StitchEvent
- CutBandSettings / OversizedPageInput / OversizedCutResult

Notes:
The cut heuristics follow the legacy Python flow (`modules/new_project/stitching.py`) with
lightweight Rust image processing primitives instead of OpenCV/Numpy. Its overlap merge with
cross-fade is deliberately not ported: abutting webtoon strips were mistaken for overlaps.
*/

use crate::new_project::ribbon::{ImportedImage, RibbonPage, build_ribbon_pages};
use image::imageops::{FilterType, resize};
use image::{GrayImage, ImageBuffer, Luma, RgbaImage};
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use ms_thread as thread;

const SAFE_ROWS_STRIDE: usize = 32;
const SEARCH_DELTA: usize = 3000;
const MATCH_WIDTH: u32 = 256;
const STITCH_SEGMENT_NAME_WIDTH: usize = 3;

#[derive(Clone)]
pub struct StitchInputImage {
    pub name: String,
    pub image: RgbaImage,
}

/// A ribbon page handed to a [`StitchRequest`]: its name and the ribbon's own pixel buffer,
/// shared, so starting a run copies no pixels on the GUI thread. The worker takes its own copy
/// ([`into_stitch_inputs`]) only for the modes that consume the pages.
#[derive(Clone, Debug)]
pub struct SharedStitchImage {
    pub name: String,
    pub image: Arc<RgbaImage>,
}

/// Turns shared request pages into owned stitch inputs, on the worker: a buffer the ribbon still
/// shares is copied here (off the GUI thread), a sole owner is moved.
fn into_stitch_inputs(images: Vec<SharedStitchImage>) -> Vec<StitchInputImage> {
    images.into_iter().map(|image| StitchInputImage { name: image.name, image: Arc::unwrap_or_clone(image.image) }).collect()
}

#[derive(Clone, Copy)]
pub struct StitchOptions {
    pub parts: Option<usize>,
    pub target_height: usize,
    pub band_rows: usize,
    pub tolerance: u8,
    pub search_radius: usize,
    pub prefer_up_first: bool,
    pub mode: StitchSplitMode,
    /// What to do when the input pages differ in width (see [`WidthMismatchPolicy`]).
    pub width_policy: WidthMismatchPolicy,
}

impl StitchOptions {
    /// The uniform-band preferences of these options, as the cut planner takes them.
    #[must_use]
    pub fn band_settings(&self) -> CutBandSettings {
        CutBandSettings { band_rows: self.band_rows, tolerance: self.tolerance, search_radius: self.search_radius, prefer_up_first: self.prefer_up_first }
    }
}

/// How the cut planner prefers rows to cut at: a cut is moved onto a row where a band of
/// `band_rows` rows below it is uniform (every channel within `tolerance` across the row),
/// searching up to `search_radius` rows from the planned cut, upward first when
/// `prefer_up_first`.
#[derive(Clone, Copy, Debug)]
pub struct CutBandSettings {
    pub band_rows: usize,
    pub tolerance: u8,
    pub search_radius: usize,
    pub prefer_up_first: bool,
}

/// One ribbon page handed to [`StitchRequest::CutOversizedPages`]: its ribbon position, name
/// and the ribbon's own pixel buffer (shared, not copied).
#[derive(Clone, Debug)]
pub struct OversizedPageInput {
    pub index: usize,
    pub name: String,
    pub image: Arc<RgbaImage>,
}

/// One page cut by [`StitchRequest::CutOversizedPages`]: the input it came from (`index` and the
/// very `source` buffer, so the caller can check the ribbon still holds that page) and its
/// pieces, top to bottom, as ready ribbon pages (tiles built on the worker). The pieces stacked
/// are exactly `source`.
pub struct OversizedPageCut {
    pub index: usize,
    pub source: Arc<RgbaImage>,
    pub pieces: Vec<RibbonPage>,
}

/// Result of [`StitchRequest::CutOversizedPages`]: one entry per input page, in input order.
pub struct OversizedCutResult {
    pub cuts: Vec<OversizedPageCut>,
}

/// The width every page is resampled to under [`WidthMismatchPolicy::Scale`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WidthTarget {
    /// The most frequent width (ties to the larger width).
    MostCommon,
    /// The largest width among the pages.
    Widest,
    /// The smallest width among the pages.
    Narrowest,
}

/// How a stitch run treats input pages of different widths. Pages of one width are stitched
/// unchanged under every policy. The default is `Refuse`: different widths are never changed
/// without an explicit choice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WidthMismatchPolicy {
    /// Stop before any work and report the [`WidthMismatch`]: the New Project window asks the
    /// user, the batch node fails with an error naming the off-width pages.
    #[default]
    Refuse,
    /// Resample every page proportionally (aspect kept, never cropped) to the target width.
    Scale(WidthTarget),
    /// Cut the sequence at every width change; each run of consecutive same-width pages is
    /// processed on its own and the outputs are concatenated in page order.
    Split,
}

/// The width policies the cut-like-reference entry accepts: a reference chapter is one sequence of
/// page heights, so splitting the tape where the width changes is not offered there, and this
/// type makes [`WidthMismatchPolicy::Split`] unrepresentable for that entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReferenceWidthPolicy {
    /// See [`WidthMismatchPolicy::Refuse`].
    Refuse,
    /// See [`WidthMismatchPolicy::Scale`].
    Scale(WidthTarget),
}

impl From<ReferenceWidthPolicy> for WidthMismatchPolicy {
    fn from(policy: ReferenceWidthPolicy) -> Self {
        match policy {
            ReferenceWidthPolicy::Refuse => Self::Refuse,
            ReferenceWidthPolicy::Scale(target) => Self::Scale(target),
        }
    }
}

/// One input page whose width differs from the most common width.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OffWidthPage {
    /// Zero-based position of the page in the input sequence.
    pub index: usize,
    /// The page's name (file name or ribbon label).
    pub name: String,
    /// The page width in pixels.
    pub width: u32,
}

/// The pages of a stitch request do not share one width (reported under
/// [`WidthMismatchPolicy::Refuse`]). Holds everything the question to the user needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WidthMismatch {
    /// Number of input pages.
    pub page_count: usize,
    /// The most frequent width (ties to the larger), the width the off-width pages differ from.
    pub majority_width: u32,
    /// The largest page width.
    pub widest: u32,
    /// The smallest page width.
    pub narrowest: u32,
    /// How many same-width segments [`WidthMismatchPolicy::Split`] would produce.
    pub segment_count: usize,
    /// Every page whose width is not `majority_width`, in input order (never empty).
    pub off_width: Vec<OffWidthPage>,
}

impl WidthMismatch {
    /// The width [`WidthMismatchPolicy::Scale`] with `target` resamples every page to.
    #[must_use]
    pub fn target_width(&self, target: WidthTarget) -> u32 {
        match target {
            WidthTarget::MostCommon => self.majority_width,
            WidthTarget::Widest => self.widest,
            WidthTarget::Narrowest => self.narrowest,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StitchSplitMode {
    StitchOnly,
    ManualCutPreview,
    AutoCut,
    HeterogeneousBottoms,
}

pub enum StitchRequest {
    StitchSplit {
        images: Vec<SharedStitchImage>,
        options: StitchOptions,
    },
    CutLikeReference {
        images: Vec<SharedStitchImage>,
        reference_dir: PathBuf,
        /// What to do when the input pages differ in width (no split for this entry).
        width_policy: ReferenceWidthPolicy,
    },
    ApplyManualCutsToPages {
        images: Vec<SharedStitchImage>,
        cut_guides: Vec<ManualCutGuide>,
    },
    /// Cut each given page into valid pages ([`cut_oversized_page`]); the caller passes only the
    /// pages that are not valid pages and are at most `MAX_PAGE_SIDE_PX` wide. Answers
    /// [`StitchEvent::OversizedCutCompleted`].
    CutOversizedPages {
        pages: Vec<OversizedPageInput>,
        settings: CutBandSettings,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct ManualCutGuide {
    pub page_index: usize,
    pub y: usize,
}

#[derive(Debug)]
struct PendingStitch {
    rx: Receiver<StitchWorkerEvent>,
}

pub struct StitchController {
    pending: Option<PendingStitch>,
}

pub enum StitchSuccessKind {
    AutoCut,
    ReferenceCut,
    ManualPreview,
    ManualApply,
    StitchOnly,
    HeterogeneousBottoms,
}

pub struct StitchSuccess {
    pub pages: Vec<RibbonPage>,
    pub cut_guides: Vec<ManualCutGuide>,
    pub kind: StitchSuccessKind,
}

pub enum StitchEvent {
    Progress {
        stage: String,
        current: usize,
        total: usize,
    },
    Completed(StitchSuccess),
    /// [`StitchRequest::CutOversizedPages`] finished: the caller replaces each listed page with
    /// its pieces.
    OversizedCutCompleted(OversizedCutResult),
    Failed {
        user_message: String,
        log_message: String,
    },
    /// The run was refused under [`WidthMismatchPolicy::Refuse`]: nothing was produced and the
    /// ribbon must stay unchanged; the caller asks the user and may re-run with another policy.
    WidthMismatch(WidthMismatch),
    WorkerDisconnected,
}

#[derive(Debug)]
struct StitchError {
    user_message: String,
    log_message: String,
}

/// Why a stitch request produced no pages: an error, or a refused width mismatch.
#[derive(Debug)]
enum StitchFault {
    Failed(StitchError),
    WidthMismatch(WidthMismatch),
}

impl From<StitchError> for StitchFault {
    fn from(err: StitchError) -> Self {
        Self::Failed(err)
    }
}

/// Error of [`run_stitch_split_sync`].
#[derive(Debug)]
pub enum StitchSyncError {
    /// The pages differ in width under [`WidthMismatchPolicy::Refuse`]; the caller words the
    /// error (the page list: [`width_mismatch_page_list`]).
    WidthMismatch { mismatch: WidthMismatch, log_message: String },
    /// Any other failure (technical description for the log).
    Failed { log_message: String },
}

/// What a finished worker run produced: new ribbon pages, or the per-page oversized cuts.
enum StitchOutcome {
    Pages(StitchSuccess),
    OversizedCut(OversizedCutResult),
}

enum StitchWorkerEvent {
    Progress {
        stage: &'static str,
        current: usize,
        total: usize,
    },
    Finished(Result<StitchOutcome, StitchFault>),
}

impl StitchController {
    pub fn new() -> Self {
        Self { pending: None }
    }

    pub fn is_loading(&self) -> bool {
        self.pending.is_some()
    }

    pub fn begin(&mut self, request: StitchRequest) {
        self.pending = Some(PendingStitch {
            rx: spawn_stitch_worker(request),
        });
    }

    pub fn poll(&mut self, ctx: &egui::Context) -> Option<StitchEvent> {
        let pending = self.pending.take()?;
        let mut last_progress = None;
        loop {
            match pending.rx.try_recv() {
                Ok(StitchWorkerEvent::Progress {
                    stage,
                    current,
                    total,
                }) => {
                    ctx.request_repaint();
                    last_progress = Some(StitchEvent::Progress {
                        stage: stage.to_string(),
                        current,
                        total,
                    });
                }
                Ok(StitchWorkerEvent::Finished(result)) => match result {
                    Ok(StitchOutcome::Pages(success)) => {
                        ctx.request_repaint();
                        return Some(StitchEvent::Completed(success));
                    }
                    Ok(StitchOutcome::OversizedCut(result)) => {
                        ctx.request_repaint();
                        return Some(StitchEvent::OversizedCutCompleted(result));
                    }
                    Err(StitchFault::Failed(err)) => {
                        return Some(StitchEvent::Failed {
                            user_message: err.user_message,
                            log_message: err.log_message,
                        });
                    }
                    Err(StitchFault::WidthMismatch(mismatch)) => {
                        ctx.request_repaint();
                        return Some(StitchEvent::WidthMismatch(mismatch));
                    }
                },
                Err(mpsc::TryRecvError::Empty) => {
                    self.pending = Some(pending);
                    return last_progress;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Some(StitchEvent::WorkerDisconnected);
                }
            }
        }
    }
}

fn spawn_stitch_worker(request: StitchRequest) -> Receiver<StitchWorkerEvent> {
    let (tx, rx) = mpsc::channel();
    let tx_worker = tx.clone();
    match thread::Builder::new()
        .name("new-project-stitch".to_string())
        .spawn(move || {
            let result = run_stitch_request(request, &tx_worker);
            if tx_worker.send(StitchWorkerEvent::Finished(result)).is_err() {
                ms_log::runtime_log::log_warn("[new-project] failed to send stitch result to UI");
            }
        }) {
        Ok(_) => {}
        Err(err) => {
            ms_log::runtime_log::log_error(format!(
                "[new-project] failed to spawn stitch worker: {err}"
            ));
            if tx
                .send(StitchWorkerEvent::Finished(Err(StitchFault::Failed(StitchError {
                    user_message: t!("launcher.new_project.stitch.start_error").to_string(),
                    log_message: format!("failed to spawn stitch worker: {err}"),
                }))))
                .is_err()
            {
                ms_log::runtime_log::log_warn("[new-project] failed to deliver stitch spawn error");
            }
        }
    }
    rx
}

fn run_stitch_request(
    request: StitchRequest,
    progress_tx: &Sender<StitchWorkerEvent>,
) -> Result<StitchOutcome, StitchFault> {
    match request {
        StitchRequest::StitchSplit { images, options } => {
            stitch_split(into_stitch_inputs(images), options, progress_tx).map(StitchOutcome::Pages)
        }
        StitchRequest::CutLikeReference {
            images,
            reference_dir,
            width_policy,
        } => cut_like_reference(into_stitch_inputs(images), &reference_dir, width_policy, progress_tx).map(StitchOutcome::Pages),
        StitchRequest::ApplyManualCutsToPages { images, cut_guides } => {
            apply_manual_cuts_to_pages(images, cut_guides, progress_tx).map(StitchOutcome::Pages).map_err(StitchFault::from)
        }
        StitchRequest::CutOversizedPages { pages, settings } => {
            cut_oversized_pages(pages, settings, progress_tx).map(StitchOutcome::OversizedCut).map_err(StitchFault::from)
        }
    }
}

/// Cuts every page of `pages` into valid pages ([`cut_oversized_page`]) and builds the pieces'
/// ribbon pages (tiles) here on the worker. Piece names are `<page stem>_<NNN>.png`.
///
/// # Errors
/// The first page that cannot be cut into valid pages (wider than the page side limit, empty,
/// or a planner result the page-size owner rejects); nothing is returned then.
fn cut_oversized_pages(
    pages: Vec<OversizedPageInput>,
    settings: CutBandSettings,
    progress_tx: &Sender<StitchWorkerEvent>,
) -> Result<OversizedCutResult, StitchError> {
    let total = pages.len().max(1);
    let mut cuts = Vec::with_capacity(pages.len());
    for (done, page) in pages.into_iter().enumerate() {
        send_stitch_progress(progress_tx, "split", done, total);
        let pieces = cut_oversized_page(&page.image, settings).map_err(|err| {
            stitch_error(
                t!("launcher.new_project.stitch.cut_ribbon_error"),
                format!("cut of oversized page '{}' at index {} failed: {}", page.name, page.index, err.log_message),
            )
        })?;
        let stem = Path::new(&page.name).file_stem().map_or_else(|| page.name.clone(), |stem| stem.to_string_lossy().into_owned());
        ms_log::runtime_log::log_info(format!(
            "[new-project] cut oversized page '{}' ({}x{}) at index {} into {} pages",
            page.name,
            page.image.width(),
            page.image.height(),
            page.index,
            pieces.len()
        ));
        let imported = pieces
            .into_iter()
            .enumerate()
            .map(|(piece_index, piece)| ImportedImage {
                name: format!("{stem}_{:03}.png", piece_index.saturating_add(1)),
                image: image::DynamicImage::ImageRgba8(piece),
            })
            .collect();
        cuts.push(OversizedPageCut { index: page.index, source: page.image, pieces: build_ribbon_pages(imported) });
    }
    send_stitch_progress(progress_tx, "split", total, total);
    Ok(OversizedCutResult { cuts })
}

/// Stitch-split entry: resolves the page widths by `options.width_policy` ([`resolve_widths`]),
/// then runs `options.mode` on every same-width segment and concatenates the outputs in order
/// (one segment unless the policy is [`WidthMismatchPolicy::Split`] and the widths differ).
///
/// Each segment is cut at most `min(Hmax, max_page_height_for_width(width))` rows high, so a
/// wide segment gets a lower cut height instead of a refusal.
///
/// # Errors
/// Zero images, a refused width mismatch ([`StitchFault::WidthMismatch`]), a segment wider than
/// the page side limit (checked before any stitching; vertical cuts cannot narrow it), or a
/// failed stitch / cut.
fn stitch_split(
    images: Vec<StitchInputImage>,
    options: StitchOptions,
    progress_tx: &Sender<StitchWorkerEvent>,
) -> Result<StitchSuccess, StitchFault> {
    if images.is_empty() {
        return Err(stitch_error(
            t!("launcher.new_project.open_or_download_chapter_error"),
            "stitch requested with zero images",
        )
        .into());
    }

    let (names, rgba_images): (Vec<String>, Vec<RgbaImage>) =
        images.into_iter().map(|image| (image.name, image.image)).unzip();
    send_stitch_progress(progress_tx, "normalize", 0, rgba_images.len().max(1));
    let segments = resolve_widths(names.clone(), rgba_images, options.width_policy)?;
    send_stitch_progress(progress_tx, "normalize", 1, 1);
    // The cut modes produce pages `segment width` x at most the segment's cut height (stitch only
    // and the manual-cut preview produce one tape per segment, which may be taller: saving into a
    // project refuses such a page, `project_io.rs`, and the window offers to cut it). Refuse
    // before any work only a segment no cut height can make valid: one wider than the page side.
    let mut segment_heights = Vec::with_capacity(segments.len());
    for segment in &segments {
        segment_heights.push(segment_cut_height(segment.width(), options.target_height)?);
    }
    let kind = match options.mode {
        StitchSplitMode::HeterogeneousBottoms => {
            let mut pages = Vec::new();
            for segment in segments {
                pages.extend(stitch_heterogeneous_bottoms(segment.names, segment.images, options, progress_tx)?);
            }
            send_stitch_progress(progress_tx, "preview", 0, pages.len().max(1));
            return Ok(StitchSuccess {
                pages: build_ribbon_pages(pages),
                cut_guides: Vec::new(),
                kind: StitchSuccessKind::HeterogeneousBottoms,
            });
        }
        StitchSplitMode::AutoCut => StitchSuccessKind::AutoCut,
        StitchSplitMode::ManualCutPreview => StitchSuccessKind::ManualPreview,
        StitchSplitMode::StitchOnly => StitchSuccessKind::StitchOnly,
    };

    // A requested part count is for the whole chapter: shared among the segments by height.
    let parts_per_segment = segment_parts(options.parts, &segments);
    let mut imported = Vec::new();
    let mut cut_guides = Vec::new();
    for (segment_index, ((segment, parts), target_height)) in segments.into_iter().zip(parts_per_segment).zip(segment_heights).enumerate() {
        let segment_options = StitchOptions { parts, target_height, ..options };
        let (tape, cuts) = build_stitched_tape_and_cuts(&segment.images, segment_options, progress_tx)
            .map_err(|err| {
                stitch_error(
                    t!("launcher.new_project.stitch.stitch_cut_error"),
                    format!("stitch_split failed on width segment {segment_index}: {err}"),
                )
            })?;
        if options.mode == StitchSplitMode::AutoCut {
            send_stitch_progress(progress_tx, "split", 0, 1);
            let parts = split_tape_by_cuts(&tape, &cuts).map_err(|err| {
                stitch_error(
                    t!("launcher.new_project.stitch.cut_ribbon_error"),
                    format!("split_tape_by_cuts failed on width segment {segment_index}: {err}"),
                )
            })?;
            for image in parts {
                // Output pages take the input names by their position in the whole output.
                let index = imported.len();
                imported.push(ImportedImage {
                    name: names
                        .get(index)
                        .cloned()
                        .unwrap_or_else(|| format_stitch_segment_name(index)),
                    image: image::DynamicImage::ImageRgba8(image),
                });
            }
        } else {
            if options.mode == StitchSplitMode::ManualCutPreview {
                // The guides belong to this segment's tape, the `segment_index`-th output page.
                cut_guides.extend(
                    cuts.into_iter()
                        .skip(1)
                        .take_while(|cut| *cut > 0)
                        .map(|y| ManualCutGuide { page_index: segment_index, y }),
                );
            }
            let tape_name = segment
                .names
                .first()
                .map(|name| format!("stitched-{name}"))
                .unwrap_or_else(|| "stitched-tape.png".to_string());
            imported.push(ImportedImage {
                name: tape_name,
                image: image::DynamicImage::ImageRgba8(tape),
            });
        }
    }

    send_stitch_progress(progress_tx, "preview", 0, imported.len().max(1));
    Ok(StitchSuccess {
        pages: build_ribbon_pages(imported),
        cut_guides,
        kind,
    })
}

/// "Stitch only at uneven spots" on one same-width segment: walks the pages and stacks the next
/// page directly below the current one ([`stack_vertical`], no overlap search or blend) while the
/// current page's bottom band is not uniform; each run becomes one page.
///
/// # Errors
/// Zero images, a produced page the page-size owner rejects (refused before allocating it), or a
/// failed stack (pages of different widths).
fn stitch_heterogeneous_bottoms(
    names: Vec<String>,
    images: Vec<RgbaImage>,
    options: StitchOptions,
    progress_tx: &Sender<StitchWorkerEvent>,
) -> Result<Vec<ImportedImage>, StitchError> {
    if images.is_empty() {
        return Err(stitch_error(
            t!("launcher.new_project.open_or_download_chapter_error"),
            "heterogeneous-bottom stitch requested with zero images",
        ));
    }

    send_stitch_progress(progress_tx, "stitch", 0, images.len().max(1));
    let mut pages = Vec::new();
    let mut index = 0usize;
    while index < images.len() {
        let start_index = index;
        let mut current = images[index].clone();
        index += 1;

        while index < images.len()
            && bottom_is_heterogeneous_cut_area(&current, options.band_rows, options.tolerance)
        {
            let next = &images[index];
            // A merge run is not bounded by `Hmax`: refuse before allocating a page the
            // page-size owner would reject (a saturated sum is far over the limit as well).
            check_stitch_page_size(current.width(), current.height().saturating_add(next.height()))?;
            current = stack_vertical(&current, next).ok_or_else(|| {
                stitch_error(
                    t!("launcher.new_project.stitch.stitch_cut_error"),
                    format!(
                        "heterogeneous-bottom stack failed: {}x{} over {}x{} (width mismatch or height overflow)",
                        current.width(),
                        current.height(),
                        next.width(),
                        next.height()
                    ),
                )
            })?;
            index += 1;
        }
        // A single unmerged page is not covered by the per-stack check above.
        check_stitch_page_size(current.width(), current.height())?;

        pages.push(ImportedImage {
            name: names
                .get(start_index)
                .map(|name| format!("stitched-{name}"))
                .unwrap_or_else(|| format_stitch_segment_name(start_index)),
            image: image::DynamicImage::ImageRgba8(current),
        });
        send_stitch_progress(progress_tx, "stitch", index, images.len().max(1));
    }
    Ok(pages)
}

/// Cuts each page at its manual guides (rows strictly inside the page), reading the shared
/// buffers without copying them whole; the pieces become the new ribbon pages.
///
/// # Errors
/// A failed split, or no piece at all.
fn apply_manual_cuts_to_pages(
    images: Vec<SharedStitchImage>,
    cut_guides: Vec<ManualCutGuide>,
    progress_tx: &Sender<StitchWorkerEvent>,
) -> Result<StitchSuccess, StitchError> {
    send_stitch_progress(progress_tx, "split", 0, images.len().max(1));
    let mut guides_by_page: HashMap<usize, Vec<usize>> = HashMap::new();
    for guide in cut_guides {
        guides_by_page
            .entry(guide.page_index)
            .or_default()
            .push(guide.y);
    }

    let mut imported = Vec::new();
    for (page_index, image) in images.into_iter().enumerate() {
        let tape_height = image.image.height() as usize;
        let mut cuts = vec![0usize];
        if let Some(page_guides) = guides_by_page.remove(&page_index) {
            cuts.extend(
                page_guides
                    .into_iter()
                    .filter(|cut| *cut > 0 && *cut < tape_height),
            );
        }
        cuts.sort_unstable();
        cuts.dedup();
        cuts.push(tape_height);
        let segments = split_tape_by_cuts(&image.image, &cuts).map_err(|err| {
            stitch_error(
                t!("launcher.new_project.stitch.cut_by_lines_error"),
                format!(
                    "apply_manual_cuts_to_pages failed on page '{}' at index {page_index}: {err}",
                    image.name
                ),
            )
        })?;
        let segment_count = segments.len();
        imported.extend(
            segments
                .into_iter()
                .enumerate()
                .map(|(segment_index, segment)| ImportedImage {
                    name: format!("{:03}_{:03}.png", page_index + 1, segment_index + 1),
                    image: image::DynamicImage::ImageRgba8(segment),
                }),
        );
        send_stitch_progress(progress_tx, "split", page_index + 1, segment_count.max(1));
    }

    if imported.is_empty() {
        return Err(stitch_error(
            t!("launcher.new_project.stitch.no_segments_error"),
            "manual cuts across pages produced zero segments",
        ));
    }
    send_stitch_progress(progress_tx, "preview", 0, imported.len().max(1));
    Ok(StitchSuccess {
        pages: build_ribbon_pages(imported),
        cut_guides: Vec::new(),
        kind: StitchSuccessKind::ManualApply,
    })
}

/// Cuts the stitched pages like the reference chapter in `reference_dir`: after the reference
/// loaded, the page widths are resolved by `width_policy` ([`resolve_widths`]; never split, so
/// one width results), the pages are stacked into one tape, top-aligned to the first reference
/// page and cut into the reference page heights.
///
/// # Errors
/// Zero images, an unreadable / empty / mixed-width reference, a refused width mismatch
/// ([`StitchFault::WidthMismatch`]), or a tape that yields no page.
fn cut_like_reference(
    images: Vec<StitchInputImage>,
    reference_dir: &Path,
    width_policy: ReferenceWidthPolicy,
    progress_tx: &Sender<StitchWorkerEvent>,
) -> Result<StitchSuccess, StitchFault> {
    if images.is_empty() {
        return Err(stitch_error(
            t!("launcher.new_project.open_or_download_chapter_error"),
            "cut_like_reference requested with zero source images",
        )
        .into());
    }

    let reference_images = load_reference_images(reference_dir, progress_tx).map_err(|err| {
        stitch_error(
            t!("launcher.new_project.stitch.load_example_error"),
            format!(
                "failed to load reference images from '{}': {err}",
                reference_dir.display()
            ),
        )
    })?;
    if reference_images.is_empty() {
        return Err(stitch_error(
            t!("launcher.new_project.stitch.example_no_images_error"),
            format!(
                "reference dir '{}' does not contain supported images",
                reference_dir.display()
            ),
        )
        .into());
    }

    let reference_widths = reference_images
        .iter()
        .map(|image| image.image.width())
        .collect::<Vec<_>>();
    if reference_widths
        .first()
        .copied()
        .is_some_and(|first| reference_widths.iter().any(|width| *width != first))
    {
        return Err(stitch_error(
            t!("launcher.new_project.stitch.example_width_mismatch_error"),
            format!(
                "reference dir '{}' contains mixed widths: {:?}",
                reference_dir.display(),
                reference_widths,
            ),
        )
        .into());
    }

    let reference_heights = reference_images
        .iter()
        .map(|image| image.image.height() as usize)
        .collect::<Vec<_>>();
    let reference_total = reference_heights.iter().sum::<usize>();
    if reference_total == 0 {
        return Err(stitch_error(
            t!("launcher.new_project.stitch.example_empty_error"),
            format!(
                "reference dir '{}' produced zero total height",
                reference_dir.display()
            ),
        )
        .into());
    }

    let (names, current_images): (Vec<String>, Vec<RgbaImage>) =
        images.into_iter().map(|image| (image.name, image.image)).unzip();
    send_stitch_progress(progress_tx, "normalize", 0, current_images.len().max(1));
    let segments = resolve_widths(names, current_images, width_policy.into())?;
    send_stitch_progress(progress_tx, "normalize", 1, 1);
    // `ReferenceWidthPolicy` has no split, so `resolve_widths` returns exactly one segment.
    let [segment] = <[WidthSegment; 1]>::try_from(segments).map_err(|segments| {
        stitch_error(
            t!("launcher.new_project.stitch.stitch_before_cut_error"),
            format!("cut_like_reference expected one width segment, got {}", segments.len()),
        )
    })?;

    let parts = cut_tape_like_reference(&segment.images, &reference_images, &reference_heights, reference_dir, progress_tx)?;
    let imported = parts
        .into_iter()
        .enumerate()
        .map(|(index, part)| ImportedImage {
            name: reference_images
                .get(index)
                .map(|image| image.name.clone())
                .unwrap_or_else(|| format_stitch_segment_name(index)),
            image: image::DynamicImage::ImageRgba8(part),
        })
        .collect::<Vec<_>>();

    send_stitch_progress(progress_tx, "split", imported.len(), imported.len().max(1));
    send_stitch_progress(
        progress_tx,
        "preview",
        imported.len(),
        imported.len().max(1),
    );
    Ok(StitchSuccess {
        pages: build_ribbon_pages(imported),
        cut_guides: Vec::new(),
        kind: StitchSuccessKind::ReferenceCut,
    })
}

/// Cuts the pages like the reference: stacks the same-width `superframes` into a tape (no overlap
/// search, no blend), crops the top so it aligns with the first reference page
/// ([`detect_reference_crop_offset`]) and cuts consecutive `reference_heights` from it; a tail
/// shorter than the next reference height is dropped (logged when a whole page is missing).
///
/// # Errors
/// No frames, a zero-height tape, a failed compose, or zero produced pages.
fn cut_tape_like_reference(
    superframes: &[RgbaImage],
    reference_images: &[LoadedReferenceImage],
    reference_heights: &[usize],
    reference_dir: &Path,
    progress_tx: &Sender<StitchWorkerEvent>,
) -> Result<Vec<RgbaImage>, StitchError> {
    if superframes.is_empty() {
        return Err(stitch_error(
            t!("launcher.new_project.stitch.stitch_before_cut_error"),
            "cut_like_reference produced zero superframes",
        ));
    }

    let tape_height = superframes
        .iter()
        .map(|image| image.height() as usize)
        .sum::<usize>();
    if tape_height == 0 {
        return Err(stitch_error(
            t!("launcher.new_project.stitch.stitched_empty_error"),
            "cut_like_reference stitched tape height is zero",
        ));
    }

    send_stitch_progress(progress_tx, "compose", 0, superframes.len().max(1));
    let mut tape = compose_superframes(superframes, progress_tx).map_err(|err| {
        stitch_error(
            t!("launcher.new_project.stitch.assemble_stitched_error"),
            format!("failed to compose stitched tape for reference cut: {err}"),
        )
    })?;
    let Some(first_reference) = reference_images.first() else {
        return Err(stitch_error(
            t!("launcher.new_project.stitch.example_no_images_error"),
            format!("reference dir '{}' has no images to align to", reference_dir.display()),
        ));
    };
    let crop_offset = detect_reference_crop_offset(&tape, &first_reference.image);
    if crop_offset > 0 && crop_offset < tape.height() as usize {
        ms_log::runtime_log::log_info(format!(
            "[new-project] auto-aligned reference cut by cropping {} px from top for '{}'",
            crop_offset,
            reference_dir.display(),
        ));
        tape = image::imageops::crop_imm(
            &tape,
            0,
            crop_offset as u32,
            tape.width(),
            tape.height().saturating_sub(crop_offset as u32),
        )
        .to_image();
    }

    let mut segments = Vec::with_capacity(reference_heights.len());
    let mut offset = 0usize;
    let mut cut_incomplete = false;
    for &height in reference_heights {
        let next = offset.saturating_add(height);
        if next > tape.height() as usize {
            cut_incomplete = true;
            break;
        }
        segments.push(
            image::imageops::crop_imm(&tape, 0, offset as u32, tape.width(), height as u32)
                .to_image(),
        );
        offset = next;
    }

    if segments.is_empty() {
        return Err(stitch_error(
            t!("launcher.new_project.stitch.cut_by_example_error"),
            format!(
                "reference cut produced zero segments for '{}'",
                reference_dir.display()
            ),
        ));
    }

    if cut_incomplete {
        let reference_total = reference_heights.iter().sum::<usize>();
        let avg_ref_height = reference_total / reference_heights.len().max(1);
        let short_by = reference_total.saturating_sub(tape.height() as usize);
        if short_by > 0 && short_by >= avg_ref_height {
            ms_log::runtime_log::log_warn(format!(
                "[new-project] reference cut for '{}' is missing trailing pages: short_by={} avg_ref_height={}",
                reference_dir.display(),
                short_by,
                avg_ref_height,
            ));
        }
    }

    Ok(segments)
}

/// Builds the stitched tape of one same-width segment (the pages stacked edge to edge, height =
/// their sum) and the cut positions on it ([`plan_cuts`]: tape rows, first 0, last the tape
/// height, no piece taller than `options.target_height`).
///
/// # Errors
/// No images, a zero-height tape, or a failed compose (pages of different widths).
fn build_stitched_tape_and_cuts(
    images: &[RgbaImage],
    options: StitchOptions,
    progress_tx: &Sender<StitchWorkerEvent>,
) -> anyhow::Result<(RgbaImage, Vec<usize>)> {
    // Each page is one frame of the tape, unchanged: stitching never searches for overlaps,
    // merges, trims or blends; `compose_superframes` stacks the frames edge to edge.
    let superframes = images;
    if superframes.is_empty() {
        anyhow::bail!("no stitched superframes produced");
    }
    if superframes.iter().all(|image| image.height() == 0) {
        anyhow::bail!("stitched tape height is zero");
    }

    send_stitch_progress(progress_tx, "cuts", 0, superframes.len().max(1));
    let cuts = plan_cuts(superframes, options.parts, options.target_height, options.band_settings());
    send_stitch_progress(
        progress_tx,
        "cuts",
        superframes.len(),
        superframes.len().max(1),
    );

    send_stitch_progress(progress_tx, "compose", 0, superframes.len().max(1));
    let tape = compose_superframes(superframes, progress_tx)?;
    Ok((tape, cuts))
}

/// Builds the tape: the same-width `superframes` (one per source page) stacked top to bottom
/// by [`concat_vertical`], so its height is the sum of theirs and every row is a source row.
///
/// # Errors
/// Fails for no frames or zero total height, and when the frames differ in width or their summed
/// height does not fit `u32`.
fn compose_superframes(
    superframes: &[RgbaImage],
    progress_tx: &Sender<StitchWorkerEvent>,
) -> anyhow::Result<RgbaImage> {
    let total_height = superframes
        .iter()
        .map(|image| u64::from(image.height()))
        .sum::<u64>();
    if superframes.first().is_none_or(|first| first.width() == 0) || total_height == 0 {
        anyhow::bail!("cannot compose empty superframes");
    }

    let frames = superframes.iter().collect::<Vec<_>>();
    let tape = concat_vertical(&frames, |index| {
        send_stitch_progress(progress_tx, "compose", index, superframes.len().max(1));
    })
    .ok_or_else(|| {
        anyhow::anyhow!(
            "cannot compose superframes: width mismatch or summed height {total_height} over u32"
        )
    })?;
    send_stitch_progress(
        progress_tx,
        "compose",
        superframes.len(),
        superframes.len().max(1),
    );
    Ok(tape)
}

/// The one stitching primitive: concatenates `frames` top to bottom with no gap, overlap, trim or
/// blend, so the output height is the sum of the frame heights and every output row is a
/// bit-exact copy of one input row (alpha included). `on_frame(index)` is called before each
/// frame is copied (progress).
///
/// Returns `None` for no frames, frames of different widths, or a summed height or buffer size
/// that does not fit `u32` / `usize`.
fn concat_vertical(frames: &[&RgbaImage], mut on_frame: impl FnMut(usize)) -> Option<RgbaImage> {
    let width = frames.first()?.width();
    if frames.iter().any(|frame| frame.width() != width) {
        return None;
    }
    let height = frames
        .iter()
        .try_fold(0u32, |sum, frame| sum.checked_add(frame.height()))?;
    let byte_len = frames
        .iter()
        .try_fold(0usize, |sum, frame| sum.checked_add(frame.as_raw().len()))?;
    let mut raw = Vec::with_capacity(byte_len);
    for (index, frame) in frames.iter().enumerate() {
        on_frame(index);
        raw.extend_from_slice(frame.as_raw());
    }
    RgbaImage::from_raw(width, height, raw)
}

/// Stacks `bottom` directly below `top` ([`concat_vertical`] of the two).
///
/// Returns `None` when the widths differ or the summed height does not fit `u32`.
fn stack_vertical(top: &RgbaImage, bottom: &RgbaImage) -> Option<RgbaImage> {
    concat_vertical(&[top, bottom], |_| {})
}

/// Reports worker progress to the window. A failed send is deliberately ignored: it only means
/// the receiver is gone (the window dropped this run, or the batch entry passes a receiver it
/// never reads), so nobody is waiting for progress and the run's result is discarded the same
/// way (`spawn_stitch_worker` logs that one).
fn send_stitch_progress(
    progress_tx: &Sender<StitchWorkerEvent>,
    stage: &'static str,
    current: usize,
    total: usize,
) {
    // Ignored on purpose, see the doc comment: a progress event for a dropped receiver.
    progress_tx
        .send(StitchWorkerEvent::Progress {
            stage,
            current,
            total,
        })
        .ok();
}

fn split_tape_by_cuts(tape: &RgbaImage, cuts: &[usize]) -> anyhow::Result<Vec<RgbaImage>> {
    if tape.width() == 0 || tape.height() == 0 {
        anyhow::bail!("tape image is empty");
    }
    let tape_height = tape.height() as usize;
    let mut normalized = cuts
        .iter()
        .copied()
        .filter(|cut| *cut <= tape_height)
        .collect::<Vec<_>>();
    normalized.sort_unstable();
    normalized.dedup();
    if normalized.first().copied().unwrap_or_default() != 0 {
        normalized.insert(0, 0);
    }
    if normalized.last().copied().unwrap_or_default() != tape_height {
        normalized.push(tape_height);
    }

    let mut segments = Vec::new();
    for pair in normalized.windows(2) {
        let start = pair[0];
        let end = pair[1];
        if end <= start {
            continue;
        }
        let segment =
            image::imageops::crop_imm(tape, 0, start as u32, tape.width(), (end - start) as u32)
                .to_image();
        segments.push(segment);
    }
    Ok(segments)
}

/// Refuses a stitched page of `width` x `height` that the page-size owner
/// (`ms_page_ops::page_decode::check_page_size`) would not accept, so every produced page reopens.
///
/// # Errors
/// A [`StitchError`] with `launcher.new_project.stitch.page_too_large_error`, filled from the
/// rejected size and the page limits (logged).
fn check_stitch_page_size(width: u32, height: u32) -> Result<(), StitchError> {
    ms_page_ops::page_decode::check_page_size(width, height).map_err(|err| {
        let [width, height] = err.size();
        ms_log::runtime_log::log_warn(format!("[new-project] stitch refused: {err}"));
        stitch_error(
            tf!(
                "launcher.new_project.stitch.page_too_large_error",
                width = width,
                height = height,
                max_side = ms_page_ops::page_decode::MAX_PAGE_SIDE_PX,
                max_mp = ms_project::MAX_PAGE_MEGAPIXELS
            ),
            format!("stitched page is not a valid page: {err}"),
        )
    })
}

/// Whether a page of a given size is a valid page and, if not, whether vertical cuts can make it
/// one ([`classify_page_size`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageFit {
    /// The page-size owner accepts the page as it is.
    Valid,
    /// Too tall or too large in area, but at most `MAX_PAGE_SIDE_PX` wide: cutting it into
    /// pieces of at most [`max_page_height_for_width`] rows makes every piece valid.
    Cuttable,
    /// Wider than `MAX_PAGE_SIDE_PX` (or with a zero side): no vertical cut can make it valid.
    Uncuttable,
}

/// The one decision whether a `width` x `height` page is valid, cuttable into valid pages, or
/// neither; used by the oversized-page cut and the project save gate.
#[must_use]
pub fn classify_page_size(width: u32, height: u32) -> PageFit {
    if ms_page_ops::page_decode::check_page_size(width, height).is_ok() {
        PageFit::Valid
    } else if height > 0 && max_page_height_for_width(width).is_some() {
        PageFit::Cuttable
    } else {
        PageFit::Uncuttable
    }
}

/// The tallest valid page for `width`: `min(MAX_PAGE_SIDE_PX, MAX_PAGE_PIXELS / width)` (the
/// page-size owner's limits). `None` for a zero width or one over `MAX_PAGE_SIDE_PX`, which no
/// height makes valid. Always at least 1 otherwise (3051 at the widest valid width).
#[must_use]
pub fn max_page_height_for_width(width: u32) -> Option<u32> {
    let max_side = ms_page_ops::page_decode::MAX_PAGE_SIDE_PX;
    if width == 0 || width > max_side {
        return None;
    }
    let by_area = ms_page_ops::page_decode::MAX_PAGE_PIXELS / u64::from(width);
    Some(u32::try_from(by_area).unwrap_or(u32::MAX).min(max_side))
}

/// The cut height of a stitch segment `width` px wide: the user's `hmax`, lowered to the tallest
/// valid page for the width, at least 1.
///
/// # Errors
/// `launcher.new_project.stitch.page_too_wide_error` when `width` is over the page side limit
/// (no cut height makes such a page valid; logged).
fn segment_cut_height(width: u32, hmax: usize) -> Result<usize, StitchError> {
    let max_height = cut_height_limit(width)?;
    if hmax > max_height {
        ms_log::runtime_log::log_info(format!("[new-project] stitch cut height {hmax} lowered to {max_height} for segment width {width} (page area limit)"));
    }
    Ok(hmax.min(max_height).max(1))
}

/// [`max_page_height_for_width`] as a row count.
///
/// # Errors
/// `launcher.new_project.stitch.page_too_wide_error` when no height makes a `width` px wide page
/// valid (over the page side limit, or zero; logged).
fn cut_height_limit(width: u32) -> Result<usize, StitchError> {
    let Some(max_height) = max_page_height_for_width(width) else {
        let max_side = ms_page_ops::page_decode::MAX_PAGE_SIDE_PX;
        ms_log::runtime_log::log_warn(format!("[new-project] cut refused: width {width} is outside the 1..={max_side} px page side limit"));
        return Err(stitch_error(
            tf!("launcher.new_project.stitch.page_too_wide_error", width = width, max_side = max_side),
            format!("width {width} is outside the page side limit {max_side}: no cut height makes it a valid page"),
        ));
    };
    Ok(usize::try_from(max_height).unwrap_or(usize::MAX))
}

/// Cuts one page that is not a valid page into valid pages: cut rows planned by [`plan_cuts`]
/// with the tallest valid height for its width ([`max_page_height_for_width`]), preferring
/// uniform bands per `settings`. The pieces, top to bottom, stack to exactly `image`.
///
/// # Errors
/// A zero-height page or one wider than the page side limit (cutting cannot fix it), or a piece
/// the page-size owner still rejects (a planner defect; the bound is guaranteed by
/// [`cap_cut_spans`]).
fn cut_oversized_page(image: &RgbaImage, settings: CutBandSettings) -> Result<Vec<RgbaImage>, StitchError> {
    let max_height = cut_height_limit(image.width())?;
    if image.height() == 0 {
        return Err(stitch_error(
            t!("launcher.new_project.stitch.cut_ribbon_error"),
            format!("oversized cut requested for an empty {}x0 page", image.width()),
        ));
    }
    let cuts = plan_cuts(std::slice::from_ref(image), None, max_height, settings);
    let pieces = split_tape_by_cuts(image, &cuts).map_err(|err| {
        stitch_error(t!("launcher.new_project.stitch.cut_ribbon_error"), format!("split of an oversized page failed: {err}"))
    })?;
    for piece in &pieces {
        check_stitch_page_size(piece.width(), piece.height())?;
    }
    Ok(pieces)
}

/// The cut planner of every automatic cut: on the tape made of `frames` stacked edge to edge
/// (same width), returns the cut rows, first 0 and last the tape height, strictly increasing,
/// such that EVERY piece, the last one included, is at most `max_piece_height` rows (at least 1).
///
/// The tape is cut into `parts` pieces (raised to the fewest pieces that fit
/// `max_piece_height`; `None` = that fewest count): cost-scored greedy cuts near equal spacing
/// ([`greedy_cut_positions`]), moved onto uniform bands per `band`
/// ([`refine_cuts_to_uniform_bands`]), then capped ([`cap_cut_spans`]). A zero-height tape yields
/// `[0]`.
fn plan_cuts(frames: &[RgbaImage], parts: Option<usize>, max_piece_height: usize, band: CutBandSettings) -> Vec<usize> {
    let max_piece_height = max_piece_height.max(1);
    let total_height = frames.iter().map(|image| usize::try_from(image.height()).unwrap_or(usize::MAX)).fold(0usize, usize::saturating_add);
    if total_height == 0 {
        return vec![0];
    }
    let min_required = total_height.div_ceil(max_piece_height);
    let parts = parts.unwrap_or(min_required).max(min_required).max(1);

    let candidate_analyses = analyze_superframe_candidates(frames);
    let (positions, cost_map) = build_candidates(frames, &candidate_analyses);
    let cuts = greedy_cut_positions(&positions, &cost_map, total_height, parts, max_piece_height);

    // A middle cut further than `max_piece_height` below the previous one is moved to the
    // cheapest candidate inside the allowed span (or to the span's end).
    let mut fixed = vec![cuts.first().copied().unwrap_or(0)];
    for (index, &cut) in cuts.iter().enumerate().skip(1) {
        let prev = fixed.last().copied().unwrap_or(0);
        let mut current = cut;
        let is_last = index + 1 == cuts.len();
        if !is_last && current.saturating_sub(prev) > max_piece_height {
            let hi = prev + max_piece_height;
            let best = positions_in_range(&positions, prev.saturating_add(1), hi)
                .iter()
                .copied()
                .min_by(|left, right| {
                    let left_cost = cost_map.get(left).copied().unwrap_or(0.0);
                    let right_cost = cost_map.get(right).copied().unwrap_or(0.0);
                    left_cost
                        .partial_cmp(&right_cost)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
            current = best.unwrap_or(hi);
        }
        fixed.push(current);
    }

    let bands = analyze_uniform_bands(frames, band.tolerance);
    let refined = refine_cuts_to_uniform_bands(&bands, &fixed, max_piece_height, band);
    cap_cut_spans(&refined, &bands, max_piece_height, band)
}

/// The final pass of [`plan_cuts`] that GUARANTEES the bound: normalizes `cuts` (inside the
/// tape, sorted, deduplicated, framed by 0 and the tape height) and splits every span taller
/// than `max_piece_height` into the fewest pieces that fit. Each added cut lies where the rest of
/// the span still fits the remaining pieces; inside that window it is the uniform-band row
/// ([`has_uniform_band`]) nearest the balanced position, else the balanced position itself
/// (a hard cut, never above the limit).
fn cap_cut_spans(cuts: &[usize], analysis: &UniformBandAnalysis, max_piece_height: usize, band: CutBandSettings) -> Vec<usize> {
    let max_piece_height = max_piece_height.max(1);
    let total_height = analysis.offsets.last().copied().unwrap_or(0);
    if total_height == 0 {
        return vec![0];
    }
    let mut ends = cuts.iter().copied().filter(|cut| *cut > 0 && *cut < total_height).collect::<Vec<_>>();
    ends.sort_unstable();
    ends.dedup();
    ends.push(total_height);

    let mut capped = Vec::with_capacity(ends.len().saturating_add(1));
    capped.push(0usize);
    for end in ends {
        loop {
            let prev = capped.last().copied().unwrap_or(0);
            // `end > prev`: `ends` is strictly increasing and every cut added below is `< end`.
            let span = end - prev;
            if span <= max_piece_height {
                break;
            }
            let pieces = span.div_ceil(max_piece_height);
            // Every row in `lo..=hi` leaves a first piece of at most `max_piece_height` rows and a
            // rest that fits `pieces - 1` pieces; `(pieces - 1) * max_piece_height < span`, so
            // `lo > prev`, and `hi < end` because `span > max_piece_height`.
            let lo = (prev + 1).max(end - (pieces - 1) * max_piece_height);
            let hi = prev + max_piece_height;
            let balanced = (prev + span.div_ceil(pieces)).clamp(lo, hi);
            let cut = nearest_uniform_cut(analysis, balanced, lo, hi, band).unwrap_or(balanced);
            capped.push(cut);
        }
        capped.push(end);
    }
    capped
}

/// The row in `lo..=hi` nearest to `target` where a uniform band of `band.band_rows` rows starts
/// (ties: upward first when `band.prefer_up_first`), or `None` when there is none.
fn nearest_uniform_cut(analysis: &UniformBandAnalysis, target: usize, lo: usize, hi: usize, band: CutBandSettings) -> Option<usize> {
    let total_height = analysis.offsets.last().copied().unwrap_or(0);
    let band_rows = band.band_rows.max(1);
    let reach = target.saturating_sub(lo).max(hi.saturating_sub(target));
    (0..=reach).find_map(|delta| {
        let up = target.checked_sub(delta).filter(|row| *row >= lo);
        let down = target.checked_add(delta).filter(|row| *row <= hi);
        let ordered = if band.prefer_up_first { [up, down] } else { [down, up] };
        ordered.into_iter().flatten().find(|&row| has_uniform_band(analysis, row, band_rows, total_height))
    })
}

/// Upper bound on the off-width pages a width-mismatch error message lists by name; the rest are
/// counted (the log lists all of them).
const WIDTH_MISMATCH_LISTED_PAGES: usize = 10;

/// A run of consecutive input pages of one width, the unit every stitch mode processes.
struct WidthSegment {
    names: Vec<String>,
    images: Vec<RgbaImage>,
}

impl WidthSegment {
    /// The common width of the segment's pages (0 for an empty segment, which
    /// [`resolve_widths`] never produces).
    fn width(&self) -> u32 {
        self.images.first().map_or(0, RgbaImage::width)
    }
}

/// The most frequent of `widths`, ties to the larger width; `None` for no widths.
fn most_common_width(widths: &[u32]) -> Option<u32> {
    let mut width_counts = HashMap::<u32, usize>::new();
    for &width in widths {
        *width_counts.entry(width).or_default() += 1;
    }
    width_counts
        .into_iter()
        .max_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)))
        .map(|(width, _)| width)
}

/// The index ranges of the runs of consecutive equal `widths`, in order, covering every index:
/// `A A X A A` -> `[0..2, 2..3, 3..5]`. Empty for no widths.
fn width_runs(widths: &[u32]) -> Vec<Range<usize>> {
    let mut runs = Vec::new();
    let mut start = 0usize;
    for index in 1..=widths.len() {
        if index == widths.len() || widths[index] != widths[start] {
            if index > start {
                runs.push(start..index);
            }
            start = index;
        }
    }
    runs
}

/// Shares a requested chapter part count among the width segments (see [`distribute_parts`]):
/// `None` (decide from `Hmax`) stays `None` for every segment, one segment keeps `parts` as is.
fn segment_parts(parts: Option<usize>, segments: &[WidthSegment]) -> Vec<Option<usize>> {
    match parts {
        Some(parts) if segments.len() > 1 => {
            let heights = segments
                .iter()
                .map(|segment| segment.images.iter().map(|image| u64::from(image.height())).sum::<u64>())
                .collect::<Vec<_>>();
            distribute_parts(parts, &heights).into_iter().map(Some).collect()
        }
        _ => vec![parts; segments.len()],
    }
}

/// Distributes `parts` among segments in proportion to `heights` (pixels), at least 1 each, so
/// the shares sum to `max(parts, heights.len())`. Every segment first gets 1; the rest is shared
/// by height with the largest-remainder method (exact integer arithmetic; equal remainders go to
/// the earlier segment), so the result is deterministic. All-zero heights share the rest from
/// the first segment on.
fn distribute_parts(parts: usize, heights: &[u64]) -> Vec<usize> {
    let count = heights.len();
    let mut shares = vec![1usize; count];
    let rest = parts.saturating_sub(count);
    if count == 0 || rest == 0 {
        return shares;
    }
    let total_height = heights.iter().map(|&height| u128::from(height)).sum::<u128>();
    if total_height == 0 {
        for index in 0..rest {
            shares[index % count] += 1;
        }
        return shares;
    }
    // `usize` always fits `u128`, and every quota is at most `rest`, so it fits back into `usize`.
    let rest_wide = u128::try_from(rest).unwrap_or(u128::MAX);
    let mut remainders = Vec::with_capacity(count);
    let mut assigned = 0usize;
    for (index, &height) in heights.iter().enumerate() {
        let numerator = rest_wide.saturating_mul(u128::from(height));
        let quota = usize::try_from(numerator / total_height).unwrap_or(rest);
        shares[index] += quota;
        assigned += quota;
        remainders.push((numerator % total_height, index));
    }
    // Largest remainder first; equal remainders by segment order.
    remainders.sort_by(|left, right| right.0.cmp(&left.0).then(left.1.cmp(&right.1)));
    for &(_, index) in remainders.iter().take(rest.saturating_sub(assigned)) {
        shares[index] += 1;
    }
    shares
}

/// Detects pages of different widths: `None` when all `widths` are equal (or there are none),
/// otherwise the [`WidthMismatch`] listing every page not of the most common width, named from
/// `names` (same order; a missing name falls back to the generated segment name).
fn detect_width_mismatch(names: &[String], widths: &[u32]) -> Option<WidthMismatch> {
    let majority_width = most_common_width(widths)?;
    let off_width = widths
        .iter()
        .enumerate()
        .filter(|(_, width)| **width != majority_width)
        .map(|(index, &width)| OffWidthPage {
            index,
            name: names.get(index).cloned().unwrap_or_else(|| format_stitch_segment_name(index)),
            width,
        })
        .collect::<Vec<_>>();
    if off_width.is_empty() {
        return None;
    }
    Some(WidthMismatch {
        page_count: widths.len(),
        majority_width,
        widest: widths.iter().copied().max().unwrap_or(majority_width),
        narrowest: widths.iter().copied().min().unwrap_or(majority_width),
        segment_count: width_runs(widths).len(),
        off_width,
    })
}

/// Resamples every image whose width is not `target_width` to that width, keeping the aspect
/// ratio (height rounded, at least 1 px); nothing is cropped. Images already that wide are moved
/// through untouched. CPU-bound (rayon); call it on a worker.
fn scale_to_width(images: Vec<RgbaImage>, target_width: u32) -> Vec<RgbaImage> {
    images
        .into_par_iter()
        .map(|image| {
            if image.width() == target_width {
                image
            } else {
                let scale = target_width as f32 / image.width().max(1) as f32;
                let new_height = ((image.height() as f32) * scale).round().max(1.0) as u32;
                resize(&image, target_width, new_height, resize_filter(scale))
            }
        })
        .collect()
}

/// The one owner of the width decision of every stitch entry: turns the input pages into the
/// same-width segments the modes process. Pages of one width give one segment unchanged; for
/// different widths `policy` decides: [`WidthMismatchPolicy::Refuse`] reports the mismatch,
/// [`WidthMismatchPolicy::Scale`] gives one segment resampled to the target width,
/// [`WidthMismatchPolicy::Split`] gives one segment per run of consecutive equal widths.
///
/// # Errors
/// [`StitchFault::WidthMismatch`] under `Refuse` when the widths differ (logged).
fn resolve_widths(
    names: Vec<String>,
    images: Vec<RgbaImage>,
    policy: WidthMismatchPolicy,
) -> Result<Vec<WidthSegment>, StitchFault> {
    let widths = images.iter().map(RgbaImage::width).collect::<Vec<_>>();
    let Some(mismatch) = detect_width_mismatch(&names, &widths) else {
        return Ok(vec![WidthSegment { names, images }]);
    };
    match policy {
        WidthMismatchPolicy::Refuse => {
            ms_log::runtime_log::log_info(format!(
                "[new-project] stitch stopped on a width mismatch: {}",
                width_mismatch_log(&mismatch)
            ));
            Err(StitchFault::WidthMismatch(mismatch))
        }
        WidthMismatchPolicy::Scale(target) => {
            let width = mismatch.target_width(target);
            ms_log::runtime_log::log_info(format!(
                "[new-project] stitch scales {} pages to {width} px ({target:?})",
                mismatch.page_count
            ));
            Ok(vec![WidthSegment { names, images: scale_to_width(images, width) }])
        }
        WidthMismatchPolicy::Split => {
            let runs = width_runs(&widths);
            ms_log::runtime_log::log_info(format!(
                "[new-project] stitch splits {} pages into {} same-width segments",
                mismatch.page_count,
                runs.len()
            ));
            let mut pages = names.into_iter().zip(images);
            Ok(runs
                .into_iter()
                .map(|run| {
                    let (names, images) = pages.by_ref().take(run.len()).unzip();
                    WidthSegment { names, images }
                })
                .collect())
        }
    }
}

/// Technical one-line description of `mismatch` for logs: majority width and every off-width
/// page as `#index name (width)`.
fn width_mismatch_log(mismatch: &WidthMismatch) -> String {
    let pages = mismatch
        .off_width
        .iter()
        .map(|page| format!("#{} {} ({} px)", page.index, page.name, page.width))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{} of {} pages are not {} px wide: {pages}",
        mismatch.off_width.len(),
        mismatch.page_count,
        mismatch.majority_width
    )
}

/// Localized inline list of the off-width pages of `mismatch` for an error message: at most
/// [`WIDTH_MISMATCH_LISTED_PAGES`] by name and width, the rest counted.
#[must_use]
pub fn width_mismatch_page_list(mismatch: &WidthMismatch) -> String {
    let mut pages = mismatch
        .off_width
        .iter()
        .take(WIDTH_MISMATCH_LISTED_PAGES)
        .map(|page| tf!("launcher.new_project.stitch.width_mismatch_page_inline", name = page.name, width = page.width))
        .collect::<Vec<_>>()
        .join(", ");
    let hidden = mismatch.off_width.len().saturating_sub(WIDTH_MISMATCH_LISTED_PAGES);
    if hidden > 0 {
        pages.push_str(&tf!("launcher.new_project.stitch.width_mismatch_more_pages", count = hidden));
    }
    pages
}

struct LoadedReferenceImage {
    name: String,
    image: RgbaImage,
}

fn load_reference_images(
    dir: &Path,
    progress_tx: &Sender<StitchWorkerEvent>,
) -> anyhow::Result<Vec<LoadedReferenceImage>> {
    let mut paths = fs::read_dir(dir)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && has_reference_image_extension(path))
        .collect::<Vec<_>>();
    paths.sort();

    let total = paths.len().max(1);
    let mut images = Vec::with_capacity(paths.len());
    for (index, path) in paths.iter().enumerate() {
        send_stitch_progress(progress_tx, "decode", index, total);
        // The page decoder (page limits): a reference above them is skipped like an undecodable one.
        match ms_page_ops::page_decode::open_page_image(path) {
            Ok(image) => images.push(LoadedReferenceImage {
                name: path
                    .file_name()
                    .and_then(|file_name| file_name.to_str())
                    .unwrap_or("page.png")
                    .to_string(),
                image: image.to_rgba8(),
            }),
            Err(err) => {
                ms_log::runtime_log::log_warn(format!(
                    "[new-project] failed to decode reference image '{}': {err}",
                    path.display()
                ));
            }
        }
    }
    send_stitch_progress(progress_tx, "decode", images.len().max(paths.len()), total);
    Ok(images)
}

fn has_reference_image_extension(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|extension| extension.to_str())
            .map(|extension| extension.to_ascii_lowercase()),
        Some(extension)
            if matches!(extension.as_str(), "png" | "jpg" | "jpeg" | "webp")
    )
}

fn detect_reference_crop_offset(tape: &RgbaImage, reference: &RgbaImage) -> usize {
    if tape.width() == 0
        || tape.height() == 0
        || reference.width() == 0
        || reference.height() == 0
        || tape.height() <= reference.height()
    {
        return 0;
    }

    let search_width = tape.width().min(reference.width()).min(96);
    if search_width < 8 {
        return 0;
    }

    let tape_scale = search_width as f32 / tape.width() as f32;
    let reference_scale = search_width as f32 / reference.width() as f32;
    let tape_small = resize(
        tape,
        search_width,
        ((tape.height() as f32) * tape_scale).round().max(1.0) as u32,
        FilterType::Triangle,
    );
    let reference_small = resize(
        reference,
        search_width,
        ((reference.height() as f32) * reference_scale)
            .round()
            .max(1.0) as u32,
        FilterType::Triangle,
    );
    if tape_small.height() <= reference_small.height() {
        return 0;
    }

    let tape_gray = prepare_match_gray(&tape_small);
    let reference_gray = prepare_match_gray(&reference_small);
    if template_gradient_energy(&reference_gray) < 1.0 {
        return 0;
    }

    let max_offset = tape_gray.height().saturating_sub(reference_gray.height());
    if max_offset == 0 {
        return 0;
    }

    let coarse_step = (max_offset / 1024).max(1);
    let mut best_offset = 0u32;
    let mut best_score = f32::NEG_INFINITY;
    let mut offset = 0u32;
    while offset <= max_offset {
        let score = ncc_region(
            &tape_gray,
            offset,
            &reference_gray,
            0,
            reference_gray.height(),
        );
        if score > best_score {
            best_score = score;
            best_offset = offset;
        }
        match offset.checked_add(coarse_step) {
            Some(next) if next > offset => offset = next,
            _ => break,
        }
    }

    let refine_start = best_offset.saturating_sub(coarse_step);
    let refine_end = (best_offset + coarse_step).min(max_offset);
    for candidate in refine_start..=refine_end {
        let score = ncc_region(
            &tape_gray,
            candidate,
            &reference_gray,
            0,
            reference_gray.height(),
        );
        if score > best_score {
            best_score = score;
            best_offset = candidate;
        }
    }

    if best_score < 0.55 {
        return 0;
    }
    ((best_offset as f32) / tape_scale).round().max(0.0) as usize
}

fn resize_filter(scale: f32) -> FilterType {
    if scale < 1.0 {
        FilterType::Triangle
    } else {
        FilterType::CatmullRom
    }
}

fn bottom_is_heterogeneous_cut_area(image: &RgbaImage, band_rows: usize, tolerance: u8) -> bool {
    let height = image.height() as usize;
    if height == 0 {
        return false;
    }
    let band_rows = band_rows.max(1).min(height);
    let start = height.saturating_sub(band_rows);
    !(start..start + band_rows).all(|row| row_is_uniform(image, row, tolerance))
}

struct SuperframeCandidateAnalysis {
    rows: Vec<usize>,
    costs: Vec<f32>,
}

struct UniformBandAnalysis {
    offsets: Vec<usize>,
    row_prefix_sums: Vec<Vec<usize>>,
}

fn analyze_superframe_candidates(superframes: &[RgbaImage]) -> Vec<SuperframeCandidateAnalysis> {
    superframes
        .par_iter()
        .map(|image| {
            let gray = prepare_cost_gray(image);
            let (rows, costs) = safe_rows(&gray, SAFE_ROWS_STRIDE);
            SuperframeCandidateAnalysis { rows, costs }
        })
        .collect()
}

fn build_candidates(
    superframes: &[RgbaImage],
    analyses: &[SuperframeCandidateAnalysis],
) -> (Vec<usize>, HashMap<usize, f32>) {
    let mut positions = vec![0usize];
    let mut cost_map = HashMap::from([(0usize, 0.0f32)]);
    let mut offset = 0usize;
    for (image, analysis) in superframes.iter().zip(analyses.iter()) {
        for (&row, &cost) in analysis.rows.iter().zip(analysis.costs.iter()) {
            positions.push(offset + row);
            cost_map.insert(offset + row, cost);
        }
        offset += image.height() as usize;
        positions.push(offset);
        cost_map.insert(offset, 0.0);
    }
    positions.sort_unstable();
    positions.dedup();
    (positions, cost_map)
}

fn greedy_cut_positions(
    positions: &[usize],
    cost_map: &HashMap<usize, f32>,
    total_height: usize,
    parts: usize,
    target_height: usize,
) -> Vec<usize> {
    let mut cuts = vec![0usize];
    let part_target = total_height as f32 / parts.max(1) as f32;
    let alpha = 1.0f32;
    let beta = 0.6f32;

    for part in 1..parts {
        let prev = *cuts.last().unwrap_or(&0);
        let ideal = (part as f32 * part_target).round().max(0.0) as usize;
        let lo = prev + ((part_target * 0.5).round().max(1.0) as usize);
        let hi = (prev + target_height).min(total_height);
        let win_lo = lo.max(ideal.saturating_sub(SEARCH_DELTA));
        let win_hi = hi.min(ideal + SEARCH_DELTA);
        let window = positions_in_range(positions, win_lo, win_hi);
        let fallback = positions_in_range(positions, lo, hi);
        let candidates = if window.is_empty() { fallback } else { window };
        if candidates.is_empty() {
            cuts.push((prev + target_height).min(total_height));
            continue;
        }

        let mut best_cut = None;
        let mut best_score = f32::INFINITY;
        for &position in candidates {
            if position <= prev || position > hi {
                continue;
            }
            let cost = cost_map.get(&position).copied().unwrap_or(0.0);
            let score =
                beta * cost + alpha * ((position.abs_diff(ideal) as f32) / part_target.max(1.0));
            if score < best_score {
                best_score = score;
                best_cut = Some(position);
            }
        }
        cuts.push(best_cut.unwrap_or_else(|| (prev + target_height).min(total_height)));
    }

    if cuts.last().copied().unwrap_or_default() != total_height {
        cuts.push(total_height);
    }
    cuts
}

/// Moves every middle cut of `cuts` onto the nearest row (within `band.search_radius`) where a
/// uniform band of `band.band_rows` rows starts, keeping each piece at most `target_height`
/// rows; the first and the last cut stay as they are (the last piece is capped by
/// [`cap_cut_spans`]).
fn refine_cuts_to_uniform_bands(
    analysis: &UniformBandAnalysis,
    cuts: &[usize],
    target_height: usize,
    band: CutBandSettings,
) -> Vec<usize> {
    let CutBandSettings { band_rows, search_radius, prefer_up_first, .. } = band;
    let total_height = *analysis.offsets.last().unwrap_or(&0);
    let mut refined = vec![cuts.first().copied().unwrap_or(0)];

    for (index, target) in cuts
        .iter()
        .copied()
        .enumerate()
        .skip(1)
        .take(cuts.len().saturating_sub(2))
    {
        let prev = *refined.last().unwrap_or(&0);
        let max_down = (prev + target_height).min(total_height.saturating_sub(band_rows));
        let mut best = target;
        let mut found = false;

        for delta in 0..=search_radius {
            let up = target.saturating_sub(delta);
            let down = target.saturating_add(delta);
            let candidates = if prefer_up_first {
                [(up, true), (down, false)]
            } else {
                [(down, false), (up, true)]
            };
            for (candidate, _) in candidates {
                if candidate <= prev || candidate > max_down {
                    continue;
                }
                if has_uniform_band(analysis, candidate, band_rows, total_height) {
                    best = candidate;
                    found = true;
                    break;
                }
            }
            if found {
                break;
            }
        }

        if best.saturating_sub(prev) > target_height {
            best = prev + target_height;
        }
        ms_log::runtime_log::log_info(format!(
            "[new-project] refine cut {}: {} -> {}{}",
            index,
            target,
            best,
            if found { " [uniform]" } else { "" }
        ));
        refined.push(best);
    }

    refined.push(cuts.last().copied().unwrap_or(total_height));
    refined
}

fn analyze_uniform_bands(images: &[RgbaImage], tolerance: u8) -> UniformBandAnalysis {
    let offsets = cumulative_offsets(images);
    let row_prefix_sums = images
        .par_iter()
        .map(|image| build_uniform_row_prefix(image, tolerance))
        .collect();
    UniformBandAnalysis {
        offsets,
        row_prefix_sums,
    }
}

fn build_uniform_row_prefix(image: &RgbaImage, tolerance: u8) -> Vec<usize> {
    let height = image.height() as usize;
    let mut prefix = Vec::with_capacity(height + 1);
    prefix.push(0);
    let mut total = 0usize;
    for row_index in 0..height {
        if row_is_uniform(image, row_index, tolerance) {
            total += 1;
        }
        prefix.push(total);
    }
    prefix
}

fn positions_in_range(positions: &[usize], start: usize, end: usize) -> &[usize] {
    if start > end {
        return &[];
    }
    let from = positions.partition_point(|position| *position < start);
    let to = positions.partition_point(|position| *position <= end);
    &positions[from..to]
}

fn format_stitch_segment_name(index: usize) -> String {
    format!(
        "{:0width$}.png",
        index + 1,
        width = STITCH_SEGMENT_NAME_WIDTH
    )
}

fn safe_rows(gray: &GrayImage, stride: usize) -> (Vec<usize>, Vec<f32>) {
    let (bright_norm, row_std, cost) = row_cost_map(gray);
    let tau = quantile(&cost, 0.30);
    let mut rows = Vec::new();
    let mut costs = Vec::new();
    for y in 0..gray.height() as usize {
        let is_white_pad = bright_norm[y] >= 0.95 && row_std[y] <= 3.0;
        let is_safe = cost[y] <= tau || is_white_pad;
        if is_safe && ((y % stride) == 0 || is_white_pad) {
            rows.push(y);
            costs.push(cost[y]);
        }
    }
    if rows.is_empty() {
        let mut y = 0usize;
        while y < gray.height() as usize {
            rows.push(y);
            costs.push(cost.get(y).copied().unwrap_or(0.0));
            y += stride.max(1);
        }
    }
    (rows, costs)
}

fn row_cost_map(gray: &GrayImage) -> (Vec<f32>, Vec<f32>, Vec<f32>) {
    let width = gray.width() as usize;
    let height = gray.height() as usize;
    let raw = gray.as_raw();
    let mut grad = vec![0.0f32; height];
    let mut bright = vec![0.0f32; height];
    let mut row_std = vec![0.0f32; height];

    for y in 0..height {
        let row_start = y * width;
        let row = &raw[row_start..row_start + width];
        let next_row = (y + 1 < height).then(|| {
            let next_start = (y + 1) * width;
            &raw[next_start..next_start + width]
        });
        let mut sum = 0.0f32;
        let mut sum_sq = 0.0f32;
        let mut grad_sum = 0.0f32;
        for x in 0..width {
            let current = row[x] as f32;
            sum += current;
            sum_sq += current * current;
            if x + 1 < width {
                let next = row[x + 1] as f32;
                grad_sum += (next - current).abs();
            }
            if let Some(next_row) = next_row {
                grad_sum += (next_row[x] as f32 - current).abs();
            }
        }
        let mean = sum / width.max(1) as f32;
        let variance = (sum_sq / width.max(1) as f32) - mean * mean;
        bright[y] = (mean / 255.0).clamp(0.0, 1.0);
        row_std[y] = variance.max(0.0).sqrt();
        grad[y] = grad_sum / width.max(1) as f32;
    }

    let grad_norm = robust_norm(&grad);
    let cost = grad_norm
        .iter()
        .zip(bright.iter())
        .map(|(grad, bright)| (0.75 * grad + 0.25 * (1.0 - bright)).clamp(0.0, 1.0))
        .collect::<Vec<_>>();
    (bright, row_std, cost)
}

fn robust_norm(values: &[f32]) -> Vec<f32> {
    let hi = quantile(values, 0.95).max(1.0);
    values
        .iter()
        .map(|value| (value / hi).clamp(0.0, 1.0))
        .collect()
}

fn quantile(values: &[f32], q: f32) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal));
    let index = ((sorted.len().saturating_sub(1)) as f32 * q.clamp(0.0, 1.0)).round() as usize;
    sorted.get(index).copied().unwrap_or(0.0)
}

fn prepare_match_gray(image: &RgbaImage) -> GrayImage {
    let gray = rgba_to_gray(image);
    if gray.width() <= MATCH_WIDTH {
        gray
    } else {
        let scale = MATCH_WIDTH as f32 / gray.width() as f32;
        let new_height = ((gray.height() as f32) * scale).round().max(1.0) as u32;
        resize(&gray, MATCH_WIDTH, new_height, FilterType::Triangle)
    }
}

fn prepare_cost_gray(image: &RgbaImage) -> GrayImage {
    rgba_to_gray(image)
}

fn rgba_to_gray(image: &RgbaImage) -> GrayImage {
    let gray = image
        .as_raw()
        .as_chunks::<4>().0.iter()
        .map(|px| {
            (0.299 * px[0] as f32 + 0.587 * px[1] as f32 + 0.114 * px[2] as f32)
                .round()
                .clamp(0.0, 255.0) as u8
        })
        .collect::<Vec<_>>();
    ImageBuffer::<Luma<u8>, Vec<u8>>::from_raw(image.width(), image.height(), gray)
        .unwrap_or_else(|| GrayImage::new(image.width(), image.height()))
}

fn template_gradient_energy(gray: &GrayImage) -> f32 {
    if gray.width() < 2 || gray.height() < 2 {
        return 0.0;
    }
    let width = gray.width() as usize;
    let height = gray.height() as usize;
    let raw = gray.as_raw();
    let mut sum = 0.0f32;
    let mut count = 0usize;
    for y in 0..(height - 1) {
        let row_start = y * width;
        let next_start = (y + 1) * width;
        for x in 0..(width - 1) {
            let current = raw[row_start + x] as f32;
            let right = raw[row_start + x + 1] as f32;
            let down = raw[next_start + x] as f32;
            sum += ((right - current).abs() + (down - current).abs()) * 0.5;
            count += 1;
        }
    }
    if count == 0 { 0.0 } else { sum / count as f32 }
}

fn ncc_region(a: &GrayImage, ay: u32, b: &GrayImage, by: u32, height: u32) -> f32 {
    let width = a.width().min(b.width()) as usize;
    let height = height
        .min(a.height().saturating_sub(ay))
        .min(b.height().saturating_sub(by)) as usize;
    if width == 0 || height == 0 {
        return -1.0;
    }
    let a_stride = a.width() as usize;
    let b_stride = b.width() as usize;
    let a_raw = a.as_raw();
    let b_raw = b.as_raw();
    let ay = ay as usize;
    let by = by as usize;
    let mut sum_a = 0.0f32;
    let mut sum_b = 0.0f32;
    let mut count = 0usize;
    for y in 0..height {
        let a_row = &a_raw[(ay + y) * a_stride..(ay + y) * a_stride + width];
        let b_row = &b_raw[(by + y) * b_stride..(by + y) * b_stride + width];
        for x in 0..width {
            sum_a += a_row[x] as f32;
            sum_b += b_row[x] as f32;
            count += 1;
        }
    }
    if count == 0 {
        return -1.0;
    }
    let mean_a = sum_a / count as f32;
    let mean_b = sum_b / count as f32;
    let mut num = 0.0f32;
    let mut den_a = 0.0f32;
    let mut den_b = 0.0f32;
    for y in 0..height {
        let a_row = &a_raw[(ay + y) * a_stride..(ay + y) * a_stride + width];
        let b_row = &b_raw[(by + y) * b_stride..(by + y) * b_stride + width];
        for x in 0..width {
            let va = a_row[x] as f32 - mean_a;
            let vb = b_row[x] as f32 - mean_b;
            num += va * vb;
            den_a += va * va;
            den_b += vb * vb;
        }
    }
    if den_a <= 1e-6 || den_b <= 1e-6 {
        -1.0
    } else {
        num / (den_a.sqrt() * den_b.sqrt())
    }
}

fn cumulative_offsets(images: &[RgbaImage]) -> Vec<usize> {
    let mut offsets = Vec::with_capacity(images.len() + 1);
    offsets.push(0);
    for image in images {
        let next = offsets.last().copied().unwrap_or(0) + image.height() as usize;
        offsets.push(next);
    }
    offsets
}

fn has_uniform_band(
    analysis: &UniformBandAnalysis,
    y0: usize,
    band_rows: usize,
    total_height: usize,
) -> bool {
    if y0 + band_rows > total_height {
        return false;
    }
    let start_index = analysis
        .offsets
        .partition_point(|offset| *offset <= y0)
        .saturating_sub(1);
    let end_y = y0 + band_rows;
    let end_index = analysis
        .offsets
        .partition_point(|offset| *offset < end_y)
        .saturating_sub(1);
    if start_index != end_index {
        return false;
    }
    let start = analysis.offsets.get(start_index).copied().unwrap_or(0);
    let local_start = y0.saturating_sub(start);
    let local_end = end_y.saturating_sub(start);
    let Some(prefix) = analysis.row_prefix_sums.get(start_index) else {
        return false;
    };
    if local_end > prefix.len().saturating_sub(1) {
        return false;
    }
    prefix[local_end].saturating_sub(prefix[local_start]) == band_rows
}

fn row_is_uniform(image: &RgbaImage, row_index: usize, tolerance: u8) -> bool {
    let width = image.width() as usize;
    let row_start = row_index * width * 4;
    let row = &image.as_raw()[row_start..row_start + width * 4];
    let mut min_rgb = [u8::MAX; 3];
    let mut max_rgb = [u8::MIN; 3];
    for pixel in row.as_chunks::<4>().0 {
        for channel in 0..3 {
            min_rgb[channel] = min_rgb[channel].min(pixel[channel]);
            max_rgb[channel] = max_rgb[channel].max(pixel[channel]);
        }
    }
    (0..3).all(|channel| max_rgb[channel].saturating_sub(min_rgb[channel]) <= tolerance)
}

fn stitch_error(user_message: impl Into<String>, log_message: impl Into<String>) -> StitchError {
    StitchError {
        user_message: user_message.into(),
        log_message: log_message.into(),
    }
}

/// Synchronous stitch/split entry point for use by the batch executor (already off GUI thread).
/// Returns the resulting `RgbaImage`s.
///
/// # Errors
/// [`StitchSyncError::WidthMismatch`] when the pages differ in width under
/// [`WidthMismatchPolicy::Refuse`] (there is no dialog here: the message names the pages);
/// [`StitchSyncError::Failed`] for every other failure.
pub fn run_stitch_split_sync(
    images: Vec<StitchInputImage>,
    options: StitchOptions,
) -> Result<Vec<RgbaImage>, StitchSyncError> {
    let (dummy_tx, _rx) = mpsc::channel::<StitchWorkerEvent>();
    match stitch_split(images, options, &dummy_tx) {
        Ok(success) => Ok(success
            .pages
            .into_iter()
            .map(|page| (*page.full_image()).clone())
            .collect()),
        Err(StitchFault::WidthMismatch(mismatch)) => {
            let log_message = width_mismatch_log(&mismatch);
            Err(StitchSyncError::WidthMismatch { mismatch, log_message })
        }
        Err(StitchFault::Failed(err)) => Err(StitchSyncError::Failed { log_message: err.log_message }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn solid_image(width: u32, height: u32, value: u8) -> RgbaImage {
        RgbaImage::from_pixel(width, height, Rgba([value, value, value, 255]))
    }

    fn image_with_heterogeneous_bottom(width: u32, height: u32, band_rows: u32) -> RgbaImage {
        let mut image = solid_image(width, height, 255);
        let start = height.saturating_sub(band_rows);
        for y in start..height {
            for x in 0..width {
                let value = if (x + y) % 2 == 0 { 0 } else { 255 };
                image.put_pixel(x, y, Rgba([value, value, value, 255]));
            }
        }
        image
    }

    fn heterogeneous_options() -> StitchOptions {
        StitchOptions {
            parts: None,
            target_height: 19000,
            band_rows: 4,
            tolerance: 15,
            search_radius: 5500,
            prefer_up_first: true,
            mode: StitchSplitMode::HeterogeneousBottoms,
            width_policy: WidthMismatchPolicy::Refuse,
        }
    }

    /// Deterministic noisy RGBA content (alpha included), so any blended, shifted or dropped row
    /// shows up in a bit-exact comparison.
    fn textured_image(width: u32, height: u32, seed: u32) -> RgbaImage {
        let mut state = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
        RgbaImage::from_fn(width, height, |_, _| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let [r, g, b, a] = state.to_le_bytes();
            Rgba([r, g, b, a.max(1)])
        })
    }

    /// A strip that abuts its neighbours: flat white top and bottom bands with a black vertical
    /// border column on both sides (the column continues across the seam, as in real webtoon
    /// strips), textured content in between.
    fn bordered_strip(width: u32, height: u32, seed: u32) -> RgbaImage {
        let content = textured_image(width, height, seed);
        RgbaImage::from_fn(width, height, |x, y| {
            if x < 3 || x + 3 >= width {
                Rgba([0, 0, 0, 255])
            } else if y < 80 || y + 80 >= height {
                Rgba([255, 255, 255, 255])
            } else {
                *content.get_pixel(x, y)
            }
        })
    }

    fn stitch_options(mode: StitchSplitMode, target_height: usize) -> StitchOptions {
        StitchOptions { parts: None, target_height, band_rows: 4, tolerance: 15, search_radius: 50, prefer_up_first: true, mode, width_policy: WidthMismatchPolicy::Refuse }
    }

    fn with_policy(mut options: StitchOptions, width_policy: WidthMismatchPolicy) -> StitchOptions {
        options.width_policy = width_policy;
        options
    }

    fn named(images: Vec<RgbaImage>) -> Vec<StitchInputImage> {
        images
            .into_iter()
            .enumerate()
            .map(|(index, image)| StitchInputImage { name: format_stitch_segment_name(index), image })
            .collect()
    }

    fn run_ok(images: Vec<RgbaImage>, options: StitchOptions) -> Vec<RgbaImage> {
        match run_stitch_split_sync(named(images), options) {
            Ok(result) => result,
            Err(err) => panic!("stitching should succeed: {err:?}"),
        }
    }

    /// The expected plain stack of same-width `images`: their raw rows one after another.
    fn expected_stack(images: &[RgbaImage]) -> RgbaImage {
        let width = images[0].width();
        let height = images.iter().map(RgbaImage::height).sum();
        let raw = images.iter().flat_map(|image| image.as_raw().iter().copied()).collect();
        let Some(stack) = RgbaImage::from_raw(width, height, raw) else { panic!("test stack buffer length") };
        stack
    }

    /// "Stitch ribbon" on strips that only abut (flat white seam bands crossed by a vertical
    /// border, the shape the removed overlap detector mistook for an overlap) yields one tape of
    /// exactly the summed height whose rows are the input rows, bit-exact: no blended row, no cut.
    #[test]
    fn stitch_only_stacks_abutting_strips_exactly() {
        let strips = vec![bordered_strip(200, 900, 1), bordered_strip(200, 700, 2), bordered_strip(200, 1100, 3)];
        let result = run_ok(strips.clone(), stitch_options(StitchSplitMode::StitchOnly, 19_000));
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].dimensions(), (200, 2700));
        assert!(result[0] == expected_stack(&strips), "tape rows must be the source rows");
    }

    /// Pages wider than the old 256-px match width stack in full-resolution coordinates: the
    /// tape height is the plain sum and the content is unchanged.
    #[test]
    fn stitch_only_stacks_wide_pages_exactly() {
        let pages = vec![bordered_strip(760, 1100, 4), bordered_strip(760, 1100, 5), textured_image(760, 600, 6)];
        let result = run_ok(pages.clone(), stitch_options(StitchSplitMode::StitchOnly, 19_000));
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].dimensions(), (760, 2800));
        assert!(result[0] == expected_stack(&pages), "tape rows must be the source rows");
    }

    /// A pair whose second page starts with the first page's last N rows is NOT trimmed: stitching
    /// is a plain stack, so the duplicated rows appear twice and the height is the plain sum.
    #[test]
    fn stitch_only_keeps_genuinely_duplicated_rows() {
        let first = textured_image(300, 500, 7);
        let tail = textured_image(300, 400, 8);
        let duplicated_rows = 60;
        let second = RgbaImage::from_fn(300, 460, |x, y| {
            if y < duplicated_rows { *first.get_pixel(x, 500 - duplicated_rows + y) } else { *tail.get_pixel(x, y - duplicated_rows) }
        });
        let pages = vec![first, second];
        let result = run_ok(pages.clone(), stitch_options(StitchSplitMode::StitchOnly, 19_000));
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].height(), 960);
        assert!(result[0] == expected_stack(&pages));
    }

    /// The mismatch lists every page off the most common width, in order, with its name and
    /// width, plus the majority / widest / narrowest widths and the split segment count.
    #[test]
    fn width_mismatch_lists_off_width_pages_and_majority() {
        let names = ["a", "b", "c", "d", "e"].map(str::to_string);
        let Some(mismatch) = detect_width_mismatch(&names, &[800, 800, 690, 800, 900]) else { panic!("widths differ") };
        assert_eq!(mismatch.page_count, 5);
        assert_eq!(mismatch.majority_width, 800);
        assert_eq!((mismatch.widest, mismatch.narrowest), (900, 690));
        assert_eq!(mismatch.segment_count, 4);
        assert_eq!(
            mismatch.off_width,
            vec![
                OffWidthPage { index: 2, name: "c".to_string(), width: 690 },
                OffWidthPage { index: 4, name: "e".to_string(), width: 900 },
            ]
        );
        assert_eq!(mismatch.target_width(WidthTarget::MostCommon), 800);
        assert_eq!(mismatch.target_width(WidthTarget::Widest), 900);
        assert_eq!(mismatch.target_width(WidthTarget::Narrowest), 690);
    }

    /// One width (or no pages) is no mismatch; the most common width ties to the larger width.
    #[test]
    fn equal_widths_are_no_mismatch_and_ties_go_to_the_larger_width() {
        assert!(detect_width_mismatch(&[], &[]).is_none());
        assert!(detect_width_mismatch(&["a".to_string(), "b".to_string()], &[640, 640]).is_none());
        assert_eq!(most_common_width(&[200, 400, 400, 200]), Some(400));
        assert_eq!(most_common_width(&[]), None);
    }

    /// The split runs cut at every width change: `A A X A A` -> `[AA] [X] [AA]`,
    /// `A A X X A` -> `[AA] [XX] [A]`.
    #[test]
    fn width_runs_cut_at_every_width_change() {
        assert_eq!(width_runs(&[8, 8, 5, 8, 8]), vec![0..2, 2..3, 3..5]);
        assert_eq!(width_runs(&[8, 8, 5, 5, 8]), vec![0..2, 2..4, 4..5]);
        assert_eq!(width_runs(&[8, 8]), vec![0..2]);
        assert!(width_runs(&[]).is_empty());
    }

    /// Under `Refuse` every stitch mode stops on different widths with the typed mismatch and
    /// produces nothing; pages are never rescaled silently.
    #[test]
    fn refuse_stops_every_mode_with_the_typed_mismatch() {
        let pages = vec![textured_image(400, 300, 9), textured_image(400, 200, 10), textured_image(200, 100, 11)];
        for mode in [StitchSplitMode::StitchOnly, StitchSplitMode::ManualCutPreview, StitchSplitMode::AutoCut, StitchSplitMode::HeterogeneousBottoms] {
            let (tx, _rx) = mpsc::channel();
            let Err(StitchFault::WidthMismatch(mismatch)) = stitch_split(named(pages.clone()), stitch_options(mode, 19_000), &tx) else {
                panic!("{mode:?}: different widths must be refused")
            };
            assert_eq!(mismatch.majority_width, 400, "{mode:?}");
            assert_eq!(mismatch.off_width, vec![OffWidthPage { index: 2, name: format_stitch_segment_name(2), width: 200 }], "{mode:?}");
        }
    }

    /// The batch entry (no dialog) returns the typed mismatch; its page list names the
    /// off-width pages, at most `WIDTH_MISMATCH_LISTED_PAGES` of them by name.
    #[test]
    fn sync_refuse_reports_the_mismatch_naming_the_pages() {
        let pages = vec![solid_image(400, 30, 255), solid_image(300, 30, 255), solid_image(400, 30, 255)];
        let Err(StitchSyncError::WidthMismatch { mismatch, log_message }) = run_stitch_split_sync(named(pages), stitch_options(StitchSplitMode::AutoCut, 19_000)) else {
            panic!("different widths must fail under Refuse")
        };
        let name = format_stitch_segment_name(1);
        assert_eq!(mismatch.off_width, vec![OffWidthPage { index: 1, name: name.clone(), width: 300 }]);
        assert_eq!(width_mismatch_page_list(&mismatch), tf!("launcher.new_project.stitch.width_mismatch_page_inline", name = name, width = 300));
        assert!(log_message.contains(&name) && log_message.contains("300"), "{log_message}");

        let many = WidthMismatch {
            off_width: (0..13).map(|index| OffWidthPage { index, name: format!("p{index}"), width: 1 }).collect(),
            ..mismatch
        };
        // Catalog-independent: the expected text is built from the same keys.
        let mut expected = (0..10)
            .map(|index| tf!("launcher.new_project.stitch.width_mismatch_page_inline", name = format!("p{index}"), width = 1))
            .collect::<Vec<_>>()
            .join(", ");
        expected.push_str(&tf!("launcher.new_project.stitch.width_mismatch_more_pages", count = 3));
        assert_eq!(width_mismatch_page_list(&many), expected);
    }

    /// The chapter part count is shared by segment height with at least one part each, summing
    /// to `max(parts, segments)`, deterministically (largest remainder, ties to the earlier one).
    #[test]
    fn parts_are_distributed_by_segment_height() {
        assert_eq!(distribute_parts(5, &[4000, 2000, 4000]), vec![2, 1, 2]);
        // A short lone segment stays one page; the rest goes to the long ones.
        assert_eq!(distribute_parts(10, &[9000, 500, 9000]), vec![5, 1, 4]);
        // Fewer parts than segments: one each.
        assert_eq!(distribute_parts(2, &[100, 100, 100]), vec![1, 1, 1]);
        assert_eq!(distribute_parts(7, &[0, 0]), vec![4, 3]);
        assert!(distribute_parts(3, &[]).is_empty());
        for (parts, heights) in [(9, vec![1u64, 2, 3, 4]), (100, vec![7, 13, 1, 999]), (4, vec![5, 5, 5, 5])] {
            let shares = distribute_parts(parts, &heights);
            assert_eq!(shares.iter().sum::<usize>(), parts.max(heights.len()), "{heights:?}");
            assert!(shares.iter().all(|&share| share >= 1));
        }
        let segments = |heights: &[u32]| heights.iter().map(|&height| WidthSegment { names: vec![String::new()], images: vec![solid_image(2, height, 0)] }).collect::<Vec<_>>();
        assert_eq!(segment_parts(None, &segments(&[10, 20])), vec![None, None]);
        assert_eq!(segment_parts(Some(6), &segments(&[30])), vec![Some(6)]);
        assert_eq!(segment_parts(Some(5), &segments(&[40, 20, 40])), vec![Some(2), Some(1), Some(2)]);
    }

    /// `Split` with a chapter part count: `[AA] [X] [AA]` with 5 parts gives 5 pages, not 5 per
    /// segment; the lone short X stays one page.
    #[test]
    fn split_auto_cut_shares_the_part_count_across_segments() {
        let a = |seed| bordered_strip(120, 1000, seed);
        let pages = vec![a(71), a(72), bordered_strip(90, 500, 73), a(74), a(75)];
        let mut options = with_policy(stitch_options(StitchSplitMode::AutoCut, 19_000), WidthMismatchPolicy::Split);
        options.parts = Some(5);
        let result = run_ok(pages, options);
        assert_eq!(result.len(), 5);
        assert_eq!(result.iter().filter(|part| part.width() == 90).count(), 1);
    }

    /// `Scale` resamples every page proportionally to the chosen width (aspect kept, nothing
    /// cropped) and then stitches as usual; a page already at the width is untouched.
    #[test]
    fn scale_resamples_proportionally_to_each_target() {
        let pages = vec![textured_image(300, 300, 21), textured_image(600, 100, 22), textured_image(300, 150, 23)];
        for (target, width, heights) in [
            (WidthTarget::MostCommon, 300, [300, 50, 150]),
            (WidthTarget::Widest, 600, [600, 100, 300]),
            (WidthTarget::Narrowest, 300, [300, 50, 150]),
        ] {
            let scaled = scale_to_width(pages.clone(), width);
            assert_eq!(scaled.iter().map(RgbaImage::dimensions).collect::<Vec<_>>(), heights.map(|height| (width, height)).to_vec(), "{target:?}");
            for (page, scaled_page) in pages.iter().zip(&scaled) {
                if page.width() == width {
                    assert!(page == scaled_page, "{target:?}: a page at the target width passes untouched");
                }
            }
            let result = run_ok(pages.clone(), with_policy(stitch_options(StitchSplitMode::StitchOnly, 19_000), WidthMismatchPolicy::Scale(target)));
            assert_eq!(result.len(), 1);
            assert_eq!(result[0].dimensions(), (width, heights.iter().sum()), "{target:?}");
            assert!(result[0] == expected_stack(&scaled), "{target:?}: tape is the stack of the scaled pages");
        }
    }

    /// `Split` + stitch only gives one tape per run of same-width pages, each the exact stack of
    /// its run: `A A X A A` -> `[AA] [X] [AA]`, `A A X X A` -> `[AA] [XX] [A]`.
    #[test]
    fn split_stitches_each_width_run_into_its_own_tape() {
        let a = |seed| textured_image(200, 100, seed);
        let x = |seed| textured_image(150, 80, seed);
        let options = with_policy(stitch_options(StitchSplitMode::StitchOnly, 19_000), WidthMismatchPolicy::Split);

        let pages = vec![a(31), a(32), x(33), a(34), a(35)];
        let result = run_ok(pages.clone(), options);
        assert_eq!(result.len(), 3);
        assert!(result[0] == expected_stack(&pages[0..2]));
        assert!(result[1] == pages[2]);
        assert!(result[2] == expected_stack(&pages[3..5]));

        let pages = vec![a(41), a(42), x(43), x(44), a(45)];
        let result = run_ok(pages.clone(), options);
        assert_eq!(result.len(), 3);
        assert!(result[0] == expected_stack(&pages[0..2]));
        assert!(result[1] == expected_stack(&pages[2..4]));
        assert!(result[2] == pages[4]);
    }

    /// `Split` + auto cut cuts each segment on its own and concatenates the parts in order: the
    /// parts of each width re-stack to exactly that segment's pages.
    #[test]
    fn split_auto_cut_processes_segments_independently() {
        let pages = vec![bordered_strip(120, 900, 51), bordered_strip(120, 900, 52), bordered_strip(90, 900, 53), bordered_strip(90, 900, 54)];
        let result = run_ok(pages.clone(), with_policy(stitch_options(StitchSplitMode::AutoCut, 1000), WidthMismatchPolicy::Split));
        let first = result.iter().take_while(|part| part.width() == 120).cloned().collect::<Vec<_>>();
        let second = result[first.len()..].to_vec();
        assert!(second.iter().all(|part| part.width() == 90), "segments stay in input order");
        assert!(expected_stack(&first) == expected_stack(&pages[0..2]));
        assert!(expected_stack(&second) == expected_stack(&pages[2..4]));
    }

    /// `Split` + manual-cut preview gives one tape per segment and puts each guide on its own
    /// segment's tape; the uneven-bottoms merge never merges across a width change.
    #[test]
    fn split_preview_and_uneven_merge_stay_inside_their_segment() {
        let pages = vec![bordered_strip(120, 900, 61), bordered_strip(120, 900, 62), bordered_strip(90, 900, 63), bordered_strip(90, 900, 64)];
        let (tx, _rx) = mpsc::channel();
        let options = with_policy(stitch_options(StitchSplitMode::ManualCutPreview, 1000), WidthMismatchPolicy::Split);
        let Ok(success) = stitch_split(named(pages), options, &tx) else { panic!("split preview succeeds") };
        assert_eq!(success.pages.len(), 2);
        assert!(success.cut_guides.iter().any(|guide| guide.page_index == 0));
        assert!(success.cut_guides.iter().any(|guide| guide.page_index == 1));
        assert!(success.cut_guides.iter().all(|guide| guide.page_index < 2));

        // Every page ends in a heterogeneous band, so within a width the merge never stops.
        let uneven = vec![image_with_heterogeneous_bottom(8, 12, 4), image_with_heterogeneous_bottom(8, 12, 4), image_with_heterogeneous_bottom(6, 12, 4)];
        let result = run_ok(uneven, with_policy(heterogeneous_options(), WidthMismatchPolicy::Split));
        assert_eq!(result.iter().map(RgbaImage::dimensions).collect::<Vec<_>>(), vec![(8, 24), (6, 12)]);
    }

    /// Automatic slicing cuts the plain tape: the parts together are the stacked pages, row for
    /// row (nothing lost or blended at the page seams).
    #[test]
    fn auto_cut_slices_the_plain_tape() {
        let pages = vec![bordered_strip(120, 900, 12), bordered_strip(120, 900, 13), bordered_strip(120, 900, 14)];
        let result = run_ok(pages.clone(), stitch_options(StitchSplitMode::AutoCut, 1000));
        assert!(result.len() >= 3, "a 2700-px tape with Hmax 1000 needs at least three parts");
        assert!(expected_stack(&result) == expected_stack(&pages), "parts must re-stack to the plain tape");
    }

    /// The uneven-bottoms merge stacks the run exactly: summed height, bit-exact rows (alpha too).
    #[test]
    fn heterogeneous_merge_stacks_exactly() {
        let first = textured_image(300, 500, 15);
        // Textured with a flat white bottom band: the run ends after this page.
        let texture = textured_image(300, 400, 16);
        let second = RgbaImage::from_fn(300, 400, |x, y| if y >= 380 { Rgba([255, 255, 255, 255]) } else { *texture.get_pixel(x, y) });
        let third = solid_image(300, 50, 255);
        let result = run_ok(vec![first.clone(), second.clone(), third.clone()], heterogeneous_options());
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].dimensions(), (300, 900));
        assert!(result[0] == expected_stack(&[first, second]));
        assert!(result[1] == third);
    }

    #[test]
    fn concat_vertical_rejects_width_mismatch_and_empty_input() {
        assert!(concat_vertical(&[], |_| {}).is_none());
        assert!(stack_vertical(&solid_image(4, 2, 0), &solid_image(5, 2, 0)).is_none());
        let Some(stacked) = stack_vertical(&solid_image(4, 2, 0), &solid_image(4, 3, 9)) else { panic!("same width stacks") };
        assert_eq!(stacked.dimensions(), (4, 5));
    }

    /// A segment whose width times `Hmax` exceeds the page area is no longer refused: its cut
    /// height is lowered to the tallest valid page for its width, in every stitch mode.
    #[test]
    fn wide_segment_gets_a_lower_cut_height_instead_of_a_refusal() {
        for mode in [StitchSplitMode::StitchOnly, StitchSplitMode::AutoCut, StitchSplitMode::ManualCutPreview, StitchSplitMode::HeterogeneousBottoms] {
            let (tx, _rx) = mpsc::channel();
            let images = vec![StitchInputImage { name: "001.png".to_string(), image: solid_image(4_000, 4, 255) }];
            // 4000 x 65535 = 262 M pixels: the old pre-check refused this ribbon.
            let result = stitch_split(images, stitch_options(mode, 65_535), &tx);
            assert!(result.is_ok(), "{mode:?}: a 4000-px-wide ribbon is not refused");
        }
        let cut_height = |width, hmax| match segment_cut_height(width, hmax) {
            Ok(height) => height,
            Err(err) => panic!("width {width} is cuttable: {err:?}"),
        };
        assert_eq!(cut_height(4_000, 65_535), 50_000);
        assert_eq!(cut_height(20_000, 10_001), 10_000);
        assert_eq!(cut_height(800, 19_000), 19_000, "a narrow page keeps the user's Hmax");
    }

    /// A segment wider than the page side limit is refused before any work, in every mode, with
    /// the dedicated "cannot be fixed by cutting" message.
    #[test]
    fn stitch_refuses_a_segment_wider_than_the_side_limit() {
        let side = ms_page_ops::page_decode::MAX_PAGE_SIDE_PX;
        let width = side + 1;
        let expected = tf!("launcher.new_project.stitch.page_too_wide_error", width = width, max_side = side);
        for mode in [StitchSplitMode::StitchOnly, StitchSplitMode::AutoCut, StitchSplitMode::HeterogeneousBottoms] {
            let (tx, _rx) = mpsc::channel();
            let images = vec![StitchInputImage { name: "001.png".to_string(), image: solid_image(width, 2, 255) }];
            let Err(StitchFault::Failed(err)) = stitch_split(images, stitch_options(mode, 1_000), &tx) else { panic!("{mode:?}: too wide") };
            assert_eq!(err.user_message, expected, "{mode:?}");
        }
    }

    /// The tallest valid page is `min(side, area / width)`; no height fits a zero or too wide page.
    #[test]
    fn max_page_height_follows_the_width() {
        assert_eq!(max_page_height_for_width(1), Some(65_535));
        assert_eq!(max_page_height_for_width(3_051), Some(65_535));
        assert_eq!(max_page_height_for_width(3_052), Some(65_530));
        assert_eq!(max_page_height_for_width(4_000), Some(50_000));
        assert_eq!(max_page_height_for_width(20_000), Some(10_000));
        assert_eq!(max_page_height_for_width(65_535), Some(3_051));
        assert_eq!(max_page_height_for_width(65_536), None);
        assert_eq!(max_page_height_for_width(0), None);
        for width in [1, 777, 3_052, 4_000, 65_535] {
            let Some(height) = max_page_height_for_width(width) else { panic!("{width} has a height") };
            assert!(ms_page_ops::page_decode::check_page_size(width, height).is_ok(), "{width}x{height} is valid");
            assert!(ms_page_ops::page_decode::check_page_size(width, height + 1).is_err(), "{width}x{} is not", height + 1);
        }
    }

    /// Valid, cuttable (too tall / too large, width inside the side limit) and uncuttable (too
    /// wide, or a zero side) pages are told apart.
    #[test]
    fn classify_page_size_separates_cuttable_from_too_wide() {
        assert_eq!(classify_page_size(800, 20_000), PageFit::Valid);
        assert_eq!(classify_page_size(800, 70_000), PageFit::Cuttable);
        assert_eq!(classify_page_size(4_000, 60_000), PageFit::Cuttable);
        assert_eq!(classify_page_size(70_000, 10), PageFit::Uncuttable);
        assert_eq!(classify_page_size(800, 0), PageFit::Uncuttable);
        assert_eq!(classify_page_size(0, 800), PageFit::Uncuttable);
    }

    fn band() -> CutBandSettings {
        CutBandSettings { band_rows: 4, tolerance: 15, search_radius: 50, prefer_up_first: true }
    }

    /// `image` with rows `rows` painted flat white (a uniform band).
    fn with_white_rows(mut image: RgbaImage, rows: Range<u32>) -> RgbaImage {
        for y in rows {
            for x in 0..image.width() {
                image.put_pixel(x, y, Rgba([255, 255, 255, 255]));
            }
        }
        image
    }

    /// Plans single-page cuts with the injected `max_height`, checks the cut list's shape, every
    /// piece's height (the last included) and exact pixel conservation, and returns the pieces.
    fn planned_pieces(image: &RgbaImage, max_height: usize) -> Vec<RgbaImage> {
        let cuts = plan_cuts(std::slice::from_ref(image), None, max_height, band());
        assert_eq!(cuts.first(), Some(&0));
        assert_eq!(cuts.last().copied(), usize::try_from(image.height()).ok());
        assert!(cuts.windows(2).all(|pair| pair[0] < pair[1]), "strictly increasing: {cuts:?}");
        let pieces = match split_tape_by_cuts(image, &cuts) {
            Ok(pieces) => pieces,
            Err(err) => panic!("split: {err}"),
        };
        for piece in &pieces {
            assert!(usize::try_from(piece.height()).is_ok_and(|height| height <= max_height), "piece {} > {max_height}: {cuts:?}", piece.height());
        }
        assert!(expected_stack(&pieces) == *image, "pieces must stack back to the source exactly");
        pieces
    }

    /// No uniform row anywhere: the planner still bounds every piece (hard cuts), the last too.
    #[test]
    fn planner_bounds_every_piece_with_hard_cuts() {
        let image = textured_image(64, 1_000, 81);
        let pieces = planned_pieces(&image, 300);
        assert_eq!(pieces.len(), 4, "the fewest pieces that fit");
        for max_height in [1, 7, 333, 999, 1_000, 5_000] {
            planned_pieces(&image, max_height);
        }
    }

    /// A uniform band inside the allowed window is preferred over a cut in textured content.
    #[test]
    fn planner_prefers_a_uniform_band_inside_the_window() {
        let image = with_white_rows(textured_image(64, 1_000, 82), 400..420);
        let pieces = planned_pieces(&image, 600);
        assert_eq!(pieces.len(), 2);
        assert!((400..420).contains(&pieces[0].height()), "cut lands in the white band: {}", pieces[0].height());
    }

    /// The final cap splits a span too tall for one piece inside the window where both parts fit:
    /// at the uniform band nearest the balanced position, else at the balanced position itself.
    #[test]
    fn cap_pass_prefers_a_uniform_band_inside_the_window() {
        let cap = |image: &RgbaImage| cap_cut_spans(&[0, 1_000], &analyze_uniform_bands(std::slice::from_ref(image), 15), 600, band());
        // The band at 300 would leave 700 rows below (over 600): not eligible, hard cut at 500.
        assert_eq!(cap(&with_white_rows(textured_image(64, 1_000, 83), 300..310)), vec![0, 500, 1_000]);
        // Rows 450..460 are white: the nearest 4-row band start above 500 is 456.
        assert_eq!(cap(&with_white_rows(textured_image(64, 1_000, 84), 450..460)), vec![0, 456, 1_000]);
        // Unsorted, duplicated and out-of-range cuts are normalized first.
        let image = textured_image(64, 1_000, 86);
        let bands = analyze_uniform_bands(std::slice::from_ref(&image), 15);
        assert_eq!(cap_cut_spans(&[700, 0, 400, 400, 5_000], &bands, 600, band()), vec![0, 400, 700, 1_000]);
    }

    /// The real limit: a 1-px-wide page 65536 rows tall (valid up to 65535) is cut into valid
    /// pages that stack back to it; the worker entry names the pieces and returns the source.
    #[test]
    fn oversized_page_is_cut_into_valid_pages() {
        let height = ms_page_ops::page_decode::MAX_PAGE_SIDE_PX + 1;
        let image = Arc::new(RgbaImage::from_fn(1, height, |_, y| Rgba([u8::try_from(y % 251).unwrap_or(0), 0, 0, 255])));
        let pieces = match cut_oversized_page(&image, band()) {
            Ok(pieces) => pieces,
            Err(err) => panic!("cuttable: {err:?}"),
        };
        assert!(pieces.len() >= 2);
        assert!(pieces.iter().all(|piece| ms_page_ops::page_decode::check_page_size(piece.width(), piece.height()).is_ok()));
        assert!(expected_stack(&pieces) == *image);

        let (tx, _rx) = mpsc::channel();
        let input = OversizedPageInput { index: 3, name: "long.png".to_string(), image: Arc::clone(&image) };
        let result = match cut_oversized_pages(vec![input], band(), &tx) {
            Ok(result) => result,
            Err(err) => panic!("worker cut: {err:?}"),
        };
        assert_eq!(result.cuts.len(), 1);
        let cut = &result.cuts[0];
        assert_eq!(cut.index, 3);
        assert!(Arc::ptr_eq(&cut.source, &image));
        assert_eq!(cut.pieces.len(), pieces.len());
        assert_eq!(cut.pieces[0].name, "long_001.png");

        let wide = RgbaImage::new(ms_page_ops::page_decode::MAX_PAGE_SIDE_PX + 1, 1);
        assert!(cut_oversized_page(&wide, band()).is_err(), "too wide: cutting cannot fix it");
    }

    /// AutoCut never leaves a last piece above `Hmax`: here the cheap white band pulls the greedy
    /// cut up to ~640, which left a 1350-row last piece before the final cap.
    #[test]
    fn auto_cut_caps_the_last_piece() {
        let page = with_white_rows(textured_image(64, 1_990, 85), 560..640);
        let result = run_ok(vec![page.clone()], stitch_options(StitchSplitMode::AutoCut, 1_000));
        assert!(result.iter().all(|piece| piece.height() <= 1_000), "{:?}", result.iter().map(RgbaImage::height).collect::<Vec<_>>());
        assert!(expected_stack(&result) == page);
    }

    #[test]
    fn bottom_heterogeneous_detection_uses_uniform_band_settings() {
        let uniform = solid_image(8, 12, 255);
        let heterogeneous = image_with_heterogeneous_bottom(8, 12, 4);

        assert!(!bottom_is_heterogeneous_cut_area(&uniform, 4, 15));
        assert!(bottom_is_heterogeneous_cut_area(&heterogeneous, 4, 15));
    }

    #[test]
    fn heterogeneous_mode_merges_until_bottom_becomes_uniform() {
        let images = vec![
            StitchInputImage {
                name: "001.png".to_string(),
                image: image_with_heterogeneous_bottom(8, 12, 4),
            },
            StitchInputImage {
                name: "002.png".to_string(),
                image: solid_image(8, 12, 255),
            },
            StitchInputImage {
                name: "003.png".to_string(),
                image: solid_image(8, 12, 255),
            },
        ];

        let result = match run_stitch_split_sync(images, heterogeneous_options()) {
            Ok(result) => result,
            Err(err) => panic!("heterogeneous stitching should succeed: {err:?}"),
        };

        assert_eq!(result.len(), 2);
        assert_eq!(result[0].height(), 24);
        assert_eq!(result[1].height(), 12);
    }
}
