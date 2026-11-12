/*
File: crates/ms-sysprobe/src/ai_models/waifu2x/install.rs

Purpose:
The native half of the waifu2x package: downloading, unpacking and publishing a generation, and
deleting it. The one owner of those steps; the implicit install of a run and the explicit install
of the model manager are both this `install`.

Key items:
- `install()` + `Waifu2xInstallProgress` / `Waifu2xInstallError`.
- `delete()`: the generation and the download staging.
- `remove_legacy_leftovers()`: what builds before the generation layout left in the root
  (`LEGACY_ROOT_ARCHIVES`, `LEGACY_TEMP_DIR`), run by every `install`.

Notes:
- The archive goes through `ms_download::fetch_verified` against the pinned size and sha256 (retry
  with backoff, `.part` resume of `.download/<archive>.part` across runs, cancel), then through a
  `.staging/` tree renamed to `gen-<sha256 prefix>/`, and the `active` marker switches atomically;
  older generations go only after the switch. A `.part` survives a failure or cancel; a stale
  `.staging/` is deleted.
- One busy key per root serializes `install` and `delete`.
- Legacy leftovers: only the exact names `Lin.zip`, `Win.zip` (regular files) and `temp_images`
  (a directory) directly in the root, never through a link (the root or the entry being a link
  leaves it in place, logged). This platform's archive at the pinned size is hashed: a match is
  adopted as the download (moved into `.download/`), anything else is deleted.
- `DeleteError::Busy` comes back at once; `install` waits instead, because an implicit install is
  answered just as well by the install that holds the key.
- Worker threads only.
*/

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use ms_download::busy::{BusyGuard, dest_key};
use ms_download::resumable::{RangeFetcher, ResumableFetch, RetryPolicy, StreamEvent, UreqFetcher};
use ms_download::{DownloadError, Expected, FileEvent, FileRequest, fetch_verified};
use ms_platform::Unavailable;
use sha2::{Digest, Sha256};
use zip::ZipArchive;
use zip::result::ZipError;

use super::super::external::{BeforeDeleteHook, DeleteError, DeleteReport, DeleteTarget, before_delete_hook, delete_error, refuse_symlinked_store, run_before_delete};
use super::super::store_revision;
use super::{ACTIVE_MARKER, Waifu2xPackage, generation_name, package, probe_package};

/// Log prefix of every line this module writes.
const LOG_TAG: &str = "[waifu2x-package]";

/// The download staging directory under the root: the archive's `.part`, its identity sidecar and
/// the verified archive until it is unpacked. Owned by the package alone.
const STAGING_DIR: &str = ".download";

/// Package archives that builds before the generation layout left directly in the root (the
/// pinned archive names of the Linux and Windows packages).
const LEGACY_ROOT_ARCHIVES: [&str; 2] = ["Lin.zip", "Win.zip"];

/// The image scratch folder of the former Python upscaler, directly in the root. Nothing reads it
/// any more.
const LEGACY_TEMP_DIR: &str = "temp_images";

/// One step of an [`install`], in order of appearance. `Downloading` with `total` 0 means the
/// transfer has not reported a size yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waifu2xInstallProgress {
    /// `done` of `total` archive bytes are staged.
    Downloading { done: u64, total: u64 },
    /// `done` of `total` bytes of an existing prefix or archive are hashed.
    Verifying { done: u64, total: u64 },
    /// A transient failure: waiting before retry `attempt` of `max_attempts`.
    Retrying { attempt: u32, max_attempts: u32 },
    /// `done` of `total` archive entries are unpacked.
    Extracting { done: usize, total: usize },
}

