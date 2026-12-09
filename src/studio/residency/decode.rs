/*
File: src/studio/residency/decode.rs

Purpose:
Worker-side image decoding for the page residency pipeline: source pages are decoded and cut into
GPU-sized tiles, clean overlays are decoded and prepared for `CleanOverlaysModel`, and the page
cache loader decodes plain RGBA. Runs ONLY on loader worker threads, never on the GUI thread.

Key structures:
- `DecodedTile` / `DecodedPage`: a decoded source page cut into the `TileGrid` tiles of the side
  the GUI thread published (stamped on the page), plus the optional full RGBA that seeds the shared
  page cache, before GPU upload.
- `PreparedOverlay`: a decoded clean overlay in both forms the model keeps (straight `RgbaImage` +
  premultiplied `ColorImage`).

Key functions:
- `decode_page`, `decode_overlay`, `decode_page_rgba`: the three decode entry points.
- `decode_image_rgba`: the common path — optional experimental ffmpeg GPU decode, else the storage
  seam read + `ms_page_ops::page_decode::decode_page_image` (page limits; an oversized page is
  refused with `ms_project::page_too_large_message`).
- `copy_rgba_tile_rows`: copies one tile out of a decoded page.

The tile grid itself (rects, row-major order, short edge tiles) is owned by
`ms_widgets::tiled_image::TileGrid`; this file only walks it.

Notes:
The experimental ffmpeg path is env opt-in (`MF_GPU_DECODE`, `MF_GPU_DECODE_MIN_PIXELS`) and has
no platform capability gate; it is skipped when ffmpeg is not runnable.
*/

use crate::runtime_log;
use eframe::egui::ColorImage;
use ms_widgets::tiled_image::{PxRect, TileGrid};
use std::env;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};

const GPU_DECODE_DEFAULT_MIN_PIXELS: u64 = 6_000_000;
const ENV_GPU_DECODE: &str = "MF_GPU_DECODE";
const ENV_GPU_DECODE_MIN_PIXELS: &str = "MF_GPU_DECODE_MIN_PIXELS";

/// One tile of a decoded source page: straight RGBA rows (`rect.width * 4` bytes each, no padding)
/// of `rect`, in page pixels.
pub(super) struct DecodedTile {
    pub(super) rect: PxRect,
    pub(super) rgba: Vec<u8>,
}

/// A decoded source page waiting for in-order promotion and GPU upload. `tile_side` is the grid
/// side `tiles` were cut with; `cache_rgba` is the full image when the initial load seeds the
/// shared page RGBA cache, else `None`.
pub(super) struct DecodedPage {
    pub(super) idx: usize,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) tile_side: usize,
    pub(super) tiles: Vec<DecodedTile>,
    pub(super) cache_rgba: Option<Arc<image::RgbaImage>>,
}

/// A clean overlay prepared worker-side in both forms `CleanOverlaysModel` keeps, so the GUI
/// thread only moves it into the model.
pub(super) struct PreparedOverlay {
    pub(super) rgba: Arc<image::RgbaImage>,
    pub(super) color: ColorImage,
}

/// Decodes source page `idx` at `path` and cuts it into the row-major `tile_side` grid of
/// `ms_widgets::tiled_image::TileGrid` (edge tiles short). `tile_side` is the side the GUI thread
/// published (`tile_side_for(ctx, PORTABLE_TILE_SIDE)`) and is stamped on the result, so the GUI
/// can discard a page cut for a side it no longer uses. `cache_page_rgba` keeps the full image for
/// the shared page cache. Errors are display strings naming the page index: a failed read or
/// decode, or a grid that cannot be built (`tile_side == 0`, or an RGBA size overflowing `usize`).
pub(super) fn decode_page(idx: usize, path: &Path, cache_page_rgba: bool, tile_side: usize) -> Result<DecodedPage, String> {
    let rgba = decode_image_rgba(idx, path)?;
    let (w, h) = rgba.dimensions();
    let size = [usize::try_from(w), usize::try_from(h)];
    let [Ok(width_px), Ok(height_px)] = size else {
        return Err(format!("idx={idx} page of {w}x{h} pixels does not fit this platform's address size"));
    };
    let grid = TileGrid::new([width_px, height_px], tile_side)
        .map_err(|e| format!("idx={idx} tile grid of {w}x{h} at side {tile_side} failed: {e}"))?;
    let tiles = grid
        .tiles()
        .map(|(_, rect)| DecodedTile { rgba: copy_rgba_tile_rows(rgba.as_raw(), width_px, rect), rect })
        .collect();

    Ok(DecodedPage {
        idx,
        width: w,
        height: h,
        tile_side,
        tiles,
        cache_rgba: cache_page_rgba.then(|| Arc::new(rgba)),
    })
}

