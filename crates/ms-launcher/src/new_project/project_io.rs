/*
File: src/launcher/new_project/project_io.rs

Purpose:
Reusable project catalog and save workers for the New Project launcher window.

Main responsibilities:
- scan the configured projects root for titles and chapters on a background thread;
- save ribbon pages as zero-padded PNG files into project `src`, `alt_vers`, or any folder;
- refuse a save into a project (`src` / `alt_vers`) when a page violates the page-size limit
  (`stitching::classify_page_size` over the page-size owner), before anything is written, since
  the project could not open it; the refusal (`ProjectSaveEvent::RefusedOversizedPages`) counts
  the pages that cutting can fix, so the window can offer its cut, and names the button; pages
  wider than the side limit get their own sentence (cutting cannot fix them); a picked folder
  (plain image export) takes any size;
- keep filesystem work off the GUI thread and stream structured progress back to the UI.

Key structures:
- ProjectCatalogController
- ProjectCatalogSnapshot
- ProjectSaveController
- ProjectSaveRequest
- ProjectSaveTarget

Notes:
This module is shared infrastructure for the new-project flow and is intended to be reused by
other launcher features that need project discovery or image export. A save into a picked folder
writes into its `FolderTarget::write_dir` and then calls `commit()` on the save worker (a no-op on
desktop, the publish step where the picked folder is not directly writable).
*/

use ms_config as config;
use crate::new_project::stitching::{PageFit, classify_page_size};
use crate::state::OpenProjectSelection;
use ms_platform::file_dialog::FolderTarget;
use image::{ImageFormat, RgbaImage};
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use ms_thread as thread;

#[derive(Clone)]
pub struct ProjectCatalogSnapshot {
    pub titles: Vec<String>,
    pub chapters_by_title: HashMap<String, Vec<String>>,
}

#[derive(Debug)]
struct PendingProjectCatalog {
    rx: Receiver<Result<ProjectCatalogSnapshot, ProjectCatalogError>>,
}

pub struct ProjectCatalogController {
    projects_root: PathBuf,
    pending: Option<PendingProjectCatalog>,
}

pub enum ProjectCatalogEvent {
    Loaded(ProjectCatalogSnapshot),
    Failed {
        user_message: String,
        log_message: String,
    },
    WorkerDisconnected,
}

#[derive(Debug)]
struct ProjectCatalogError {
    user_message: String,
    log_message: String,
}

/// One page to save: the ribbon's own pixel buffer, shared, so starting a save copies no pixels
/// on the GUI thread (the worker encodes straight from it).
#[derive(Clone)]
pub struct ProjectSaveImage {
    pub image: Arc<RgbaImage>,
}

pub enum ProjectSaveTarget {
    ProjectSource {
        title: String,
        chapter: String,
    },
    AltVersion {
        title: String,
        chapter: String,
        alt_name: String,
    },
    /// A folder picked with a `SaveIntoFolder` dialog: written into, then committed.
    Folder {
        target: FolderTarget,
    },
}

pub struct ProjectSaveRequest {
    pub target: ProjectSaveTarget,
    pub images: Vec<ProjectSaveImage>,
}

#[derive(Debug)]
struct PendingProjectSave {
    rx: Receiver<ProjectSaveWorkerEvent>,
}

pub struct ProjectSaveController {
    projects_root: PathBuf,
    pending: Option<PendingProjectSave>,
}

pub struct ProjectSaveSuccess {
    pub target_dir: PathBuf,
    pub saved_images: usize,
    pub open_selection: Option<OpenProjectSelection>,
}

pub enum ProjectSaveEvent {
    Progress {
        stage: String,
        current: usize,
        total: usize,
    },
    Completed(ProjectSaveSuccess),
    Failed {
        user_message: String,
        log_message: String,
    },
    /// A save into a project was refused before anything was written: some pages are not valid
    /// pages. `cuttable_pages` of them can be cut into valid pages
    /// (`stitching::StitchRequest::CutOversizedPages`); the rest are wider than the page side
    /// limit. `user_message` names the cut button when `cuttable_pages > 0`.
    RefusedOversizedPages {
        user_message: String,
        log_message: String,
        cuttable_pages: usize,
    },
    WorkerDisconnected,
}

