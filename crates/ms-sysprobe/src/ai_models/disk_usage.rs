/*
File: crates/ms-sysprobe/src/ai_models/disk_usage.rs

Purpose:
What the model roots really occupy on disk, measured by walking them, and the one owner of what
counts as a stale leftover of the former Python downloader.

Key items:
- `scan()` + `DiskUsage`: what the roots occupy, staging included: every physical file once, the
  targets of links inside a root too, plus the leftovers found.
- `PhysicalFileId`: what makes two paths one file on disk.
- `LEGACY_LEFTOVER_GLOBS`: the patterns of those leftovers.
- `RELINE_STAGING_DIR`: where the Rust Reline download stages, reserved here.
- `remove_leftovers()` + `LeftoverRemoval`: the explicit removal; refuses any other path.

Notes:
- Worker threads only: every function here touches the filesystem.
- A link is followed only to measure. A leftover is never reported through one, and
  `remove_leftovers` refuses a path with a link on the way.
- Leftovers are never resumed and never removed on their own: only an explicit user action
  reaches `remove_leftovers`. Complete files are adopted by hash, so they are not leftovers.
- A pattern never reaches into the `.download/` of a pinned model directory: those are the
  downloader's own staging, resumable, not leftovers. `Reline/.download/` is named literally.
*/

use std::collections::HashSet;
use std::fs::{Metadata, ReadDir};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use super::external::{STAGING_DIR, find_link_component};

/// Log prefix of every line this module writes.
const LOG_TAG: &str = "[model-disk-usage]";

/// What the former Python downloader can leave behind. Matched against path components, at any
/// depth of a root: `*` is one component, `**` any number of them except a staging directory, and
/// `*<suffix>` a file name ending in it (`*.part` also covers `<name>.<pid>.part`).
pub const LEGACY_LEFTOVER_GLOBS: &[&str] = &[
    "FLUX.1-Fill-dev-GGUF/**/*.part",
    "FLUX.1-Fill-dev-GGUF/**/*.restart",
    "FLUX.1-Fill-dev-GGUF/**/*.listing.json",
    "WatermarkRemoval/*/**/*.part",
    "WatermarkRemoval/*/**/*.restart",
    "WatermarkRemoval/*/**/*.listing.json",
    "Reline/.download/**/*.part",
    "Reline/.download/**/*.restart",
    "Reline/.download/**/*.listing.json",
];

/// Staging directory of the Rust Reline download, under `<side_models>/Reline/`. Never
/// `.download`: Python left `<filename>.part` there, the very name a Rust staging file would have,
/// so no pattern could tell a stale file from a resumable one.
pub const RELINE_STAGING_DIR: &str = ".staging";

/// Result of [`scan`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiskUsage {
    /// Bytes of every physical file under the roots, `.download/`, leftovers and the targets of
    /// links included. A file reached by several names or links counts once.
    pub total_bytes: u64,
    /// The part of `total_bytes` that only a link reaches: it lies outside every root.
    pub linked_outside_bytes: u64,
    /// The part of `total_bytes` that is leftovers.
    pub leftover_bytes: u64,
    /// The leftover files, sorted: what [`remove_leftovers`] takes, with the same roots.
    pub leftovers: Vec<PathBuf>,
    /// The roots actually walked: an absent root and a root inside another one are left out.
    pub scanned_roots: Vec<PathBuf>,
}

/// Result of [`remove_leftovers`].
#[derive(Debug, Default)]
pub struct LeftoverRemoval {
    /// Files that were on disk and are gone now.
    pub removed: Vec<PathBuf>,
    /// Files that could not be removed, or that were refused (`InvalidInput`).
    pub failed: Vec<(PathBuf, std::io::Error)>,
}

/// The physical file behind a path, whatever name or link reaches it. Two paths with equal ids are
/// one file on disk.
///
/// Unix: device + inode. Windows: volume serial + file index, read from a handle that followed the
/// links. So hard links are one file too, and a seeded model folder (`seed.rs`) counts once.
/// Where neither exists, the canonical path: links resolve to one id, hard links do not.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PhysicalFileId {
    #[cfg(unix)]
    device_and_inode: (u64, u64),
    #[cfg(not(unix))]
    identity: FileIdentity,
}

