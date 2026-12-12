/*
File: clipboard/decode.rs

Purpose:
Pure decode step of the Android clipboard image read: encoded image bytes (PNG, JPEG, WebP,
... as the content provider delivered them) -> straight-alpha `ClipboardRgba`.

Key functions:
- decode_image_bytes(): format sniffing + decode + RGBA8 conversion.

Notes:
Compiled for Android and for host tests only; the JNI half (`android.rs`) copies the clip's
content URI into a local file and hands the bytes here. Decoding the provider's file instead
of asking Android for a `Bitmap` keeps the alpha straight (`Bitmap.copyPixelsToBuffer`
delivers premultiplied ARGB_8888). The `image` crate's default limits bound the allocation.
*/

use super::{ClipboardError, ClipboardRgba};

/// Decodes `bytes` (any format the `image` crate recognizes from its signature) into tightly
/// packed straight-alpha RGBA8, rows top to bottom.
///
/// # Errors
/// [`ClipboardError::Backend`] with the decoder's description when the format is unknown, the
/// data is corrupt, the image exceeds the decoder limits or its size does not fit `usize`.
pub(super) fn decode_image_bytes(bytes: &[u8]) -> Result<ClipboardRgba, ClipboardError> {
    let decoded = image::load_from_memory(bytes).map_err(|err| ClipboardError::Backend { detail: format!("could not decode the clipboard image: {err}") })?;
    let rgba = decoded.into_rgba8();
    let width = usize::try_from(rgba.width()).map_err(|_| oversize())?;
    let height = usize::try_from(rgba.height()).map_err(|_| oversize())?;
    Ok(ClipboardRgba { width, height, rgba: rgba.into_raw() })
}

/// The error of an image whose dimensions do not fit this target's `usize`.
fn oversize() -> ClipboardError {
    ClipboardError::Backend { detail: "the clipboard image dimensions do not fit this platform".to_owned() }
}

#[cfg(test)]
mod tests {
    use super::decode_image_bytes;
    use crate::clipboard::ClipboardError;

    /// Encodes a 2x1 RGBA image (one opaque red, one half-transparent green pixel) as PNG.
    fn two_pixel_png() -> Vec<u8> {
        let image = image::RgbaImage::from_raw(2, 1, vec![255, 0, 0, 255, 0, 255, 0, 128]).expect("2x1 RGBA buffer has exactly 8 bytes");
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("PNG encoding into memory cannot fail for a valid image");
        png
    }

    #[test]
    fn decodes_png_into_straight_rgba() {
        let decoded = decode_image_bytes(&two_pixel_png()).expect("a valid PNG decodes");
        assert_eq!((decoded.width, decoded.height), (2, 1));
        // Straight alpha: the half-transparent pixel keeps its full green channel.
        assert_eq!(decoded.rgba, vec![255, 0, 0, 255, 0, 255, 0, 128]);
    }

    #[test]
    fn corrupt_bytes_are_a_backend_error() {
        let mut png = two_pixel_png();
        png.truncate(png.len() / 2);
        assert!(matches!(decode_image_bytes(&png), Err(ClipboardError::Backend { .. })));
        assert!(matches!(decode_image_bytes(b"not an image"), Err(ClipboardError::Backend { .. })));
    }
}