/// Decodes the clean overlay of page `idx` at `path` into a [`PreparedOverlay`].
pub(super) fn decode_overlay(idx: usize, path: &Path) -> Result<PreparedOverlay, String> {
    let image = decode_image_rgba(idx, path)?;
    let size = [image.width() as usize, image.height() as usize];
    Ok(PreparedOverlay {
        color: ColorImage::from_rgba_unmultiplied(size, image.as_raw()),
        rgba: Arc::new(image),
    })
}

/// Decodes source page `idx` at `path` into plain RGBA for the shared page cache.
pub(super) fn decode_page_rgba(idx: usize, path: &Path) -> Result<image::RgbaImage, String> {
    decode_image_rgba(idx, path)
}

fn decode_image_rgba(idx: usize, path: &Path) -> Result<image::RgbaImage, String> {
    match try_decode_image_rgba_with_ffmpeg(path) {
        Ok(Some(decoded)) => return Ok(decoded),
        Ok(None) => {}
        Err(err) => {
            runtime_log::log_warn(format!(
                "[residency] ffmpeg page decode failed; falling back to the CPU decoder; page_idx={idx}; path={}; error={err}",
                path.display()
            ));
        }
    }
    // Read bytes through the storage seam (native passthrough = same file on
    // disk; web = in-memory/IndexedDB store) then decode in memory. This is what
    // lets page images load in the browser build.
    let bytes = crate::storage::storage()
        .read(path.to_string_lossy().as_ref())
        .map_err(|e| format!("idx={idx} read failed: {e}"))?;
    // The page decoder (page limits, header-first size refusal), not `image`'s 512 MiB default.
    match ms_page_ops::page_decode::decode_page_image(&bytes) {
        Ok(img) => Ok(img.to_rgba8()),
        Err(ms_page_ops::page_decode::PageDecodeError::TooLarge(size)) => {
            runtime_log::log_warn(format!("[residency] page refused by the page limits; page_idx={idx}; path={}; error={size}", path.display()));
            Err(ms_project::page_too_large_message(path, size))
        }
        Err(e @ (ms_page_ops::page_decode::PageDecodeError::Io(_) | ms_page_ops::page_decode::PageDecodeError::Image(_))) => Err(format!("idx={idx} decode failed: {e}")),
    }
}

fn try_decode_image_rgba_with_ffmpeg(path: &Path) -> Result<Option<image::RgbaImage>, String> {
    // The header is parsed once here (via `should_try_gpu_decode`) and the resulting
    // dimensions are reused for the raw-output size check below, instead of re-reading the
    // image header a second time.
    let Some((width, height)) = should_try_gpu_decode(path) else {
        return Ok(None);
    };
    if width == 0 || height == 0 {
        return Ok(Some(image::RgbaImage::new(width, height)));
    }

    let output = Command::new("ffmpeg")
        .arg("-v")
        .arg("error")
        .arg("-hwaccel")
        .arg("auto")
        .arg("-i")
        .arg(path)
        .arg("-f")
        .arg("rawvideo")
        .arg("-pix_fmt")
        .arg("rgba")
        .arg("-")
        .output()
        .map_err(|e| format!("failed to launch ffmpeg: {e}"))?;

    if !output.status.success() {
        return Err(format!("ffmpeg exited with status {}", output.status));
    }

    let expected = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    if output.stdout.len() != expected {
        return Err(format!(
            "ffmpeg raw output size mismatch: got {}, expected {}",
            output.stdout.len(),
            expected
        ));
    }

    image::RgbaImage::from_raw(width, height, output.stdout)
        .map(Some)
        .ok_or_else(|| "ffmpeg returned invalid RGBA buffer".to_string())
}

