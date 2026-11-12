/*
File: crates/ms-sysprobe/src/ai_models/external.rs

Purpose:
Pinned, verified downloader for EXTERNAL (third-party) models, plus the stat-only status
probe that tells a caller whether such a model is installed. The specs themselves live in
`external_catalog.rs` (EasyOCR's language rule in `easyocr.rs`); this file owns only the
mechanics.

Key items:
- `ExternalModelSpec`: one pinned model — its `ExternalSource` (a Hugging Face repository
  at a commit, a plain HTTPS base URL, or a Google Drive file), the target directory relative to `side_models`,
  its `DirLayout` and the file allowlist.
- `ExternalFile` + `FileOrigin`: one pinned file (exact size + lowercase sha256), fetched
  directly or extracted from a pinned zip archive (`ZipMember`).
- `external_model_status()` / `installed_dir()`: stat-only probes (no hashing, no network);
  an unmarked directory holding some of the files at their pinned size reads `Partial`.
- `external_model_on_disk_bytes()`: stat-only disk use of one spec; `external_model_disk_facts()`
  + `ExternalDiskFacts` split it by file, and `ExternalModelSpec::shares_file_with()` names what
  a sibling of a `Shared` directory lists too.
- `delete_external_models()` + `BundleDelete` / `DeleteReport` / `DeleteError`: removes a bundle of
  specs, refusing the whole of it before anything changes and keeping a file a sibling spec of a
  `Shared` directory still holds, and in an `Exclusive` one also the files an older pin recorded
  (`recorded_stale_files`); `delete_leftovers()` lists what a failed delete left; `set_before_delete_hook()` + `DeleteTarget`: the one call that releases a loaded
  model first. The helpers the main-repository delete shares are `pub(super)`.
- `verify_external_model()` + `VerifyReport`: the repair path — hash every file against its
  pin, delete mismatching ones and the markers of every spec listing them.
- `unmarked_files_present()` + `adopt_external_model()`: ADOPTION of a model whose files are
  already on disk with no completion marker at all (e.g. written by an older downloader; a
  marker of another identity is an older install, upgraded only by a download):
  a stat-only probe, then hashing every file against its pin and writing the marker. No
  network, nothing deleted.
- `download_external_model()`: blocking download with byte progress, cancel, resume,
  automatic retry of transient network failures, size + sha256 verification, atomic
  per-file publish and a completion marker. A `gated` Hugging Face spec is access-checked
  (`hf_access`) before its first transfer; a definite refusal (preflight, or a 401 / 403 of a
  gated spec mid-transfer) is the typed `ExternalModelError::AccessDenied`.
- `ExternalModelSpec::gated_repo()`: the one owner of "which gated repository does this spec
  download from" (the preflight, the download controller and the FLUX.2 klein panel ask it).
- `download_with()`: the testable core with an injected `RangeFetcher`, `RetryPolicy`
  (injected backoff sleep) and `RemoteSource` (file URLs, token presence, access probe).
  One file is fetched and published by `ms_download::fetch_verified`, an archive member extracted by
  `ms_download::unpack::zip_member_atomic`; this file adds the pins, the staging layout and
  the markers. Before a missing `Direct` file is fetched, `seed.rs` may put a catalog twin in its
  place; the fetch then keeps it by hash like any other file on disk.
- `ExternalModelError`: typed errors; `Display` is English diagnostic text for logs, the UI
  maps variants to localized messages.

On-disk layout of one model directory (`<side_models>/<spec.dir>`):
- the published files at their catalog paths;
- the completion marker, written last, so "installed" means "this exact spec was fully
  downloaded and verified": `.ms_model_complete.json` for an `Exclusive` directory (one
  spec owns it), `.ms_model_complete.<id>.json` for a `Shared` one (several specs publish
  into it, e.g. every EasyOCR script next to the one shared detector);
- staging while a download is unfinished — `.download/` (Exclusive) or `.download/<id>/`
  (Shared): `<remote path>.part` files (a zip-member file stages its archive), the verified
  archives themselves until their member is extracted, `in_progress.json` (identity of the
  spec the parts belong to), `previous_marker.json` (the retired marker of an older
  install) and `abandoned_files.json` (file paths of discarded in-progress identities of
  other pins); the last two feed the stale-file cleanup of an Exclusive directory;
- the deletion tombstone `.ms_model_deleted.json` (Exclusive) / `.ms_model_deleted.<id>.json`
  (Shared): any identity, written before the marker is removed. While it exists the spec reads
  `Missing` and cannot be adopted, whatever files are still there; a download removes it right
  after recording itself as in progress. A complete Exclusive delete removes it with the
  directory; a Shared one keeps it until the next download of that spec.

Notes:
- Nothing here runs on the GUI thread: every function touches the filesystem, the
  download also the network. Callers own the worker.
- No implicit download anywhere: `installed_dir` only reports.
- Hugging Face URLs come from `hf_url::hf_resolve_url` (`HF_ENDPOINT` honoured, no home
  directory needed); the HF token is sent as a bearer header to the first hop of a Hugging
  Face request and to same-origin redirect hops only (`ms_download`'s rule), never logged. `Url`- and `GoogleDrive`-source requests carry no token at all.
- A `GoogleDrive` source answers with an HTML page and HTTP 200 when its quota is spent or the
  file is gone; `download_with` wraps the fetcher in `ms_download::RejectHtml` for such a spec, so
  that page is a permanent failure and is never staged. `confirm=t` in `google_drive_url` skips
  the virus-scan interstitial of a large file, so no cookie or form step exists.
- Gated-access preflight: only for a `gated` Hugging Face spec, only when some file is neither
  at its exact size nor reusable (a complete install, a bundle of catalog twins, adoption and
  re-verify stay offline), under
  the spec's busy guard and BEFORE the staging directory is touched, with the download's
  cancel flag; a definite refusal (`HfAccess::refuses_download`) ends the download with
  `AccessDenied`. `Unreachable` proceeds: the transfer has the full retry policy and maps a
  real 401 / 403 itself.
- A Shared directory never deletes stale files: a file there may belong to another spec.
- Retry: a TRANSIENT failure (connect / DNS / reset / read timeout, a body that ends before
  the pinned size, HTTP 408 / 429 / 5xx) is retried with exponential backoff, resuming the
  `.part` with `Range`; the counter resets whenever an attempt staged new bytes. Permanent
  failures (other HTTP statuses, an unexpected `Content-Range`, local I/O, size overflow,
  hash mismatch) end the download at once. The backoff wait polls the cancel flag.
- Durability: a `.part` is fsynced only when its stream completes. An APPLICATION crash
  loses nothing (the bytes are in the OS page cache); after an OS crash or power loss the
  unsynced tail of a `.part` may hold garbage on some filesystems. That is not detected
  while resuming (no durable checkpoint is kept); the final sha256 check catches it, deletes
  the `.part` and the next download fetches that file again. Accepted cost: one file.
- The network half is native-only; on wasm `download_external_model` returns
  `ExternalModelError::Unsupported` and the stat probes keep working on whatever `std::fs`
  offers there.
*/

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use serde::{Deserialize, Serialize};

use super::hf_access::HfAccess;
use super::registry::MainRepoEntry;
#[cfg(not(target_arch = "wasm32"))]
use super::hf_access::{access_from_status, hf_repo_access};
#[cfg(not(target_arch = "wasm32"))]
use super::hf_url::{hf_resolve_url, url_source_file_url};
#[cfg(not(target_arch = "wasm32"))]
use super::seed::{SeedFs, SeedOutcome, nothing_to_fetch, seed_missing_file};
#[cfg(not(target_arch = "wasm32"))]
use ms_download::busy::BusyGuard;
#[cfg(not(target_arch = "wasm32"))]
use ms_download::resumable::{CHUNK, RangeFetcher, ResumableFetch, RetryPolicy, StreamEvent, UreqFetcher, chunk_len};
#[cfg(not(target_arch = "wasm32"))]
use ms_download::unpack::zip_member_atomic;
#[cfg(not(target_arch = "wasm32"))]
use ms_download::{DownloadError, Expected, FileEvent, FileRequest, RejectHtml, fetch_verified};
// Test-only names of the shared HTTP seam, so `external/tests.rs` reaches them via `super::*`.
#[cfg(all(test, not(target_arch = "wasm32")))]
use ms_download::resumable::{FetchError, FetchResponse, FetchStatus, classify_status};

/// Log prefix of every line this module writes.
#[cfg(not(target_arch = "wasm32"))]
const LOG_TAG: &str = "[external-models]";

/// File name of the completion marker inside an `Exclusive` model directory.
pub const COMPLETE_MARKER: &str = ".ms_model_complete.json";
/// Name prefix every completion marker shares (`Shared` ones are `<prefix>.<id>.json`);
/// reserved, never a catalog path.
const COMPLETE_MARKER_PREFIX: &str = ".ms_model_complete";
/// Name prefix of the deletion tombstones (`<prefix>.json` in an Exclusive directory,
/// `<prefix>.<id>.json` in a Shared one); reserved, never a catalog path.
const TOMBSTONE_PREFIX: &str = ".ms_model_deleted";
/// Staging directory name inside a model directory (reserved, never a catalog path).
pub(super) const STAGING_DIR: &str = ".download";
/// Identity of the spec the staged `.part` files belong to.
const IN_PROGRESS_MARKER: &str = "in_progress.json";
/// Retired completion marker of the previous install (stale-file list).
#[cfg(not(target_arch = "wasm32"))]
const PREVIOUS_MARKER: &str = "previous_marker.json";
/// Paths of every discarded foreign in-progress identity (stale-file list): an interrupted
/// download of another pin may already have published some of its files.
#[cfg(not(target_arch = "wasm32"))]
const ABANDONED_FILES: &str = "abandoned_files.json";

/// Where an external model's files are downloaded from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalSource {
    /// A Hugging Face model repository at a pinned commit; a file is fetched from its resolve
    /// URL (with the user's token, if any).
    HuggingFace {
        /// Repository id, `owner/name`.
        repo_id: &'static str,
        /// Pinned commit: 40 lowercase hex characters, never a branch name.
        revision: &'static str,
        /// The repository is gated (licence terms to accept, token required): a download runs
        /// the `hf_access` preflight first and the UI shows the token row and access lines.
        /// Catalog data only; never part of the completion marker.
        gated: bool,
    },
    /// A plain HTTPS location (a GitHub release, a model host); a file is fetched from
    /// `<base_url>/<remote path>` without any token. The pins are what make it immutable.
    Url {
        /// `https://host[/path]`, without a trailing slash, query or fragment.
        base_url: &'static str,
    },
    /// One file on Google Drive; such a spec lists exactly one direct file, because the id names
    /// the file, not a folder. Fetched from [`google_drive_url`] without any token.
    GoogleDrive {
        /// Drive file id: letters, digits, `-`, `_`.
        file_id: &'static str,
    },
}

/// The download URL of a Google Drive file. `confirm=t` answers the virus-scan interstitial
/// up front. The one spelling of the rule; a marker records this string, so changing it turns
/// every installed Drive spec into another identity.
pub(crate) fn google_drive_url(file_id: &str) -> String {
    format!("https://drive.usercontent.google.com/download?id={file_id}&export=download&confirm=t")
}

/// Who else may publish files into a spec's directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirLayout {
    /// The spec owns its directory: one completion marker `.ms_model_complete.json`, staging
    /// in `.download/`, and files of an older pin are deleted once the new one is installed.
    Exclusive,
    /// Several specs publish into the same directory (a file may be shared, e.g. one
    /// detector next to many recognizers): per-spec marker `.ms_model_complete.<id>.json`,
    /// per-spec staging `.download/<id>/`, and no stale-file deletion.
    Shared,
}

/// How a pinned file reaches its catalog path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOrigin {
    /// Fetched as is from its own remote path (= its catalog path).
    Direct,
    /// Extracted from a pinned zip archive that is fetched from `archive` (a remote path
    /// relative to the source), verified, and deleted once the member is published.
    ZipMember {
        /// Remote path of the archive, `/`-separated (e.g. `v1.3/english_g2.zip`).
        archive: &'static str,
        /// Exact archive size in bytes.
        archive_size: u64,
        /// Lowercase hex sha256 of the archive.
        archive_sha256: &'static str,
        /// Exact name of the member inside the archive.
        member: &'static str,
    },
}

/// One pinned file of an external model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExternalFile {
    /// Path inside the local model directory (and, for a `Direct` file, inside the source);
    /// `/`-separated, relative, without `.` / `..` components.
    pub path: &'static str,
    /// Exact size in bytes of the published file.
    pub size: u64,
    /// Lowercase hex sha256 of the whole published file (64 characters).
    pub sha256: &'static str,
    /// Direct download or zip member.
    pub origin: FileOrigin,
}

impl ExternalFile {
    /// A file fetched directly from `path` in the source.
    #[must_use]
    pub const fn direct(path: &'static str, size: u64, sha256: &'static str) -> Self {
        Self { path, size, sha256, origin: FileOrigin::Direct }
    }

    /// The remote path that is fetched for this file: its own path, or its archive's.
    #[must_use]
    pub fn remote_path(&self) -> &'static str {
        match self.origin {
            FileOrigin::Direct => self.path,
            FileOrigin::ZipMember { archive, .. } => archive,
        }
    }

    /// Bytes transferred over the network for this file: its size, or its archive's.
    #[must_use]
    pub fn download_size(&self) -> u64 {
        match self.origin {
            FileOrigin::Direct => self.size,
            FileOrigin::ZipMember { archive_size, .. } => archive_size,
        }
    }
}

