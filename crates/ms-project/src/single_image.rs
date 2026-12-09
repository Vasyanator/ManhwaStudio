/*
File: crates/ms-project/src/single_image.rs

Purpose:
The storage side of the image-set (single-image) editing mode (open one or several picture
files in a given order, edit them in the studio, write them back). The pictures are never
edited where they lie: they are decoded into a hidden, throwaway scratch chapter (one page per
file, in the order received), and the REGULAR `ProjectData::load` runs on that chapter, so
every tab, writer and loader keeps working against an ordinary chapter tree while the user's
files and folders stay untouched until an explicit Save / Save As (owned elsewhere).

Scratch layout (fixed ASCII names, never derived from the user's file name):
    <base>/<session-id>/                  session root: `.ms-single-image` marker, `.lock` (held)
    <base>/<session-id>/title/            ProjectPaths::title_dir (`settings.json` seeded here)
    <base>/<session-id>/title/chapter/src/{i:03}.png   page i: the i-th opened file, decoded
                                                     and upright (000.png, 001.png, ...)

Key items:
- `SingleImageScratch`: one reserved session root. `reserve` creates it in the order
  create_dir -> create + exclusively lock `.lock` -> write marker, so a half-created session is
  never swept. The lock is held for the scratch's whole life. `Drop` does NO I/O (a crash or a
  plain drop leaves the directory for the next startup sweep); `remove` deletes it.
- `sweep_stale_sessions`: deletes every session root under a base that carries the marker and
  whose `.lock` can be acquired (its owner process is gone). Unmarked entries are never touched.
- `estimate_image_set` / `ImageSetEstimate` / `needs_size_confirmation`: header-only size
  estimate of a set and the soft-limit decision (thresholds in `ms_config::single_image`).
- `open_image_set`: per file, in order, `decode_source` (format check against the
  readable-types table -> ICC / EXIF orientation / animation probe -> decode through
  `ms_page_ops::page_decode::page_decoder` (page limits; oversized -> `TooLarge`) -> orientation baked in -> RGBA8) then `write_scratch_page` (`PixelDigest` of
  the written buffer, PNG `{i:03}.png`); a file failing `decode_source` is SKIPPED and listed,
  a `write_scratch_page` failure aborts the set. Then `comic_type = pages` seeded once, the
  regular `ProjectData::load`, the page list checked, `SessionKind::SingleImage` set.
- `SingleImageError`: typed failure; `user_message()` is localized
  (`project.single_image.*`), `Display` is the technical text for logs.

Notes:
Native only (`cfg(not(target_arch = "wasm32"))` on the `mod` line): it needs the OS temp dir
and file locks (`File::try_lock`; a direct `flock` on Android, see `try_lock_exclusive`).
Like `project_scan.rs` it uses `std::fs` directly rather than the `ms_storage` seam: the
scratch and the user's file are real native paths, and the desktop seam is a passthrough
anyway. Every function here blocks on disk I/O and decoding: call it on
a worker (the studio's open worker, or the teardown worker that releases the scratch), never on
the GUI thread. Pixels and ICC bytes are
never logged.
*/

use std::fmt;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};

use image::codecs::gif::GifDecoder;
use image::codecs::png::PngDecoder;
use image::codecs::webp::WebPDecoder;
use image::metadata::Orientation;
use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat, ImageReader, RgbaImage};
use ms_page_ops::page_decode::{PageDecodeError, PageSizeError, page_decoder};
use ms_config::single_image::{IMAGE_SET_CONFIRM_COUNT, IMAGE_SET_CONFIRM_DECODED_BYTES, INPUT_FILE_TYPES, SCRATCH_LOCK_FILE, SCRATCH_MARKER_FILE, input_extensions};
use ms_log::runtime_log;
use serde_json::Value;

use crate::{PixelDigest, ProjectData, SessionKind, SingleImageSession, SkippedSource, SourceImageFacts, SourceImageFormat};

/// Title directory name inside a session root.
const SCRATCH_TITLE_DIR: &str = "title";
/// Chapter directory name inside the scratch title.
const SCRATCH_CHAPTER_DIR: &str = "chapter";
/// At most this many file names are listed in the "nothing opened" message; the rest are
/// summarized as a count.
const NOTHING_OPENED_LISTED_NAMES: usize = 10;
/// Session-root name attempts before `reserve` gives up on name collisions. A collision needs
/// the same pid, nanosecond timestamp and counter, so more than one retry means a broken clock
/// or a hostile directory; the bound keeps `reserve` from spinning.
const RESERVE_MAX_ATTEMPTS: u32 = 16;

