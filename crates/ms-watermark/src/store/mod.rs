/*
File: crates/ms-watermark/src/store/mod.rs

Purpose:
`TemplateStore`, the one owner of the on-disk watermark templates under a caller-given root
(`ms_config::watermark_templates_dir()` in the app): list, load, create, save an extended
library, rename and delete, with typed errors.

Main responsibilities:
- On-disk format 1, one folder per template, `<root>/<id>/`:
  `template.json` (THE commit point, written last; `format.rs`), `sums-N.bin` (`sums.rs`),
  `refs/NNNNN.png` (raw windows, append-only, named by ref index), `preview_mark.png` /
  `preview_alpha.png` (derived, regenerated on every save, ignored when broken).
- Write order of a save: new ref PNGs, `sums-{rev+1}.bin`, previews, `template.json` with
  `revision + 1` (atomic, durable), then the old sums file is removed best effort.
- Create writes into `<root>/.staging-<uuid>/` and renames it to `<root>/<id>/`; delete renames
  to `<root>/.trash-<uuid>/` and removes that. `list` sweeps staging / trash folders and
  unreferenced sums files older than `STALE_AGE`.
- Optimistic concurrency: `save_library` and `rename` re-read `template.json` and refuse a
  revision other than the caller's.

Notes:
- `m` / `a` are never stored: a loaded library rebuilds them with `Library::template`. Every
  stored library yields a template (create and save refuse one that does not).
- A corrupt `template.json` or sums file is never overwritten: `save_library` / `rename` refuse
  it, `list` shows it as `ListEntry::Broken`, only `delete` removes it.
- Blocking file I/O: call from a worker thread, never the GUI thread. Nothing is logged here.
*/

mod format;
mod sums;

use std::fmt;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use image::{ImageBuffer, ImageFormat, PixelWithColorType};
use ms_atomic_file::{AtomicWriteError, Durability, is_temp_artifact, rename_with_retry, sync_directory, write_atomic};
use uuid::Uuid;

use crate::geometry::{Frame, PickBackground};
use crate::library::{Library, LibraryError};
use crate::preview::render_previews;
use crate::template::TemplateError;

use format::{Document, SumsDoc};

/// The commit-point document of a template folder.
const DOCUMENT_FILE: &str = "template.json";
/// The mark preview file.
const PREVIEW_MARK_FILE: &str = "preview_mark.png";
/// The opacity preview file.
const PREVIEW_ALPHA_FILE: &str = "preview_alpha.png";
/// The folder of the reference windows.
const REFS_DIR: &str = "refs";
/// Prefix of a create's staging folder.
const STAGING_PREFIX: &str = ".staging-";
/// Prefix of a delete's trash folder.
const TRASH_PREFIX: &str = ".trash-";
/// Age after which `list` removes staging / trash folders and unreferenced sums files. A live
/// create, save or delete of another process finishes in seconds; one hour keeps any running
/// operation safe from the sweep (step-2 plan, no measurement).
const STALE_AGE: Duration = Duration::from_hours(1);
/// Longest accepted template name in characters. Not from a measurement: it keeps a name a
/// list row can show.
const MAX_NAME_CHARS: usize = 200;

/// A template id: a v4 UUID in simple form (32 lowercase hex digits), also the folder name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TemplateId(String);

impl TemplateId {
    /// Parses an id: exactly 32 lowercase hex digits (so it is always a safe folder name).
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        (text.len() == 32 && text.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))).then(|| Self(text.to_owned()))
    }

    /// The id text (the folder name).
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// A fresh random id.
    fn generate() -> Self {
        Self(Uuid::new_v4().simple().to_string())
    }
}

