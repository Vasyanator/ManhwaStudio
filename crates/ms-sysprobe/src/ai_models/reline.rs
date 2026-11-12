/*
File: crates/ms-sysprobe/src/ai_models/reline.rs

Purpose:
Reline upscaling models: the live public catalog, the files installed under the Reline root, an
explicit download of one catalog model and its delete. Native only.

Key items:
- `fetch_catalog()` + `RelineCatalogEntry`: the catalog read, with the built-in entries added.
- `installed_models()` + `RelineInstalled`, `find_installed()`: the local answer, no network.
- `merge_rows()` + `RelineRow`: catalog and installed files as one list, the one owner of that
  join; `find_catalog_entry()` and `entry_from_url()` pick the entry a run downloads.
- `model_runs_code_on_load()` + `RelineRow::runs_code_on_load()`: whether a checkpoint can execute
  code when the backend loads it, the one owner of that decision.
- `download_model()`: one model into the root; a `.tar.xz` / `.txz` yields its first checkpoint.
- `delete_model()`: one checkpoint and whatever is staged for it.
- `RelineError`: every failure of the catalog and of a download.

Notes:
- UNPINNED: the catalog is a third party's live list, so a model has no sha256 and no fixed size.
  The only check is the size the server announces (`Expected::Announced`); a size it never
  announces is `ms_download`'s refusal (`DownloadError::Http`, `.part` kept), never an unverified
  file. An unpinned size has a ceiling all the same (`MAX_MODEL_BYTES`): above it an announced body
  and an archive member are refused (`RelineError::TooLarge`). Trust: such a file is as trustworthy as that host. `.pth` / `.ckpt` are pickles, read by
  the backend's `reline` adapter through resselt's allow-listing unpickler (`torch.load` with a
  restricted `pickle_module`, no `weights_only`); `.pt` goes to `torch.jit.load` first, which that
  allow-list does not cover, so such a file can run code when loaded (`model_runs_code_on_load`; the
  flow that sends a run asks the user first); `.safetensors` holds data only. Nothing here reads a
  model.
- No token is ever sent, and a catalog URL must be `https`: the host is not ours, and a redirect
  back to `http` is refused by the fetcher.
- A catalog failure says nothing about the disk: the installed list needs no network, so a UI keeps
  showing it offline.
- Staging: `<root>/.staging/<lowercase stem>/` (`disk_usage::RELINE_STAGING_DIR`), one directory
  per model, gone once the model is published. Never `<root>/.download/`: that is the former Python
  downloader's, and `disk_usage` treats a file there as a removable leftover.
- Staged bytes belong to one source. The directory is keyed by the stem alone, so `source.url` in it
  records the canonical URL (`bind_staging`): another URL under the same name discards what is
  staged before any request, a complete archive included. Within one URL, `ms_download` binds the
  `.part` to the server's strong entity tag (`<part>.identity`): a changed tag restarts from zero,
  and without one a `.part` of an earlier run restarts too; only the retries of one run resume on a
  server that sends no tag. No hash exists to catch a splice afterwards, so these two are the check.
- Worker threads only; the file names of a remote catalog are hostile input (`safe_filename`).
*/

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use ms_download::busy::{BusyGuard, dest_key};
use ms_download::resumable::{AbortHandle, FetchError, FetchResponse, FetcherConfig, RangeFetcher, ResumableFetch, RetryPolicy, StreamEvent, UreqFetcher};
use ms_download::unpack::{ArchiveKind, ListError, UnpackError, WantedMember, list_members, stage_members, staging_path};
use ms_download::{DownloadError, Expected, FileEvent, FileRequest, RejectHtml, SmallRequest, fetch_small, fetch_verified};
use serde_json::Value;

use super::disk_usage::RELINE_STAGING_DIR;
use super::external::{BeforeDeleteHook, DeleteError, DeleteTarget, before_delete_hook, delete_error, refuse_symlinked_store, remove_dir_if_empty, run_before_delete};
use super::{ModelDownloadEvent, ModelDownloadPhase, progress_due, store_revision};

/// Log prefix of every line this module writes.
const LOG_TAG: &str = "[reline-models]";
/// The public model catalog: a JSON array of `{filename, name, url, size, …}`.
const CATALOG_URL: &str = "https://mdb.yor.ovh/v1/files";
/// `User-Agent` of the catalog read and of every model request; the host has served this agent
/// since the Python adapter was written.
const USER_AGENT: &str = "ManhwaStudio/Reline";
/// Largest accepted catalog body: a hostile or broken host must not fill the memory. About 800
/// times the real catalog.
const CATALOG_MAX_BYTES: u64 = 16 << 20;
/// Largest accepted model: an announced body and an extracted checkpoint alike. An unpinned host
/// decides these sizes, and the largest catalog model is far below this (the live catalog's `size`
/// tops out around 200 MiB, archives included), so anything near it is not a model.
const MAX_MODEL_BYTES: u64 = 8 << 30;
/// File name suffixes of a checkpoint, lowercase.
const MODEL_SUFFIXES: [&str; 4] = [".pt", ".pth", ".ckpt", ".safetensors"];
/// The one file extension resselt's `load_from_file` hands to `torch.jit.load`, outside its
/// allow-listing unpickler.
const CODE_ON_LOAD_EXTENSION: &str = "pt";
/// File name suffixes of an archive holding a checkpoint, lowercase.
const ARCHIVE_SUFFIXES: [&str; 2] = [".tar.xz", ".txz"];
/// The record, in a model's staging directory, of the URL its bytes came from (see the file header).
const SOURCE_RECORD: &str = "source.url";