/// One pinned external model and the files the application needs from it.
#[derive(Debug, PartialEq, Eq)]
pub struct ExternalModelSpec {
    /// Stable id (marker identity, busy guard, UI state key; the marker name of a `Shared`
    /// directory, so `[a-z0-9_]` only there).
    pub id: &'static str,
    /// Where the files come from.
    pub source: ExternalSource,
    /// Target directory relative to the `side_models` root, `/`-separated.
    pub dir: &'static str,
    /// Whether other specs publish into `dir` too.
    pub layout: DirLayout,
    /// The file allowlist; nothing outside it is downloaded.
    pub files: &'static [ExternalFile],
}

impl ExternalModelSpec {
    /// Bytes a full download transfers: the sum of every file's [`ExternalFile::download_size`]
    /// (saturating; real specs are far below `u64::MAX`). Progress and `Partial` counts use
    /// the same unit.
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        self.files.iter().fold(0_u64, |total, file| total.saturating_add(file.download_size()))
    }

    /// Whether `other`, another spec of the same `Shared` directory, lists the file `path` too:
    /// a present copy of such a file says nothing about which of the two was downloaded, and it
    /// is one file on disk however many specs list it.
    #[must_use]
    pub fn shares_file_with(&self, other: &Self, path: &str) -> bool {
        self.id != other.id && self.layout == DirLayout::Shared && other.layout == DirLayout::Shared && self.dir == other.dir && other.files.iter().any(|file| file.path == path)
    }

    /// Absolute model directory under `side_models_root` (pass `ms_config::side_models_dir()`).
    #[must_use]
    pub fn local_dir(&self, side_models_root: &Path) -> PathBuf {
        join_relative(side_models_root, self.dir)
    }

    /// The repository of a `gated` Hugging Face source (`owner/name`); `None` for an ungated
    /// Hugging Face source and for a `Url` source. The one owner of this question: download
    /// gates, access lines and token rows all ask it.
    #[must_use]
    pub fn gated_repo(&self) -> Option<&'static str> {
        match self.source {
            ExternalSource::HuggingFace { repo_id, gated: true, .. } => Some(repo_id),
            ExternalSource::HuggingFace { gated: false, .. } | ExternalSource::Url { .. } | ExternalSource::GoogleDrive { .. } => None,
        }
    }

    /// The completion marker of this spec (see [`DirLayout`]).
    pub(super) fn marker_path(&self, side_models_root: &Path) -> PathBuf {
        let dir = self.local_dir(side_models_root);
        match self.layout {
            DirLayout::Exclusive => dir.join(COMPLETE_MARKER),
            DirLayout::Shared => dir.join(format!("{COMPLETE_MARKER_PREFIX}.{}.json", self.id)),
        }
    }

    /// The deletion tombstone of this spec (see the file header).
    fn tombstone_path(&self, side_models_root: &Path) -> PathBuf {
        let dir = self.local_dir(side_models_root);
        match self.layout {
            DirLayout::Exclusive => dir.join(format!("{TOMBSTONE_PREFIX}.json")),
            DirLayout::Shared => dir.join(format!("{TOMBSTONE_PREFIX}.{}.json", self.id)),
        }
    }

    /// Whether this spec's tombstone exists. Unlike the markers it means "gone", so a location
    /// that cannot be checked counts as tombstoned: nothing then reads as installed or adoptable.
    fn is_tombstoned(&self, side_models_root: &Path) -> bool {
        !matches!(self.tombstone_path(side_models_root).try_exists(), Ok(false))
    }

    /// The staging directory of this spec (see [`DirLayout`]).
    pub(super) fn staging_dir(&self, side_models_root: &Path) -> PathBuf {
        let staging = self.local_dir(side_models_root).join(STAGING_DIR);
        match self.layout {
            DirLayout::Exclusive => staging,
            DirLayout::Shared => staging.join(self.id),
        }
    }
}

/// Stat-only install state of one spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalModelStatus {
    /// The completion marker matches this spec and every file has its exact size.
    Installed,
    /// Part of this spec is on disk, a download fetches only the rest. Either a download of
    /// THIS spec was started and not finished — `bytes_present` counts, in
    /// [`ExternalModelSpec::total_bytes`] units, published files of exact size plus staged
    /// prefixes and verified archives (capped per file) — or the spec has no completion
    /// marker at all and some, not all, of its files are at their exact pinned size —
    /// `bytes_present` counts those files (stat-only: their hashes are checked by the download).
    Partial { bytes_present: u64 },
    /// Nothing usable for this spec (including an install of a different pin), every file
    /// present at its exact size without any marker (an adoption candidate,
    /// [`unmarked_files_present`]), or a deletion tombstone, whatever is still on disk.
    Missing,
}

/// What the downloader is doing with the current file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalDownloadPhase {
    /// Streaming bytes from the network.
    Downloading,
    /// Hashing bytes already on disk (an existing file or a resumed `.part` prefix) or
    /// extracting a zip member.
    Verifying,
    /// Hashing a file that was found on disk without this spec's completion marker, to adopt
    /// it ([`adopt_external_model`]); nothing is downloaded or deleted in this phase.
    Adopting,
    /// A transient network failure interrupted the current file; the downloader waits
    /// before retry `attempt` of `max_attempts` (both 1-based counts of retries without
    /// progress). `delay_secs` is the remaining wait, rounded up; re-reported whenever it
    /// changes, and `0` right before the request is sent again. `file_done` is the staged
    /// length the retry resumes from.
    Retrying { attempt: u32, max_attempts: u32, delay_secs: u64 },
}

/// One progress report; emitted after every read of at most 128 KiB (in practice per socket
/// read, a few KiB, or per 128 KiB block when hashing a file on disk), and once per second
/// of a retry wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExternalDownloadProgress {
    /// Zero-based index of the current file in `spec.files`.
    pub file_index: usize,
    /// `spec.files.len()`.
    pub file_count: usize,
    /// Catalog path of the current file.
    pub file_path: &'static str,
    /// Current activity.
    pub phase: ExternalDownloadPhase,
    /// Bytes of the current file handled in this phase so far (hashing an existing zip
    /// member is scaled onto its archive size).
    pub file_done: u64,
    /// [`ExternalFile::download_size`] of the current file.
    pub file_total: u64,
    /// Bytes of all earlier files plus `file_done`.
    pub total_done: u64,
    /// `spec.total_bytes()`.
    pub total_bytes: u64,
}

