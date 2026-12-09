/*
File: crates/ms-canvas/src/image_bubble_preview.rs

Purpose:
The image-bubble preview pipeline: which image a bubble's preview shows, its background decode,
and the per-bubble preview state the aside layout and draw passes read.

Main responsibilities:
- `preview_spec`: the pure (no I/O) description of a bubble's preview source — a crop of a source
  page or an external image file — plus its cache key;
- `ImageBubblePreviews`: GUI-side state per bubble id (loading / ready / failed, the in-flight job,
  the external file fingerprint) and the non-blocking `poll` that uploads finished images;
- the lazily spawned preview worker: path resolution, file fingerprint, decode, crop and the
  downscale to a long side of at most `IMAGE_BUBBLE_PREVIEW_MAX_SIDE` (capped at the backend's
  `max_texture_side`), so the GUI uploads ONE bounded texture.

Key structures:
- `PreviewSpec` / `PreviewSource`: what to show; `PreviewShown`: what the draw pass shows.
- `PreviewJob` / `PreviewOutcome`: one worker job and its answer (`run_preview_job`, pure over
  the filesystem, unit-tested directly).

Notes:
- The GUI thread performs NO file I/O here: no decode, no `fs::metadata`, no `exists()`. The
  worker decodes both the source page and an external image through
  `ms_page_ops::page_decode::open_page_image` (page limits; an oversized file fails the preview
  with `ms_project::page_too_large_message`).
  The external file's path resolution (unsaved over committed) and its `len:mtime` fingerprint are
  computed by the worker; an external preview is revalidated at most once per
  `IMAGE_BUBBLE_META_THROTTLE`, and the worker answers `Unchanged` when the fingerprint matches.
- Dedupe and staleness: a bubble has at most one awaited job (`inflight`); a request for the key
  already requested sends nothing, a new key supersedes the old job, and a result whose job id is
  not the awaited one (or whose bubble is gone) is dropped. The worker coalesces queued requests to
  the latest per bubble.
- While a new key loads, the previous ready texture stays shown (no flicker on a crop edit).
- `size_px` of a ready preview is the SOURCE (crop) size in pixels; the texture may be smaller.
  `image_bubble_preview_size` lays out from `size_px`, so the on-screen size does not depend on
  the downscale.
- The worker thread is detached: dropping `ImageBubblePreviews` drops the request sender, the
  worker ends after its current job, and no GUI-thread code ever joins it.
- A worker that dies (a decoder panic) is never fed the same jobs again: `poll` marks every bubble
  still awaiting it `Failed`, logged; only a new key spawns a fresh worker.
- The downscale size is the owner's `ms_widgets::tiled_image::fit_within`.
*/

use eframe::egui;
use egui::TextureHandle;
use image::RgbaImage;
use ms_log::runtime_log;
use ms_project::{Bubble, ProjectData};
use ms_thread as thread;
use ms_widgets::tiled_image::fit_within;
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
// UNIX_EPOCH is only used to diff a `std::fs` mtime (std SystemTime), so it stays std.
use std::time::UNIX_EPOCH;
use web_time::{Duration, Instant};

/// Longest side, in pixels, of an uploaded image-bubble preview texture. The preview is shown in
/// a small fixed box and never edited, so it is downscaled rather than tiled; the GUI caps it
/// further at the backend's `max_texture_side`.
pub(crate) const IMAGE_BUBBLE_PREVIEW_MAX_SIDE: usize = 2048;

/// How often a ready (or failed) external-file preview is revalidated by the worker (path
/// resolution + `len:mtime` fingerprint). An external file edit is picked up within this window.
const IMAGE_BUBBLE_META_THROTTLE: Duration = Duration::from_secs(1);

/// Where a preview's pixels come from. Built on the GUI thread without I/O.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PreviewSource {
    /// A crop of a source page; `rect` is `[x1, y1, x2, y2]` in normalized page UV (ordered,
    /// clamped to `[0, 1]`).
    PageCrop { page_path: PathBuf, rect: [f32; 4] },
    /// An external image file; `raw_path` is resolved by the worker (absolute as is, else the
    /// unsaved tree over the committed chapter).
    External { raw_path: String, unsaved_dir: PathBuf, project_dir: PathBuf },
}

/// A bubble's preview request: its cache key plus either a source to decode or an error known
/// without I/O (no image chosen, the crop page does not exist).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PreviewSpec {
    /// Decode `source` on the worker.
    Source { key: String, source: PreviewSource },
    /// Show `error` at once; no job is sent.
    Invalid { key: String, error: String },
}

impl PreviewSpec {
    fn key(&self) -> &str {
        match self {
            Self::Source { key, .. } | Self::Invalid { key, .. } => key,
        }
    }
}

/// What the draw pass shows for a bubble.
pub(crate) enum PreviewShown {
    /// The first job of this bubble has not answered yet; nothing is drawn.
    Loading,
    /// One bounded texture; `size_px` is the source (crop) size in pixels, not the texture size.
    Ready { texture: TextureHandle, size_px: [usize; 2] },
    /// The preview could not be produced; `error` is the localized message drawn in its place.
    Failed { error: String },
}