enum ProjectSaveWorkerEvent {
    Progress {
        stage: &'static str,
        current: usize,
        total: usize,
    },
    Finished(Result<ProjectSaveSuccess, SaveFault>),
}

#[derive(Debug)]
struct ProjectSaveError {
    user_message: String,
    log_message: String,
}

/// A project save refused for pages that are not valid pages ([`check_project_page_sizes`]).
#[derive(Debug)]
struct OversizedPagesRefusal {
    user_message: String,
    log_message: String,
    /// How many of the refused pages vertical cuts can make valid.
    cuttable_pages: usize,
}

/// Why a save produced nothing: an error, or a refusal for oversized pages.
#[derive(Debug)]
enum SaveFault {
    Failed(ProjectSaveError),
    Oversized(OversizedPagesRefusal),
}

impl From<ProjectSaveError> for SaveFault {
    fn from(err: ProjectSaveError) -> Self {
        Self::Failed(err)
    }
}

struct SaveResolvedTarget {
    output_dir: PathBuf,
    open_selection: Option<OpenProjectSelection>,
}

impl ProjectCatalogController {
    pub fn new(projects_root: PathBuf) -> Self {
        Self {
            projects_root,
            pending: None,
        }
    }

    pub fn projects_root(&self) -> &Path {
        &self.projects_root
    }

    pub fn is_loading(&self) -> bool {
        self.pending.is_some()
    }

    pub fn refresh(&mut self) {
        let projects_root = self.projects_root.clone();
        let (tx, rx) = mpsc::channel();
        self.pending = Some(PendingProjectCatalog { rx });
        match thread::Builder::new()
            .name("new-project-project-catalog".to_string())
            .spawn(move || {
                let result = load_project_catalog(&projects_root);
                if tx.send(result).is_err() {
                    ms_log::runtime_log::log_warn(
                        "[new-project] failed to send project catalog result to UI",
                    );
                }
            }) {
            Ok(_) => {}
            Err(err) => {
                ms_log::runtime_log::log_error(format!(
                    "[new-project] failed to spawn project catalog worker: {err}"
                ));
                let (fallback_tx, fallback_rx) = mpsc::channel();
                self.pending = Some(PendingProjectCatalog { rx: fallback_rx });
                if fallback_tx
                    .send(Err(ProjectCatalogError {
                        user_message: t!("launcher.new_project.io.start_read_projects_error").to_string(),
                        log_message: format!("failed to spawn project catalog worker: {err}"),
                    }))
                    .is_err()
                {
                    ms_log::runtime_log::log_warn(
                        "[new-project] failed to deliver project catalog spawn error",
                    );
                }
            }
        }
    }

    pub fn poll(&mut self, ctx: &egui::Context) -> Option<ProjectCatalogEvent> {
        let pending = self.pending.take()?;
        match pending.rx.try_recv() {
            Ok(result) => {
                ctx.request_repaint();
                match result {
                    Ok(snapshot) => Some(ProjectCatalogEvent::Loaded(snapshot)),
                    Err(err) => Some(ProjectCatalogEvent::Failed {
                        user_message: err.user_message,
                        log_message: err.log_message,
                    }),
                }
            }
            Err(mpsc::TryRecvError::Empty) => {
                self.pending = Some(pending);
                None
            }
            Err(mpsc::TryRecvError::Disconnected) => Some(ProjectCatalogEvent::WorkerDisconnected),
        }
    }
}

impl ProjectSaveController {
    pub fn new(projects_root: PathBuf) -> Self {
        Self {
            projects_root,
            pending: None,
        }
    }

    pub fn is_loading(&self) -> bool {
        self.pending.is_some()
    }