/// A model the remote catalog does not publish.
struct ExtraModel {
    /// File name it is stored under.
    filename: &'static str,
    /// Page the user fetches it from by hand.
    source_page: &'static str,
}

/// Models listed without a direct URL: only a Google Drive folder exists, so a user places the
/// checkpoint in the root by hand and it is then found like any other.
const EXTRA_MODELS: [ExtraModel; 1] = [ExtraModel { filename: "2x_enhancr_da_smosr.pth", source_page: "https://drive.google.com/drive/u/2/folders/1dNMkUd4V8cnXAURHVPtAmWj0j5OZF8fV" }];

/// One model the catalog lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelineCatalogEntry {
    /// Name shown to the user: the file name without its model or archive suffix.
    pub name: String,
    /// File name of the download, already a safe single path component.
    pub filename: String,
    /// Direct download URL; `None` for a model only `source_page` offers.
    pub url: Option<String>,
    /// Page to fetch it from by hand, for a model without a `url`.
    pub source_page: Option<String>,
    /// Size of the download in bytes as the catalog states it: for display, nothing checks it.
    pub size: Option<u64>,
}

impl RelineCatalogEntry {
    /// What makes two entries the same model; also the stable part of a job key.
    #[must_use]
    pub fn key(&self) -> String {
        lookup_key(&self.filename)
    }
}

/// One checkpoint in the root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelineInstalled {
    /// File name without its suffix.
    pub name: String,
    /// Absolute path when `root` was: what the backend receives as `model_path`.
    pub path: PathBuf,
    /// Size on disk.
    pub bytes: u64,
}

impl From<&RelineInstalled> for RelineCatalogEntry {
    /// The entry of a file found in the root: no URL, it needs none to be found or deleted.
    fn from(installed: &RelineInstalled) -> Self {
        let filename = installed.path.file_name().and_then(std::ffi::OsStr::to_str).unwrap_or(&installed.name).to_owned();
        Self { name: installed.name.clone(), filename, url: None, source_page: None, size: Some(installed.bytes) }
    }
}

/// One line of a model list: what the catalog says, and the file when it is installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelineRow {
    /// The catalog's entry, or one built from the file for a model the catalog does not list.
    pub entry: RelineCatalogEntry,
    /// The checkpoint in the root, `None` while it is not downloaded.
    pub installed: Option<RelineInstalled>,
}

impl RelineRow {
    /// Whether this model can execute code when loaded, as far as the row knows: the installed
    /// file decides, else the file a download would publish. An archive's content is unknown until
    /// it is unpacked, so a row of an undownloaded archive says no and the installed file says yes.
    #[must_use]
    pub fn runs_code_on_load(&self) -> bool {
        match &self.installed {
            Some(file) => model_runs_code_on_load(&file.path),
            None => model_runs_code_on_load(&self.entry.filename),
        }
    }
}

/// Whether the checkpoint `path_or_name` (a path or a file name) can execute code on this computer
/// when the backend loads it: a `.pt` in any case. resselt picks its loader by the lowered
/// `os.path.splitext` extension and tries `torch.jit.load` on a `.pt` first, outside the allow-list
/// that covers `.pth` / `.ckpt`, and `Path::extension` reads the same extension (a hidden `.pt` has
/// none in both). Decide on the final file: an archive says nothing about what it holds. Pure.
#[must_use]
pub fn model_runs_code_on_load(path_or_name: impl AsRef<Path>) -> bool {
    path_or_name.as_ref().extension().is_some_and(|extension| extension.eq_ignore_ascii_case(CODE_ON_LOAD_EXTENSION))
}