/// Process-wide counter that disambiguates session ids created within one clock tick.
static SESSION_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Failure of an image-set (single-image) operation. The first six variants describe ONE
/// source file; inside [`open_image_set`] they make that file skipped, not the open fail.
///
/// `Display` is the technical text for logs (paths, operation, OS error);
/// [`SingleImageError::user_message`] is the localized text for the user.
#[derive(Debug)]
pub enum SingleImageError {
    /// The source path does not exist.
    NotFound { path: PathBuf },
    /// The source path exists but is not a regular file (a directory, a socket, ...).
    NotAFile { path: PathBuf },
    /// The content is not one of the readable types (`ms_config::single_image::INPUT_FILE_TYPES`).
    /// `detected` names what was recognized, or `unknown`.
    UnsupportedFormat { path: PathBuf, detected: String },
    /// The file has a readable type but could not be decoded (damaged, truncated, over the
    /// decoder memory limits).
    Decode { path: PathBuf, reason: String },
    /// The header names a size outside the page limits (`ms_raster::page_limits`); refused
    /// before any pixel allocation by `ms_page_ops::page_decode`.
    TooLarge { path: PathBuf, size: PageSizeError },
    /// A filesystem operation failed. `op` is a short technical description.
    Io { op: &'static str, path: PathBuf, source: io::Error },
    /// The session lock file could not be created or locked.
    Lock { path: PathBuf, reason: String },
    /// The prepared scratch chapter did not load as exactly the opened pages, in order.
    ProjectLoad { reason: String },
    /// No file of the set could be opened; `skipped` lists every requested file with its
    /// reason (callers' `prior_skipped` first).
    NothingOpened { skipped: Vec<SkippedSource> },
    /// The caller's cancel flag stopped the open.
    Cancelled,
}

impl SingleImageError {
    /// Localized message for the user: what failed and what to check. Technical detail stays
    /// in the `Display` text that callers log.
    #[must_use]
    pub fn user_message(&self) -> String {
        match self {
            Self::NotFound { path } => tf!("project.single_image.not_found_error", path = path.display()),
            Self::NotAFile { path } => tf!("project.single_image.not_a_file_error", path = path.display()),
            Self::UnsupportedFormat { path, .. } => {
                let types = input_extensions().collect::<Vec<_>>().join(", ");
                tf!("project.single_image.unsupported_format_error", path = path.display(), types = types)
            }
            Self::Decode { path, .. } => tf!("project.single_image.decode_error", path = path.display()),
            Self::TooLarge { path, size } => crate::page_too_large_message(path, *size),
            Self::Io { path, .. } => tf!("project.single_image.io_error", path = path.display()),
            Self::Lock { path, .. } => tf!("project.single_image.lock_error", path = path.display()),
            Self::ProjectLoad { .. } => t!("project.single_image.project_load_error").to_string(),
            Self::NothingOpened { skipped } => nothing_opened_message(skipped),
            Self::Cancelled => t!("project.single_image.open_cancelled_status").to_string(),
        }
    }
}

/// User text of [`SingleImageError::NothingOpened`]. With exactly one requested file it is that
/// file's own reason, word for word what a one-image open has always shown; otherwise the
/// listed file names (see [`listed_file_names`]), one per line, plus "and N more".
fn nothing_opened_message(skipped: &[SkippedSource]) -> String {
    if let [only] = skipped {
        return only.message.clone();
    }
    let (names, rest) = listed_file_names(skipped);
    let mut files = names.join("\n");
    if rest > 0 {
        files.push('\n');
        files.push_str(&tp!("project.single_image.more_files_label", rest));
    }
    tf!("project.single_image.nothing_opened_error", files = files)
}

/// The file names (the path's last component, else the whole path) of the first
/// `NOTHING_OPENED_LISTED_NAMES` skipped entries, and how many entries are left unlisted.
fn listed_file_names(skipped: &[SkippedSource]) -> (Vec<String>, usize) {
    let names = skipped
        .iter()
        .take(NOTHING_OPENED_LISTED_NAMES)
        .map(|entry| entry.path.file_name().map_or_else(|| entry.path.display().to_string(), |name| name.to_string_lossy().into_owned()))
        .collect();
    (names, skipped.len().saturating_sub(NOTHING_OPENED_LISTED_NAMES))
}

impl fmt::Display for SingleImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound { path } => write!(f, "single image not found: {}", path.display()),
            Self::NotAFile { path } => write!(f, "single image path is not a regular file: {}", path.display()),
            Self::UnsupportedFormat { path, detected } => {
                write!(f, "unsupported single image format '{detected}': {}", path.display())
            }
            Self::Decode { path, reason } => write!(f, "failed to decode single image {}: {reason}", path.display()),
            Self::TooLarge { path, size } => write!(f, "single image {} refused: {size}", path.display()),
            Self::Io { op, path, source } => write!(f, "single image I/O failed ({op}) at {}: {source}", path.display()),
            Self::Lock { path, reason } => write!(f, "single image scratch lock failed at {}: {reason}", path.display()),
            Self::ProjectLoad { reason } => write!(f, "single image scratch chapter failed to load: {reason}"),
            Self::NothingOpened { skipped } => write!(f, "no file of the image set could be opened ({} skipped)", skipped.len()),
            Self::Cancelled => write!(f, "image set open cancelled"),
        }
    }
}

