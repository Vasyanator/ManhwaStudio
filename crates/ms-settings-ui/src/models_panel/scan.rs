/*
File: crates/ms-settings-ui/src/models_panel/scan.rs

Purpose:
What the Models pane knows about the disk, measured on a worker. Draw code reads the slot only and
never touches the filesystem or `ms_config` paths (uncached, they stat).

Key items:
- `StoreSnapshot` + `LeafFacts`: the stat-only facts of every registry leaf at one moment.
- `DiskFile` + `FileKey`: one file as a total counts it, the physical file behind its path.
- `probe_store()`: builds that snapshot (blocking).
- `StoreScanner`: the latest-wins worker: a new request cancels the running one, and a superseded
  worker's answer is dropped.
- `RelineCatalogReader` + `RelineCatalogState`: the live Reline list, read once its row opens.
- `DiskState`: the walk of the model roots, published after the leaf facts.

Notes:
- A scan keeps the previous answers on screen until the new ones arrive.
- `own_bytes` is computed here, not while drawing: it compares a spec's files with the whole
  catalog, and the status it decides is read every frame.
- `adoptable` is the stat-only `unmarked_files_present`: nothing here hashes. Only a click on the
  row does, through a job.
- `reusable_bytes` is read here too, for what a row offers: it is stat-only, like the rest.
*/

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ms_config as config;
use ms_sysprobe::ai_models::reline::{self, RelineCatalogEntry, RelineError, RelineInstalled};
use ms_sysprobe::ai_models::waifu2x;
use ms_model_store::jobs::disk_scan_roots;
use ms_sysprobe::ai_models::disk_usage::{self, DiskUsage, PhysicalFileId};
use ms_sysprobe::ai_models::external::{ExternalDiskFacts, ExternalModelSpec, ExternalModelStatus, delete_leftovers, external_model_disk_facts, external_model_status, unmarked_files_present};
use ms_sysprobe::ai_models::external_catalog::all_specs;
use ms_sysprobe::ai_models::registry::{Artifact, MainRepoEntry, all_leaves, leaf};
use ms_sysprobe::ai_models::seed;
use ms_sysprobe::ai_models::{MainRepoStatus, main_repo_own_paths, main_repo_status};
use ms_thread as thread;

/// What tells one file from another in a total.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum FileKey {
    /// The physical file: a link or a second name of it is the same key.
    Physical(PhysicalFileId),
    /// Where it lies, when its identity could not be read: it lost a race with a delete.
    Path(String),
}

/// One file as a total counts it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct DiskFile {
    /// Which file it is.
    pub(super) key: FileKey,
    /// Its size in bytes.
    pub(super) size: u64,
}

/// The file at `path`, followed through links, of a size the caller knows.
fn disk_file_of_size(path: &Path, size: u64) -> DiskFile {
    let key = PhysicalFileId::of(path).map_or_else(|_gone| FileKey::Path(path.display().to_string()), FileKey::Physical);
    DiskFile { key, size }
}

/// The regular file at `path`, followed through links; `None` when there is none.
fn disk_file(path: &Path) -> Option<DiskFile> {
    let metadata = std::fs::metadata(path).ok().filter(std::fs::Metadata::is_file)?;
    Some(disk_file_of_size(path, metadata.len()))
}

/// Stat-only facts of one registry leaf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LeafFacts {
    /// A pinned spec.
    Pinned {
        /// The catalog's status.
        status: ExternalModelStatus,
        /// What it has on disk.
        disk: ExternalDiskFacts,
        /// The published files of `disk`, as totals count them.
        files: Vec<DiskFile>,
        /// The bytes only this spec accounts for ([`pinned_own_bytes`]).
        own_bytes: u64,
        /// Every file is on disk at its exact size and no marker exists: an adoption can mark it
        /// without a download (`unmarked_files_present`; a tombstone rules it out).
        adoptable: bool,
        /// Files a failed delete left behind.
        delete_leftovers: usize,
        /// What a download would not transfer because a catalog twin is on disk
        /// (`seed::reusable_bytes`); zero for an installed spec.
        reusable_bytes: u64,
    },
    /// A main-repository entry.
    MainRepo {
        /// Its status.
        status: MainRepoStatus,
    },
    /// The waifu2x package.
    Waifu2x {
        /// Whether it is usable right now.
        available: bool,
        /// What its root holds, an unfinished install included.
        bytes: u64,
        /// The package sits there in the layout of older builds, which nothing reads.
        legacy: bool,
    },
}

