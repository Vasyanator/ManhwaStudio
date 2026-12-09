/*
File: crates/ms-page-ops/src/page_decode.rs

Purpose:
The one decode entry for page-sized images (source pages, clean overlays, page-sized layer
rasters, stitch sources). It applies the page limits of `ms_raster::page_limits` to the `image`
crate explicitly, instead of the crate's default 512 MiB `max_alloc`, which refuses an RGBA page
above ~134 M pixels that the stitch engine is allowed to write.

Key items:
- `page_decode_limits()`: the `image::Limits` every page decode runs under.
- `page_decoder()`: header-first entry over any `ImageReader` — reads the header, refuses an
  oversized page with `PageDecodeError::TooLarge` BEFORE any pixel allocation, then returns the
  decoder with the page limits installed (callers that need ICC / EXIF orientation use it).
- `open_page_image()` / `decode_page_image()`: the path and in-memory forms, drop-in
  replacements for `image::open` / `image::load_from_memory` (same format selection).
- `PageDecodeError`: typed failure; `TooLarge` carries the rejected size for the caller's
  localized message (`project.page.decode_too_large_error`, formatted in `ms-project`).
- Re-exports of the owner's numbers (`MAX_PAGE_SIDE_PX`, `MAX_PAGE_PIXELS`, `check_page_size`,
  `PageSizeError`) for crates above that do not depend on `ms-raster` directly.

Notes:
GUI-free and i18n-free; no logging (callers log with their own context). A zero-sized header is
not refused here (no codec produces one in practice, and the callers' empty-image handling stays
as it was).
*/

use std::io::{BufRead, Cursor, Seek};
use std::path::Path;

use image::{DynamicImage, ImageDecoder, ImageReader, Limits};

pub use ms_raster::page_limits::{MAX_PAGE_PIXELS, MAX_PAGE_SIDE_PX, PageSizeError, check_page_size};

/// Bytes per pixel the decode budget allows for: RGBA with 16-bit channels, the widest
/// non-float page format a source can carry.
const DECODE_BYTES_PER_PIXEL: u64 = 8;

/// Why a page-sized image could not be decoded.
#[derive(Debug, thiserror::Error)]
pub enum PageDecodeError {
    /// The file could not be opened or its format probed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The header names a size outside the page limits; nothing was allocated for pixels.
    #[error("image exceeds the page limits: {0}")]
    TooLarge(PageSizeError),
    /// The format is unsupported or the data is corrupt (the `image` crate's own error).
    #[error(transparent)]
    Image(#[from] image::ImageError),
}

impl PageDecodeError {
    /// The rejected size when this is [`PageDecodeError::TooLarge`], `None` otherwise.
    #[must_use]
    pub fn too_large(&self) -> Option<PageSizeError> {
        match self {
            Self::TooLarge(size) => Some(*size),
            Self::Io(_) | Self::Image(_) => None,
        }
    }
}

/// The decoder limits of every page decode: both side limits are [`MAX_PAGE_SIDE_PX`] and the
/// allocation budget is [`MAX_PAGE_PIXELS`] times 8 bytes (RGBA16 at the largest page).
#[must_use]
pub fn page_decode_limits() -> Limits {
    // `Limits` is `#[non_exhaustive]`: start from the default and set every field.
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_PAGE_SIDE_PX);
    limits.max_image_height = Some(MAX_PAGE_SIDE_PX);
    limits.max_alloc = Some(MAX_PAGE_PIXELS * DECODE_BYTES_PER_PIXEL);
    limits
}