/// [`PhysicalFileId`] off unix.
#[cfg(not(unix))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum FileIdentity {
    /// `dwVolumeSerialNumber` and the 64-bit file index of `GetFileInformationByHandle`.
    #[cfg(windows)]
    VolumeAndIndex(u32, u64),
    /// No such pair could be read (or the target has none).
    Canonical(PathBuf),
}

impl PhysicalFileId {
    /// The id of what `path` reaches, following links. Stat-only, worker threads only.
    ///
    /// # Errors
    /// The error of reading `path`'s metadata or canonical form.
    pub fn of(path: &Path) -> Result<Self, std::io::Error> {
        Self::from_metadata(path, &std::fs::metadata(path)?)
    }

    /// The id of `path`, whose followed metadata is `metadata`.
    #[cfg(unix)]
    fn from_metadata(_path: &Path, metadata: &Metadata) -> Result<Self, std::io::Error> {
        use std::os::unix::fs::MetadataExt;
        Ok(Self { device_and_inode: (metadata.dev(), metadata.ino()) })
    }

    /// The id of `path`, falling back to its canonical path when the handle answers nothing (logged:
    /// a seeded file then counts twice in a total). The metadata is the unix twin's business.
    #[cfg(windows)]
    fn from_metadata(path: &Path, _metadata: &Metadata) -> Result<Self, std::io::Error> {
        match volume_and_index(path) {
            Ok((volume, index)) => Ok(Self { identity: FileIdentity::VolumeAndIndex(volume, index) }),
            Err(error) => {
                ms_log::runtime_log::log_warn(format!("{LOG_TAG} no file index, using the canonical path: path={} error={error}", path.display()));
                Ok(Self { identity: FileIdentity::Canonical(std::fs::canonicalize(path)?) })
            }
        }
    }

    /// The id of `path`; the metadata is the unix twin's business.
    #[cfg(not(any(unix, windows)))]
    fn from_metadata(path: &Path, _metadata: &Metadata) -> Result<Self, std::io::Error> {
        Ok(Self { identity: FileIdentity::Canonical(std::fs::canonicalize(path)?) })
    }
}

/// Volume serial and file index of what `path` reaches, links followed. The handle has no access
/// rights (`access_mode(0)`), so a file another process holds exclusively still answers, and
/// `FILE_FLAG_BACKUP_SEMANTICS` is what lets it open a directory: the walk identifies those too.
///
/// # Errors
/// The error of opening `path` or of the query.
#[cfg(windows)]
fn volume_and_index(path: &Path) -> Result<(u32, u64), std::io::Error> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, GetFileInformationByHandle};

    let file = std::fs::OpenOptions::new().access_mode(0).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path)?;
    // SAFETY: an all-zero `BY_HANDLE_FILE_INFORMATION` is valid: it holds only integers.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle lives as long as `file`, and `info` is a writable struct of the asked type.
    let queried = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut info) };
    if queried == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((info.dwVolumeSerialNumber, (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow)))
}