impl fmt::Display for TemplateId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What the list shows of one template, and what every mutation returns.
#[derive(Debug, Clone, PartialEq)]
pub struct TemplateSummary {
    /// Template id.
    pub id: TemplateId,
    /// User-visible name.
    pub name: String,
    /// Committed revision (the `expected_revision` of the next mutation).
    pub revision: u64,
    /// Template window size.
    pub frame: Frame,
    /// Number of accepted copies.
    pub copies: usize,
    /// Groups in creation order.
    pub groups: Vec<GroupSummary>,
    /// The mark preview PNG when the file exists (it may still be unreadable: ignore it then).
    pub preview_mark: Option<PathBuf>,
    /// The opacity preview PNG when the file exists (same caveat).
    pub preview_alpha: Option<PathBuf>,
    /// Files a committed save could not remove (the replaced sums file). The commit
    /// succeeded; the caller logs them, and `list` sweeps them later.
    pub stale_files: Vec<PathBuf>,
}

/// One group of a [`TemplateSummary`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GroupSummary {
    /// Running-mean background.
    pub bg: [f64; 3],
    /// Copy count.
    pub n: u32,
    /// Background side of `bg`.
    pub side: PickBackground,
}

/// One folder of the store as `list` sees it.
#[derive(Debug)]
pub enum ListEntry {
    /// A readable template.
    Ok(TemplateSummary),
    /// A template folder that cannot be read; only `delete` touches it.
    Broken {
        /// The folder name (a valid template id).
        folder: String,
        /// Why it cannot be read.
        error: StoreError,
    },
}

/// A loaded template: its summary and its library (refs carry file names, no windows).
#[derive(Debug, Clone)]
pub struct StoredTemplate {
    /// The summary (`stale_files` empty).
    pub summary: TemplateSummary,
    /// The library, ready to be grown and saved back with `save_library`.
    pub library: Library,
}

/// Why a store operation failed.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// A file-system operation failed (read, create, rename, remove).
    #[error("file operation on {} failed: {source}", path.display())]
    Io {
        /// The path involved.
        path: PathBuf,
        /// The OS error.
        source: std::io::Error,
    },
    /// An atomic file write failed.
    #[error("cannot write {}: {source}", path.display())]
    Write {
        /// The file being written.
        path: PathBuf,
        /// The write failure.
        source: AtomicWriteError,
    },
    /// A stored file is damaged; it is left untouched.
    #[error("{} is damaged: {reason}", path.display())]
    Corrupt {
        /// The damaged file (`template.json` or the sums file).
        path: PathBuf,
        /// What is wrong.
        reason: CorruptReason,
    },
    /// `template.json` declares a format this build does not read (a newer program wrote it).
    #[error("{} has format {found}, this program reads format 1", path.display())]
    UnsupportedFormat {
        /// The document.
        path: PathBuf,
        /// The declared format.
        found: u32,
    },
    /// No template folder has this id.
    #[error("watermark template {id} does not exist")]
    NotFound {
        /// The id asked for.
        id: String,
    },
    /// The template changed since the caller read it (another save or rename committed).
    #[error("the watermark template changed meanwhile (expected revision {expected}, found {found})")]
    RevisionConflict {
        /// The revision the caller read.
        expected: u64,
        /// The committed revision on disk.
        found: u64,
    },
    /// The name is empty after trimming, longer than 200 characters or holds a control
    /// character.
    #[error("invalid template name")]
    InvalidName,
    /// A PNG could not be encoded.
    #[error("cannot encode PNG {}: {source}", path.display())]
    Png {
        /// The file being written.
        path: PathBuf,
        /// The encoder error.
        source: image::ImageError,
    },
    /// A ref of the library has neither its window in memory nor a stored file this save may
    /// keep: a library loaded from a store can only be saved back into it with
    /// [`TemplateStore::save_library`], never `create`d as a new template.
    #[error("reference {} of the library has no window to write (a loaded template can only be saved back into its own folder)", r#ref)]
    MissingRefWindow {
        /// Index of the ref (into `Library::refs`).
        r#ref: usize,
    },
    /// The library cannot be stored in this template (e.g. a different frame).
    #[error("invalid template library: {0}")]
    Library(#[from] LibraryError),
    /// The library yields no template, so it is not stored.
    #[error("the template cannot be computed: {0}")]
    Template(#[from] TemplateError),
}

/// What is wrong with a damaged file.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CorruptReason {
    /// Not a format-1 document (parse error, wrong shape, a file name this format never
    /// writes).
    #[error("invalid document: {0}")]
    Json(String),
    /// The sums file has the wrong size.
    #[error("sums file is {found} bytes, expected {expected}")]
    SumsLength {
        /// Size the document implies (`u64::MAX` when it overflows).
        expected: u64,
        /// Actual size.
        found: u64,
    },
    /// The sums file header (magic, version or frame) does not match.
    #[error("sums file header does not match the document")]
    SumsHeader,
    /// The sums file does not match the document's checksum.
    #[error("sums file checksum mismatch")]
    SumsChecksum,
    /// A stored number is NaN or infinite.
    #[error("a stored number is not finite")]
    NonFinite,
    /// Group counts disagree (document vs sums header, or a group's `n` vs its refs).
    #[error("group counts are inconsistent")]
    GroupCountMismatch,
    /// A reference names a group that does not exist.
    #[error("reference {} names a missing group", .r#ref)]
    RefGroupOutOfRange {
        /// Index of the reference.
        r#ref: usize,
    },
    /// The frame has a zero side or exceeds `MAX_FRAME_SIDE`.
    #[error("frame is out of range")]
    FrameOutOfRange,
    /// The document's id differs from its folder name.
    #[error("document id does not match its folder")]
    BadId,
    /// The stored offer semantics are out of range (`LibraryConstants::is_valid`).
    #[error("library constants are out of range")]
    BadConstants,
}