/// Failure of [`install`]. `Display` is English diagnostic text for logs; user-facing text is chosen
/// by the UI layer from the variant. Every variant leaves the active generation usable.
#[derive(Debug, thiserror::Error)]
pub enum Waifu2xInstallError {
    /// This platform has no package.
    #[error("waifu2x is not available on this platform: {0:?}")]
    Unavailable(Unavailable),
    /// The download failed; which staged bytes survive is stated per [`DownloadError`] variant.
    #[error("waifu2x download failed for '{url}': {source}")]
    Download { url: &'static str, source: DownloadError },
    /// Cancelled during extraction.
    #[error("waifu2x extraction cancelled")]
    Cancelled,
    /// The downloaded archive could not be opened.
    #[error("failed to open waifu2x archive '{}': {source}", path.display())]
    OpenArchive { path: PathBuf, source: io::Error },
    /// The downloaded archive is not a readable zip.
    #[error("failed to parse waifu2x zip archive '{}': {source}", path.display())]
    ReadArchive { path: PathBuf, source: ZipError },
    /// Entry number `index` could not be read, or its name not decoded.
    #[error("failed to access entry {index} in '{}': {source}", path.display())]
    ReadEntry { index: usize, path: PathBuf, source: ZipError },
    /// An entry would land outside the archive root, its name is absolute, or it is a
    /// symbolic link.
    #[error("unsafe waifu2x zip entry '{entry}' in '{}'", path.display())]
    UnsafeEntry { entry: String, path: PathBuf },
    /// The staging tree could not be prepared.
    #[error("failed to prepare waifu2x folder '{}': {source}", path.display())]
    PrepareFolder { path: PathBuf, source: io::Error },
    /// A directory of the archive could not be created.
    #[error("failed to create waifu2x extracted dir '{}': {source}", path.display())]
    CreateDir { path: PathBuf, source: io::Error },
    /// An unpacked file could not be created or fsynced.
    #[error("failed to write waifu2x extracted file '{}': {source}", path.display())]
    WriteFile { path: PathBuf, source: io::Error },
    /// An entry's data could not be copied out.
    #[error("failed to extract waifu2x file '{entry}' to '{}': {source}", path.display())]
    ExtractFile { entry: String, path: PathBuf, source: io::Error },
    /// A step of [`publish_generation`] failed.
    #[error("failed to publish the unpacked waifu2x generation at '{}': {source}", path.display())]
    Publish { path: PathBuf, source: io::Error },
}

/// The busy id of the package under `root`, shared by [`install`] and [`delete`].
fn busy_key(root: &Path) -> String {
    format!("waifu2x:{}", dest_key(root))
}

/// Makes this platform's package the active generation under `root`. An active generation of this
/// pin is kept without a request; another install of the same root is waited for first (`cancel`
/// ends the wait). Legacy leftovers of the root are removed first ([`remove_legacy_leftovers`]; a
/// pinned archive among them is adopted instead of downloaded). Bumps `store_revision` after a
/// publish or a removal. Blocking, worker threads only.
///
/// # Errors
/// [`Waifu2xInstallError`], `Unavailable` before anything is touched.
pub fn install(root: &Path, cancel: &AtomicBool, progress: &mut dyn FnMut(Waifu2xInstallProgress)) -> Result<(), Waifu2xInstallError> {
    let package = package().map_err(Waifu2xInstallError::Unavailable)?;
    let fetcher = UreqFetcher::new(None);
    install_with(&fetcher, &RetryPolicy::standard(), package, root, cancel, progress)
}

/// Core of [`install`] over an injected fetcher, retry schedule and package (tests).
pub(super) fn install_with(fetcher: &dyn RangeFetcher, retry: &RetryPolicy<'_>, package: &Waifu2xPackage, root: &Path, cancel: &AtomicBool, progress: &mut dyn FnMut(Waifu2xInstallProgress)) -> Result<(), Waifu2xInstallError> {
    let download_error = |source| Waifu2xInstallError::Download { url: package.url, source };
    let _guard = BusyGuard::acquire_waiting(&busy_key(root), cancel, retry, &mut || progress(Waifu2xInstallProgress::Downloading { done: 0, total: 0 })).map_err(download_error)?;
    let available = probe_package(root, package).is_available();
    let cleaned = remove_legacy_leftovers(root, package, !available, cancel, progress)?;
    if available {
        if cleaned {
            store_revision::bump();
        }
        return Ok(());
    }
    // An adopted archive sits at the download destination now: `fetch_verified` keeps it without a
    // request (hashing it once more) and drops a stale `.part` of it.
    let archive_path = download_package(fetcher, retry, cancel, package, root, progress)?;
    extract_package(&archive_path, root, &generation_name(package), cancel, progress)?;
    if let Err(err) = fs::remove_file(&archive_path) {
        ms_log::runtime_log::log_warn(format!("{LOG_TAG} failed to remove the unpacked waifu2x archive '{}': {err}", archive_path.display()));
    }
    store_revision::bump();
    Ok(())
}

/// Removes the legacy leftovers ([`LEGACY_ROOT_ARCHIVES`], [`LEGACY_TEMP_DIR`]) directly in `root`,
/// and returns whether anything changed on disk.
///
/// This platform's archive with exactly the pinned size is hashed first: when `adopt` is set and it
/// matches the pin it is moved to `<root>/.download/<archive>` (the download destination) instead of
/// being deleted; otherwise it is deleted like the others. An entry is left in place, with a logged
/// warning, when the root or the entry is a link or reparse point
/// (`external::refuse_symlinked_store`, the rule every store delete uses), when its kind is not the
/// expected one (an archive that is not a regular file, a `temp_images` that is not a directory),
/// when it cannot be read for hashing, or when its removal fails: none of that blocks the install.
///
/// # Errors
/// Only [`Waifu2xInstallError::Cancelled`], when `cancel` is set while hashing.
pub(super) fn remove_legacy_leftovers(root: &Path, package: &Waifu2xPackage, adopt: bool, cancel: &AtomicBool, progress: &mut dyn FnMut(Waifu2xInstallProgress)) -> Result<bool, Waifu2xInstallError> {
    let mut changed = false;
    for name in LEGACY_ROOT_ARCHIVES.iter().copied().chain(std::iter::once(LEGACY_TEMP_DIR)) {
        let path = root.join(name);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                ms_log::runtime_log::log_warn(format!("{LOG_TAG} cannot inspect the legacy waifu2x leftover '{}', left in place: {error}", path.display()));
                continue;
            }
        };
        if let Err(error) = refuse_symlinked_store(root, Path::new(name)) {
            ms_log::runtime_log::log_warn(format!("{LOG_TAG} legacy waifu2x leftover '{}' left in place: {error}", path.display()));
            continue;
        }
        let removed = if name == LEGACY_TEMP_DIR {
            if !metadata.is_dir() {
                ms_log::runtime_log::log_warn(format!("{LOG_TAG} '{}' is not a directory; not a legacy leftover, left in place", path.display()));
                continue;
            }
            fs::remove_dir_all(&path)
        } else {
            if !metadata.is_file() {
                ms_log::runtime_log::log_warn(format!("{LOG_TAG} '{}' is not a regular file; not a legacy leftover, left in place", path.display()));
                continue;
            }
            if name == package.archive && metadata.len() == package.size {
                match check_against_pin(&path, package, cancel, progress)? {
                    PinCheck::Matches if adopt => {
                        let download_dir = root.join(STAGING_DIR);
                        let target = download_dir.join(package.archive);
                        match fs::create_dir_all(&download_dir).and_then(|()| fs::rename(&path, &target)) {
                            Ok(()) => {
                                changed = true;
                                ms_log::runtime_log::log_info(format!("{LOG_TAG} adopted the legacy waifu2x archive '{}' as '{}' (matches the pin)", path.display(), target.display()));
                            }
                            Err(error) => ms_log::runtime_log::log_warn(format!("{LOG_TAG} failed to adopt the legacy waifu2x archive '{}' as '{}', it will be downloaded: {error}", path.display(), target.display())),
                        }
                        continue;
                    }
                    PinCheck::Matches => {}
                    PinCheck::Differs => ms_log::runtime_log::log_info(format!("{LOG_TAG} the legacy waifu2x archive '{}' does not match the pin; removing it", path.display())),
                    PinCheck::Unreadable(error) => {
                        ms_log::runtime_log::log_warn(format!("{LOG_TAG} cannot hash the legacy waifu2x archive '{}', left in place: {error}", path.display()));
                        continue;
                    }
                }
            }
            fs::remove_file(&path)
        };
        match removed {
            Ok(()) => {
                changed = true;
                ms_log::runtime_log::log_info(format!("{LOG_TAG} removed the legacy waifu2x leftover '{}'", path.display()));
            }
            Err(error) => ms_log::runtime_log::log_warn(format!("{LOG_TAG} failed to remove the legacy waifu2x leftover '{}': {error}", path.display())),
        }
    }
    Ok(changed)
}