/// Measures `roots`: every physical file once, however many names or links reach it. The links
/// inside a root (Windows junctions included) are followed after every root was walked, so a target
/// inside a root counts as part of that root and only what lies outside all of them lands in
/// [`DiskUsage::linked_outside_bytes`]. A broken link counts for nothing and a cycle ends at the
/// directory seen before. A root that is itself a link is walked, being the caller's own choice. A
/// root inside another one is walked once, as part of the outer one.
///
/// Link rule: a linked model file (users keep large weights on another drive) IS counted, at the
/// size of its target. Files are deduplicated by [`PhysicalFileId`] (unix: device + inode; Windows:
/// volume serial + file index; elsewhere, or when Windows answers no index, the canonical path), so
/// a target reached by several links, by a link chain, through a linked directory or also directly
/// counts once. Directories are deduplicated the same way, which is what makes the walk cycle-safe:
/// a directory already entered is never listed again, whatever path leads back to it.
///
/// An absent root is skipped. A subdirectory that cannot be read or vanishes during the walk is
/// skipped too (logged when it is not a plain disappearance): the number is an estimate of a live
/// tree, never a reason to show nothing. Blocking, worker threads only; `cancel` is polled per
/// directory entry.
///
/// # Errors
/// `ErrorKind::Interrupted` when `cancel` is set; the read error of a root that exists but cannot
/// be listed.
pub fn scan(roots: &[&Path], cancel: &AtomicBool) -> Result<DiskUsage, std::io::Error> {
    ms_log::runtime_log::log_info(format!("{LOG_TAG} scan start: roots={roots:?}"));
    let mut walk = Walk::default();
    for (index, root) in roots.iter().enumerate() {
        let covered = roots.iter().enumerate().any(|(other, outer)| other != index && root.starts_with(outer) && (*root != *outer || other < index));
        if covered {
            continue;
        }
        let entries = match std::fs::read_dir(root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        walk.usage.scanned_roots.push(root.to_path_buf());
        walk.enter_dir(root);
        walk.walk_tree(entries, Some(root), cancel)?;
    }
    walk.follow_links(cancel)?;
    let mut usage = walk.usage;
    usage.leftovers.sort_unstable();
    ms_log::runtime_log::log_info(format!(
        "{LOG_TAG} scan finished: roots={:?} total_bytes={} linked_outside_bytes={} leftover_bytes={} leftovers={}",
        usage.scanned_roots,
        usage.total_bytes,
        usage.linked_outside_bytes,
        usage.leftover_bytes,
        usage.leftovers.len()
    ));
    Ok(usage)
}

/// The state of one [`scan`].
#[derive(Debug, Default)]
struct Walk {
    usage: DiskUsage,
    /// Files already counted.
    files: HashSet<PhysicalFileId>,
    /// Directories already entered: what ends a cycle of links.
    dirs: HashSet<PhysicalFileId>,
    /// Links met and not followed yet.
    links: Vec<PathBuf>,
}

impl Walk {
    /// Whether `dir` is entered for the first time.
    fn enter_dir(&mut self, dir: &Path) -> bool {
        readable(PhysicalFileId::of(dir), dir).is_some_and(|id| self.dirs.insert(id))
    }

    /// Adds `path` to the total unless it is counted already; `true` when it was added.
    fn count_file(&mut self, path: &Path, metadata: &Metadata) -> bool {
        let fresh = readable(PhysicalFileId::from_metadata(path, metadata), path).is_some_and(|id| self.files.insert(id));
        if fresh {
            self.usage.total_bytes = self.usage.total_bytes.saturating_add(metadata.len());
        }
        fresh
    }

    /// Adds everything below an opened listing and queues the links met. `root` is the scanned
    /// root it lies in; `None` means it was reached through a link, so what is new there lies
    /// outside the roots and no leftover is looked for.
    fn walk_tree(&mut self, entries: ReadDir, root: Option<&Path>, cancel: &AtomicBool) -> Result<(), std::io::Error> {
        let mut pending = vec![entries];
        while let Some(listing) = pending.pop() {
            for entry in listing {
                if cancel.load(Ordering::Relaxed) {
                    return Err(cancelled());
                }
                let Some(entry) = readable(entry, root.unwrap_or(Path::new("<behind a link>"))) else { continue };
                let path = entry.path();
                // `DirEntry::file_type` and `DirEntry::metadata` describe the entry itself, never
                // what a link points at.
                let Some(kind) = readable(entry.file_type(), &path) else { continue };
                if kind.is_dir() {
                    if self.enter_dir(&path)
                        && let Some(listing) = readable(std::fs::read_dir(&path), &path)
                    {
                        pending.push(listing);
                    }
                } else if kind.is_file() {
                    if let Some(metadata) = readable(entry.metadata(), &path) {
                        self.count_regular(&path, &metadata, root);
                    }
                } else if kind.is_symlink() {
                    self.links.push(path);
                }
            }
        }
        Ok(())
    }

    /// Accounts one regular file met by [`Self::walk_tree`].
    fn count_regular(&mut self, path: &Path, metadata: &Metadata, root: Option<&Path>) {
        let fresh = self.count_file(path, metadata);
        match root {
            None if fresh => self.usage.linked_outside_bytes = self.usage.linked_outside_bytes.saturating_add(metadata.len()),
            None => {}
            Some(root) if is_leftover(path.strip_prefix(root).unwrap_or(path)) => {
                if fresh {
                    self.usage.leftover_bytes = self.usage.leftover_bytes.saturating_add(metadata.len());
                }
                self.usage.leftovers.push(path.to_path_buf());
            }
            Some(_) => {}
        }
    }

    /// Follows every queued link, and the links found behind them, once each.
    fn follow_links(&mut self, cancel: &AtomicBool) -> Result<(), std::io::Error> {
        while let Some(link) = self.links.pop() {
            if cancel.load(Ordering::Relaxed) {
                return Err(cancelled());
            }
            let Some(target) = readable(std::fs::metadata(&link), &link) else { continue };
            if target.is_file() {
                self.count_regular(&link, &target, None);
            } else if target.is_dir()
                && self.enter_dir(&link)
                && let Some(entries) = readable(std::fs::read_dir(&link), &link)
            {
                self.walk_tree(entries, None, cancel)?;
            }
        }
        Ok(())
    }
}

/// The error of a walk that was told to stop.
fn cancelled() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Interrupted, "disk scan cancelled")
}