/// The template store under one root folder. Holds no state beyond the path: every call reads
/// the disk afresh, so several instances (or processes) may share a root.
#[derive(Debug, Clone)]
pub struct TemplateStore {
    /// The root folder (created on the first `create`).
    root: PathBuf,
}

/// A read and fully validated template folder.
struct Loaded {
    /// The document.
    doc: Document,
    /// Its library.
    library: Library,
}

impl TemplateStore {
    /// A store over `root`. Nothing is touched until the first call.
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Lists every template folder, sorted by folder name: those with a valid `template.json`
    /// as [`ListEntry::Ok`], the others as [`ListEntry::Broken`]. Only the document is read and
    /// validated (the summary needs nothing else); the sums file and the library are checked
    /// by `load`, so a template whose sums file is damaged lists as `Ok` and fails on `load`
    /// with `Corrupt`. A missing root is an empty list. Entries that are not template folders (other names, temp artefacts) are skipped.
    /// As a side effect, staging / trash folders and unreferenced sums files older than one
    /// hour are removed (best effort: a failed removal is retried by the next `list`).
    ///
    /// # Errors
    /// [`StoreError::Io`] when the root exists but cannot be read.
    pub fn list(&self) -> Result<Vec<ListEntry>, StoreError> {
        self.list_at(SystemTime::now())
    }