/// Failure of [`fetch_catalog`] or [`download_model`]. `Display` is English diagnostic text for
/// logs; user-facing text is chosen by the UI layer from the variant.
#[derive(Debug, thiserror::Error)]
pub enum RelineError {
    /// The cancel flag was set; staged bytes are kept for a later resume.
    #[error("cancelled")]
    Cancelled,
    /// The catalog could not be read: offline, the host is down, or the body passed the cap. The
    /// installed models are unaffected.
    #[error("the Reline catalog could not be read: {0}")]
    CatalogUnavailable(#[source] DownloadError),
    /// The host answered, but not with the expected JSON array.
    #[error("the Reline catalog is malformed: {detail}")]
    CatalogMalformed { detail: String },
    /// The model has no direct URL; it can only be placed in the root by hand.
    #[error("Reline model '{name}' has no direct download")]
    NoDirectDownload { name: String, source_page: Option<String> },
    /// The URL is not `https`; no request was made.
    #[error("refusing a Reline model URL that is not https: {url}")]
    InsecureUrl { url: String },
    /// The file name is not a safe path component with a checkpoint or archive suffix; no request
    /// was made.
    #[error("unsupported Reline model file name: '{filename}'")]
    UnsupportedFilename { filename: String },
    /// A download or delete of this model is running in this process.
    #[error("Reline model '{name}' is busy")]
    Busy { name: String },
    /// The transfer failed; which staged bytes survive is stated per [`DownloadError`] variant. A
    /// size the server never announced is its `Http`, `.part` kept.
    #[error("the Reline model download failed: {0}")]
    Download(#[source] DownloadError),
    /// The downloaded archive is proven wrong (corrupt, truncated, or a member with an absolute or
    /// escaping path); it was deleted, so the next attempt downloads it again.
    #[error("the Reline archive {} is unusable: {detail}", archive.display())]
    ArchiveCorrupt { archive: PathBuf, detail: String },
    /// The downloaded archive holds no checkpoint; it was deleted.
    #[error("the Reline archive {} holds no supported checkpoint", archive.display())]
    NoCheckpoint { archive: PathBuf },
    /// Unpacking failed on this machine (disk full, no permission); the archive is kept.
    #[error("the Reline archive could not be unpacked: {0}")]
    Unpack(#[source] UnpackError),
    /// The body the server announced, or the checkpoint inside the archive, is above
    /// [`MAX_MODEL_BYTES`]. A refused archive is deleted; a refused body was never staged.
    #[error("Reline model '{name}' is {bytes} bytes, above the limit of {limit}")]
    TooLarge { name: String, bytes: u64, limit: u64 },
    /// Publishing the checkpoint failed.
    #[error("file operation failed on {}: {source}", path.display())]
    Io { path: PathBuf, source: std::io::Error },
}

/// The public catalog plus the built-in entries. No model-file access, so the answer says nothing
/// about what is installed. Blocking, worker threads only.
///
/// # Errors
/// [`RelineError::Cancelled`], [`RelineError::CatalogUnavailable`], [`RelineError::CatalogMalformed`].
pub fn fetch_catalog(cancel: &AtomicBool) -> Result<Vec<RelineCatalogEntry>, RelineError> {
    let fetcher = model_fetcher();
    fetch_catalog_with(&fetcher, &RetryPolicy::standard(), cancel)
}

/// The fetcher of every Reline request: the project's timeouts, this module's agent, no token.
fn model_fetcher() -> UreqFetcher {
    UreqFetcher::with_config(FetcherConfig { user_agent: Some(USER_AGENT.to_owned()), ..FetcherConfig::default() })
}

/// Core of [`fetch_catalog`] over an injected fetcher and retry schedule (tests).
fn fetch_catalog_with(fetcher: &dyn RangeFetcher, retry: &RetryPolicy<'_>, cancel: &AtomicBool) -> Result<Vec<RelineCatalogEntry>, RelineError> {
    let request = SmallRequest { url: CATALOG_URL, max_bytes: CATALOG_MAX_BYTES };
    let body = fetch_small(fetcher, retry, cancel, &request, LOG_TAG, "catalog").map_err(|error| match error {
        DownloadError::Cancelled => RelineError::Cancelled,
        other => {
            ms_log::runtime_log::log_warn(format!("{LOG_TAG} catalog read failed: {other}"));
            RelineError::CatalogUnavailable(other)
        }
    })?;
    let entries = parse_catalog(&body)?;
    ms_log::runtime_log::log_info(format!("{LOG_TAG} catalog read: entries={}", entries.len()));
    Ok(entries)
}

/// Parses a catalog body and appends the built-in entries it does not list. An element that is not
/// an object, or yields no safe file name, is skipped with a log line: one bad row must not hide the
/// others.
///
/// # Errors
/// [`RelineError::CatalogMalformed`] when `body` is not a JSON array.
fn parse_catalog(body: &[u8]) -> Result<Vec<RelineCatalogEntry>, RelineError> {
    let payload: Value = serde_json::from_slice(body).map_err(|error| RelineError::CatalogMalformed { detail: error.to_string() })?;
    let Value::Array(rows) = payload else {
        return Err(RelineError::CatalogMalformed { detail: "the answer is not a JSON array".to_owned() });
    };
    let mut entries: Vec<RelineCatalogEntry> = rows
        .iter()
        .filter_map(|row| {
            let entry = catalog_entry(row);
            if entry.is_none() {
                ms_log::runtime_log::log_warn(format!("{LOG_TAG} catalog row skipped: no safe file name: {row}"));
            }
            entry
        })
        .collect();
    let extras: Vec<RelineCatalogEntry> = EXTRA_MODELS
        .iter()
        .filter(|extra| !entries.iter().any(|entry| lookup_key(&entry.filename) == lookup_key(extra.filename)))
        .map(|extra| RelineCatalogEntry { name: storage_stem(extra.filename).to_owned(), filename: extra.filename.to_owned(), url: None, source_page: Some(extra.source_page.to_owned()), size: None })
        .collect();
    entries.extend(extras);
    Ok(entries)
}

/// One catalog row: its file name is `filename`, else the URL's last path segment, else `name`.
/// A URL stays as the host sent it, `http` included: [`download_model`] refuses it, and the row
/// remains useful as a name.
fn catalog_entry(row: &Value) -> Option<RelineCatalogEntry> {
    let text = |key: &str| row.get(key).and_then(Value::as_str).map(str::trim).filter(|value| !value.is_empty());
    let url = text("url");
    let filename = match text("filename") {
        Some(filename) => safe_filename(filename),
        None => match url {
            Some(url) => filename_from_url(url),
            None => text("name").and_then(safe_filename),
        },
    }?;
    Some(RelineCatalogEntry { name: storage_stem(&filename).to_owned(), url: url.map(str::to_owned), source_page: None, size: row.get("size").and_then(Value::as_u64), filename })
}

/// The last path segment of an URL, without its query or fragment, as a safe file name.
fn filename_from_url(url: &str) -> Option<String> {
    let without_query = url.split(['?', '#']).next()?;
    let (_scheme, rest) = without_query.split_once("://")?;
    let (_host, path) = rest.split_once('/')?;
    safe_filename(path)
}

/// The last path component of `filename` when that is usable as one file name in the root: no
/// separator of any platform, not `.` or `..`, no `:` (a Windows drive prefix would make `join`
/// leave the root, and `x:y` is an alternate data stream) and no control character. `None`
/// otherwise. Everything that names a path below the root goes through here.
fn safe_filename(filename: &str) -> Option<String> {
    let unified = filename.replace('\\', "/");
    let name = unified.rsplit('/').next()?.trim();
    let unusable = name.is_empty() || name == "." || name == ".." || name.chars().any(|character| character == ':' || character.is_control());
    (!unusable).then(|| name.to_owned())
}

/// Whether `name` ends in a checkpoint suffix.
fn has_model_suffix(name: &str) -> bool {
    let lowered = name.to_lowercase();
    MODEL_SUFFIXES.iter().any(|suffix| lowered.ends_with(suffix))
}

/// Whether `name` ends in an archive suffix.
fn has_archive_suffix(name: &str) -> bool {
    let lowered = name.to_lowercase();
    ARCHIVE_SUFFIXES.iter().any(|suffix| lowered.ends_with(suffix))
}

/// `name` without its model or archive suffix (the name a checkpoint is stored and found under), or
/// without its last extension when it has neither.
fn storage_stem(name: &str) -> &str {
    let lowered = name.to_ascii_lowercase();
    // ASCII lowercasing keeps every byte offset, and each suffix is ASCII: the cut is on a boundary.
    match ARCHIVE_SUFFIXES.iter().chain(&MODEL_SUFFIXES).find(|suffix| lowered.ends_with(**suffix)) {
        Some(suffix) => &name[..name.len().saturating_sub(suffix.len())],
        None => Path::new(name).file_stem().and_then(std::ffi::OsStr::to_str).unwrap_or(name),
    }
}

/// What makes two file names the same model: `x.tar.xz` publishes `x.pth`, and a host may differ
/// in case.
fn lookup_key(name: &str) -> String {
    storage_stem(name).to_lowercase()
}

/// The staging directory name of the model `filename`, which is also its identity for the busy
/// guard: `None` when the stem is empty or itself no safe component (`.pth`, `...pth`).
fn staging_key(filename: &str) -> Option<String> {
    let key = lookup_key(filename);
    (safe_filename(&key).as_deref() == Some(key.as_str())).then_some(key)
}

/// The busy id of the model `key` under `root`; different roots do not collide.
fn busy_key(root: &Path, key: &str) -> String {
    format!("reline:{}", dest_key(&root.join(key)))
}

/// The staging directory of the model `key`.
fn staging_dir(root: &Path, key: &str) -> PathBuf {
    root.join(RELINE_STAGING_DIR).join(key)
}

/// The form of `url` staged bytes are bound to: no surrounding space, no fragment (never sent), scheme
/// and authority lowercased. Path and query stay exact: they name the object, and a false difference
/// only costs a restart.
fn canonical_url(url: &str) -> String {
    let url = url.trim();
    let url = url.split('#').next().unwrap_or(url);
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let (authority, path) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
    format!("{}://{}{path}", scheme.to_ascii_lowercase(), authority.to_ascii_lowercase())
}

/// Makes `staging` the staging of `url`: a directory recording another source, or none, loses its
/// contents, because without a record nothing proves whose bytes they are. Runs before any staged
/// byte is used, and the record is on disk before the first new byte is staged.
///
/// # Errors
/// [`RelineError::Io`]: the old contents could not be removed, or the record not written. No
/// request is made then, so nothing is appended to bytes of another source.
fn bind_staging(staging: &Path, url: &str) -> Result<(), RelineError> {
    let source = canonical_url(url);
    let record = staging.join(SOURCE_RECORD);
    // An unreadable record is the same as none: it only ever leads to a restart.
    if std::fs::read_to_string(&record).is_ok_and(|recorded| recorded.trim() == source) {
        return Ok(());
    }
    match std::fs::remove_dir_all(staging) {
        Ok(()) => ms_log::runtime_log::log_warn(format!("{LOG_TAG} staged bytes of another source discarded: path={}", staging.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => return Err(RelineError::Io { path: staging.to_path_buf(), source }),
    }
    std::fs::create_dir_all(staging).map_err(|source| RelineError::Io { path: staging.to_path_buf(), source })?;
    ms_atomic_file::write_atomic(&record, source.as_bytes(), ms_atomic_file::Durability::Contents).map_err(|error| RelineError::Io { path: record.clone(), source: error.into() })
}

/// The checkpoints directly in `root`, a linked file included (the backend reads through it). The
/// staging directories are skipped by being directories, and an absent root is simply empty. A
/// root that cannot be listed reads as empty with a log line: this is a status view.
fn checkpoint_files(root: &Path) -> Vec<(PathBuf, u64)> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                ms_log::runtime_log::log_warn(format!("{LOG_TAG} cannot list the models: path={} error={error}", root.display()));
            }
            return Vec::new();
        }
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                ms_log::runtime_log::log_warn(format!("{LOG_TAG} cannot read a model entry: path={} error={error}", root.display()));
                continue;
            }
        };
        let path = entry.path();
        if !path.file_name().and_then(std::ffi::OsStr::to_str).is_some_and(has_model_suffix) {
            continue;
        }
        // `fs::metadata` follows a link: its target's kind and size are what the backend meets.
        match std::fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => files.push((path, metadata.len())),
            Ok(_) => {}
            Err(error) => ms_log::runtime_log::log_warn(format!("{LOG_TAG} cannot read a model file: path={} error={error}", path.display())),
        }
    }
    files
}