impl std::error::Error for SingleImageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::NotFound { .. }
            | Self::NotAFile { .. }
            | Self::UnsupportedFormat { .. }
            | Self::Decode { .. }
            | Self::TooLarge { .. }
            | Self::Lock { .. }
            | Self::ProjectLoad { .. }
            | Self::NothingOpened { .. }
            | Self::Cancelled => None,
        }
    }
}

/// Builds an [`SingleImageError::Io`].
fn io_error(op: &'static str, path: &Path, source: io::Error) -> SingleImageError {
    SingleImageError::Io { op, path: path.to_path_buf(), source }
}

/// One reserved scratch session root, alive while this value holds its `.lock`.
///
/// Dropping it performs NO I/O (the directory stays, its lock is released, and the next
/// startup sweep removes it); [`SingleImageScratch::remove`] deletes it explicitly.
#[derive(Debug)]
pub struct SingleImageScratch {
    root: PathBuf,
    /// Exclusively locked `.lock` handle; holding it is what marks the session as live.
    lock: File,
}

impl SingleImageScratch {
    /// Creates a new uniquely named session root `<base>/<pid>-<nanos>-<n>` (creating `base`
    /// as needed), locks its `.lock` file exclusively and writes the marker, in that order.
    /// Blocking but cheap (a few small file operations).
    ///
    /// # Errors
    /// `Io` when `base` or the session root cannot be created or the marker cannot be written;
    /// `Lock` when the lock file cannot be created or locked. A partly created root is removed
    /// again (a failure there is logged).
    pub fn reserve(base: &Path) -> Result<Self, SingleImageError> {
        std::fs::create_dir_all(base).map_err(|err| io_error("create scratch base", base, err))?;
        let root = create_unique_session_dir(base)?;
        match lock_and_mark(&root) {
            Ok(lock) => {
                runtime_log::log_info(format!("single image: reserved scratch session {}", root.display()));
                Ok(Self { root, lock })
            }
            Err(err) => {
                // The marker is written last, so a root that failed here carries no marker and
                // would never be swept: remove it now.
                if let Err(cleanup) = std::fs::remove_dir_all(&root) {
                    runtime_log::log_warn(format!(
                        "single image: could not remove half-created scratch {}: {cleanup}",
                        root.display()
                    ));
                }
                Err(err)
            }
        }
    }

    /// The session root directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The scratch chapter directory (`<root>/title/chapter`), the directory handed to
    /// `ProjectData::load`. It exists only after [`open_image_set`] created it.
    #[must_use]
    pub fn chapter_dir(&self) -> PathBuf {
        self.root.join(SCRATCH_TITLE_DIR).join(SCRATCH_CHAPTER_DIR)
    }

    /// Releases the lock and deletes the whole session root. Blocking recursive delete:
    /// NEVER call it on the GUI thread (the app calls it after its window has closed). A root
    /// that is already gone (a concurrent sweep raced the unlock) counts as success.
    ///
    /// # Errors
    /// `Io` when the directory exists but cannot be deleted; the next startup sweep retries.
    pub fn remove(self) -> Result<(), SingleImageError> {
        let Self { root, lock } = self;
        // Close the handle first: Windows cannot delete a file that is still open.
        drop(lock);
        match std::fs::remove_dir_all(&root) {
            Ok(()) => {
                runtime_log::log_info(format!("single image: removed scratch session {}", root.display()));
                Ok(())
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(io_error("remove scratch session", &root, err)),
        }
    }
}

/// Creates a fresh session directory under `base`; retries on a name collision.
fn create_unique_session_dir(base: &Path) -> Result<PathBuf, SingleImageError> {
    let pid = std::process::id();
    let mut last_collision = base.to_path_buf();
    for _ in 0..RESERVE_MAX_ATTEMPTS {
        // A clock before the epoch only weakens uniqueness; the counter and `create_dir`'s
        // AlreadyExists check still keep two sessions apart.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let counter = SESSION_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let candidate = base.join(format!("{pid}-{nanos}-{counter}"));
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => last_collision = candidate,
            Err(err) => return Err(io_error("create scratch session", &candidate, err)),
        }
    }
    Err(io_error(
        "create scratch session",
        &last_collision,
        io::Error::new(io::ErrorKind::AlreadyExists, "no free session name"),
    ))
}