/// The facts of every leaf at one moment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct StoreSnapshot {
    /// Facts by leaf id.
    pub(super) leaves: HashMap<&'static str, LeafFacts>,
    /// Files on disk by main-repository entry id: every leaf's entry and what it `requires`.
    pub(super) entry_files: HashMap<&'static str, Vec<DiskFile>>,
    /// The Reline checkpoints on disk.
    pub(super) reline: Vec<RelineInstalled>,
    /// Those checkpoints, as totals count them.
    pub(super) reline_files: Vec<DiskFile>,
}

/// Where the stores live. Uncached `ms_config` paths: resolved on the worker.
#[derive(Debug, Clone)]
pub(super) struct ScanRoots {
    /// `ms_config::side_models_dir()`.
    pub(super) side_models: PathBuf,
    /// `ms_config::models_dir()`.
    pub(super) models: PathBuf,
    /// `ms_config::reline_models_dir()`.
    pub(super) reline: PathBuf,
    /// `ms_config::waifu2x_dir()`.
    pub(super) waifu2x: PathBuf,
}

/// The bytes of `disk` that only `spec` accounts for: its staging and the published files no
/// sibling among `catalog` lists too. Zero for a spec that merely sees a sibling's shared file.
pub(super) fn pinned_own_bytes(spec: &ExternalModelSpec, disk: &ExternalDiskFacts, catalog: &[&'static ExternalModelSpec]) -> u64 {
    disk.published
        .iter()
        .filter(|(path, _size)| !catalog.iter().any(|other| spec.shares_file_with(other, path)))
        .fold(disk.staged_bytes, |total, (_path, size)| total.saturating_add(*size))
}

/// Adds `entry` and whatever it `requires` to `files`.
fn add_entry_files(models_root: &Path, entry: &'static MainRepoEntry, files: &mut HashMap<&'static str, Vec<DiskFile>>) {
    if !files.contains_key(entry.id) {
        files.insert(entry.id, main_repo_own_paths(models_root, entry).iter().filter_map(|path| disk_file(path)).collect());
        for required in entry.requires {
            add_entry_files(models_root, required, files);
        }
    }
}

/// The published files of `spec` as totals count them. A file that vanished since the stat of
/// `disk` keeps its place, under its path.
fn pinned_files(side_models_root: &Path, spec: &ExternalModelSpec, disk: &ExternalDiskFacts) -> Vec<DiskFile> {
    let dir = spec.local_dir(side_models_root);
    disk.published.iter().map(|(path, size)| disk_file_of_size(&dir.join(path), *size)).collect()
}

/// Stats every leaf. `None` when `cancel` was set meanwhile. Blocking, worker threads only.
pub(super) fn probe_store(roots: &ScanRoots, cancel: &AtomicBool) -> Option<StoreSnapshot> {
    let (side_models_root, models_root) = (roots.side_models.as_path(), roots.models.as_path());
    let catalog = all_specs();
    let mut snapshot = StoreSnapshot::default();
    for entry in all_leaves() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let facts = match entry.artifact {
            Artifact::Pinned(spec) => {
                let disk = external_model_disk_facts(side_models_root, spec);
                let status = external_model_status(side_models_root, spec);
                LeafFacts::Pinned {
                    reusable_bytes: if status == ExternalModelStatus::Installed { 0 } else { seed::reusable_bytes(side_models_root, spec, &catalog) },
                    status,
                    files: pinned_files(side_models_root, spec, &disk),
                    own_bytes: pinned_own_bytes(spec, &disk, &catalog),
                    adoptable: unmarked_files_present(side_models_root, spec),
                    delete_leftovers: delete_leftovers(side_models_root, spec, &catalog).len(),
                    disk,
                }
            }
            Artifact::MainRepo(repo_entry) => {
                add_entry_files(models_root, repo_entry, &mut snapshot.entry_files);
                LeafFacts::MainRepo { status: main_repo_status(models_root, repo_entry) }
            }
            Artifact::Reline => {
                snapshot.reline = reline::installed_models(&roots.reline);
                snapshot.reline_files = snapshot.reline.iter().map(|model| disk_file_of_size(&model.path, model.bytes)).collect();
                continue;
            }
            Artifact::Waifu2x => LeafFacts::Waifu2x { available: waifu2x::probe(&roots.waifu2x).is_available(), bytes: root_bytes(&roots.waifu2x, cancel)?, legacy: waifu2x::legacy_install_present(&roots.waifu2x) },
        };
        snapshot.leaves.insert(entry.id, facts);
    }
    Some(snapshot)
}

