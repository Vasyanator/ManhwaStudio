/*
File: crates/ms-sysprobe/src/ai_models/seed.rs

Purpose:
Seed by pin: a catalog file another model already holds on disk (same size and sha256) reaches its
own path as a hard link, or a copy when the filesystem refuses one, instead of a download. No file
moves, no directory or marker is shared: each model keeps its own name of the bytes.

Key items:
- `reusable_source()`: the catalog file at its exact size that can stand in for a wanted one.
- `reusable_bytes()`: what a download of a spec will not transfer because of that; what panels
  subtract from their price.
- `nothing_to_fetch()`: every file is present or reusable, so the network is not needed.
- `seed_missing_file()`: the downloader's step, called per file before `fetch_verified`.
- `seed_file()`, `SeedOutcome`, `SeedFs`: one seed, its hard link and its cancellable copy, over
  the injectable filesystem steps.

Notes:
- The probes are stat-only and still touch the disk: worker threads only, never the GUI thread.
- A seed proves nothing about the bytes. The file then goes through the downloader's keep-by-hash;
  a corrupt twin costs one hash and a real download, which publishes by replace-rename. The twin's
  inode is opened for reading only and is never written, whichever path a seed takes.
- `hard_link` of a symbolic link links the link on Linux, so the source is canonicalized first.
- A failed seed is never a failed download: it is logged and the file is downloaded normally.
  Cancel ends the job here, and so does a name that is neither durable nor removable.
- A seeded name reaches the keep-by-hash, which would skip the fsync of a published file, so a
  seed gives what `ms_download`'s publish gives: the marker comes only after the parent directory
  was fsynced. A failed fsync takes the new name back (never the source) and the normal download
  then publishes with its own fsync, which fails the job if the directory really is broken.
- The copy stages at `<staging>/<path>.seed` on a fresh inode and is removed when it stops: a local
  copy loses nothing, so unlike a `.part` it is not kept for resume.
- `ZipMember` files are not seeded: `external.rs` keeps their flow under a busy id of their own.
*/

use std::path::{Path, PathBuf};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicBool, Ordering};

use super::external::{ExternalFile, ExternalModelSpec, FileOrigin, file_len, join_relative, part_path};
#[cfg(not(target_arch = "wasm32"))]
use ms_download::resumable::{CHUNK, chunk_len};

/// Log prefix of every line this module writes.
#[cfg(not(target_arch = "wasm32"))]
const LOG_TAG: &str = "[model-seed]";

