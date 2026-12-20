/*
File: crates/ms-page-ops/src/page_decode.rs

Purpose:
The one decode entry for page-sized images (source pages, clean overlays, page-sized layer
rasters, stitch sources). It applies the page limits of `ms_raster::page_limits` to the `image`
crate explicitly, instead of the crate's default 512 MiB `max_alloc`, which refuses an RGBA page
above ~134 M pixels that the stitch engine is allowed to write. A second entry family decodes
INTAKE images (raw sources gathered before they become pages, e.g. the New Project window's
imports and downloads): no page limits, only a caller-given memory budget.

Key items:
- `page_decode_limits()`: the `image::Limits` every page decode runs under.
- `page_decoder()`: header-first entry over any `ImageReader` — reads the header, refuses an
  oversized page with `PageDecodeError::TooLarge` BEFORE any pixel allocation, then returns the
  decoder with the page limits installed (callers that need ICC / EXIF orientation use it).
- `open_page_image()` / `decode_page_image()`: the path and in-memory forms, drop-in
  replacements for `image::open` / `image::load_from_memory` (same format selection).
- `PageDecodeError`: typed failure; `TooLarge` carries the rejected size for the caller's
  localized message (`project.page.decode_too_large_error`, formatted in `ms-project`).
- `decode_intake_reader()` / `open_intake_image()` / `decode_intake_image()`: the intake twins
  of the three entries above. No side or area limit; the caller's admission (`admit_within` for
  a fixed budget, or a reservation of a shared one) decides from the header's `IntakeSize`
  (import peak bytes, `ms_memory::decode_budget`) before any pixel allocation, and is held for
  the whole decode; refusal `IntakeDecodeError::ExceedsMemory`.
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

/// The allocation budget of every page decoder ([`page_decode_limits`]`.max_alloc`):
/// [`MAX_PAGE_PIXELS`] RGBA16 pixels.
pub const PAGE_DECODE_MAX_ALLOC_BYTES: u64 = MAX_PAGE_PIXELS * DECODE_BYTES_PER_PIXEL;

// The decode-budget floor (`ms_memory::decode_budget`) is this budget, so a budgeted intake
// decode never refuses an image the page decoder would accept.
const _: () = assert!(PAGE_DECODE_MAX_ALLOC_BYTES == ms_memory::decode_budget::DECODE_BUDGET_FLOOR_BYTES);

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
    limits.max_alloc = Some(PAGE_DECODE_MAX_ALLOC_BYTES);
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

/// Why an intake image could not be decoded. Intake decodes apply no page limits, so there is
/// no `TooLarge` here: the only size refusal is the memory budget.
#[derive(Debug, thiserror::Error)]
pub enum IntakeDecodeError {
    /// The file could not be opened or its format probed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The admission refused the image: decoding it would need more memory than the budget
    /// (decided from the header; nothing was allocated for pixels).
    #[error("decoding a {width}x{height} image needs about {needed_bytes} bytes, over the memory budget of {budget_bytes} bytes")]
    ExceedsMemory {
        /// Image width from the header, in pixels.
        width: u32,
        /// Image height from the header, in pixels.
        height: u32,
        /// [`IntakeSize::needed_bytes`] of the image.
        needed_bytes: u64,
        /// The budget the image was compared with, in bytes.
        budget_bytes: u64,
    },
    /// The format is unsupported or the data is corrupt (the `image` crate's own error, which
    /// includes a format-inherent size cap such as JPEG's 65535 px).
    #[error(transparent)]
    Image(#[from] image::ImageError),
}

/// What an intake admission decides on, read from the header before any pixel allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IntakeSize {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Bytes the import is counted as holding at its peak
    /// (`ms_memory::decode_budget::image_import_peak_bytes`: native decode + 2 x RGBA8).
    pub needed_bytes: u64,
}

impl IntakeSize {
    /// The typed refusal of this image against `budget_bytes`.
    #[must_use]
    pub fn exceeds(self, budget_bytes: u64) -> IntakeDecodeError {
        IntakeDecodeError::ExceedsMemory { width: self.width, height: self.height, needed_bytes: self.needed_bytes, budget_bytes }
    }
}

/// An admission for a fixed `budget_bytes` with nothing to hold: refuses an image whose
/// [`IntakeSize::needed_bytes`] exceeds the budget. Callers that decode concurrently share their
/// budget with an admission returning a reservation guard instead.
pub fn admit_within(budget_bytes: u64) -> impl FnOnce(IntakeSize) -> Result<(), IntakeDecodeError> {
    move |size| if size.needed_bytes > budget_bytes { Err(size.exceeds(budget_bytes)) } else { Ok(()) }
}

/// The limits the header of an intake image is parsed under: no side limit, and the decode
/// budget floor as `max_alloc` (bounding metadata such as ICC chunks, not the image size).
fn intake_header_limits() -> Limits {
    intake_limits(ms_memory::decode_budget::DECODE_BUDGET_FLOOR_BYTES)
}

/// No side limit and `max_alloc` = `max_alloc_bytes`.
fn intake_limits(max_alloc_bytes: u64) -> Limits {
    // `Limits` is `#[non_exhaustive]`: start from the default and set every field.
    let mut limits = Limits::default();
    limits.max_image_width = None;
    limits.max_image_height = None;
    limits.max_alloc = Some(max_alloc_bytes);
    limits
}

/// Decodes the intake image of `reader` (its format already chosen by the caller), of any size
/// that `admit` accepts.
///
/// The header is parsed first; `admit` gets the [`IntakeSize`] and returns a value (for example a
/// memory reservation guard) that is held until the decode has finished, or a refusal. After
/// admission the output buffer is reserved and the codec gets `max_alloc` =
/// `ms_memory::decode_budget::decoder_max_alloc(needed_bytes)` (headroom above the admitted size,
/// so a near-budget image is refused by the admission, never by the codec's own allocations).
///
/// # Errors
/// - whatever `admit` returns (normally [`IntakeDecodeError::ExceedsMemory`]);
/// - [`IntakeDecodeError::Image`] when no format is set, the format is unsupported, the header or
///   pixel data is corrupt, or the codec refuses the size on its own.
pub fn decode_intake_reader<R: BufRead + Seek, G>(mut reader: ImageReader<R>, admit: impl FnOnce(IntakeSize) -> Result<G, IntakeDecodeError>) -> Result<DynamicImage, IntakeDecodeError> {
    // Without this the header would be parsed under `image`'s 512 MiB default.
    reader.limits(intake_header_limits());
    let mut decoder = reader.into_decoder()?;
    let (width, height) = decoder.dimensions();
    let needed_bytes = ms_memory::decode_budget::image_import_peak_bytes(width, height, decoder.total_bytes());
    // Held to the end of this function: the admission covers the whole decode.
    let _admission = admit(IntakeSize { width, height, needed_bytes })?;
    let mut limits = intake_limits(ms_memory::decode_budget::decoder_max_alloc(needed_bytes));
    limits.reserve(decoder.total_bytes())?;
    decoder.set_limits(limits)?;
    Ok(DynamicImage::from_decoder(decoder)?)
}

/// [`decode_intake_reader`] for the file at `path`; the format comes from the file extension, as
/// with `image::open`.
///
/// # Errors
/// [`IntakeDecodeError::Io`] when the file cannot be opened; otherwise as [`decode_intake_reader`].
pub fn open_intake_image<G>(path: &Path, admit: impl FnOnce(IntakeSize) -> Result<G, IntakeDecodeError>) -> Result<DynamicImage, IntakeDecodeError> {
    decode_intake_reader(ImageReader::open(path)?, admit)
}

/// [`decode_intake_reader`] for an image held in memory; the format is guessed from the content,
/// as with `image::load_from_memory`.
///
/// # Errors
/// As [`decode_intake_reader`]; [`IntakeDecodeError::Io`] only when the format probe fails.
pub fn decode_intake_image<G>(bytes: &[u8], admit: impl FnOnce(IntakeSize) -> Result<G, IntakeDecodeError>) -> Result<DynamicImage, IntakeDecodeError> {
    decode_intake_reader(ImageReader::new(Cursor::new(bytes)).with_guessed_format()?, admit)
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

    /// A real 1 x 70000 grayscale PNG: refused by the page decoder, decoded by the intake
    /// decoder (from memory and from a file) with its pixels intact.
    #[test]
    fn intake_decodes_an_image_taller_than_a_page() {
        let source = image::GrayImage::from_fn(1, 70_000, |_, y| image::Luma([u8::try_from(y % 251).unwrap_or(0)]));
        let mut bytes = Vec::new();
        source.write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png).unwrap_or_else(|err| panic!("encode: {err}"));
        assert!(matches!(decode_page_image(&bytes), Err(PageDecodeError::TooLarge(PageSizeError::SideTooLarge { .. }))));
        let decoded = decode_intake_image(&bytes, admit_within(1 << 30)).unwrap_or_else(|err| panic!("intake decode: {err}"));
        assert_eq!(decoded.to_luma8(), source);
        let dir = TempDir::new("intake_tall");
        let path = write_file(&dir.0, "tall.png", &bytes);
        let opened = open_intake_image(&path, admit_within(1 << 30)).unwrap_or_else(|err| panic!("intake open: {err}"));
        assert_eq!((opened.width(), opened.height()), (1, 70_000));
    }

    #[test]
    fn intake_refuses_an_image_over_the_memory_budget_from_the_header() {
        // 1000 x 200000 RGBA8: 800 MB native + 2 x 800 MB RGBA8 = 2.4 GB, against 100 MB.
        let err = decode_intake_image(&header_only_png(1_000, 200_000), admit_within(100_000_000)).expect_err("over the budget");
        assert!(
            matches!(err, IntakeDecodeError::ExceedsMemory { width: 1_000, height: 200_000, needed_bytes: 2_400_000_000, budget_bytes: 100_000_000 }),
            "{err:?}"
        );
    }

    #[test]
    fn intake_admits_a_header_past_the_page_limits_and_the_default_budget() {
        // 1000 x 200000 (side over the page limit, 800 MB over `image`'s 512 MiB default) and
        // 20100 x 10000 (201 MP) are admitted under a 4 GB budget with their header size; only
        // the missing pixel data fails afterwards.
        for (width, height) in [(1_000_u32, 200_000_u32), (20_100, 10_000)] {
            let mut seen = None;
            let err = decode_intake_image(&header_only_png(width, height), |size: IntakeSize| {
                seen = Some(size);
                admit_within(4_000_000_000)(size)
            })
            .expect_err("no pixel data");
            assert!(matches!(err, IntakeDecodeError::Image(_)), "{err:?}");
            let rgba8 = u64::from(width) * u64::from(height) * 4;
            assert_eq!(seen, Some(IntakeSize { width, height, needed_bytes: 3 * rgba8 }));
        }
    }

    /// The admission's value is held until the decode has finished, and its refusal is returned
    /// verbatim.
    #[test]
    fn intake_admission_guard_lives_across_the_decode() {
        struct Guard<'a>(&'a std::cell::Cell<bool>);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }
        let mut bytes = Vec::new();
        image::GrayImage::new(2, 2).write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png).unwrap_or_else(|err| panic!("encode: {err}"));
        let dropped = std::cell::Cell::new(false);
        let decoded = decode_intake_image(&bytes, |_| Ok(Guard(&dropped))).unwrap_or_else(|err| panic!("decode: {err}"));
        assert!(dropped.get(), "released after the decode");
        assert_eq!((decoded.width(), decoded.height()), (2, 2));
        let err = decode_intake_image(&bytes, |size: IntakeSize| Err::<(), _>(size.exceeds(1))).expect_err("refused");
        assert!(matches!(err, IntakeDecodeError::ExceedsMemory { budget_bytes: 1, .. }), "{err:?}");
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

    /// Decodes a real 1000 x 140000 RGBA intake image (560 MB decoded: over the side limit and
    /// over `image`'s 512 MiB default). Opt-in like the test above: `MS_TEST_LARGE_PAGE_DECODE=1`.
    #[test]
    fn a_1000x140000_intake_image_decodes_when_opted_in() {
        if std::env::var_os("MS_TEST_LARGE_PAGE_DECODE").is_none() {
            eprintln!("skipped: set MS_TEST_LARGE_PAGE_DECODE=1 to decode a 1000x140000 intake image (~560 MB)");
            return;
        }
        let dir = TempDir::new("large_intake");
        let path = dir.0.join("large.png");
        image::RgbaImage::new(1_000, 140_000).save(&path).unwrap_or_else(|err| panic!("save: {err}"));
        assert!(open_page_image(&path).is_err(), "the page limits refuse this image");
        let decoded = open_intake_image(&path, admit_within(4_000_000_000)).unwrap_or_else(|err| panic!("intake decode: {err}"));
        assert_eq!((decoded.width(), decoded.height()), (1_000, 140_000));
    }
}
