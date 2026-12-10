/*
File: crates/ms-watermark/src/store/format.rs

Purpose:
The `template.json` document of on-disk format 1: its serde shape, the conversions between it
and a `Library`, and the validation of a read document (everything except the sums file,
which `sums.rs` checks).

Notes:
The document is the commit point of a template folder (see `store/mod.rs`). `format` is read
first, from an untyped value, so a newer format is reported as `UnsupportedFormat` rather
than as a parse error. Unknown extra fields are ignored. File names inside the document are
checked against the exact names this format writes, so a document can never point outside
its folder.
*/

use serde::{Deserialize, Serialize};

use crate::geometry::{Frame, PageKey};
use crate::library::{BgGroup, Library, LibraryConstants, RefKind, RefRecord, validate_frame};
use crate::store::CorruptReason;
use crate::store::sums::GroupSums;

/// The format number this build reads and writes.
pub(crate) const FORMAT: u32 = 1;

/// `template.json`, format 1.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Document {
    /// Always [`FORMAT`].
    pub(crate) format: u32,
    /// The template id, equal to the folder name.
    pub(crate) id: String,
    /// User-visible name (trimmed, non-empty).
    pub(crate) name: String,
    /// Bumped by every committed change.
    pub(crate) revision: u64,
    /// Template window size.
    pub(crate) frame: FrameDoc,
    /// The library's offer semantics.
    pub(crate) constants: ConstantsDoc,
    /// The sums file and its checksum.
    pub(crate) sums: SumsDoc,
    /// Groups in creation order (the arrays live in the sums file).
    pub(crate) groups: Vec<GroupDoc>,
    /// Accepted copies in acceptance order.
    pub(crate) refs: Vec<RefDoc>,
}

/// `frame`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct FrameDoc {
    /// Width.
    pub(crate) w: u32,
    /// Height.
    pub(crate) h: u32,
}

/// `constants`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct ConstantsDoc {
    /// See `LibraryConstants::bg_tol`.
    pub(crate) bg_tol: f64,
    /// See `LibraryConstants::n_cap`.
    pub(crate) n_cap: u32,
    /// See `LibraryConstants::min_bg_spread`.
    pub(crate) min_bg_spread: f64,
    /// See `LibraryConstants::same_pos`.
    pub(crate) same_pos: u32,
}

/// `sums`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SumsDoc {
    /// File name inside the folder (`sums-N.bin`).
    pub(crate) file: String,
    /// Lowercase hex SHA-256 of that file.
    pub(crate) sha256: String,
}

/// One `groups` entry.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct GroupDoc {
    /// Running-mean background.
    pub(crate) bg: [f64; 3],
    /// Copy count.
    pub(crate) n: u32,
    /// Σ bg.
    pub(crate) sx: [f64; 3],
    /// Σ bg².
    pub(crate) sxx: [f64; 3],
}

/// `kind` of a ref.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum KindDoc {
    /// `"pick"`.
    Pick,
    /// `"auto"`.
    Auto,
}

/// One `refs` entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RefDoc {
    /// Opaque chapter key.
    pub(crate) chapter: String,
    /// Page position.
    pub(crate) page: u32,
    /// Window origin x.
    pub(crate) x: u32,
    /// Window origin y.
    pub(crate) y: u32,
    /// How the copy was found.
    pub(crate) kind: KindDoc,
    /// Background the copy was offered with.
    pub(crate) bg: [f64; 3],
    /// Group index.
    pub(crate) group: u32,
    /// Window file, `refs/NNNNN.png`.
    pub(crate) file: String,
}

/// The window file name of ref `index`: `refs/` + the zero-padded index + `.png`.
pub(crate) fn ref_file_name(index: usize) -> String {
    format!("refs/{index:05}.png")
}

/// The sums file name of a revision.
pub(crate) fn sums_file_name(revision: u64) -> String {
    format!("sums-{revision}.bin")
}

/// Whether `name` has the shape of a sums file name (`sums-<digits>.bin`).
pub(crate) fn is_sums_file_name(name: &str) -> bool {
    name.strip_prefix("sums-").and_then(|rest| rest.strip_suffix(".bin")).is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Parses document bytes: `format` first, then the format-1 shape.
///
/// # Errors
/// `Err(Ok(found))` for a well-formed `format` other than [`FORMAT`];
/// `Err(Err(CorruptReason::Json))` for anything unparsable.
pub(crate) fn parse(bytes: &[u8]) -> Result<Document, Result<u32, CorruptReason>> {
    let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|err| Err(CorruptReason::Json(err.to_string())))?;
    let format = value.get("format").and_then(serde_json::Value::as_u64).ok_or_else(|| Err(CorruptReason::Json("missing or non-integer `format`".to_owned())))?;
    let format = u32::try_from(format).map_err(|_| Err(CorruptReason::Json(format!("`format` {format} is out of range"))))?;
    if format != FORMAT {
        return Err(Ok(format));
    }
    serde_json::from_value(value).map_err(|err| Err(CorruptReason::Json(err.to_string())))
}