/// The file on disk that can stand in for the `Direct` catalog file `file`: the first entry of
/// `catalog` with `file`'s size and sha256 that lies at exactly that size (stat only, following
/// links). `None` for a zip member. Callers ask about a file absent at its own path, so a catalog
/// row of that same path never answers: nothing is there.
#[must_use]
pub(crate) fn reusable_source(side_models_root: &Path, file: &ExternalFile, catalog: &[&'static ExternalModelSpec]) -> Option<PathBuf> {
    if !matches!(file.origin, FileOrigin::Direct) {
        return None;
    }
    catalog.iter().find_map(|spec| {
        let dir = spec.local_dir(side_models_root);
        spec.files.iter().filter(|other| other.size == file.size && other.sha256 == file.sha256).find_map(|other| {
            let path = join_relative(&dir, other.path);
            (file_len(&path) == Some(other.size)).then_some(path)
        })
    })
}

/// Whether nothing, not even a dangling link, lies at `path`. Anything there is a download's
/// business: a seed never replaces what it did not look at.
fn is_absent(path: &Path) -> bool {
    matches!(std::fs::symlink_metadata(path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
}

/// Bytes of `spec` a download will not transfer because a twin is on disk: every file absent at
/// its target with a [`reusable_source`], minus what its staging already holds of that file (the
/// status counts those bytes). An estimate like the `Partial` figure: the keep-by-hash after a
/// seed may fetch the file after all. Stat-only; worker threads only, never the GUI thread.
#[must_use]
pub fn reusable_bytes(side_models_root: &Path, spec: &ExternalModelSpec, catalog: &[&'static ExternalModelSpec]) -> u64 {
    let dir = spec.local_dir(side_models_root);
    let staging = spec.staging_dir(side_models_root);
    spec.files
        .iter()
        .filter(|file| is_absent(&join_relative(&dir, file.path)) && reusable_source(side_models_root, file, catalog).is_some())
        .fold(0_u64, |total, file| total.saturating_add(file.size.saturating_sub(file_len(&part_path(&staging, file)).unwrap_or(0))))
}

/// Whether a download of `spec` would need no transfer: every file is at its exact size, or
/// absent with a [`reusable_source`]. Stat-only; the hash pass may still disagree, and that
/// download then meets the server like any other.
#[must_use]
pub fn nothing_to_fetch(side_models_root: &Path, spec: &ExternalModelSpec, catalog: &[&'static ExternalModelSpec]) -> bool {
    let dir = spec.local_dir(side_models_root);
    spec.files.iter().all(|file| {
        let target = join_relative(&dir, file.path);
        file_len(&target) == Some(file.size) || (is_absent(&target) && reusable_source(side_models_root, file, catalog).is_some())
    })
}

/// The filesystem steps of a seed that a test must be able to fail: it has no second filesystem
/// and no failing disk. Production uses [`SeedFs::REAL`].
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct SeedFs<'a> {
    /// Makes `to` a new name of the file `from`.
    pub link: &'a dyn Fn(&Path, &Path) -> std::io::Result<()>,
    /// Fsyncs a directory, so a new name in it survives a crash.
    pub sync_dir: &'a dyn Fn(&Path) -> std::io::Result<()>,
    /// Removes one name.
    pub remove_name: &'a dyn Fn(&Path) -> std::io::Result<()>,
}

#[cfg(not(target_arch = "wasm32"))]
impl std::fmt::Debug for SeedFs<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SeedFs").finish_non_exhaustive()
    }
}

/// [`SeedFs::link`] of a real filesystem.
#[cfg(not(target_arch = "wasm32"))]
fn real_link(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::hard_link(from, to)
}

/// [`SeedFs::sync_dir`] of a real filesystem: the recipe's own step, a no-op off unix.
#[cfg(not(target_arch = "wasm32"))]
fn real_sync_dir(dir: &Path) -> std::io::Result<()> {
    ms_atomic_file::sync_directory(dir).map_err(std::io::Error::from)
}

/// [`SeedFs::remove_name`] of a real filesystem.
#[cfg(not(target_arch = "wasm32"))]
fn real_remove_name(path: &Path) -> std::io::Result<()> {
    std::fs::remove_file(path)
}

#[cfg(not(target_arch = "wasm32"))]
impl SeedFs<'static> {
    /// The real filesystem.
    pub(crate) const REAL: Self = Self { link: &real_link, sync_dir: &real_sync_dir, remove_name: &real_remove_name };
}

/// How [`seed_file`] ended.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, PartialEq, Eq)]
pub(super) enum SeedOutcome {
    /// `target` is a new name of the source's inode, durable.
    Linked,
    /// `target` is a new file with the source's bytes, durable.
    Copied,
    /// Nothing is at `target` because of this seed; the text says why.
    Failed(String),
    /// `cancel` was set during the copy; nothing is at `target` and no staged copy remains.
    Cancelled,
    /// The new name at `path` could not be made durable nor removed. The download must end here,
    /// as it does when its own publish cannot fsync: the keep-by-hash would accept this name.
    Stuck { path: PathBuf, reason: String },
}

/// The downloader's step for one file of `spec`: seeds it when it is `Direct`, absent at its target
/// and has a [`reusable_source`] among `catalog`, and logs what happened with context. `None` when
/// there was nothing to seed. `on_copied` is told the bytes copied so far, a hard link never calls
/// it. `fs` is [`SeedFs::REAL`] outside tests. Blocking: the download's worker thread.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn seed_missing_file(
    side_models_root: &Path,
    spec: &ExternalModelSpec,
    file: &ExternalFile,
    catalog: &[&'static ExternalModelSpec],
    fs: &SeedFs<'_>,
    cancel: &AtomicBool,
    on_copied: &mut dyn FnMut(u64),
) -> Option<SeedOutcome> {
    let target = join_relative(&spec.local_dir(side_models_root), file.path);
    if !is_absent(&target) {
        return None;
    }
    let source = reusable_source(side_models_root, file, catalog)?;
    let staged = join_relative(&spec.staging_dir(side_models_root), &format!("{}.seed", file.path));
    let outcome = seed_file(fs, &source, &target, &staged, cancel, on_copied);
    let context = format!("id={} file={} source={} target={}", spec.id, file.path, source.display(), target.display());
    match &outcome {
        SeedOutcome::Linked => ms_log::runtime_log::log_info(format!("{LOG_TAG} linked: {context}")),
        SeedOutcome::Copied => ms_log::runtime_log::log_info(format!("{LOG_TAG} copied: {context}")),
        SeedOutcome::Failed(reason) => ms_log::runtime_log::log_warn(format!("{LOG_TAG} seed failed, downloading the file: {context} reason={reason}")),
        SeedOutcome::Cancelled => ms_log::runtime_log::log_info(format!("{LOG_TAG} copy cancelled: {context}")),
        SeedOutcome::Stuck { reason, .. } => ms_log::runtime_log::log_error(format!("{LOG_TAG} seeded name is neither durable nor removable, ending the download: {context} reason={reason}")),
    }
    Some(outcome)
}

/// Puts `source`'s bytes at `target` over `fs`: a hard link of the real file behind `source`, or a
/// cancellable copy through `staged` when the link is refused, in both cases with the parent
/// directory fsynced ([`durable`]). Never opens `source` for writing, and never removes it.
#[cfg(not(target_arch = "wasm32"))]
fn seed_file(fs: &SeedFs<'_>, source: &Path, target: &Path, staged: &Path, cancel: &AtomicBool, on_copied: &mut dyn FnMut(u64)) -> SeedOutcome {
    // Resolved first: `hard_link` of a symbolic link would make a second name of the link itself,
    // and the model would then die with the link's target.
    let real_source = match std::fs::canonicalize(source) {
        Ok(path) => path,
        Err(error) => return SeedOutcome::Failed(format!("cannot resolve {}: {error}", source.display())),
    };
    if let Some(parent) = target.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        return SeedOutcome::Failed(format!("cannot create {}: {error}", parent.display()));
    }
    match (fs.link)(&real_source, target) {
        Ok(()) => durable(fs, target, SeedOutcome::Linked),
        // A sibling of a `Shared` directory published it meanwhile: the download keeps it by hash.
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => SeedOutcome::Failed(format!("{} appeared meanwhile", target.display())),
        // Another filesystem, or one without hard links (a linked model folder, FAT, exFAT).
        Err(error) => {
            ms_log::runtime_log::log_info(format!("{LOG_TAG} no hard link, copying: source={} target={} error={error}", real_source.display(), target.display()));
            copy_and_publish(fs, &real_source, target, staged, cancel, on_copied)
        }
    }
}