/// Every checkpoint in `root`, by name. Stat-only, no network; worker threads only.
#[must_use]
pub fn installed_models(root: &Path) -> Vec<RelineInstalled> {
    let mut models: Vec<RelineInstalled> = checkpoint_files(root)
        .into_iter()
        .filter_map(|(path, bytes)| {
            let name = path.file_name()?.to_str().map(|name| storage_stem(name).to_owned())?;
            Some(RelineInstalled { name, path, bytes })
        })
        .collect();
    models.sort_unstable_by_key(|model| (model.name.to_lowercase(), model.path.clone()));
    models
}

/// The checkpoint in `root` that is the model `name` (a file name, archive or checkpoint, or a bare
/// stem): the exact file, else one with the same [`lookup_key`]. `None` for a name that is not safe.
/// Stat-only; worker threads only.
#[must_use]
pub fn find_installed(root: &Path, name: &str) -> Option<PathBuf> {
    let safe = safe_filename(name)?;
    let direct = root.join(&safe);
    if has_model_suffix(&safe) && direct.is_file() {
        return Some(direct);
    }
    let wanted = lookup_key(&safe);
    checkpoint_files(root).into_iter().map(|(path, _)| path).find(|path| path.file_name().and_then(std::ffi::OsStr::to_str).is_some_and(|file| lookup_key(file) == wanted))
}