/// What `root` holds; `None` when `cancel` was set. A walk that fails reads as empty with a log
/// line: the row's status comes from the probe, this is only its size.
fn root_bytes(root: &Path, cancel: &AtomicBool) -> Option<u64> {
    match disk_usage::scan(&[root], cancel) {
        Ok(usage) => Some(usage.total_bytes),
        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => None,
        Err(err) => {
            ms_log::runtime_log::log_warn(format!("[models-panel] cannot measure {}: {err}", root.display()));
            Some(0)
        }
    }
}

/// Whether the registry has no leaf for `entry_id`: such an entry exists only for what `requires`
/// it (the LaMa config), so its bytes belong to those rows.
pub(super) fn is_hidden_entry(entry_id: &str) -> bool {
    leaf(entry_id).is_none()
}

/// The last walk of the model roots.
#[derive(Debug, Clone, Default)]
pub(super) enum DiskState {
    /// No walk has finished yet.
    #[default]
    Unknown,
    /// The last walk.
    Ready(Arc<DiskUsage>),
    /// The walk failed; the detail is in the log.
    Failed,
}

/// What the worker publishes.
#[derive(Debug, Default)]
struct ScanSlot {
    /// The newest request; an answer of any other is dropped.
    latest: u64,
    store: Option<Arc<StoreSnapshot>>,
    disk: DiskState,
}

/// Locks the slot; a poisoned lock only means a panic during a field store.
fn lock(slot: &Mutex<ScanSlot>) -> MutexGuard<'_, ScanSlot> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The latest-wins scan worker. See the file header.
#[derive(Debug, Default)]
pub(super) struct StoreScanner {
    slot: Arc<Mutex<ScanSlot>>,
    /// Stops the running worker.
    cancel: Option<Arc<AtomicBool>>,
}