    /// [`TemplateStore::list`] with the sweep's notion of "now" injected (tests age artefacts
    /// this way instead of touching file times).
    fn list_at(&self, now: SystemTime) -> Result<Vec<ListEntry>, StoreError> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => return Err(StoreError::Io { path: self.root.clone(), source }),
        };
        let mut listed = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|source| StoreError::Io { path: self.root.clone(), source })?;
            let path = entry.path();
            // A non-UTF-8 name is never one of ours.
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue };
            if name.starts_with(STAGING_PREFIX) || name.starts_with(TRASH_PREFIX) {
                if is_older_than(&path, now, STALE_AGE) {
                    // Best effort: a folder that cannot be removed now stays hidden and is
                    // retried by the next list; nothing references it.
                    fs::remove_dir_all(&path).ok();
                }
                continue;
            }
            if is_temp_artifact(&path) || !path.is_dir() {
                continue;
            }
            let Some(id) = TemplateId::parse(&name) else { continue };
            match self.read_document(&id) {
                Ok(doc) => {
                    sweep_unreferenced_sums(&path, &doc.sums.file, now);
                    listed.push((name, ListEntry::Ok(self.summary_of(&doc, Vec::new()))));
                }
                Err(error) => listed.push((name.clone(), ListEntry::Broken { folder: name, error })),
            }
        }
        listed.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(listed.into_iter().map(|(_, entry)| entry).collect())
    }

    /// Loads one template (document and sums fully validated; ref windows stay on disk).
    ///
    /// # Errors
    /// [`StoreError::NotFound`] without a folder; [`StoreError::Io`] when a file cannot be
    /// read; [`StoreError::UnsupportedFormat`]; [`StoreError::Corrupt`] for a damaged document
    /// or sums file.
    pub fn load(&self, id: &TemplateId) -> Result<StoredTemplate, StoreError> {
        let loaded = self.read(id)?;
        let summary = self.summary_of(&loaded.doc, Vec::new());
        Ok(StoredTemplate { summary, library: loaded.library })
    }

    /// Stores `library` as a new template named `name` (trimmed) at revision 1. Every ref of
    /// `library` must hold its window in memory (a library built in this session).
    ///
    /// # Errors
    /// [`StoreError::InvalidName`]; [`StoreError::Template`] when the library yields no
    /// template; [`StoreError::MissingRefWindow`] when a ref has no window in memory (a library
    /// loaded from a store: save it back with `save_library`); [`StoreError::Io`] /
    /// [`StoreError::Write`] / [`StoreError::Png`] on I/O. On failure nothing is
    /// listed (the staging folder is removed, or swept later), except a failed fsync of the
    /// root after the rename: that `Write` error names the new folder, which then exists but
    /// may not survive a power loss.
    pub fn create(&self, name: &str, library: &Library) -> Result<TemplateSummary, StoreError> {
        let name = normalize_name(name)?;
        // Refuse before touching the disk.
        library.template()?;
        if let Some(index) = library.refs().iter().position(|record| record.window().is_none()) {
            return Err(StoreError::MissingRefWindow { r#ref: index });
        }
        let id = TemplateId::generate();
        fs::create_dir_all(&self.root).map_err(|source| StoreError::Io { path: self.root.clone(), source })?;
        let staging = self.root.join(format!("{STAGING_PREFIX}{}", Uuid::new_v4().simple()));
        fs::create_dir(&staging).map_err(|source| StoreError::Io { path: staging.clone(), source })?;
        let target = self.folder(&id);
        let written = write_folder(&staging, id.as_str(), &name, 1, library, RefWrites::All, Durability::Contents).and_then(|doc| {
            sync_directory(&staging).map_err(|source| StoreError::Write { path: staging.clone(), source })?;
            rename_with_retry(&staging, &target).map_err(|source| StoreError::Io { path: target.clone(), source })?;
            Ok(doc)
        });
        let doc = match written {
            Ok(doc) => doc,
            Err(err) => {
                // Best effort: a leftover staging folder is never listed and is swept by a
                // later `list`; the original error is what the caller needs.
                fs::remove_dir_all(&staging).ok();
                return Err(err);
            }
        };
        sync_directory(&self.root).map_err(|source| StoreError::Write { path: target.clone(), source })?;
        Ok(self.summary_of(&doc, Vec::new()))
    }

    /// Saves `library` (loaded from this template, then grown) as the next revision. Refs
    /// without a file are written; refs with one must keep their stored name. After a
    /// successful save, `load` again before the next extension.
    ///
    /// # Errors
    /// [`StoreError::RevisionConflict`] when the committed revision is not
    /// `expected_revision`; [`StoreError::Library`] (`FrameMismatch`) for a library of another
    /// frame; [`StoreError::Template`] when it yields no template; the errors of `load` (a
    /// damaged template is never overwritten); [`StoreError::MissingRefWindow`] for a new ref
    /// without its window; I/O errors as `create`. On every error the
    /// committed template is unchanged.
    pub fn save_library(&self, id: &TemplateId, expected_revision: u64, library: &Library) -> Result<TemplateSummary, StoreError> {
        let current = self.read(id)?;
        check_revision(&current.doc, expected_revision)?;
        let stored_frame = format::frame_of(&current.doc);
        if library.frame() != stored_frame {
            return Err(LibraryError::FrameMismatch { expected: stored_frame, got: library.frame() }.into());
        }
        let folder = self.folder(id);
        let revision = next_revision(&current.doc)?;
        let doc = write_folder(&folder, id.as_str(), &current.doc.name, revision, library, RefWrites::Missing, Durability::ContentsAndDirectory)?;
        let mut stale_files = Vec::new();
        if current.doc.sums.file != doc.sums.file {
            let old = folder.join(&current.doc.sums.file);
            if fs::remove_file(&old).is_err() {
                stale_files.push(old);
            }
        }
        Ok(self.summary_of(&doc, stale_files))
    }

    /// Renames a template (name trimmed); the revision moves on.
    ///
    /// # Errors
    /// [`StoreError::InvalidName`], [`StoreError::RevisionConflict`], the errors of `load`
    /// (a damaged template is never rewritten), [`StoreError::Write`].
    pub fn rename(&self, id: &TemplateId, expected_revision: u64, name: &str) -> Result<TemplateSummary, StoreError> {
        let name = normalize_name(name)?;
        let current = self.read(id)?;
        check_revision(&current.doc, expected_revision)?;
        let mut doc = current.doc;
        doc.revision = next_revision(&doc)?;
        doc.name = name;
        let path = self.folder(id).join(DOCUMENT_FILE);
        write_atomic(&path, &document_bytes(&doc, &path)?, Durability::ContentsAndDirectory).map_err(|source| StoreError::Write { path, source })?;
        Ok(self.summary_of(&doc, Vec::new()))
    }

    /// Deletes a template folder, readable or broken: it is renamed into a trash folder (so it
    /// disappears atomically), the root is fsynced (so the removal survives a power loss, as
    /// `create`'s rename does), and the trash folder is removed. A trash folder that cannot be
    /// removed now is swept by a later `list`.
    ///
    /// # Errors
    /// [`StoreError::NotFound`] without a folder; [`StoreError::Io`] when the rename fails
    /// (nothing changed); [`StoreError::Write`] naming the root when its fsync fails: the
    /// template is then no longer listed, but its removal may not survive a power loss.
    pub fn delete(&self, id: &TemplateId) -> Result<(), StoreError> {
        let folder = self.folder(id);
        if !folder.is_dir() {
            return Err(StoreError::NotFound { id: id.to_string() });
        }
        let trash = self.root.join(format!("{TRASH_PREFIX}{}", Uuid::new_v4().simple()));
        rename_with_retry(&folder, &trash).map_err(|source| StoreError::Io { path: folder.clone(), source })?;
        let synced = sync_directory(&self.root).map_err(|source| StoreError::Write { path: self.root.clone(), source });
        // Best effort: the template is already gone from the list; a trash folder that cannot
        // be removed now is swept by a later `list`.
        fs::remove_dir_all(&trash).ok();
        synced
    }

    /// The folder of a template.
    fn folder(&self, id: &TemplateId) -> PathBuf {
        self.root.join(id.as_str())
    }

    /// Reads and fully validates one template folder.
    fn read(&self, id: &TemplateId) -> Result<Loaded, StoreError> {
        let doc = self.read_document(id)?;
        let folder = self.folder(id);
        let sums_path = folder.join(&doc.sums.file);
        let sums_bytes = fs::read(&sums_path).map_err(|source| StoreError::Io { path: sums_path.clone(), source })?;
        let sums = sums::decode(&sums_bytes, format::frame_of(&doc), doc.groups.len(), &doc.sums.sha256).map_err(|reason| StoreError::Corrupt { path: sums_path, reason })?;
        let library = format::library_of(&doc, sums);
        Ok(Loaded { doc, library })
    }

    /// Reads and validates one template's `template.json` only (no sums file).
    fn read_document(&self, id: &TemplateId) -> Result<Document, StoreError> {
        let folder = self.folder(id);
        if !folder.is_dir() {
            return Err(StoreError::NotFound { id: id.to_string() });
        }
        let doc_path = folder.join(DOCUMENT_FILE);
        let bytes = fs::read(&doc_path).map_err(|source| StoreError::Io { path: doc_path.clone(), source })?;
        let doc = match format::parse(&bytes) {
            Ok(doc) => doc,
            Err(Ok(found)) => return Err(StoreError::UnsupportedFormat { path: doc_path, found }),
            Err(Err(reason)) => return Err(StoreError::Corrupt { path: doc_path, reason }),
        };
        format::validate(&doc, id.as_str()).map_err(|reason| StoreError::Corrupt { path: doc_path.clone(), reason })?;
        Ok(doc)
    }

    /// The summary of a committed, validated document.
    fn summary_of(&self, doc: &Document, stale_files: Vec<PathBuf>) -> TemplateSummary {
        let folder = self.root.join(&doc.id);
        let existing = |file: &str| Some(folder.join(file)).filter(|path| path.is_file());
        TemplateSummary {
            // The document's id was validated against (or generated as) a `TemplateId`.
            id: TemplateId(doc.id.clone()),
            name: doc.name.clone(),
            revision: doc.revision,
            frame: format::frame_of(doc),
            copies: doc.refs.len(),
            groups: doc.groups.iter().map(|group| GroupSummary { bg: group.bg, n: group.n, side: PickBackground::from_background(group.bg) }).collect(),
            preview_mark: existing(PREVIEW_MARK_FILE),
            preview_alpha: existing(PREVIEW_ALPHA_FILE),
            stale_files,
        }
    }
}

/// Which ref windows a folder write stores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefWrites {
    /// Every ref (a new folder).
    All,
    /// Only refs without a stored file (an extension of a stored library).
    Missing,
}