/// What [`check_against_pin`] found.
enum PinCheck {
    /// The file hashes to the package's sha256.
    Matches,
    /// It hashes to something else.
    Differs,
    /// It could not be opened or read.
    Unreadable(io::Error),
}

/// Hashes the file at `path` and compares it with `package.sha256`, reporting `Verifying` progress
/// against `package.size` (the caller checked the length).
///
/// # Errors
/// [`Waifu2xInstallError::Cancelled`] when `cancel` is set (checked per read).
fn check_against_pin(path: &Path, package: &Waifu2xPackage, cancel: &AtomicBool, progress: &mut dyn FnMut(Waifu2xInstallProgress)) -> Result<PinCheck, Waifu2xInstallError> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) => return Ok(PinCheck::Unreadable(error)),
    };
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 128 * 1024];
    let mut done: u64 = 0;
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(Waifu2xInstallError::Cancelled);
        }
        let read = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Ok(PinCheck::Unreadable(error)),
        };
        // `read <= buffer.len()` by the `Read` contract, so the slice is always present.
        hasher.update(buffer.get(..read).unwrap_or_default());
        done = done.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
        progress(Waifu2xInstallProgress::Verifying { done, total: package.size });
    }
    let actual = format!("{:x}", hasher.finalize());
    Ok(if actual.eq_ignore_ascii_case(package.sha256) { PinCheck::Matches } else { PinCheck::Differs })
}