/// Why [`copy_to_staged`] stopped.
#[cfg(not(target_arch = "wasm32"))]
enum CopyStop {
    Cancelled,
    Failed(String),
}

/// Copies `source` to `staged` and renames it onto `target`; whatever stops that removes `staged`.
#[cfg(not(target_arch = "wasm32"))]
fn copy_and_publish(fs: &SeedFs<'_>, source: &Path, target: &Path, staged: &Path, cancel: &AtomicBool, on_copied: &mut dyn FnMut(u64)) -> SeedOutcome {
    let published = copy_to_staged(source, staged, cancel, on_copied).and_then(|()| {
        ms_atomic_file::rename_with_retry(staged, target).map_err(|error| CopyStop::Failed(format!("cannot rename {} onto {}: {error}", staged.display(), target.display())))
    });
    match published {
        Ok(()) => durable(fs, target, SeedOutcome::Copied),
        Err(stop) => {
            remove_staged(staged);
            match stop {
                CopyStop::Cancelled => SeedOutcome::Cancelled,
                CopyStop::Failed(reason) => SeedOutcome::Failed(reason),
            }
        }
    }
}

/// Copies `source` into a new inode at `staged` and fsyncs it, polling `cancel` before every read
/// of at most [`CHUNK`] bytes. Every handle is closed on return, so the caller may rename (Windows).
#[cfg(not(target_arch = "wasm32"))]
fn copy_to_staged(source: &Path, staged: &Path, cancel: &AtomicBool, on_copied: &mut dyn FnMut(u64)) -> Result<(), CopyStop> {
    use std::io::{Read, Write};

    let failed = |action: &str, path: &Path, error: std::io::Error| CopyStop::Failed(format!("cannot {action} {}: {error}", path.display()));
    if let Some(parent) = staged.parent() {
        std::fs::create_dir_all(parent).map_err(|error| failed("create", parent, error))?;
    }
    match std::fs::remove_file(staged) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(failed("remove", staged, error)),
        Ok(()) | Err(_) => {}
    }
    let mut reader = std::fs::File::open(source).map_err(|error| failed("open", source, error))?;
    let mut writer = std::fs::OpenOptions::new().write(true).create_new(true).open(staged).map_err(|error| failed("create", staged, error))?;
    let mut buffer = vec![0_u8; CHUNK];
    let mut copied = 0_u64;
    on_copied(0);
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(CopyStop::Cancelled);
        }
        let read = reader.read(&mut buffer).map_err(|error| failed("read", source, error))?;
        if read == 0 {
            break;
        }
        writer.write_all(&buffer[..read]).map_err(|error| failed("write", staged, error))?;
        copied = copied.saturating_add(chunk_len(read));
        on_copied(copied);
    }
    writer.sync_all().map_err(|error| failed("fsync", staged, error))
}