/// One worker job: what to decode and the bound of the produced image.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PreviewJob {
    pub(crate) source: PreviewSource,
    /// Longest side (>= 1) of the produced image, chosen on the GUI thread.
    pub(crate) max_side: usize,
    /// External revalidation only: the fingerprint the GUI already shows. The worker answers
    /// `Unchanged` without decoding when the file still has it.
    pub(crate) known_fingerprint: Option<String>,
}

/// The worker's answer to one `PreviewJob`.
pub(crate) enum PreviewOutcome {
    /// Decoded; `image` has no side above the job's `max_side`; `source_size_px` is the size
    /// before the downscale. `fingerprint` is set for external sources.
    Ready { image: egui::ColorImage, source_size_px: [usize; 2], fingerprint: Option<String> },
    /// Revalidation: the external file still has the known fingerprint.
    Unchanged,
    /// Decode failed; `error` is the localized message. `fingerprint` is set for external sources
    /// so a later fix of the file is noticed by revalidation.
    Failed { error: String, fingerprint: Option<String> },
}

/// A request sent to the worker.
struct PreviewRequest {
    bid: i64,
    job_id: u64,
    job: PreviewJob,
    /// Repainted after the answer is queued, so the GUI polls it promptly.
    ctx: egui::Context,
}

/// A worker answer, matched by `(bid, job_id)` against the awaited job.
struct PreviewResult {
    bid: i64,
    job_id: u64,
    outcome: PreviewOutcome,
}

/// Per-bubble GUI state.
struct PreviewEntry {
    /// Key of the most recently requested preview (what the bubble should show).
    key: String,
    /// The source behind `key`; `None` for an `Invalid` spec and after the worker died on it
    /// (`ImageBubblePreviews::worker_lost`). Kept for revalidation.
    source: Option<PreviewSource>,
    shown: PreviewShown,
    /// Job id whose answer is awaited; any other answer for this bubble is stale.
    inflight: Option<u64>,
    /// External only: the fingerprint of the file behind `shown`, from the worker.
    fingerprint: Option<String>,
    /// When the last job for this entry was sent (revalidation throttle).
    requested_at: Instant,
}

/// Channel ends of the running worker.
struct PreviewWorker {
    tx: Sender<PreviewRequest>,
    rx: Receiver<PreviewResult>,
}

/// GUI-side image-bubble preview state of one `CanvasView`. Every method is non-blocking and does
/// no file I/O; decoding happens on the worker, spawned on the first request.
#[derive(Default)]
pub(crate) struct ImageBubblePreviews {
    entries: HashMap<i64, PreviewEntry>,
    next_job_id: u64,
    worker: Option<PreviewWorker>,
}

impl ImageBubblePreviews {
    /// What the draw pass shows for `bid`; `None` before the bubble's first `ensure`.
    pub(crate) fn shown(&self, bid: i64) -> Option<&PreviewShown> {
        self.entries.get(&bid).map(|entry| &entry.shown)
    }

    /// Drops the bubble's state (a later answer for it is then discarded as stale).
    pub(crate) fn remove(&mut self, bid: i64) {
        self.entries.remove(&bid);
    }