/// Typed failure of the external-model probes and downloader.
///
/// `Display` is stable English diagnostic text for logs; user-facing text is chosen by the
/// UI layer from the variant.
#[derive(Debug, thiserror::Error)]
pub enum ExternalModelError {
    /// The model is not (completely) installed; nothing was downloaded.
    #[error("external model is not downloaded: {}", dir.display())]
    NotDownloaded { dir: PathBuf },
    /// Another download of the same spec is running in this process.
    #[error("a download of external model '{id}' is already running")]
    Busy { id: &'static str },
    /// The caller's cancel flag was set; staged `.part` files are kept for resume.
    #[error("external model download was cancelled")]
    Cancelled,
    /// A filesystem operation failed on `path`.
    #[error("file operation failed on {}: {source}", path.display())]
    Io { path: PathBuf, source: std::io::Error },
    /// The HTTP request or the response stream failed permanently, or transient failures
    /// exhausted the retries; the `.part` is kept for a later resume. `file` is the catalog
    /// path, or the spec id when the failure precedes any file (client construction).
    #[error("download of '{file}' failed: {detail}")]
    Http { file: &'static str, detail: String },
    /// The server sent more bytes than the pinned size (`actual` is the length the staged
    /// file would have reached), or a zip member does not have its pinned size; the staged
    /// bytes were deleted. A body that ends EARLY is not this error: it is a transient
    /// failure, retried and resumed.
    #[error("size mismatch for '{file}': expected {expected} bytes, got {actual}")]
    SizeMismatch { file: &'static str, expected: u64, actual: u64 },
    /// The downloaded file (or its archive, `expected` then being the archive pin) did not
    /// have the pinned sha256; its staged bytes were deleted.
    #[error("sha256 mismatch for '{file}': expected {expected}, got {actual}")]
    HashMismatch { file: &'static str, expected: &'static str, actual: String },
    /// The spec (or a marker read from disk) violates the catalog rules, or a verified
    /// archive does not hold the pinned member.
    #[error("invalid external model spec: {0}")]
    InvalidSpec(String),
    /// Downloading is not available on this build target (web).
    #[error("external model download is not supported on this platform")]
    Unsupported,
    /// The gated Hugging Face repository `repo_id` refused this installation (`access` is a
    /// definite refusal, [`HfAccess::refuses_download`]): from the preflight (nothing staged or
    /// touched) or from a 401 / 403 during a transfer (staged `.part` files kept for resume).
    #[error("access to Hugging Face repository '{repo_id}' was refused: {access}")]
    AccessDenied { repo_id: &'static str, access: HfAccess },
}

/// Returns the stat-only install state of `spec` under `side_models_root`.
///
/// Never hashes and never touches the network, so it is cheap enough for a worker to run on
/// every engine/variant change; still filesystem I/O, so never on the GUI thread.
#[must_use]
pub fn external_model_status(side_models_root: &Path, spec: &ExternalModelSpec) -> ExternalModelStatus {
    if spec.is_tombstoned(side_models_root) {
        return ExternalModelStatus::Missing;
    }
    let dir = spec.local_dir(side_models_root);
    let identity = Marker::for_spec(spec);
    let marker_matches = read_json::<Marker>(&spec.marker_path(side_models_root)).as_ref() == Some(&identity);
    let staging = spec.staging_dir(side_models_root);
    let mut all_exact = true;
    let mut any_exact = false;
    // Published files of exact size only; `bytes_present` adds the staged bytes on top.
    let mut published_bytes = 0_u64;
    let mut bytes_present = 0_u64;
    for file in spec.files {
        if file_len(&join_relative(&dir, file.path)) == Some(file.size) {
            any_exact = true;
            published_bytes = published_bytes.saturating_add(file.download_size());
            bytes_present = bytes_present.saturating_add(file.download_size());
            continue;
        }
        all_exact = false;
        let archive_ready = matches!(file.origin, FileOrigin::ZipMember { archive, archive_size, .. }
            if file_len(&join_relative(&staging, archive)) == Some(archive_size));
        let staged = if archive_ready {
            file.download_size()
        } else {
            file_len(&part_path(&staging, file)).map_or(0, |len| len.min(file.download_size()))
        };
        bytes_present = bytes_present.saturating_add(staged);
    }
    if marker_matches && all_exact {
        return ExternalModelStatus::Installed;
    }
    // Files left by a different pin are not progress towards this one: only a staging
    // directory that belongs to this exact spec makes the state Partial.
    let in_progress_matches = read_json::<Marker>(&staging.join(IN_PROGRESS_MARKER)).as_ref() == Some(&identity);
    if in_progress_matches && bytes_present > 0 {
        return ExternalModelStatus::Partial { bytes_present };
    }
    // No marker at all (proven absent) and SOME files already at their pinned size, e.g. the
    // user's own copies or an older downloader's leftovers: a download keeps every file that
    // hashes to its pin and fetches only the rest, so the panel must price only the rest.
    // Staged bytes of a foreign identity are never counted (a download discards them). All
    // files present stays `Missing`: that is the adoption candidate (`unmarked_files_present`),
    // hashed and marked without any download.
    let marker_absent = matches!(spec.marker_path(side_models_root).try_exists(), Ok(false));
    if marker_absent && any_exact && !all_exact {
        ExternalModelStatus::Partial { bytes_present: published_bytes }
    } else {
        ExternalModelStatus::Missing
    }
}

/// Bytes `spec` occupies on disk under `side_models_root`: every published file at its exact
/// size counts [`ExternalFile::size`], plus what its staging holds (`.part` files and verified
/// archives). NOT [`ExternalModelSpec::total_bytes`], which is network bytes: a zip member
/// counts its archive there. A file several specs of a `Shared` directory list is counted for
/// each of them; a caller summing specs removes the overlap.
///
/// Stat-only, like [`external_model_status`]; worker threads only, never the GUI thread.
#[must_use]
pub fn external_model_on_disk_bytes(side_models_root: &Path, spec: &ExternalModelSpec) -> u64 {
    external_model_disk_facts(side_models_root, spec).total_bytes()
}

/// What one spec has on disk, for a caller that must tell a spec's own bytes from a sibling's in
/// a `Shared` directory (see [`ExternalModelSpec::shares_file_with`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExternalDiskFacts {
    /// Catalog path and size of every published file at its exact size.
    pub published: Vec<(&'static str, u64)>,
    /// Bytes in this spec's staging: `.part` files and verified archives.
    pub staged_bytes: u64,
    /// A download of this exact identity started and has not finished.
    pub download_started: bool,
}

impl ExternalDiskFacts {
    /// Bytes of the published files plus the staged ones (saturating).
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        self.published.iter().fold(self.staged_bytes, |total, (_path, size)| total.saturating_add(*size))
    }
}

/// The [`ExternalDiskFacts`] of `spec` under `side_models_root`.
///
/// Stat-only, like [`external_model_status`]; worker threads only, never the GUI thread.
#[must_use]
pub fn external_model_disk_facts(side_models_root: &Path, spec: &ExternalModelSpec) -> ExternalDiskFacts {
    let dir = spec.local_dir(side_models_root);
    let staging = spec.staging_dir(side_models_root);
    let published = spec.files.iter().filter(|file| file_len(&join_relative(&dir, file.path)) == Some(file.size)).map(|file| (file.path, file.size)).collect();
    // One staged object per remote path: two members of one archive share it.
    let remotes = spec.files.iter().map(ExternalFile::remote_path).collect::<std::collections::BTreeSet<_>>();
    let staged_bytes = remotes.into_iter().fold(0_u64, |total, remote| {
        let part = file_len(&join_relative(&staging, &format!("{remote}.part"))).unwrap_or(0);
        let verified_archive = file_len(&join_relative(&staging, remote)).unwrap_or(0);
        total.saturating_add(part).saturating_add(verified_archive)
    });
    let download_started = read_json::<Marker>(&staging.join(IN_PROGRESS_MARKER)).as_ref() == Some(&Marker::for_spec(spec));
    ExternalDiskFacts { published, staged_bytes, download_started }
}

/// Returns the model directory iff `spec` is [`ExternalModelStatus::Installed`]. Never
/// downloads.
///
/// # Errors
/// `ExternalModelError::NotDownloaded { dir }` for any other state.
pub fn installed_dir(side_models_root: &Path, spec: &ExternalModelSpec) -> Result<PathBuf, ExternalModelError> {
    let dir = spec.local_dir(side_models_root);
    match external_model_status(side_models_root, spec) {
        ExternalModelStatus::Installed => Ok(dir),
        ExternalModelStatus::Partial { .. } | ExternalModelStatus::Missing => Err(ExternalModelError::NotDownloaded { dir }),
    }
}

/// Whether `spec` looks ADOPTABLE: every one of its files is on disk at its exact pinned size
/// and its completion marker file does NOT EXIST (proven absent). Typical cause: the files were
/// written by an older downloader that kept no marker at all.
///
/// A marker of ANOTHER identity (an older pin of the same id) is never adoptable: it means an
/// older version is installed, and the upgrade is the regular [`download_external_model`] path,
/// which retires that marker and (Exclusive layout) removes the files only the old pin listed.
/// An unreadable marker location (`try_exists` error) is not adoptable either, and neither is a
/// spec with a deletion tombstone: the user deleted it, of whatever pin.
///
/// Stat-only (no hashing, no network), like [`external_model_status`]; still filesystem I/O,
/// so never on the GUI thread. `true` says nothing about the contents: only
/// [`adopt_external_model`] hashes them.
#[must_use]
pub fn unmarked_files_present(side_models_root: &Path, spec: &ExternalModelSpec) -> bool {
    if spec.is_tombstoned(side_models_root) || !matches!(spec.marker_path(side_models_root).try_exists(), Ok(false)) {
        return false;
    }
    let dir = spec.local_dir(side_models_root);
    spec.files.iter().all(|file| file_len(&join_relative(&dir, file.path)) == Some(file.size))
}

/// Adopts a model whose files are already present without ANY completion marker:
/// hashes every file against its pin and, when ALL match, writes the completion marker
/// (`ms_atomic_file`, like a finished download), so the model reads `Installed` without a
/// single byte being downloaded. Returns the model directory.
///
/// Blocking, worker threads only: reads every byte of the model. Holds the spec's busy guard
/// (the same one a download or verify takes), never touches the network, and never deletes or
/// rewrites anything: a mismatch leaves every file (and any staging directory) as it is, and
/// a later [`download_external_model`] then keeps the matching files and fetches only the
/// others. A spec that already reads `Installed` returns at once without hashing.
/// `progress` reports [`ExternalDownloadPhase::Adopting`] per read (in `download_size`
/// units); `cancel` is polled before every read.
///
/// # Errors
/// `InvalidSpec`; `Busy` (a download, verify or adoption of this spec is running);
/// `NotDownloaded` (a file is absent, a marker of another identity exists: an older version is
/// installed and only a download upgrades it, see [`unmarked_files_present`], or a deletion
/// tombstone exists: only a download brings a deleted model back);
/// `SizeMismatch` (a file has another size; `actual` is its length); `HashMismatch` (a file's
/// sha256 differs; `actual` is the computed one); `Cancelled`; `Io` (the marker location
/// cannot be checked, a read or the marker write failed); on wasm always `Unsupported`.
#[cfg(not(target_arch = "wasm32"))]
pub fn adopt_external_model(
    side_models_root: &Path,
    spec: &'static ExternalModelSpec,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&ExternalDownloadProgress),
) -> Result<PathBuf, ExternalModelError> {
    validate_spec(spec)?;
    // One guard for every job that reads or replaces this spec's files.
    let _active = BusyGuard::try_acquire(spec.id).map_err(|_busy| ExternalModelError::Busy { id: spec.id })?; // RAII: held until return
    let result = run_adoption(side_models_root, spec, cancel, progress);
    match &result {
        Ok(dir) => ms_log::runtime_log::log_info(format!(
            "{LOG_TAG} adoption complete: id={} source={} files={} dir={}",
            spec.id,
            source_label(spec),
            spec.files.len(),
            dir.display()
        )),
        Err(ExternalModelError::Cancelled) => {
            ms_log::runtime_log::log_info(format!("{LOG_TAG} adoption cancelled: id={} (nothing changed on disk)", spec.id));
        }
        Err(error) => ms_log::runtime_log::log_warn(format!(
            "{LOG_TAG} adoption refused: id={} source={} error={error} (nothing deleted; a download repairs only the differing files)",
            spec.id,
            source_label(spec)
        )),
    }
    result
}

/// Web build: there is no blocking file hashing here, so adoption is rejected explicitly.
///
/// # Errors
/// Always `ExternalModelError::Unsupported`.
#[cfg(target_arch = "wasm32")]
pub fn adopt_external_model(
    _side_models_root: &Path,
    _spec: &'static ExternalModelSpec,
    _cancel: &AtomicBool,
    _progress: &mut dyn FnMut(&ExternalDownloadProgress),
) -> Result<PathBuf, ExternalModelError> {
    Err(ExternalModelError::Unsupported)
}

/// Body of [`adopt_external_model`] under the busy guard; logging stays with the caller.
///
/// A zip-member file is hashed without its member busy id: adoption deletes nothing, and a
/// concurrent download of another spec publishes the shared member by atomic rename of a file
/// verified against the same pin, so the bytes read here are always one complete file.
#[cfg(not(target_arch = "wasm32"))]
fn run_adoption(
    side_models_root: &Path,
    spec: &'static ExternalModelSpec,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&ExternalDownloadProgress),
) -> Result<PathBuf, ExternalModelError> {
    let dir = spec.local_dir(side_models_root);
    if spec.is_tombstoned(side_models_root) {
        return Err(ExternalModelError::NotDownloaded { dir });
    }
    if external_model_status(side_models_root, spec) == ExternalModelStatus::Installed {
        return Ok(dir);
    }
    // Only a model with NO marker is adopted: a foreign marker is an older install, whose
    // upgrade (marker retirement, stale-file cleanup) belongs to the download path.
    let marker = spec.marker_path(side_models_root);
    match marker.try_exists() {
        Ok(false) => {}
        Ok(true) => return Err(ExternalModelError::NotDownloaded { dir }),
        Err(source) => return Err(ExternalModelError::Io { path: marker, source }),
    }
    ms_log::runtime_log::log_info(format!(
        "{LOG_TAG} adoption start: id={} source={} files={} bytes={} dir={}",
        spec.id,
        source_label(spec),
        spec.files.len(),
        spec.files.iter().fold(0_u64, |total, file| total.saturating_add(file.size)),
        dir.display()
    ));
    // Sizes first (stat-only), so a missing or truncated file is reported before hours of
    // hashing the others.
    for file in spec.files {
        let path = join_relative(&dir, file.path);
        match file_len(&path) {
            None => return Err(ExternalModelError::NotDownloaded { dir }),
            Some(len) if len != file.size => return Err(ExternalModelError::SizeMismatch { file: file.path, expected: file.size, actual: len }),
            Some(_) => {}
        }
    }
    let mut done_before = 0_u64;
    for (index, file) in spec.files.iter().enumerate() {
        let path = join_relative(&dir, file.path);
        let mut emit = |file_done: u64| {
            let file_done = file_done.min(file.download_size());
            progress(&ExternalDownloadProgress {
                file_index: index,
                file_count: spec.files.len(),
                file_path: file.path,
                phase: ExternalDownloadPhase::Adopting,
                file_done,
                file_total: file.download_size(),
                total_done: done_before.saturating_add(file_done),
                total_bytes: spec.total_bytes(),
            });
        };
        let actual = sha256_of_file(&path, cancel, &mut |hashed| emit(scale(hashed, file.size, file.download_size())))?;
        if actual != file.sha256 {
            return Err(ExternalModelError::HashMismatch { file: file.path, expected: file.sha256, actual });
        }
        done_before = done_before.saturating_add(file.download_size());
    }
    write_json_atomically(&spec.marker_path(side_models_root), &Marker::for_spec(spec))?;
    super::store_revision::bump();
    Ok(dir)
}

/// Downloads (or resumes, or re-verifies) `spec` into `<side_models_root>/<spec.dir>` and
/// returns that directory once the completion marker is written.
///
/// Blocking: worker threads only. `cancel` is polled (also every 100 ms of a retry wait) and
/// `progress` is called after every read of at most 128 KiB (in practice per socket read).
/// Transient network failures are retried per [`RetryPolicy::standard`]. A Hugging Face
/// source uses the cached token (`hf_token::hf_token()`) when non-empty; a `Url` source never
/// sends one. A `gated` spec with a file not at its exact size is first access-checked with
/// [`hf_repo_access`] (see the file header; an unanswered check does not block).
///
/// # Errors
/// `InvalidSpec`, `Busy` (same spec already downloading in this process), `Cancelled`,
/// `Io`, `Http` (permanent, or retries exhausted), `SizeMismatch`, `HashMismatch`,
/// `AccessDenied` (gated preflight refused, or a 401 / 403 of a gated spec's transfer); on
/// wasm always `Unsupported`.
#[cfg(not(target_arch = "wasm32"))]
pub fn download_external_model(
    side_models_root: &Path,
    spec: &'static ExternalModelSpec,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&ExternalDownloadProgress),
) -> Result<PathBuf, ExternalModelError> {
    validate_spec(spec)?;
    let remote_url = |file: &ExternalFile| match spec.source {
        ExternalSource::HuggingFace { repo_id, revision, .. } => hf_resolve_url(repo_id, revision, file.remote_path()),
        ExternalSource::Url { base_url } => url_source_file_url(base_url, file.remote_path()),
        ExternalSource::GoogleDrive { file_id } => google_drive_url(file_id),
    };
    let token = match spec.source {
        ExternalSource::HuggingFace { .. } => Some(crate::hf_token::hf_token()).filter(|token| !token.is_empty()),
        ExternalSource::Url { .. } | ExternalSource::GoogleDrive { .. } => None,
    };
    let catalog = super::external_catalog::all_specs();
    let remote = RemoteSource { url: &remote_url, token_sent: token.is_some(), probe: &hf_repo_access, reuse: &catalog, seed_fs: &SeedFs::REAL };
    let fetcher = UreqFetcher::new(token);
    download_with(&fetcher, &remote, side_models_root, spec, cancel, &RetryPolicy::standard(), progress)
}

/// Where a download's files come from, whether it authenticates against a Hugging Face
/// source, and how it checks access to a gated one; injected so tests run without network.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct RemoteSource<'a> {
    /// Maps a catalog file to the URL of its [`ExternalFile::remote_path`].
    pub url: &'a dyn Fn(&ExternalFile) -> String,
    /// Whether the fetcher sends a Hugging Face token: a 401 then means `TokenRejected`, not
    /// `NoToken`.
    pub token_sent: bool,
    /// Asks the Hub about one repository with the download's cancel flag (production:
    /// [`hf_repo_access`]); called at most once per download, only for a `gated` spec that is
    /// not completely present or reusable.
    pub probe: &'a dyn Fn(&str, &AtomicBool) -> HfAccess,
    /// Where a missing `Direct` file may be seeded from (production: the whole catalog; empty:
    /// no seeding), see `seed.rs`.
    pub reuse: &'a [&'static ExternalModelSpec],
    /// The filesystem steps of a seed ([`SeedFs::REAL`] in production).
    pub seed_fs: &'a SeedFs<'a>,
}

/// Web build: there is no blocking HTTP stack, so downloading is rejected explicitly.
///
/// # Errors
/// Always `ExternalModelError::Unsupported`.
#[cfg(target_arch = "wasm32")]
pub fn download_external_model(
    _side_models_root: &Path,
    _spec: &'static ExternalModelSpec,
    _cancel: &AtomicBool,
    _progress: &mut dyn FnMut(&ExternalDownloadProgress),
) -> Result<PathBuf, ExternalModelError> {
    Err(ExternalModelError::Unsupported)
}

/// Checks the catalog rules: non-empty id (`[a-z0-9_]` for a `Shared` directory) and files;
/// a Hugging Face source with an `owner/name` repo id and a 40-hex lowercase revision, or an
/// `https://` base URL without trailing slash, query, fragment, whitespace or `.`/`..`
/// segments; 64-hex lowercase sha256 pins; relative `/`-separated paths without
/// `.`/`..`/`\`/`:` components; unique file paths; no file inside the reserved staging
/// directory or named like a marker or tombstone; for a zip member a safe archive path, a non-zero archive
/// size, a 64-hex archive pin and a non-empty member name.
///
/// # Errors
/// `ExternalModelError::InvalidSpec` naming the first violation.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn validate_spec(spec: &ExternalModelSpec) -> Result<(), ExternalModelError> {
    let invalid = |what: String| Err(ExternalModelError::InvalidSpec(format!("{}: {what}", spec.id)));
    if spec.id.trim().is_empty() {
        return invalid("empty id".to_owned());
    }
    if spec.layout == DirLayout::Shared && !spec.id.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_') {
        return invalid("a shared-directory id names its marker file: [a-z0-9_] only".to_owned());
    }
    match spec.source {
        ExternalSource::HuggingFace { repo_id, revision, .. } => {
            let repo_parts: Vec<&str> = repo_id.split('/').collect();
            if repo_parts.len() != 2 || repo_parts.iter().any(|part| !is_safe_component(part)) {
                return invalid(format!("repository id '{repo_id}' is not owner/name"));
            }
            if !is_lower_hex(revision, 40) {
                return invalid(format!("revision '{revision}' is not a 40-character commit hash"));
            }
        }
        ExternalSource::Url { base_url } => {
            if !is_valid_base_url(base_url) {
                return invalid(format!("base URL '{base_url}' is not a plain https://host[/path] without trailing slash"));
            }
        }
        ExternalSource::GoogleDrive { file_id } => {
            if file_id.is_empty() || !file_id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_') {
                return invalid(format!("Drive file id '{file_id}' is not [A-Za-z0-9_-]+"));
            }
            if !matches!(spec.files, [ExternalFile { origin: FileOrigin::Direct, .. }]) {
                return invalid("a Drive id names one file: the spec must list exactly one direct file".to_owned());
            }
        }
    }
    if !is_safe_relative_path(spec.dir) {
        return invalid(format!("directory '{}' is not a safe relative path", spec.dir));
    }
    if spec.files.is_empty() {
        return invalid("empty file list".to_owned());
    }
    for (index, file) in spec.files.iter().enumerate() {
        if !is_safe_relative_path(file.path) {
            return invalid(format!("file path '{}' is not a safe relative path", file.path));
        }
        let first = file.path.split('/').next().unwrap_or_default();
        if first == STAGING_DIR || file.path.starts_with(COMPLETE_MARKER_PREFIX) || file.path.starts_with(TOMBSTONE_PREFIX) {
            return invalid(format!("file path '{}' collides with a reserved name", file.path));
        }
        if !is_lower_hex(file.sha256, 64) {
            return invalid(format!("sha256 of '{}' is not 64 lowercase hex characters", file.path));
        }
        if spec.files[..index].iter().any(|earlier| earlier.path == file.path) {
            return invalid(format!("file path '{}' is listed twice", file.path));
        }
        if let FileOrigin::ZipMember { archive, archive_size, archive_sha256, member } = file.origin {
            if !is_safe_relative_path(archive) || archive.split('/').next() == Some(STAGING_DIR) {
                return invalid(format!("archive path '{archive}' of '{}' is not a safe relative path", file.path));
            }
            if archive_size == 0 || !is_lower_hex(archive_sha256, 64) {
                return invalid(format!("archive '{archive}' of '{}' needs a size and a 64-hex sha256", file.path));
            }
            if member.is_empty() || member.contains('\0') {
                return invalid(format!("archive member of '{}' is empty", file.path));
            }
        }
    }
    Ok(())
}

