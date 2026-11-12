/*
File: cleaning/tools/backend_call.rs

Purpose:
The one owner of the plain (non-streaming) call to the Python AI backend that the cleaning
tools and engines share: the two-image request blob, the blocking call and the unload call,
the strict decode of a region answer PNG, and the `CallError` -> user-facing message mapping.
Everything except the pure helpers runs on a WORKER thread.

Main responsibilities:
- pack a region PNG and a mask PNG into the `image_png ++ mask_png` request blob
  (`concat_image_mask`);
- map a failed call to the message the user sees (`map_backend_call_error`), also used by the
  streaming callers, which keep their own `call_streaming` / `begin_call`;
- run one blocking framed call (`plain_backend_call`) and one `*.unload` call
  (`unload_backend_call`);
- decode the result PNG of a region run, refusing any other size (`decode_region_answer_png`).

Key functions:
- `concat_image_mask()`, `map_backend_call_error()`, `plain_backend_call()`,
  `unload_backend_call()`, `decode_region_answer_png()`

Notes:
The wire shapes belong to the BACKEND: the blob order is split there by the `image_len` /
`mask_len` header ints each caller builds, and the result PNG travels in the RESPONSE BLOB.
Error texts are existing `cleaning.inpaint.*` keys and the shared offline message; a caller
never words a call failure of its own. The mapping keeps the backend's message verbatim, maps an
aborted request to `cleaning.inpaint.request_aborted_error` and an unreachable backend to the
shared offline message; it is re-exported as `map_call_error` by
`ai_editor/engines/shared/stream_progress.rs` and as `map_watermark_call_error` by
`mask_generation.rs`. `unload_backend_call` reads the `unloaded` flag (missing = `false`);
`decode_region_answer_png` refuses an empty, corrupt or other-size PNG and never rescales.

Transport shapes of the cleaning tools (all through `ms_backend_ipc::shared_client()`): a method
that answers once uses `call` (this file: the `mask_inpaint` engines' runs, the two
`inpaint.lama_*` methods, every query / unload); a method that streams progress or preview frames
uses `call_streaming` with a progress callback (`inpaint.sdxl`, `inpaint.flux_fill`, the
`watermark.*` runs, the streaming detector of mask generation); a method that must also be
STOPPABLE backend-side uses `begin_call` + `wait_streaming` (the large-model engines through the
shared `stream_call`: FLUX.2 klein and the reference-edit models; `call_streaming` never exposes
the request id `Client::cancel` needs). Streaming callers use only this file's mapping.
*/

use ms_backend_ipc::{self as backend_ipc, CallError};
use ms_local_ai::backend_health::ai_backend_offline_error;
use eframe::egui;
use serde_json::Value;
use web_time::Duration;

/// Concatenates the region PNG and the mask PNG into the two-image request blob:
/// exactly `image_png ++ mask_png`. The receiver splits it by the `image_len` / `mask_len`
/// header fields the caller sends alongside.
#[must_use]
pub(in crate::tools) fn concat_image_mask(image_png: &[u8], mask_png: &[u8]) -> Vec<u8> {
    let mut blob = Vec::with_capacity(image_png.len().saturating_add(mask_png.len()));
    blob.extend_from_slice(image_png);
    blob.extend_from_slice(mask_png);
    blob
}

/// The user-facing message of a failed backend call.
///
/// - `Error`       -> the backend's own message, verbatim.
/// - `Interrupted` -> the transient-abort wording (`cleaning.inpaint.request_aborted_error`).
/// - `Transport`   -> the unified "backend offline" message, because a framing or connect
///   failure means the process is not there, not that the model failed.
#[must_use]
pub(in crate::tools) fn map_backend_call_error(err: CallError) -> String {
    match err {
        CallError::Error(msg) => msg,
        CallError::Interrupted(msg) => tf!("cleaning.inpaint.request_aborted_error", msg = msg),
        CallError::Transport(_) => ai_backend_offline_error().to_string(),
    }
}

/// Issues one blocking framed call of `method` and returns the response header and the
/// response blob (raw bytes; a result PNG travels there). Worker thread only.
///
/// `timeout` bounds the wait for the answer.
///
/// # Errors
/// The offline message when there is no backend client, otherwise the mapping of
/// [`map_backend_call_error`].
pub(in crate::tools) fn plain_backend_call(
    method: &str,
    header: Value,
    blob: &[u8],
    timeout: Duration,
) -> Result<(Value, Vec<u8>), String> {
    let client = backend_ipc::shared_client().map_err(|_| ai_backend_offline_error().to_string())?;
    client.call(method, header, blob, timeout).map_err(map_backend_call_error)
}

/// Issues one `*.unload` call (empty header, no blob) and returns the backend's `unloaded`
/// flag: `false` means "nothing was resident" (or the flag was missing), which is not a
/// failure. Worker thread only.
///
/// # Errors
/// As [`plain_backend_call`].
pub(in crate::tools) fn unload_backend_call(method: &str, timeout: Duration) -> Result<bool, String> {
    let (header, _blob) = plain_backend_call(method, serde_json::json!({}), &[], timeout)?;
    Ok(unloaded_flag(&header))
}