/// `result`'s value; an error skips the item, with a log line unless it just disappeared.
fn readable<T>(result: Result<T, std::io::Error>, path: &Path) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                ms_log::runtime_log::log_warn(format!("{LOG_TAG} skipped during the scan: path={} error={error}", path.display()));
            }
            None
        }
    }
}

/// Removes the files in `paths`, normally [`DiskUsage::leftovers`] of a scan of the same `roots`.
/// A path is refused, not removed, unless it lies inside one of `roots` (component-wise, no `..`,
/// no link on the way below the root), a pattern of [`LEGACY_LEFTOVER_GLOBS`] matches it relative
/// to that root, and it is a regular file right before the unlink. An absent file is success.
/// Every path is tried. Blocking, worker threads only; bumps `store_revision` when a file went.
#[must_use]
pub fn remove_leftovers(roots: &[&Path], paths: &[PathBuf]) -> LeftoverRemoval {
    let mut result = LeftoverRemoval::default();
    for path in paths {
        match check_leftover(roots, path).and_then(|()| std::fs::remove_file(path)) {
            Ok(()) => result.removed.push(path.clone()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => result.failed.push((path.clone(), error)),
        }
    }
    if !result.removed.is_empty() {
        super::store_revision::bump();
    }
    let line = format!("{LOG_TAG} leftovers removed: removed={:?} failed={:?}", result.removed, result.failed);
    if result.failed.is_empty() {
        ms_log::runtime_log::log_info(line);
    } else {
        ms_log::runtime_log::log_warn(line);
    }
    result
}

/// Why `path` may not be removed (see [`remove_leftovers`]): `InvalidInput`, `NotFound` when it
/// is already gone, or the error of a component that cannot be inspected.
fn check_leftover(roots: &[&Path], path: &Path) -> Result<(), std::io::Error> {
    let refused = |reason: &str| Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, reason));
    if path.components().any(|component| component == Component::ParentDir) {
        return refused("the path climbs with ..");
    }
    let Some((root, relative)) = roots.iter().find_map(|root| path.strip_prefix(root).ok().map(|relative| (*root, relative))) else {
        return refused("outside the model roots");
    };
    if !is_leftover(relative) {
        return refused("not a legacy leftover");
    }
    if find_link_component(root, relative.parent().unwrap_or(Path::new("")))?.is_some() {
        return refused("a directory on the way is a link");
    }
    if std::fs::symlink_metadata(path)?.is_file() { Ok(()) } else { refused("not a regular file") }
}

/// Whether some pattern of [`LEGACY_LEFTOVER_GLOBS`] matches `path`, starting at any component.
fn is_leftover(path: &Path) -> bool {
    let components: Vec<&str> = path.components().filter_map(|component| if let Component::Normal(name) = component { name.to_str() } else { None }).collect();
    LEGACY_LEFTOVER_GLOBS.iter().any(|glob| {
        let pattern: Vec<&str> = glob.split('/').collect();
        (0..components.len()).any(|start| matches_from(&pattern, &components[start..]))
    })
}

/// Whether `pattern` matches the whole of `components` (see [`LEGACY_LEFTOVER_GLOBS`]).
fn matches_from(pattern: &[&str], components: &[&str]) -> bool {
    match (pattern.split_first(), components.split_first()) {
        (None, None) => true,
        (Some((&"**", rest)), _) => matches_from(rest, components) || components.split_first().is_some_and(|(first, tail)| *first != STAGING_DIR && matches_from(pattern, tail)),
        (Some((segment, rest)), Some((first, tail))) => segment_matches(segment, first) && matches_from(rest, tail),
        (None, Some(_)) | (Some(_), None) => false,
    }
}

