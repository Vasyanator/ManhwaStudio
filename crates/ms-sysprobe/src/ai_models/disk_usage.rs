/*
File: crates/ms-sysprobe/src/ai_models/disk_usage.rs

Purpose:
What the model roots really occupy on disk, measured by walking them, and the one owner of what
counts as a stale leftover of the former Python downloader.

Key items:
- `scan()` + `DiskUsage`: total bytes under the roots, staging included, plus the leftovers found.
- `LEGACY_LEFTOVER_GLOBS`: the patterns of those leftovers.
- `RELINE_STAGING_DIR`: where the Rust Reline download stages, reserved here.
- `remove_leftovers()` + `LeftoverRemoval`: the explicit removal; refuses any other path.

Notes:
- Worker threads only: every function here touches the filesystem.
- Leftovers are never resumed and never removed on their own: only an explicit user action
  reaches `remove_leftovers`. Complete files are adopted by hash, so they are not leftovers.
- A pattern never reaches into the `.download/` of a pinned model directory: those are the
  downloader's own staging, resumable, not leftovers. `Reline/.download/` is named literally.
*/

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
    /// Bytes of every regular file under the roots, `.download/` and leftovers included.
    pub total_bytes: u64,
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

/// Walks `roots` and adds up every regular file. Symbolic links (and Windows junctions) inside a
/// root are neither followed nor counted; a root that is itself a link is walked, being the
/// caller's own choice. A root inside another one is walked once, as part of the outer one.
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
    let mut usage = DiskUsage::default();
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
        usage.scanned_roots.push(root.to_path_buf());
        scan_root(root, entries, cancel, &mut usage)?;
    }
    usage.leftovers.sort_unstable();
    ms_log::runtime_log::log_info(format!("{LOG_TAG} scan finished: roots={:?} total_bytes={} leftover_bytes={} leftovers={}", usage.scanned_roots, usage.total_bytes, usage.leftover_bytes, usage.leftovers.len()));
    Ok(usage)
}

/// Adds everything under `root` to `usage`; `entries` is its already opened listing.
fn scan_root(root: &Path, entries: std::fs::ReadDir, cancel: &AtomicBool, usage: &mut DiskUsage) -> Result<(), std::io::Error> {
    let mut pending = vec![entries];
    while let Some(listing) = pending.pop() {
        for entry in listing {
            if cancel.load(Ordering::Relaxed) {
                return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "disk scan cancelled"));
            }
            let Some(entry) = readable(entry, root) else { continue };
            // `DirEntry::file_type` and `DirEntry::metadata` describe the entry itself, never
            // what a link points at.
            let Some(kind) = readable(entry.file_type(), &entry.path()) else { continue };
            if kind.is_dir() {
                if let Some(listing) = readable(std::fs::read_dir(entry.path()), &entry.path()) {
                    pending.push(listing);
                }
            } else if kind.is_file()
                && let Some(metadata) = readable(entry.metadata(), &entry.path())
            {
                usage.total_bytes = usage.total_bytes.saturating_add(metadata.len());
                let path = entry.path();
                if is_leftover(path.strip_prefix(root).unwrap_or(&path)) {
                    usage.leftover_bytes = usage.leftover_bytes.saturating_add(metadata.len());
                    usage.leftovers.push(path);
                }
            }
        }
    }
    Ok(())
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
    #[test]
    fn a_symlink_is_neither_followed_nor_counted() {
        let (root, outside) = (temp_root(), temp_root());
        put(root.path(), "model.bin", 10);
        put(outside.path(), "huge.bin", 5000);
        let link_to_dir = root.path().join("linked_dir");
        let link_to_file = root.path().join("linked_file");
        std::os::unix::fs::symlink(outside.path(), &link_to_dir).unwrap_or_else(|err| panic!("{err}"));
        std::os::unix::fs::symlink(outside.path().join("huge.bin"), &link_to_file).unwrap_or_else(|err| panic!("{err}"));
        // A cycle would never end if links were followed.
        std::os::unix::fs::symlink(root.path(), root.path().join("cycle")).unwrap_or_else(|err| panic!("{err}"));

        assert_eq!(scan_of(&[root.path()]).total_bytes, 10);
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
