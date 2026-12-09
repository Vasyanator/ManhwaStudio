/*
File: tab/export.rs

Purpose:
Export pipeline for the typing tab: rasterizing typed overlays onto page images and
writing the result, plus the async export job polling/request methods on
`TypingTextOverlayLayer`. Covers overlay compositing math local to export (bilinear quad
UV sampling, textured-triangle rasterization, source-over blending, clean-overlay snapshot
loading, mask sampling).

Page flatten = `resolve_flatten_input` (worker I/O: page decode, the on-screen snapshot or the
`layers.json` disk fallback) + the pure `flatten_page_rgba` over a `FlattenPageInput`, whose order,
visibility and PS group fold come from `ms_models::layer_model::ordering::composite_plan`.
`flatten_typing_export_page_rgba` chains the two for the PNG / PDF / PSD exports. Jobs are built per
page by `TypingTextOverlayLayer::build_page_job` (residency, raster + overlay snapshots, bands, groups).
A text on a «Векторный» transformation layer carries its page-vector product in the snapshot
(`surface_vector`, `transform_layer/vector.rs`): the flatten blits it at its page origin (rendering
it here, on the worker, when the canvas had none current) and uses the raster mesh only when the
render refuses.

Two pipelines, chosen by `resolve_export_route` from the request's format + destination:
- ONE-TO-ONE (`Png`/`Psd`, no re-pagination): the historical streaming worker pool. Each
  worker composes, encodes and WRITES one page, so no composed page outlives its worker
  and page order does not matter.
- COLLECTING (`Pdf`, or any re-paginating run): workers only COMPOSE; the pages are
  re-ordered by the consumer, optionally re-sliced by `export_repaginate::RibbonSlicer`, and
  written as numbered PNGs or appended to a `pdf_export::TypingPdfBuilder`. Because the
  consumer must see the pages IN ORDER while composition stays parallel, a sliding window
  (`TypingComposeWindow`) keeps peak memory at a few composed pages instead of the whole
  chapter, and `TypingComposeReport` guarantees that a claimed ordinal is reported even when
  its worker panics — otherwise the window would never reopen and the run would hang.

Notes:
Extracted verbatim from `tab.rs`. Free fns and methods are `pub(super)` so `tab.rs`
and sibling submodules of `tab` can use them. `use super::*;` pulls in the parent
module's types and imports. Some export helpers (compositing/deform variants) remain
in `tab.rs` and are reused from here as descendants of module `tab`.
PSD custom fonts (decision D2): before any page is built, `prepare_custom_font_export` resolves
every custom font the chapter's text layers use to its compiled face (one per recipe), installs
the face names into each job's `FontPostScriptNames` and, with «Положить рядом кастомные
шрифты», writes the faces as `.ttf` next to the documents (a saved font's own kerning pairs
baked in, `CustomExportFaces::bundle_plan`); failures are warnings only.
The export worker barriers the shared layer saver before composing: under the autosave
gate the saver holds enqueued writes, and the page flatten can fall back to the staging
`layers.json`.

More contracts:
- `build_page_job` (called by `request_export` for every page) runs the page's residency pass
  (`ensure_raster_layers_for_page` -> `sync_from_doc`) FIRST and builds the text/image overlay snapshot
  (`export_overlay_snapshots_for_page`) after it — otherwise the text of migrated / v3 pages the user
  never visited (materialized only on load) would be dropped. Snapshots carry `uid` / `group_uid` /
  `visible`; the page's bands and groups ride along.
- PS rasters are composited from an ON-SCREEN SNAPSHOT (`TypingExportRasterSnapshot` from
  `raster_layers_by_page`: post-effects display RGBA + transform / deform + uid / group; band Z from the
  job's `bands`), so the bake matches the canvas; only a job with NO snapshot falls back to the
  `layers.json` disk read (disk rasters, groups and bands — the bands then also give the TEXT band Z). A
  pure disk re-read dropped rasters whose `_fx.png` or staging manifest was missing / stale.
- `flatten_page_rgba` draws a full-opacity item byte-identically and scales a dimmed one's alpha once;
  a NaN opacity omits the item and is logged once. It honours PS group visibility / opacity for rasters
  and text and the text node's own visibility.
- Клин fallback (`load_clean_overlay_snapshot_for_export`): when the in-memory `CleanOverlaysModel` holds
  no overlay for the page, the worker decodes the file the overlay LOADER would load
  (`clean_assign::probe_page_clean` in `LOADER_CLEAN_SCOPE` + `loadable_file`: staged shadows committed,
  a size-mismatched file is not exported), READ-ONLY — never written back into the model (that would
  mark the page save-dirty and let the autosave overwrite the staged клин). Clean visibility in this tab
  is a UI concern; the export always composites the клин.
- Alpha: `color_image_to_rgba` returns STRAIGHT RGBA via `to_srgba_unmultiplied` (egui `Color32` is
  premultiplied; `to_array()` would premultiply text twice and grey antialiased stroke edges). Every
  `source_rgba` consumer (display upload, mask clip, effects, export) treats it as straight. Colors stored
  in `render_data` are straight-alpha too (serialize `Color32` as unmultiplied sRGBA).
- `resolve_export_route` maps (format x destination x re-pagination) onto `StreamedFiles`,
  `RepaginatedPng` or `Pdf`; incompatible combinations (PSD + re-pagination, format / destination
  mismatch) are hard errors, never reinterpreted. The destination is the `ms_platform` dialog target
  (`TypingExportDestination::{Folder(FolderTarget), PdfFile(SaveTarget)}`): the run writes into its
  write location and `export_typing_pages` commits it on the export worker only after the whole output
  was written; a failed run is never committed, a commit failure is reported like any export failure.
- `encode_export_page_png` encodes through `image_encode` with `KeepRgba` and no ICC and must stay
  byte-identical to a bare `PngEncoder` (guarded by a test here); encode failures map through
  `export_encode_error_text` (a format side limit has its own message).
- No silent page loss: the one-to-one pool fails the run with `typing.export.worker_failed_error`
  when a worker's join fails (payload logged) or fewer results than pages arrived; the collecting
  pool guards the same through `TypingComposeReport` + `export_incomplete_pages`.
- PSD pages are dispatched as `<stem>.psd`; `export_typing_single_page` writes `<stem>.psb` when the
  `psd_size` rule chose PSB (decided on the worker, after the page was built).
- KNOWN GAP (accepted, single-image Phase 0): `psd_export.rs` lists EVERY text snapshot as a plain
  visible PSD layer; see its header.
*/

use super::*;
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::Condvar;

use crate::export_repaginate::{RibbonSlicer, TypingRepaginateSettings, group_pages_into_ribbons, repaginated_page_file_name};
use crate::pdf_export::TypingPdfBuilder;
use super::doc_layers::{raster_composite_item, text_composite_item};
use ms_models::clean_assign::{LOADER_CLEAN_SCOPE, PageCleanPaths, PageCleanResolution, probe_page_clean};
use crate::custom_fonts::export::{
    BundleIssue, BundledFontFile, CustomExportFailure, CustomFontExportResolver, ExportFontName, custom_font_use_of_render_data,
};

/// The checked pairing of an export format with its destination: the ONE place that decides
/// which pipeline a request runs through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TypingExportRoute {
    /// One output file per source page, written into this folder while the pages are composed
    /// (`Png`/`Psd` without re-pagination). Bounded memory, no ordering requirement.
    StreamedFiles { dir: PathBuf },
    /// Composed pages stitched into same-width ribbons, re-sliced, and written into this
    /// folder as numbered PNG pages.
    RepaginatedPng { dir: PathBuf },
    /// Composed pages — re-sliced first when re-pagination is on — appended to one PDF
    /// document, which is written to this file when the run finishes.
    Pdf { file: PathBuf },
}

/// Resolves `request` into the pipeline that can honour it, rejecting every combination that
/// has no honest implementation instead of guessing one.
///
/// Pure and cheap, so both the GUI-thread dispatcher (which needs the per-page output paths
/// and wants an invalid request to fail before a thread is spawned) and the worker thread
/// call it on the same request and necessarily agree.
///
/// # Errors
/// - `typing.errors.export_psd_repaginate_unsupported` when PSD meets re-pagination: a
///   re-sliced page is no longer the page whose layer stack a PSD carries, so there is
///   nothing honest to write. The panel hides the section for PSD, so this is a guard against
///   a plumbing mistake, not a reachable UI state — and it fails loudly rather than ignoring
///   the flag.
/// - `typing.errors.export_destination_mismatch` when the destination's SHAPE contradicts the
///   format (a folder for PDF, or a single file for PNG/PSD). That is a programming error in
///   the panel plumbing; it is reported instead of reinterpreted.
pub(super) fn resolve_export_route(request: &TypingExportRequest) -> Result<TypingExportRoute, String> {
    match (request.format, &request.destination) {
        (TypingExportFormat::Png, TypingExportDestination::Folder(target)) => {
            let dir = target.write_dir().to_path_buf();
            if request.repaginate.enabled {
                Ok(TypingExportRoute::RepaginatedPng { dir })
            } else {
                Ok(TypingExportRoute::StreamedFiles { dir })
            }
        }
        (TypingExportFormat::Psd, TypingExportDestination::Folder(target)) => {
            if request.repaginate.enabled {
                return Err(t!("typing.errors.export_psd_repaginate_unsupported").to_string());
            }
            Ok(TypingExportRoute::StreamedFiles { dir: target.write_dir().to_path_buf() })
        }
        (TypingExportFormat::Pdf, TypingExportDestination::PdfFile(target)) => Ok(TypingExportRoute::Pdf { file: target.write_path().to_path_buf() }),
        (TypingExportFormat::Png | TypingExportFormat::Psd, TypingExportDestination::PdfFile(_)) | (TypingExportFormat::Pdf, TypingExportDestination::Folder(_)) => {
            Err(t!("typing.errors.export_destination_mismatch").to_string())
        }
    }
}

/// Creates the directory the route writes into: the picked folder, or the PDF file's parent.
///
/// Routed through the storage seam like every other export write (the web build has no real
/// filesystem). A PDF path with no parent component needs nothing created.
///
/// # Errors
/// `typing.errors.create_output_dir_error` when the directory cannot be created.
fn prepare_export_output_location(route: &TypingExportRoute) -> Result<(), String> {
    let dir: Option<&Path> = match route {
        TypingExportRoute::StreamedFiles { dir } | TypingExportRoute::RepaginatedPng { dir } => Some(dir.as_path()),
        TypingExportRoute::Pdf { file } => file.parent().filter(|parent| !parent.as_os_str().is_empty()),
    };
    let Some(dir) = dir else {
        return Ok(());
    };
    ms_storage::global::storage()
        .create_dir_all(dir.to_string_lossy().as_ref())
        .map_err(|err| tf!("typing.errors.create_output_dir_error", output_dir = dir.display(), err = err))
}

/// Number of worker threads an export pool uses: every core but one (the GUI thread keeps a
/// core), at least one, and never more than there are pages to compose.
#[must_use]
pub(super) fn export_worker_count(job_count: usize) -> usize {
    thread::available_parallelism().map(|v| v.get()).unwrap_or(1).saturating_sub(1).max(1).min(job_count)
}

/// How many source pages the COLLECTING pipeline may keep in flight for a pool of
/// `worker_count` workers — the width of its `TypingComposeWindow`.
///
/// Two pages per worker: enough that a worker always has the next page to start on while the
/// consumer walks the run in order, and small enough that peak memory stays a handful of
/// composed pages. The `max(2)` keeps a single-worker pool from serializing completely. This is
/// the ONE owner of that number, so a test can size a run against the real window.
#[must_use]
pub(super) fn compose_window_pages(worker_count: usize) -> usize {
    worker_count.max(2).saturating_mul(2)
}

/// Runs a whole export on the background thread that owns it.
///
/// Validates the format/destination pairing, creates the output location, loads the клин
/// snapshots, runs the PSD custom-font pre-pass (`prepare_custom_font_export`; its warnings
/// join the result's), then drives the one-to-one or the collecting pipeline. `progress_tx` receives
/// one `Progress` event per SOURCE page processed, in both pipelines. Once the whole output is
/// written the destination is committed (`TypingExportDestination::commit`; blocking on
/// Android, which is why it happens here, on the export worker).
///
/// # Errors
/// The first failure of the run, already localized: an invalid request
/// (`resolve_export_route`), an output location that cannot be created, a клин snapshot that
/// cannot be loaded, the first page/document failure the pipeline hit, or a destination that
/// could not be committed. The one-to-one pipeline still writes every page it can before
/// reporting; the collecting pipeline writes NOTHING once a page has failed, because a
/// half-stitched document would be silent data loss. A failed run is never committed.
pub(super) fn export_typing_pages(
    mut jobs: Vec<TypingExportPageJob>,
    request: TypingExportRequest,
    clean_overlays_model: Option<Arc<Mutex<CleanOverlaysModel>>>,
    progress_tx: mpsc::Sender<TypingExportEvent>,
) -> Result<TypingExportResult, String> {
    let route = resolve_export_route(&request)?;
    prepare_export_output_location(&route)?;
    let TypingExportRequest { destination, format, repaginate: repaginate_settings, output_base_name, bundle_custom_fonts, custom_fonts } = request;
    let destination_name = destination.display_name().to_owned();
    let total = jobs.len();
    if jobs.is_empty() {
        // Nothing was written, so there is nothing to publish.
        return Ok(TypingExportResult { exported: 0, total, destination_name, warnings: Vec::new() });
    }
    prepare_export_clean_overlay_snapshots(&mut jobs, clean_overlays_model)?;
    // PSD only (always the one-to-one route): name custom-font layers by their compiled faces
    // and, when asked, put the faces next to the documents. Never fails the run.
    let custom_font_warnings = if format == TypingExportFormat::Psd
        && let TypingExportRoute::StreamedFiles { dir } = &route
        && let Some(resolver) = custom_fonts.as_deref()
    {
        prepare_custom_font_export(&mut jobs, resolver, bundle_custom_fonts.then_some(dir.as_path()))
    } else {
        Vec::new()
    };
    // Only the collecting pipeline re-paginates; `resolve_export_route` has already rejected
    // the one format that cannot (PSD).
    let repaginate = repaginate_settings.enabled.then_some(repaginate_settings);
    let mut result = match route {
        TypingExportRoute::StreamedFiles { .. } => export_typing_pages_streamed(jobs, destination_name, progress_tx, export_typing_single_page),
        TypingExportRoute::RepaginatedPng { dir } => {
            // The file NAMES of a re-paginated run need the run's final page count up front —
            // it selects the zero padding, and a padding that widened halfway through would
            // produce two different naming schemes in one folder. The count depends on every
            // page's height, and a composed page always has its SOURCE page's pixel size
            // (`flatten_typing_export_page_rgba` builds on the decoded source), so the sizes
            // are scanned from the page headers before anything is composed. The scan also
            // fails fast on re-pagination settings that resolve to no valid height, instead of
            // after minutes of composition — and the consumer re-checks each composed page
            // against the scanned size, so the assumption is verified rather than trusted.
            let sizes = scan_export_page_sizes(&jobs)?;
            let total_output = repaginated_output_page_count(&sizes, &repaginate_settings)?;
            let sink = TypingCollectedSink::RepaginatedPng { dir, base: output_base_name, total_output, written: 0 };
            export_typing_pages_collected(jobs, sink, repaginate, Some(sizes), destination_name, progress_tx, compose_typing_export_page)
        }
        TypingExportRoute::Pdf { file } => {
            // A PDF names no page, so it needs no size pre-scan: the document simply takes the
            // pages in order, at whatever size each composes to.
            let sink = TypingCollectedSink::Pdf { file, builder: TypingPdfBuilder::new() };
            export_typing_pages_collected(jobs, sink, repaginate, None, destination_name, progress_tx, compose_typing_export_page)
        }
    }?;
    result.warnings.extend(custom_font_warnings);
    destination.commit().map_err(|err| {
        ms_log::runtime_log::log_warn(format!("[typing] export: committing the destination '{}' failed: {err:?}", result.destination_name));
        err.user_message()
    })?;
    Ok(result)
}