/// Creates and exclusively locks `<root>/.lock`, then writes the marker. Returns the held
/// lock handle.
fn lock_and_mark(root: &Path) -> Result<File, SingleImageError> {
    let lock_path = root.join(SCRATCH_LOCK_FILE);
    let lock = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock_path)
        .map_err(|err| SingleImageError::Lock { path: lock_path.clone(), reason: err.to_string() })?;
    try_lock_exclusive(&lock).map_err(|err| SingleImageError::Lock { path: lock_path.clone(), reason: try_lock_error_text(&err) })?;
    let marker_path = root.join(SCRATCH_MARKER_FILE);
    std::fs::write(&marker_path, b"").map_err(|err| io_error("write scratch marker", &marker_path, err))?;
    Ok(lock)
}

/// Takes a non-blocking exclusive advisory lock on `file`, held until the handle is dropped.
/// `WouldBlock` means another open handle (any process) holds it; `Error` carries the OS error.
///
/// Off Android this is exactly `File::try_lock`. The std of the stable toolchains this crate
/// builds with returns `Unsupported` from `File::try_lock` on Android without making a syscall
/// (Android is missing from std's flock cfg list), so there the same `flock(LOCK_EX | LOCK_NB)`
/// newer std uses is called directly. Removal condition: drop the Android branch once the
/// minimum toolchain (`rust-version` in the root `Cargo.toml`) ships a std whose
/// `File::try_lock` supports Android.
fn try_lock_exclusive(file: &File) -> Result<(), TryLockError> {
    #[cfg(target_os = "android")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: `flock` only reads the descriptor number; `file` is borrowed for the whole
        // call, so the descriptor stays open and owned by it. No memory is passed.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        // EWOULDBLOCK == EAGAIN on Linux/bionic: the lock is held through another handle.
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
            Err(TryLockError::WouldBlock)
        } else {
            Err(TryLockError::Error(err))
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        file.try_lock()
    }
}

/// Technical text of a lock failure. `TryLockError`'s own `Display` hides the inner OS error
/// ("lock acquisition failed due to I/O error"), so the cause is spelled out here.
fn try_lock_error_text(err: &TryLockError) -> String {
    match err {
        TryLockError::WouldBlock => "lock is held by another open handle".to_owned(),
        TryLockError::Error(inner) => format!("{inner} ({:?})", inner.kind()),
    }
}

/// Outcome of [`sweep_stale_sessions`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SweepReport {
    /// Stale session roots deleted.
    pub removed: usize,
    /// Marked session roots skipped because another live session holds their lock.
    pub live: usize,
    /// One technical line per entry that could not be inspected or deleted (also logged).
    pub errors: Vec<String>,
}

/// Deletes every stale session root under `base`: a directory that carries the marker file
/// and whose `.lock` can be acquired (its owner exited or crashed). Unmarked entries,
/// symlinks and plain files are never touched; a missing `base` is an empty report. A marked
/// root whose lock file is gone is a half-removed dead session and is deleted too. Blocking:
/// run it at startup before any window exists, or on a worker.
#[must_use]
pub fn sweep_stale_sessions(base: &Path) -> SweepReport {
    let mut report = SweepReport::default();
    let entries = match std::fs::read_dir(base) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return report,
        Err(err) => {
            push_sweep_error(&mut report, format!("read scratch base {}: {err}", base.display()));
            return report;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                push_sweep_error(&mut report, format!("read entry of {}: {err}", base.display()));
                continue;
            }
        };
        let root = entry.path();
        // `DirEntry::file_type` does not follow symlinks, so a link into a foreign tree is
        // never treated as a session root.
        match entry.file_type() {
            Ok(file_type) if file_type.is_dir() => {}
            Ok(_) => continue,
            Err(err) => {
                push_sweep_error(&mut report, format!("stat {}: {err}", root.display()));
                continue;
            }
        }
        match std::fs::symlink_metadata(root.join(SCRATCH_MARKER_FILE)) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => continue,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                push_sweep_error(&mut report, format!("stat marker in {}: {err}", root.display()));
                continue;
            }
        }
        match session_is_stale(&root) {
            Ok(true) => match std::fs::remove_dir_all(&root) {
                Ok(()) => report.removed += 1,
                // Another instance swept it first.
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => push_sweep_error(&mut report, format!("remove {}: {err}", root.display())),
            },
            Ok(false) => report.live += 1,
            Err(err) => push_sweep_error(&mut report, format!("lock {}: {err}", root.display())),
        }
    }
    if report.removed > 0 {
        runtime_log::log_info(format!(
            "single image: swept {} stale scratch session(s) under {}",
            report.removed,
            base.display()
        ));
    }
    report
}