/// Writes a template folder's files in the commit order: ref PNGs, sums, previews, then
/// `template.json` (with `doc_durability`). Returns the committed document.
fn write_folder(folder: &Path, id: &str, name: &str, revision: u64, library: &Library, refs: RefWrites, doc_durability: Durability) -> Result<Document, StoreError> {
    let template = library.template()?;
    let refs_dir = folder.join(REFS_DIR);
    fs::create_dir_all(&refs_dir).map_err(|source| StoreError::Io { path: refs_dir.clone(), source })?;
    let mut wrote_refs = false;
    for (index, record) in library.refs().iter().enumerate() {
        let file = format::ref_file_name(index);
        let path = folder.join(&file);
        match (&record.file, refs) {
            (Some(stored), RefWrites::Missing) => {
                if *stored != file {
                    return Err(invalid_input(&path, &format!("reference {index} is stored as `{stored}`, expected `{file}`")));
                }
            }
            (Some(_) | None, RefWrites::All) | (None, RefWrites::Missing) => {
                let window = record.window().ok_or(StoreError::MissingRefWindow { r#ref: index })?;
                write_png(&path, window)?;
                wrote_refs = true;
            }
        }
    }
    if wrote_refs {
        sync_directory(&refs_dir).map_err(|source| StoreError::Write { path: refs_dir.clone(), source })?;
    }

    let sums_file = format::sums_file_name(revision);
    let sums_path = folder.join(&sums_file);
    let sums_bytes = sums::encode(library.frame(), library.groups()).ok_or_else(|| invalid_input(&sums_path, "too many groups for the sums header"))?;
    write_atomic(&sums_path, &sums_bytes, Durability::Contents).map_err(|source| StoreError::Write { path: sums_path.clone(), source })?;

    let previews = render_previews(&template);
    write_png(&folder.join(PREVIEW_MARK_FILE), &previews.mark_on_grey)?;
    write_png(&folder.join(PREVIEW_ALPHA_FILE), &previews.alpha)?;

    let doc = format::document_of(id, name, revision, library, SumsDoc { file: sums_file, sha256: sums::sha256_hex(&sums_bytes) });
    let doc_path = folder.join(DOCUMENT_FILE);
    write_atomic(&doc_path, &document_bytes(&doc, &doc_path)?, doc_durability).map_err(|source| StoreError::Write { path: doc_path, source })?;
    Ok(doc)
}

/// Encodes an image as PNG and writes it atomically (contents fsynced).
fn write_png<P: PixelWithColorType<Subpixel = u8>>(path: &Path, image: &ImageBuffer<P, Vec<u8>>) -> Result<(), StoreError> {
    let mut bytes = Vec::new();
    image.write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png).map_err(|source| StoreError::Png { path: path.to_path_buf(), source })?;
    write_atomic(path, &bytes, Durability::Contents).map_err(|source| StoreError::Write { path: path.to_path_buf(), source })
}

/// The pretty-printed JSON of a document.
fn document_bytes(doc: &Document, path: &Path) -> Result<Vec<u8>, StoreError> {
    serde_json::to_vec_pretty(doc).map_err(|err| invalid_input(path, &format!("cannot serialize the document: {err}")))
}

/// An `Io` error of kind `InvalidInput` (a caller-side invariant broken, not an OS failure).
fn invalid_input(path: &Path, message: &str) -> StoreError {
    StoreError::Io { path: path.to_path_buf(), source: std::io::Error::new(std::io::ErrorKind::InvalidInput, message.to_owned()) }
}

/// Refuses a stale caller revision.
fn check_revision(doc: &Document, expected: u64) -> Result<(), StoreError> {
    if doc.revision == expected { Ok(()) } else { Err(StoreError::RevisionConflict { expected, found: doc.revision }) }
}

/// The revision after `doc`'s.
fn next_revision(doc: &Document) -> Result<u64, StoreError> {
    // A u64 revision cannot be exhausted by saves; an overflowing document is a conflict
    // rather than a wrap-around to an older number.
    doc.revision.checked_add(1).ok_or(StoreError::RevisionConflict { expected: doc.revision, found: doc.revision })
}

/// Trims a name and checks it (non-empty, at most `MAX_NAME_CHARS`, no control characters).
fn normalize_name(name: &str) -> Result<String, StoreError> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS || name.chars().any(char::is_control) {
        return Err(StoreError::InvalidName);
    }
    Ok(name.to_owned())
}

/// Whether `path` was last modified more than `age` before `now` (false when unknown).
fn is_older_than(path: &Path, now: SystemTime, age: Duration) -> bool {
    fs::metadata(path).and_then(|meta| meta.modified()).ok().and_then(|modified| now.duration_since(modified).ok()).is_some_and(|elapsed| elapsed > age)
}

/// Removes `sums-*.bin` files of `folder` other than `referenced` that are older than
/// `STALE_AGE` (younger ones may belong to another process's save in progress). Best effort.
fn sweep_unreferenced_sums(folder: &Path, referenced: &str, now: SystemTime) {
    // Best effort throughout: an unreadable folder or entry is simply not swept this time.
    let Ok(entries) = fs::read_dir(folder) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name != referenced && format::is_sums_file_name(name) && is_older_than(&entry.path(), now, STALE_AGE) {
            // Best effort: a file that cannot be removed now is retried by the next list.
            fs::remove_file(entry.path()).ok();
        }
    }
}

#[cfg(test)]
mod tests;