/// Whether `base_url` is `https://` + a host (optionally with port) + an optional path of
/// safe segments, with no trailing slash, query, fragment, credentials or whitespace.
#[cfg(not(target_arch = "wasm32"))]
fn is_valid_base_url(base_url: &str) -> bool {
    let Some(rest) = base_url.strip_prefix("https://") else { return false };
    if rest.is_empty() || rest.ends_with('/') || rest.contains(['?', '#', '@', '\\', ' ', '\t', '\n', '\r', '\0']) {
        return false;
    }
    let mut segments = rest.split('/');
    let host = segments.next().unwrap_or_default();
    !host.is_empty() && segments.all(is_safe_component)
}

/// Testable download core; see [`download_external_model`] for the contract. `remote` gives
/// the file URLs, the token presence and the gated-access probe; `retry` schedules
/// transient-failure retries.
///
/// # Errors
/// As [`download_external_model`] (never `Unsupported`).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn download_with(
    fetcher: &dyn RangeFetcher,
    remote: &RemoteSource<'_>,
    side_models_root: &Path,
    spec: &'static ExternalModelSpec,
    cancel: &AtomicBool,
    retry: &RetryPolicy<'_>,
    progress: &mut dyn FnMut(&ExternalDownloadProgress),
) -> Result<PathBuf, ExternalModelError> {
    validate_spec(spec)?;
    // Process-wide "one job per spec" guard, shared with verification, adoption and delete.
    let _active = BusyGuard::try_acquire(spec.id).map_err(|_busy| ExternalModelError::Busy { id: spec.id })?; // RAII: held until return
    let rejecting_html = RejectHtml(fetcher);
    let fetcher: &dyn RangeFetcher = match spec.source {
        ExternalSource::GoogleDrive { .. } => &rejecting_html,
        ExternalSource::HuggingFace { .. } | ExternalSource::Url { .. } => fetcher,
    };
    let result = preflight_access(side_models_root, spec, remote, cancel).and_then(|()| run_download(fetcher, remote, side_models_root, spec, cancel, retry, progress));
    // Also after a failure: a stopped download has changed the status too (`Partial`).
    super::store_revision::bump();
    match &result {
        Ok(dir) => ms_log::runtime_log::log_info(format!(
            "{LOG_TAG} download complete: id={} source={} bytes={} dir={}",
            spec.id,
            source_label(spec),
            spec.total_bytes(),
            dir.display()
        )),
        Err(ExternalModelError::Cancelled) => ms_log::runtime_log::log_info(format!(
            "{LOG_TAG} download cancelled: id={} source={} (staged parts kept for resume)",
            spec.id,
            source_label(spec)
        )),
        Err(error) => log_failure(spec, error),
    }
    result
}

/// The gated-access preflight of [`download_with`]: for a `gated` Hugging Face spec with at
/// least one file neither at its exact size nor reusable from `remote.reuse` (stat only), asks
/// `remote.probe` once with `cancel`. A twin that fails its hash later still meets the server:
/// the transfer maps a 401 / 403 itself. Touches nothing on disk; every other spec passes
/// without a request. An `Unreachable`
/// answer passes too (logged): the transfer retries transient failures under the full policy
/// and maps a real 401 / 403 to `AccessDenied` itself.
///
/// # Errors
/// `Cancelled` when `cancel` is set once the probe returns; `AccessDenied` with the probe's
/// answer when it is a definite refusal ([`HfAccess::refuses_download`]).
#[cfg(not(target_arch = "wasm32"))]
fn preflight_access(side_models_root: &Path, spec: &'static ExternalModelSpec, remote: &RemoteSource<'_>, cancel: &AtomicBool) -> Result<(), ExternalModelError> {
    let Some(repo_id) = spec.gated_repo() else { return Ok(()) };
    if nothing_to_fetch(side_models_root, spec, remote.reuse) {
        return Ok(());
    }
    let access = (remote.probe)(repo_id, cancel);
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(ExternalModelError::Cancelled);
    }
    if access.refuses_download() {
        return Err(ExternalModelError::AccessDenied { repo_id, access });
    }
    if let HfAccess::Unreachable { detail } = &access {
        ms_log::runtime_log::log_warn(format!(
            "{LOG_TAG} access check of '{repo_id}' failed, downloading anyway (the transfer reports a real refusal): id={} detail={detail}",
            spec.id
        ));
    }
    Ok(())
}

/// Body of [`download_with`] under the busy guard; logging stays with the caller.
#[cfg(not(target_arch = "wasm32"))]
fn run_download(
    fetcher: &dyn RangeFetcher,
    remote: &RemoteSource<'_>,
    side_models_root: &Path,
    spec: &'static ExternalModelSpec,
    cancel: &AtomicBool,
    retry: &RetryPolicy<'_>,
    progress: &mut dyn FnMut(&ExternalDownloadProgress),
) -> Result<PathBuf, ExternalModelError> {
    let dir = spec.local_dir(side_models_root);
    let staging = spec.staging_dir(side_models_root);
    let marker = spec.marker_path(side_models_root);
    ms_log::runtime_log::log_info(format!(
        "{LOG_TAG} download start: id={} source={} files={} bytes={} dir={}",
        spec.id,
        source_label(spec),
        spec.files.len(),
        spec.total_bytes(),
        dir.display()
    ));
    create_dir_all(&staging)?;
    retire_complete_marker(&marker, &staging)?;
    prepare_staging(&staging, spec)?;
    // After the in-progress record, so a crash between the two still reads `Missing`, and
    // before any file: a download is the one thing that ends a tombstone, and files a failed
    // delete left are then kept by hash like any others.
    remove_file_if_exists(&spec.tombstone_path(side_models_root))?;

    let mut job = FileJob { fetcher, cancel, retry, progress, spec, token_sent: remote.token_sent, dir: &dir, staging: &staging, done_before: 0 };
    for (index, file) in spec.files.iter().enumerate() {
        // Whatever a seed leaves goes through the fetch below: a linked or copied file is kept by
        // hash, a failed seed is downloaded, and a corrupt twin is replaced by rename, its inode
        // untouched. The copy shows as verifying: it reads local bytes and transfers nothing.
        let seeded = seed_missing_file(side_models_root, spec, file, remote.reuse, remote.seed_fs, cancel, &mut |copied| job.report(index, file, ExternalDownloadPhase::Verifying, copied));
        match seeded {
            Some(SeedOutcome::Cancelled) => return Err(ExternalModelError::Cancelled),
            // Ends like a publish that cannot fsync: the fetch below would keep this name by hash
            // and the marker would then claim it.
            Some(SeedOutcome::Stuck { path, reason }) => return Err(io_error(&path, std::io::Error::other(reason))),
            Some(SeedOutcome::Linked | SeedOutcome::Copied | SeedOutcome::Failed(_)) | None => {}
        }
        job.fetch_file(index, file, &(remote.url)(file))?;
        job.done_before = job.done_before.saturating_add(file.download_size());
    }

    // In a shared directory a file this spec no longer lists may belong to another spec.
    if spec.layout == DirLayout::Exclusive {
        remove_stale_files(&dir, &staging, spec)?;
    }
    write_json_atomically(&marker, &Marker::for_spec(spec))?;
    // The marker is written, so the model IS installed: a leftover staging directory (e.g. a
    // Windows sharing violation) is not a failed download. The next download into this
    // directory reuses the leftover staging and removes it when it completes.
    if let Err(error) = std::fs::remove_dir_all(&staging) {
        ms_log::runtime_log::log_warn(format!(
            "{LOG_TAG} installed, but the staging directory could not be removed: id={} path={} error={error}",
            spec.id,
            staging.display()
        ));
    }
    if spec.layout == DirLayout::Shared {
        remove_shared_staging_root(&dir.join(STAGING_DIR), spec);
    }
    Ok(dir)
}

/// Removes the common `.download/` of a shared directory once no spec stages in it any more;
/// a non-empty one (another spec's unfinished download) is left alone.
#[cfg(not(target_arch = "wasm32"))]
fn remove_shared_staging_root(root: &Path, spec: &ExternalModelSpec) {
    match std::fs::remove_dir(root) {
        Ok(()) => {}
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty) => {}
        Err(error) => ms_log::runtime_log::log_warn(format!(
            "{LOG_TAG} installed, but the shared staging directory could not be removed: id={} path={} error={error}",
            spec.id,
            root.display()
        )),
    }
}

/// Per-download context for fetching the files one by one.
#[cfg(not(target_arch = "wasm32"))]
struct FileJob<'a> {
    fetcher: &'a dyn RangeFetcher,
    cancel: &'a AtomicBool,
    retry: &'a RetryPolicy<'a>,
    progress: &'a mut dyn FnMut(&ExternalDownloadProgress),
    spec: &'static ExternalModelSpec,
    /// Whether the fetcher sends a Hugging Face token (see [`map_download_error`]).
    token_sent: bool,
    dir: &'a Path,
    staging: &'a Path,
    /// Sum of the download sizes of the files already handled.
    done_before: u64,
}