/// Removes a stopped copy. A failure is only logged: the staging directory goes with the download,
/// and the next copy replaces the file by a new one.
#[cfg(not(target_arch = "wasm32"))]
fn remove_staged(staged: &Path) {
    match std::fs::remove_file(staged) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            ms_log::runtime_log::log_warn(format!("{LOG_TAG} cannot remove the stopped copy: path={} error={error}", staged.display()));
        }
        Ok(()) | Err(_) => {}
    }
}

/// `made`, once the new name at `target` is durable. A failed fsync must not reach the completion
/// marker: the name is this seed's own, so it is taken back and the file goes to the normal download
/// ([`SeedOutcome::Failed`]), or the download ends when even that fails ([`SeedOutcome::Stuck`]).
#[cfg(not(target_arch = "wasm32"))]
fn durable(fs: &SeedFs<'_>, target: &Path, made: SeedOutcome) -> SeedOutcome {
    let Some(parent) = target.parent() else { return made };
    let Err(sync_error) = (fs.sync_dir)(parent) else { return made };
    let reason = format!("cannot fsync {}: {sync_error}", parent.display());
    match (fs.remove_name)(target) {
        Ok(()) => SeedOutcome::Failed(reason),
        Err(remove_error) if remove_error.kind() == std::io::ErrorKind::NotFound => SeedOutcome::Failed(reason),
        Err(remove_error) => SeedOutcome::Stuck { path: target.to_path_buf(), reason: format!("{reason}; cannot remove it: {remove_error}") },
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