/// How a one-to-one worker exports one page (compose, encode, write; returns its warnings).
///
/// Every real export passes [`export_typing_single_page`]; the parameter exists so the pool's
/// handling of a worker that UNWINDS is testable, as for [`TypingComposeFn`].
type TypingPageExportFn = fn(TypingExportPageJob) -> Result<Vec<String>, String>;

/// The historical ONE-TO-ONE pipeline: a pool of workers pops pages and each exports its own
/// output file through `export_page` ([`export_typing_single_page`] in every real run).
///
/// Nothing is collected, so results may arrive in any order and peak memory is bounded by the
/// worker count. A page that fails does NOT abort the run — every other page is still written
/// and the first error is reported at the end — because the output files are independent of
/// one another.
///
/// # Errors
/// `typing.export.worker_failed_error` when a worker panicked (its join failed; the payload is
/// logged) or fewer results than pages arrived — a page that silently vanished is a failure,
/// never a shorter success; otherwise the first page error.
fn export_typing_pages_streamed(jobs: Vec<TypingExportPageJob>, destination_name: String, progress_tx: mpsc::Sender<TypingExportEvent>, export_page: TypingPageExportFn) -> Result<TypingExportResult, String> {
    let total = jobs.len();
    let worker_count = export_worker_count(jobs.len());
    let queue = Arc::new(Mutex::new(VecDeque::from(jobs)));
    let (tx, rx) = mpsc::channel::<Result<Vec<String>, String>>();
    let mut worker_handles = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let tx = tx.clone();
        let queue = Arc::clone(&queue);
        worker_handles.push(thread::spawn(move || {
            loop {
                let job = {
                    let mut locked = queue.lock().unwrap_or_else(|p| p.into_inner());
                    locked.pop_front()
                };
                let Some(job) = job else {
                    break;
                };
                if tx.send(export_page(job)).is_err() {
                    break;
                }
            }
        }));
    }
    drop(tx);

    let mut exported = 0usize;
    let mut processed = 0usize;
    let mut first_error: Option<String> = None;
    // Deduplicated across pages: the same ambiguous font is normally used on every page,
    // and the status line must state the problem once, not once per page.
    let mut warnings: Vec<String> = Vec::new();
    for result in rx {
        processed = processed.saturating_add(1);
        match result {
            Ok(page_warnings) => {
                exported = exported.saturating_add(1);
                for warning in page_warnings {
                    if !warnings.contains(&warning) {
                        warnings.push(warning);
                    }
                }
            }
            Err(err) => {
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        }
        // A closed progress channel means the tab dropped this export; there is nobody left to
        // report to and the run finishes quietly, so the send result is deliberately ignored.
        let _ = progress_tx.send(TypingExportEvent::Progress { done: processed, total });
    }
    // A worker that panics sends nothing for the page it held and dies; the others keep draining
    // the queue (if every worker died, the rest of the queue is never exported). Both show up only
    // here: as a failed join and as fewer results than pages.
    let mut panicked_workers = 0usize;
    for handle in worker_handles {
        if let Err(payload) = handle.join() {
            panicked_workers = panicked_workers.saturating_add(1);
            ms_log::runtime_log::log_error(format!(
                "[typing] export: a one-to-one export worker panicked.\nDestination: {destination_name}\nPanic: {}\nPages reported: {processed} of {total}",
                panic_payload_message(payload.as_ref())
            ));
        }
    }
    if panicked_workers > 0 || processed != total {
        ms_log::runtime_log::log_error(format!(
            "[typing] export failed: not every page was exported.\nDestination: {destination_name}\nWritten: {exported}\nReported: {processed} of {total}\nPanicked workers: {panicked_workers}\nFirst page error: {}",
            first_error.as_deref().unwrap_or("<none>")
        ));
        return Err(tf!("typing.export.worker_failed_error", done = exported, total = total));
    }
    if let Some(err) = first_error {
        return Err(err);
    }
    // Worker completion order is not deterministic, so sort for a stable status line.
    warnings.sort();
    Ok(TypingExportResult { exported, total, destination_name, warnings })
}

/// PSD pre-pass for custom fonts (decision D2), run on the export worker before any page is
/// built.
///
/// Collects every custom font the jobs' text overlays use, resolves each distinct one ONCE to
/// its compiled full face (`CustomFontExportResolver::resolve_chapter`: memory / disk cache /
/// compile), installs `use key -> face PostScript name` into EVERY job's
/// `FontPostScriptNames`, and — when `bundle_dir` is `Some` («Положить рядом кастомные
/// шрифты») — writes each distinct face as `<bundle_dir>/<PostScript name>.ttf`, with a saved
/// font's OWN kerning pairs baked into the written copy (`CustomExportFaces::bundle_plan`), so
/// Photoshop spaces the text as the app does.
///
/// Returns localized warnings: one per font that has no face (its layers keep the stored font
/// name), one per bundling issue (`BundleIssue`) and one per font file that could not be
/// written. Nothing here fails the export.
/// BLOCKS (source reads, compiles, file writes): the export worker only.
pub(super) fn prepare_custom_font_export(
    jobs: &mut [TypingExportPageJob],
    resolver: &CustomFontExportResolver,
    bundle_dir: Option<&Path>,
) -> Vec<String> {
    let uses: Vec<_> = jobs
        .iter()
        .flat_map(|job| job.overlays.iter())
        .filter_map(|overlay| overlay.render_data_json.as_ref())
        .filter_map(custom_font_use_of_render_data)
        .collect();
    if uses.is_empty() {
        return Vec::new();
    }
    let resolved = resolver.resolve_chapter(uses);
    for job in jobs.iter_mut() {
        for (key, face) in &resolved.faces {
            job.font_post_script_names.install_custom_face_name(key.clone(), face.post_script_name.clone());
        }
    }
    let mut warnings = custom_font_failure_warnings(&resolved.failures);
    if let Some(dir) = bundle_dir {
        let plan = resolved.bundle_plan();
        warnings.extend(plan.issues.iter().map(bundle_issue_warning));
        warnings.extend(write_bundled_custom_fonts(&plan.files, dir));
    }
    warnings
}

/// The user-facing name of a custom font in an export warning.
fn export_font_label(font: &ExportFontName) -> String {
    match font {
        ExportFontName::Saved(name) => name.clone(),
        ExportFontName::AdHoc => t!("typing.fonts.adhoc_hybrid_font_label").to_string(),
    }
}

/// One localized warning for a bundling issue (already logged with its cause by the plan).
fn bundle_issue_warning(issue: &BundleIssue) -> String {
    match issue {
        BundleIssue::KerningConflict { face, kept, others } => {
            let fonts = others.iter().map(|font| format!("«{}»", export_font_label(font))).collect::<Vec<_>>().join(", ");
            tf!("typing.export.psd_custom_font_kerning_conflict_warning", font = export_font_label(kept), fonts = fonts, file = face)
        }
        BundleIssue::KerningNotApplied { font, error } => {
            tf!("typing.export.psd_custom_font_kerning_error", font = export_font_label(font), err = error)
        }
    }
}

/// One localized warning per failed custom font (deduplicated by the shown name, in first-use
/// order). The failures were already logged with their cause by the resolver.
fn custom_font_failure_warnings(failures: &[CustomExportFailure]) -> Vec<String> {
    let mut warnings: Vec<String> = Vec::new();
    for failure in failures {
        let warning = tf!("typing.export.psd_custom_font_failed_warning", font = export_font_label(&failure.font));
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
    }
    warnings
}

/// Writes every planned file's bytes as `<dir>/<sanitized PostScript name>.ttf` through the
/// storage seam (the destination's staging folder on Android; `commit` publishes it with the
/// documents). Returns one localized warning per file that could not be written; each is also
/// logged.
fn write_bundled_custom_fonts(files: &[BundledFontFile], dir: &Path) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut written = 0_usize;
    for BundledFontFile { face, bytes } in files {
        // A compiled face's name is `MSCustom-<8 hex>`, always a valid file name; the key's hex
        // is the fallback should sanitizing ever leave nothing.
        let stem = sanitize_file_name_component(&face.post_script_name);
        let stem = if stem.is_empty() { face.key.hex() } else { stem };
        let path = dir.join(format!("{stem}.ttf"));
        match ms_storage::global::storage().write(path.to_string_lossy().as_ref(), (**bytes).as_ref()) {
            Ok(()) => written = written.saturating_add(1),
            Err(err) => {
                ms_log::runtime_log::log_warn(format!(
                    "[typing] PSD export: could not write the custom font file '{}' ({} bytes, face {}): {err}",
                    path.display(),
                    (**bytes).as_ref().len(),
                    face.post_script_name
                ));
                warnings.push(tf!("typing.export.psd_custom_font_file_error", file = path.display(), err = err));
            }
        }
    }
    ms_log::runtime_log::log_info(format!(
        "[typing] PSD export: wrote {written} of {} custom font file(s) into '{}'",
        files.len(),
        dir.display()
    ));
    warnings
}

/// One composed page on its way from an export worker to the ordered consumer: straight
/// (un-premultiplied) RGBA8, row-major, exactly `width_px * height_px * 4` bytes.
pub(super) struct TypingComposedPage {
    pub(super) rgba: Vec<u8>,
    pub(super) width_px: u32,
    pub(super) height_px: u32,
}

impl std::fmt::Debug for TypingComposedPage {
    /// Prints the dimensions and the buffer SIZE only: the derived form would dump tens of
    /// megabytes of pixels into a log line.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TypingComposedPage").field("width_px", &self.width_px).field("height_px", &self.height_px).field("rgba_len", &self.rgba.len()).finish()
    }
}

/// A composition outcome tagged with the position of its source page in export order, so the
/// consumer can restore that order.
#[derive(Debug)]
struct TypingComposedMessage {
    ordinal: usize,
    composed: Result<TypingComposedPage, String>,
}

/// How a collecting-pipeline worker turns one job into pixels.
///
/// Every real export passes [`compose_typing_export_page`]; the parameter exists because a
/// composition that genuinely UNWINDS cannot be provoked from job data (every anticipated
/// failure of the real one is a `Result`), and the pool's panic-safety has to be testable.
type TypingComposeFn = fn(&TypingExportPageJob) -> Result<TypingComposedPage, String>;

/// Owns the promise that one claimed ordinal reaches the consumer EXACTLY once.
///
/// The collecting pipeline's consumer walks ordinals in order and only opens the window
/// (`TypingComposeWindow::advance_to`) for an ordinal it has seen, so an ordinal that is
/// claimed and never reported wedges the whole run: the surviving workers block on the gate
/// forever, their `tx` clones are never dropped, and the consumer's `for message in rx` never
/// ends. A worker that PANICS mid-composition is exactly that case — it sends nothing.
///
/// So the guard is created the moment the ordinal leaves the queue and is disarmed only by
/// [`Self::report`]. Dropped un-disarmed — which happens only while a panic unwinds out of the
/// worker — it reports the ordinal as a failure, the consumer advances past it, and the run
/// ends as a REPORTED error instead of a hang.
///
/// `catch_unwind` is deliberately not used instead: the job, the gate and the sender are not
/// `UnwindSafe`, so it would need `AssertUnwindSafe` around the whole body and would still
/// have to re-raise or translate the payload by hand. The guard expresses the same invariant
/// where it belongs — on the ordinal — and costs one `bool`.
#[derive(Debug)]
struct TypingComposeReport<'a> {
    ordinal: usize,
    tx: &'a mpsc::Sender<TypingComposedMessage>,
    reported: bool,
}

impl<'a> TypingComposeReport<'a> {
    /// Arms the guard for `ordinal`, which the caller has just taken off the job queue.
    #[must_use]
    fn new(ordinal: usize, tx: &'a mpsc::Sender<TypingComposedMessage>) -> Self {
        Self { ordinal, tx, reported: false }
    }

    /// Reports `composed` for this ordinal and disarms the guard.
    ///
    /// # Errors
    /// The send error when the consumer is already gone (the export was dropped), which tells
    /// the worker to stop. The guard stays disarmed either way: there is nobody to report to.
    fn report(mut self, composed: Result<TypingComposedPage, String>) -> Result<(), mpsc::SendError<TypingComposedMessage>> {
        self.reported = true;
        self.tx.send(TypingComposedMessage { ordinal: self.ordinal, composed })
    }
}

impl Drop for TypingComposeReport<'_> {
    /// Reports an un-disarmed ordinal as a failure so the consumer can advance past it.
    fn drop(&mut self) {
        if self.reported {
            return;
        }
        ms_log::runtime_log::log_error(format!("[typing] export: a worker panicked while composing page {}; reporting it as a failed page so the run can end", self.ordinal.saturating_add(1)));
        // A send failure here means the consumer is already gone, so the run is already over
        // and there is nothing left to report to — and this runs during a panic unwind, where
        // propagating anything would abort the process. Ignoring it is the whole handling.
        let _ = self.tx.send(TypingComposedMessage {
            ordinal: self.ordinal,
            composed: Err(tf!("typing.errors.export_page_panic", page = self.ordinal.saturating_add(1))),
        });
    }
}

/// Sliding-window gate that keeps the COLLECTING pipeline's memory bounded.
///
/// The consumer must take composed pages in export order (the ribbon slicer and the PDF
/// writer are both sequential) while composition stays parallel. Without a gate the workers
/// race ahead and every composed page piles up in the reorder buffer — roughly 180 MB for a
/// 40-page chapter and 640 MB for a ribbon chapter. So a worker may not START composing the
/// page at `ordinal` until `ordinal < next_consumed + window`; at most `window` pages are
/// alive at any moment (being composed, in the channel, or waiting in the reorder buffer).
///
/// WHY THIS CANNOT DEADLOCK — the job queue hands pages out in strictly increasing ordinal:
/// - A worker that blocks holds some ordinal `k` and holds NO queue lock, and every ordinal
///   below `k` has already been handed out.
/// - The lowest unconsumed ordinal `n` can never block: `n < n + window` for any `window >= 1`,
///   so the worker holding `n` always passes the gate.
/// - Therefore, if `n` is still IN the queue, no worker can hold an ordinal above it, so no
///   worker is blocked and one of them will pop `n`. And if `n` has already been handed out,
///   it is being composed or already sent. Either way the consumer keeps receiving,
///   `next_consumed` advances, and every blocked worker is woken.
#[derive(Debug)]
struct TypingComposeWindow {
    /// Ordinal of the lowest source page the consumer has NOT consumed yet.
    next_consumed: Mutex<usize>,
    /// Signalled whenever `next_consumed` advances.
    advanced: Condvar,
    /// How far ahead of `next_consumed` composition may run. Always >= 1.
    window: usize,
}

impl TypingComposeWindow {
    /// Creates a gate allowing `window` pages ahead of the consumer. `window` is clamped to at
    /// least 1, because a zero window would block every worker forever.
    #[must_use]
    fn new(window: usize) -> Self {
        Self { next_consumed: Mutex::new(0), advanced: Condvar::new(), window: window.max(1) }
    }

