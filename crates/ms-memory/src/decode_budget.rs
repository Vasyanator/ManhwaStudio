/*
File: crates/ms-memory/src/decode_budget.rs

Purpose:
The one owner of the memory-budget rule for decoding a source image of unbounded size (the New
Project window's imports and its clipboard paste): how much of the available host memory one
decode may use, the floor that keeps every page-sized image decodable, the bytes an import is
counted as holding, and the allocation headroom a codec gets once the image was admitted.

Key items:
- `DECODE_BUDGET_FLOOR_BYTES`: the floor (the page decoder's own allocation budget).
- `decode_budget_from_available()`: the pure rule; `current_decode_budget()`: rule over the probe.
- `image_import_peak_bytes()`: native decode + two RGBA8 buffers.
- `decoder_max_alloc()`: the codec's `max_alloc` for an admitted image.

Notes:
Pure numbers: no image crate, no pixels. Callers that decode concurrently must share the
budget themselves (the launcher reserves admitted bytes in `new_project/intake_decode.rs`).
*/

/// Lowest decode budget ever returned: 1.6 GB, the page decoder's allocation budget
/// (`ms_page_ops::page_decode::PAGE_DECODE_MAX_ALLOC_BYTES`, 200 M pixels x 8 bytes, which asserts
/// at compile time that it equals this value). With it a budgeted decode never refuses an image
/// the page decoder would accept, even when the memory probe reports less free memory.
pub const DECODE_BUDGET_FLOOR_BYTES: u64 = 1_600_000_000;

/// Memory always left free for the rest of the program and the system, at minimum (1 GiB).
const MIN_RESERVE_BYTES: u64 = 1 << 30;

/// The share of available memory left free when it exceeds [`MIN_RESERVE_BYTES`]: one quarter.
const RESERVE_DIVISOR: u64 = 4;

/// Bytes per pixel of an RGBA8 buffer.
const RGBA8_BYTES_PER_PIXEL: u64 = 4;

/// Fixed part of the codec headroom of [`decoder_max_alloc`] (64 MiB).
const DECODER_HEADROOM_FIXED_BYTES: u64 = 64 << 20;

/// The decode budget for `available_bytes` of available host memory.
///
/// Rule: keep the larger of a quarter of the available memory and 1 GiB free; the rest is the
/// budget, never below [`DECODE_BUDGET_FLOOR_BYTES`]. `None` (memory unknown) gives the floor.
#[must_use]
pub fn decode_budget_from_available(available_bytes: Option<u64>) -> u64 {
    let Some(available) = available_bytes else {
        return DECODE_BUDGET_FLOOR_BYTES;
    };
    let reserve = (available / RESERVE_DIVISOR).max(MIN_RESERVE_BYTES);
    available.saturating_sub(reserve).max(DECODE_BUDGET_FLOOR_BYTES)
}

/// [`decode_budget_from_available`] over the current probe ([`crate::current_memory_availability`],
/// which logs its own failure). Blocking only for a file read or one OS call.
#[must_use]
pub fn current_decode_budget() -> u64 {
    decode_budget_from_available(crate::current_memory_availability().map(|memory| memory.available_bytes))
}

/// Bytes an import of a `width` x `height` image is counted as holding at its peak, given the
/// native decode size `native_bytes`: the native buffer, its RGBA8 conversion and one more RGBA8
/// copy (the preview tiles). Saturates at `u64::MAX`, which no budget admits.
#[must_use]
pub fn image_import_peak_bytes(width: u32, height: u32, native_bytes: u64) -> u64 {
    let rgba8 = u64::from(width).saturating_mul(u64::from(height)).saturating_mul(RGBA8_BYTES_PER_PIXEL);
    native_bytes.saturating_add(rgba8.saturating_mul(2))
}

/// The `max_alloc` a codec gets for an image already admitted with `needed_bytes`: a quarter more
/// plus 64 MiB (saturating), so the codec's own small allocations never turn a near-budget image
/// into a codec error; the budget decision itself is the caller's typed check.
#[must_use]
pub fn decoder_max_alloc(needed_bytes: u64) -> u64 {
    needed_bytes.saturating_add(needed_bytes / 4).saturating_add(DECODER_HEADROOM_FIXED_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    #[test]
    fn budget_keeps_a_quarter_or_one_gib_free_and_never_drops_below_the_floor() {
        // 32 GiB available: a quarter (8 GiB) is kept.
        assert_eq!(decode_budget_from_available(Some(32 * GIB)), 24 * GIB);
        // 3 GiB available: a quarter is under 1 GiB, so 1 GiB is kept.
        assert_eq!(decode_budget_from_available(Some(3 * GIB)), 2 * GIB);
        // Little or no memory, or an unknown amount: the floor.
        assert_eq!(decode_budget_from_available(Some(GIB)), DECODE_BUDGET_FLOOR_BYTES);
        assert_eq!(decode_budget_from_available(Some(0)), DECODE_BUDGET_FLOOR_BYTES);
        assert_eq!(decode_budget_from_available(None), DECODE_BUDGET_FLOOR_BYTES);
    }

    #[test]
    fn import_peak_counts_native_plus_two_rgba8_and_saturates() {
        // Gray8 10 x 20: 200 native + 2 x 800.
        assert_eq!(image_import_peak_bytes(10, 20, 200), 1_800);
        // RGBA16 10 x 20: 1600 native + 2 x 800.
        assert_eq!(image_import_peak_bytes(10, 20, 1_600), 3_200);
        assert_eq!(image_import_peak_bytes(u32::MAX, u32::MAX, 0), u64::MAX);
        assert_eq!(image_import_peak_bytes(1, 1, u64::MAX), u64::MAX);
    }

    #[test]
    fn codec_headroom_is_a_quarter_plus_64_mib_and_saturates() {
        assert_eq!(decoder_max_alloc(0), 64 << 20);
        assert_eq!(decoder_max_alloc(400), 500 + (64 << 20));
        assert_eq!(decoder_max_alloc(u64::MAX), u64::MAX);
    }
}