/// Validates every document-level invariant against the folder name `folder`.
///
/// # Errors
/// `BadId`, `FrameOutOfRange`, `NonFinite`, `GroupCountMismatch` (a group without copies or
/// whose `n` differs from its ref count), `RefGroupOutOfRange`, `Json` (a file name this
/// format never writes).
pub(crate) fn validate(doc: &Document, folder: &str) -> Result<(), CorruptReason> {
    if doc.id != folder {
        return Err(CorruptReason::BadId);
    }
    if validate_frame(frame_of(doc)).is_err() {
        return Err(CorruptReason::FrameOutOfRange);
    }
    if !doc.constants.bg_tol.is_finite() || !doc.constants.min_bg_spread.is_finite() {
        return Err(CorruptReason::NonFinite);
    }
    let constants = LibraryConstants { bg_tol: doc.constants.bg_tol, n_cap: doc.constants.n_cap, min_bg_spread: doc.constants.min_bg_spread, same_pos: doc.constants.same_pos };
    if !constants.is_valid() {
        return Err(CorruptReason::BadConstants);
    }
    if !is_sums_file_name(&doc.sums.file) {
        return Err(CorruptReason::Json(format!("sums file name `{}` is not `sums-<revision>.bin`", doc.sums.file)));
    }
    if !doc.groups.iter().all(|group| all_finite(group.bg) && all_finite(group.sx) && all_finite(group.sxx)) {
        return Err(CorruptReason::NonFinite);
    }
    let mut counts = vec![0u64; doc.groups.len()];
    for (index, record) in doc.refs.iter().enumerate() {
        let group = usize::try_from(record.group).ok().filter(|&group| group < counts.len()).ok_or(CorruptReason::RefGroupOutOfRange { r#ref: index })?;
        counts[group] += 1;
        if !all_finite(record.bg) {
            return Err(CorruptReason::NonFinite);
        }
        let expected = ref_file_name(index);
        if record.file != expected {
            return Err(CorruptReason::Json(format!("reference {index} names file `{}`, expected `{expected}`", record.file)));
        }
    }
    if doc.groups.iter().zip(&counts).any(|(group, &count)| group.n == 0 || u64::from(group.n) != count) {
        return Err(CorruptReason::GroupCountMismatch);
    }
    Ok(())
}

/// The library of a validated document and its decoded sums (one `GroupSums` per group).
pub(crate) fn library_of(doc: &Document, sums: Vec<GroupSums>) -> Library {
    let groups = doc.groups.iter().zip(sums).map(|(group, sums)| BgGroup { bg: group.bg, n: group.n, sx: group.sx, sxx: group.sxx, sy: sums.sy, sxy: sums.sxy }).collect();
    let refs = doc
        .refs
        .iter()
        .map(|record| RefRecord {
            key: PageKey { chapter: record.chapter.clone(), page: record.page },
            x: record.x,
            y: record.y,
            kind: match record.kind {
                KindDoc::Pick => RefKind::Pick,
                KindDoc::Auto => RefKind::Auto,
            },
            bg: record.bg,
            group: record.group,
            file: Some(record.file.clone()),
            window: None,
        })
        .collect();
    let constants = LibraryConstants { bg_tol: doc.constants.bg_tol, n_cap: doc.constants.n_cap, min_bg_spread: doc.constants.min_bg_spread, same_pos: doc.constants.same_pos };
    Library::from_parts(frame_of(doc), constants, groups, refs)
}

/// The document of `library` (refs named by their index), without touching any file.
pub(crate) fn document_of(id: &str, name: &str, revision: u64, library: &Library, sums: SumsDoc) -> Document {
    let constants = library.constants();
    let frame = library.frame();
    Document {
        format: FORMAT,
        id: id.to_owned(),
        name: name.to_owned(),
        revision,
        frame: FrameDoc { w: frame.w, h: frame.h },
        constants: ConstantsDoc { bg_tol: constants.bg_tol, n_cap: constants.n_cap, min_bg_spread: constants.min_bg_spread, same_pos: constants.same_pos },
        sums,
        groups: library.groups().iter().map(|group| GroupDoc { bg: group.bg(), n: group.n(), sx: group.sx(), sxx: group.sxx() }).collect(),
        refs: library
            .refs()
            .iter()
            .enumerate()
            .map(|(index, record)| RefDoc {
                chapter: record.key.chapter.clone(),
                page: record.key.page,
                x: record.x,
                y: record.y,
                kind: match record.kind {
                    RefKind::Pick => KindDoc::Pick,
                    RefKind::Auto => KindDoc::Auto,
                },
                bg: record.bg,
                group: record.group,
                file: ref_file_name(index),
            })
            .collect(),
    }
}

/// The frame of a document.
pub(crate) fn frame_of(doc: &Document) -> Frame {
    Frame { w: doc.frame.w, h: doc.frame.h }
}

/// Whether every value is finite.
fn all_finite(values: [f64; 3]) -> bool {
    values.iter().all(|value| value.is_finite())
}