    /// Applies every finished worker answer: a ready image becomes one texture (already bounded by
    /// the worker), a failure its message, a stale answer is dropped. Non-blocking.
    ///
    /// A dead worker (a panic in a decoder) is forgotten, so the next NEW key spawns a fresh one;
    /// after the answers it delivered are applied, every bubble still awaiting a job is marked
    /// `Failed` (`worker_lost`) instead of re-sending it: the job that killed the worker is one of
    /// them, and re-sending it would only kill the next worker.
    pub(crate) fn poll(&mut self, ctx: &egui::Context) {
        let Some(worker) = self.worker.as_ref() else {
            return;
        };
        let mut results = Vec::new();
        let mut disconnected = false;
        loop {
            match worker.rx.try_recv() {
                Ok(result) => results.push(result),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        // Answers queued before the disconnect are real: applied first, so their bubbles are not
        // failed below.
        for result in results {
            self.apply_result(ctx, result);
        }
        if disconnected {
            self.worker = None;
            self.worker_lost();
        }
    }

    /// Marks every bubble still awaiting an answer of the dead worker `Failed` (the existing
    /// failure text) and logs which. Its key stays, so `ensure` with the same key sends nothing;
    /// its source is dropped, so an external file is not revalidated either (a second decode of
    /// that file would kill the next worker too). A new key (a crop or path edit) requests afresh.
    /// The culprit cannot be told apart from the jobs queued behind it, so all of them fail.
    fn worker_lost(&mut self) {
        let mut failed = Vec::new();
        for (bid, entry) in self.entries.iter_mut().filter(|(_, entry)| entry.inflight.is_some()) {
            entry.inflight = None;
            entry.source = None;
            entry.shown = PreviewShown::Failed {
                error: tf!("canvas.image_bubble.open_error", path = entry.key, err = t!("canvas.image_bubble.worker_stopped_detail")),
            };
            failed.push(format!("{bid}={}", entry.key));
        }
        failed.sort();
        runtime_log::log_error(format!(
            "[canvas::image_bubble_preview] preview worker stopped unexpectedly (a decoder panic); the awaited previews are marked failed and not re-sent: {}",
            if failed.is_empty() { "none".to_string() } else { failed.join(", ") }
        ));
    }

    /// Makes sure `bid`'s preview for `spec` is shown or requested. A spec whose key is already
    /// requested sends nothing, except the throttled revalidation of an external file. `max_side`
    /// bounds the produced image (callers pass `tile_side_for(ctx, IMAGE_BUBBLE_PREVIEW_MAX_SIDE)`).
    pub(crate) fn ensure(
        &mut self,
        ctx: &egui::Context,
        bid: i64,
        spec: PreviewSpec,
        max_side: usize,
        now: Instant,
    ) {
        if let Some(entry) = self.entries.get(&bid)
            && entry.key == spec.key()
        {
            let revalidate = entry.inflight.is_none()
                && matches!(entry.source, Some(PreviewSource::External { .. }))
                && now.duration_since(entry.requested_at) >= IMAGE_BUBBLE_META_THROTTLE;
            if revalidate && let Some(source) = entry.source.clone() {
                let job = PreviewJob { source, max_side, known_fingerprint: entry.fingerprint.clone() };
                self.send_job(ctx, bid, job, now);
            }
            return;
        }
        match spec {
            PreviewSpec::Invalid { key, error } => {
                self.entries.insert(
                    bid,
                    PreviewEntry {
                        key,
                        source: None,
                        shown: PreviewShown::Failed { error },
                        inflight: None,
                        fingerprint: None,
                        requested_at: now,
                    },
                );
            }
            PreviewSpec::Source { key, source } => {
                // Keep the previous ready texture on screen while the new key loads.
                let previous = self.entries.remove(&bid);
                let shown = match previous {
                    Some(PreviewEntry { shown: shown @ PreviewShown::Ready { .. }, .. }) => shown,
                    Some(_) | None => PreviewShown::Loading,
                };
                self.entries.insert(
                    bid,
                    PreviewEntry {
                        key,
                        source: Some(source.clone()),
                        shown,
                        inflight: None,
                        fingerprint: None,
                        requested_at: now,
                    },
                );
                let job = PreviewJob { source, max_side, known_fingerprint: None };
                self.send_job(ctx, bid, job, now);
            }
        }
    }

    /// Sends `job` for `bid` (spawning the worker if needed) and records it as the awaited one.
    fn send_job(&mut self, ctx: &egui::Context, bid: i64, job: PreviewJob, now: Instant) {
        let job_id = self.next_job_id;
        self.next_job_id = self.next_job_id.wrapping_add(1);
        let request = PreviewRequest { bid, job_id, job, ctx: ctx.clone() };
        let sent = match self.worker_sender() {
            Ok(tx) => match tx.send(request) {
                Ok(()) => Ok(()),
                Err(mpsc::SendError(request)) => {
                    // The worker died between polls: respawn once and retry.
                    self.worker = None;
                    match self.worker_sender() {
                        Ok(tx) => tx.send(request).map_err(|_| "preview worker exited right after spawn".to_string()),
                        Err(error) => Err(error),
                    }
                }
            },
            Err(error) => Err(error),
        };
        let Some(entry) = self.entries.get_mut(&bid) else {
            return;
        };
        entry.requested_at = now;
        match sent {
            Ok(()) => entry.inflight = Some(job_id),
            Err(error) => {
                runtime_log::log_error(format!(
                    "[canvas::image_bubble_preview] could not start the preview worker: bubble={bid} key={} error={error}",
                    entry.key
                ));
                entry.inflight = None;
                entry.shown = PreviewShown::Failed {
                    error: tf!("canvas.image_bubble.open_error", path = entry.key, err = error),
                };
            }
        }
    }

    /// The running worker's request sender, spawning the worker first if there is none.
    fn worker_sender(&mut self) -> Result<&Sender<PreviewRequest>, String> {
        if self.worker.is_none() {
            self.worker = Some(spawn_preview_worker().map_err(|error| error.to_string())?);
        }
        match self.worker.as_ref() {
            Some(worker) => Ok(&worker.tx),
            None => Err("preview worker missing after spawn".to_string()),
        }
    }

    /// Applies one answer if it is the awaited job of a live bubble; drops it otherwise.
    fn apply_result(&mut self, ctx: &egui::Context, result: PreviewResult) {
        let Some(entry) = self.entries.get_mut(&result.bid) else {
            return;
        };
        if entry.inflight != Some(result.job_id) {
            return;
        }
        entry.inflight = None;
        match result.outcome {
            PreviewOutcome::Ready { image, source_size_px, fingerprint } => {
                let name = format!("image-bubble-preview-{}-{}", result.bid, entry.key);
                let texture = ctx.load_texture(name, image, egui::TextureOptions::LINEAR);
                entry.shown = PreviewShown::Ready { texture, size_px: source_size_px };
                entry.fingerprint = fingerprint;
            }
            PreviewOutcome::Unchanged => {}
            PreviewOutcome::Failed { error, fingerprint } => {
                entry.shown = PreviewShown::Failed { error };
                entry.fingerprint = fingerprint;
            }
        }
    }

    /// Test door: state wired to channel ends the test holds instead of a real worker.
    #[cfg(test)]
    fn with_test_channels() -> (Self, Receiver<PreviewRequest>, Sender<PreviewResult>) {
        let (tx_req, rx_req) = mpsc::channel();
        let (tx_res, rx_res) = mpsc::channel();
        let previews = Self { entries: HashMap::new(), next_job_id: 0, worker: Some(PreviewWorker { tx: tx_req, rx: rx_res }) };
        (previews, rx_req, tx_res)
    }
}

/// Builds the preview spec of image bubble `bubble`. Pure: reads only `project` / `bubble` in
/// memory. `crop_override` is the live runtime crop rect of a page-crop bubble (so the preview
/// tracks rect edits before they are flushed); otherwise the persisted `crop_rect` is used.
///
/// Keys: `crop:{page_idx}:{rect}` for page crops, `external:{raw_path}` for external files (the
/// file's own changes are detected by the worker's fingerprint, not by the key).
pub(crate) fn preview_spec(project: &ProjectData, bubble: &Bubble, crop_override: Option<[f32; 4]>) -> PreviewSpec {
    let source_type = bubble
        .extra
        .get("image_source_type")
        .and_then(Value::as_str)
        .unwrap_or("external");
    if source_type == "page_crop" {
        let page_idx_raw = bubble
            .extra
            .get("crop_page_idx")
            .and_then(Value::as_u64)
            .unwrap_or(u64::try_from(bubble.img_idx).unwrap_or(u64::MAX));
        let rect_text = crop_override.map_or_else(
            || {
                bubble
                    .extra
                    .get("crop_rect")
                    .map_or_else(String::new, Value::to_string)
            },
            |rect| format!("{rect:?}"),
        );
        let key = format!("crop:{page_idx_raw}:{rect_text}");
        let page_idx = bubble
            .extra
            .get("crop_page_idx")
            .and_then(Value::as_u64)
            .and_then(|raw| usize::try_from(raw).ok())
            .unwrap_or(bubble.img_idx);
        let Some(page) = project.pages.iter().find(|page| page.idx == page_idx) else {
            let error = tf!("canvas.image_bubble.crop_page_not_found", page_idx = page_idx + 1);
            return PreviewSpec::Invalid { key, error };
        };
        let rect = crop_override.unwrap_or_else(|| image_bubble_crop_rect(bubble));
        return PreviewSpec::Source { key, source: PreviewSource::PageCrop { page_path: page.path.clone(), rect } };
    }
    let raw_path = bubble
        .extra
        .get("image_path")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let key = format!("external:{raw_path}");
    if raw_path.trim().is_empty() {
        return PreviewSpec::Invalid { key, error: t!("canvas.image_bubble.no_image").to_string() };
    }
    PreviewSpec::Source {
        key,
        source: PreviewSource::External {
            raw_path: raw_path.to_string(),
            unsaved_dir: project.paths.unsaved_dir.clone(),
            project_dir: project.project_dir.clone(),
        },
    }
}

/// The persisted crop rect of a page-crop bubble (`extra.crop_rect`), or a 0.1-UV square around
/// the anchor when absent; ordered and clamped to `[0, 1]`.
fn image_bubble_crop_rect(bubble: &Bubble) -> [f32; 4] {
    let mut rect = [
        bubble.img_u - 0.05,
        bubble.img_v - 0.05,
        bubble.img_u + 0.05,
        bubble.img_v + 0.05,
    ];
    if let Some(items) = bubble.extra.get("crop_rect").and_then(Value::as_array)
        && items.len() == 4
    {
        for (idx, item) in items.iter().enumerate() {
            if let Some(value) = item.as_f64() {
                // Normalized UV in [0, 1]: f64 -> f32 narrowing loses only sub-pixel precision.
                rect[idx] = value as f32;
            }
        }
    }
    [
        rect[0].min(rect[2]).clamp(0.0, 1.0),
        rect[1].min(rect[3]).clamp(0.0, 1.0),
        rect[0].max(rect[2]).clamp(0.0, 1.0),
        rect[1].max(rect[3]).clamp(0.0, 1.0),
    ]
}

/// Spawns the detached preview worker (see the file header for its lifetime).
fn spawn_preview_worker() -> std::io::Result<PreviewWorker> {
    let (tx_req, rx_req) = mpsc::channel::<PreviewRequest>();
    let (tx_res, rx_res) = mpsc::channel::<PreviewResult>();
    let handle = thread::Builder::new()
        .name("canvas-image-bubble-preview".to_string())
        .spawn(move || preview_worker_loop(&rx_req, &tx_res))?;
    // Detached on purpose: the loop ends when the request sender is dropped, after at most one
    // decode; joining would block the dropping (possibly GUI) thread on that decode.
    drop(handle);
    runtime_log::log_info("[canvas::image_bubble_preview] preview worker started");
    Ok(PreviewWorker { tx: tx_req, rx: rx_res })
}

/// Worker body: takes every queued request, keeps the latest per bubble, answers each.
fn preview_worker_loop(rx: &Receiver<PreviewRequest>, tx: &Sender<PreviewResult>) {
    while let Ok(first) = rx.recv() {
        let mut batch = vec![first];
        // Drain what is queued now; `Empty` and `Disconnected` both end the drain (a disconnect
        // ends the loop at the next `recv`, after this batch).
        while let Ok(next) = rx.try_recv() {
            batch.push(next);
        }
        for request in coalesce_latest_per_bubble(batch) {
            let outcome = run_preview_job(&request.job);
            if let PreviewOutcome::Failed { error, .. } = &outcome {
                runtime_log::log_warn(format!(
                    "[canvas::image_bubble_preview] preview failed: bubble={} source={:?} error={error}",
                    request.bid, request.job.source
                ));
            }
            if tx.send(PreviewResult { bid: request.bid, job_id: request.job_id, outcome }).is_err() {
                // The canvas was dropped; nobody waits for further answers.
                return;
            }
            request.ctx.request_repaint();
        }
    }
}

/// Keeps only the last request of each bubble, in first-seen bubble order. Older requests of a
/// bubble are superseded by the GUI anyway (it awaits only the newest job id).
fn coalesce_latest_per_bubble(batch: Vec<PreviewRequest>) -> Vec<PreviewRequest> {
    let mut latest: Vec<PreviewRequest> = Vec::with_capacity(batch.len());
    for request in batch {
        if let Some(slot) = latest.iter_mut().find(|kept| kept.bid == request.bid) {
            *slot = request;
        } else {
            latest.push(request);
        }
    }
    latest
}

/// Runs one job: resolve and fingerprint (external), decode, crop, downscale. Blocking file I/O;
/// worker threads only.
pub(crate) fn run_preview_job(job: &PreviewJob) -> PreviewOutcome {
    match &job.source {
        PreviewSource::PageCrop { page_path, rect } => match decode_page_crop(page_path, *rect, job.max_side) {
            Ok((image, source_size_px)) => PreviewOutcome::Ready { image, source_size_px, fingerprint: None },
            Err(error) => PreviewOutcome::Failed { error, fingerprint: None },
        },
        PreviewSource::External { raw_path, unsaved_dir, project_dir } => {
            let path = resolve_image_bubble_path(raw_path, unsaved_dir, project_dir);
            let fingerprint = format!("{}|{}", path.display(), file_fingerprint(&path));
            if job.known_fingerprint.as_deref() == Some(fingerprint.as_str()) {
                return PreviewOutcome::Unchanged;
            }
            // An external image can be page-sized: decoded under the page limits.
            let decoded = ms_page_ops::page_decode::open_page_image(&path)
                .map_err(|err| match err {
                    ms_page_ops::page_decode::PageDecodeError::TooLarge(size) => {
                        ms_log::runtime_log::log_warn(format!("[canvas::image_bubble] external image {} refused by the page limits: {size}", path.display()));
                        ms_project::page_too_large_message(&path, size)
                    }
                    other @ (ms_page_ops::page_decode::PageDecodeError::Io(_) | ms_page_ops::page_decode::PageDecodeError::Image(_)) => tf!("canvas.image_bubble.open_error", path = path.display(), err = other),
                })
                .and_then(|image| bounded_color_image(&image.to_rgba8(), job.max_side));
            match decoded {
                Ok((image, source_size_px)) => PreviewOutcome::Ready { image, source_size_px, fingerprint: Some(fingerprint) },
                Err(error) => PreviewOutcome::Failed { error, fingerprint: Some(fingerprint) },
            }
        }
    }
}

/// Decodes `page_path`, crops the normalized `rect` (at least 1 px per side) and bounds it.
fn decode_page_crop(page_path: &Path, rect: [f32; 4], max_side: usize) -> Result<(egui::ColorImage, [usize; 2]), String> {
    let source = ms_page_ops::page_decode::open_page_image(page_path)
        .map_err(|err| match err {
            ms_page_ops::page_decode::PageDecodeError::TooLarge(size) => {
                ms_log::runtime_log::log_warn(format!("[canvas::image_bubble] page {} refused by the page limits: {size}", page_path.display()));
                ms_project::page_too_large_message(page_path, size)
            }
            other @ (ms_page_ops::page_decode::PageDecodeError::Io(_) | ms_page_ops::page_decode::PageDecodeError::Image(_)) => tf!("canvas.image_bubble.open_page_error", page = page_path.display(), err = other),
        })?
        .to_rgba8();
    let width = source.width().max(1);
    let height = source.height().max(1);
    let x1 = uv_floor_px(rect[0], width);
    let y1 = uv_floor_px(rect[1], height);
    let x2 = uv_ceil_px(rect[2], width).max(x1 + 1);
    let y2 = uv_ceil_px(rect[3], height).max(y1 + 1);
    let cropped = image::imageops::crop_imm(&source, x1, y1, x2 - x1, y2 - y1).to_image();
    bounded_color_image(&cropped, max_side)
}

/// `floor(uv * extent)` clamped to `[0, extent - 1]` (`extent >= 1`).
fn uv_floor_px(uv: f32, extent: u32) -> u32 {
    let max = f64::from(extent);
    let px = (f64::from(uv) * max).floor().clamp(0.0, (max - 1.0).max(0.0));
    // Clamped to [0, extent - 1] above, so the value is a non-negative integer within u32.
    px as u32
}

/// `ceil(uv * extent)` clamped to `[1, extent]` (`extent >= 1`).
fn uv_ceil_px(uv: f32, extent: u32) -> u32 {
    let max = f64::from(extent);
    let px = (f64::from(uv) * max).ceil().clamp(1.0, max);
    // Clamped to [1, extent] above, so the value is a positive integer within u32.
    px as u32
}

/// Converts `image` into a `ColorImage` whose long side is at most `max_side` (the owner's
/// `fit_within`: aspect kept, each side at least 1 px), returning it with the ORIGINAL size
/// `[width, height]`.
fn bounded_color_image(image: &RgbaImage, max_side: usize) -> Result<(egui::ColorImage, [usize; 2]), String> {
    let source_w = usize::try_from(image.width()).map_err(|_| t!("canvas.image_bubble.too_wide").to_string())?;
    let source_h = usize::try_from(image.height()).map_err(|_| t!("canvas.image_bubble.too_tall").to_string())?;
    let (target_w, target_h) = fit_within(image.width(), image.height(), max_side);
    let color = if (target_w, target_h) == (image.width(), image.height()) {
        egui::ColorImage::from_rgba_unmultiplied([source_w, source_h], image.as_raw())
    } else {
        let scaled = image::imageops::resize(image, target_w, target_h, image::imageops::FilterType::Triangle);
        let w = usize::try_from(scaled.width()).map_err(|_| t!("canvas.image_bubble.too_wide").to_string())?;
        let h = usize::try_from(scaled.height()).map_err(|_| t!("canvas.image_bubble.too_tall").to_string())?;
        egui::ColorImage::from_rgba_unmultiplied([w, h], scaled.as_raw())
    };
    Ok((color, [source_w, source_h]))
}

/// Resolves an external image path: absolute as is; relative under the unsaved tree if the file
/// exists there, else under the committed chapter, else the unsaved candidate (its open error
/// then names it). Blocking (`exists`); worker only.
fn resolve_image_bubble_path(raw_path: &str, unsaved_dir: &Path, project_dir: &Path) -> PathBuf {
    let path = PathBuf::from(raw_path);
    if path.is_absolute() {
        return path;
    }
    let unsaved_path = unsaved_dir.join(&path);
    if unsaved_path.exists() {
        return unsaved_path;
    }
    let saved_path = project_dir.join(&path);
    if saved_path.exists() {
        return saved_path;
    }
    unsaved_path
}

/// `len:mtime_nanos` of `path`, or an empty string when it is missing or has no readable mtime.
/// Blocking; worker only.
fn file_fingerprint(path: &Path) -> String {
    fs::metadata(path)
        .ok()
        .map(|metadata| {
            let modified = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |duration| duration.as_nanos());
            format!("{}:{modified}", metadata.len())
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn external_spec(raw_path: &str) -> PreviewSpec {
        PreviewSpec::Source {
            key: format!("external:{raw_path}"),
            source: PreviewSource::External {
                raw_path: raw_path.to_string(),
                unsaved_dir: PathBuf::from("/nonexistent/unsaved"),
                project_dir: PathBuf::from("/nonexistent/project"),
            },
        }
    }

    fn tiny_ready(job_id: u64, bid: i64, size_px: [usize; 2]) -> PreviewResult {
        PreviewResult {
            bid,
            job_id,
            outcome: PreviewOutcome::Ready {
                image: egui::ColorImage::filled([2, 2], egui::Color32::WHITE),
                source_size_px: size_px,
                fingerprint: Some("fp".to_string()),
            },
        }
    }

    /// A 100 x 20000 source comes back at most 2048 per side, aspect kept, with the source size.
    #[test]
    fn worker_bounds_a_tall_source_and_reports_its_source_size() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("tall.png");
        RgbaImage::from_pixel(100, 20_000, image::Rgba([10, 20, 30, 255])).save(&path).expect("write png");
        let job = PreviewJob {
            source: PreviewSource::External {
                raw_path: path.to_string_lossy().into_owned(),
                unsaved_dir: dir.path().join("unsaved"),
                project_dir: dir.path().to_path_buf(),
            },
            max_side: IMAGE_BUBBLE_PREVIEW_MAX_SIDE,
            known_fingerprint: None,
        };
        let PreviewOutcome::Ready { image, source_size_px, fingerprint } = run_preview_job(&job) else {
            panic!("expected a ready preview");
        };
        assert_eq!(source_size_px, [100, 20_000]);
        assert_eq!(image.size, [10, 2048]);
        let fingerprint = fingerprint.expect("external source carries a fingerprint");

        // Revalidation with the same fingerprint does not decode again.
        let revalidate = PreviewJob { known_fingerprint: Some(fingerprint), ..job };
        assert!(matches!(run_preview_job(&revalidate), PreviewOutcome::Unchanged));
    }

    /// A page crop is cut at source resolution and then bounded; `size_px` is the crop size.
    #[test]
    fn worker_crops_then_bounds_a_page() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("page.png");
        RgbaImage::from_pixel(400, 8000, image::Rgba([0, 0, 0, 255])).save(&path).expect("write png");
        let job = PreviewJob {
            source: PreviewSource::PageCrop { page_path: path, rect: [0.0, 0.0, 0.5, 1.0] },
            max_side: 1000,
            known_fingerprint: None,
        };
        let PreviewOutcome::Ready { image, source_size_px, .. } = run_preview_job(&job) else {
            panic!("expected a ready preview");
        };
        assert_eq!(source_size_px, [200, 8000]);
        assert_eq!(image.size, [25, 1000]);
    }

    /// A PNG with a valid RGBA8 header of any size and no pixel data (one empty `IDAT`): the
    /// page decoder refuses an oversized one from the header, without allocating its pixels.
    fn header_only_png(width: u32, height: u32) -> Vec<u8> {
        fn crc32(bytes: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFF_u32;
            for &byte in bytes {
                crc ^= u32::from(byte);
                for _ in 0..8 {
                    crc = if crc & 1 == 1 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
                }
            }
            !crc
        }
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let mut chunk = |kind: &[u8; 4], data: &[u8]| {
            let len = u32::try_from(data.len()).unwrap_or_else(|_| panic!("chunk length"));
            png.extend_from_slice(&len.to_be_bytes());
            let mut body = kind.to_vec();
            body.extend_from_slice(data);
            png.extend_from_slice(&body);
            png.extend_from_slice(&crc32(&body).to_be_bytes());
        };
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        chunk(b"IHDR", &ihdr);
        chunk(b"IDAT", &[0x78, 0x9C, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]);
        chunk(b"IEND", &[]);
        png
    }

    /// A page or external image over the page limits fails the preview with the shared
    /// localized refusal, decided from its header.
    #[test]
    fn an_oversized_page_or_image_fails_with_the_page_limit_message() {
        use ms_page_ops::page_decode::{MAX_PAGE_SIDE_PX, PageSizeError};
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("tall.png");
        std::fs::write(&path, header_only_png(10, 70_000)).expect("write png");
        let expected = ms_project::page_too_large_message(&path, PageSizeError::SideTooLarge { width: 10, height: 70_000, max_side: MAX_PAGE_SIDE_PX });
        let crop = PreviewJob { source: PreviewSource::PageCrop { page_path: path.clone(), rect: [0.0, 0.0, 1.0, 1.0] }, max_side: 1000, known_fingerprint: None };
        let PreviewOutcome::Failed { error, .. } = run_preview_job(&crop) else { panic!("expected a failed page crop") };
        assert_eq!(error, expected);
        let external = PreviewJob {
            source: PreviewSource::External { raw_path: path.to_string_lossy().into_owned(), unsaved_dir: PathBuf::from("/nonexistent/unsaved"), project_dir: PathBuf::from("/nonexistent/project") },
            max_side: 1000,
            known_fingerprint: None,
        };
        let PreviewOutcome::Failed { error, .. } = run_preview_job(&external) else { panic!("expected a failed external preview") };
        assert_eq!(error, expected);
    }

    #[test]
    fn a_missing_file_fails_with_a_fingerprint() {
        let job = PreviewJob {
            source: PreviewSource::External {
                raw_path: "missing.png".to_string(),
                unsaved_dir: PathBuf::from("/nonexistent/unsaved"),
                project_dir: PathBuf::from("/nonexistent/project"),
            },
            max_side: IMAGE_BUBBLE_PREVIEW_MAX_SIDE,
            known_fingerprint: None,
        };
        assert!(matches!(run_preview_job(&job), PreviewOutcome::Failed { fingerprint: Some(_), .. }));
    }

    /// The GUI-side `ensure` only enqueues a job: the bubble stays `Loading` even for a path that
    /// does not exist (a GUI-thread decode would have failed at once), and repeated calls for the
    /// same key enqueue nothing more.
    #[test]
    fn ensure_only_enqueues_and_dedupes_repeated_requests() {
        let ctx = egui::Context::default();
        let (mut previews, requests, _results) = ImageBubblePreviews::with_test_channels();
        let now = Instant::now();
        previews.ensure(&ctx, 7, external_spec("/nonexistent/a.png"), 2048, now);
        previews.ensure(&ctx, 7, external_spec("/nonexistent/a.png"), 2048, now);
        previews.poll(&ctx);
        assert!(matches!(previews.shown(7), Some(PreviewShown::Loading)));
        let queued: Vec<PreviewRequest> = requests.try_iter().collect();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].bid, 7);
        assert_eq!(queued[0].job.max_side, 2048);
    }

    /// An answer for a superseded key (or a removed bubble) is dropped; the newest one is applied
    /// with the source size as `size_px`.
    #[test]
    fn a_stale_result_is_dropped() {
        let ctx = egui::Context::default();
        let (mut previews, requests, results) = ImageBubblePreviews::with_test_channels();
        let now = Instant::now();
        previews.ensure(&ctx, 7, external_spec("a.png"), 2048, now);
        previews.ensure(&ctx, 7, external_spec("b.png"), 2048, now);
        let queued: Vec<PreviewRequest> = requests.try_iter().collect();
        assert_eq!(queued.len(), 2);
        let (old_job, new_job) = (queued[0].job_id, queued[1].job_id);

        results.send(tiny_ready(old_job, 7, [11, 11])).expect("send");
        previews.poll(&ctx);
        assert!(matches!(previews.shown(7), Some(PreviewShown::Loading)));

        results.send(tiny_ready(new_job, 7, [100, 20_000])).expect("send");
        previews.poll(&ctx);
        let Some(PreviewShown::Ready { size_px, .. }) = previews.shown(7) else {
            panic!("expected the newest answer to be applied");
        };
        assert_eq!(*size_px, [100, 20_000]);

        previews.remove(7);
        results.send(tiny_ready(new_job, 7, [1, 1])).expect("send");
        previews.poll(&ctx);
        assert!(previews.shown(7).is_none());
    }

    /// A ready preview stays shown while a new key loads; a known error needs no job.
    #[test]
    fn reload_keeps_the_ready_texture_and_invalid_specs_send_nothing() {
        let ctx = egui::Context::default();
        let (mut previews, requests, results) = ImageBubblePreviews::with_test_channels();
        let now = Instant::now();
        previews.ensure(&ctx, 3, external_spec("a.png"), 2048, now);
        let first = requests.try_recv().expect("first job");
        results.send(tiny_ready(first.job_id, 3, [5, 5])).expect("send");
        previews.poll(&ctx);
        previews.ensure(&ctx, 3, external_spec("b.png"), 2048, now);
        assert!(matches!(previews.shown(3), Some(PreviewShown::Ready { .. })));

        previews.ensure(&ctx, 4, PreviewSpec::Invalid { key: "external:".to_string(), error: "x".to_string() }, 2048, now);
        assert!(matches!(previews.shown(4), Some(PreviewShown::Failed { .. })));
        assert_eq!(requests.try_iter().filter(|request| request.bid == 4).count(), 0);
    }

    /// External previews are revalidated only after the throttle and only when nothing is awaited.
    #[test]
    fn external_previews_revalidate_after_the_throttle() {
        let ctx = egui::Context::default();
        let (mut previews, requests, results) = ImageBubblePreviews::with_test_channels();
        let start = Instant::now();
        previews.ensure(&ctx, 9, external_spec("a.png"), 2048, start);
        let first = requests.try_recv().expect("first job");
        results.send(tiny_ready(first.job_id, 9, [5, 5])).expect("send");
        previews.poll(&ctx);

        previews.ensure(&ctx, 9, external_spec("a.png"), 2048, start);
        assert!(requests.try_recv().is_err());
        let later = start + IMAGE_BUBBLE_META_THROTTLE;
        previews.ensure(&ctx, 9, external_spec("a.png"), 2048, later);
        let revalidation = requests.try_recv().expect("revalidation job");
        assert_eq!(revalidation.job.known_fingerprint.as_deref(), Some("fp"));
    }

    /// A worker that dies (a decoder panic: its result sender is dropped) fails the bubbles still
    /// awaiting it instead of re-sending their jobs; an answer it delivered before dying is
    /// applied; the same keys send nothing (no respawn, no external revalidation), a new key does.
    #[test]
    fn a_dead_worker_fails_the_awaited_previews_without_resending() {
        let ctx = egui::Context::default();
        let (mut previews, requests, results) = ImageBubblePreviews::with_test_channels();
        let now = Instant::now();
        previews.ensure(&ctx, 1, external_spec("a.png"), 2048, now);
        previews.ensure(&ctx, 2, external_spec("b.png"), 2048, now);
        let queued: Vec<PreviewRequest> = requests.try_iter().collect();
        assert_eq!(queued.len(), 2);
        results.send(tiny_ready(queued[0].job_id, 1, [5, 5])).expect("send");
        drop(results);
        previews.poll(&ctx);
        assert!(previews.worker.is_none(), "the dead worker is forgotten");
        assert!(matches!(previews.shown(1), Some(PreviewShown::Ready { .. })), "a delivered answer is applied");
        let Some(PreviewShown::Failed { error }) = previews.shown(2) else { panic!("the awaited preview is failed") };
        assert!(!error.is_empty());

        let later = now + IMAGE_BUBBLE_META_THROTTLE;
        previews.ensure(&ctx, 2, external_spec("b.png"), 2048, later);
        assert!(previews.worker.is_none(), "the failed job is neither re-sent nor revalidated");
        assert!(matches!(previews.shown(2), Some(PreviewShown::Failed { .. })));

        previews.ensure(&ctx, 2, external_spec("c.png"), 2048, later);
        assert!(previews.worker.is_some(), "a new key spawns a fresh worker");
        assert!(matches!(previews.shown(2), Some(PreviewShown::Loading)));
    }

    #[test]
    fn the_worker_keeps_the_latest_request_per_bubble() {
        let ctx = egui::Context::default();
        let request = |bid: i64, job_id: u64| PreviewRequest {
            bid,
            job_id,
            job: PreviewJob {
                source: PreviewSource::PageCrop { page_path: PathBuf::from("p.png"), rect: [0.0, 0.0, 1.0, 1.0] },
                max_side: 2048,
                known_fingerprint: None,
            },
            ctx: ctx.clone(),
        };
        let kept = coalesce_latest_per_bubble(vec![request(1, 0), request(2, 1), request(1, 2)]);
        let ids: Vec<(i64, u64)> = kept.iter().map(|r| (r.bid, r.job_id)).collect();
        assert_eq!(ids, vec![(1, 2), (2, 1)]);
    }
}