impl StoreScanner {
    /// Starts a scan, superseding any running one. Cheap: GUI thread is fine.
    pub(super) fn request(&mut self) {
        if let Some(previous) = self.cancel.take() {
            previous.store(true, Ordering::Relaxed);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(Arc::clone(&cancel));
        let generation = {
            let mut slot = lock(&self.slot);
            slot.latest = slot.latest.saturating_add(1);
            slot.latest
        };
        let slot = Arc::clone(&self.slot);
        let spawned = thread::Builder::new().name("models-scan".to_owned()).spawn(move || run_scan(&slot, generation, &cancel));
        match spawned {
            // Detached: it stops at its cancel flag and publishes through the slot.
            Ok(handle) => drop(handle),
            Err(err) => {
                ms_log::runtime_log::log_error(format!("[models-panel] no thread for the disk scan: {err}"));
                lock(&self.slot).disk = DiskState::Failed;
            }
        }
    }

    /// The newest answers. Cheap: per-frame use is fine.
    pub(super) fn latest(&self) -> (Option<Arc<StoreSnapshot>>, DiskState) {
        let slot = lock(&self.slot);
        (slot.store.clone(), slot.disk.clone())
    }
}

impl Drop for StoreScanner {
    fn drop(&mut self) {
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

/// Stores the leaf facts of request `generation`, unless a newer request exists.
fn publish_store(slot: &Mutex<ScanSlot>, generation: u64, store: StoreSnapshot) {
    let mut slot = lock(slot);
    if slot.latest == generation {
        slot.store = Some(Arc::new(store));
    }
}

/// Stores the disk walk of request `generation`, unless a newer request exists.
fn publish_disk(slot: &Mutex<ScanSlot>, generation: u64, disk: DiskState) {
    let mut slot = lock(slot);
    if slot.latest == generation {
        slot.disk = disk;
    }
}

/// The worker's body: leaf facts first, they are quick and the tree waits for them.
fn run_scan(slot: &Mutex<ScanSlot>, generation: u64, cancel: &AtomicBool) {
    let roots = ScanRoots { side_models: config::side_models_dir(), models: config::models_dir(), reline: config::reline_models_dir(), waifu2x: config::waifu2x_dir() };
    let Some(store) = probe_store(&roots, cancel) else { return };
    publish_store(slot, generation, store);
    let roots: Vec<PathBuf> = disk_scan_roots();
    let roots: Vec<&Path> = roots.iter().map(PathBuf::as_path).collect();
    match disk_usage::scan(&roots, cancel) {
        Ok(usage) => publish_disk(slot, generation, DiskState::Ready(Arc::new(usage))),
        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
        Err(err) => {
            ms_log::runtime_log::log_error(format!("[models-panel] disk scan failed: roots={roots:?} error={err}"));
            publish_disk(slot, generation, DiskState::Failed);
        }
    }
}

/// The live Reline list as the pane knows it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) enum RelineCatalogState {
    /// Nothing asked yet: the row has not been opened.
    #[default]
    NotRead,
    /// A read is running.
    Reading,
    /// The last read.
    Ready(Arc<Vec<RelineCatalogEntry>>),
    /// The host could not be reached; the installed models are listed all the same.
    Unavailable,
}

/// The catalog read of the pane. The list changes on its host's time, so it is read once per pane;
/// a failed read is tried again when the section is opened again.
#[derive(Debug, Default)]
pub(super) struct RelineCatalogReader {
    slot: Arc<Mutex<RelineCatalogState>>,
    /// Stops the read when the pane goes.
    cancel: Arc<AtomicBool>,
}

/// Locks the catalog slot; a poisoned lock only means a panic during a field store.
fn lock_catalog(slot: &Mutex<RelineCatalogState>) -> MutexGuard<'_, RelineCatalogState> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

impl RelineCatalogReader {
    /// Starts a read if one is due: `reopened` says the section was opened again, which earns a
    /// failed read another try. Cheap: GUI thread is fine.
    pub(super) fn ensure(&self, reopened: bool) {
        {
            let mut state = lock_catalog(&self.slot);
            if !read_due(&state, reopened) {
                return;
            }
            *state = RelineCatalogState::Reading;
        }
        let slot = Arc::clone(&self.slot);
        let cancel = Arc::clone(&self.cancel);
        let spawned = thread::Builder::new().name("models-reline-catalog".to_owned()).spawn(move || {
            let state = match reline::fetch_catalog(&cancel) {
                Ok(catalog) => RelineCatalogState::Ready(Arc::new(catalog)),
                Err(RelineError::Cancelled) => RelineCatalogState::NotRead,
                // `fetch_catalog` logged the detail.
                Err(_failed) => RelineCatalogState::Unavailable,
            };
            *lock_catalog(&slot) = state;
        });
        match spawned {
            // Detached: it stops at its cancel flag and publishes through the slot.
            Ok(handle) => drop(handle),
            Err(err) => {
                ms_log::runtime_log::log_error(format!("[models-panel] no thread for the Reline catalog: {err}"));
                *lock_catalog(&self.slot) = RelineCatalogState::Unavailable;
            }
        }
    }

    /// The newest answer. Cheap: per-frame use is fine.
    pub(super) fn latest(&self) -> RelineCatalogState {
        lock_catalog(&self.slot).clone()
    }
}

/// Whether `state` calls for a read.
fn read_due(state: &RelineCatalogState, reopened: bool) -> bool {
    match state {
        RelineCatalogState::NotRead => true,
        RelineCatalogState::Unavailable => reopened,
        RelineCatalogState::Reading | RelineCatalogState::Ready(_) => false,
    }
}

impl Drop for RelineCatalogReader {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ms_sysprobe::ai_models::easyocr::{EASYOCR_DETECTOR_FILE, EASYOCR_DIR, EasyOcrScript, easyocr_spec};

    fn temp_root() -> tempfile::TempDir {
        tempfile::Builder::new().prefix("ms-settings-ui-models-").tempdir_in(std::env::temp_dir()).unwrap_or_else(|err| panic!("{err}"))
    }

    fn roots_in(root: &Path) -> ScanRoots {
        ScanRoots { side_models: root.to_path_buf(), models: root.to_path_buf(), reline: root.join("Reline"), waifu2x: root.join("waifu2x") }
    }

    #[test]
    fn a_catalog_read_is_due_once_and_again_only_after_a_failure_and_a_reopen() {
        assert!(read_due(&RelineCatalogState::NotRead, false));
        assert!(!read_due(&RelineCatalogState::Reading, true));
        assert!(!read_due(&RelineCatalogState::Ready(Arc::new(Vec::new())), true));
        assert!(!read_due(&RelineCatalogState::Unavailable, false));
        assert!(read_due(&RelineCatalogState::Unavailable, true));
    }