#[cfg(not(target_arch = "wasm32"))]
impl FileJob<'_> {
    /// Makes `file` present and verified at its final path.
    ///
    /// A `Direct` file goes through `ms_download::fetch_verified`: an already-correct file is
    /// kept (after hashing it), otherwise its `.part` is resumed or restarted (retrying
    /// transient failures), verified by size then sha256 and replace-renamed into place.
    /// A `ZipMember` file goes through [`FileJob::fetch_member`].
    fn fetch_file(&mut self, index: usize, file: &'static ExternalFile, url: &str) -> Result<(), ExternalModelError> {
        let final_path = join_relative(self.dir, file.path);
        match file.origin {
            FileOrigin::Direct => {
                let part = part_path(self.staging, file);
                let request = FileRequest { url, part: &part, dest: &final_path, expected: Expected::SizeSha256 { size: file.size, sha256: file.sha256 } };
                self.fetch_verified_into(index, file, &request, file.sha256)
            }
            FileOrigin::ZipMember { archive, archive_size, archive_sha256, member } => {
                self.fetch_member(index, file, url, &final_path, ZipPin { archive, archive_size, archive_sha256, member })
            }
        }
    }

    /// Publishes the zip member `file` at `final_path`.
    ///
    /// Under a waiting busy id of its own (`external-member:<final path>`, so specs that share
    /// the file in a `Shared` directory serialize instead of failing): keep a published file
    /// that already hashes to its pin; otherwise fetch the archive with `fetch_verified`
    /// (size + sha256 pin) into this spec's staging, extract the member with
    /// `zip_member_atomic` (size + sha256 pin, atomic publish) and delete the archive.
    fn fetch_member(&mut self, index: usize, file: &'static ExternalFile, url: &str, final_path: &Path, pin: ZipPin) -> Result<(), ExternalModelError> {
        let key = member_key(final_path);
        let (cancel, retry) = (self.cancel, self.retry);
        let _guard = BusyGuard::acquire_waiting(&key, cancel, retry, &mut || self.report(index, file, ExternalDownloadPhase::Downloading, 0))
            .map_err(|error| map_download_error(self.spec, file, file.sha256, self.token_sent, error))?;
        let staged_archive = join_relative(self.staging, pin.archive);
        if file_len(final_path) == Some(file.size) {
            if self.hashes_to(index, file, final_path, file.sha256)? {
                remove_file_if_exists(&staged_archive)?;
                remove_file_if_exists(&part_path(self.staging, file))?;
                return Ok(());
            }
            ms_log::runtime_log::log_info(format!(
                "{LOG_TAG} existing file differs from the pin, extracting it again: id={} file={}",
                self.spec.id, file.path
            ));
        }
        let part = part_path(self.staging, file);
        let request = FileRequest { url, part: &part, dest: &staged_archive, expected: Expected::SizeSha256 { size: pin.archive_size, sha256: pin.archive_sha256 } };
        self.fetch_verified_into(index, file, &request, pin.archive_sha256)?;
        self.report(index, file, ExternalDownloadPhase::Verifying, 0);
        zip_member_atomic(&staged_archive, pin.member, final_path, Expected::SizeSha256 { size: file.size, sha256: file.sha256 })
            .map_err(|error| map_download_error(self.spec, file, file.sha256, self.token_sent, error))?;
        self.report(index, file, ExternalDownloadPhase::Verifying, file.download_size());
        remove_file_if_exists(&staged_archive)
    }

    /// One `fetch_verified` of `request` (catalog file `file`, the `index`-th of the spec), with
    /// its events mapped onto [`ExternalDownloadProgress`] and its errors onto
    /// [`ExternalModelError`] (`pin_sha256` is the pin a `HashMismatch` names).
    fn fetch_verified_into(&mut self, index: usize, file: &'static ExternalFile, request: &FileRequest<'_>, pin_sha256: &'static str) -> Result<(), ExternalModelError> {
        let log_context = format!("id={} file={}", self.spec.id, file.path);
        let engine = ResumableFetch { fetcher: self.fetcher, retry: self.retry, cancel: self.cancel, log_tag: LOG_TAG, log_context: &log_context };
        let result = fetch_verified(&engine, request, &mut |event| match event {
            FileEvent::Waiting => self.report(index, file, ExternalDownloadPhase::Downloading, 0),
            FileEvent::Verifying { done, .. } => self.report(index, file, ExternalDownloadPhase::Verifying, done),
            FileEvent::Stream(StreamEvent::Downloading { staged, .. }) => self.report(index, file, ExternalDownloadPhase::Downloading, staged),
            FileEvent::Stream(StreamEvent::Retrying { attempt, max_attempts, delay_secs, staged }) => {
                self.report(index, file, ExternalDownloadPhase::Retrying { attempt, max_attempts, delay_secs }, staged);
            }
        });
        result.map(|_size| ()).map_err(|error| map_download_error(self.spec, file, pin_sha256, self.token_sent, error))
    }

    /// Whether the whole of `path` hashes to `sha256`, reporting `Verifying` progress scaled
    /// onto the file's download size and honouring cancel.
    fn hashes_to(&mut self, index: usize, file: &'static ExternalFile, path: &Path, sha256: &str) -> Result<bool, ExternalModelError> {
        let cancel = self.cancel;
        hash_matches(path, sha256, cancel, &mut |hashed| self.report(index, file, ExternalDownloadPhase::Verifying, scale(hashed, file.size, file.download_size())))
    }

    fn report(&mut self, index: usize, file: &'static ExternalFile, phase: ExternalDownloadPhase, file_done: u64) {
        let file_total = file.download_size();
        let file_done = file_done.min(file_total);
        (self.progress)(&ExternalDownloadProgress {
            file_index: index,
            file_count: self.spec.files.len(),
            file_path: file.path,
            phase,
            file_done,
            file_total,
            total_done: self.done_before.saturating_add(file_done),
            total_bytes: self.spec.total_bytes(),
        });
    }
}

/// Whether the whole of `path` hashes to `sha256` (lowercase hex); see [`sha256_of_file`]
/// for progress and cancel.
///
/// # Errors
/// `Cancelled`, `Io`.
#[cfg(not(target_arch = "wasm32"))]
fn hash_matches(path: &Path, sha256: &str, cancel: &AtomicBool, on_hashed: &mut dyn FnMut(u64)) -> Result<bool, ExternalModelError> {
    Ok(sha256_of_file(path, cancel, on_hashed)? == sha256)
}

/// Lowercase hex sha256 of the whole of `path`; `on_hashed(bytes so far)` is called first
/// with 0 and after every read of at most [`CHUNK`] bytes; `cancel` is polled before every
/// read.
///
/// # Errors
/// `Cancelled`, `Io`.
#[cfg(not(target_arch = "wasm32"))]
fn sha256_of_file(path: &Path, cancel: &AtomicBool, on_hashed: &mut dyn FnMut(u64)) -> Result<String, ExternalModelError> {
    use sha2::Digest;
    use std::io::Read;

    let mut handle = std::fs::File::open(path).map_err(|source| io_error(path, source))?;
    let mut hasher = sha2::Sha256::new();
    let mut buffer = vec![0_u8; CHUNK];
    let mut hashed = 0_u64;
    on_hashed(0);
    loop {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(ExternalModelError::Cancelled);
        }
        let read = handle.read(&mut buffer).map_err(|source| io_error(path, source))?;
        if read == 0 {
            return Ok(hex_lower(&hasher.finalize()));
        }
        hasher.update(&buffer[..read]);
        hashed = hashed.saturating_add(chunk_len(read));
        on_hashed(hashed);
    }
}

/// What a successful delete did, by catalog path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeleteReport {
    /// Files of the spec's current list that were on disk and are gone now. An already absent
    /// file is not listed, so a second run of a finished delete reports nothing. Files of an
    /// older pin that the delete also removed are only logged.
    pub removed: Vec<&'static str>,
    /// Files left on disk because something else still needs them.
    pub kept_shared: Vec<&'static str>,
}

/// Typed failure of a delete. `Display` is English diagnostic text for logs; user-facing text is
/// chosen by the UI layer from the variant.
#[derive(Debug, thiserror::Error)]
pub enum DeleteError {
    /// A download, verification or adoption of this id, or a job on one of its shared files, is
    /// running in this process; nothing was touched.
    #[error("model '{id}' is busy: another job is using it")]
    Busy { id: &'static str },
    /// In use or not permitted: Windows answers the same `ERROR_ACCESS_DENIED` for a mapped file
    /// and for an ACL, so a retry may not converge and UI text must say both. Every other file was
    /// still tried; `delete_leftovers` lists what remains.
    #[error("file is in use or not permitted: {}: {source}", path.display())]
    InUse { path: PathBuf, source: std::io::Error },
    /// A filesystem operation failed on `path`. Every other file was still tried.
    #[error("delete failed on {}: {source}", path.display())]
    Io { path: PathBuf, source: std::io::Error },
    /// `path`, a directory on the way to the model's files, is a symbolic link or reparse point.
    /// The contract for a linked model folder, not an accident: its target belongs to the user and
    /// is never modified. Nothing was touched.
    #[error("refusing to delete through a symbolic link or reparse point: {}", path.display())]
    Symlinked { path: PathBuf },
    /// The before-delete hook could not release the model; nothing was touched.
    #[error("the model could not be unloaded: {0}")]
    Unload(String),
    /// The spec violates the catalog rules, or the path is not a model of the store it was
    /// handed to; nothing was touched.
    #[error("invalid external model spec: {0}")]
    InvalidSpec(String),
    /// Deleting is not available on this build target (web).
    #[error("deleting a model is not supported on this platform")]
    Unsupported,
}

/// What a delete is about to remove, as the before-delete hook sees it.
#[derive(Debug, Clone, Copy)]
pub enum DeleteTarget<'a> {
    /// The pinned specs of one delete that have something on disk, in order. One call covers them
    /// all, so a refusal comes before the first of them changes.
    Pinned(&'a [&'static ExternalModelSpec]),
    /// A main-repository entry.
    MainRepo(&'a MainRepoEntry),
    /// One Reline checkpoint, by its path.
    Reline(&'a Path),
    /// The waifu2x package of this platform.
    Waifu2x,
}

/// Releases whatever has the target's files loaded; it must return only once nothing does.
/// `Err` is the reason it could not, for logs and the UI. Runs on the deleting worker.
pub type BeforeDeleteHook = fn(&DeleteTarget<'_>) -> Result<(), String>;

/// The hook every delete calls first (set once at startup).
#[cfg(not(target_arch = "wasm32"))]
static BEFORE_DELETE_HOOK: std::sync::OnceLock<BeforeDeleteHook> = std::sync::OnceLock::new();

/// Registers the function every delete calls before it touches a file. Set once per process; a
/// second call is logged and ignored.
#[cfg(not(target_arch = "wasm32"))]
pub fn set_before_delete_hook(hook: BeforeDeleteHook) {
    if BEFORE_DELETE_HOOK.set(hook).is_err() {
        ms_log::runtime_log::log_warn(format!("{LOG_TAG} before-delete hook already set; the second registration is ignored"));
    }
}

/// Web build: nothing is ever deleted, so there is nothing to call.
#[cfg(target_arch = "wasm32")]
pub fn set_before_delete_hook(_hook: BeforeDeleteHook) {}

/// The registered hook, if any.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn before_delete_hook() -> Option<BeforeDeleteHook> {
    BEFORE_DELETE_HOOK.get().copied()
}

/// Runs `hook` on `target`.
///
/// # Errors
/// `DeleteError::Unload` with the hook's text.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn run_before_delete(hook: Option<BeforeDeleteHook>, target: &DeleteTarget<'_>) -> Result<(), DeleteError> {
    let Some(hook) = hook else { return Ok(()) };
    hook(target).map_err(|text| {
        ms_log::runtime_log::log_error(format!("{LOG_TAG} delete refused, the model could not be unloaded: target={target:?} detail={text}"));
        DeleteError::Unload(text)
    })
}

/// What a delete of a bundle did. `report` holds everything removed, also ahead of a `failure`.
#[derive(Debug, Default)]
pub struct BundleDelete {
    /// What went and what stayed for a sibling, over every spec the delete reached.
    pub report: DeleteReport,
    /// The failure that ended the delete; `None` when every spec is gone.
    pub failure: Option<DeleteError>,
}

/// Deletes the bundle `specs` from disk. Idempotent: every failure leaves a state the same call
/// finishes.
///
/// Everything that can refuse comes first, over the WHOLE bundle: the spec rules; the busy guard of
/// every spec and, in a `Shared` directory, the busy key of each of its zip-member files (a sibling's
/// download or verify of a shared file holds it); the link check (every directory between
/// `side_models_root` and a target, the root itself being the caller's own choice; a final-file link
/// is removed as a link); then the before-delete hook, once, for every spec with something on disk.
/// A later spec's refusal therefore leaves the earlier ones untouched and loaded.
///
/// Then spec by spec, in order: the tombstone; in an `Exclusive` directory the files an older pin
/// recorded and the current list does not name (the completion marker's list, whatever pin wrote
/// it, plus the staging's `previous_marker.json` / `abandoned_files.json`; never a path another
/// spec of `related` lists; logged, not in `DeleteReport`); the completion marker and the spec's
/// staging, only once every such older file is gone, so a failure keeps the records that name
/// them; its files in reverse catalog order; then, with no failure, the tombstone again (Exclusive
/// only) and the directories that became empty, by `remove_dir` only. A `Shared` tombstone stays until the next
/// download of the spec. A directory that does not exist means nothing to delete for that spec.
/// A failure from here on is real I/O: the delete stops at that spec, the earlier ones stay deleted
/// (`BundleDelete::report`) and the later ones untouched, and running it again finishes the job.
///
/// A file of a `Shared` spec stays (`kept_shared`) while a sibling in `related` with the same
/// directory lists the same path and HOLDS it: it reads `Installed`, or its own in-progress
/// record of this exact identity exists, and it has no tombstone. A sibling that reads `Partial`
/// only because no marker exists and some files are at their exact size does not hold anything:
/// otherwise a never-installed script would keep a shared detector forever. Pass
/// [`all_specs`](super::external_catalog::all_specs).
///
/// Shared `Direct` files are not guarded: only zip members are shared today (a catalog fact, not
/// a type rule), and the race costs a sibling one re-download, never a wrong file.
///
/// Blocking, worker threads only; bumps `store_revision` once a tombstone is on disk, on
/// failure too. `side_models_root` as for [`external_model_status`].
///
/// `BundleDelete::failure` is `InvalidSpec`, `Busy`, `Symlinked` or `Unload` with nothing touched.
/// `InUse` / `Io`: the first failure, or the tombstone write when that is what failed (nothing of
/// that spec touched then either); after a file failure the other files of that spec were still
/// tried, the tombstone stays and [`delete_leftovers`] lists the rest. On wasm always `Unsupported`.
#[cfg(not(target_arch = "wasm32"))]
pub fn delete_external_models(side_models_root: &Path, specs: &[&'static ExternalModelSpec], related: &[&'static ExternalModelSpec]) -> BundleDelete {
    delete_bundle_with(side_models_root, specs, related, before_delete_hook())
}