    pub fn begin(&mut self, request: ProjectSaveRequest) {
        let projects_root = self.projects_root.clone();
        let (tx, rx) = mpsc::channel();
        self.pending = Some(PendingProjectSave { rx });
        match thread::Builder::new()
            .name("new-project-save".to_string())
            .spawn(move || {
                let result = run_save_request(&projects_root, request, tx.clone());
                if tx.send(ProjectSaveWorkerEvent::Finished(result)).is_err() {
                    ms_log::runtime_log::log_warn("[new-project] failed to send save result to UI");
                }
            }) {
            Ok(_) => {}
            Err(err) => {
                ms_log::runtime_log::log_error(format!(
                    "[new-project] failed to spawn save worker: {err}"
                ));
                let (fallback_tx, fallback_rx) = mpsc::channel();
                self.pending = Some(PendingProjectSave { rx: fallback_rx });
                if fallback_tx
                    .send(ProjectSaveWorkerEvent::Finished(Err(SaveFault::Failed(ProjectSaveError {
                        user_message: t!("launcher.new_project.io.start_save_error").to_string(),
                        log_message: format!("failed to spawn save worker: {err}"),
                    }))))
                    .is_err()
                {
                    ms_log::runtime_log::log_warn(
                        "[new-project] failed to deliver save spawn error",
                    );
                }
            }
        }
    }

    pub fn poll(&mut self, ctx: &egui::Context) -> Option<ProjectSaveEvent> {
        let pending = self.pending.take()?;
        let mut last_progress = None;
        loop {
            match pending.rx.try_recv() {
                Ok(ProjectSaveWorkerEvent::Progress {
                    stage,
                    current,
                    total,
                }) => {
                    ctx.request_repaint();
                    last_progress = Some(ProjectSaveEvent::Progress {
                        stage: stage.to_string(),
                        current,
                        total,
                    });
                }
                Ok(ProjectSaveWorkerEvent::Finished(result)) => match result {
                    Ok(success) => {
                        ctx.request_repaint();
                        return Some(ProjectSaveEvent::Completed(success));
                    }
                    Err(SaveFault::Failed(err)) => {
                        return Some(ProjectSaveEvent::Failed {
                            user_message: err.user_message,
                            log_message: err.log_message,
                        });
                    }
                    Err(SaveFault::Oversized(refusal)) => {
                        ctx.request_repaint();
                        return Some(ProjectSaveEvent::RefusedOversizedPages {
                            user_message: refusal.user_message,
                            log_message: refusal.log_message,
                            cuttable_pages: refusal.cuttable_pages,
                        });
                    }
                },
                Err(mpsc::TryRecvError::Empty) => {
                    self.pending = Some(pending);
                    return last_progress;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Some(ProjectSaveEvent::WorkerDisconnected);
                }
            }
        }
    }
}

pub fn chapters_for_title<'a>(snapshot: &'a ProjectCatalogSnapshot, title: &str) -> &'a [String] {
    snapshot
        .chapters_by_title
        .get(title)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

pub fn dir_has_entries(path: &Path) -> Result<bool, std::io::Error> {
    let mut entries = fs::read_dir(path)?;
    Ok(entries.next().is_some())
}

fn clear_dir_contents(path: &Path) -> Result<(), ProjectSaveError> {
    if !path.exists() {
        return Ok(());
    }
    let entries = fs::read_dir(path).map_err(|err| ProjectSaveError {
        user_message: t!("launcher.new_project.io.prepare_save_folder_error").to_string(),
        log_message: format!(
            "failed to read dir '{}' before cleaning: {err}",
            path.display()
        ),
    })?;
    for entry in entries {
        let entry = entry.map_err(|err| ProjectSaveError {
            user_message: t!("launcher.new_project.io.prepare_save_folder_error").to_string(),
            log_message: format!(
                "failed to enumerate dir '{}' before cleaning: {err}",
                path.display()
            ),
        })?;
        let entry_path = entry.path();
        let result = if entry_path.is_dir() {
            fs::remove_dir_all(&entry_path)
        } else {
            fs::remove_file(&entry_path)
        };
        result.map_err(|err| ProjectSaveError {
            user_message: t!("launcher.new_project.io.clear_folder_error").to_string(),
            log_message: format!(
                "failed to remove '{}' while cleaning: {err}",
                entry_path.display()
            ),
        })?;
    }
    Ok(())
}