    #[test]
    fn the_probe_answers_for_the_stores_of_their_own() {
        let root = temp_root();
        let reline_dir = root.path().join("Reline");
        std::fs::create_dir_all(&reline_dir).unwrap_or_else(|err| panic!("{err}"));
        std::fs::write(reline_dir.join("4x_model.pth"), b"weights").unwrap_or_else(|err| panic!("{err}"));
        let waifu_dir = root.path().join("waifu2x");
        std::fs::create_dir_all(&waifu_dir).unwrap_or_else(|err| panic!("{err}"));
        std::fs::write(waifu_dir.join("left.part"), b"123").unwrap_or_else(|err| panic!("{err}"));

        let snapshot = probe_store(&roots_in(root.path()), &AtomicBool::new(false)).unwrap_or_else(|| panic!("not cancelled"));
        assert_eq!(snapshot.reline.iter().map(|model| model.name.as_str()).collect::<Vec<_>>(), ["4x_model"]);
        assert_eq!(snapshot.leaves.get("waifu2x"), Some(&LeafFacts::Waifu2x { available: false, bytes: 3, legacy: false }));
    }

    /// Sparse files of every path of `spec`: only the lengths are read.
    fn put_files_of(root: &Path, spec: &ExternalModelSpec) {
        for file in spec.files {
            let path = spec.local_dir(root).join(file.path);
            std::fs::create_dir_all(path.parent().unwrap_or(root)).unwrap_or_else(|err| panic!("{err}"));
            std::fs::File::create(&path).and_then(|created| created.set_len(file.size)).unwrap_or_else(|err| panic!("{err}"));
        }
    }

    #[test]
    fn every_file_without_a_marker_is_adoptable_until_a_tombstone_says_otherwise() {
        let root = temp_root();
        let spec = &ms_sysprobe::ai_models::external_catalog::FLUX2_KLEIN_9B_BASE;
        let adoptable = |root: &Path| {
            let snapshot = probe_store(&roots_in(root), &AtomicBool::new(false)).unwrap_or_else(|| panic!("not cancelled"));
            matches!(snapshot.leaves.get(spec.id), Some(LeafFacts::Pinned { adoptable: true, .. }))
        };
        assert!(!adoptable(root.path()), "nothing on disk");
        put_files_of(root.path(), spec);
        assert!(adoptable(root.path()));
        // The tombstone of a `Shared` directory; the name is the delete's own.
        std::fs::write(spec.local_dir(root.path()).join(format!(".ms_model_deleted.{}.json", spec.id)), b"{}").unwrap_or_else(|err| panic!("{err}"));
        assert!(!adoptable(root.path()), "the user deleted it");
    }

    #[cfg(unix)]
    #[test]
    fn a_hard_link_and_a_symlink_of_a_checkpoint_are_one_file() {
        let root = temp_root();
        let reline_dir = root.path().join("Reline");
        std::fs::create_dir_all(&reline_dir).unwrap_or_else(|err| panic!("{err}"));
        std::fs::write(reline_dir.join("a.pth"), b"weights").unwrap_or_else(|err| panic!("{err}"));
        std::fs::hard_link(reline_dir.join("a.pth"), reline_dir.join("b.pth")).unwrap_or_else(|err| panic!("{err}"));
        std::os::unix::fs::symlink(reline_dir.join("a.pth"), reline_dir.join("c.pth")).unwrap_or_else(|err| panic!("{err}"));

        let snapshot = probe_store(&roots_in(root.path()), &AtomicBool::new(false)).unwrap_or_else(|| panic!("not cancelled"));
        let keys: std::collections::HashSet<_> = snapshot.reline_files.iter().map(|file| file.key.clone()).collect();
        assert!(snapshot.reline_files.len() >= 2, "{:?}", snapshot.reline_files);
        assert_eq!(keys.len(), 1);
    }

    #[test]
    fn a_legacy_waifu2x_tree_is_reported() {
        let root = temp_root();
        let Ok(package) = waifu2x::package() else { return };
        let dir = root.path().join("waifu2x").join(package.dir);
        std::fs::create_dir_all(&dir).unwrap_or_else(|err| panic!("{err}"));
        std::fs::write(dir.join(package.library), b"lib").unwrap_or_else(|err| panic!("{err}"));

        let snapshot = probe_store(&roots_in(root.path()), &AtomicBool::new(false)).unwrap_or_else(|| panic!("not cancelled"));
        assert_eq!(snapshot.leaves.get("waifu2x"), Some(&LeafFacts::Waifu2x { available: false, bytes: 3, legacy: true }));
    }