/// Decides whether to attempt experimental ffmpeg GPU decoding for `path`.
///
/// Returns `Some((width, height))` with the parsed header dimensions when GPU decode should
/// be tried, or `None` otherwise. The caller reuses the returned dimensions so the image
/// header is parsed only once across the decode-decision and decode-validation steps.
fn should_try_gpu_decode(path: &Path) -> Option<(u32, u32)> {
    if !gpu_decode_requested() || !ffmpeg_available() || !is_gpu_decode_extension_supported(path) {
        return None;
    }
    let (width, height) = image::image_dimensions(path).ok()?;
    let pixels = (width as u64).saturating_mul(height as u64);
    if pixels >= gpu_decode_min_pixels() {
        Some((width, height))
    } else {
        None
    }
}

fn is_gpu_decode_extension_supported(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "jpg" | "jpeg" | "png" | "webp"
    )
}

fn gpu_decode_requested() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| env_var_bool(ENV_GPU_DECODE))
}

fn gpu_decode_min_pixels() -> u64 {
    static MIN_PIXELS: OnceLock<u64> = OnceLock::new();
    *MIN_PIXELS.get_or_init(|| {
        env::var(ENV_GPU_DECODE_MIN_PIXELS)
            .ok()
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(GPU_DECODE_DEFAULT_MIN_PIXELS)
    })
}

fn ffmpeg_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        Command::new("ffmpeg")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    })
}