fn load_project_catalog(
    projects_root: &Path,
) -> Result<ProjectCatalogSnapshot, ProjectCatalogError> {
    let titles = ms_project::project_scan::list_titles(projects_root).map_err(|err| ProjectCatalogError {
        user_message: t!("launcher.new_project.io.read_titles_error").to_string(),
        log_message: format!(
            "failed to list titles in '{}': {err}",
            projects_root.display()
        ),
    })?;
    let mut chapters_by_title = HashMap::with_capacity(titles.len());
    for title in &titles {
        let chapters =
            ms_project::project_scan::list_chapters(projects_root, title).map_err(|err| ProjectCatalogError {
                user_message: tf!("launcher.new_project.io.read_title_chapters_error", title = title),
                log_message: format!(
                    "failed to list chapters for title '{}' in '{}': {err}",
                    title,
                    projects_root.display()
                ),
            })?;
        chapters_by_title.insert(title.clone(), chapters);
    }
    Ok(ProjectCatalogSnapshot {
        titles,
        chapters_by_title,
    })
}

/// Runs one save on the worker: the project page-size gate, target resolution, clearing and the
/// parallel PNG write (then the folder commit for a picked folder).
///
/// # Errors
/// [`SaveFault::Oversized`] when a project save holds pages that are not valid pages (nothing
/// written); [`SaveFault::Failed`] for no images, a bad target or any I/O failure.
fn run_save_request(
    projects_root: &Path,
    request: ProjectSaveRequest,
    tx: mpsc::Sender<ProjectSaveWorkerEvent>,
) -> Result<ProjectSaveSuccess, SaveFault> {
    if request.images.is_empty() {
        return Err(ProjectSaveError {
            user_message: t!("launcher.new_project.no_images_to_save_error").to_string(),
            log_message: "save request received without images".to_string(),
        }
        .into());
    }

    // Before any directory is created or cleared: a refused save leaves the target untouched.
    match &request.target {
        ProjectSaveTarget::ProjectSource { .. } | ProjectSaveTarget::AltVersion { .. } => {
            check_project_page_sizes(&request.images).map_err(SaveFault::Oversized)?;
        }
        ProjectSaveTarget::Folder { .. } => {}
    }

    send_progress(&tx, "prepare", 0, 0);
    let resolved = resolve_target(projects_root, &request.target)?;
    fs::create_dir_all(&resolved.output_dir).map_err(|err| ProjectSaveError {
        user_message: t!("launcher.new_project.io.create_save_folder_error").to_string(),
        log_message: format!(
            "failed to create save dir '{}': {err}",
            resolved.output_dir.display()
        ),
    })?;

    send_progress(&tx, "clean", 0, 0);
    clear_dir_contents(&resolved.output_dir)?;

    let saved_images = save_png_images_parallel(&request.images, &resolved.output_dir, &tx)?;
    if saved_images == 0 {
        return Err(ProjectSaveError {
            user_message: t!("launcher.new_project.io.save_no_images_error").to_string(),
            log_message: format!(
                "save target '{}' produced zero files",
                resolved.output_dir.display()
            ),
        }
        .into());
    }
    // A picked folder is published only after every page was written; a failed publish is a
    // failed save.
    match request.target {
        ProjectSaveTarget::Folder { target } => target.commit().map_err(|err| ProjectSaveError {
            user_message: err.user_message(),
            log_message: format!("failed to commit save folder '{}': {err:?}", resolved.output_dir.display()),
        })?,
        ProjectSaveTarget::ProjectSource { .. } | ProjectSaveTarget::AltVersion { .. } => {}
    }

    Ok(ProjectSaveSuccess {
        target_dir: resolved.output_dir,
        saved_images,
        open_selection: resolved.open_selection,
    })
}

/// Upper bound on the oversized pages a refusal message lists; the rest are counted.
const OVERSIZED_PAGES_LISTED: usize = 10;