/// Reads the `unloaded` flag of an unload answer; a missing or non-bool field reads `false`.
#[must_use]
fn unloaded_flag(header: &Value) -> bool {
    header.get("unloaded").and_then(Value::as_bool).unwrap_or(false)
}

/// Decodes the result PNG of a region run into an image exactly `width` x `height`.
///
/// Never rescales: the host writes the result back into exactly the frame rectangle it handed
/// over, so an image of another size is a failure, not a hint.
///
/// # Errors
/// `cleaning.inpaint.no_png_result_error` for empty bytes, `corrupt_png_error` when the bytes
/// do not decode, `unexpected_size_error` for any other size.
pub(in crate::tools) fn decode_region_answer_png(
    bytes: &[u8],
    width: usize,
    height: usize,
) -> Result<egui::ColorImage, String> {
    if bytes.is_empty() {
        return Err(t!("cleaning.inpaint.no_png_result_error").to_string());
    }
    let out_rgba = image::load_from_memory(bytes)
        .map_err(|err| tf!("cleaning.inpaint.corrupt_png_error", err = err))?
        .to_rgba8();
    let out_w = usize::try_from(out_rgba.width()).unwrap_or(usize::MAX);
    let out_h = usize::try_from(out_rgba.height()).unwrap_or(usize::MAX);
    if out_w != width || out_h != height {
        return Err(tf!("cleaning.inpaint.unexpected_size_error", out_w = out_w, out_h = out_h, width = width, height = height));
    }
    Ok(egui::ColorImage::from_rgba_unmultiplied([out_w, out_h], out_rgba.as_raw()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A `width` x `height` PNG filled with one colour.
    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(width, height, image::Rgba([1, 2, 3, 255])))
            .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
            .expect("encode test PNG");
        bytes
    }

    /// The request blob is `image_png ++ mask_png` in that exact order, nothing added.
    #[test]
    fn blob_concat_orders_image_then_mask() {
        let image_png = b"IMAGE_PNG_BYTES".to_vec();
        let mask_png = b"MASK".to_vec();
        let blob = concat_image_mask(&image_png, &mask_png);
        assert_eq!(blob.len(), image_png.len() + mask_png.len());
        assert_eq!(&blob[..image_png.len()], image_png.as_slice());
        assert_eq!(&blob[image_png.len()..], mask_png.as_slice());
        assert_eq!(concat_image_mask(&[], &[]), Vec::<u8>::new());
    }

    /// The mapping keeps the backend message verbatim, pins the interrupt wording to its exact
    /// catalog key and turns any transport failure into the unified offline message.
    #[test]
    fn call_error_mapping_preserves_messages() {
        assert_eq!(map_backend_call_error(CallError::Error("boom".to_string())), "boom");
        assert_eq!(
            map_backend_call_error(CallError::Interrupted("MARKER".to_string())),
            tf!("cleaning.inpaint.request_aborted_error", msg = "MARKER")
        );
        assert_eq!(map_backend_call_error(CallError::Transport("dead".to_string())), ai_backend_offline_error());
    }

    /// The unload answer's flag is read as sent; a missing or malformed one is `false`.
    #[test]
    fn unloaded_flag_defaults_to_false() {
        assert!(unloaded_flag(&json!({ "unloaded": true })));
        assert!(!unloaded_flag(&json!({ "unloaded": false })));
        assert!(!unloaded_flag(&json!({})));
        assert!(!unloaded_flag(&json!({ "unloaded": "yes" })));
    }

    /// An exact-size answer decodes to that size with its pixels.
    #[test]
    fn decode_accepts_the_exact_size() {
        let image = decode_region_answer_png(&png(2, 2), 2, 2).expect("exact size decodes");
        assert_eq!(image.size, [2, 2]);
        assert_eq!(image.pixels[0], egui::Color32::from_rgba_unmultiplied(1, 2, 3, 255));
    }

    /// Empty bytes, undecodable bytes and any other size each give their own message.
    #[test]
    fn decode_refuses_empty_corrupt_and_wrong_size() {
        assert_eq!(decode_region_answer_png(&[], 2, 2), Err(t!("cleaning.inpaint.no_png_result_error").to_string()));

        let decode_err = image::load_from_memory(b"not a png").expect_err("not a PNG");
        assert_eq!(
            decode_region_answer_png(b"not a png", 2, 2),
            Err(tf!("cleaning.inpaint.corrupt_png_error", err = decode_err))
        );

        assert_eq!(
            decode_region_answer_png(&png(2, 2), 3, 2),
            Err(tf!("cleaning.inpaint.unexpected_size_error", out_w = 2, out_h = 2, width = 3, height = 2))
        );
    }
}