    /// Blocks the calling worker until the page at `ordinal` fits inside the window.
    ///
    /// A poisoned mutex is recovered rather than propagated: the counter is a plain `usize`
    /// that cannot be left inconsistent by a panicking holder, and an export must not wedge
    /// its worker pool because an unrelated thread panicked.
    fn wait_for_slot(&self, ordinal: usize) {
        let mut next_consumed = self.next_consumed.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        while ordinal >= next_consumed.saturating_add(self.window) {
            next_consumed = self.advanced.wait(next_consumed).unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// Publishes the consumer's new low-water mark and wakes every waiting worker.
    fn advance_to(&self, next_consumed: usize) {
        {
            let mut locked = self.next_consumed.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            *locked = next_consumed;
        }
        self.advanced.notify_all();
    }
}

/// Where the collecting pipeline's OUTPUT pages go.
///
/// An output page is not a source page: with re-pagination on, one output page may span
/// several source pages or be a fragment of one.
#[derive(Debug)]
pub(super) enum TypingCollectedSink {
    /// Re-paginated PNG pages written into `dir` as `"{base} {NNN}.png"`, numbered
    /// continuously across every ribbon of the run.
    RepaginatedPng {
        dir: PathBuf,
        /// Already-sanitized chapter base name; may be empty, which numbers the pages alone.
        base: String,
        /// Output pages the run will write. Only selects the zero padding, and is known up
        /// front from the source page sizes (see `repaginated_output_page_count`).
        total_output: usize,
        /// Output pages written so far; also the 0-based number of the next one.
        written: usize,
    },
    /// One multi-page PDF, assembled in memory and written to `file` when the run finishes.
    Pdf { file: PathBuf, builder: TypingPdfBuilder },
}

impl TypingCollectedSink {
    /// Writes or appends ONE output page. `rgba` is straight RGBA8, `width_px * height_px * 4`
    /// bytes long, and is only borrowed.
    ///
    /// # Errors
    /// `typing.errors.save_page_error` when the page cannot be written through the storage
    /// seam, and `typing.errors.export_pdf_error` when the PDF writer rejects the page (zero
    /// size, buffer length, page count, compression).
    pub(super) fn push_page(&mut self, rgba: &[u8], width_px: u32, height_px: u32) -> Result<(), String> {
        match self {
            Self::RepaginatedPng { dir, base, total_output, written } => {
                let path = dir.join(repaginated_page_file_name(base, *written, *total_output));
                let bytes = encode_export_page_png(rgba, width_px, height_px, &path)?;
                ms_storage::global::storage()
                    .write(path.to_string_lossy().as_ref(), &bytes)
                    .map_err(|err| tf!("typing.errors.save_page_error", job = path.display(), err = err))?;
                *written = written.saturating_add(1);
                Ok(())
            }
            Self::Pdf { builder, .. } => builder.push_page(rgba, width_px, height_px).map_err(|err| tf!("typing.errors.export_pdf_error", err = err)),
        }
    }

    /// Closes the sink and returns how many OUTPUT pages it wrote. For the PDF sink this is
    /// where the document is serialized and written — a single write, because the storage
    /// seam has no streaming writer.
    ///
    /// # Errors
    /// `typing.errors.export_pdf_error` when the document cannot be serialized, and
    /// `typing.errors.save_page_error` when it cannot be written.
    pub(super) fn finish(self) -> Result<usize, String> {
        match self {
            Self::RepaginatedPng { written, .. } => Ok(written),
            Self::Pdf { file, builder } => {
                let pages = builder.page_count();
                let bytes = builder.finish().map_err(|err| tf!("typing.errors.export_pdf_error", err = err))?;
                ms_storage::global::storage()
                    .write(file.to_string_lossy().as_ref(), &bytes)
                    .map_err(|err| tf!("typing.errors.save_page_error", job = file.display(), err = err))?;
                Ok(pages)
            }
        }
    }
}

/// The ribbon currently being filled by [`TypingRibbonStage`].
#[derive(Debug)]
struct TypingRibbonState {
    /// Pixel width shared by every page of this ribbon.
    width_px: u32,
    slicer: RibbonSlicer,
}

/// Streaming re-pagination placed in front of a [`TypingCollectedSink`]: composed pages
/// arrive in export order, consecutive pages of equal width are stitched into a ribbon, and
/// the ribbon is re-sliced into output pages.
///
/// A width change ends the ribbon (pages are never rescaled) and its short tail is emitted as
/// is. Grouping incrementally is what `export_repaginate::group_pages_into_ribbons` expresses
/// for a run whose page sizes are all known at once; here the pages arrive one at a time.
#[derive(Debug)]
pub(super) struct TypingRibbonStage {
    settings: TypingRepaginateSettings,
    current: Option<TypingRibbonState>,
}

impl TypingRibbonStage {
    /// Creates a stage that cuts pages according to `settings`.
    #[must_use]
    pub(super) fn new(settings: TypingRepaginateSettings) -> Self {
        Self { settings, current: None }
    }

    /// Feeds one composed page, emitting into `sink` every output page that completes.
    ///
    /// # Errors
    /// `typing.errors.export_repaginate_height_error` when the settings resolve to no valid
    /// target height for this ribbon's width (a `None` from `target_height_px` means "cannot
    /// re-paginate" and must never be replaced by a default), and
    /// `typing.errors.export_repaginate_error` when the slicer rejects the buffer. Sink
    /// errors propagate unchanged.
    pub(super) fn push_page(&mut self, page: &TypingComposedPage, sink: &mut TypingCollectedSink) -> Result<(), String> {
        // Taking ownership of the ribbon (instead of borrowing it) is what lets the
        // "continue / start a new one" decision be written without an impossible `None` arm.
        let mut ribbon = match self.current.take() {
            Some(ribbon) if ribbon.width_px == page.width_px => ribbon,
            Some(ribbon) => {
                Self::flush_ribbon(ribbon, sink)?;
                self.new_ribbon(page.width_px)?
            }
            None => self.new_ribbon(page.width_px)?,
        };
        let sliced = ribbon.slicer.push_page(&page.rgba, page.height_px);
        self.current = Some(ribbon);
        for output in sliced.map_err(|err| tf!("typing.errors.export_repaginate_error", err = err))? {
            sink.push_page(&output.rgba, output.width_px, output.height_px)?;
        }
        Ok(())
    }

    /// Emits the last ribbon's tail. Called once, after the final page has been fed.
    ///
    /// # Errors
    /// Propagates the sink's write errors.
    pub(super) fn finish(&mut self, sink: &mut TypingCollectedSink) -> Result<(), String> {
        match self.current.take() {
            Some(ribbon) => Self::flush_ribbon(ribbon, sink),
            None => Ok(()),
        }
    }

    /// Starts a ribbon for pages `width_px` wide.
    ///
    /// # Errors
    /// `typing.errors.export_repaginate_height_error` when the width is zero or the settings
    /// resolve to no target height for it.
    fn new_ribbon(&self, width_px: u32) -> Result<TypingRibbonState, String> {
        let width = NonZeroU32::new(width_px).ok_or_else(|| tf!("typing.errors.export_repaginate_height_error", width = width_px))?;
        let target = self.settings.target_height_px(width_px).ok_or_else(|| tf!("typing.errors.export_repaginate_height_error", width = width_px))?;
        Ok(TypingRibbonState { width_px, slicer: RibbonSlicer::new(width, target) })
    }

    /// Emits a finished ribbon's tail — the rows left over after its last full page. The tail
    /// is SHORTER than the target height and is never padded.
    fn flush_ribbon(mut ribbon: TypingRibbonState, sink: &mut TypingCollectedSink) -> Result<(), String> {
        match ribbon.slicer.finish() {
            Some(tail) => sink.push_page(&tail.rgba, tail.width_px, tail.height_px),
            None => Ok(()),
        }
    }
}

/// The COLLECTING pipeline: workers compose pages in parallel, the consumer takes them in
/// export order and feeds them — through the optional re-pagination stage — to `sink`.
///
/// `expected_sizes`, when given, holds the `(width, height)` the run planned for each source
/// page, in export order; every composed page is checked against it (see
/// `TypingExportRoute::RepaginatedPng` for why the plan exists). `repaginate` is `Some` only
/// when re-pagination is enabled.
///
/// `exported` in the result counts SOURCE pages composed, never output pages, so that it stays
/// comparable with `total` and with the progress the panel has been showing.
///
/// `compose` is the composition every worker runs; production always passes
/// [`compose_typing_export_page`] (see [`TypingComposeFn`]).
///
/// # Errors
/// The first failure of the run. Once a page has failed, the run keeps DRAINING the workers
/// (they must not block on the window) but stops feeding the sink and writes no document:
/// a PDF or a ribbon missing a page in the middle is silent data loss, not a partial success.
/// A worker that PANICS surfaces as `typing.errors.export_page_panic` for the page it held
/// (via [`TypingComposeReport`]), and `typing.errors.export_incomplete_pages` guards the run's
/// post-condition if a page is ever lost some other way.
pub(super) fn export_typing_pages_collected(
    jobs: Vec<TypingExportPageJob>,
    mut sink: TypingCollectedSink,
    repaginate: Option<TypingRepaginateSettings>,
    expected_sizes: Option<Vec<(u32, u32)>>,
    destination_name: String,
    progress_tx: mpsc::Sender<TypingExportEvent>,
    compose: TypingComposeFn,
) -> Result<TypingExportResult, String> {
    let total = jobs.len();
    let worker_count = export_worker_count(total);
    let gate = Arc::new(TypingComposeWindow::new(compose_window_pages(worker_count)));
    let queue: Arc<Mutex<VecDeque<(usize, TypingExportPageJob)>>> = Arc::new(Mutex::new(jobs.into_iter().enumerate().collect()));
    let (tx, rx) = mpsc::channel::<TypingComposedMessage>();
    let mut worker_handles = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let tx = tx.clone();
        let queue = Arc::clone(&queue);
        let gate = Arc::clone(&gate);
        worker_handles.push(thread::spawn(move || {
            loop {
                // Popping in order is what makes the window gate deadlock-free; see
                // `TypingComposeWindow`.
                let next = {
                    let mut locked = queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    locked.pop_front()
                };
                let Some((ordinal, job)) = next else {
                    break;
                };
                // Armed before anything that can unwind: from here the ordinal MUST reach the
                // consumer, or the window never reopens for it and the pool wedges. See
                // `TypingComposeReport`.
                let report = TypingComposeReport::new(ordinal, &tx);
                // Wait BEFORE composing, not after: the point of the window is that the
                // page's pixels are never allocated until there is room for them.
                gate.wait_for_slot(ordinal);
                let composed = compose(&job);
                if report.report(composed).is_err() {
                    break;
                }
            }
        }));
    }
    drop(tx);

    let mut stage = repaginate.map(TypingRibbonStage::new);
    let mut reordered: BTreeMap<usize, Result<TypingComposedPage, String>> = BTreeMap::new();
    let mut next_ordinal = 0usize;
    let mut composed_ok = 0usize;
    let mut first_error: Option<String> = None;
    for message in rx {
        reordered.insert(message.ordinal, message.composed);
        // Consume every page that is now contiguous with what has already been consumed.
        while let Some(entry) = reordered.remove(&next_ordinal) {
            match entry {
                Ok(page) => {
                    composed_ok = composed_ok.saturating_add(1);
                    if first_error.is_none()
                        && let Err(err) = feed_composed_page(&page, next_ordinal, expected_sizes.as_deref(), stage.as_mut(), &mut sink)
                    {
                        first_error = Some(err);
                    }
                }
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
            }
            next_ordinal = next_ordinal.saturating_add(1);
            // Freeing the window slot must happen even for a page that failed or was skipped,
            // or the workers would block behind it forever.
            gate.advance_to(next_ordinal);
            // Progress is counted in SOURCE pages, whatever the output pagination does, so
            // `TypingExportUiStatus::Running { done, total }` keeps meaning what it means.
            // A closed channel means the tab dropped this export; nobody is left to report to.
            let _ = progress_tx.send(TypingExportEvent::Progress { done: next_ordinal, total });
        }
    }
    for handle in worker_handles {
        // A panicking worker has already reported its ordinal through `TypingComposeReport`,
        // so the run's ERROR is set; the join payload adds the panic's own message, which is
        // diagnostic only and belongs in the log rather than in the user-facing string.
        if let Err(payload) = handle.join() {
            ms_log::runtime_log::log_error(format!("[typing] export: worker thread panicked: {}", panic_payload_message(payload.as_ref())));
        }
    }
    if let Some(err) = first_error {
        return Err(err);
    }
    // POST-CONDITION of the consumer loop: it advances `next_ordinal` once per ordinal it
    // consumed, failed pages included, so a run that ends short has LOST a page somewhere.
    // Reporting success here would write a PDF (or a page set) silently missing pages — the
    // `TypingComposeReport` guard exists precisely so this cannot happen, and this check is
    // what keeps a future hole in that promise from becoming data loss instead of an error.
    if next_ordinal != total {
        return Err(tf!("typing.errors.export_incomplete_pages", done = next_ordinal, total = total));
    }
    if let Some(stage) = stage.as_mut() {
        stage.finish(&mut sink)?;
    }
    let written = sink.finish()?;
    ms_log::trace_log!(cat::PERSIST, "export collected pages={} output_pages={}", composed_ok, written);
    Ok(TypingExportResult { exported: composed_ok, total, destination_name, warnings: Vec::new() })
}

/// Renders a `thread::join` panic payload as text for the log: the `&str` / `String` message a
/// `panic!` carries, or a placeholder for a payload of any other type.
#[must_use]
fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> &str {
    if let Some(message) = payload.downcast_ref::<&'static str>() {
        return message;
    }
    if let Some(message) = payload.downcast_ref::<String>() {
        return message.as_str();
    }
    "<non-string panic payload>"
}

/// Checks one composed page against the size the run planned for it and hands it on.
///
/// # Errors
/// `typing.errors.export_page_size_mismatch` when the composed page is not the size the run
/// planned for — which would silently break the output page COUNT the file names were built
/// from. Re-pagination and sink errors propagate unchanged.
fn feed_composed_page(page: &TypingComposedPage, ordinal: usize, expected_sizes: Option<&[(u32, u32)]>, stage: Option<&mut TypingRibbonStage>, sink: &mut TypingCollectedSink) -> Result<(), String> {
    // `expected_sizes` is built by scanning the SAME jobs, so an entry always exists when the
    // run planned sizes at all; a missing one simply means this route planned none.
    if let Some(expected) = expected_sizes.and_then(|sizes| sizes.get(ordinal))
        && *expected != (page.width_px, page.height_px)
    {
        return Err(tf!(
            "typing.errors.export_page_size_mismatch",
            page = ordinal.saturating_add(1),
            expected = format!("{}x{}", expected.0, expected.1),
            actual = format!("{}x{}", page.width_px, page.height_px)
        ));
    }
    match stage {
        Some(stage) => stage.push_page(page, sink),
        None => sink.push_page(&page.rgba, page.width_px, page.height_px),
    }
}