/// Refuses a save into a project when any page is not a valid page for the page-size owner
/// (classified by `stitching::classify_page_size`): the project could not open it. Reads only
/// the dimensions of images already in memory.
///
/// # Errors
/// An [`OversizedPagesRefusal`] naming the oversized pages by their 1-based number (the saved
/// file's number) and size: the pages cutting can fix under
/// `launcher.new_project.io.save_page_too_large_hint_error` (which names the cut button), the
/// pages wider than the side limit under `launcher.new_project.io.save_page_too_wide_error`;
/// every rejected page is logged.
fn check_project_page_sizes(images: &[ProjectSaveImage]) -> Result<(), OversizedPagesRefusal> {
    let mut cuttable = Vec::new();
    let mut uncuttable = Vec::new();
    for (index, page) in images.iter().enumerate() {
        let (width, height) = page.image.dimensions();
        let entry = (index.saturating_add(1), width, height);
        match classify_page_size(width, height) {
            PageFit::Valid => {}
            PageFit::Cuttable => cuttable.push(entry),
            PageFit::Uncuttable => uncuttable.push(entry),
        }
    }
    if cuttable.is_empty() && uncuttable.is_empty() {
        return Ok(());
    }
    let mut oversized = cuttable.iter().chain(&uncuttable).copied().collect::<Vec<_>>();
    oversized.sort_unstable();
    let log_message = oversized
        .iter()
        .map(|&(number, width, height)| {
            let reason = ms_page_ops::page_decode::check_page_size(width, height).err().map_or_else(String::new, |err| err.to_string());
            format!("page {number}: {reason}")
        })
        .collect::<Vec<_>>()
        .join("; ");
    let mut sentences = Vec::new();
    if !cuttable.is_empty() {
        sentences.push(tf!(
            "launcher.new_project.io.save_page_too_large_hint_error",
            pages = oversized_page_list(&cuttable),
            max_side = ms_page_ops::page_decode::MAX_PAGE_SIDE_PX,
            max_mp = ms_project::MAX_PAGE_MEGAPIXELS,
            button = t!("launcher.new_project.cut_oversized_pages_button")
        ));
    }
    if !uncuttable.is_empty() {
        sentences.push(tf!(
            "launcher.new_project.io.save_page_too_wide_error",
            pages = oversized_page_list(&uncuttable),
            max_side = ms_page_ops::page_decode::MAX_PAGE_SIDE_PX
        ));
    }
    Err(OversizedPagesRefusal {
        user_message: sentences.join(" "),
        log_message: format!("project save refused, pages over the page-size limit: {log_message}"),
        cuttable_pages: cuttable.len(),
    })
}

/// The localized list of `(number, width, height)` pages for a refusal message: at most
/// [`OVERSIZED_PAGES_LISTED`] by name, the rest counted.
fn oversized_page_list(pages: &[(usize, u32, u32)]) -> String {
    let mut list = pages
        .iter()
        .take(OVERSIZED_PAGES_LISTED)
        .map(|(number, width, height)| tf!("launcher.new_project.io.save_page_too_large_item", number = number, width = width, height = height))
        .collect::<Vec<_>>()
        .join(", ");
    let hidden = pages.len().saturating_sub(OVERSIZED_PAGES_LISTED);
    if hidden > 0 {
        list.push_str(&tf!("launcher.new_project.io.save_page_too_large_more", count = hidden));
    }
    list
}