/// Web build: there is no blocking file job here, so a delete is rejected explicitly.
#[cfg(target_arch = "wasm32")]
pub fn delete_external_models(_side_models_root: &Path, _specs: &[&'static ExternalModelSpec], _related: &[&'static ExternalModelSpec]) -> BundleDelete {
    BundleDelete { report: DeleteReport::default(), failure: Some(DeleteError::Unsupported) }
}

/// Core of [`delete_external_models`] with the hook injected, so parallel tests do not share the
/// process-global one.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn delete_bundle_with(side_models_root: &Path, specs: &[&'static ExternalModelSpec], related: &[&'static ExternalModelSpec], hook: Option<BeforeDeleteHook>) -> BundleDelete {
    let refused = |failure| BundleDelete { report: DeleteReport::default(), failure: Some(failure) };
    let claim = match claim_bundle(side_models_root, specs) {
        Ok(claim) => claim, // RAII: its guards are held until return
        Err(failure) => return refused(failure),
    };
    if claim.present.is_empty() {
        return BundleDelete::default();
    }
    if let Err(failure) = run_before_delete(hook, &DeleteTarget::Pinned(&claim.present)) {
        return refused(failure);
    }
    let mut outcome = BundleDelete::default();
    for spec in claim.present.iter().copied() {
        match delete_claimed(side_models_root, spec, related) {
            Ok(report) => {
                outcome.report.removed.extend(report.removed);
                outcome.report.kept_shared.extend(report.kept_shared);
            }
            Err(failure) => {
                outcome.failure = Some(failure);
                break;
            }
        }
    }
    outcome
}

/// A bundle that passed [`claim_bundle`].
#[cfg(not(target_arch = "wasm32"))]
struct BundleClaim {
    /// Held until the delete ends.
    _guards: Vec<BusyGuard>,
    /// The specs that have something on disk, in order.
    present: Vec<&'static ExternalModelSpec>,
}

/// The refusals of a bundle delete, in the order of [`delete_external_models`], with nothing
/// touched.
///
/// The guards are taken before anything changes and held to the end: `Busy` then always means
/// "nothing touched", and a sibling waiting on such a key has already written its in-progress
/// record, so the refcount sees it. `try_acquire` is the single attempt: a download keeps a key for
/// a whole archive transfer, which no delete should wait for. The keys are a set because two specs
/// of a bundle may share a member and a guard is not reentrant, and sorted so two deletes cannot
/// meet in opposite order.
///
/// # Errors
/// `InvalidSpec`, `Busy`, `Symlinked`, and `InUse` / `Io` of a directory that cannot be inspected.
#[cfg(not(target_arch = "wasm32"))]
fn claim_bundle(side_models_root: &Path, specs: &[&'static ExternalModelSpec]) -> Result<BundleClaim, DeleteError> {
    let mut keys: std::collections::BTreeMap<String, &'static str> = std::collections::BTreeMap::new();
    for spec in specs {
        validate_spec(spec).map_err(|error| DeleteError::InvalidSpec(error.to_string()))?;
        keys.entry(spec.id.to_owned()).or_insert(spec.id);
        let dir = spec.local_dir(side_models_root);
        let shared_members = spec.files.iter().filter(|file| spec.layout == DirLayout::Shared && matches!(file.origin, FileOrigin::ZipMember { .. }));
        for file in shared_members {
            keys.entry(member_key(&join_relative(&dir, file.path))).or_insert(spec.id);
        }
    }
    let _guards = keys.iter().map(|(key, id)| BusyGuard::try_acquire(key).map_err(|_busy| DeleteError::Busy { id })).collect::<Result<Vec<_>, _>>()?;
    let mut present = Vec::with_capacity(specs.len());
    // Every spec before any of them is looked at further: one link refuses the whole bundle.
    for spec in specs {
        // First of all: a dangling link would read as "nothing on disk", a live one as the model.
        let local = spec.local_dir(Path::new(""));
        // Files an older pin recorded are removed too, so their directories are walked as well.
        let stale = recorded_stale_files(side_models_root, spec, &[]);
        let paths = spec.files.iter().map(|file| file.path).chain(stale.iter().map(String::as_str));
        let walked = paths.filter_map(|path| join_relative(&local, path).parent().map(Path::to_path_buf)).chain(std::iter::once(spec.staging_dir(Path::new(""))));
        refuse_symlinked_dirs(side_models_root, walked)?;
    }
    for spec in specs {
        let dir = spec.local_dir(side_models_root);
        match dir.try_exists() {
            Ok(true) => present.push(*spec),
            Ok(false) => ms_log::runtime_log::log_info(format!("{LOG_TAG} delete: nothing on disk: id={} dir={}", spec.id, dir.display())),
            Err(source) => return Err(delete_error(&dir, source)),
        }
    }
    Ok(BundleClaim { _guards, present })
}

/// Removes `spec`, whose refusals [`claim_bundle`] and the hook passed (the second half of
/// [`delete_external_models`]).
///
/// # Errors
/// `InUse` / `Io`, see there.
#[cfg(not(target_arch = "wasm32"))]
fn delete_claimed(side_models_root: &Path, spec: &'static ExternalModelSpec, related: &[&'static ExternalModelSpec]) -> Result<DeleteReport, DeleteError> {
    let dir = spec.local_dir(side_models_root);
    ms_log::runtime_log::log_info(format!("{LOG_TAG} delete start: id={} files={} dir={}", spec.id, spec.files.len(), dir.display()));
    write_tombstone(side_models_root, spec)?;
    let mut report = DeleteReport::default();
    let mut failed = Vec::new();
    // Before the records that name them go: a failure keeps the marker and staging, so a re-run
    // (and `delete_leftovers`) still finds these files.
    let stale = recorded_stale_files(side_models_root, spec, related);
    for old in &stale {
        if remove_file_recording(&join_relative(&dir, old), &mut failed) {
            ms_log::runtime_log::log_info(format!("{LOG_TAG} delete: removed a file of an older pin: id={} file={old}", spec.id));
        }
    }
    if failed.is_empty() {
        remove_file_recording(&spec.marker_path(side_models_root), &mut failed);
        remove_staging(side_models_root, spec, &mut failed);
    }
    for file in spec.files.iter().rev() {
        let path = join_relative(&dir, file.path);
        if held_by_sibling(side_models_root, spec, file, related) {
            if std::fs::symlink_metadata(&path).is_ok() {
                report.kept_shared.push(file.path);
            }
        } else if remove_file_recording(&path, &mut failed) {
            report.removed.push(file.path);
        }
    }
    if failed.is_empty() {
        if spec.layout == DirLayout::Exclusive {
            remove_file_recording(&spec.tombstone_path(side_models_root), &mut failed);
        }
        prune_empty_dirs(&dir, spec.files.iter().map(|file| file.path).chain(stale.iter().map(String::as_str)));
        if spec.layout == DirLayout::Exclusive && failed.is_empty() {
            remove_dir_if_empty(&dir);
        }
    }
    super::store_revision::bump();
    log_delete_result(spec.id, &dir, &report, &failed);
    finish_delete(report, failed)
}

/// Writes `spec`'s tombstone. From here on the spec reads `Missing` and is not adoptable, so a
/// file delete that fails later cannot bring it back.
#[cfg(not(target_arch = "wasm32"))]
fn write_tombstone(side_models_root: &Path, spec: &ExternalModelSpec) -> Result<(), DeleteError> {
    let deleted_at_unix_secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs());
    write_json_atomically(&spec.tombstone_path(side_models_root), &Tombstone { deleted: Marker::for_spec(spec), deleted_at_unix_secs }).map_err(|error| match error {
        ExternalModelError::Io { path, source } => delete_error(&path, source),
        other => DeleteError::InvalidSpec(other.to_string()),
    })
}

/// Removes `spec`'s staging and, in a `Shared` directory, the common `.download/` once empty.
#[cfg(not(target_arch = "wasm32"))]
fn remove_staging(side_models_root: &Path, spec: &ExternalModelSpec, failed: &mut Vec<(PathBuf, std::io::Error)>) {
    let staging = spec.staging_dir(side_models_root);
    match std::fs::remove_dir_all(&staging) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => failed.push((staging, source)),
    }
    if spec.layout == DirLayout::Shared {
        remove_dir_if_empty(&spec.local_dir(side_models_root).join(STAGING_DIR));
    }
}

/// Whether a sibling of `spec` keeps `file` on disk (see [`delete_external_models`]).
#[cfg(not(target_arch = "wasm32"))]
fn held_by_sibling(side_models_root: &Path, spec: &ExternalModelSpec, file: &ExternalFile, related: &[&'static ExternalModelSpec]) -> bool {
    if spec.layout != DirLayout::Shared {
        return false;
    }
    let dir = spec.local_dir(side_models_root);
    related.iter().any(|other| other.id != spec.id && other.local_dir(side_models_root) == dir && other.files.iter().any(|candidate| candidate.path == file.path) && holds_its_files(side_models_root, other))
}

/// Whether `spec` counts as a holder of its files: installed, or a download of this exact
/// identity is running or can be resumed.
#[cfg(not(target_arch = "wasm32"))]
fn holds_its_files(side_models_root: &Path, spec: &ExternalModelSpec) -> bool {
    if spec.is_tombstoned(side_models_root) {
        return false;
    }
    let in_progress = read_json::<Marker>(&spec.staging_dir(side_models_root).join(IN_PROGRESS_MARKER));
    in_progress.as_ref() == Some(&Marker::for_spec(spec)) || external_model_status(side_models_root, spec) == ExternalModelStatus::Installed
}

/// Files of `spec` still on disk under its tombstone, by catalog path: what a failed delete
/// left, to retry or to name. Empty without a tombstone (a spec nobody deleted leaves nothing)
/// and never lists a file a sibling in `related` holds: that one is meant to stay. The spec's
/// own files come first, in catalog order, then the files of an older pin that a delete keeps
/// recorded until they are gone (`Exclusive` only, see [`delete_external_models`]).
///
/// Stat-only (plus the small marker and staging records); worker threads only, never the GUI
/// thread.
#[must_use]
#[cfg(not(target_arch = "wasm32"))]
pub fn delete_leftovers(side_models_root: &Path, spec: &ExternalModelSpec, related: &[&'static ExternalModelSpec]) -> Vec<String> {
    if !spec.is_tombstoned(side_models_root) {
        return Vec::new();
    }
    let dir = spec.local_dir(side_models_root);
    let on_disk = |path: &str| std::fs::symlink_metadata(join_relative(&dir, path)).is_ok();
    let own = spec.files.iter().filter(|file| on_disk(file.path) && !held_by_sibling(side_models_root, spec, file, related)).map(|file| file.path.to_owned());
    own.chain(recorded_stale_files(side_models_root, spec, related).into_iter().filter(|old| on_disk(old))).collect()
}

/// Web build: nothing is ever deleted here.
#[must_use]
#[cfg(target_arch = "wasm32")]
pub fn delete_leftovers(_side_models_root: &Path, _spec: &ExternalModelSpec, _related: &[&'static ExternalModelSpec]) -> Vec<String> {
    Vec::new()
}

/// The first symbolic link or reparse point among the directories `relative_dir` names under
/// `base`, deepest last; `base` itself is the caller's and is not looked at. The walk ends at the
/// first component that does not exist: nothing can be reached through it.
///
/// # Errors
/// The error of a component that cannot be inspected.
pub(super) fn find_link_component(base: &Path, relative_dir: &Path) -> Result<Option<PathBuf>, std::io::Error> {
    let mut current = base.to_path_buf();
    for component in relative_dir.components() {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if is_link_or_reparse_point(&metadata) => return Ok(Some(current)),
            Ok(_) => {}
            Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Ok(None),
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

/// Whether `metadata` (of `symlink_metadata`) describes a symbolic link.
#[cfg(not(windows))]
fn is_link_or_reparse_point(metadata: &std::fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

/// Whether `metadata` (of `symlink_metadata`) describes a reparse point: a symbolic link, a
/// junction, or any other entry whose path Windows redirects.
#[cfg(windows)]
fn is_link_or_reparse_point(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;

    /// `FILE_ATTRIBUTE_REPARSE_POINT` of the Win32 API.
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// Checks every directory of `relative_dirs` with [`find_link_component`].
///
/// # Errors
/// [`DeleteError::Symlinked`] naming the link; `InUse` / `Io` when a component cannot be inspected.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn refuse_symlinked_dirs(base: &Path, relative_dirs: impl Iterator<Item = PathBuf>) -> Result<(), DeleteError> {
    for relative_dir in relative_dirs {
        match find_link_component(base, &relative_dir) {
            Ok(None) => {}
            Ok(Some(path)) => {
                ms_log::runtime_log::log_warn(format!("{LOG_TAG} delete refused, a directory on the way is a link: path={}", path.display()));
                return Err(DeleteError::Symlinked { path });
            }
            Err(source) => return Err(delete_error(&base.join(&relative_dir), source)),
        }
    }
    Ok(())
}

/// [`refuse_symlinked_dirs`] for a store whose `root` the delete owns as a whole: `root` itself is
/// checked too, the way a pinned model's directory is checked under `side_models`, and then
/// `relative_dir` below it.
///
/// # Errors
/// As [`refuse_symlinked_dirs`].
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn refuse_symlinked_store(root: &Path, relative_dir: &Path) -> Result<(), DeleteError> {
    match (root.parent(), root.file_name()) {
        (Some(parent), Some(name)) => refuse_symlinked_dirs(parent, std::iter::once(Path::new(name).join(relative_dir))),
        // A filesystem root has no parent to look from.
        _ => refuse_symlinked_dirs(root, std::iter::once(relative_dir.to_path_buf())),
    }
}

/// Removes the file at `path`, returning whether it was there. `NotFound` is success: a delete
/// re-runs over its own earlier work. Any other error is recorded in `failed` so the caller
/// finishes its other files first.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn remove_file_recording(path: &Path, failed: &mut Vec<(PathBuf, std::io::Error)>) -> bool {
    match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(source) => {
            failed.push((path.to_path_buf(), source));
            false
        }
    }
}

/// Removes `path` if it is an empty directory. A directory that is absent or still holds
/// something is the normal case; any other refusal only leaves an empty directory behind, so it
/// is a logged warning, never a failed delete.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn remove_dir_if_empty(path: &Path) {
    match std::fs::remove_dir(path) {
        Ok(()) => {}
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty) => {}
        Err(error) => ms_log::runtime_log::log_warn(format!("{LOG_TAG} delete: an empty directory could not be removed: path={} error={error}", path.display())),
    }
}

/// Removes the empty directories that held `relative_files` (`/`-separated, relative to `base`),
/// deepest first, never `base` itself. `remove_dir` only: anything else in such a directory
/// stays, and so does the directory.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn prune_empty_dirs<'a>(base: &Path, relative_files: impl Iterator<Item = &'a str>) {
    let mut dirs: Vec<&str> = relative_files.flat_map(|file| file.rmatch_indices('/').map(|(slash, _)| &file[..slash])).collect();
    dirs.sort_unstable_by_key(|dir| std::cmp::Reverse((dir.matches('/').count(), *dir)));
    dirs.dedup();
    for dir in dirs {
        remove_dir_if_empty(&join_relative(base, dir));
    }
}

/// Whether `error` reads as [`DeleteError::InUse`], in use or not permitted: Windows
/// `ERROR_SHARING_VIOLATION` (32), `ERROR_LOCK_VIOLATION` (33), `ERROR_USER_MAPPED_FILE` (1224)
/// and `ERROR_ACCESS_DENIED` (5). The last is what deleting a memory-mapped file answers once its
/// handle is closed and the section is alive, exactly the loaded-weights case, but also what an
/// ACL answers, so a retry may not converge. Other systems unlink an open file, so no error there
/// means "in use".
#[cfg(not(target_arch = "wasm32"))]
fn is_in_use_error(error: &std::io::Error) -> bool {
    cfg!(windows) && matches!(error.raw_os_error(), Some(5 | 32 | 33 | 1224))
}

/// The typed form of a failure on `path`.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn delete_error(path: &Path, source: std::io::Error) -> DeleteError {
    let path = path.to_path_buf();
    if is_in_use_error(&source) { DeleteError::InUse { path, source } } else { DeleteError::Io { path, source } }
}