/// Turns `reader` (its format already chosen by the caller) into a decoder for a page.
///
/// Reads only the header, checks its size with [`check_page_size`], then reserves the output
/// buffer against [`page_decode_limits`] and installs the remaining budget on the decoder —
/// exactly what `ImageReader::decode` does with its own limits. The caller may read metadata
/// (ICC profile, EXIF orientation) and then build the image with `DynamicImage::from_decoder`.
///
/// # Errors
/// - [`PageDecodeError::TooLarge`] when a side exceeds [`MAX_PAGE_SIDE_PX`] or the area exceeds
///   [`MAX_PAGE_PIXELS`] (decided from the header, before any pixel allocation);
/// - [`PageDecodeError::Image`] when no format is set, the format is unsupported, the header is
///   corrupt or the decoder refuses the budget.
pub fn page_decoder<'a, R: BufRead + Seek + 'a>(reader: ImageReader<R>) -> Result<impl ImageDecoder + 'a, PageDecodeError> {
    // The header is parsed under the reader's default limits, which carry no side limit, so a
    // size refusal always comes from the owner's typed check below, never from a codec.
    let mut decoder = reader.into_decoder()?;
    let (width, height) = decoder.dimensions();
    match check_page_size(width, height) {
        // A zero-sized header is left to the codec and the caller (see the file header).
        Ok(()) | Err(PageSizeError::ZeroSide { .. }) => {}
        Err(size) => return Err(PageDecodeError::TooLarge(size)),
    }
    let mut limits = page_decode_limits();
    limits.reserve(decoder.total_bytes())?;
    decoder.set_limits(limits)?;
    Ok(decoder)
}

/// Decodes the page image at `path`. The format comes from the file extension, as with
/// `image::open`.
///
/// # Errors
/// [`PageDecodeError::Io`] when the file cannot be opened; otherwise as [`page_decoder`] plus
/// [`PageDecodeError::Image`] for a pixel-data failure.
pub fn open_page_image(path: &Path) -> Result<DynamicImage, PageDecodeError> {
    let decoder = page_decoder(ImageReader::open(path)?)?;
    Ok(DynamicImage::from_decoder(decoder)?)
}