fn resolve_target(
    projects_root: &Path,
    target: &ProjectSaveTarget,
) -> Result<SaveResolvedTarget, ProjectSaveError> {
    match target {
        ProjectSaveTarget::ProjectSource { title, chapter } => {
            let title = title.trim();
            let chapter = chapter.trim();
            if title.is_empty() || chapter.is_empty() {
                return Err(ProjectSaveError {
                    user_message: t!("launcher.new_project.specify_title_chapter_error").to_string(),
                    log_message: format!(
                        "project save target missing title/chapter: title='{}', chapter='{}'",
                        title, chapter
                    ),
                });
            }
            let title_dir = projects_root.join(title);
            fs::create_dir_all(&title_dir).map_err(|err| ProjectSaveError {
                user_message: t!("launcher.new_project.io.prepare_title_folder_error").to_string(),
                log_message: format!(
                    "failed to create title dir '{}': {err}",
                    title_dir.display()
                ),
            })?;
            let notes_path = title_dir.join(config::NOTES_FILE);
            if !notes_path.exists() {
                fs::write(&notes_path, b"").map_err(|err| ProjectSaveError {
                    user_message: t!("launcher.new_project.io.prepare_title_notes_error").to_string(),
                    log_message: format!(
                        "failed to create notes file '{}': {err}",
                        notes_path.display()
                    ),
                })?;
            }
            let project_dir = title_dir.join(chapter);
            let output_dir = project_dir.join(config::SRC_DIR);
            Ok(SaveResolvedTarget {
                output_dir,
                open_selection: Some(OpenProjectSelection {
                    project_dir,
                    title: title.to_string(),
                    chapter: chapter.to_string(),
                }),
            })
        }
        ProjectSaveTarget::AltVersion {
            title,
            chapter,
            alt_name,
        } => {
            let title = title.trim();
            let chapter = chapter.trim();
            let alt_name = alt_name.trim();
            if title.is_empty() || chapter.is_empty() || alt_name.is_empty() {
                return Err(ProjectSaveError {
                    user_message: t!("launcher.new_project.io.specify_alt_version_error").to_string(),
                    log_message: format!(
                        "alt save target missing fields: title='{}', chapter='{}', alt='{}'",
                        title, chapter, alt_name
                    ),
                });
            }
            Ok(SaveResolvedTarget {
                output_dir: projects_root
                    .join(title)
                    .join(chapter)
                    .join(config::ALT_VERS_DIR)
                    .join(alt_name),
                open_selection: None,
            })
        }
        ProjectSaveTarget::Folder { target } => Ok(SaveResolvedTarget {
            output_dir: target.write_dir().to_path_buf(),
            open_selection: None,
        }),
    }
}

fn save_png_images_parallel(
    images: &[ProjectSaveImage],
    output_dir: &Path,
    tx: &mpsc::Sender<ProjectSaveWorkerEvent>,
) -> Result<usize, ProjectSaveError> {
    let total = images.len();
    let pad = total.max(1).to_string().len().max(3);
    let progress = Arc::new(AtomicUsize::new(0));
    let output_dir = output_dir.to_path_buf();
    let tx = tx.clone();

    images.par_iter().enumerate().try_for_each(
        |(index, image)| -> Result<(), ProjectSaveError> {
            let file_name = format!("{:0width$}.png", index + 1, width = pad);
            let path = output_dir.join(&file_name);
            image
                .image
                .save_with_format(&path, ImageFormat::Png)
                .map_err(|err| ProjectSaveError {
                    user_message: t!("launcher.new_project.io.save_png_error").to_string(),
                    log_message: format!("failed to save png '{}': {err}", path.display()),
                })?;
            let current = progress.fetch_add(1, Ordering::Relaxed) + 1;
            send_progress(&tx, "write", current, total);
            Ok(())
        },
    )?;

    Ok(total)
}