/// Composes one page for the collecting pipeline: the same composite the one-to-one pipeline
/// writes, returned as pixels instead of being encoded and saved.
///
/// # Errors
/// Whatever `flatten_typing_export_page_rgba` reports, plus
/// `typing.errors.export_page_size_error` when a dimension does not fit in `u32` (the size
/// every downstream engine speaks).
pub(super) fn compose_typing_export_page(job: &TypingExportPageJob) -> Result<TypingComposedPage, String> {
    let (rgba, width, height) = flatten_typing_export_page_rgba(job)?;
    let width_px = u32::try_from(width).map_err(|_| tf!("typing.errors.export_page_size_error", job = job.page_path.display()))?;
    let height_px = u32::try_from(height).map_err(|_| tf!("typing.errors.export_page_size_error", job = job.page_path.display()))?;
    Ok(TypingComposedPage { rgba, width_px, height_px })
}

/// Reads every source page's pixel size from its file header, in export order.
///
/// # Errors
/// `typing.errors.open_page_error` when a page cannot be read or its header cannot be parsed.
fn scan_export_page_sizes(jobs: &[TypingExportPageJob]) -> Result<Vec<(u32, u32)>, String> {
    jobs.iter()
        .map(|job| {
            let page_path_str = job.page_path.to_string_lossy();
            // The storage seam has no header-only read, so the bytes are read in full here and
            // only the HEADER is parsed; the pixels are decoded later, by the composition pass.
            let bytes = ms_storage::global::storage()
                .read(page_path_str.as_ref())
                .map_err(|err| tf!("typing.errors.open_page_error", job = job.page_path.display(), err = err))?;
            image::ImageReader::new(std::io::Cursor::new(&bytes))
                .with_guessed_format()
                .map_err(|err| tf!("typing.errors.open_page_error", job = job.page_path.display(), err = err))?
                .into_dimensions()
                .map_err(|err| tf!("typing.errors.open_page_error", job = job.page_path.display(), err = err))
        })
        .collect()
}

/// Number of output pages a re-paginated run will write, given every source page's
/// `(width, height)` in export order.
///
/// Pages are grouped into same-width ribbons exactly as the streaming stage groups them
/// (`group_pages_into_ribbons`), and each ribbon contributes `ceil(rows / target_height)`
/// pages — the last of which is the ribbon's short tail.
///
/// # Errors
/// `typing.errors.export_repaginate_height_error` when a ribbon's width resolves to no target
/// height under `settings`; this is the run's fail-fast check on the re-pagination settings.
pub(super) fn repaginated_output_page_count(sizes: &[(u32, u32)], settings: &TypingRepaginateSettings) -> Result<usize, String> {
    let widths: Vec<u32> = sizes.iter().map(|(width, _)| *width).collect();
    let mut total = 0usize;
    for ribbon in group_pages_into_ribbons(&widths) {
        // Indexing through `skip`/`take` rather than a range index: the ranges are in-bounds
        // and non-empty by the helper's contract, and this cannot panic if that ever changes.
        let mut width_px = 0u32;
        let mut rows = 0u64;
        for (width, height) in sizes.iter().skip(ribbon.start).take(ribbon.len()) {
            width_px = *width;
            rows = rows.saturating_add(u64::from(*height));
        }
        let target = settings.target_height_px(width_px).ok_or_else(|| tf!("typing.errors.export_repaginate_height_error", width = width_px))?;
        // A page count beyond `usize` is unreachable (it would need more rows than a 64-bit
        // address space holds); saturating only ever widens the zero padding.
        total = total.saturating_add(usize::try_from(rows.div_ceil(u64::from(target.get()))).unwrap_or(usize::MAX));
    }
    Ok(total)
}

/// Encodes a straight RGBA8 page as PNG bytes in memory through `image_encode::encode_rgba`
/// (`KeepRgba`, no ICC), which uses the same default `PngEncoder` parameters
/// `image::save_buffer` uses for a `.png` path, so project export bytes are unchanged.
///
/// `output_path` is only used to name the file in the error message.
///
/// # Errors
/// `typing.errors.save_page_error` when `rgba` is not exactly `width_px * height_px * 4` bytes
/// or the encoder rejects the buffer or its dimensions; an encoder side-limit refusal maps through
/// [`export_encode_error_text`] (PNG has no side limit today, so it is not reached).
fn encode_export_page_png(rgba: &[u8], width_px: u32, height_px: u32, output_path: &Path) -> Result<Vec<u8>, String> {
    let save_error = |err: &crate::image_encode::EncodeError| export_encode_error_text(err, output_path);
    // Borrowing the page in an `ImageBuffer` view avoids copying it; a short buffer is rejected
    // here, a long one by `encode_rgba`.
    let page = image::ImageBuffer::<image::Rgba<u8>, &[u8]>::from_raw(width_px, height_px, rgba)
        .ok_or_else(|| save_error(&crate::image_encode::EncodeError::BufferLength { width: width_px, height: height_px, len: rgba.len() }))?;
    let encoding = crate::image_encode::ImageEncoding {
        format: crate::image_encode::ImageSaveFormat::Png,
        // Ignored for PNG.
        jpeg_quality: 100,
        alpha: crate::image_encode::AlphaPolicy::KeepRgba,
        icc_profile: None,
    };
    crate::image_encode::encode_rgba(&page, &encoding).map_err(|err| save_error(&err))
}

/// The localized export text of an encode failure for the file at `output_path`: a format side
/// limit gets its own message (`typing.export.format_side_limit_error`, naming the output file as
/// the page, since a re-paginated output page has no source page number), every other failure
/// `typing.errors.save_page_error` with the technical cause. Both are logged with context.
fn export_encode_error_text(err: &crate::image_encode::EncodeError, output_path: &Path) -> String {
    ms_log::runtime_log::log_error(format!("[typing] export: encoding a page failed.\nOutput: {}\nError: {err}", output_path.display()));
    match err {
        crate::image_encode::EncodeError::SideTooLarge { format, width, height, max } => {
            let page = output_path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| output_path.display().to_string());
            tf!("typing.export.format_side_limit_error", page = page, width = width, height = height, format = format.label(), max = max)
        }
        crate::image_encode::EncodeError::InvalidJpegQuality(_)
        | crate::image_encode::EncodeError::BufferLength { .. }
        | crate::image_encode::EncodeError::OverWhite(_)
        | crate::image_encode::EncodeError::Encoder { .. } => tf!("typing.errors.save_page_error", job = output_path.display(), err = err),
    }
}

/// Exports ONE page one-to-one — composes it, encodes it and writes its own file — and returns
/// the localized warnings its assembly produced (empty in the normal case; PNG never produces
/// any).
///
/// A warning is NOT an error: the page is written either way. Today the only source is the
/// PSD font-name ambiguity — see `psd_export::AmbiguousExportFont`.
///
/// # Errors
/// `typing.errors.export_destination_mismatch` when the job did not come from a one-to-one
/// route (no output path, or the PDF format, neither of which can write a per-page file);
/// `typing.errors.save_page_error` when the page cannot be encoded or written;
/// `typing.export.psd_too_large_error` when a PSD page fits no Photoshop container; whatever the
/// composite or the PSD writer reports otherwise. A PSD page that the size rule puts into the
/// large-document format is written next to the planned path with the `.psb` extension.
pub(super) fn export_typing_single_page(job: TypingExportPageJob) -> Result<Vec<String>, String> {
    // Unreachable by construction: `resolve_export_route` sends only the one-to-one routes
    // here and those build every job with an output path. Failing closed beats guessing a
    // path or silently skipping the page.
    let Some(output_path) = job.output_path.clone() else {
        return Err(t!("typing.errors.export_destination_mismatch").to_string());
    };
    match job.export_format {
        TypingExportFormat::Png => {
            let (base_rgba, base_w, base_h) = flatten_typing_export_page_rgba(&job)?;
            let width_px = u32::try_from(base_w).map_err(|_| tf!("typing.errors.export_page_size_error", job = job.page_path.display()))?;
            let height_px = u32::try_from(base_h).map_err(|_| tf!("typing.errors.export_page_size_error", job = job.page_path.display()))?;
            let buf = encode_export_page_png(&base_rgba, width_px, height_px, &output_path)?;
            ms_storage::global::storage()
                .write(output_path.to_string_lossy().as_ref(), &buf)
                .map_err(|err| tf!("typing.errors.save_page_error", job = output_path.display(), err = err))?;
            Ok(Vec::new())
        }
        TypingExportFormat::Psd => {
            let built = super::super::psd_export::export_typing_single_page_psd(&job)?;
            // The dispatcher named the file `<stem>.psd`; a page the size rule puts into the large
            // document format is written as `<stem>.psb` instead (`psd_size` owns that decision).
            let output_path = output_path.with_extension(built.container.extension());
            ms_storage::global::storage()
                .write(output_path.to_string_lossy().as_ref(), &built.bytes)
                .map_err(|err| tf!("typing.errors.save_page_error", job = output_path.display(), err = err))?;
            Ok(built.warnings)
        }
        // A PDF is one document, not a file per page: `resolve_export_route` always sends it
        // to the collecting pipeline, so reaching this arm means the routing itself is wrong.
        TypingExportFormat::Pdf => Err(t!("typing.errors.export_destination_mismatch").to_string()),
    }
}

/// Windows characters that cannot appear in a file name, replaced by `_` by
/// [`sanitize_file_name_component`]. Linux only forbids `/`, but a chapter exported on Linux
/// is routinely opened on Windows, so the strictest set wins.
const FILE_NAME_FORBIDDEN_CHARS: &[char] = &['<', '>', ':', '"', '/', '\\', '|', '?', '*'];

/// Builds the export base name of the open chapter: `"<title> <chapter>"`, sanitized for a
/// file name.
///
/// The two halves are the FOLDER names of `paths.title_dir` and `paths.project_dir`, because
/// those are the names the user picked and sees in the launcher. A half whose folder name is
/// unusable is dropped; when nothing usable is left the result is EMPTY, which is a supported
/// input downstream (`export_repaginate::repaginated_page_file_name` then names pages by
/// their number alone) and must not be replaced by an invented name.
#[must_use]
pub(super) fn export_base_name(project: &ProjectData) -> String {
    export_base_name_from_dirs(&project.paths.title_dir, &project.paths.project_dir)
}

/// The naming rule behind [`export_base_name`], on the two directories it reads.
///
/// Split out so the rule can be exercised without a whole `ProjectData` fixture, and so that
/// "which directories name a chapter" stays a single decision made in the caller above.
#[must_use]
pub(super) fn export_base_name_from_dirs(title_dir: &Path, project_dir: &Path) -> String {
    let title = sanitized_dir_name(title_dir);
    let chapter = sanitized_dir_name(project_dir);
    match (title.is_empty(), chapter.is_empty()) {
        (true, true) => String::new(),
        (true, false) => chapter,
        (false, true) => title,
        (false, false) => format!("{title} {chapter}"),
    }
}

/// The last component of `dir`, sanitized for use inside a file name. Empty when the path has
/// no final component or it is not valid UTF-8.
#[must_use]
fn sanitized_dir_name(dir: &Path) -> String {
    dir.file_name().and_then(|name| name.to_str()).map(sanitize_file_name_component).unwrap_or_default()
}

/// Makes `raw` safe to use as ONE component of a file name on every platform this app builds
/// for.
///
/// Keeps Unicode letters (a Cyrillic title must survive verbatim), digits, spaces and
/// `- _ . ( )`; replaces every character Windows forbids ([`FILE_NAME_FORBIDDEN_CHARS`]) and
/// every control character with `_`; collapses runs of whitespace into one space; trims
/// leading and trailing whitespace and dots (Windows silently drops a trailing dot); and
/// appends `_` to a reserved Windows DEVICE name, which cannot be a file name there even with
/// an extension.
///
/// Returns an EMPTY string when nothing usable is left. Callers must handle that rather than
/// write a nameless file.
#[must_use]
pub(super) fn sanitize_file_name_component(raw: &str) -> String {
    let mut collapsed = String::with_capacity(raw.len());
    let mut pending_space = false;
    for ch in raw.chars() {
        // A control character is replaced before the whitespace test, so `\n` and `\t` become
        // `_` rather than silently turning into a space.
        let mapped = if ch.is_control() || FILE_NAME_FORBIDDEN_CHARS.contains(&ch) { '_' } else { ch };
        if mapped.is_whitespace() {
            // A run of spaces becomes one space, and leading whitespace is dropped outright.
            pending_space = !collapsed.is_empty();
            continue;
        }
        if pending_space {
            collapsed.push(' ');
            pending_space = false;
        }
        collapsed.push(mapped);
    }
    let trimmed = collapsed.trim_matches(|ch: char| ch == '.' || ch.is_whitespace());
    if is_windows_reserved_file_name(trimmed) { format!("{trimmed}_") } else { trimmed.to_string() }
}

/// Whether `name` is one of the Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`,
/// `COM1`..`COM9`, `LPT1`..`LPT9`), which cannot be used as a file name there.
///
/// The check is case-insensitive and looks only at the part before the first dot, because
/// Windows treats `CON.txt` as the device too.
#[must_use]
fn is_windows_reserved_file_name(name: &str) -> bool {
    // `split` always yields at least one item, so the fallback is unreachable and merely
    // avoids an `unwrap`.
    let stem = name.split('.').next().unwrap_or(name).trim().to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let numbered_device = stem.starts_with("COM") || stem.starts_with("LPT");
    numbered_device && stem.len() == 4 && stem.as_bytes().get(3).is_some_and(|digit| matches!(digit, b'1'..=b'9'))
}

/// Fills every job's клин snapshot (`clean_overlay_rgba`) on the export worker; see
/// [`load_clean_overlay_snapshot_for_export`].
///
/// # Errors
/// The first клин file that the loader's rule selects but that cannot be read or decoded
/// (localized message).
pub(super) fn prepare_export_clean_overlay_snapshots(
    jobs: &mut [TypingExportPageJob],
    clean_overlays_model: Option<Arc<Mutex<CleanOverlaysModel>>>,
) -> Result<(), String> {
    for job in jobs {
        let clean_paths = job.clean_paths.as_ref();
        let page_path = job.page_path.as_path();
        job.clean_overlay_rgba = load_clean_overlay_snapshot_for_export(clean_overlays_model.as_ref(), job.page_idx, || {
            clean_paths.and_then(|paths| export_clean_file(paths, page_path))
        })?;
    }
    Ok(())
}

/// The клин file the export decodes for a page the clean model holds no overlay for: exactly the
/// file the overlay loader would load (`probe_page_clean` in [`LOADER_CLEAN_SCOPE`], then
/// `loadable_file`). A staged file therefore shadows the committed one, and a size-mismatched
/// file is never exported as the page's клин (the page exports without one, as the canvas shows
/// it). Synchronous stat + image-header I/O: export worker only.
fn export_clean_file(clean_paths: &PageCleanPaths, page_path: &Path) -> Option<PathBuf> {
    let resolution = probe_page_clean(clean_paths, page_path, LOADER_CLEAN_SCOPE);
    if let PageCleanResolution::SizeMismatch { file, clean, page } = &resolution {
        ms_log::runtime_log::log_warn(format!(
            "[typing] export: skipping клин '{}' size {}x{}: source page '{}' size is {}x{}",
            file.display(), clean[0], clean[1], page_path.display(), page[0], page[1]
        ));
    }
    resolution.loadable_file().map(Path::to_path_buf)
}

