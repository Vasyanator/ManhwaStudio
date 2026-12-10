/*
File: crates/ms-tab-cleaning/src/tools/watermark_templates/store_jobs.rs

Purpose:
The one-slot job runner of the «Водяные знаки» tool: every call into the template store
(`ms_watermark::TemplateStore`, blocking file I/O) runs here, one job at a time, on a
`ms_thread` worker, and its answer comes back through an `mpsc` channel the tool polls from
`draw_overlay_ui`.

Key structures:
- `StoreRequest`: what a job does (list, rename, delete, create or save a built library).
- `LibraryRow`: one store folder as the worker hands it to the GUI (summary + decoded preview,
  or a damaged folder).
- `StoreJobOutcome`: a job's answer: the mutation's failure, if any, and a FRESH listing.
- `StoreJobRunner`: the slot (start, poll, join on drop).

Notes:
- Every job ends with a full list of the store, previews decoded and downscaled on the worker,
  so "list after every mutation" needs no second job and the GUI never decodes.
- Previews are downscaled to at most `PREVIEW_MAX_SIDE_PX` per side, so the one texture the
  panel uploads per template is provably small (a template frame may be up to 1100 px).
- Logs (`ms_log::runtime_log`, tag `[cleaning::watermark_templates]`): start, finish and every
  error of every job, with the store root and the template id.
*/

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use eframe::egui;
use ms_log::runtime_log;
use ms_thread::JoinHandle;
use ms_watermark::{Library, ListEntry, StoreError, TemplateId, TemplateStore, TemplateSummary};

/// Log tag of every line this tool writes.
pub(super) const LOG_TAG: &str = "[cleaning::watermark_templates]";

/// Largest preview side handed to the GUI, in pixels: twice the 96 pt the panel shows, so a
/// 2x display stays sharp, and far below any backend's `max_texture_side`.
pub(super) const PREVIEW_MAX_SIDE_PX: u32 = 192;

/// What one store job does.
#[derive(Debug, Clone)]
pub(super) enum StoreRequest {
    /// Only list the store.
    List,
    /// Rename a template; `expected_revision` is the revision the panel showed.
    Rename { id: TemplateId, expected_revision: u64, name: String },
    /// Delete a template folder (readable or damaged).
    Delete { id: TemplateId },
    /// Store a newly built library as a new template named `name`.
    Create { name: String, library: Arc<Library> },
    /// Save an extended library back into its own template; `expected_revision` is the
    /// revision it was loaded at (a later change elsewhere is a `RevisionConflict`).
    Save { id: TemplateId, expected_revision: u64, library: Arc<Library> },
}

impl StoreRequest {
    /// The request's kind, kept by the runner for the outcome and the logs.
    fn kind(&self) -> StoreJobKind {
        match self {
            Self::List => StoreJobKind::List,
            Self::Rename { .. } => StoreJobKind::Rename,
            Self::Delete { .. } => StoreJobKind::Delete,
            Self::Create { .. } => StoreJobKind::Create,
            Self::Save { .. } => StoreJobKind::Save,
        }
    }
}

/// The kind of a store job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StoreJobKind {
    List,
    Rename,
    Delete,
    Create,
    Save,
}

/// One store folder as the worker hands it to the GUI.
pub(super) enum LibraryRow {
    /// A readable template and its mark preview (`None` when the preview file is missing or
    /// unreadable; the reason is logged by the worker).
    Template { summary: TemplateSummary, preview: Option<egui::ColorImage> },
    /// A damaged folder: only deletable. `id` is `None` only if the folder name is not a valid
    /// id, which the store never lists (then the row cannot be deleted either).
    Broken { folder: String, id: Option<TemplateId>, error_text: String },
}

impl LibraryRow {
    /// Converts one listed entry; `preview` is the decoded preview of a readable one.
    pub(super) fn from_entry(entry: ListEntry, preview: impl FnOnce(&TemplateSummary) -> Option<egui::ColorImage>) -> Self {
        match entry {
            ListEntry::Ok(summary) => {
                let preview = preview(&summary);
                Self::Template { summary, preview }
            }
            ListEntry::Broken { folder, error } => {
                let id = TemplateId::parse(&folder);
                Self::Broken { folder, id, error_text: error.to_string() }
            }
        }
    }
}

/// A finished job's answer.
pub(super) struct StoreJobOutcome {
    /// What the job did.
    pub(super) kind: StoreJobKind,
    /// The mutation's failure (`None` for a list, or for a mutation that committed).
    pub(super) mutation_error: Option<StoreError>,
    /// The store as listed AFTER the mutation (or the list failure).
    pub(super) listing: Result<Vec<LibraryRow>, StoreError>,
}