/// The catalog and the files in the root as one list sorted by name: a model the catalog lists
/// carries its file when installed, and a file the catalog does not list (a catalog that could not
/// be read is `&[]`, a model the user placed by hand) gets a row of its own, so an offline list
/// still shows everything usable. Pure.
#[must_use]
pub fn merge_rows(catalog: &[RelineCatalogEntry], installed: Vec<RelineInstalled>) -> Vec<RelineRow> {
    let mut rows: Vec<RelineRow> = catalog.iter().map(|entry| RelineRow { entry: entry.clone(), installed: None }).collect();
    for file in installed {
        let key = lookup_key(&file.name);
        match rows.iter_mut().find(|row| row.installed.is_none() && row.entry.key() == key) {
            Some(row) => row.installed = Some(file),
            None => rows.push(RelineRow { entry: RelineCatalogEntry::from(&file), installed: Some(file) }),
        }
    }
    rows.sort_by_key(|row| row.entry.name.to_lowercase());
    rows
}

/// The entry of `catalog` that is the model `name` (a file name or a bare stem). Pure.
#[must_use]
pub fn find_catalog_entry<'a>(catalog: &'a [RelineCatalogEntry], name: &str) -> Option<&'a RelineCatalogEntry> {
    let wanted = lookup_key(name.trim());
    catalog.iter().find(|entry| entry.key() == wanted)
}

/// An entry for a direct model `url` the user typed; `None` when the URL's last path segment is no
/// file name a model can be stored under. Pure: [`download_model`] applies the usual checks.
#[must_use]
pub fn entry_from_url(url: &str) -> Option<RelineCatalogEntry> {
    let url = url.trim();
    let filename = filename_from_url(url)?;
    Some(RelineCatalogEntry { name: storage_stem(&filename).to_owned(), filename, url: Some(url.to_owned()), source_page: None, size: None })
}

/// Makes the model `entry` present in `root` and returns its checkpoint; present already, it
/// returns at once and without a request.
///
/// A plain checkpoint streams to `<root>/<filename>`; an archive streams into the model's staging
/// directory, its first checkpoint member (archive order) is stored as `<stem><suffix>` and the
/// archive goes away. The transfer is `ms_download`'s: retry with capped backoff, `Range` resume
/// across runs, connect and read timeouts, cancel (the unpacking is a local pass without one:
/// the flag is read once, right before it). An HTML answer is refused. An archive already complete in staging
/// is unpacked without a request. Staged bytes of another URL are discarded first, and within one URL
/// a resume needs the server's strong entity tag to be unchanged (see the file header). Blocking,
/// worker threads only.
///
/// # Errors
/// [`RelineError`]: no request was made for `UnsupportedFilename`, `Busy`, `NoDirectDownload` and
/// `InsecureUrl`. `TooLarge` for what passes [`MAX_MODEL_BYTES`]. `Io` when staging cannot be bound
/// to the URL.
pub fn download_model(root: &Path, entry: &RelineCatalogEntry, cancel: &AtomicBool, progress: &mut dyn FnMut(&ModelDownloadEvent)) -> Result<PathBuf, RelineError> {
    let fetcher = model_fetcher();
    download_with(&fetcher, &RetryPolicy::standard(), root, entry, cancel, progress)
}