/// `report`, or the first of `failed` as an error.
///
/// # Errors
/// [`delete_error`] of the first failure.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn finish_delete(report: DeleteReport, failed: Vec<(PathBuf, std::io::Error)>) -> Result<DeleteReport, DeleteError> {
    match failed.into_iter().next() {
        Some((path, source)) => Err(delete_error(&path, source)),
        None => Ok(report),
    }
}

/// The one result line of a delete: `id` is the spec or entry, `dir` where it lived.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn log_delete_result(id: &str, dir: &Path, report: &DeleteReport, failed: &[(PathBuf, std::io::Error)]) {
    let line = format!("{LOG_TAG} delete finished: id={id} dir={} removed={:?} kept_shared={:?} failed={failed:?}", dir.display(), report.removed, report.kept_shared);
    if failed.is_empty() {
        ms_log::runtime_log::log_info(line);
    } else {
        ms_log::runtime_log::log_error(line);
    }
}

/// Result of [`verify_external_model`]: every file of the spec, by catalog path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VerifyReport {
    /// Files that hash to their pin (kept).
    pub verified: Vec<&'static str>,
    /// Files that are absent (nothing to delete; a download fetches them).
    pub missing: Vec<&'static str>,
    /// Files whose size or content did not match the pin; they were deleted.
    pub removed: Vec<&'static str>,
    /// Ids of the specs whose completion marker was deleted because a file they list was
    /// removed (this spec, plus every spec sharing that file in a `Shared` directory).
    pub invalidated: Vec<&'static str>,
}

impl VerifyReport {
    /// Whether every file was present and matched its pin.
    #[must_use]
    pub fn is_intact(&self) -> bool {
        self.missing.is_empty() && self.removed.is_empty()
    }
}

/// Hashes every file of `spec` against its pin (the repair path behind a "Verify files"
/// action; the stat-only [`external_model_status`] cannot see a same-size corruption).
///
/// A file whose size or sha256 differs is DELETED, together with the completion marker of
/// every spec that lists that file in the same directory (for a shared file, e.g. the EasyOCR
/// detector, all scripts using it), so each affected spec reads not-installed and a normal
/// [`download_external_model`] repairs it. Matching files and absent files are left alone.
/// Blocking, worker threads only: reads every byte of the model. `progress` reports
/// `Verifying` per read (in `download_size` units); `cancel` is polled before every read.
///
/// # Errors
/// `InvalidSpec`, `Busy` (a download of this spec is running), `Cancelled` (files deleted so
/// far stay deleted, their markers already removed), `Io`; on wasm always `Unsupported`.
#[cfg(not(target_arch = "wasm32"))]
pub fn verify_external_model(
    side_models_root: &Path,
    spec: &'static ExternalModelSpec,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&ExternalDownloadProgress),
) -> Result<VerifyReport, ExternalModelError> {
    let related = super::external_catalog::all_specs();
    verify_with(side_models_root, spec, &related, cancel, &RetryPolicy::standard(), progress)
}

/// Web build: nothing to verify against a blocking file read here.
///
/// # Errors
/// Always `ExternalModelError::Unsupported`.
#[cfg(target_arch = "wasm32")]
pub fn verify_external_model(
    _side_models_root: &Path,
    _spec: &'static ExternalModelSpec,
    _cancel: &AtomicBool,
    _progress: &mut dyn FnMut(&ExternalDownloadProgress),
) -> Result<VerifyReport, ExternalModelError> {
    Err(ExternalModelError::Unsupported)
}

/// Core of [`verify_external_model`]; `related` are the specs whose markers a removed shared
/// file invalidates (the whole catalog in production), `retry` paces the wait for another
/// holder of a shared member.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn verify_with(
    side_models_root: &Path,
    spec: &'static ExternalModelSpec,
    related: &[&'static ExternalModelSpec],
    cancel: &AtomicBool,
    retry: &RetryPolicy<'_>,
    progress: &mut dyn FnMut(&ExternalDownloadProgress),
) -> Result<VerifyReport, ExternalModelError> {
    validate_spec(spec)?;
    // The same guard as a download of this spec: never hash files a download is replacing.
    let _active = BusyGuard::try_acquire(spec.id).map_err(|_busy| ExternalModelError::Busy { id: spec.id })?;
    let result = run_verify(side_models_root, spec, related, cancel, retry, progress);
    // Also after an error: files removed before it stay removed.
    super::store_revision::bump();
    result
}

/// Body of [`verify_with`] under the busy guard.
#[cfg(not(target_arch = "wasm32"))]
fn run_verify(
    side_models_root: &Path,
    spec: &'static ExternalModelSpec,
    related: &[&'static ExternalModelSpec],
    cancel: &AtomicBool,
    retry: &RetryPolicy<'_>,
    progress: &mut dyn FnMut(&ExternalDownloadProgress),
) -> Result<VerifyReport, ExternalModelError> {
    let dir = spec.local_dir(side_models_root);
    let mut report = VerifyReport::default();
    let mut done_before = 0_u64;
    for (index, file) in spec.files.iter().enumerate() {
        let path = join_relative(&dir, file.path);
        let mut emit = |file_done: u64| {
            let file_done = file_done.min(file.download_size());
            progress(&ExternalDownloadProgress {
                file_index: index,
                file_count: spec.files.len(),
                file_path: file.path,
                phase: ExternalDownloadPhase::Verifying,
                file_done,
                file_total: file.download_size(),
                total_done: done_before.saturating_add(file_done),
                total_bytes: spec.total_bytes(),
            });
        };
        // A shared member may be being published by another spec's download: wait for it.
        let _member = match file.origin {
            FileOrigin::ZipMember { .. } => Some(
                BusyGuard::acquire_waiting(&member_key(&path), cancel, retry, &mut || emit(0))
                    // Verification makes no request: a token never matters here.
                    .map_err(|error| map_download_error(spec, file, file.sha256, false, error))?,
            ),
            FileOrigin::Direct => None,
        };
        let intact = match file_len(&path) {
            None => {
                report.missing.push(file.path);
                false
            }
            Some(len) if len != file.size => false,
            Some(_) => hash_matches(&path, file.sha256, cancel, &mut |hashed| emit(scale(hashed, file.size, file.download_size())))?,
        };
        if intact {
            report.verified.push(file.path);
        } else if file_len(&path).is_some() {
            remove_file_if_exists(&path)?;
            report.removed.push(file.path);
            ms_log::runtime_log::log_warn(format!("{LOG_TAG} verify: removed a file that does not match its pin: id={} file={}", spec.id, file.path));
            invalidate_markers(side_models_root, &dir, file, related, &mut report.invalidated)?;
        }
        emit(file.download_size());
        done_before = done_before.saturating_add(file.download_size());
    }
    ms_log::runtime_log::log_info(format!(
        "{LOG_TAG} verify finished: id={} verified={} missing={} removed={} invalidated={:?}",
        spec.id,
        report.verified.len(),
        report.missing.len(),
        report.removed.len(),
        report.invalidated
    ));
    Ok(report)
}

/// Deletes the completion marker of every spec in `related` that lists `file` (same path,
/// same directory `dir`), recording each id once in `invalidated`.
#[cfg(not(target_arch = "wasm32"))]
fn invalidate_markers(
    side_models_root: &Path,
    dir: &Path,
    file: &ExternalFile,
    related: &[&'static ExternalModelSpec],
    invalidated: &mut Vec<&'static str>,
) -> Result<(), ExternalModelError> {
    for other in related {
        if other.local_dir(side_models_root) != dir || !other.files.iter().any(|candidate| candidate.path == file.path) {
            continue;
        }
        remove_file_if_exists(&other.marker_path(side_models_root))?;
        if !invalidated.contains(&other.id) {
            invalidated.push(other.id);
        }
    }
    Ok(())
}

/// Busy id under which a zip member's final path is published (download) or hashed
/// (verify), so specs sharing the file serialize.
#[cfg(not(target_arch = "wasm32"))]
fn member_key(final_path: &Path) -> String {
    // `absolute` fails only for an empty path or an unreadable current directory; the path
    // as given is then still a stable key for every caller spelling it the same way.
    format!("external-member:{}", std::path::absolute(final_path).unwrap_or_else(|_| final_path.to_path_buf()).display())
}

/// The archive pin of a zip-member file (the fields of `FileOrigin::ZipMember`).
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy)]
struct ZipPin {
    archive: &'static str,
    archive_size: u64,
    archive_sha256: &'static str,
    member: &'static str,
}

/// `done` of `from` expressed in units of `to` (`to` when `from` is 0).
#[cfg(not(target_arch = "wasm32"))]
fn scale(done: u64, from: u64, to: u64) -> u64 {
    if from == 0 {
        return to;
    }
    let scaled = u128::from(done).saturating_mul(u128::from(to)) / u128::from(from);
    u64::try_from(scaled).unwrap_or(u64::MAX)
}

/// Maps an `ms_download` failure while handling `file` onto the module's typed error;
/// `pin_sha256` is the pin a hash mismatch was checked against. A 401 / 403 answer of a GATED
/// Hugging Face spec is `AccessDenied` (`token_sent` tells `NoToken` from `TokenRejected`); for
/// any other spec it stays `Http` (a CDN or region 403 of a public repository must not ask the
/// user to accept terms that repository does not have).
#[cfg(not(target_arch = "wasm32"))]
fn map_download_error(spec: &'static ExternalModelSpec, file: &'static ExternalFile, pin_sha256: &'static str, token_sent: bool, error: DownloadError) -> ExternalModelError {
    match error {
        DownloadError::Cancelled => ExternalModelError::Cancelled,
        DownloadError::Busy { .. } => ExternalModelError::Busy { id: spec.id },
        DownloadError::InvalidRequest { detail } => ExternalModelError::InvalidSpec(format!("{}: {detail}", spec.id)),
        DownloadError::Io { path, source } => ExternalModelError::Io { path, source },
        DownloadError::Http { detail, status } => match (spec.gated_repo(), status) {
            (Some(repo_id), Some(code @ (401 | 403))) => match access_from_status(code, token_sent) {
                Some(access) => ExternalModelError::AccessDenied { repo_id, access },
                None => ExternalModelError::Http { file: file.path, detail },
            },
            (Some(_) | None, _) => ExternalModelError::Http { file: file.path, detail },
        },
        DownloadError::SizeMismatch { expected, actual } => ExternalModelError::SizeMismatch { file: file.path, expected, actual },
        DownloadError::HashMismatch { actual, .. } => ExternalModelError::HashMismatch { file: file.path, expected: pin_sha256, actual },
        DownloadError::Archive { detail } => ExternalModelError::InvalidSpec(format!("{}: archive of '{}': {detail}", spec.id, file.path)),
    }
}