/// Why a job could not be started.
#[derive(Debug, thiserror::Error)]
pub(super) enum StoreJobStartError {
    /// A job is still running (one slot).
    #[error("a template library job is still running")]
    Busy,
    /// The OS refused the worker thread.
    #[error("cannot start the template library worker: {0}")]
    Spawn(#[source] std::io::Error),
}

/// The worker ended without an answer (it panicked); the details are in the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StoreJobLost {
    /// What the lost job was doing.
    pub(super) kind: StoreJobKind,
}

/// The job in flight.
struct RunningJob {
    kind: StoreJobKind,
    rx: Receiver<StoreJobOutcome>,
    handle: Option<JoinHandle<()>>,
}

/// The one-slot store job runner over one store root.
pub(super) struct StoreJobRunner {
    root: PathBuf,
    store: TemplateStore,
    running: Option<RunningJob>,
}

impl StoreJobRunner {
    /// A runner over the store at `root`; nothing is touched until the first job.
    pub(super) fn new(root: PathBuf) -> Self {
        Self { store: TemplateStore::new(root.clone()), root, running: None }
    }

    /// Whether a job is in flight.
    pub(super) fn is_busy(&self) -> bool {
        self.running.is_some()
    }

    /// Starts `request` on a worker.
    ///
    /// # Errors
    /// `Busy` while a job runs (nothing is queued); `Spawn` when the OS refuses the thread.
    pub(super) fn start(&mut self, request: StoreRequest) -> Result<(), StoreJobStartError> {
        if self.running.is_some() {
            return Err(StoreJobStartError::Busy);
        }
        let kind = request.kind();
        let (tx, rx) = mpsc::channel();
        let store = self.store.clone();
        let root = self.root.clone();
        let handle = ms_thread::Builder::new()
            .name("cleaning-wm-templates".to_owned())
            .spawn(move || {
                let outcome = run_job(&store, &root, request);
                if tx.send(outcome).is_err() {
                    // The receiver lives in the tool; it is gone only when the tool was dropped
                    // mid-job (its `Drop` joins this thread), so nobody waits for the answer.
                    runtime_log::log_info(format!("{LOG_TAG} {kind:?} job finished after its tool was dropped; answer discarded (root {})", root.display()));
                }
            })
            .map_err(|err| {
                runtime_log::log_error(format!("{LOG_TAG} cannot spawn the {kind:?} job worker (root {}): {err}", self.root.display()));
                StoreJobStartError::Spawn(err)
            })?;
        self.running = Some(RunningJob { kind, rx, handle: Some(handle) });
        Ok(())
    }

    /// Takes the running job's answer when it is ready. `None` while idle or still running;
    /// `Some(Err)` when the worker died without answering.
    pub(super) fn poll(&mut self) -> Option<Result<StoreJobOutcome, StoreJobLost>> {
        let job = self.running.as_mut()?;
        let answer = match job.rx.try_recv() {
            Ok(outcome) => Ok(outcome),
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err(StoreJobLost { kind: job.kind }),
        };
        let mut job = self.running.take()?;
        // The send is the worker's last statement, so this join waits only for the thread to
        // exit (or confirms a panic); it never waits on store I/O.
        join_worker(&self.root, job.kind, job.handle.take());
        if answer.is_err() {
            runtime_log::log_error(format!("{LOG_TAG} {:?} job worker ended without an answer (root {})", job.kind, self.root.display()));
        }
        Some(answer)
    }
}

impl StoreJobRunner {
    /// Test seam: a runner whose `kind` job worker died without answering.
    #[cfg(test)]
    pub(super) fn with_lost_job(root: PathBuf, kind: StoreJobKind) -> Self {
        let (tx, rx) = mpsc::channel();
        drop(tx);
        Self { store: TemplateStore::new(root.clone()), root, running: Some(RunningJob { kind, rx, handle: None }) }
    }
}

impl Drop for StoreJobRunner {
    /// Joins a job still in flight: store jobs are short file I/O, and a worker must not outlive
    /// the tool. Runs at studio teardown, on the teardown worker.
    fn drop(&mut self) {
        if let Some(mut job) = self.running.take() {
            join_worker(&self.root, job.kind, job.handle.take());
        }
    }
}