/// Refuses an answer that announces more than `limit` bytes before any of it is staged, and keeps
/// the size: `ResumableFetch` turns a refusal into an untyped permanent failure.
struct SizeCap<'a> {
    inner: &'a dyn RangeFetcher,
    limit: u64,
    refused: Cell<Option<u64>>,
}

impl RangeFetcher for SizeCap<'_> {
    fn fetch(&self, url: &str, offset: u64) -> Result<FetchResponse, FetchError> {
        let response = self.inner.fetch(url, offset)?;
        match response.total_len {
            Some(total) if total > self.limit => {
                self.refused.set(Some(total));
                Err(FetchError::Permanent { detail: format!("the server announced {total} bytes, above the limit of {}", self.limit), status: None })
            }
            _ => Ok(response),
        }
    }

    // An adapter forwards its inner fetcher's handle, so the cancel watch still reaches the socket.
    fn abort_handle(&self) -> Option<AbortHandle> {
        self.inner.abort_handle()
    }
}

/// Core of [`download_model`] over an injected fetcher and retry schedule (tests).
fn download_with(fetcher: &dyn RangeFetcher, retry: &RetryPolicy<'_>, root: &Path, entry: &RelineCatalogEntry, cancel: &AtomicBool, progress: &mut dyn FnMut(&ModelDownloadEvent)) -> Result<PathBuf, RelineError> {
    download_capped(fetcher, retry, root, entry, MAX_MODEL_BYTES, cancel, progress)
}

/// [`download_with`] under an explicit size `limit` (tests cannot serve 8 GiB).
fn download_capped(fetcher: &dyn RangeFetcher, retry: &RetryPolicy<'_>, root: &Path, entry: &RelineCatalogEntry, limit: u64, cancel: &AtomicBool, progress: &mut dyn FnMut(&ModelDownloadEvent)) -> Result<PathBuf, RelineError> {
    let unsupported = || RelineError::UnsupportedFilename { filename: entry.filename.clone() };
    let filename = safe_filename(&entry.filename).filter(|name| has_model_suffix(name) || has_archive_suffix(name)).ok_or_else(unsupported)?;
    let key = staging_key(&filename).ok_or_else(unsupported)?;
    let _guard = BusyGuard::try_acquire(&busy_key(root, &key)).map_err(|_busy| RelineError::Busy { name: entry.name.clone() })?;
    // `Expected::Announced` cannot verify an existing file and would replace it, so presence is
    // decided here, under the guard.
    if let Some(found) = find_installed(root, &filename) {
        return Ok(found);
    }
    let url = entry.url.as_deref().ok_or_else(|| RelineError::NoDirectDownload { name: entry.name.clone(), source_page: entry.source_page.clone() })?;
    if !is_https(url) {
        return Err(RelineError::InsecureUrl { url: url.to_owned() });
    }

    let capped = SizeCap { inner: fetcher, limit, refused: Cell::new(None) };
    let html_refused = RejectHtml(&capped);
    let context = format!("Reline model {filename}");
    let engine = ResumableFetch { fetcher: &html_refused, retry, cancel, log_tag: LOG_TAG, log_context: &context };
    let staging = staging_dir(root, &key);
    bind_staging(&staging, url)?;
    let part = staging.join(format!("{filename}.part"));
    let mut fetch = |dest: &Path| {
        fetch_file(&engine, url, &part, dest, &filename, progress).map_err(|error| match capped.refused.get() {
            Some(bytes) => RelineError::TooLarge { name: entry.name.clone(), bytes, limit },
            None => error,
        })
    };
    let published = if has_archive_suffix(&filename) {
        let archive = staging.join(&filename);
        let unpack = Unpack { root, archive: &archive, stem: storage_stem(&filename), staging: &staging, name: &entry.name, limit };
        match unpack_left_over(&unpack, cancel)? {
            Some(checkpoint) => checkpoint,
            None => {
                fetch(&archive)?;
                unpack_checkpoint(&unpack, cancel)?
            }
        }
    } else {
        let dest = root.join(&filename);
        fetch(&dest)?;
        dest
    };
    discard_staging(&staging, root);
    store_revision::bump();
    ms_log::runtime_log::log_info(format!("{LOG_TAG} model ready: name={} path={}", entry.name, published.display()));
    Ok(published)
}

/// Whether `url` is `https`, with something after the scheme.
fn is_https(url: &str) -> bool {
    const SCHEME: &str = "https://";
    url.get(..SCHEME.len()).is_some_and(|scheme| scheme.eq_ignore_ascii_case(SCHEME)) && url.len() > SCHEME.len()
}