/// `repo@revision` or the base URL of a spec, for log lines.
#[cfg(not(target_arch = "wasm32"))]
fn source_label(spec: &ExternalModelSpec) -> String {
    match spec.source {
        ExternalSource::HuggingFace { repo_id, revision, .. } => format!("{repo_id}@{revision}"),
        ExternalSource::Url { base_url } => base_url.to_owned(),
        ExternalSource::GoogleDrive { file_id } => format!("google-drive:{file_id}"),
    }
}

/// Moves an existing completion marker into staging, so no reader sees "installed" while
/// files are being replaced, while its file list survives a cancel or crash for the
/// stale-file cleanup at the end.
#[cfg(not(target_arch = "wasm32"))]
fn retire_complete_marker(marker: &Path, staging: &Path) -> Result<(), ExternalModelError> {
    match std::fs::rename(marker, staging.join(PREVIOUS_MARKER)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(io_error(marker, source)),
    }
}

/// Discards staged parts that belong to a different spec identity (a changed pin would
/// otherwise resume a part of the wrong revision), then records this spec as in progress.
///
/// The discarded identity's file paths are merged into `abandoned_files.json` first: its
/// download may already have PUBLISHED some files, which only the stale-file cleanup can
/// remove. A malformed foreign `in_progress.json` has no readable file list; its parts are
/// discarded all the same.
#[cfg(not(target_arch = "wasm32"))]
fn prepare_staging(staging: &Path, spec: &ExternalModelSpec) -> Result<(), ExternalModelError> {
    let identity = Marker::for_spec(spec);
    let in_progress = staging.join(IN_PROGRESS_MARKER);
    let staged = if in_progress.exists() { Some(read_json::<Marker>(&in_progress)) } else { None };
    if let Some(staged) = staged.filter(|staged| staged.as_ref() != Some(&identity)) {
        if let Some(foreign) = staged {
            record_abandoned_files(staging, &foreign)?;
        }
        let entries = std::fs::read_dir(staging).map_err(|source| io_error(staging, source))?;
        for entry in entries {
            let entry = entry.map_err(|source| io_error(staging, source))?;
            if entry.file_name() == PREVIOUS_MARKER || entry.file_name() == ABANDONED_FILES {
                continue;
            }
            let path = entry.path();
            let removed = if path.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
            removed.map_err(|source| io_error(&path, source))?;
        }
    }
    write_json_atomically(&in_progress, &identity)
}

/// Merges the file paths of a discarded foreign in-progress identity into
/// `abandoned_files.json`, so several abandoned pins in a row all stay on the stale list.
#[cfg(not(target_arch = "wasm32"))]
fn record_abandoned_files(staging: &Path, foreign: &Marker) -> Result<(), ExternalModelError> {
    let path = staging.join(ABANDONED_FILES);
    let mut abandoned = read_json::<AbandonedFiles>(&path).unwrap_or_default();
    abandoned.paths.extend(foreign.files.iter().map(|file| file.path.clone()));
    abandoned.paths.sort_unstable();
    abandoned.paths.dedup();
    write_json_atomically(&path, &abandoned)
}

/// Deletes the files listed by the retired marker or by an abandoned in-progress identity
/// that the current spec does not list. Paths read from disk are re-validated, so a tampered
/// record cannot delete outside `dir`.
#[cfg(not(target_arch = "wasm32"))]
fn remove_stale_files(dir: &Path, staging: &Path, spec: &ExternalModelSpec) -> Result<(), ExternalModelError> {
    let mut candidates = read_json::<AbandonedFiles>(&staging.join(ABANDONED_FILES)).unwrap_or_default().paths;
    if let Some(previous) = read_json::<Marker>(&staging.join(PREVIOUS_MARKER)) {
        candidates.extend(previous.files.into_iter().map(|file| file.path));
    }
    for old in &stale_candidates(spec, candidates) {
        remove_file_if_exists(&join_relative(dir, old))?;
        ms_log::runtime_log::log_info(format!("{LOG_TAG} removed stale file: id={} file={old}", spec.id));
    }
    Ok(())
}

/// The one filter of stale-file candidates (download cleanup and delete): drops every path the
/// current `spec` lists and every path that is unsafe or names a record of this store (staging,
/// a completion marker, a tombstone), logging the latter; sorted and unique. Paths come from
/// records on disk, so a tampered record cannot reach outside the model directory.
#[cfg(not(target_arch = "wasm32"))]
fn stale_candidates(spec: &ExternalModelSpec, recorded: Vec<String>) -> Vec<String> {
    let mut stale: Vec<String> = recorded
        .into_iter()
        .filter(|old| !spec.files.iter().any(|file| file.path == old.as_str()))
        .filter(|old| {
            let safe = is_safe_relative_path(old) && old.split('/').next() != Some(STAGING_DIR) && !old.starts_with(COMPLETE_MARKER_PREFIX) && !old.starts_with(TOMBSTONE_PREFIX);
            if !safe {
                ms_log::runtime_log::log_warn(format!("{LOG_TAG} ignoring unsafe stale path in a staging record: id={} path={old:?}", spec.id));
            }
            safe
        })
        .collect();
    stale.sort_unstable();
    stale.dedup();
    stale
}

/// Files an older install of an `Exclusive` `spec` recorded that its current list does not name:
/// the union of the completion marker's list (whatever pin wrote it) and the staging records
/// `previous_marker.json` / `abandoned_files.json`, through [`stale_candidates`], minus every path
/// another spec of `related` lists at the same location. A delete removes them with the spec's own
/// files. Empty for a `Shared` directory: a file there that the spec no longer lists may belong to
/// a sibling, so it is never removed by name (the download's stale cleanup has the same rule).
///
/// Reads records only; worker threads only.
#[cfg(not(target_arch = "wasm32"))]
fn recorded_stale_files(side_models_root: &Path, spec: &ExternalModelSpec, related: &[&'static ExternalModelSpec]) -> Vec<String> {
    if spec.layout != DirLayout::Exclusive {
        return Vec::new();
    }
    let staging = spec.staging_dir(side_models_root);
    let mut recorded = read_json::<AbandonedFiles>(&staging.join(ABANDONED_FILES)).unwrap_or_default().paths;
    for marker in [spec.marker_path(side_models_root), staging.join(PREVIOUS_MARKER)] {
        if let Some(marker) = read_json::<Marker>(&marker) {
            recorded.extend(marker.files.into_iter().map(|file| file.path));
        }
    }
    let dir = spec.local_dir(side_models_root);
    let mut stale = stale_candidates(spec, recorded);
    stale.retain(|old| {
        let path = join_relative(&dir, old);
        !related.iter().any(|other| other.id != spec.id && other.files.iter().any(|file| join_relative(&other.local_dir(side_models_root), file.path) == path))
    });
    stale
}

/// Serializes `value` and replaces `target` with it through the owner recipe
/// (`ms_atomic_file::write_atomic`: hidden sibling temp `.{name}.{pid}.tmp` in `target`'s own
/// directory, contents fsynced, rename; the temp is removed on every failure). The parent must
/// exist. Identical bytes are kept as they are (only re-fsynced): every record here is read for
/// its contents only. Worker thread only.
#[cfg(not(target_arch = "wasm32"))]
fn write_json_atomically<T: Serialize>(target: &Path, value: &T) -> Result<(), ExternalModelError> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|err| ExternalModelError::InvalidSpec(format!("marker serialization failed: {err}")))?;
    ms_atomic_file::write_atomic(target, &bytes, ms_atomic_file::Durability::Contents).map_err(|err| io_error(target, err.into()))
}

#[cfg(not(target_arch = "wasm32"))]
fn log_failure(spec: &ExternalModelSpec, error: &ExternalModelError) {
    ms_log::runtime_log::log_error(format!("{LOG_TAG} download failed: id={} source={} error={error}", spec.id, source_label(spec)));
}

#[cfg(not(target_arch = "wasm32"))]
fn create_dir_all(path: &Path) -> Result<(), ExternalModelError> {
    std::fs::create_dir_all(path).map_err(|source| io_error(path, source))
}

#[cfg(not(target_arch = "wasm32"))]
fn remove_file_if_exists(path: &Path) -> Result<(), ExternalModelError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(io_error(path, source)),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn io_error(path: &Path, source: std::io::Error) -> ExternalModelError {
    ExternalModelError::Io { path: path.to_path_buf(), source }
}

/// Lowercase hex of a digest.
#[cfg(not(target_arch = "wasm32"))]
fn hex_lower(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

/// Identity of a spec as recorded in the completion and in-progress markers. Any change of
/// pin (source, file path, size, hash or archive) makes two markers unequal.
///
/// Byte compatibility: a Hugging Face spec of plain direct files serializes exactly as the
/// markers written before `Url` sources and zip members existed (`{id, repo_id, revision,
/// files: [{path, size, sha256}]}`, pretty-printed), because every newer field is omitted
/// when absent; existing installs therefore keep reading `Installed`.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Marker {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repo_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    files: Vec<MarkerFile>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct MarkerFile {
    path: String,
    size: u64,
    sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    archive: Option<MarkerArchive>,
}

/// The archive pin of a zip-member file inside a marker.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct MarkerArchive {
    path: String,
    size: u64,
    sha256: String,
    member: String,
}

/// Content of `abandoned_files.json`: catalog paths of discarded in-progress identities,
/// sorted and unique.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Default, Serialize, Deserialize)]
struct AbandonedFiles {
    paths: Vec<String>,
}

/// Content of a deletion tombstone. Only its existence is read: the identity and the time are
/// there for a person looking at the directory.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Serialize)]
struct Tombstone {
    deleted: Marker,
    /// Seconds since the Unix epoch; 0 when the clock is before it.
    deleted_at_unix_secs: u64,
}

impl Marker {
    fn for_spec(spec: &ExternalModelSpec) -> Self {
        let (repo_id, revision, url) = match spec.source {
            ExternalSource::HuggingFace { repo_id, revision, .. } => (Some(repo_id.to_owned()), Some(revision.to_owned()), None),
            ExternalSource::Url { base_url } => (None, None, Some(base_url.to_owned())),
            ExternalSource::GoogleDrive { file_id } => (None, None, Some(google_drive_url(file_id))),
        };
        Self {
            id: spec.id.to_owned(),
            repo_id,
            revision,
            url,
            files: spec
                .files
                .iter()
                .map(|file| MarkerFile {
                    path: file.path.to_owned(),
                    size: file.size,
                    sha256: file.sha256.to_owned(),
                    archive: match file.origin {
                        FileOrigin::Direct => None,
                        FileOrigin::ZipMember { archive, archive_size, archive_sha256, member } => Some(MarkerArchive {
                            path: archive.to_owned(),
                            size: archive_size,
                            sha256: archive_sha256.to_owned(),
                            member: member.to_owned(),
                        }),
                    },
                })
                .collect(),
        }
    }
}

/// Reads a marker or staging record; `None` when it is absent. An unreadable or malformed file
/// is logged and also reads as `None` ("not installed" / "nothing recorded"), which only ever
/// leads to a re-verify, never to trusting it.
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            ms_log::runtime_log::log_warn(format!("[external-models] could not read marker {}: {error}", path.display()));
            return None;
        }
    };
    match serde_json::from_slice(&bytes) {
        Ok(marker) => Some(marker),
        Err(error) => {
            ms_log::runtime_log::log_warn(format!("[external-models] malformed marker {}: {error}", path.display()));
            None
        }
    }
}

/// Length of a regular file, `None` when absent or not a file.
pub(super) fn file_len(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().filter(std::fs::Metadata::is_file).map(|metadata| metadata.len())
}

/// Staging path of `file`'s partial download: `<staging>/<remote path>.part` (the archive's
/// path for a zip member).
pub(super) fn part_path(staging: &Path, file: &ExternalFile) -> PathBuf {
    join_relative(staging, &format!("{}.part", file.remote_path()))
}

/// Joins a `/`-separated relative path component by component (platform separators).
pub(super) fn join_relative(base: &Path, relative: &str) -> PathBuf {
    relative.split('/').fold(base.to_path_buf(), |path, part| path.join(part))
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn is_lower_hex(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(not(target_arch = "wasm32"))]
/// A path component that cannot escape or re-root a join on any supported OS.
pub(crate) fn is_safe_component(part: &str) -> bool {
    !part.is_empty() && part != "." && part != ".." && !part.contains(['\\', ':', '\0'])
}

#[cfg(not(target_arch = "wasm32"))]
fn is_safe_relative_path(path: &str) -> bool {
    !path.starts_with('/') && path.split('/').all(is_safe_component)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
