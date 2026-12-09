/*
File: models/layer_model/persist/png.rs

Purpose:
PNG I/O for layer files: reads with a per-file staging -> committed fallback and writes through
`ms_storage` (callers write a PNG before any manifest names it).
*/

use eframe::egui::ColorImage;
use std::path::{Path, PathBuf};

pub(super) fn read_png_with_fallback(
    primary_dir: &Path,
    fallback_dir: Option<&Path>,
    file: &str,
) -> Option<ColorImage> {
    let mut candidates: Vec<PathBuf> = vec![primary_dir.join(file)];
    if let Some(dir) = fallback_dir {
        candidates.push(dir.join(file));
    }
    candidates.into_iter().find_map(|p| read_png(&p))
}

fn read_png(path: &Path) -> Option<ColorImage> {
    // Read the encoded bytes through the storage seam, then decode in memory. A missing file or a
    // directory at this path yields a read error → `None`, matching the previous `is_file()` guard.
    let bytes = ms_storage::global::storage()
        .read(path.to_string_lossy().as_ref())
        .ok()?;
    // The page decoder (page limits): a page-sized layer above `image`'s 512 MiB default loads.
    let rgba = match ms_page_ops::page_decode::decode_page_image(&bytes) {
        Ok(image) => image.to_rgba8(),
        Err(ms_page_ops::page_decode::PageDecodeError::TooLarge(size)) => {
            ms_log::runtime_log::log_warn(format!("[layer_model::persist] layer raster {} refused by the page limits: {size}", path.display()));
            return None;
        }
        Err(ms_page_ops::page_decode::PageDecodeError::Io(_) | ms_page_ops::page_decode::PageDecodeError::Image(_)) => return None,
    };
    let size = [rgba.width() as usize, rgba.height() as usize];
    Some(ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
}

pub(super) fn write_png(path: &Path, image: &ColorImage) -> Result<(), String> {
    let [w, h] = image.size;
    let mut raw = Vec::with_capacity(w * h * 4);
    for px in &image.pixels {
        raw.extend_from_slice(&px.to_srgba_unmultiplied());
    }
    let buf = image::RgbaImage::from_raw(w as u32, h as u32, raw)
        .ok_or_else(|| format!("layer image {}x{} buffer mismatch", w, h))?;
    // Encode to an in-memory PNG buffer (identical default `PngEncoder` params to `ImageBuffer::save`
    // on a `.png` path), then write the bytes through the storage seam so the web backend persists to
    // its virtual store instead of `std::fs`.
    let mut png: Vec<u8> = Vec::new();
    buf.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|e| format!("encode png {w}x{h}: {e}"))?;
    ms_storage::global::storage()
        .write(path.to_string_lossy().as_ref(), &png)
        .map_err(|e| format!("write {}: {e}", path.display()))
}