/// Whether one non-`**` pattern segment matches one component.
fn segment_matches(segment: &str, component: &str) -> bool {
    match segment.strip_prefix('*') {
        // A file name needs a stem: a bare `.part` is nothing this downloader wrote.
        Some(suffix) => component.len() > suffix.len() && component.ends_with(suffix),
        None => segment == component,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root() -> tempfile::TempDir {
        match tempfile::Builder::new().prefix("ms-sysprobe-disk-usage-").tempdir_in(std::env::temp_dir()) {
            Ok(dir) => dir,
            Err(err) => panic!("cannot create a temp dir: {err}"),
        }
    }

    fn put(root: &Path, relative: &str, len: usize) -> PathBuf {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap_or_else(|err| panic!("{err}"));
        }
        std::fs::write(&path, vec![7_u8; len]).unwrap_or_else(|err| panic!("{err}"));
        path
    }

    fn scan_of(roots: &[&Path]) -> DiskUsage {
        scan(roots, &AtomicBool::new(false)).unwrap_or_else(|err| panic!("{err}"))
    }

    #[test]
    fn leftover_patterns_reach_python_names_and_never_rust_staging() {
        for path in [
            "FLUX.1-Fill-dev-GGUF/flux1-fill-dev-Q8_0.gguf.part",
            "FLUX.1-Fill-dev-GGUF/flux1-fill-dev-Q8_0.gguf.1234.part",
            "FLUX.1-Fill-dev-GGUF/flux1-fill-dev-Q8_0.gguf.1234.part.restart",
            "FLUX.1-Fill-dev-GGUF/flux1-fill-dev-q8_0.listing.json",
            "FLUX.1-Fill-dev-GGUF/components/vae/model.safetensors.part",
            "WatermarkRemoval/slbr/model.pth.part",
            "Reline/.download/x.ckpt.part",
            "side_models/Reline/.download/deep/x.tar.xz.restart",
        ] {
            assert!(is_leftover(Path::new(path)), "{path}");
        }
        for path in [
            "FLUX.1-Fill-dev-GGUF/.download/flux1_fill_components/vae/model.safetensors.part",
            "FLUX.1-Fill-dev-GGUF/flux1-fill-dev-Q8_0.gguf",
            "WatermarkRemoval/model.pth.part",
            "WatermarkRemoval/slbr/.download/watermark_slbr_weights/model.pth.part",
            "Reline/x.ckpt.part",
            "Reline/.staging/x.tar.xz.part",
            "Torch/LaMa/models/best.ckpt.part",
        ] {
            assert!(!is_leftover(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn scan_counts_staging_and_reports_leftovers_sorted() {
        let root = temp_root();
        put(root.path(), "EasyOCR/craft.pth", 100);
        put(root.path(), "EasyOCR/.download/easyocr_en/en.zip.part", 20);
        let second = put(root.path(), "WatermarkRemoval/slbr/w.pth.part", 3);
        let first = put(root.path(), "FLUX.1-Fill-dev-GGUF/q.gguf.77.part", 5);

        let usage = scan_of(&[root.path()]);
        assert_eq!(usage.total_bytes, 128);
        assert_eq!(usage.leftover_bytes, 8);
        assert_eq!(usage.leftovers, vec![first, second]);
        assert_eq!(usage.scanned_roots, vec![root.path().to_path_buf()]);
    }

    #[cfg(unix)]
    fn symlink(target: &Path, link: &Path) {
        std::os::unix::fs::symlink(target, link).unwrap_or_else(|err| panic!("{err}"));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_target_outside_the_root_counts_once_and_is_reported() {
        let (root, outside) = (temp_root(), temp_root());
        put(root.path(), "model.bin", 10);
        let target = put(outside.path(), "dir/weights.bin", 5000);
        put(outside.path(), "dir/config.json", 7);
        symlink(&target, &root.path().join("linked_file"));
        symlink(&target, &root.path().join("linked_again"));
        symlink(&outside.path().join("dir"), &root.path().join("linked_dir"));

        let usage = scan_of(&[root.path()]);
        assert_eq!(usage.total_bytes, 5017, "the file behind two links and a linked directory counts once");
        assert_eq!(usage.linked_outside_bytes, 5007);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_target_inside_the_root_is_not_outside_and_counts_once() {
        let root = temp_root();
        let real = put(root.path(), "z/real.bin", 100);
        symlink(&real, &root.path().join("a_link"));
        symlink(&root.path().join("z"), &root.path().join("b_dir_link"));

        let usage = scan_of(&[root.path()]);
        assert_eq!(usage.total_bytes, 100);
        assert_eq!(usage.linked_outside_bytes, 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_from_one_root_into_another_counts_with_that_root() {
        let (first, second) = (temp_root(), temp_root());
        let target = put(second.path(), "w.bin", 30);
        symlink(&target, &first.path().join("link"));

        let usage = scan_of(&[first.path(), second.path()]);
        assert_eq!(usage.total_bytes, 30);
        assert_eq!(usage.linked_outside_bytes, 0);
    }

    #[cfg(unix)]
    #[test]
    fn hard_links_are_one_file() {
        let root = temp_root();
        let first = put(root.path(), "a/one.bin", 64);
        std::fs::create_dir_all(root.path().join("b")).unwrap_or_else(|err| panic!("{err}"));
        std::fs::hard_link(&first, root.path().join("b/two.bin")).unwrap_or_else(|err| panic!("{err}"));

        assert_eq!(scan_of(&[root.path()]).total_bytes, 64);
    }

    #[cfg(unix)]
    #[test]
    fn cycles_and_broken_links_end_the_walk_and_count_nothing() {
        let (root, outside) = (temp_root(), temp_root());
        put(root.path(), "model.bin", 10);
        put(outside.path(), "x.bin", 3);
        symlink(root.path(), &root.path().join("cycle"));
        symlink(&outside.path().join("nowhere"), &root.path().join("broken"));
        symlink(Path::new("self"), &root.path().join("self"));
        symlink(outside.path(), &root.path().join("out"));
        symlink(root.path(), &outside.path().join("back"));

        let usage = scan_of(&[root.path()]);
        assert_eq!(usage.total_bytes, 13);
        assert_eq!(usage.linked_outside_bytes, 3);
    }

    /// The user's layout: model files linked to another drive, reached once directly through a
    /// link, once through a chain of links, and once through a linked directory that also links back
    /// into the root (a cycle). Every target counts once, at its own size.
    #[cfg(unix)]
    #[test]
    fn symlinked_model_files_count_once_however_they_are_reached() {
        let (root, drive) = (temp_root(), temp_root());
        put(root.path(), "FLUX.2-klein-9B/config.json", 7);
        let weights = put(drive.path(), "flux9b/transformer.safetensors", 9000);
        let encoder = put(drive.path(), "flux9b/encoder.safetensors", 900);
        symlink(&weights, &root.path().join("FLUX.2-klein-9B/transformer.safetensors"));
        symlink(&encoder, &root.path().join("FLUX.2-klein-9B/encoder.safetensors"));
        // A chain: link -> link -> file.
        symlink(&root.path().join("FLUX.2-klein-9B/transformer.safetensors"), &root.path().join("FLUX.2-klein-9B/chained.safetensors"));
        // The whole folder on the other drive, linked as a directory, which links back to the root.
        symlink(&drive.path().join("flux9b"), &root.path().join("flux9b_dir"));
        symlink(root.path(), &drive.path().join("flux9b/back_to_root"));

        let usage = scan_of(&[root.path()]);
        assert_eq!(usage.total_bytes, 9907, "each physical file once");
        assert_eq!(usage.linked_outside_bytes, 9900, "the linked weights lie outside the root");
    }

    /// Removal refuses a path behind a link, so a scan must not offer one.
    #[cfg(unix)]
    #[test]
    fn a_leftover_is_never_reported_through_a_link() {
        let (root, outside) = (temp_root(), temp_root());
        put(outside.path(), "Reline/.download/x.part", 4);
        symlink(&outside.path().join("Reline"), &root.path().join("Reline"));

        let usage = scan_of(&[root.path()]);
        assert_eq!(usage.total_bytes, 4);
        assert!(usage.leftovers.is_empty());
        assert_eq!(usage.leftover_bytes, 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_physical_id_sees_through_names_and_links() {
        let root = temp_root();
        let file = put(root.path(), "a.bin", 1);
        let (hard, soft) = (root.path().join("hard.bin"), root.path().join("soft.bin"));
        std::fs::hard_link(&file, &hard).unwrap_or_else(|err| panic!("{err}"));
        symlink(&file, &soft);
        let other = put(root.path(), "b.bin", 1);

        let id = |path: &Path| PhysicalFileId::of(path).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(id(&file), id(&hard));
        assert_eq!(id(&file), id(&soft));
        assert_ne!(id(&file), id(&other));
    }

    #[test]
    fn nested_repeated_and_absent_roots_count_once() {
        let root = temp_root();
        put(root.path(), "side_models/a.bin", 10);
        put(root.path(), "Torch/b.bin", 1);
        let (nested, absent) = (root.path().join("side_models"), root.path().join("absent"));

        let usage = scan_of(&[nested.as_path(), root.path(), root.path(), absent.as_path()]);
        assert_eq!(usage.total_bytes, 11);
        assert_eq!(usage.scanned_roots, vec![root.path().to_path_buf()]);
    }

    #[test]
    fn a_set_cancel_ends_the_scan_as_interrupted() {
        let root = temp_root();
        put(root.path(), "a.bin", 1);
        let error = scan(&[root.path()], &AtomicBool::new(true)).err().map(|err| err.kind());
        assert_eq!(error, Some(std::io::ErrorKind::Interrupted));
    }

    #[test]
    fn remove_leftovers_refuses_anything_else_and_tolerates_absence() {
        let root = temp_root();
        let leftover = put(root.path(), "Reline/.download/x.part", 4);
        let model = put(root.path(), "Reline/x.ckpt", 4);
        let gone = root.path().join("Reline/.download/gone.part");
        let before = crate::ai_models::store_revision::current();

        let result = remove_leftovers(&[root.path()], &[leftover.clone(), model.clone(), gone]);
        assert_eq!(result.removed, vec![leftover.clone()]);
        assert_eq!(result.failed.iter().map(|(path, error)| (path.clone(), error.kind())).collect::<Vec<_>>(), vec![(model.clone(), std::io::ErrorKind::InvalidInput)]);
        assert!(!leftover.exists());
        assert!(model.exists());
        assert!(crate::ai_models::store_revision::current() > before);
    }

    #[test]
    fn remove_leftovers_refuses_a_matching_path_outside_the_roots() {
        let (root, outside) = (temp_root(), temp_root());
        let foreign = put(outside.path(), "Reline/.download/only-copy.part", 4);

        let result = remove_leftovers(&[root.path()], std::slice::from_ref(&foreign));
        assert!(result.removed.is_empty());
        assert_eq!(result.failed[0].1.kind(), std::io::ErrorKind::InvalidInput);
        assert!(foreign.exists());
    }

    #[test]
    fn remove_leftovers_refuses_a_path_that_climbs_out_of_a_root() {
        let root = temp_root();
        let approved = root.path().join("models");
        std::fs::create_dir_all(&approved).unwrap_or_else(|err| panic!("{err}"));
        let target = put(root.path(), "Reline/.download/only-copy.part", 4);
        let climbing = approved.join("..").join("Reline/.download/only-copy.part");

        let result = remove_leftovers(&[approved.as_path()], &[climbing]);
        assert_eq!(result.failed[0].1.kind(), std::io::ErrorKind::InvalidInput);
        assert!(target.exists());
    }

    #[cfg(unix)]
    #[test]
    fn remove_leftovers_refuses_a_symlinked_parent_and_a_symlinked_file() {
        let (root, outside) = (temp_root(), temp_root());
        let target = put(outside.path(), "x.part", 4);
        let reline = root.path().join("Reline");
        std::fs::create_dir_all(&reline).unwrap_or_else(|err| panic!("{err}"));
        std::os::unix::fs::symlink(outside.path(), reline.join(".download")).unwrap_or_else(|err| panic!("{err}"));
        let flux = root.path().join("FLUX.1-Fill-dev-GGUF");
        std::fs::create_dir_all(&flux).unwrap_or_else(|err| panic!("{err}"));
        std::os::unix::fs::symlink(&target, flux.join("q.gguf.part")).unwrap_or_else(|err| panic!("{err}"));

        let result = remove_leftovers(&[root.path()], &[reline.join(".download/x.part"), flux.join("q.gguf.part")]);
        assert!(result.removed.is_empty());
        assert_eq!(result.failed.iter().map(|(_, error)| error.kind()).collect::<Vec<_>>(), vec![std::io::ErrorKind::InvalidInput; 2]);
        assert!(target.exists());
    }
}