/// Streams `url` to `dest` through `part`, with the size the server announces as the only check.
fn fetch_file(engine: &ResumableFetch<'_>, url: &str, part: &Path, dest: &Path, filename: &str, progress: &mut dyn FnMut(&ModelDownloadEvent)) -> Result<(), RelineError> {
    let mut last_reported: Option<(ModelDownloadPhase, u64)> = None;
    let mut report = |phase: ModelDownloadPhase, staged: u64, total: Option<u64>| {
        if progress_due(last_reported, phase, staged, total) {
            last_reported = Some((phase, staged));
            progress(&ModelDownloadEvent { file: filename.to_owned(), file_index: 0, file_count: 1, phase, staged, total });
        }
    };
    let mut on_event = |event: FileEvent| match event {
        FileEvent::Waiting => report(ModelDownloadPhase::WaitingForOtherDownload, 0, None),
        // Only the hash of an announced LFS sha256: the bytes were already reported as staged.
        FileEvent::Verifying { .. } => {}
        FileEvent::Stream(StreamEvent::Downloading { staged, total }) => report(ModelDownloadPhase::Downloading, staged, total),
        FileEvent::Stream(StreamEvent::Retrying { attempt, max_attempts, delay_secs, staged }) => report(ModelDownloadPhase::Retrying { attempt, max_attempts, delay_secs }, staged, None),
    };
    ms_log::runtime_log::log_info(format!("{LOG_TAG} download start: file={filename} url={url}"));
    let request = FileRequest { url, part, dest, expected: Expected::Announced };
    match fetch_verified(engine, &request, &mut on_event) {
        Ok(_size) => Ok(()),
        Err(DownloadError::Cancelled) => Err(RelineError::Cancelled),
        Err(error) => {
            ms_log::runtime_log::log_error(format!("{LOG_TAG} download failed: file={filename} error={error}"));
            Err(RelineError::Download(error))
        }
    }
}

/// One archive to unpack. `stem` is the safe stem of a validated file name.
struct Unpack<'a> {
    root: &'a Path,
    archive: &'a Path,
    stem: &'a str,
    staging: &'a Path,
    /// The model's name, for a refusal.
    name: &'a str,
    /// The size ceiling of the checkpoint.
    limit: u64,
}

/// An archive a crash left complete in staging, unpacked; `None` when there is none, or when it
/// proved wrong (then deleted), so that the caller downloads it. An archive only ever appears there
/// complete, and staged bytes are dropped only once proven wrong.
fn unpack_left_over(unpack: &Unpack<'_>, cancel: &AtomicBool) -> Result<Option<PathBuf>, RelineError> {
    if !unpack.archive.is_file() {
        return Ok(None);
    }
    match unpack_checkpoint(unpack, cancel) {
        Ok(checkpoint) => Ok(Some(checkpoint)),
        Err(error @ (RelineError::ArchiveCorrupt { .. } | RelineError::NoCheckpoint { .. })) => {
            ms_log::runtime_log::log_warn(format!("{LOG_TAG} a staged archive is unusable and is downloaded again: {error}"));
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Stores the first checkpoint member of the archive as `<root>/<stem><suffix>` and removes the
/// archive. An archive proven wrong, or whose checkpoint is above the limit, is removed too, so a
/// retry does not meet the same bytes. The suffix is one of [`MODEL_SUFFIXES`].
fn unpack_checkpoint(unpack: &Unpack<'_>, cancel: &AtomicBool) -> Result<PathBuf, RelineError> {
    let Unpack { root, archive, stem, staging, name, limit } = *unpack;
    let members = match list_members(archive, ArchiveKind::TarXz) {
        Ok(members) => members,
        Err(ListError::Read(error)) if !proves_archive_wrong(&error) => return Err(RelineError::Unpack(error)),
        Err(error) => {
            discard_archive(archive);
            return Err(RelineError::ArchiveCorrupt { archive: archive.to_path_buf(), detail: error.to_string() });
        }
    };
    let Some((member, size, suffix)) = members.iter().find_map(|(member, size)| checkpoint_suffix(member).map(|suffix| (member, *size, suffix))) else {
        discard_archive(archive);
        return Err(RelineError::NoCheckpoint { archive: archive.to_path_buf() });
    };
    // The tar header decides how many bytes the copy below writes, so this bounds the disk.
    if size > limit {
        discard_archive(archive);
        return Err(RelineError::TooLarge { name: name.to_owned(), bytes: size, limit });
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(RelineError::Cancelled);
    }
    let file_name = format!("{stem}{suffix}");
    // `<staging>/<name>.tmp` receives the bytes, so nothing half-written ever shows in the root.
    let staged_dest = staging.join(&file_name);
    if let Err(error) = stage_members(archive, ArchiveKind::TarXz, &[WantedMember { archive_path: member, dest: &staged_dest }]) {
        if proves_archive_wrong(&error) {
            discard_archive(archive);
            return Err(RelineError::ArchiveCorrupt { archive: archive.to_path_buf(), detail: error.to_string() });
        }
        return Err(RelineError::Unpack(error));
    }
    let target = root.join(&file_name);
    publish_member(&staging_path(&staged_dest), &target, root)?;
    discard_archive(archive);
    Ok(target)
}

/// The lowercase checkpoint suffix of the archive member `member`; `None` for anything else, a
/// hidden `.pth` included (it has a name, no stem).
fn checkpoint_suffix(member: &str) -> Option<&'static str> {
    let extension = Path::new(member).extension()?.to_str()?.to_lowercase();
    MODEL_SUFFIXES.iter().find(|suffix| suffix.strip_prefix('.') == Some(extension.as_str())).copied()
}

/// Whether `error` is about the archive's bytes, not about this machine.
fn proves_archive_wrong(error: &UnpackError) -> bool {
    match error {
        UnpackError::ZipRead { .. } | UnpackError::ZipEntry { .. } | UnpackError::ZstdOpen { .. } | UnpackError::TarRead { .. } | UnpackError::TarEntry { .. } | UnpackError::TarInvalidPath { .. } | UnpackError::MemberMissing { .. } => true,
        // `CopyMember` can be either, but `list_members` has just read the whole stream and its
        // integrity data, so here it is the disk.
        UnpackError::OpenArchive { .. } | UnpackError::CreateDir { .. } | UnpackError::CreateFile { .. } | UnpackError::CopyMember { .. } | UnpackError::SyncFile { .. } => false,
    }
}

/// Moves the fsynced `staged` file onto `target` and makes the rename durable.
fn publish_member(staged: &Path, target: &Path, root: &Path) -> Result<(), RelineError> {
    ms_atomic_file::rename_with_retry(staged, target).map_err(|source| RelineError::Io { path: target.to_path_buf(), source })?;
    ms_atomic_file::sync_directory(root).map_err(|error| RelineError::Io { path: root.to_path_buf(), source: error.into() })
}

/// Removes `archive`; a failure costs only disk space, the checkpoint or the error stands.
fn discard_archive(archive: &Path) {
    if let Err(error) = std::fs::remove_file(archive)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        ms_log::runtime_log::log_warn(format!("{LOG_TAG} cannot remove the archive: path={} error={error}", archive.display()));
    }
}

/// Removes one model's finished staging directory, and the shared one once it is empty. Failures
/// are logged: the model is installed, this is only disk space, and `delete_model` retries it.
fn discard_staging(staging: &Path, root: &Path) {
    if let Err(error) = std::fs::remove_dir_all(staging)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        ms_log::runtime_log::log_warn(format!("{LOG_TAG} cannot remove the staging directory: path={} error={error}", staging.display()));
    }
    remove_dir_if_empty(&root.join(RELINE_STAGING_DIR));
}