/// Makes `<root>/.download/<archive>` present and verified, and returns its path.
///
/// An archive left by an earlier run that already matches the pins is kept without a request; a
/// `.part` is resumed.
///
/// # Errors
/// [`Waifu2xInstallError::Download`].
pub(super) fn download_package(
    fetcher: &dyn RangeFetcher,
    retry: &RetryPolicy<'_>,
    cancel: &AtomicBool,
    package: &Waifu2xPackage,
    root: &Path,
    progress: &mut dyn FnMut(Waifu2xInstallProgress),
) -> Result<PathBuf, Waifu2xInstallError> {
    let download_dir = root.join(STAGING_DIR);
    let archive_path = download_dir.join(package.archive);
    let part_path = download_dir.join(format!("{}.part", package.archive));
    progress(Waifu2xInstallProgress::Downloading { done: 0, total: 0 });
    ms_log::runtime_log::log_info(format!("{LOG_TAG} downloading waifu2x backend: url={} dest='{}' size={}", package.url, archive_path.display(), package.size));
    let context = format!("waifu2x package {}", package.archive);
    let engine = ResumableFetch { fetcher, retry, cancel, log_tag: LOG_TAG, log_context: &context };
    let request = FileRequest { url: package.url, part: &part_path, dest: &archive_path, expected: Expected::SizeSha256 { size: package.size, sha256: package.sha256 } };
    let mut on_event = |event: FileEvent| match event {
        FileEvent::Waiting => progress(Waifu2xInstallProgress::Downloading { done: 0, total: 0 }),
        FileEvent::Verifying { done, total } => progress(Waifu2xInstallProgress::Verifying { done, total }),
        FileEvent::Stream(StreamEvent::Downloading { staged, total }) => progress(Waifu2xInstallProgress::Downloading { done: staged, total: total.unwrap_or(0) }),
        FileEvent::Stream(StreamEvent::Retrying { attempt, max_attempts, .. }) => progress(Waifu2xInstallProgress::Retrying { attempt, max_attempts }),
    };
    match fetch_verified(&engine, &request, &mut on_event) {
        Ok(_) => {
            ms_log::runtime_log::log_info(format!("{LOG_TAG} waifu2x package ready: '{}'", archive_path.display()));
            Ok(archive_path)
        }
        Err(source) => Err(Waifu2xInstallError::Download { url: package.url, source }),
    }
}