fn env_var_bool(name: &str) -> bool {
    let Ok(raw) = env::var(name) else {
        return false;
    };
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Copies `rect` out of the tightly packed RGBA rows `src` of a page `page_width_px` pixels wide,
/// as tightly packed RGBA rows. `rect` must lie inside the page (every tile of a `TileGrid` over
/// that page size does), or the row slicing panics.
fn copy_rgba_tile_rows(src: &[u8], page_width_px: usize, rect: PxRect) -> Vec<u8> {
    let src_stride = page_width_px.saturating_mul(4);
    let dst_stride = rect.width.saturating_mul(4);
    let mut out = vec![0u8; dst_stride.saturating_mul(rect.height)];

    for row in 0..rect.height {
        let src_start = (rect.y + row)
            .saturating_mul(src_stride)
            .saturating_add(rect.x.saturating_mul(4));
        let src_end = src_start.saturating_add(dst_stride);
        let dst_start = row.saturating_mul(dst_stride);
        let dst_end = dst_start.saturating_add(dst_stride);
        out[dst_start..dst_end].copy_from_slice(&src[src_start..src_end]);
    }

    out
}

#[cfg(test)]
mod tests {
    use super::decode_page;
    use ms_widgets::tiled_image::PORTABLE_TILE_SIDE;
    use std::path::PathBuf;

    /// Side of the tiles the pre-`TileGrid` decoder cut every page into.
    const LEGACY_SIDE: u32 = 2048;

    /// Characterization oracle: the tile walk `decode_page` used before the grid moved to
    /// `ms_widgets::tiled_image::TileGrid`, verbatim (row-major, edge tiles short). Returns
    /// `(origin, size)` per tile in emission order.
    fn legacy_tile_rects(w: u32, h: u32, side: u32) -> Vec<([u32; 2], [u32; 2])> {
        let mut rects = Vec::new();
        let mut y = 0u32;
        while y < h {
            let mut x = 0u32;
            while x < w {
                let tw = (w - x).min(side);
                let th = (h - y).min(side);
                rects.push(([x, y], [tw, th]));
                x += side;
            }
            y += side;
        }
        rects
    }

    /// A deterministic RGBA pattern pixel, distinct for neighbouring pixels on both axes.
    fn pattern_pixel(x: u32, y: u32) -> [u8; 4] {
        let [x0, x1, ..] = x.to_le_bytes();
        let [y0, y1, ..] = y.to_le_bytes();
        [x0, y0, x1 ^ y1, 255]
    }

    /// Writes a `w`x`h` PNG of [`pattern_pixel`] to a unique path under the system temp dir.
    fn write_pattern_png(w: u32, h: u32) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let image = image::RgbaImage::from_fn(w, h, |x, y| image::Rgba(pattern_pixel(x, y)));
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos();
        let path = std::env::temp_dir().join(format!("ms-residency-decode-{}-{nanos}-{w}x{h}.png", std::process::id()));
        image.save(&path)?;
        Ok(path)
    }

    /// Decodes a `w`x`h` pattern page at the production side (`PORTABLE_TILE_SIDE`, what
    /// `tile_side_for` answers on every backend with `max_texture_side >= 2048`) and checks the tile
    /// list (rects and order) against the legacy walk, and every tile's bytes against the pattern.
    fn assert_tiles_match_legacy(w: u32, h: u32) -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(PORTABLE_TILE_SIDE, usize::try_from(LEGACY_SIDE)?);
        let path = write_pattern_png(w, h)?;
        let decoded = decode_page(7, &path, false, PORTABLE_TILE_SIDE);
        std::fs::remove_file(&path)?;
        let page = decoded?;
        assert_eq!((page.idx, page.width, page.height, page.tile_side), (7, w, h, PORTABLE_TILE_SIDE));
        let rects = page
            .tiles
            .iter()
            .map(|tile| {
                let rect = tile.rect;
                Ok(([u32::try_from(rect.x)?, u32::try_from(rect.y)?], [u32::try_from(rect.width)?, u32::try_from(rect.height)?]))
            })
            .collect::<Result<Vec<_>, std::num::TryFromIntError>>()?;
        assert_eq!(rects, legacy_tile_rects(w, h, LEGACY_SIDE), "{w}x{h}");
        for (tile, ([ox, oy], [tw, th])) in page.tiles.iter().zip(rects) {
            let expected: Vec<u8> =
                (oy..oy + th).flat_map(|y| (ox..ox + tw).flat_map(move |x| pattern_pixel(x, y))).collect();
            assert!(tile.rgba == expected, "{w}x{h}: bytes of the tile at {ox},{oy}");
        }
        Ok(())
    }

    /// A one-pixel-wide strip two tiles and one pixel tall: three tiles, the last one pixel high.
    #[test]
    fn a_tall_strip_is_cut_like_the_legacy_walk() -> Result<(), Box<dyn std::error::Error>> {
        assert_tiles_match_legacy(1, 2 * LEGACY_SIDE + 1)
    }

    /// One pixel past a tile on both axes: four tiles, row-major, short right and bottom edges.
    #[test]
    fn a_square_one_past_the_tile_side_is_cut_like_the_legacy_walk() -> Result<(), Box<dyn std::error::Error>> {
        assert_tiles_match_legacy(LEGACY_SIDE + 1, LEGACY_SIDE + 1)
    }

    /// The side is the caller's: a 7x4 page at side 3 is cut 3 columns by 2 rows, stamped with 3.
    #[test]
    fn the_requested_side_is_used_and_stamped() -> Result<(), Box<dyn std::error::Error>> {
        let path = write_pattern_png(7, 4)?;
        let decoded = decode_page(0, &path, true, 3);
        std::fs::remove_file(&path)?;
        let page = decoded?;
        assert_eq!(page.tile_side, 3);
        let rects: Vec<[usize; 4]> = page.tiles.iter().map(|tile| [tile.rect.x, tile.rect.y, tile.rect.width, tile.rect.height]).collect();
        assert_eq!(rects, [[0, 0, 3, 3], [3, 0, 3, 3], [6, 0, 1, 3], [0, 3, 3, 1], [3, 3, 3, 1], [6, 3, 1, 1]]);
        assert!(page.cache_rgba.is_some_and(|rgba| rgba.dimensions() == (7, 4)));
        Ok(())
    }
}