/// One page's клин snapshot for the export: the clean model's in-memory overlay when it holds
/// one (it includes unsaved edits), otherwise the decode of `clean_file()` — called only in that
/// case, because it probes the disk — or `None` when that yields no file.
///
/// READ-ONLY with respect to the model: a disk decode is never written back into it. Writing it
/// back would mark the page save-dirty, and the autosave would then overwrite the staged клин
/// with whatever the export happened to decode.
///
/// # Errors
/// The selected file cannot be read or decoded (localized message).
pub(super) fn load_clean_overlay_snapshot_for_export(
    clean_overlays_model: Option<&Arc<Mutex<CleanOverlaysModel>>>,
    page_idx: usize,
    clean_file: impl FnOnce() -> Option<PathBuf>,
) -> Result<Option<Arc<image::RgbaImage>>, String> {
    // A poisoned model lock is treated like "no in-memory overlay": the disk file is still the
    // loader's truth for this page, and export must not fail on another thread's panic.
    if let Some(model) = clean_overlays_model
        && let Ok(locked) = model.lock()
        && let Some(image) = locked.overlay_rgba(page_idx)
    {
        return Ok(Some(image));
    }
    load_clean_overlay_rgba_from_disk(clean_file().as_deref()).map(|image| image.map(Arc::new))
}

pub(super) fn load_clean_overlay_rgba_from_disk(
    clean_overlay_path: Option<&Path>,
) -> Result<Option<image::RgbaImage>, String> {
    let Some(clean_overlay_path) = clean_overlay_path else {
        return Ok(None);
    };
    let path_str = clean_overlay_path.to_string_lossy();
    let bytes = ms_storage::global::storage()
        .read(path_str.as_ref())
        .map_err(|err| {
            tf!("typing.errors.open_clean_overlay_error", clean_overlay_path = clean_overlay_path.display(), err = err)
        })?;
    let clean = ms_page_ops::page_decode::decode_page_image(&bytes)
        .map_err(|err| match err {
            ms_page_ops::page_decode::PageDecodeError::TooLarge(size) => {
                ms_log::runtime_log::log_warn(format!("[typing::export] clean overlay {} refused by the page limits: {size}", clean_overlay_path.display()));
                ms_project::page_too_large_message(clean_overlay_path, size)
            }
            other @ (ms_page_ops::page_decode::PageDecodeError::Io(_) | ms_page_ops::page_decode::PageDecodeError::Image(_)) => {
                tf!("typing.errors.open_clean_overlay_error", clean_overlay_path = clean_overlay_path.display(), err = other)
            }
        })?
        .to_rgba8();
    Ok(Some(clean))
}

pub(super) fn rasterize_textured_triangle(
    base_rgba: &mut [u8],
    base_size: [usize; 2],
    overlay_rgba: &[u8],
    overlay_size: [usize; 2],
    v0: ([f32; 2], [f32; 2]),
    v1: ([f32; 2], [f32; 2]),
    v2: ([f32; 2], [f32; 2]),
) {
    fn edge(a: [f32; 2], b: [f32; 2], p: [f32; 2]) -> f32 {
        (p[0] - a[0]) * (b[1] - a[1]) - (p[1] - a[1]) * (b[0] - a[0])
    }

    let area = edge(v0.0, v1.0, v2.0);
    if area.abs() <= f32::EPSILON {
        return;
    }
    let min_x = v0.0[0].min(v1.0[0]).min(v2.0[0]).floor().max(0.0) as i32;
    let max_x = v0.0[0]
        .max(v1.0[0])
        .max(v2.0[0])
        .ceil()
        .min(base_size[0].saturating_sub(1) as f32) as i32;
    let min_y = v0.0[1].min(v1.0[1]).min(v2.0[1]).floor().max(0.0) as i32;
    let max_y = v0.0[1]
        .max(v1.0[1])
        .max(v2.0[1])
        .ceil()
        .min(base_size[1].saturating_sub(1) as f32) as i32;
    if min_x > max_x || min_y > max_y {
        return;
    }

    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let p = [x as f32 + 0.5, y as f32 + 0.5];
            let w0 = edge(v1.0, v2.0, p) / area;
            let w1 = edge(v2.0, v0.0, p) / area;
            let w2 = edge(v0.0, v1.0, p) / area;
            if w0 < -0.0001 || w1 < -0.0001 || w2 < -0.0001 {
                continue;
            }

            let s = (w0 * v0.1[0] + w1 * v1.1[0] + w2 * v2.1[0]).clamp(0.0, 1.0);
            let t = (w0 * v0.1[1] + w1 * v1.1[1] + w2 * v2.1[1]).clamp(0.0, 1.0);
            let src = sample_overlay_bilinear_rgba(overlay_rgba, overlay_size, s, t);
            if src[3] == 0 {
                continue;
            }

            let dst_idx = (y as usize * base_size[0] + x as usize) * 4;
            blend_source_over(&mut base_rgba[dst_idx..dst_idx + 4], &src);
        }
    }
}

pub(super) fn sample_overlay_bilinear_rgba(rgba: &[u8], size: [usize; 2], s: f32, t: f32) -> [u8; 4] {
    let w = size[0].max(1);
    let h = size[1].max(1);
    if rgba.len() != w * h * 4 {
        return [0, 0, 0, 0];
    }
    if w == 1 || h == 1 {
        let x = if w == 1 {
            0
        } else {
            (s.clamp(0.0, 1.0) * (w.saturating_sub(1)) as f32).round() as usize
        };
        let y = if h == 1 {
            0
        } else {
            (t.clamp(0.0, 1.0) * (h.saturating_sub(1)) as f32).round() as usize
        };
        let idx = (y * w + x) * 4;
        return [rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]];
    }

    let fx = (s.clamp(0.0, 1.0) * w as f32 - 0.5).clamp(0.0, (w - 1) as f32);
    let fy = (t.clamp(0.0, 1.0) * h as f32 - 0.5).clamp(0.0, (h - 1) as f32);
    let x0 = fx.floor().clamp(0.0, (w - 1) as f32) as usize;
    let y0 = fy.floor().clamp(0.0, (h - 1) as f32) as usize;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let tx = fx - x0 as f32;
    let ty = fy - y0 as f32;

    let i00 = (y0 * w + x0) * 4;
    let i10 = (y0 * w + x1) * 4;
    let i01 = (y1 * w + x0) * 4;
    let i11 = (y1 * w + x1) * 4;

    let bilerp = |v00: f32, v10: f32, v01: f32, v11: f32| {
        let top = v00 + (v10 - v00) * tx;
        let bot = v01 + (v11 - v01) * tx;
        top + (bot - top) * ty
    };

    // Interpolate in premultiplied alpha to avoid matte-color fringing
    // on semi-transparent glyph edges during export.
    let a00 = rgba[i00 + 3] as f32 / 255.0;
    let a10 = rgba[i10 + 3] as f32 / 255.0;
    let a01 = rgba[i01 + 3] as f32 / 255.0;
    let a11 = rgba[i11 + 3] as f32 / 255.0;
    let out_a = bilerp(a00, a10, a01, a11).clamp(0.0, 1.0);
    if out_a <= f32::EPSILON {
        return [0, 0, 0, 0];
    }

    let mut out = [0u8; 4];
    for c in 0..3 {
        let p00 = (rgba[i00 + c] as f32 / 255.0) * a00;
        let p10 = (rgba[i10 + c] as f32 / 255.0) * a10;
        let p01 = (rgba[i01 + c] as f32 / 255.0) * a01;
        let p11 = (rgba[i11 + c] as f32 / 255.0) * a11;
        let out_p = bilerp(p00, p10, p01, p11).clamp(0.0, 1.0);
        let out_c = (out_p / out_a).clamp(0.0, 1.0);
        out[c] = (out_c * 255.0).round() as u8;
    }
    out[3] = (out_a * 255.0).round() as u8;
    out
}