/// Unpacks `archive_path` into `<root>/.staging/`, fsyncing every file and directory, then publishes
/// it as generation `generation` through [`publish_generation`].
///
/// The active generation is never written: a stale `.staging/` is incomplete by definition and is
/// deleted at the next start, and nothing becomes available before the marker switch. Entries
/// escaping the archive root or carrying an absolute name are rejected
/// (`ms_download::unpack::zip_entry_name`), and so are symbolic-link entries.
///
/// # Errors
/// A [`Waifu2xInstallError`] for an unreadable archive, an unsafe entry, a filesystem failure, or
/// `cancel` (checked per entry).
pub(super) fn extract_package(archive_path: &Path, root: &Path, generation: &str, cancel: &AtomicBool, progress: &mut dyn FnMut(Waifu2xInstallProgress)) -> Result<(), Waifu2xInstallError> {
    progress(Waifu2xInstallProgress::Extracting { done: 0, total: 0 });
    let archive_file = File::open(archive_path).map_err(|source| Waifu2xInstallError::OpenArchive { path: archive_path.to_path_buf(), source })?;
    let mut archive = ZipArchive::new(archive_file).map_err(|source| Waifu2xInstallError::ReadArchive { path: archive_path.to_path_buf(), source })?;
    let staging = root.join(".staging");
    let folder_error = |path: &Path, source: io::Error| Waifu2xInstallError::PrepareFolder { path: path.to_path_buf(), source };
    if staging.exists() {
        // Left by an interrupted extraction: never published, so never complete.
        fs::remove_dir_all(&staging).map_err(|err| folder_error(&staging, err))?;
    }
    fs::create_dir_all(&staging).map_err(|err| folder_error(&staging, err))?;

    let total = archive.len();
    for index in 0..total {
        if cancel.load(Ordering::SeqCst) {
            return Err(Waifu2xInstallError::Cancelled);
        }
        let mut entry = archive.by_index(index).map_err(|source| Waifu2xInstallError::ReadEntry { index, path: archive_path.to_path_buf(), source })?;
        let entry_name = ms_download::unpack::zip_entry_name(&entry).map_err(|source| Waifu2xInstallError::ReadEntry { index, path: archive_path.to_path_buf(), source })?;
        // A symlink entry holds its target path as data; written as a file it would replace a
        // library with that text, and nothing validates the tree before the generation switch,
        // so the archive is refused (the pinned package holds none).
        if entry.is_symlink() {
            ms_log::runtime_log::log_error(format!("{LOG_TAG} waifu2x archive '{}' entry {index} ('{}') is a symbolic link; refused", archive_path.display(), entry_name.name));
            return Err(Waifu2xInstallError::UnsafeEntry { entry: entry_name.name, path: archive_path.to_path_buf() });
        }
        let Some(relative_path) = entry_name.enclosed else {
            return Err(Waifu2xInstallError::UnsafeEntry { entry: entry_name.name, path: archive_path.to_path_buf() });
        };
        let output_path = staging.join(relative_path);
        if entry.is_dir() {
            fs::create_dir_all(&output_path).map_err(|source| Waifu2xInstallError::CreateDir { path: output_path.clone(), source })?;
        } else {
            if let Some(parent) = output_path.parent() {
                fs::create_dir_all(parent).map_err(|source| Waifu2xInstallError::CreateDir { path: parent.to_path_buf(), source })?;
            }
            let write_error = |source: io::Error| Waifu2xInstallError::WriteFile { path: output_path.clone(), source };
            let mut output = File::create(&output_path).map_err(write_error)?;
            io::copy(&mut entry, &mut output).map_err(|source| Waifu2xInstallError::ExtractFile { entry: entry_name.name.clone(), path: output_path.clone(), source })?;
            // Durable before the publishing rename below.
            output.sync_all().map_err(write_error)?;
        }
        progress(Waifu2xInstallProgress::Extracting { done: index.saturating_add(1), total });
    }
    sync_tree(&staging).map_err(|err| folder_error(&staging, err))?;
    publish_generation(&staging, root, generation, &|from, to| fs::rename(from, to))
}

/// The tree rename (step 2) of [`publish_generation`], injectable so tests can make it fail; the
/// marker switch (step 3) is `ms_atomic_file`'s own rename (tests use its `arm_fault`).
pub(super) type RenameFn<'a> = &'a dyn Fn(&Path, &Path) -> io::Result<()>;