/// Joins a job worker; a panic is logged (there is nothing else to do with it).
fn join_worker(root: &Path, kind: StoreJobKind, handle: Option<JoinHandle<()>>) {
    if let Some(handle) = handle
        && handle.join().is_err()
    {
        runtime_log::log_error(format!("{LOG_TAG} {kind:?} job worker panicked (root {})", root.display()));
    }
}

/// The worker body: the mutation (if any), then a fresh listing with previews.
fn run_job(store: &TemplateStore, root: &Path, request: StoreRequest) -> StoreJobOutcome {
    let kind = request.kind();
    let mutation_error = match request {
        StoreRequest::List => {
            runtime_log::log_info(format!("{LOG_TAG} list started (root {})", root.display()));
            None
        }
        StoreRequest::Rename { id, expected_revision, name } => {
            runtime_log::log_info(format!("{LOG_TAG} rename of {id} (revision {expected_revision}) started (root {})", root.display()));
            match store.rename(&id, expected_revision, &name) {
                Ok(summary) => {
                    runtime_log::log_info(format!("{LOG_TAG} rename of {id} committed, revision {}", summary.revision));
                    log_stale_files(&id, &summary);
                    None
                }
                Err(err) => {
                    runtime_log::log_warn(format!("{LOG_TAG} rename of {id} failed (root {}): {err}", root.display()));
                    Some(err)
                }
            }
        }
        StoreRequest::Delete { id } => {
            runtime_log::log_info(format!("{LOG_TAG} delete of {id} started (root {})", root.display()));
            match store.delete(&id) {
                Ok(()) => {
                    runtime_log::log_info(format!("{LOG_TAG} delete of {id} committed"));
                    None
                }
                Err(err) => {
                    runtime_log::log_warn(format!("{LOG_TAG} delete of {id} failed (root {}): {err}", root.display()));
                    Some(err)
                }
            }
        }
        StoreRequest::Create { name, library } => {
            runtime_log::log_info(format!("{LOG_TAG} create of a template with {} copies started (root {})", library.refs().len(), root.display()));
            match store.create(&name, &library) {
                Ok(summary) => {
                    runtime_log::log_info(format!("{LOG_TAG} template {} created, revision {}", summary.id, summary.revision));
                    log_stale_files(&summary.id, &summary);
                    None
                }
                Err(err) => {
                    runtime_log::log_warn(format!("{LOG_TAG} create of a template failed (root {}): {err}", root.display()));
                    Some(err)
                }
            }
        }
        StoreRequest::Save { id, expected_revision, library } => {
            runtime_log::log_info(format!("{LOG_TAG} save of {id} (revision {expected_revision}, {} copies) started (root {})", library.refs().len(), root.display()));
            match store.save_library(&id, expected_revision, &library) {
                Ok(summary) => {
                    runtime_log::log_info(format!("{LOG_TAG} save of {id} committed, revision {}", summary.revision));
                    log_stale_files(&id, &summary);
                    None
                }
                Err(err) => {
                    runtime_log::log_warn(format!("{LOG_TAG} save of {id} failed (root {}): {err}", root.display()));
                    Some(err)
                }
            }
        }
    };
    let listing = list_rows(store, root);
    match &listing {
        Ok(rows) => runtime_log::log_info(format!("{LOG_TAG} {kind:?} job finished: {} folder(s) listed (root {})", rows.len(), root.display())),
        Err(err) => runtime_log::log_error(format!("{LOG_TAG} {kind:?} job: listing the store failed (root {}): {err}", root.display())),
    }
    StoreJobOutcome { kind, mutation_error, listing }
}

/// Logs the files a committed mutation could not remove (the store sweeps them later).
fn log_stale_files(id: &TemplateId, summary: &TemplateSummary) {
    for path in &summary.stale_files {
        runtime_log::log_warn(format!("{LOG_TAG} template {id}: stale file left behind, removed by a later list: {}", path.display()));
    }
}

/// Lists the store and decodes every readable template's preview.
fn list_rows(store: &TemplateStore, root: &Path) -> Result<Vec<LibraryRow>, StoreError> {
    let entries = store.list()?;
    Ok(entries
        .into_iter()
        .map(|entry| {
            LibraryRow::from_entry(entry, |summary| {
                let path = summary.preview_mark.as_deref()?;
                match load_preview(path) {
                    Ok(image) => Some(image),
                    Err(err) => {
                        // A preview is derived and may be broken (store contract): the row shows
                        // "no preview" instead.
                        runtime_log::log_warn(format!("{LOG_TAG} template {}: preview {} unreadable (root {}): {err}", summary.id, path.display(), root.display()));
                        None
                    }
                }
            })
        })
        .collect())
}