pub(super) fn blend_source_over(dst: &mut [u8], src: &[u8]) {
    if dst.len() < 4 || src.len() < 4 {
        return;
    }
    let sa = src[3] as f32 / 255.0;
    if sa <= 0.0 {
        return;
    }
    let da = dst[3] as f32 / 255.0;
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 0.0 {
        dst[0] = 0;
        dst[1] = 0;
        dst[2] = 0;
        dst[3] = 0;
        return;
    }

    for c in 0..3 {
        let s = src[c] as f32 / 255.0;
        let d = dst[c] as f32 / 255.0;
        let out = (s * sa + d * da * (1.0 - sa)) / out_a;
        dst[c] = (out * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    dst[3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
}

/// The default (un-deformed) overlay quad in page UV, clockwise TL, TR, BR, BL: the geometry owner's
/// `footprint_quad_uv` under this tab's overlay policy — centre clamped to the overlay page bounds,
/// scale floored at 0.01, an angle within `f32::EPSILON` degrees of zero not applied, corners clamped
/// to the overlay out-of-page UV allowance.
pub(super) fn default_quad_uv_for_page(
    center_page_px: [f32; 2],
    overlay_size_px: [usize; 2],
    user_scale: f32,
    angle_deg: f32,
    page_size: [usize; 2],
) -> [[f32; 2]; 4] {
    let center = clamp_page_point(center_page_px, page_size);
    let rotation = if angle_deg.abs() > f32::EPSILON { angle_deg.to_radians() } else { 0.0 };
    let transform = ms_models::layer_model::manifest::TransformRec {
        cx: center[0],
        cy: center[1],
        rotation,
        scale: user_scale.max(0.01),
    };
    ms_models::layer_model::geometry::footprint_quad_uv(&transform, overlay_size_px, page_size, MAX_OUT_OF_BOUNDS_UV)
}

/// The export form of `TypingMaskLayer::clip_overlay_rgba_if_needed`: straight `overlay_rgba` clipped
/// against `mask` through the layer's page mesh. `Some` with the clipped pixels even when none
/// survived (the layer exports EMPTY); `None` when the mask has no painted pixel or the shapes do not
/// match (the layer exports unclipped).
pub(super) fn export_clip_overlay_rgba_if_needed(
    mask: &TypingMaskExportPage,
    overlay_size: [usize; 2],
    overlay_rgba: &[u8],
    overlay_deform_mesh: &TypingOverlayDeformMesh,
) -> Option<Vec<u8>> {
    if overlay_size[0] == 0 || overlay_size[1] == 0 {
        return None;
    }
    if overlay_rgba.len() != overlay_size[0] * overlay_size[1] * 4 {
        return None;
    }
    // A page whose mask has no painted pixel clips nothing (a cleared mask is no mask).
    if mask.width == 0 || mask.height == 0 || mask.data.len() != mask.width * mask.height || !mask.data.iter().any(|v| *v > 0) {
        return None;
    }

    let mut out = overlay_rgba.to_vec();
    for y in 0..overlay_size[1] {
        let tv = (y as f32 + 0.5) / overlay_size[1] as f32;
        for x in 0..overlay_size[0] {
            let tu = (x as f32 + 0.5) / overlay_size[0] as f32;
            let px_idx = (y * overlay_size[0] + x) * 4;
            if out[px_idx + 3] == 0 {
                continue;
            }
            let uv = sample_deform_mesh_uv(overlay_deform_mesh, tu, tv, [mask.width, mask.height]);
            if !export_sample_mask_active(mask, uv[0], uv[1]) {
                out[px_idx + 3] = 0;
            }
        }
    }
    // Returned even when no pixel survived: a layer fully outside the mask exports EMPTY.
    Some(out)
}

pub(super) fn export_sample_mask_active(mask: &TypingMaskExportPage, u: f32, v: f32) -> bool {
    if mask.width == 0 || mask.height == 0 {
        return false;
    }
    let x = (u.clamp(0.0, 1.0) * (mask.width.saturating_sub(1)) as f32).round() as usize;
    let y = (v.clamp(0.0, 1.0) * (mask.height.saturating_sub(1)) as f32).round() as usize;
    mask.data
        .get(y.saturating_mul(mask.width).saturating_add(x))
        .is_some_and(|v| *v > 0)
}

impl TypingTextOverlayLayer {
    pub(super) fn poll_export_jobs(&mut self, ctx: &egui::Context) -> bool {
        let Some(state) = self.export_rx.as_ref() else {
            return false;
        };
        let mut changed = false;
        loop {
            match state.rx.try_recv() {
                Ok(TypingExportEvent::Progress { done, total }) => {
                    self.export_status = TypingExportUiStatus::Running { done, total };
                    changed = true;
                }
                Ok(TypingExportEvent::Finished(result)) => {
                    self.export_rx = None;
                    match result {
                        Ok(result) => {
                            ms_log::trace_log!(
                                cat::PERSIST,
                                "export result=ok exported={} total={} destination={}",
                                result.exported,
                                result.total,
                                result.destination_name
                            );
                            for warning in &result.warnings {
                                ms_log::trace_log!(cat::PERSIST, "export warning={}", warning);
                            }
                            self.create_status_error = None;
                            self.export_status = TypingExportUiStatus::Success {
                                done: result.exported,
                                total: result.total,
                                warnings: result.warnings,
                            };
                        }
                        Err(err) => {
                            ms_log::trace_log!(cat::PERSIST, "export result=err err={}", err);
                            self.export_status = TypingExportUiStatus::Error {
                                message: err.clone(),
                            };
                            self.set_create_error(ctx, err);
                        }
                    }
                    changed = true;
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.export_rx = None;
                    let err = t!("typing.export.channel_error").to_string();
                    self.export_status = TypingExportUiStatus::Error {
                        message: err.clone(),
                    };
                    self.set_create_error(ctx, err);
                    changed = true;
                    break;
                }
            }
        }
        changed
    }

    /// Builds the text/image overlay export snapshot of ONE page from the CURRENT `self.overlays`,
    /// sorted bottom-to-top by unified band-Z (stable: equal Z keeps `self.overlays` order, the
    /// on-screen tie order). Skips overlays with a zero dimension or an RGBA buffer whose length does
    /// not match `w*h*4`. Hidden / hidden-group overlays are KEPT here (the PSD writer lists them);
    /// the flatten omits them through the composite plan.
    ///
    /// Contract: the caller MUST have made the page resident first (`ensure_raster_layers_for_page`),
    /// because a page's text overlays for migrated/v3 chapters are materialized into `self.overlays`
    /// only on load. Snapshotting before that silently drops their text.
    /// Test-only: the export builds its snapshots with the job's shared clips (`build_page_job`).
    #[cfg(test)]
    pub(super) fn export_overlay_snapshots_for_page(
        &self,
        page_idx: usize,
    ) -> Vec<TypingExportOverlaySnapshot> {
        self.export_overlay_snapshots_with_clips(page_idx, &self.export_surface_clips(page_idx))
    }

    /// [`Self::export_overlay_snapshots_for_page`] with the page's transformation-layer outline
    /// clips already built (shared with the raster snapshots of the same job).
    fn export_overlay_snapshots_with_clips(
        &self,
        page_idx: usize,
        clips: &HashMap<String, std::sync::Arc<transform_layer::clip::ExportSurfaceClip>>,
    ) -> Vec<TypingExportOverlaySnapshot> {
        let mut snapshots: Vec<TypingExportOverlaySnapshot> = Vec::new();
        for (overlay_idx, overlay) in self.overlays.iter().enumerate() {
            if overlay.page_idx != page_idx {
                continue;
            }
            if overlay.size_px[0] == 0 || overlay.size_px[1] == 0 {
                continue;
            }
            if overlay.source_rgba.len() != overlay.size_px[0] * overlay.size_px[1] * 4 {
                continue;
            }
            snapshots.push(TypingExportOverlaySnapshot {
                page_idx: overlay.page_idx,
                center_page_px: overlay.center_page_px,
                mask_clip_enabled: overlay.mask_clip_enabled,
                layer_idx: overlay.layer_idx,
                user_scale: overlay.user_scale,
                angle_deg: overlay.angle_deg,
                deform_mesh: overlay.deform_mesh.clone(),
                size_px: overlay.size_px,
                source_rgba: overlay.source_rgba.clone(),
                render_data_json: overlay.render_data_json.clone(),
                uid: overlay.uid.clone(),
                group_uid: overlay.group_uid.clone(),
                visible: overlay.visible,
                surface_clip: transform_layer::clip::export_surface_clip_for(overlay.surface_binding.as_ref(), clips),
                surface_vector: self.export_surface_vector(overlay_idx),
            });
        }
        // Bottom-to-top by the UNIFIED manual band-Z (same as the on-screen draw order), so the export
        // stacks text exactly as shown; `sort_by_key` is stable.
        snapshots.sort_by_key(|o| self.overlay_band_z(page_idx, &o.uid, o.layer_idx));
        snapshots
    }

    /// [`Self::export_overlay_snapshots_for_page`] for every page that has overlays, keyed by page.
    /// Test-only: the export builds its jobs page by page (`build_page_job`).
    #[cfg(test)]
    pub(super) fn build_export_overlay_snapshots(
        &self,
    ) -> HashMap<usize, Vec<TypingExportOverlaySnapshot>> {
        let mut pages: Vec<usize> = self.overlays.iter().map(|o| o.page_idx).collect();
        pages.sort_unstable();
        pages.dedup();
        pages
            .into_iter()
            .map(|page_idx| (page_idx, self.export_overlay_snapshots_for_page(page_idx)))
            .filter(|(_, snapshots)| !snapshots.is_empty())
            .collect()
    }

    /// Builds the export job of ONE page from the tab's current projection, or `None` (logged) when
    /// `page_idx` is not a page of `project`.
    ///
    /// Makes the page resident first (`ensure_raster_layers_for_page`, which also materializes its doc
    /// text into `self.overlays`), then snapshots its on-screen rasters (post-effects display RGBA,
    /// in-session transform / deform, uid, PS group), its overlays
    /// ([`Self::export_overlay_snapshots_for_page`]) and its `bands_by_page` / `groups_by_page`, so the
    /// flatten composites exactly what the canvas projection holds. Side-effect-free for the user:
    /// projecting a page may resolve `pending_select_raster_uid` and move the selection, so the
    /// selection is restored before returning. GUI thread, but no I/O beyond what the residency pass
    /// itself does. `output_path` is the page's own output file on a one-to-one route, else `None`.
    /// An already-resident page is NOT re-projected here: callers dispatch only once its projection is
    /// current with the shared `LayerDoc` (`drive_doc_sync_for_export` for the project export,
    /// `page_projection_current` for the flatten), or the job would compose a stale PS-tab edit.
    pub(super) fn build_page_job(
        &mut self,
        project: &ProjectData,
        page_idx: usize,
        output_path: Option<PathBuf>,
        mask: Option<TypingMaskExportPage>,
        export_format: TypingExportFormat,
        font_post_script_names: crate::psd_export::FontPostScriptNames,
    ) -> Option<TypingExportPageJob> {
        let Some(page) = project.pages.iter().find(|page| page.idx == page_idx) else {
            ms_log::runtime_log::log_warn(format!(
                "[typing] export: page {page_idx} is not a page of the open project; no job built"
            ));
            return None;
        };
        let saved_selected_raster = self.selected_raster_idx;
        let saved_selected_raster_page = self.selected_raster_page;
        let saved_selected_overlay = self.selected_overlay_idx;
        let saved_pending_select = self.pending_select_raster_uid.clone();

        self.ensure_raster_layers_for_page(page_idx);
        let clips = self.export_surface_clips(page_idx);
        let rasters: Vec<TypingExportRasterSnapshot> = self
            .raster_layers_by_page
            .get(&page_idx)
            .map(|layers| {
                layers
                    .iter()
                    .map(|l| TypingExportRasterSnapshot {
                        uid: l.uid.clone(),
                        group_uid: l.group_uid.clone(),
                        visible: l.visible,
                        opacity: l.opacity,
                        transform: l.transform,
                        deform: l.deform.clone(),
                        rgba: color_image_to_rgba(&l.image),
                        size_px: l.image.size,
                        mask_clip_enabled: l.mask_clip_enabled,
                        surface_clip: transform_layer::clip::export_surface_clip_for(l.surface_binding.as_ref(), &clips),
                    })
                    .collect()
            })
            .unwrap_or_default();

        // Restore the selection the projection may have changed (export is side-effect-free).
        self.selected_raster_idx = saved_selected_raster;
        self.selected_raster_page = saved_selected_raster_page;
        self.selected_overlay_idx = saved_selected_overlay;
        self.pending_select_raster_uid = saved_pending_select;

        // The overlay snapshot comes AFTER the residency pass above (ordering fix): the pass
        // (`ensure_raster_layers_for_page` -> `sync_from_doc`) MATERIALIZES the doc's text nodes of a
        // never-visited page into `self.overlays`; snapshotting earlier dropped that text.
        let overlays = self.export_overlay_snapshots_with_clips(page_idx, &clips);
        Some(TypingExportPageJob {
            page_idx,
            page_path: page.path.clone(),
            output_path,
            // The clean model writer's paths (same stem, including its fallback, as the overlay
            // loader); pure here, resolved on the export worker.
            clean_paths: Some(PageCleanPaths::for_writer(&project.paths, page)),
            clean_overlay_rgba: None,
            overlays,
            rasters,
            bands: self.bands_by_page.get(&page_idx).cloned().unwrap_or_default(),
            groups: self.groups_by_page.get(&page_idx).cloned().unwrap_or_default(),
            mask,
            export_format,
            layers_primary_dir: self.layers_primary_dir.clone(),
            layers_fallback_dir: self.layers_fallback_dir.clone(),
            font_post_script_names,
        })
    }

    /// Dispatches the whole-project export described by `request`.
    ///
    /// `font_post_script_names` is the panel's `identity -> PostScript name per face`
    /// snapshot, taken on the GUI thread at dispatch (the worker has no font list) and
    /// used only by the PSD writer; the PNG and PDF formats ignore it.
    ///
    /// Refuses, with a create-status error and no dispatch, when an export is already
    /// running, when the project has no pages, or when the request itself is impossible
    /// (see `resolve_export_route`) — the last one is checked HERE, on the GUI thread, so an
    /// invalid pairing never costs a spawned thread.
    ///
    /// The spawned worker first barriers the layer saver (forcing every held staging write out)
    /// so no disk fallback of the page flatten reads a stale `layers.json`.
    pub(super) fn request_export(
        &mut self,
        ctx: &egui::Context,
        project: &ProjectData,
        masks_snapshot: HashMap<usize, TypingMaskExportPage>,
        request: TypingExportRequest,
        font_post_script_names: crate::psd_export::FontPostScriptNames,
    ) {
        if self.export_rx.is_some() {
            self.set_create_error(ctx, t!("typing.export.already_running_error"));
            return;
        }
        if project.pages.is_empty() {
            self.set_create_error(ctx, t!("typing.export.no_pages_error"));
            return;
        }
        let route = match resolve_export_route(&request) {
            Ok(route) => route,
            Err(err) => {
                self.set_create_error(ctx, err);
                return;
            }
        };
        ms_log::trace_log!(
            cat::PERSIST,
            "export dispatch pages={} format={:?} repaginate={} route={:?}",
            project.pages.len(),
            request.format,
            request.repaginate.enabled,
            route
        );
        // Only a one-to-one route gives each source page an output file of its own; the
        // collecting routes name their output pages themselves (numbered slices, or PDF pages).
        let per_page_output: Option<(PathBuf, &str)> = match &route {
            TypingExportRoute::StreamedFiles { dir } => Some((
                dir.clone(),
                match request.format {
                    TypingExportFormat::Png => "png",
                    TypingExportFormat::Psd => "psd",
                    // `StreamedFiles` is never resolved for `Pdf`; the arm exists because the
                    // enum is project-owned and must be matched exhaustively.
                    TypingExportFormat::Pdf => "pdf",
                },
            )),
            TypingExportRoute::RepaginatedPng { .. } | TypingExportRoute::Pdf { .. } => None,
        };
        let export_format = request.format;
        let clean_overlays_model = self.clean_overlays_model.clone();

        // Phase 2 gate: the export trigger defers dispatch until the async whole-project preload PASS
        // drains, so by here the overlay/raster snapshots are built from materialized state for every
        // page that could load. This matters for migrated/v3 chapters: their text overlays for
        // never-visited pages are materialized only during load (`sync_from_doc`), so building the
        // overlay snapshot before the pages were resident silently dropped their text. A page can still
        // be non-resident here for a benign reason (the no-doc best-effort fallback, or a page whose
        // decode genuinely failed — the pass gives up on it to avoid hanging), so this is a diagnostic
        // guard, not a hard precondition — the in-function residency pass below materializes whatever it
        // can and a still-missing page is simply omitted from the export.
        if !self.all_pages_loaded(project) {
            ms_log::runtime_log::log_warn(
                "[typing] export: not all pages resident at dispatch; relying on the in-function \
                 residency pass to materialize overlays before snapshotting",
            );
        }

        // One job per page, each built from the doc projection (`build_page_job`): rasters, text and
        // bands/groups are snapshotted AFTER that page was made resident, so the export composites
        // EXACTLY what the canvas projection holds instead of re-reading `layers.json` from disk
        // (which silently dropped rasters: missing `_fx.png`, unflushed staging, ...).
        let pages: Vec<(usize, Option<PathBuf>)> = project
            .pages
            .iter()
            .map(|page| {
                let stem = page
                    .path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("page");
                (page.idx, per_page_output.as_ref().map(|(dir, ext)| dir.join(format!("{stem}.{ext}"))))
            })
            .collect();
        let jobs = pages
            .into_iter()
            .filter_map(|(page_idx, output_path)| {
                self.build_page_job(
                    project,
                    page_idx,
                    output_path,
                    masks_snapshot.get(&page_idx).cloned(),
                    export_format,
                    font_post_script_names.clone(),
                )
            })
            .collect::<Vec<_>>();
        let total_pages = jobs.len();
        self.export_status = TypingExportUiStatus::Running {
            done: 0,
            total: total_pages,
        };
        // The page flatten can fall back to the staging `layers.json` (text band-Z when a page has
        // no raster snapshot, rasters when the doc projection is empty). The layer saver may HOLD
        // enqueued writes for minutes under the autosave gate, so the worker barriers it first —
        // writing every held job into staging — before any page reads it. Cheap `Sender` clone here;
        // the barrier blocks the export worker, never the GUI thread. `None` = no saver (every
        // write was synchronous, nothing to wait for).
        let saver_handle = self
            .layer_doc
            .as_ref()
            .and_then(|doc| doc.lock().ok().and_then(|guard| guard.saver_handle()));
        let (tx, rx) = mpsc::channel::<TypingExportEvent>();
        thread::spawn(move || {
            if let Some(handle) = saver_handle {
                let failed_pages = handle.barrier_blocking();
                if !failed_pages.is_empty() {
                    ms_log::runtime_log::log_warn(format!(
                        "[typing] export: the layer saver reported failed staging text writes for pages \
                         {failed_pages:?}; a page that falls back to the staging manifest may export its \
                         previous layer order"
                    ));
                }
            }
            let result = export_typing_pages(jobs, request, clean_overlays_model, tx.clone());
            // The receiver is gone only when the tab dropped this export; there is nobody left
            // to hand the result to, so the send result is deliberately ignored.
            let _ = tx.send(TypingExportEvent::Finished(result));
        });
        self.export_rx = Some(TypingExportRenderState { rx });
    }

    pub(super) fn export_status_for_ui(&self) -> TypingExportUiStatus {
        self.export_status.clone()
    }
}

/// Loads the page source, composites its клин, PS rasters and text/image overlays and returns the
/// flat straight-RGBA8 page with its `(width, height)`. Shared by the PNG, PDF and PSD (composite
/// image) exports: [`resolve_flatten_input`] (worker I/O) followed by the pure [`flatten_page_rgba`].
///
/// # Errors
/// `typing.errors.open_page_error` when the page source cannot be read or decoded.
pub(crate) fn flatten_typing_export_page_rgba(
    job: &TypingExportPageJob,
) -> Result<(Vec<u8>, usize, usize), String> {
    let flat = flatten_page_rgba(resolve_flatten_input(job)?);
    let width = flat.width() as usize;
    let height = flat.height() as usize;
    Ok((flat.into_raw(), width, height))
}

/// Every in-memory input of one page flatten ([`flatten_page_rgba`]): the decoded source plus the
/// layers to composite over it, borrowed from an export job where possible (no RGBA copies).
pub(crate) struct FlattenPageInput<'a> {
    /// Page index: selects the `overlays` of this page and names the page in logs.
    pub(crate) page_idx: usize,
    /// The decoded page source, straight RGBA8. It becomes the output buffer.
    pub(crate) source: image::RgbaImage,
    /// The page's клин, drawn over the source at the top-left before any layer.
    pub(crate) clean: Option<&'a image::RgbaImage>,
    /// PS raster layers in stack order (their input order breaks band-Z ties).
    pub(crate) rasters: std::borrow::Cow<'a, [TypingExportRasterSnapshot]>,
    /// Text/image overlays in canonical order (bottom-to-top snapshot order); other pages' entries are
    /// ignored.
    pub(crate) overlays: &'a [TypingExportOverlaySnapshot],
    /// The bands every item's band-Z is looked up in (`ordering::band_z`).
    pub(crate) bands: std::borrow::Cow<'a, [ms_models::layer_model::ordering::Band]>,
    /// The PS unified groups folded by the composite plan (visibility + opacity).
    pub(crate) groups: std::borrow::Cow<'a, [ms_models::layer_model::persist::GroupMeta]>,
    /// The typing clip mask of the page, for mask-clipped rasters and overlays.
    pub(crate) mask: Option<&'a TypingMaskExportPage>,
}

/// Resolves the flatten input of `job` on the export worker: reads and decodes the page source
/// through the storage seam, and picks the raster / band / group source.
///
/// - `job.rasters` non-empty: the on-screen snapshot with the job's in-memory `bands` and `groups`.
/// - `job.rasters` empty: the disk fallback — rasters and groups from `layers.json`
///   (`persist::load_page_rasters`; a load failure is reported and yields no rasters) and the bands
///   from disk (`persist::load_page_bands`), which then also give the OVERLAY band-Z. Without a layers
///   dir there are no disk bands, so every overlay sits at Z 0 and snapshot order decides. When no
///   disk groups could be read, the job's in-memory `groups` fold the overlays.
///
/// # Errors
/// `typing.errors.open_page_error` when the page source cannot be read or decoded.
pub(crate) fn resolve_flatten_input(job: &TypingExportPageJob) -> Result<FlattenPageInput<'_>, String> {
    use ms_models::layer_model::persist;
    use std::borrow::Cow;
    let page_path_str = job.page_path.to_string_lossy();
    let page_bytes = ms_storage::global::storage()
        .read(page_path_str.as_ref())
        .map_err(|err| {
            tf!("typing.errors.open_page_error", job = job.page_path.display(), err = err)
        })?;
    let source = ms_page_ops::page_decode::decode_page_image(&page_bytes)
        .map_err(|err| match err {
            ms_page_ops::page_decode::PageDecodeError::TooLarge(size) => {
                ms_log::runtime_log::log_warn(format!("[typing::export] page {} ({}) refused by the page limits: {size}", job.page_idx, job.page_path.display()));
                ms_project::page_too_large_message(&job.page_path, size)
            }
            other @ (ms_page_ops::page_decode::PageDecodeError::Io(_) | ms_page_ops::page_decode::PageDecodeError::Image(_)) => {
                tf!("typing.errors.open_page_error", job = job.page_path.display(), err = other)
            }
        })?
        .to_rgba8();

    let (rasters, bands, groups) = if !job.rasters.is_empty() {
        (Cow::Borrowed(job.rasters.as_slice()), Cow::Borrowed(job.bands.as_slice()), Cow::Borrowed(job.groups.as_slice()))
    } else if let Some(primary) = job.layers_primary_dir.as_deref() {
        let fallback = job.layers_fallback_dir.as_deref();
        let disk_bands = persist::load_page_bands(primary, fallback, job.page_idx);
        match persist::load_page_rasters(primary, fallback, job.page_idx) {
            Ok(loaded) => {
                let rasters: Vec<TypingExportRasterSnapshot> = loaded
                    .layers
                    .into_iter()
                    .map(|l| TypingExportRasterSnapshot {
                        rgba: l.image.pixels.iter().flat_map(|p| p.to_srgba_unmultiplied()).collect(),
                        size_px: l.image.size,
                        uid: l.uid,
                        group_uid: l.group_uid,
                        visible: l.visible,
                        opacity: l.opacity,
                        transform: l.transform,
                        deform: l.deform,
                        mask_clip_enabled: l.mask_clip.unwrap_or(false),
                        // The disk fallback projects no transformation layers (known gap: a raster
                        // flattened from disk exports without its outline clip).
                        surface_clip: None,
                    })
                    .collect();
                (Cow::Owned(rasters), Cow::Owned(disk_bands), Cow::Owned(loaded.groups))
            }
            Err(err) => {
                eprintln!(
                    "WARN typing::flatten_export_failed_to_load_rasters page={} err={err}",
                    job.page_idx
                );
                (Cow::Owned(Vec::new()), Cow::Owned(disk_bands), Cow::Borrowed(job.groups.as_slice()))
            }
        }
    } else {
        (Cow::Owned(Vec::new()), Cow::Owned(Vec::new()), Cow::Borrowed(job.groups.as_slice()))
    };

    Ok(FlattenPageInput {
        page_idx: job.page_idx,
        source,
        clean: job.clean_overlay_rgba.as_deref(),
        rasters,
        overlays: &job.overlays,
        bands,
        groups,
        mask: job.mask.as_ref(),
    })
}

/// One composite-plan item of the flatten: an index into `FlattenPageInput::rasters` or `::overlays`.
#[derive(Clone, Copy)]
enum FlattenItem {
    Raster(usize),
    Overlay(usize),
}

/// Composites `input` into one flat straight-RGBA8 page (the source buffer, consumed, so no page copy).
///
/// Pure: no I/O. Order, visibility and the PS group fold come from `ordering::composite_plan`: rasters
/// (stack order) and this page's overlays (snapshot order) are planned together, bottom-to-top by
/// `(band-Z, raster below text)`, an invisible / hidden-group / zero-opacity item is omitted, and each
/// kept item is drawn with its folded opacity. An effective opacity of 1.0 leaves the item's pixels
/// untouched (byte-identical to the pre-plan flatten); below 1.0 its alpha is scaled once. A NaN
/// opacity (item or group) omits the item and is logged once per call.
pub(crate) fn flatten_page_rgba(input: FlattenPageInput<'_>) -> image::RgbaImage {
    use ms_models::layer_model::ordering::{CompositeItem, GroupFold, composite_plan};
    let FlattenPageInput {
        page_idx,
        source: mut base,
        clean,
        rasters,
        overlays,
        bands,
        groups,
        mask,
    } = input;
    let base_w = base.width() as usize;
    let base_h = base.height() as usize;
    let base_rgba: &mut [u8] = &mut base;

    if let Some(clean) = clean {
        composite_overlay_full_image_over(
            base_rgba,
            [base_w, base_h],
            clean.as_raw(),
            [clean.width() as usize, clean.height() as usize],
        );
    }

    // Rasters first, then this page's overlays: the plan's stable sort keeps this input order within
    // one (band-Z, kind) rank, which is exactly the pre-plan tie rule (raster stack order, snapshot order).
    let mut slots: Vec<FlattenItem> = Vec::with_capacity(rasters.len() + overlays.len());
    let mut items: Vec<CompositeItem<'_>> = Vec::with_capacity(rasters.len() + overlays.len());
    for (i, r) in rasters.iter().enumerate() {
        slots.push(FlattenItem::Raster(i));
        items.push(raster_composite_item(&r.uid, r.group_uid.as_deref(), r.visible, r.opacity));
    }
    for (i, ov) in overlays.iter().enumerate() {
        if ov.page_idx != page_idx {
            continue;
        }
        slots.push(FlattenItem::Overlay(i));
        items.push(text_composite_item(&ov.uid, ov.layer_idx, ov.group_uid.as_deref(), ov.visible));
    }
    let folds: Vec<GroupFold<'_>> = groups.iter().map(GroupFold::from).collect();
    if items.iter().any(|item| item.opacity.is_nan()) || folds.iter().any(|group| group.opacity.is_nan()) {
        ms_log::runtime_log::log_warn(format!(
            "[typing] export: page {page_idx} has a layer or PS group with a NaN opacity; the affected \
             layers are left out of the flattened page"
        ));
    }

    for step in composite_plan(&bands, &folds, &items) {
        match slots[step.item] {
            FlattenItem::Overlay(i) => {
                let overlay = &overlays[i];
                // A «Векторный» text: its page-px product, blitted at its origin (the raster mesh
                // below stays the fallback of a refused render).
                if let Some(pixels) = overlay.surface_vector.as_ref().and_then(|export| resolve_surface_vector(export, &overlay.uid)) {
                    let mut clipped_rgba = export_vector_clipped_rgba(mask, overlay, &pixels, [base_w, base_h]);
                    scale_alpha_in_place(&mut clipped_rgba, step.opacity);
                    composite_overlay_at_page_position_over(base_rgba, [base_w, base_h], clipped_rgba.as_slice(), pixels.size_px, pixels.origin_page_px);
                    continue;
                }
                let deform_mesh = export_overlay_deform_mesh_for_page(overlay, [base_w, base_h]);
                let mut clipped_rgba = export_overlay_clipped_rgba(mask, overlay, &deform_mesh, [base_w, base_h]);
                scale_alpha_in_place(&mut clipped_rgba, step.opacity);
                if let Some(top_left_px) = direct_overlay_blit_top_left_px(overlay) {
                    composite_overlay_at_page_position_over(
                        base_rgba,
                        [base_w, base_h],
                        clipped_rgba.as_slice(),
                        overlay.size_px,
                        top_left_px,
                    );
                } else {
                    composite_overlay_mesh_over_page(
                        base_rgba,
                        [base_w, base_h],
                        clipped_rgba.as_slice(),
                        overlay.size_px,
                        &deform_mesh,
                    );
                }
            }
            FlattenItem::Raster(i) => {
                let r = &rasters[i];
                let [w, h] = r.size_px;
                if w == 0 || h == 0 || r.rgba.len() != w * h * 4 {
                    continue;
                }
                // The layer's effective mesh from the one geometry owner: the deform mesh when present
                // (matching the canvas), else the 2×2 affine quad. Constructed directly (not via
                // `TypingOverlayDeformMesh::new`) to skip its page clamping — a raster may extend off-page.
                let effective = ms_models::layer_model::geometry::effective_mesh(&r.transform, r.deform.as_ref(), [w, h]);
                let mesh = TypingOverlayDeformMesh {
                    cols: effective.cols,
                    rows: effective.rows,
                    points_px: effective.points_px,
                };
                // Mask-clip ON → clip the raster to the page mask through its mesh (same as on-screen
                // `clipped_image` and the text-overlay export clip), so it exports WITHOUT pixels outside
                // the mask. Falls back to unclipped only if there is no mask snapshot.
                let mut rgba = if r.mask_clip_enabled {
                    mask.and_then(|mask| {
                        export_clip_overlay_rgba_if_needed(mask, [w, h], r.rgba.as_slice(), &mesh)
                    })
                    .unwrap_or_else(|| r.rgba.clone())
                } else {
                    r.rgba.clone()
                };
                // Composed with the mask clip: only the part inside the transformation layer's
                // outline exports (nothing when no pixel of the raster is inside).
                if let Some(coverage) = r.surface_clip.as_deref().and_then(|clip| clip.coverage([base_w, base_h])) {
                    transform_layer::clip::apply_coverage_to_rgba(&mut rgba, [w, h], mesh.cols, mesh.rows, &mesh.points_px, coverage);
                }
                scale_alpha_in_place(&mut rgba, step.opacity);
                composite_overlay_mesh_over_page(base_rgba, [base_w, base_h], &rgba, [w, h], &mesh);
            }
        }
    }

    base
}

/// Multiplies every alpha byte of straight `rgba` by `opacity` (a composite-plan step opacity, finite
/// and in `(0, 1]`). Exactly 1.0 (or more) leaves the buffer untouched, so a full-opacity layer stays
/// byte-identical; otherwise `round(a * opacity)`, clamped to the byte range.
fn scale_alpha_in_place(rgba: &mut [u8], opacity: f32) {
    if opacity >= 1.0 {
        return;
    }
    for px in rgba.as_chunks_mut::<4>().0 {
        // Clamped to 0..=255 first, so the cast cannot truncate.
        px[3] = (f32::from(px[3]) * opacity).round().clamp(0.0, 255.0) as u8;
    }
}

/// The overlay's pixels as the PNG and PSD export write them: clipped by the page mask when its mask
/// clip is on and the page has a painted mask, and by its transformation layer's outline when it is
/// bound with the warp on (`page_size` = the flattened page's `[width, height]`). A layer with no
/// pixel left inside its clips comes back fully transparent, never unclipped.
pub(crate) fn export_overlay_clipped_rgba(
    mask: Option<&TypingMaskExportPage>,
    overlay: &TypingExportOverlaySnapshot,
    deform_mesh: &TypingOverlayDeformMesh,
    page_size: [usize; 2],
) -> Vec<u8> {
    let mut rgba = if overlay.mask_clip_enabled {
        mask
            .and_then(|mask| {
                export_clip_overlay_rgba_if_needed(
                    mask,
                    overlay.size_px,
                    overlay.source_rgba.as_slice(),
                    deform_mesh,
                )
            })
            .unwrap_or_else(|| overlay.source_rgba.clone())
    } else {
        overlay.source_rgba.clone()
    };
    if let Some(coverage) = overlay.surface_clip.as_deref().and_then(|clip| clip.coverage(page_size)) {
        transform_layer::clip::apply_coverage_to_rgba(&mut rgba, overlay.size_px, deform_mesh.cols, deform_mesh.rows, &deform_mesh.points_px, coverage);
    }
    rgba
}

pub(crate) fn composite_overlay_full_image_over(
    base_rgba: &mut [u8],
    base_size: [usize; 2],
    overlay_rgba: &[u8],
    overlay_size: [usize; 2],
) {
    if base_size[0] == 0 || base_size[1] == 0 || overlay_size[0] == 0 || overlay_size[1] == 0 {
        return;
    }
    if base_rgba.len() != base_size[0] * base_size[1] * 4 {
        return;
    }
    if overlay_rgba.len() != overlay_size[0] * overlay_size[1] * 4 {
        return;
    }
    let w = base_size[0].min(overlay_size[0]);
    let h = base_size[1].min(overlay_size[1]);
    for y in 0..h {
        for x in 0..w {
            let dst_idx = (y * base_size[0] + x) * 4;
            let src_idx = (y * overlay_size[0] + x) * 4;
            blend_source_over(
                &mut base_rgba[dst_idx..dst_idx + 4],
                &overlay_rgba[src_idx..src_idx + 4],
            );
        }
    }
}

pub(crate) fn composite_overlay_at_page_position_over(
    base_rgba: &mut [u8],
    base_size: [usize; 2],
    overlay_rgba: &[u8],
    overlay_size: [usize; 2],
    top_left_px: [i32; 2],
) {
    if base_size[0] == 0 || base_size[1] == 0 || overlay_size[0] == 0 || overlay_size[1] == 0 {
        return;
    }
    if base_rgba.len() != base_size[0] * base_size[1] * 4 {
        return;
    }
    if overlay_rgba.len() != overlay_size[0] * overlay_size[1] * 4 {
        return;
    }

    let base_w_i32 = i32::try_from(base_size[0]).unwrap_or(i32::MAX);
    let base_h_i32 = i32::try_from(base_size[1]).unwrap_or(i32::MAX);
    let overlay_w_i32 = i32::try_from(overlay_size[0]).unwrap_or(i32::MAX);
    let overlay_h_i32 = i32::try_from(overlay_size[1]).unwrap_or(i32::MAX);
    let start_x = top_left_px[0].max(0);
    let start_y = top_left_px[1].max(0);
    let end_x = top_left_px[0].saturating_add(overlay_w_i32).min(base_w_i32);
    let end_y = top_left_px[1].saturating_add(overlay_h_i32).min(base_h_i32);
    if start_x >= end_x || start_y >= end_y {
        return;
    }

    for dst_y in start_y..end_y {
        let src_y = dst_y - top_left_px[1];
        for dst_x in start_x..end_x {
            let src_x = dst_x - top_left_px[0];
            let dst_idx = (dst_y as usize * base_size[0] + dst_x as usize) * 4;
            let src_idx = (src_y as usize * overlay_size[0] + src_x as usize) * 4;
            blend_source_over(
                &mut base_rgba[dst_idx..dst_idx + 4],
                &overlay_rgba[src_idx..src_idx + 4],
            );
        }
    }
}

pub(crate) fn composite_overlay_mesh_over_page(
    base_rgba: &mut [u8],
    base_size: [usize; 2],
    overlay_rgba: &[u8],
    overlay_size: [usize; 2],
    deform_mesh: &TypingOverlayDeformMesh,
) {
    if base_size[0] == 0 || base_size[1] == 0 || overlay_size[0] == 0 || overlay_size[1] == 0 {
        return;
    }
    if base_rgba.len() != base_size[0] * base_size[1] * 4 {
        return;
    }
    if overlay_rgba.len() != overlay_size[0] * overlay_size[1] * 4 {
        return;
    }
    if deform_mesh.cols < 2 || deform_mesh.rows < 2 {
        return;
    }

    for row in 0..(deform_mesh.rows - 1) {
        let t0 = row as f32 / (deform_mesh.rows - 1) as f32;
        let t1 = (row + 1) as f32 / (deform_mesh.rows - 1) as f32;
        for col in 0..(deform_mesh.cols - 1) {
            let s0 = col as f32 / (deform_mesh.cols - 1) as f32;
            let s1 = (col + 1) as f32 / (deform_mesh.cols - 1) as f32;
            // Raw page-pixel corners (NO clamping to the page rect): the triangle rasterizer below
            // already clips pixel iteration to the page bounds, so clamping the vertices would only
            // distort geometry that extends off-page — e.g. a scaled-up raster, making its scale
            // appear ignored. Off-page parts are correctly clipped by the rasterizer's bbox.
            let p00 = deform_mesh.point(col, row);
            let p10 = deform_mesh.point(col + 1, row);
            let p01 = deform_mesh.point(col, row + 1);
            let p11 = deform_mesh.point(col + 1, row + 1);

            rasterize_textured_triangle(
                base_rgba,
                base_size,
                overlay_rgba,
                overlay_size,
                (p00, [s0, t0]),
                (p10, [s1, t0]),
                (p01, [s0, t1]),
            );
            rasterize_textured_triangle(
                base_rgba,
                base_size,
                overlay_rgba,
                overlay_size,
                (p01, [s0, t1]),
                (p10, [s1, t0]),
                (p11, [s1, t1]),
            );
        }
    }
}

pub(crate) fn direct_overlay_blit_top_left_px(overlay: &TypingExportOverlaySnapshot) -> Option<[i32; 2]> {
    if overlay.deform_mesh.is_some()
        || overlay.angle_deg.abs() > 1e-4
        || (overlay.user_scale - 1.0).abs() > 1e-4
    {
        return None;
    }
    Some([
        (overlay.center_page_px[0] - overlay.size_px[0] as f32 * 0.5).round() as i32,
        (overlay.center_page_px[1] - overlay.size_px[1] as f32 * 0.5).round() as i32,
    ])
}

pub(crate) fn export_overlay_deform_mesh_for_page(
    overlay: &TypingExportOverlaySnapshot,
    page_size: [usize; 2],
) -> TypingOverlayDeformMesh {
    overlay.deform_mesh.clone().unwrap_or_else(|| {
        default_deform_mesh_for_page(
            overlay.center_page_px,
            overlay.size_px,
            overlay.user_scale,
            overlay.angle_deg,
            page_size,
        )
    })
}

#[cfg(test)]
mod png_encode_tests {
    use super::*;
    use image::ImageEncoder;

    /// The project PNG export must stay byte-identical after moving onto `image_encode`:
    /// compare against the pre-move reference call (a bare `PngEncoder` with RGBA8).
    #[test]
    fn export_png_bytes_match_the_bare_png_encoder() {
        let (width_px, height_px) = (37u32, 23u32);
        let rgba: Vec<u8> = (0..width_px * height_px * 4).map(|i| u8::try_from((i * 31 + i / 7) % 256).unwrap_or(0)).collect();
        let mut reference = Vec::new();
        image::codecs::png::PngEncoder::new(&mut reference).write_image(&rgba, width_px, height_px, image::ColorType::Rgba8.into()).expect("reference encode");
        let bytes = encode_export_page_png(&rgba, width_px, height_px, Path::new("page.png")).expect("export encode");
        assert_eq!(bytes, reference);
    }

    #[test]
    fn export_png_rejects_a_mismatched_buffer_instead_of_panicking() {
        assert!(encode_export_page_png(&[0u8; 15], 2, 2, Path::new("page.png")).is_err());
        assert!(encode_export_page_png(&[0u8; 17], 2, 2, Path::new("page.png")).is_err());
    }

    /// A format side limit is its own message naming the size, the format and the limit, not the
    /// generic save error.
    #[test]
    fn a_side_limit_maps_to_its_own_message() {
        let err = crate::image_encode::EncodeError::SideTooLarge { format: crate::image_encode::ImageSaveFormat::WebpLossless, width: 760, height: 20_000, max: 16_384 };
        let text = export_encode_error_text(&err, Path::new("/home/u/out/012.webp"));
        assert_eq!(text, tf!("typing.export.format_side_limit_error", page = "012.webp", width = 760, height = 20_000, format = "WebP", max = 16_384));
        assert!(text.contains("16384") && text.contains("WebP"), "{text}");
    }
}

/// The one-to-one pool's failure handling: a worker that unwinds is a reported failure, never a
/// page that silently goes missing from a "successful" run. No file is touched: the page export
/// is injected.
#[cfg(test)]
mod streamed_export_tests {
    use super::*;

    /// Page index whose export unwinds in [`export_panicking_on_page_one`].
    const PANICKING_PAGE_IDX: usize = 1;

    fn export_panicking_on_page_one(job: TypingExportPageJob) -> Result<Vec<String>, String> {
        assert_ne!(job.page_idx, PANICKING_PAGE_IDX, "deliberate test panic while exporting a page");
        Ok(Vec::new())
    }

    fn export_ok(_job: TypingExportPageJob) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }

    fn jobs(count: usize) -> Vec<TypingExportPageJob> {
        (0..count)
            .map(|page_idx| TypingExportPageJob {
                page_idx,
                page_path: PathBuf::from(format!("page{page_idx}.png")),
                output_path: Some(PathBuf::from(format!("page{page_idx}.psd"))),
                clean_paths: None,
                clean_overlay_rgba: None,
                overlays: Vec::new(),
                rasters: Vec::new(),
                bands: Vec::new(),
                groups: Vec::new(),
                mask: None,
                export_format: TypingExportFormat::Psd,
                layers_primary_dir: None,
                layers_fallback_dir: None,
                font_post_script_names: crate::psd_export::FontPostScriptNames::default(),
            })
            .collect()
    }

    #[test]
    fn a_panicking_page_worker_fails_the_streamed_run() {
        let (progress_tx, progress_rx) = mpsc::channel::<TypingExportEvent>();
        let outcome = export_typing_pages_streamed(jobs(4), "out".to_owned(), progress_tx, export_panicking_on_page_one);
        drop(progress_rx);
        let Err(err) = outcome else {
            panic!("a page lost to a panicking worker must fail the run");
        };
        // With two or more workers the survivors drain the queue (3 written); a single-worker pool
        // dies with the rest of the queue (1 written). Either way the run is a failure.
        let candidates: Vec<String> = (1..=3).map(|done| tf!("typing.export.worker_failed_error", done = done, total = 4)).collect();
        assert!(candidates.contains(&err), "{err}");
    }

    #[test]
    fn a_clean_streamed_run_reports_every_page() {
        let (progress_tx, progress_rx) = mpsc::channel::<TypingExportEvent>();
        let outcome = export_typing_pages_streamed(jobs(3), "out".to_owned(), progress_tx, export_ok).expect("no page fails");
        assert_eq!((outcome.exported, outcome.total), (3, 3));
        let last = progress_rx.try_iter().last();
        assert!(matches!(last, Some(TypingExportEvent::Progress { done: 3, total: 3 })), "the last progress event reports every page");
    }
}

