/*
File: crates/ms-download/src/unpack/tar_guard.rs

Purpose:
The size cap on tar extension headers. The `tar` crate reads the body of a GNU long-name (`L`),
GNU long-link (`K`) or PAX local-extensions (`x`) entry into memory whole, with no limit, before
it yields the member those headers describe; a hostile archive could announce gigabytes there.
`TarExtensionGuard` is a pass-through `Read` placed between the decompressor and `tar::Archive`
that follows the tar block structure in lockstep with the `tar` crate and fails the read of a
header block announcing such a body above `TAR_EXTENSION_MAX_BYTES`, before any of the body is
read.

Key items:
- `TAR_EXTENSION_MAX_BYTES`: the cap.
- `TarExtensionTooLarge` / `TarExtensionKind`: the typed failure, carried inside the
  `std::io::Error` the `tar` crate passes on (`UnpackError::tar_extension_too_large` reads it).
- `TarExtensionGuard`: the observing reader.

Implementation notes:
- Lockstep, not a second pass: the `tar` crate (non-raw `entries`, zeros not ignored, 0.4.46)
  reads a header block, then for a sparse GNU member its extension blocks, then exactly the
  member's data rounded up to 512 bytes, and nothing beyond what it needs; so every byte the
  guard sees is classified by the same rules, using the crate's own header types
  (`Header::entry_size`, `as_gnu` / `as_ustar`, `GnuExtSparseHeader::is_extended`,
  `PaxExtensions`). A PAX `size` record overrides the size of the next non-extension member, as
  in the crate, so the guard buffers a PAX body (already capped) to read it.
- A header the guard cannot parse (bad size field, overflow) makes it stop observing
  (`PassThrough`): the `tar` crate fails on that header itself. The first all-zero header block
  (end of archive) ends observation too.
*/

use std::io::Read;

use tar::{GnuExtSparseHeader, Header, PaxExtensions};

/// Largest body of a GNU long-name / long-link or PAX local-extensions tar entry the archive
/// readers accept: 4 MiB. Such a body is read into memory whole by the `tar` crate; real ones
/// are a path (at most a few KiB) or a few PAX records, so the cap only stops a hostile archive.
pub const TAR_EXTENSION_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// Size of one tar block.
const BLOCK: usize = 512;

/// Which tar extension header was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TarExtensionKind {
    /// GNU long name (`L`).
    GnuLongName,
    /// GNU long link target (`K`).
    GnuLongLink,
    /// PAX local extended header (`x`).
    PaxLocal,
}

impl std::fmt::Display for TarExtensionKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::GnuLongName => "GNU long-name",
            Self::GnuLongLink => "GNU long-link",
            Self::PaxLocal => "PAX extended",
        })
    }
}

/// A tar extension header announced a body above [`TAR_EXTENSION_MAX_BYTES`]. Permanent: it is a
/// property of the archive's bytes, so retrying the same archive cannot succeed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("tar {kind} header announces {size} bytes, above the limit of {limit} bytes")]
pub struct TarExtensionTooLarge {
    /// The kind of extension header.
    pub kind: TarExtensionKind,
    /// The body size its header announced.
    pub size: u64,
    /// The limit it exceeded.
    pub limit: u64,
}

/// What the next bytes of the stream are.
#[derive(Debug)]
enum Position {
    /// A header block, `filled` bytes of it in `block`.
    Header,
    /// A GNU sparse extension block; `data` bytes of member data follow the last one.
    SparseExtension { data: u64 },
    /// Member data with its padding: `remaining` bytes. `pax` collects a PAX body, `pax_left`
    /// bytes of it still to come.
    Data { remaining: u64, pax: Option<Vec<u8>>, pax_left: u64 },
    /// End of archive, or a header the guard cannot follow: nothing more is checked.
    PassThrough,
}

/// The observing reader; see the file header. `limit` is [`TAR_EXTENSION_MAX_BYTES`] in
/// production.
pub(super) struct TarExtensionGuard<R> {
    inner: R,
    limit: u64,
    block: [u8; BLOCK],
    filled: usize,
    position: Position,
    /// Body of the last consumed PAX `x` header, applied to the next member as in the `tar` crate.
    pending_pax: Option<Vec<u8>>,
}

impl<R: Read> TarExtensionGuard<R> {
    /// Wraps `inner`, the decompressed tar stream, refusing extension bodies above `limit` bytes.
    pub(super) fn new(inner: R, limit: u64) -> Self {
        Self { inner, limit, block: [0; BLOCK], filled: 0, position: Position::Header, pending_pax: None }
    }