/// Publishes the complete, fsynced `staging` tree as generation `generation` of `root` and makes it
/// the active one, without ever touching the generation that is active now:
///
/// 1. a leftover `<root>/<generation>` (a switch that never reached step 3, or a broken tree of the
///    same pin) is removed;
/// 2. `staging` is renamed to `<root>/<generation>` (one directory rename) and `root` is fsynced;
/// 3. the [`ACTIVE_MARKER`] is replaced atomically through `ms_atomic_file` (hidden temp, fsync,
///    rename, `root` fsynced) to name it: this is the switch;
/// 4. only then other generations and legacy unversioned package folders are removed (failures are
///    logged; they only cost disk space).
///
/// A failure or crash before step 3 leaves the marker naming the previous generation, which stays
/// usable; [`probe_package`] never reports a generation the marker does not name.
///
/// # Errors
/// [`Waifu2xInstallError::Publish`] naming the path of the step that failed (steps 1-3).
pub(super) fn publish_generation(staging: &Path, root: &Path, generation: &str, rename: RenameFn<'_>) -> Result<(), Waifu2xInstallError> {
    let publish_error = |path: &Path, source: io::Error| Waifu2xInstallError::Publish { path: path.to_path_buf(), source };
    let target = root.join(generation);
    // `symlink_metadata`: a link in place of the generation folder is removed, not followed.
    match fs::symlink_metadata(&target) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(&target).map_err(|err| publish_error(&target, err))?,
        Ok(_) => fs::remove_file(&target).map_err(|err| publish_error(&target, err))?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(publish_error(&target, err)),
    }
    rename(staging, &target).map_err(|err| publish_error(&target, err))?;
    sync_dir(root).map_err(|err| publish_error(root, err))?;

    let marker = root.join(ACTIVE_MARKER);
    ms_atomic_file::write_atomic(&marker, format!("{generation}\n").as_bytes(), ms_atomic_file::Durability::ContentsAndDirectory).map_err(|err| publish_error(&marker, err.into()))?;
    ms_log::runtime_log::log_info(format!("{LOG_TAG} waifu2x generation '{generation}' is active in '{}'", root.display()));

    remove_stale_generations(root, generation);
    Ok(())
}

/// Removes every generation folder other than `active` and the legacy unversioned package folders
/// (`Lin`, `Win`, `Mac`) of `root`, plus crash leftovers of the marker switch
/// ([`is_stale_marker_temp`]). Runs only after the switch; failures are logged.
fn remove_stale_generations(root: &Path, active: &str) {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) => {
            ms_log::runtime_log::log_warn(format!("{LOG_TAG} failed to list '{}' for waifu2x cleanup: {err}", root.display()));
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                ms_log::runtime_log::log_warn(format!("{LOG_TAG} failed to read an entry of '{}' for waifu2x cleanup: {err}", root.display()));
                continue;
            }
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if is_stale_marker_temp(name) && entry.file_type().is_ok_and(|kind| kind.is_file()) {
            if let Err(err) = fs::remove_file(entry.path()) {
                ms_log::runtime_log::log_warn(format!("{LOG_TAG} failed to remove the leftover waifu2x marker temp '{}': {err}", entry.path().display()));
            }
            continue;
        }
        let stale = (name.starts_with("gen-") && name != active) || matches!(name, "Lin" | "Win" | "Mac");
        if !stale || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        if let Err(err) = fs::remove_dir_all(entry.path()) {
            ms_log::runtime_log::log_warn(format!("{LOG_TAG} failed to remove the stale waifu2x folder '{}': {err}", entry.path().display()));
        }
    }
}

/// Whether `name` (an entry of the waifu2x root) is a crash leftover of an [`ACTIVE_MARKER`] write:
/// the hidden `ms_atomic_file` temp `.active.<pid>[.<serial>].tmp`, or the fixed `active.tmp` older
/// builds staged the marker in. Only the marker is written into the root through a temp, so such a
/// file is never data.
fn is_stale_marker_temp(name: &str) -> bool {
    name == format!("{ACTIVE_MARKER}.tmp") || (name.starts_with(&format!(".{ACTIVE_MARKER}.")) && ms_atomic_file::is_temp_artifact(Path::new(name)))
}

/// fsyncs every directory of the tree under `dir` (children first), so the entries the extraction
/// created are durable before the tree is published. No-op off unix.
fn sync_tree(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            sync_tree(&entry.path())?;
        }
    }
    sync_dir(dir)
}