/// The PSD custom-font pre-pass (`prepare_custom_font_export`): names installed into every job,
/// one face per recipe, files only when bundling, sanitized file names, failures as warnings.
/// Compiles through a fake counting service (no real font, no disk cache); files go to a unique
/// temp directory removed by each test.
#[cfg(test)]
mod custom_font_export_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use super::*;
    use crate::custom_fonts::export::CustomFontUseKey;
    use crate::custom_fonts::export::test_support::{FAKE_SOURCES, export_resolver, recipe};
    use crate::custom_fonts::identity::ADHOC_CUSTOM_FONT_IDENTITY;

    const SAVED_ID: &str = "MSCustom-0123456789abcdef";

    /// A unique, initially empty scratch directory; removed on drop.
    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "ms-typing-psd-custom-fonts-{tag}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&dir).expect("create scratch dir");
            Self(dir)
        }

        fn file_names(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&self.0)
                .expect("read scratch dir")
                .map(|entry| entry.expect("dir entry").file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            if let Err(err) = std::fs::remove_dir_all(&self.0) {
                eprintln!("could not remove scratch dir {}: {err}", self.0.display());
            }
        }
    }

    fn overlay(text_params: Value) -> TypingExportOverlaySnapshot {
        TypingExportOverlaySnapshot {
            surface_clip: None,
            surface_vector: None,
            page_idx: 0,
            center_page_px: [0.0, 0.0],
            mask_clip_enabled: false,
            layer_idx: 0,
            user_scale: 1.0,
            angle_deg: 0.0,
            deform_mesh: None,
            size_px: [1, 1],
            source_rgba: vec![0, 0, 0, 255],
            render_data_json: Some(json!({ "text_params": text_params })),
            uid: "ov".into(),
            group_uid: None,
            visible: true,
        }
    }

    fn job(page_idx: usize, overlays: Vec<TypingExportOverlaySnapshot>) -> TypingExportPageJob {
        TypingExportPageJob {
            page_idx,
            page_path: PathBuf::from(format!("page{page_idx}.png")),
            output_path: None,
            clean_paths: None,
            clean_overlay_rgba: None,
            overlays,
            rasters: Vec::new(),
            bands: Vec::new(),
            groups: Vec::new(),
            mask: None,
            export_format: TypingExportFormat::Psd,
            layers_primary_dir: None,
            layers_fallback_dir: None,
            font_post_script_names: crate::psd_export::FontPostScriptNames::default(),
        }
    }

    fn adhoc_params(weight_b: f32) -> Value {
        json!({ "schema": 2, "text": "x", "font": ADHOC_CUSTOM_FONT_IDENTITY, "font_recipe": recipe(FAKE_SOURCES, weight_b).to_json() })
    }

    /// Two pages: two ad-hoc layers sharing one recipe, a saved font, and a real font.
    fn chapter() -> Vec<TypingExportPageJob> {
        vec![
            job(0, vec![overlay(adhoc_params(0.5)), overlay(json!({ "schema": 2, "text": "x", "font": "Alpha-Regular" }))]),
            job(1, vec![overlay(adhoc_params(0.5)), overlay(json!({ "schema": 2, "text": "x", "font": SAVED_ID }))]),
        ]
    }

    #[test]
    fn bundling_writes_one_file_per_recipe_and_names_every_job() {
        let calls = Arc::new(AtomicUsize::new(0));
        let resolver = export_resolver(vec![(SAVED_ID.to_owned(), "Saved".to_owned(), recipe(FAKE_SOURCES, 3.0))], &calls);
        let dir = ScratchDir::new("bundle");
        let mut jobs = chapter();
        let warnings = prepare_custom_font_export(&mut jobs, &resolver, Some(&dir.0));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 2, "one compile per distinct recipe");
        let adhoc_key = CustomFontUseKey::AdHoc(recipe(FAKE_SOURCES, 0.5).to_json().to_string());
        let saved_key = CustomFontUseKey::Saved(SAVED_ID.to_ascii_lowercase());
        let adhoc_name = jobs[0].font_post_script_names.custom_face_name(&adhoc_key).expect("ad-hoc face installed").to_owned();
        let saved_name = jobs[0].font_post_script_names.custom_face_name(&saved_key).expect("saved face installed").to_owned();
        for job in &jobs {
            assert_eq!(job.font_post_script_names.custom_face_name(&adhoc_key), Some(adhoc_name.as_str()));
            assert_eq!(job.font_post_script_names.custom_face_name(&saved_key), Some(saved_name.as_str()));
        }
        let mut expected = vec![format!("{adhoc_name}.ttf"), format!("{saved_name}.ttf")];
        expected.sort();
        assert_eq!(dir.file_names(), expected);
        let bytes = std::fs::read(dir.0.join(format!("{adhoc_name}.ttf"))).expect("bundled face");
        assert_eq!(bytes, vec![7_u8; 16], "the compiled face's bytes are written as is");
    }

    #[test]
    fn a_saved_fonts_own_kerning_is_baked_into_the_written_file() {
        use crate::custom_fonts::export::test_support::{fixed_bytes_service, real_face_bytes, resolver};
        use ms_custom_fonts::KerningPairPerMille;

        let Some(real) = real_face_bytes() else {
            return;
        };
        let service = fixed_bytes_service(real.clone(), Arc::new(AtomicUsize::new(0)));
        let saved = vec![(SAVED_ID.to_owned(), "Saved".to_owned(), recipe(FAKE_SOURCES, 0.5))];
        let resolver = CustomFontExportResolver::with_service(saved, resolver(), service)
            .with_own_kerning(|_| vec![KerningPairPerMille { left: 'A', right: 'V', em: -150.0 }]);
        ms_i18n::set_locale(&ms_i18n::LocaleTag::english()).expect("embedded English catalog installs");
        let dir = ScratchDir::new("own-kerning");
        // The ad-hoc layers use the SAME recipe as the saved font: one face, one file, a conflict.
        let mut jobs = chapter();
        let warnings = prepare_custom_font_export(&mut jobs, &resolver, Some(&dir.0));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("Saved"), "{}", warnings[0]);
        let [file] = dir.file_names().try_into().expect("one bundled file");
        let written = std::fs::read(dir.0.join(file)).expect("bundled face");
        assert_ne!(written, real, "the written copy differs from the cached face");
        let face = ttf_parser::Face::parse(&written, 0).expect("the written face parses");
        let (a, v) = (face.glyph_index('A').expect("A"), face.glyph_index('V').expect("V"));
        let value = face.tables().kern.and_then(|kern| kern.subtables.into_iter().find_map(|subtable| subtable.glyphs_kerning(a, v)));
        assert_eq!(value, Some(-150));
    }

    #[test]
    fn without_bundling_names_are_installed_but_no_file_is_written() {
        let calls = Arc::new(AtomicUsize::new(0));
        let resolver = export_resolver(vec![(SAVED_ID.to_owned(), "Saved".to_owned(), recipe(FAKE_SOURCES, 3.0))], &calls);
        let dir = ScratchDir::new("nobundle");
        let mut jobs = chapter();
        let warnings = prepare_custom_font_export(&mut jobs, &resolver, None);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(jobs[1].font_post_script_names.custom_face_name(&CustomFontUseKey::Saved(SAVED_ID.to_ascii_lowercase())).is_some());
        assert!(dir.file_names().is_empty());
    }

    #[test]
    fn a_failed_font_is_a_warning_and_keeps_no_installed_name() {
        let calls = Arc::new(AtomicUsize::new(0));
        // The saved font is not in the resolver: it fails; the ad-hoc one still resolves.
        let resolver = export_resolver(Vec::new(), &calls);
        // The active catalog is empty until a locale is installed; the assertion reads the text.
        ms_i18n::set_locale(&ms_i18n::LocaleTag::english()).expect("embedded English catalog installs");
        let dir = ScratchDir::new("fail");
        let mut jobs = chapter();
        let warnings = prepare_custom_font_export(&mut jobs, &resolver, Some(&dir.0));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains(SAVED_ID), "{}", warnings[0]);
        assert!(jobs[1].font_post_script_names.custom_face_name(&CustomFontUseKey::Saved(SAVED_ID.to_ascii_lowercase())).is_none());
        assert_eq!(dir.file_names().len(), 1, "only the healthy face is bundled");
    }

    #[test]
    fn a_chapter_without_custom_fonts_resolves_nothing() {
        let calls = Arc::new(AtomicUsize::new(0));
        let resolver = export_resolver(Vec::new(), &calls);
        let dir = ScratchDir::new("none");
        let mut jobs = vec![job(0, vec![overlay(json!({ "schema": 2, "text": "x", "font": "Alpha-Regular" }))])];
        assert!(prepare_custom_font_export(&mut jobs, &resolver, Some(&dir.0)).is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(dir.file_names().is_empty());
    }

    #[test]
    fn bundled_file_names_are_sanitized() {
        let dir = ScratchDir::new("sanitize");
        let bytes: Vec<u8> = vec![1, 2, 3];
        let content_id = crate::render_next::font_content_id(&bytes);
        let byte_len = bytes.len();
        let bytes: crate::render_next::FontBytes = Arc::new(bytes);
        let face = Arc::new(crate::custom_fonts::service::CompiledFace {
            content_id,
            byte_len,
            bytes: Arc::clone(&bytes),
            post_script_name: "MS/Custom:1?".to_owned(),
            family_name: "MS Custom 1".to_owned(),
            key: ms_custom_fonts::RecipeKey([0_u8; 32]),
            report: None,
        });
        assert!(write_bundled_custom_fonts(&[BundledFontFile { face, bytes }], &dir.0).is_empty());
        assert_eq!(dir.file_names(), vec!["MS_Custom_1_.ttf".to_owned()]);
    }
}