fn send_progress(
    tx: &mpsc::Sender<ProjectSaveWorkerEvent>,
    stage: &'static str,
    current: usize,
    total: usize,
) {
    if tx
        .send(ProjectSaveWorkerEvent::Progress {
            stage,
            current,
            total,
        })
        .is_err()
    {
        ms_log::runtime_log::log_warn("[new-project] failed to send save progress to UI");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The log text of a save fault, for `?` in tests.
    fn fault_log(fault: SaveFault) -> std::io::Error {
        match fault {
            SaveFault::Failed(err) => std::io::Error::other(err.log_message),
            SaveFault::Oversized(refusal) => std::io::Error::other(refusal.log_message),
        }
    }

    #[test]
    fn folder_save_writes_every_page_into_the_picked_folder() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let folder = root.path().join("picked");
        let request = ProjectSaveRequest {
            target: ProjectSaveTarget::Folder { target: FolderTarget::for_test(folder.clone()) },
            images: vec![ProjectSaveImage { image: Arc::new(RgbaImage::new(2, 2)) }; 2],
        };
        let (tx, _rx) = mpsc::channel();
        let success = run_save_request(root.path(), request, tx).map_err(fault_log)?;
        assert_eq!(success.saved_images, 2);
        assert_eq!(success.target_dir, folder);
        assert!(folder.join("001.png").is_file() && folder.join("002.png").is_file());
        assert!(success.open_selection.is_none());
        Ok(())
    }

    /// A save into a project refuses a page over the page-size limit before writing anything
    /// (the project directory is not even created), naming the page and the cut button and
    /// counting it as cuttable; a folder export accepts it.
    #[test]
    fn project_save_refuses_an_oversized_page_and_folder_export_accepts_it() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let side = ms_page_ops::page_decode::MAX_PAGE_SIDE_PX.saturating_add(1);
        let images = vec![ProjectSaveImage { image: Arc::new(RgbaImage::new(2, 2)) }, ProjectSaveImage { image: Arc::new(RgbaImage::new(1, side)) }];
        let request = ProjectSaveRequest {
            target: ProjectSaveTarget::ProjectSource { title: "T".to_string(), chapter: "C".to_string() },
            images: images.clone(),
        };
        let (tx, _rx) = mpsc::channel();
        let Err(SaveFault::Oversized(refusal)) = run_save_request(root.path(), request, tx) else { panic!("oversized page must be refused") };
        // Catalog-independent: the expected text is built from the same keys.
        let expected = tf!(
            "launcher.new_project.io.save_page_too_large_hint_error",
            pages = tf!("launcher.new_project.io.save_page_too_large_item", number = 2, width = 1, height = side),
            max_side = ms_page_ops::page_decode::MAX_PAGE_SIDE_PX,
            max_mp = ms_project::MAX_PAGE_MEGAPIXELS,
            button = t!("launcher.new_project.cut_oversized_pages_button")
        );
        assert_eq!(refusal.user_message, expected);
        assert_eq!(refusal.cuttable_pages, 1);
        assert!(refusal.log_message.contains("page 2"), "{}", refusal.log_message);
        assert!(!root.path().join("T").exists(), "nothing is written");

        let folder = root.path().join("export");
        let request = ProjectSaveRequest { target: ProjectSaveTarget::Folder { target: FolderTarget::for_test(folder.clone()) }, images };
        let (tx, _rx) = mpsc::channel();
        let success = run_save_request(root.path(), request, tx).map_err(fault_log)?;
        assert_eq!(success.saved_images, 2);
        Ok(())
    }

    /// A page wider than the side limit is refused with the "cutting cannot fix it" sentence and
    /// is not counted as cuttable; with a cuttable page beside it both sentences are shown.
    #[test]
    fn project_save_names_too_wide_pages_separately() {
        let side = ms_page_ops::page_decode::MAX_PAGE_SIDE_PX.saturating_add(1);
        let wide = ProjectSaveImage { image: Arc::new(RgbaImage::new(side, 1)) };
        let tall = ProjectSaveImage { image: Arc::new(RgbaImage::new(1, side)) };
        let wide_sentence = tf!(
            "launcher.new_project.io.save_page_too_wide_error",
            pages = tf!("launcher.new_project.io.save_page_too_large_item", number = 1, width = side, height = 1),
            max_side = ms_page_ops::page_decode::MAX_PAGE_SIDE_PX
        );
        let Err(refusal) = check_project_page_sizes(std::slice::from_ref(&wide)) else { panic!("a too-wide page is refused") };
        assert_eq!(refusal.user_message, wide_sentence);
        assert_eq!(refusal.cuttable_pages, 0);

        let Err(refusal) = check_project_page_sizes(&[wide, tall]) else { panic!("both pages are refused") };
        let hint = tf!(
            "launcher.new_project.io.save_page_too_large_hint_error",
            pages = tf!("launcher.new_project.io.save_page_too_large_item", number = 2, width = 1, height = side),
            max_side = ms_page_ops::page_decode::MAX_PAGE_SIDE_PX,
            max_mp = ms_project::MAX_PAGE_MEGAPIXELS,
            button = t!("launcher.new_project.cut_oversized_pages_button")
        );
        assert_eq!(refusal.user_message, format!("{hint} {wide_sentence}"));
        assert_eq!(refusal.cuttable_pages, 1);
        assert!(refusal.log_message.contains("page 1") && refusal.log_message.contains("page 2"), "{}", refusal.log_message);
    }
}