/// Deletes the checkpoint `path`, which must be directly in `root`, and whatever is staged for that
/// model. Idempotent: an absent model is success, and no hook runs for it.
///
/// Order: the checks (nothing touched); the model's busy guard, shared with a download; the link
/// check (`root` and the staging directory; a checkpoint that is itself a link is removed as a
/// link); the before-delete hook; the file; its staging. Blocking, worker threads only; bumps
/// `store_revision` when something went.
///
/// # Errors
/// [`DeleteError::InvalidSpec`] for a path that is not a checkpoint directly in `root`,
/// [`DeleteError::Busy`], [`DeleteError::Symlinked`], [`DeleteError::Unload`]; `InUse` / `Io` for a
/// file that stayed.
pub fn delete_model(root: &Path, path: &Path) -> Result<(), DeleteError> {
    delete_with(root, path, before_delete_hook())
}

/// Core of [`delete_model`] over an explicit hook (tests).
fn delete_with(root: &Path, path: &Path, hook: Option<BeforeDeleteHook>) -> Result<(), DeleteError> {
    let refused = || DeleteError::InvalidSpec(format!("not a Reline checkpoint of {}: {}", root.display(), path.display()));
    let name = path.file_name().and_then(std::ffi::OsStr::to_str).ok_or_else(refused)?;
    if path.parent() != Some(root) || safe_filename(name).as_deref() != Some(name) || !has_model_suffix(name) {
        return Err(refused());
    }
    let key = staging_key(name).ok_or_else(refused)?;
    let _guard = BusyGuard::try_acquire(&busy_key(root, &key)).map_err(|_busy| DeleteError::Busy { id: "reline" })?;
    refuse_symlinked_store(root, &Path::new(RELINE_STAGING_DIR).join(&key))?;
    let staging = staging_dir(root, &key);
    let file_absent = matches!(std::fs::symlink_metadata(path), Err(error) if error.kind() == std::io::ErrorKind::NotFound);
    if file_absent && !staging.exists() {
        return Ok(());
    }
    run_before_delete(hook, &DeleteTarget::Reline(path))?;
    let removed = match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(delete_error(path, error)),
        _ => Ok(()),
    };
    if removed.is_ok() {
        discard_staging(&staging, root);
    }
    store_revision::bump();
    match &removed {
        Ok(()) => ms_log::runtime_log::log_info(format!("{LOG_TAG} model deleted: path={}", path.display())),
        Err(error) => ms_log::runtime_log::log_error(format!("{LOG_TAG} delete failed: {error}")),
    }
    removed
}

#[cfg(test)]
mod tests;