    /// Classifies `bytes`, the next bytes of the stream in order.
    fn observe(&mut self, mut bytes: &[u8]) -> Result<(), TarExtensionTooLarge> {
        while !bytes.is_empty() {
            match &mut self.position {
                Position::PassThrough => return Ok(()),
                Position::Header | Position::SparseExtension { .. } => {
                    let take = (BLOCK - self.filled).min(bytes.len());
                    self.block[self.filled..self.filled + take].copy_from_slice(&bytes[..take]);
                    self.filled += take;
                    bytes = &bytes[take..];
                    if self.filled == BLOCK {
                        self.filled = 0;
                        self.block_complete()?;
                    }
                }
                Position::Data { remaining, pax, pax_left } => {
                    let take_u64 = u64::try_from(bytes.len()).unwrap_or(u64::MAX).min(*remaining);
                    // `take_u64 <= bytes.len()`, so the conversion back cannot fail.
                    let take = usize::try_from(take_u64).unwrap_or(bytes.len());
                    if let Some(body) = pax.as_mut() {
                        let body_take_u64 = (*pax_left).min(take_u64);
                        // `body_take_u64 <= take`, as above.
                        let body_take = usize::try_from(body_take_u64).unwrap_or(take);
                        body.extend_from_slice(&bytes[..body_take]);
                        *pax_left -= body_take_u64;
                    }
                    *remaining -= take_u64;
                    bytes = &bytes[take..];
                    if *remaining == 0 {
                        self.data_complete();
                    }
                }
            }
        }
        Ok(())
    }

    /// A full block is in `self.block`: a header, or a sparse extension block.
    fn block_complete(&mut self) -> Result<(), TarExtensionTooLarge> {
        if let Position::SparseExtension { data } = self.position {
            let mut extension = GnuExtSparseHeader::new();
            extension.as_mut_bytes().copy_from_slice(&self.block);
            if !extension.is_extended() {
                self.start_data(data, None);
            }
            return Ok(());
        }
        if self.block.iter().all(|byte| *byte == 0) {
            self.position = Position::PassThrough;
            return Ok(());
        }
        let header = Header::from_byte_slice(&self.block);
        let entry_type = header.entry_type();
        let recognized = header.as_gnu().is_some() || header.as_ustar().is_some();
        let kind = if entry_type.is_gnu_longname() {
            Some(TarExtensionKind::GnuLongName)
        } else if entry_type.is_gnu_longlink() {
            Some(TarExtensionKind::GnuLongLink)
        } else if entry_type.is_pax_local_extensions() {
            Some(TarExtensionKind::PaxLocal)
        } else {
            None
        };
        let Ok(mut size) = header.entry_size() else {
            self.position = Position::PassThrough;
            return Ok(());
        };
        // Only a recognized header of these three kinds is read into memory by the `tar` crate;
        // every other entry is yielded, and the pending PAX records end with it.
        let consumed = kind.filter(|_| recognized);
        if consumed.is_none() {
            let is_extension_header = kind.is_some() || entry_type.is_pax_global_extensions();
            if let Some(pax) = self.pending_pax.take().filter(|_| !is_extension_header)
                && let Some(pax_size) = pax_size(&pax)
            {
                size = pax_size;
            }
        }
        if let Some(kind) = consumed
            && size > self.limit
        {
            return Err(TarExtensionTooLarge { kind, size, limit: self.limit });
        }
        let Some(padded) = size.checked_add(511).map(|value| value & !511) else {
            self.position = Position::PassThrough;
            return Ok(());
        };
        if consumed.is_none() && entry_type.is_gnu_sparse() && header.as_gnu().is_some_and(tar::GnuHeader::is_extended) {
            self.position = Position::SparseExtension { data: padded };
            return Ok(());
        }
        // A PAX body is at most `limit` bytes here, so collecting it is bounded.
        let pax = (consumed == Some(TarExtensionKind::PaxLocal)).then(|| (Vec::new(), size));
        self.start_data(padded, pax);
        Ok(())
    }

    /// Enters the data of a member: `padded` bytes, `pax` = (empty body, body length) for a PAX body.
    fn start_data(&mut self, padded: u64, pax: Option<(Vec<u8>, u64)>) {
        let (pax, pax_left) = pax.map_or((None, 0), |(body, len)| (Some(body), len));
        self.position = Position::Data { remaining: padded, pax, pax_left };
        if padded == 0 {
            self.data_complete();
        }
    }

    /// The current member's data ended: a collected PAX body becomes the pending one.
    fn data_complete(&mut self) {
        if let Position::Data { pax: Some(body), .. } = std::mem::replace(&mut self.position, Position::Header) {
            self.pending_pax = Some(body);
        }
    }
}

/// The `size` record of a PAX body, by the `tar` crate's own rule: the first `size` key decides,
/// and a malformed record before it or an unparsable value means none.
fn pax_size(body: &[u8]) -> Option<u64> {
    for extension in PaxExtensions::new(body) {
        let extension = extension.ok()?;
        if extension.key() != Ok("size") {
            continue;
        }
        return extension.value().ok()?.parse::<u64>().ok();
    }
    None
}

impl<R: Read> Read for TarExtensionGuard<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.observe(&buf[..read]).map_err(|refused| std::io::Error::new(std::io::ErrorKind::InvalidData, refused))?;
        Ok(read)
    }
}