/// fsyncs the directory `dir` through `ms_atomic_file::sync_directory` (unix: makes renames and
/// creations inside it durable; a documented no-op elsewhere).
fn sync_dir(dir: &Path) -> io::Result<()> {
    ms_atomic_file::sync_directory(dir).map_err(io::Error::from)
}

/// Deletes this platform's generation under `root` and the package's download staging
/// ([`STAGING_DIR`]: a `.part` of a stopped download, as every other model store's delete removes
/// its staged bytes). Idempotent: nothing installed and nothing staged is success, and no hook runs
/// when nothing is installed. The root itself and any other generation stay.
///
/// Order: the busy key shared with [`install`] (so no download is writing the staging); the link
/// check (the root and every directory down to the model folder, and the staging directory); the
/// before-delete hook; the [`ACTIVE_MARKER`], so that a crash from here on reads as not installed;
/// then the generation's directory; last the staging directory. Blocking, worker threads only;
/// bumps `store_revision` once past the hook, on failure too (something may have gone).
///
/// # Errors
/// [`DeleteError::Unsupported`] on a platform without a package, [`DeleteError::Busy`],
/// [`DeleteError::Symlinked`], [`DeleteError::Unload`]; `InUse` (Windows: the library is loaded) or
/// `Io` naming what stayed. Re-running finishes the job.
pub fn delete(root: &Path) -> Result<DeleteReport, DeleteError> {
    let package = package().map_err(|_unavailable| DeleteError::Unsupported)?;
    delete_package(root, package, before_delete_hook())
}

/// Core of [`delete`] over an explicit package and hook (tests).
pub(super) fn delete_package(root: &Path, package: &Waifu2xPackage, hook: Option<BeforeDeleteHook>) -> Result<DeleteReport, DeleteError> {
    let _guard = BusyGuard::try_acquire(&busy_key(root)).map_err(|_busy| DeleteError::Busy { id: "waifu2x" })?;
    let generation = generation_name(package);
    refuse_symlinked_store(root, &Path::new(&generation).join(package.dir).join(package.model_dir))?;
    refuse_symlinked_store(root, Path::new(STAGING_DIR))?;
    let marker = root.join(ACTIVE_MARKER);
    let generation_dir = root.join(&generation);
    let staging = root.join(STAGING_DIR);
    let absent = |path: &Path| fs::symlink_metadata(path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound);
    let installed = !absent(&marker) || !absent(&generation_dir);
    if !installed && absent(&staging) {
        return Ok(DeleteReport::default());
    }
    let existed = generation_dir.exists();
    let removed = if installed { remove_generation(root, &marker, &generation_dir, hook) } else { Ok(()) };
    // The staging goes only after the generation: a failure above keeps it for the re-run.
    let removed = removed.and_then(|()| match fs::remove_dir_all(&staging) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(delete_error(&staging, error)),
    });
    if !matches!(removed, Err(DeleteError::Unload(_))) {
        store_revision::bump();
    }
    match &removed {
        Ok(()) => ms_log::runtime_log::log_info(format!("{LOG_TAG} waifu2x generation '{generation}' and download staging deleted from '{}'", root.display())),
        Err(error) => ms_log::runtime_log::log_error(format!("{LOG_TAG} waifu2x delete failed: {error}")),
    }
    removed.map(|()| DeleteReport { removed: if existed { vec![package.dir] } else { Vec::new() }, kept_shared: Vec::new() })
}

/// The installed half of [`delete_package`]: the hook, the [`ACTIVE_MARKER`], then the generation's
/// directory (and an fsync of `root`).
///
/// # Errors
/// [`DeleteError::Unload`] with nothing touched; `InUse` / `Io` naming what stayed.
fn remove_generation(root: &Path, marker: &Path, generation_dir: &Path, hook: Option<BeforeDeleteHook>) -> Result<(), DeleteError> {
    run_before_delete(hook, &DeleteTarget::Waifu2x)?;
    match fs::remove_file(marker) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(delete_error(marker, error)),
    }
    match fs::remove_dir_all(generation_dir) {
        Ok(()) => sync_dir(root).map_err(|error| delete_error(root, error)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(delete_error(generation_dir, error)),
    }
}