/// `true` when nobody holds the session's `.lock`. The probe handle is dropped before the
/// caller deletes the directory (Windows cannot delete an open file).
fn session_is_stale(root: &Path) -> io::Result<bool> {
    let lock_path = root.join(SCRATCH_LOCK_FILE);
    let lock = match OpenOptions::new().write(true).open(&lock_path) {
        Ok(lock) => lock,
        // Marker present but lock gone: a remove that was interrupted mid-way.
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(err) => return Err(err),
    };
    match try_lock_exclusive(&lock) {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

/// Records and logs one sweep problem.
fn push_sweep_error(report: &mut SweepReport, message: String) {
    runtime_log::log_warn(format!("single image: scratch sweep: {message}"));
    report.errors.push(message);
}

/// Size of an image set as estimated before it is opened (see [`estimate_image_set`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageSetEstimate {
    /// Number of requested files.
    pub count: usize,
    /// Bytes the decoded pages would take as RGBA8 (4 bytes per pixel), from the file headers.
    /// A file whose header cannot be read counts as 0 (the open reports it as skipped).
    pub decoded_bytes: u64,
}

/// Estimates the memory an image set would decode into, from the file HEADERS only (no pixel
/// decode): `width * height * 4` per readable file, saturating. The dimensions are the stored
/// ones; an EXIF rotation swaps them without changing the product. Blocking (opens every file):
/// worker thread only.
#[must_use]
pub fn estimate_image_set(sources: &[PathBuf]) -> ImageSetEstimate {
    let decoded_bytes = sources.iter().map(|source| header_decoded_bytes(source)).fold(0_u64, u64::saturating_add);
    ImageSetEstimate { count: sources.len(), decoded_bytes }
}

/// RGBA8 byte size of one file from its header, 0 when the header cannot be read (logged; the
/// open itself reports that file as skipped with the real reason).
fn header_decoded_bytes(source: &Path) -> u64 {
    // `ImageReader::open` presets the format from the extension, so a signature-less TGA is
    // still measured; any recognized content signature overrides it.
    let dimensions = ImageReader::open(source)
        .and_then(ImageReader::with_guessed_format)
        .map_err(image::ImageError::from)
        .and_then(ImageReader::into_dimensions);
    match dimensions {
        Ok((width, height)) => u64::from(width).saturating_mul(u64::from(height)).saturating_mul(4),
        Err(err) => {
            runtime_log::log_info(format!(
                "single image: size estimate cannot read the header of {}: {err}; counted as 0 bytes",
                source.display()
            ));
            0
        }
    }
}

/// `true` when an image set is large enough to ask the user before opening it: more than
/// `ms_config::single_image::IMAGE_SET_CONFIRM_COUNT` files, or more than
/// `IMAGE_SET_CONFIRM_DECODED_BYTES` of decoded pages. There is no hard cap.
#[must_use]
pub fn needs_size_confirmation(estimate: &ImageSetEstimate) -> bool {
    estimate.count > IMAGE_SET_CONFIRM_COUNT || estimate.decoded_bytes > IMAGE_SET_CONFIRM_DECODED_BYTES
}

/// File name of scratch page `page_idx`: the canonical zero-padded `{idx:03}.png` that
/// `ProjectData::load`'s page normalization also produces, so the load never renames a page and
/// its numeric sort keeps the received order past 999 (`1000.png` sorts after `999.png`).
fn scratch_page_file_name(page_idx: usize) -> String {
    format!("{page_idx:03}.png")
}

/// Maps a recognized `image` format onto the readable single-image types, `None` for any
/// format outside `ms_config::single_image::INPUT_FILE_TYPES`.
fn source_format_of(format: ImageFormat) -> Option<SourceImageFormat> {
    match format {
        ImageFormat::Png => Some(SourceImageFormat::Png),
        ImageFormat::Jpeg => Some(SourceImageFormat::Jpeg),
        ImageFormat::WebP => Some(SourceImageFormat::WebP),
        ImageFormat::Gif => Some(SourceImageFormat::Gif),
        ImageFormat::Bmp => Some(SourceImageFormat::Bmp),
        ImageFormat::Tiff => Some(SourceImageFormat::Tiff),
        ImageFormat::Tga => Some(SourceImageFormat::Tga),
        ImageFormat::Qoi => Some(SourceImageFormat::Qoi),
        // `ImageFormat` is non-exhaustive; every other format (AVIF, PNM, ICO, ...) is
        // deliberately not an input type of this mode.
        _ => None,
    }
}

/// `true` when `extension` (any case) is listed for `format` in `INPUT_FILE_TYPES`.
fn extension_names_format(extension: Option<&str>, format: SourceImageFormat) -> bool {
    let Some(extension) = extension.map(str::to_ascii_lowercase) else {
        return false;
    };
    INPUT_FILE_TYPES
        .iter()
        .filter(|file_type| file_type.extensions.contains(&extension.as_str()))
        .filter_map(|file_type| file_type.extensions.first().copied().and_then(ImageFormat::from_extension))
        .any(|listed| source_format_of(listed) == Some(format))
}

/// `true` when the source holds more than one frame. Only the first frame is ever opened.
fn probe_animated(bytes: &[u8], format: SourceImageFormat, path: &Path) -> Result<bool, SingleImageError> {
    let decode_err = |err: image::ImageError| SingleImageError::Decode { path: path.to_path_buf(), reason: err.to_string() };
    match format {
        SourceImageFormat::Png => PngDecoder::new(Cursor::new(bytes)).and_then(|decoder| decoder.is_apng()).map_err(decode_err),
        SourceImageFormat::WebP => WebPDecoder::new(Cursor::new(bytes)).map(|decoder| decoder.has_animation()).map_err(decode_err),
        SourceImageFormat::Gif => {
            let decoder = GifDecoder::new(Cursor::new(bytes)).map_err(decode_err)?;
            // Any second item counts, a failing one included: it proves there is more than
            // one frame, and treating it as animated only disables the in-place save.
            Ok(decoder.into_frames().take(2).count() > 1)
        }
        SourceImageFormat::Jpeg | SourceImageFormat::Bmp | SourceImageFormat::Tiff | SourceImageFormat::Tga | SourceImageFormat::Qoi => Ok(false),
    }
}

/// One source file decoded and probed, not yet written into the scratch chapter.
struct DecodedSource {
    source_path: PathBuf,
    source_format: SourceImageFormat,
    extension_matches_content: bool,
    source_animated: bool,
    exif_orientation_applied: bool,
    icc_profile: Option<Vec<u8>>,
    /// The upright (orientation-applied) pixels reduced to RGBA8: exactly what is written.
    rgba: RgbaImage,
}

/// Reads, probes and decodes ONE source file. Every error here concerns that file alone (the
/// image-set open skips it and continues); nothing is written.
///
/// The format is detected from the content (the extension decides only for TGA, which has no
/// signature) and must be a readable type. The ICC profile and EXIF orientation come from the
/// decoder; the orientation is baked into the pixels, which are reduced to RGBA8 once. Decoding
/// uses the default `image::Limits`. The source file and its folder are only READ.
///
/// # Errors
/// `NotFound` / `NotAFile` for a bad path, `UnsupportedFormat` for content outside the readable
/// types, `Decode` for a damaged or over-limit image, `Io` when the file cannot be resolved,
/// stat-ed, read or probed.
fn decode_source(source: &Path) -> Result<DecodedSource, SingleImageError> {
    let source_path = std::path::absolute(source).map_err(|err| io_error("resolve source path", source, err))?;
    match std::fs::metadata(&source_path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Err(SingleImageError::NotAFile { path: source_path }),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Err(SingleImageError::NotFound { path: source_path }),
        Err(err) => return Err(io_error("stat source image", &source_path, err)),
    }
    // One read serves the animation probe and the decode.
    let bytes = std::fs::read(&source_path).map_err(|err| io_error("read source image", &source_path, err))?;

    // The CONTENT signature decides the format. TGA is the one readable type without a
    // signature, so only there the extension decides; any other unrecognized content is
    // unsupported, whatever the file is named (a `.png` holding garbage is not "a PNG").
    let extension = source_path.extension().and_then(|ext| ext.to_str());
    let content_format = ImageReader::new(Cursor::new(bytes.as_slice()))
        .with_guessed_format()
        .map_err(|err| io_error("probe source image format", &source_path, err))?
        .format();
    let (source_format, image_format) = match content_format {
        Some(format) => match source_format_of(format) {
            Some(source_format) => (source_format, format),
            None => {
                let detected = format!("{format:?}").to_ascii_lowercase();
                return Err(SingleImageError::UnsupportedFormat { path: source_path, detected });
            }
        },
        None if extension_names_format(extension, SourceImageFormat::Tga) => (SourceImageFormat::Tga, ImageFormat::Tga),
        None => return Err(SingleImageError::UnsupportedFormat { path: source_path, detected: "unknown".to_string() }),
    };
    // Without a content signature (TGA) the extension decided the format, so it agrees.
    let extension_matches_content = content_format.is_none() || extension_names_format(extension, source_format);
    let source_animated = probe_animated(&bytes, source_format, &source_path)?;
    let reader = ImageReader::with_format(Cursor::new(bytes.as_slice()), image_format);

    let decode_err = |err: image::ImageError| SingleImageError::Decode { path: source_path.clone(), reason: err.to_string() };
    // The page decoder: header-first size check, then the page limits (not `image`'s 512 MiB
    // default, which refuses tall webtoon pages the app otherwise accepts).
    let mut decoder = page_decoder(reader).map_err(|err| match err {
        PageDecodeError::TooLarge(size) => SingleImageError::TooLarge { path: source_path.clone(), size },
        PageDecodeError::Image(err) => decode_err(err),
        PageDecodeError::Io(err) => io_error("read source image header", &source_path, err),
    })?;
    // ICC and orientation are metadata: an unreadable block is logged and the pixels still
    // open (without the profile / unrotated) rather than refusing the whole image.
    let icc_profile = decoder.icc_profile().unwrap_or_else(|err| {
        runtime_log::log_warn(format!("single image: ICC profile unreadable in {}: {err}", source_path.display()));
        None
    });
    let orientation = decoder.orientation().unwrap_or_else(|err| {
        runtime_log::log_warn(format!("single image: EXIF orientation unreadable in {}: {err}", source_path.display()));
        Orientation::NoTransforms
    });
    let mut image = DynamicImage::from_decoder(decoder).map_err(decode_err)?;
    image.apply_orientation(orientation);
    // 16-bit and float sources are reduced to RGBA8 here, like every page the app works on;
    // `into_rgba8` reuses the buffer when the image already is RGBA8.
    let rgba = image.into_rgba8();
    Ok(DecodedSource {
        source_path,
        source_format,
        extension_matches_content,
        source_animated,
        exif_orientation_applied: orientation != Orientation::NoTransforms,
        icc_profile,
        rgba,
    })
}

/// Writes `decoded` as scratch page `page_idx` into `src_dir` and returns its facts, with the
/// digest of exactly the written buffer. Every error here is a scratch failure (fatal for the
/// whole set), never a property of the source file.
///
/// # Errors
/// `Io` when the page cannot be encoded or written.
fn write_scratch_page(decoded: DecodedSource, page_idx: usize, src_dir: &Path) -> Result<SourceImageFacts, SingleImageError> {
    let DecodedSource { source_path, source_format, extension_matches_content, source_animated, exif_orientation_applied, icc_profile, rgba } = decoded;
    let (width_px, height_px) = rgba.dimensions();
    let opened_digest = PixelDigest::of_rgba8(width_px, height_px, rgba.as_raw());
    let page_path = src_dir.join(scratch_page_file_name(page_idx));
    // The shared service-format PNG writer (RGBA8, fast compression).
    crate::write_png_rgba8_fast(&rgba, &page_path).map_err(|err| io_error("write scratch page", &page_path, io::Error::other(format!("{err:#}"))))?;
    runtime_log::log_info(format!(
        "single image: page {page_idx} prepared from {} (format {}, {width_px}x{height_px}, animated {source_animated}, orientation applied {exif_orientation_applied}, icc {}, extension matches content {extension_matches_content})",
        source_path.display(),
        source_format.as_str(),
        if icc_profile.is_some() { "present" } else { "absent" },
    ));
    Ok(SourceImageFacts { source_path, source_format, extension_matches_content, source_animated, exif_orientation_applied, icc_profile, opened_digest })
}

/// Opens an ORDERED set of picture files as one image-set session: page `i` of a fresh scratch
/// chapter is the `i`-th file that opened, in the order given; files that cannot be opened are
/// left out and listed. Then the regular `ProjectData::load` runs on the scratch chapter and its
/// `session` is set to `SessionKind::SingleImage`. A one-file set is the classic single-image
/// mode.
///
/// - Files are decoded SEQUENTIALLY (one decoded image in memory at a time); each is written as
///   `<chapter>/src/{i:03}.png` and hashed once (`SourceImageFacts::opened_digest`).
/// - `prior_skipped`: files the caller already rejected (e.g. a failed copy), listed first in the
///   session's `skipped`, before the ones skipped here.
/// - `progress(done, total)`: called with `(0, total)` first and after every file, skipped ones
///   included (`total == sources.len()`).
/// - `cancel` is checked before every file and before the final load.
/// - `comic_type = pages` is seeded once into the scratch title's `settings.json`.
///
/// Call it once per freshly reserved scratch. The user's files and folders are only READ.
/// Blocking: the studio open worker only.
///
/// # Errors
/// Per-file problems (`NotFound`, `NotAFile`, `UnsupportedFormat`, `Decode`, a source `Io`) are
/// NOT errors: the file is skipped (logged in technical form). The open fails with
/// `NothingOpened` when no file opened, `Cancelled` when `cancel` was set, `Io` when the scratch
/// chapter cannot be created, a page cannot be written or the comic type cannot be seeded, and
/// `ProjectLoad` when the scratch chapter does not load as exactly the opened pages in order.
pub fn open_image_set(
    sources: &[PathBuf],
    prior_skipped: Vec<SkippedSource>,
    scratch: &SingleImageScratch,
    user_settings: &Value,
    progress: &mut dyn FnMut(usize, usize),
    cancel: &AtomicBool,
) -> Result<ProjectData, SingleImageError> {
    let total = sources.len();
    let chapter_dir = scratch.chapter_dir();
    let src_dir = chapter_dir.join(ms_config::SRC_DIR);
    std::fs::create_dir_all(&src_dir).map_err(|err| io_error("create scratch chapter", &src_dir, err))?;

    let mut opened: Vec<SourceImageFacts> = Vec::with_capacity(total);
    let mut skipped = prior_skipped;
    progress(0, total);
    for (index, source) in sources.iter().enumerate() {
        if cancel.load(AtomicOrdering::Relaxed) {
            runtime_log::log_info(format!("single image: open cancelled after {index} of {total} file(s)"));
            return Err(SingleImageError::Cancelled);
        }
        match decode_source(source) {
            Ok(decoded) => opened.push(write_scratch_page(decoded, opened.len(), &src_dir)?),
            Err(err) => {
                runtime_log::log_warn(format!("single image: skipped file {} of {total}: {err}", index + 1));
                skipped.push(SkippedSource { path: source.clone(), message: err.user_message() });
            }
        }
        progress(index + 1, total);
    }
    if opened.is_empty() {
        runtime_log::log_warn(format!("single image: none of {total} file(s) could be opened ({} skipped)", skipped.len()));
        return Err(SingleImageError::NothingOpened { skipped });
    }
    if cancel.load(AtomicOrdering::Relaxed) {
        runtime_log::log_info("single image: open cancelled before the scratch chapter load");
        return Err(SingleImageError::Cancelled);
    }

    // D4: seed `comic_type` so the load yields `Some(Pages)` and no comic-type prompt opens, and
    // the per-title layout marker so the whole layout comes from the «Pages» preset instead of the
    // user's legacy global values.
    let settings_file = scratch.root().join(SCRATCH_TITLE_DIR).join(ms_config::PROJECT_SETTINGS_FILE);
    crate::seed_image_set_title(&settings_file, ms_docstore::Durability::Contents)
        .map_err(|err| io_error("seed scratch title settings", &settings_file, io::Error::other(err)))?;

    let mut data = ProjectData::load(&chapter_dir, user_settings).map_err(|err| SingleImageError::ProjectLoad { reason: format!("{err:#}") })?;
    check_loaded_pages(&data, opened.len(), &chapter_dir)?;
    let page_count = opened.len();
    let skipped_count = skipped.len();
    let session = SingleImageSession::new(opened, skipped, scratch.root().to_path_buf())
        .ok_or_else(|| SingleImageError::ProjectLoad { reason: "image-set session built without a page".to_owned() })?;
    runtime_log::log_info(format!("single image: opened an image set of {page_count} page(s), {skipped_count} file(s) skipped"));
    data.session = SessionKind::SingleImage(Arc::new(session));
    Ok(data)
}

/// Checks that the scratch chapter loaded as exactly `expected` pages named `000.png`,
/// `001.png`, ... in that order, so `Page::idx == i` maps onto the `i`-th opened source.
fn check_loaded_pages(data: &ProjectData, expected: usize, chapter_dir: &Path) -> Result<(), SingleImageError> {
    if data.pages.len() != expected {
        return Err(SingleImageError::ProjectLoad {
            reason: format!("scratch chapter {} has {} pages, expected {expected}", chapter_dir.display(), data.pages.len()),
        });
    }
    for (position, page) in data.pages.iter().enumerate() {
        let name = page.path.file_name().and_then(|name| name.to_str());
        if page.idx != position || name != Some(scratch_page_file_name(position).as_str()) {
            return Err(SingleImageError::ProjectLoad {
                reason: format!("scratch page {position} loaded as {} (idx {}), expected {}", page.path.display(), page.idx, scratch_page_file_name(position)),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "single_image_tests.rs"]
mod tests;
