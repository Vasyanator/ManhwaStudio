/*
File: crates/ms-watermark/src/store/sums.rs

Purpose:
The binary regression-sums file `sums-N.bin` of on-disk format 1: encode, decode with full
validation, and its SHA-256.

Layout (little-endian):
- magic `b"MSWMSUM\0"` (8 bytes), then u32 version = 1, u32 h, u32 w, u32 groups (24 bytes);
- per group, `Sy` then `Sxy`, each `h·w·3` f64 (row-major `y, x, c`).

Notes:
The expected length is exact (`24 + groups·2·h·w·3·8`), computed with checked arithmetic. The
decoder checks, in order: length, checksum, header, finiteness of every value.
*/

use sha2::{Digest, Sha256};

use crate::geometry::Frame;
use crate::library::BgGroup;
use crate::store::CorruptReason;

/// File magic.
const MAGIC: &[u8; 8] = b"MSWMSUM\0";
/// Layout version written after the magic.
const VERSION: u32 = 1;
/// Header size: magic + four u32.
const HEADER_LEN: u64 = 24;

/// The two regression arrays of one group, as read from disk.
pub(crate) struct GroupSums {
    /// Σ (O − bg).
    pub(crate) sy: Vec<f64>,
    /// Σ (O − bg)·bg.
    pub(crate) sxy: Vec<f64>,
}

/// Encodes the sums of `groups` for `frame`.
///
/// # Errors
/// `None` only when the group count does not fit the u32 header field (unreachable for a
/// library that fits in memory).
pub(crate) fn encode(frame: Frame, groups: &[BgGroup]) -> Option<Vec<u8>> {
    let count = u32::try_from(groups.len()).ok()?;
    let values: usize = groups.iter().map(|group| group.sy.len() + group.sxy.len()).sum();
    let mut out = Vec::with_capacity(24 + values * 8);
    out.extend_from_slice(MAGIC);
    for field in [VERSION, frame.h, frame.w, count] {
        out.extend_from_slice(&field.to_le_bytes());
    }
    for group in groups {
        for value in group.sy.iter().chain(&group.sxy) {
            out.extend_from_slice(&value.to_le_bytes());
        }
    }
    Some(out)
}

/// Lowercase hex SHA-256 of `bytes`.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    Sha256::digest(bytes).iter().flat_map(|&byte| [DIGITS[usize::from(byte >> 4)], DIGITS[usize::from(byte & 0x0f)]]).map(char::from).collect()
}

/// Decodes and validates a sums file for a library of `frame` with `groups` groups whose
/// document records the checksum `sha256`.
///
/// # Errors
/// `SumsLength` (wrong size, or a size that overflows), `SumsChecksum`, `SumsHeader` (magic,
/// version, h or w), `GroupCountMismatch` (header group count), `NonFinite`.
pub(crate) fn decode(bytes: &[u8], frame: Frame, groups: usize, sha256: &str) -> Result<Vec<GroupSums>, CorruptReason> {
    let found = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let per_array = frame.value_count().and_then(|count| u64::try_from(count).ok());
    let expected = per_array
        .and_then(|per_array| u64::try_from(groups).ok()?.checked_mul(2)?.checked_mul(per_array)?.checked_mul(8)?.checked_add(HEADER_LEN))
        .ok_or(CorruptReason::SumsLength { expected: u64::MAX, found })?;
    if found != expected {
        return Err(CorruptReason::SumsLength { expected, found });
    }
    if sha256_hex(bytes) != sha256 {
        return Err(CorruptReason::SumsChecksum);
    }
    let (header, body) = bytes.split_at(24);
    let (words, _) = header[8..].as_chunks::<4>();
    let [version, h, w, count] = [0, 1, 2, 3].map(|index| u32::from_le_bytes(words[index]));
    if &header[..8] != MAGIC || version != VERSION || h != frame.h || w != frame.w {
        return Err(CorruptReason::SumsHeader);
    }
    if u64::from(count) != u64::try_from(groups).unwrap_or(u64::MAX) {
        return Err(CorruptReason::GroupCountMismatch);
    }
    let (cells, _) = body.as_chunks::<8>();
    let values: Vec<f64> = cells.iter().map(|cell| f64::from_le_bytes(*cell)).collect();
    if !values.iter().all(|value| value.is_finite()) {
        return Err(CorruptReason::NonFinite);
    }
    // The length check above makes `values` exactly `groups · 2 · per_array` long, so the
    // chunking below yields `groups` whole (Sy, Sxy) pairs.
    let array_len = values.len().checked_div(groups.saturating_mul(2)).unwrap_or(0);
    if array_len == 0 {
        return Ok(Vec::new());
    }
    Ok(values.chunks_exact(array_len * 2).map(|pair| GroupSums { sy: pair[..array_len].to_vec(), sxy: pair[array_len..].to_vec() }).collect())
}