/// Decodes a page image held in memory. The format is guessed from the content, as with
/// `image::load_from_memory`.
///
/// # Errors
/// As [`open_page_image`]; [`PageDecodeError::Io`] only when the format probe fails.
pub fn decode_page_image(bytes: &[u8]) -> Result<DynamicImage, PageDecodeError> {
    let reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let decoder = page_decoder(reader)?;
    Ok(DynamicImage::from_decoder(decoder)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;

    /// A unique scratch directory under the system temp dir, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
            let dir = std::env::temp_dir().join(format!("ms_page_decode_{tag}_{}_{nanos}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap_or_else(|err| panic!("create {}: {err}", dir.display()));
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            if let Err(err) = std::fs::remove_dir_all(&self.0) {
                eprintln!("could not remove test dir {}: {err}", self.0.display());
            }
        }
    }

    /// CRC-32 (IEEE) of a PNG chunk's type + data.
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFF_u32;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
            }
        }
        !crc
    }

    /// A PNG made of the signature, an RGBA8 `IHDR` of the given size, one `IDAT` holding an
    /// empty zlib stream and `IEND`: a valid header for any size (the decoder reads up to the
    /// first `IDAT` to finish its header), with no pixel data. Decoding past the header fails.
    fn header_only_png(width: u32, height: u32) -> Vec<u8> {
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let mut chunk = |kind: &[u8; 4], data: &[u8]| {
            let len = u32::try_from(data.len()).unwrap_or_else(|_| panic!("chunk length"));
            png.extend_from_slice(&len.to_be_bytes());
            let mut body = kind.to_vec();
            body.extend_from_slice(data);
            png.extend_from_slice(&body);
            png.extend_from_slice(&crc32(&body).to_be_bytes());
        };
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        // bit depth 8, colour type 6 (RGBA), compression 0, filter 0, interlace 0.
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        chunk(b"IHDR", &ihdr);
        // zlib header 78 9C, one empty final stored block, Adler-32 of nothing (1).
        chunk(b"IDAT", &[0x78, 0x9C, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]);
        chunk(b"IEND", &[]);
        png
    }

    fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        let mut file = std::fs::File::create(&path).unwrap_or_else(|err| panic!("create {}: {err}", path.display()));
        file.write_all(bytes).unwrap_or_else(|err| panic!("write {}: {err}", path.display()));
        path
    }

    #[test]
    fn limits_follow_the_page_owner() {
        let limits = page_decode_limits();
        assert_eq!(limits.max_image_width, Some(65_535));
        assert_eq!(limits.max_image_height, Some(65_535));
        assert_eq!(limits.max_alloc, Some(1_600_000_000));
        assert_eq!(limits.max_image_width, Some(MAX_PAGE_SIDE_PX));
        assert_eq!(limits.max_alloc, Some(MAX_PAGE_PIXELS * 8));
    }

    #[test]
    fn a_too_tall_page_is_refused_from_the_header() {
        let dir = TempDir::new("tall");
        let path = write_file(&dir.0, "tall.png", &header_only_png(10, 70_000));
        let err = open_page_image(&path).expect_err("70000 px tall page");
        assert_eq!(err.too_large(), Some(PageSizeError::SideTooLarge { width: 10, height: 70_000, max_side: MAX_PAGE_SIDE_PX }));
        let err = decode_page_image(&header_only_png(10, 70_000)).expect_err("70000 px tall page in memory");
        assert!(matches!(err, PageDecodeError::TooLarge(PageSizeError::SideTooLarge { .. })), "{err:?}");
    }

    #[test]
    fn a_201_megapixel_page_is_refused_from_the_header() {
        let dir = TempDir::new("area");
        // 20100 x 10000 = 201 M pixels, both sides inside the side limit.
        let path = write_file(&dir.0, "area.png", &header_only_png(20_100, 10_000));
        let err = open_page_image(&path).expect_err("201 MP page");
        assert_eq!(err.too_large(), Some(PageSizeError::TooManyPixels { width: 20_100, height: 10_000, max_pixels: MAX_PAGE_PIXELS }));
    }

    #[test]
    fn a_page_inside_the_limits_passes_the_header_check() {
        // A 4000 x 34000 header (136 M pixels, refused by `image`'s default 512 MiB budget)
        // passes the size check and the budget; only the missing pixel data fails afterwards.
        let reader = ImageReader::new(Cursor::new(header_only_png(4_000, 34_000))).with_guessed_format().unwrap_or_else(|err| panic!("probe: {err}"));
        let decoder = page_decoder(reader).unwrap_or_else(|err| panic!("header inside the limits: {err}"));
        assert_eq!(decoder.dimensions(), (4_000, 34_000));
        let err = decode_page_image(&header_only_png(4_000, 34_000)).expect_err("no pixel data");
        assert!(matches!(err, PageDecodeError::Image(_)), "{err:?}");
    }

    #[test]
    fn small_images_decode_like_image_open() {
        let dir = TempDir::new("small");
        let source = image::RgbaImage::from_fn(3, 2, |x, y| image::Rgba([u8::try_from(x).unwrap_or(0), u8::try_from(y).unwrap_or(0), 7, 255]));
        let path = dir.0.join("small.png");
        source.save(&path).unwrap_or_else(|err| panic!("save: {err}"));
        assert_eq!(open_page_image(&path).unwrap_or_else(|err| panic!("open: {err}")).to_rgba8(), source);
        let bytes = std::fs::read(&path).unwrap_or_else(|err| panic!("read: {err}"));
        assert_eq!(decode_page_image(&bytes).unwrap_or_else(|err| panic!("decode: {err}")).to_rgba8(), source);
        assert!(matches!(decode_page_image(b"not an image"), Err(PageDecodeError::Image(_))));
    }

    /// Decodes a real 4000 x 34000 RGBA page (136 M pixels, ~550 MB decoded), which `image`'s
    /// default limits refuse. Opt-in because of its memory use: set `MS_TEST_LARGE_PAGE_DECODE=1`.
    #[test]
    fn a_4000x34000_page_decodes_when_opted_in() {
        if std::env::var_os("MS_TEST_LARGE_PAGE_DECODE").is_none() {
            eprintln!("skipped: set MS_TEST_LARGE_PAGE_DECODE=1 to decode a 4000x34000 page (~550 MB)");
            return;
        }
        let dir = TempDir::new("large");
        let path = dir.0.join("large.png");
        image::RgbaImage::new(4_000, 34_000).save(&path).unwrap_or_else(|err| panic!("save: {err}"));
        assert!(image::open(&path).is_err(), "the default limits refuse this page");
        let decoded = open_page_image(&path).unwrap_or_else(|err| panic!("page decode: {err}"));
        assert_eq!((decoded.width(), decoded.height()), (4_000, 34_000));
    }
}