    #[test]
    fn a_superseded_answer_is_dropped() {
        let slot = Mutex::new(ScanSlot { latest: 2, ..ScanSlot::default() });
        publish_store(&slot, 1, StoreSnapshot::default());
        publish_disk(&slot, 1, DiskState::Failed);
        assert!(lock(&slot).store.is_none());
        assert!(matches!(lock(&slot).disk, DiskState::Unknown));
        publish_store(&slot, 2, StoreSnapshot::default());
        publish_disk(&slot, 2, DiskState::Failed);
        assert!(lock(&slot).store.is_some());
        assert!(matches!(lock(&slot).disk, DiskState::Failed));
    }

    #[test]
    fn a_set_cancel_ends_the_probe() {
        let root = temp_root();
        assert!(probe_store(&roots_in(root.path()), &AtomicBool::new(true)).is_none());
    }

    /// A file of the real catalog that a spec in another directory lists with the same pin.
    fn catalog_twin() -> (&'static ExternalModelSpec, &'static ExternalModelSpec, u64, &'static str) {
        let catalog = all_specs();
        catalog
            .iter()
            .flat_map(|spec| spec.files.iter().map(move |file| (*spec, file)))
            .find_map(|(spec, file)| catalog.iter().find(|other| other.dir != spec.dir && other.files.iter().any(|twin| twin.size == file.size && twin.sha256 == file.sha256)).map(|other| (spec, *other, file.size, file.sha256)))
            .unwrap_or_else(|| panic!("the catalog holds no two files with one pin"))
    }

    #[test]
    fn the_probe_reports_what_a_twin_on_disk_saves() {
        let root = temp_root();
        let (spec, twin, size, sha256) = catalog_twin();
        let reusable = |root: &Path| {
            let snapshot = probe_store(&roots_in(root), &AtomicBool::new(false)).unwrap_or_else(|| panic!("not cancelled"));
            let Some(LeafFacts::Pinned { reusable_bytes, .. }) = snapshot.leaves.get(spec.id) else { panic!("no facts for {}", spec.id) };
            *reusable_bytes
        };
        assert_eq!(reusable(root.path()), 0, "nothing on disk");
        let file = twin.files.iter().find(|file| file.size == size && file.sha256 == sha256).unwrap_or_else(|| panic!("the twin lists it"));
        let path = twin.local_dir(root.path()).join(file.path);
        std::fs::create_dir_all(path.parent().unwrap_or(root.path())).unwrap_or_else(|err| panic!("{err}"));
        // Sparse: only the length is read.
        std::fs::File::create(&path).and_then(|created| created.set_len(size)).unwrap_or_else(|err| panic!("{err}"));
        assert!(reusable(root.path()) >= size);
    }

    /// The detector on disk is no byte of any script's own, whatever the status says.
    #[test]
    fn the_probe_keeps_a_shared_file_out_of_a_scripts_own_bytes() {
        let root = temp_root();
        let spec = easyocr_spec(EasyOcrScript::ALL[0]);
        let detector = spec.files.iter().find(|file| file.path == EASYOCR_DETECTOR_FILE).unwrap_or_else(|| panic!("no detector file"));
        let dir = root.path().join(EASYOCR_DIR);
        std::fs::create_dir_all(&dir).unwrap_or_else(|err| panic!("{err}"));
        // Sparse: only the length is read.
        std::fs::File::create(dir.join(EASYOCR_DETECTOR_FILE)).and_then(|file| file.set_len(detector.size)).unwrap_or_else(|err| panic!("{err}"));

        let snapshot = probe_store(&roots_in(root.path()), &AtomicBool::new(false)).unwrap_or_else(|| panic!("not cancelled"));
        let Some(LeafFacts::Pinned { status, own_bytes, disk, .. }) = snapshot.leaves.get(spec.id) else { panic!("no facts for {}", spec.id) };
        assert!(matches!(status, ExternalModelStatus::Partial { .. }));
        assert_eq!(disk.total_bytes(), detector.size);
        assert_eq!(*own_bytes, 0);
    }
}
