/*
File: crates/ms-settings-ui/src/models_panel/scan.rs

Purpose:
What the Models pane knows about the disk, measured on a worker. Draw code reads the slot only and
never touches the filesystem or `ms_config` paths (uncached, they stat).

Key items:
- `StoreSnapshot` + `LeafFacts`: the stat-only facts of every registry leaf at one moment.
- `probe_store()`: builds that snapshot (blocking).
- `StoreScanner`: the latest-wins worker: a new request cancels the running one, and a superseded
  worker's answer is dropped.
- `RelineCatalogReader` + `RelineCatalogState`: the live Reline list, read once its row opens.
- `DiskState`: the walk of the model roots, published after the leaf facts.

Notes:
- A scan keeps the previous answers on screen until the new ones arrive.
- `own_bytes` is computed here, not while drawing: it compares a spec's files with the whole
  catalog, and the status it decides is read every frame.
*/

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ms_config as config;
use ms_sysprobe::ai_models::reline::{self, RelineCatalogEntry, RelineError, RelineInstalled};
use ms_sysprobe::ai_models::waifu2x;
use ms_model_store::jobs::disk_scan_roots;
use ms_sysprobe::ai_models::disk_usage::{self, DiskUsage};
use ms_sysprobe::ai_models::external::{ExternalDiskFacts, ExternalModelSpec, ExternalModelStatus, delete_leftovers, external_model_disk_facts, external_model_status};
use ms_sysprobe::ai_models::external_catalog::all_specs;
use ms_sysprobe::ai_models::registry::{Artifact, MainRepoEntry, all_leaves, leaf};
use ms_sysprobe::ai_models::{MainRepoStatus, main_repo_on_disk_bytes, main_repo_status};
use ms_thread as thread;

/// Stat-only facts of one registry leaf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LeafFacts {
    /// A pinned spec.
    Pinned {
        /// The catalog's status.
        status: ExternalModelStatus,
        /// What it has on disk.
        disk: ExternalDiskFacts,
        /// The bytes only this spec accounts for ([`pinned_own_bytes`]).
        own_bytes: u64,
        /// Files a failed delete left behind.
        delete_leftovers: usize,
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
    },
}

/// The facts of every leaf at one moment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct StoreSnapshot {
    /// Facts by leaf id.
    pub(super) leaves: HashMap<&'static str, LeafFacts>,
    /// On-disk bytes by main-repository entry id: every leaf's entry and what it `requires`.
    pub(super) entry_bytes: HashMap<&'static str, u64>,
    /// The Reline checkpoints on disk.
    pub(super) reline: Vec<RelineInstalled>,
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

/// Adds `entry` and whatever it `requires` to `sizes`.
fn add_entry_bytes(models_root: &Path, entry: &'static MainRepoEntry, sizes: &mut HashMap<&'static str, u64>) {
    if !sizes.contains_key(entry.id) {
        sizes.insert(entry.id, main_repo_on_disk_bytes(models_root, entry));
        for required in entry.requires {
            add_entry_bytes(models_root, required, sizes);
        }
    }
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
                LeafFacts::Pinned {
                    status: external_model_status(side_models_root, spec),
                    own_bytes: pinned_own_bytes(spec, &disk, &catalog),
                    delete_leftovers: delete_leftovers(side_models_root, spec, &catalog).len(),
                    disk,
                }
            }
            Artifact::MainRepo(repo_entry) => {
                add_entry_bytes(models_root, repo_entry, &mut snapshot.entry_bytes);
                LeafFacts::MainRepo { status: main_repo_status(models_root, repo_entry) }
            }
            Artifact::Reline => {
                snapshot.reline = reline::installed_models(&roots.reline);
                continue;
            }
            Artifact::Waifu2x => LeafFacts::Waifu2x { available: waifu2x::probe(&roots.waifu2x).is_available(), bytes: root_bytes(&roots.waifu2x, cancel)? },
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
        assert_eq!(snapshot.leaves.get("waifu2x"), Some(&LeafFacts::Waifu2x { available: false, bytes: 3 }));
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