/// Why a preview could not be prepared.
#[derive(Debug, thiserror::Error)]
enum PreviewError {
    #[error("{0}")]
    Decode(#[from] image::ImageError),
    #[error("preview size {width}x{height} does not fit this platform's address space")]
    Size { width: u32, height: u32 },
}

/// Decodes a preview PNG and downscales it to fit `PREVIEW_MAX_SIDE_PX`.
fn load_preview(path: &Path) -> Result<egui::ColorImage, PreviewError> {
    let rgb = image::open(path)?.to_rgb8();
    let (width, height) = fit_within(rgb.width(), rgb.height(), PREVIEW_MAX_SIDE_PX);
    let rgb = if (width, height) == rgb.dimensions() { rgb } else { image::imageops::resize(&rgb, width, height, image::imageops::FilterType::Triangle) };
    let size = [
        usize::try_from(width).map_err(|_| PreviewError::Size { width, height })?,
        usize::try_from(height).map_err(|_| PreviewError::Size { width, height })?,
    ];
    // `rgb` is exactly `width × height × 3` bytes (an `RgbImage` of those dimensions), which is
    // `from_rgb`'s only precondition.
    Ok(egui::ColorImage::from_rgb(size, rgb.as_raw()))
}

/// The largest size with the aspect of `width × height` whose sides are at most `max_side`
/// (unchanged when it already fits; no side below 1).
pub(super) fn fit_within(width: u32, height: u32, max_side: u32) -> (u32, u32) {
    if width <= max_side && height <= max_side {
        return (width, height);
    }
    let (long, short) = if width >= height { (width, height) } else { (height, width) };
    // `short ≤ long`, so `short · max_side / long ≤ max_side` always fits `u32`; u64 keeps the
    // product exact.
    let scaled = u64::from(short) * u64::from(max_side) / u64::from(long);
    let scaled = u32::try_from(scaled).unwrap_or(max_side).max(1);
    if width >= height { (max_side, scaled) } else { (scaled, max_side) }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    use ms_watermark::{CopyWindow, Frame, Library, LibraryConstants, PageKey, RefKind};

    /// A unique scratch root under the system temp dir, removed on drop.
    pub(in crate::tools::watermark_templates) struct ScratchRoot(pub(in crate::tools::watermark_templates) PathBuf);

    impl ScratchRoot {
        pub(in crate::tools::watermark_templates) fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_nanos());
            Self(std::env::temp_dir().join(format!("ms-wm-templates-{tag}-{}-{nanos}", std::process::id())))
        }
    }

    impl Drop for ScratchRoot {
        fn drop(&mut self) {
            // No panic in `Drop` (a failing test would abort the binary); a leftover is logged.
            if self.0.exists()
                && let Err(err) = std::fs::remove_dir_all(&self.0)
            {
                runtime_log::log_warn(format!("{LOG_TAG} test scratch root {} not removed: {err}", self.0.display()));
            }
        }
    }

    /// Frame of the test library.
    const FRAME: Frame = Frame { w: 16, h: 12 };

    /// A window of a flat mark (opacity 0.3, colour 180, inside a 3 px margin) over `bg`, in
    /// integer maths.
    fn window(bg: [u8; 3]) -> image::RgbImage {
        image::RgbImage::from_fn(FRAME.w, FRAME.h, |x, y| {
            let inside = x >= 3 && y >= 3 && x < FRAME.w - 3 && y < FRAME.h - 3;
            // `54 + 0.7 · value` ≤ 232 always fits `u8`.
            image::Rgb(bg.map(|value| if inside { u8::try_from(54 + u16::from(value) * 7 / 10).unwrap_or(u8::MAX) } else { value }))
        })
    }

    /// A library that yields a template: one copy on each of four contrasting backgrounds.
    pub(in crate::tools::watermark_templates) fn test_library() -> Library {
        let mut library = Library::new(FRAME, LibraryConstants::default()).expect("the test frame is valid");
        for (page, bg) in (0u32..).zip([[255u8, 255, 255], [0, 0, 0], [128, 128, 128], [111, 64, 64]]) {
            let copy = CopyWindow {
                key: PageKey { chapter: "c1".to_owned(), page },
                x: 0,
                y: 0,
                kind: RefKind::Pick,
                window: window(bg),
                bg: bg.map(f64::from),
            };
            library.offer(copy).expect("a copy of the test frame is accepted");
        }
        library
    }

    /// Waits for the running job's answer (fails the test after ten seconds).
    fn wait(runner: &mut StoreJobRunner) -> StoreJobOutcome {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(answer) = runner.poll() {
                return answer.expect("the job worker answers");
            }
            assert!(Instant::now() < deadline, "the store job did not finish in time");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn templates(listing: &[LibraryRow]) -> Vec<&TemplateSummary> {
        listing.iter().filter_map(|row| if let LibraryRow::Template { summary, .. } = row { Some(summary) } else { None }).collect()
    }

    #[test]
    fn list_rename_and_delete_run_through_the_one_slot() {
        let root = ScratchRoot::new("jobs");
        let store = TemplateStore::new(root.0.clone());
        let created = store.create("first", &test_library()).expect("the test template is stored");
        let mut runner = StoreJobRunner::new(root.0.clone());

        runner.start(StoreRequest::List).expect("an idle runner starts a job");
        assert!(runner.is_busy());
        assert!(matches!(runner.start(StoreRequest::List), Err(StoreJobStartError::Busy)), "one slot");
        let outcome = wait(&mut runner);
        assert!(!runner.is_busy());
        assert_eq!(outcome.kind, StoreJobKind::List);
        assert!(outcome.mutation_error.is_none());
        let listing = outcome.listing.expect("the store lists");
        let rows = templates(&listing);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "first");
        assert_eq!(rows[0].copies, 4);
        let Some(LibraryRow::Template { preview: Some(preview), .. }) = listing.first() else { panic!("the preview decodes") };
        assert_eq!(preview.size, [16, 12]);

        runner.start(StoreRequest::Rename { id: created.id.clone(), expected_revision: created.revision, name: "second".to_owned() }).expect("idle");
        let outcome = wait(&mut runner);
        assert_eq!(outcome.kind, StoreJobKind::Rename);
        assert!(outcome.mutation_error.is_none());
        let listing = outcome.listing.expect("the store lists");
        assert_eq!(templates(&listing)[0].name, "second", "the listing follows the mutation");

        // A stale revision is refused and the listing still comes back.
        runner.start(StoreRequest::Rename { id: created.id.clone(), expected_revision: created.revision, name: "third".to_owned() }).expect("idle");
        let outcome = wait(&mut runner);
        assert!(matches!(outcome.mutation_error, Some(StoreError::RevisionConflict { .. })));
        assert_eq!(templates(&outcome.listing.expect("the store lists"))[0].name, "second");

        runner.start(StoreRequest::Delete { id: created.id.clone() }).expect("idle");
        let outcome = wait(&mut runner);
        assert_eq!(outcome.kind, StoreJobKind::Delete);
        assert!(outcome.mutation_error.is_none());
        assert!(outcome.listing.expect("the store lists").is_empty());
    }

    #[test]
    fn a_missing_root_lists_empty_and_creates_nothing() {
        let root = ScratchRoot::new("missing");
        let mut runner = StoreJobRunner::new(root.0.clone());
        runner.start(StoreRequest::List).expect("idle");
        let outcome = wait(&mut runner);
        assert!(outcome.listing.expect("a missing root is an empty list").is_empty());
        assert!(!root.0.exists());
    }

    #[test]
    fn a_damaged_folder_becomes_a_broken_row_with_its_id() {
        let root = ScratchRoot::new("broken");
        let store = TemplateStore::new(root.0.clone());
        let created = store.create("x", &test_library()).expect("stored");
        std::fs::write(root.0.join(created.id.as_str()).join("template.json"), b"{not json").expect("the document is overwritten");
        let mut runner = StoreJobRunner::new(root.0.clone());
        runner.start(StoreRequest::List).expect("idle");
        let listing = wait(&mut runner).listing.expect("the store lists");
        let [LibraryRow::Broken { folder, id, error_text }] = listing.as_slice() else { panic!("one broken row") };
        assert_eq!(folder, created.id.as_str());
        assert_eq!(id.as_ref(), Some(&created.id));
        assert!(!error_text.is_empty());
    }

    #[test]
    fn fit_within_keeps_the_aspect_and_never_upscales() {
        assert_eq!(fit_within(100, 50, 192), (100, 50));
        assert_eq!(fit_within(1100, 550, 192), (192, 96));
        assert_eq!(fit_within(300, 1100, 192), (52, 192));
        assert_eq!(fit_within(1100, 1, 192), (192, 1), "a side never collapses to zero");
    }
}
