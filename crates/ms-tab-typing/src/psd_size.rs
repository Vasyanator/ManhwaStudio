/*
File: crates/ms-tab-typing/src/psd_size.rs

Purpose:
The ONE owner of the Photoshop container decision of the typing export: whether a page is written
as a classic `.psd`, as a large-document `.psb`, or refused before anything is written. Pure numbers:
no egui, no I/O, no logging, no `ag-psd` types (the caller describes its layers as
`PsdLayerExtent`s).

Key structures:
- `PsdContainer`: `Psd` / `Psb`, with the file extension each is written under.
- `PsdLayerExtent`: one layer record's own pixel box and channel count.
- `PsdSizeEstimate`: conservative upper bounds of the whole file, of the layer-and-mask section and
  of the largest single layer channel.
- `PsdSizeError`: why a page cannot be written at all.

Key functions:
- `estimate_psd_encoded_bytes()`: the upper-bound estimate (saturating `u64` arithmetic).
- `choose_psd_container()`: the rule over that estimate.

Notes:
The rule comes from the format and from the `ag-psd` writer the export uses (read, not copied):
- `ag-psd` refuses (panics) a side above 30000 px unless PSB is requested; readers refuse PSB sides
  above 300000 px.
- Classic PSD lengths are signed 32-bit in many readers, so a file that could pass 2 GiB (with a
  1 MiB safety margin) is written as PSB.
- The `ag-psd` port writes PSB section lengths and per-channel lengths as `u32`, so anything that
  could reach 4 GiB in any of those fields would be silently corrupted; such a page is refused.
  Removal condition: an `ag-psd` release that writes 64-bit PSB lengths.
The estimate charges every channel PackBits' worst case (raw row bytes plus one header byte per 128
bytes) plus a 4-byte row-count entry per row (the PSB width; PSD uses 2), so it is an upper bound
for either container and the decision never depends on the container it decides.
*/

/// Largest side, in pixels, a classic `.psd` may have (Photoshop's limit, enforced by `ag-psd`).
pub(crate) const PSD_MAX_SIDE_PX: u32 = 30_000;
/// Largest side, in pixels, a `.psb` may have (readers reject larger documents).
pub(crate) const PSB_MAX_SIDE_PX: u32 = 300_000;
/// Largest file a classic `.psd` may be: readers parse its lengths as signed 32-bit values.
pub(crate) const PSD_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Safety margin added to the estimate before it is compared with [`PSD_MAX_BYTES`].
pub(crate) const SIZE_MARGIN_BYTES: u64 = 1024 * 1024;
/// First length the `ag-psd` port cannot write: it stores PSB section and channel lengths as `u32`.
pub(crate) const PSB_MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Allowance for one layer record's non-pixel bytes: bounds, channel table, blend data, name and
/// the additional-info blocks, of which the editable text data (`TySh` with its engine data) is by
/// far the largest. Generous on purpose; it only has to stay an upper bound.
const LAYER_RECORD_ALLOWANCE_BYTES: u64 = 256 * 1024;
/// Allowance for everything outside the layer records and the composite: file header, colour mode
/// data, image resources, global layer mask info, document-level additional info.
const DOCUMENT_OVERHEAD_BYTES: u64 = 1024 * 1024;
/// Channels of the composite image (RGB plus the global alpha the export always writes).
const COMPOSITE_CHANNELS: u64 = 4;
/// Bytes of one row-count entry in an RLE channel's row table (PSB width; PSD uses 2).
const ROW_COUNT_ENTRY_BYTES: u64 = 4;
/// Bytes of the compression code in front of every channel.
const COMPRESSION_CODE_BYTES: u64 = 2;
/// PackBits emits at most one header byte per 128 literal bytes.
const PACKBITS_RUN_BYTES: u64 = 128;

/// The Photoshop container a page is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PsdContainer {
    /// Classic Photoshop document (`.psd`).
    Psd,
    /// Large document format (`.psb`).
    Psb,
}

impl PsdContainer {
    /// The file extension (lowercase, without the dot) a page in this container is written under.
    #[must_use]
    pub(crate) fn extension(self) -> &'static str {
        match self {
            Self::Psd => "psd",
            Self::Psb => "psb",
        }
    }
}

/// One layer record as the writer will store it: its OWN pixel box (not the page's) and the number
/// of channels written for it, masks counted as channels. A group or divider record is `0 x 0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PsdLayerExtent {
    /// Width of the layer's pixel box.
    pub(crate) width: u32,
    /// Height of the layer's pixel box.
    pub(crate) height: u32,
    /// Channels written for the layer (RGBA = 4, plus one per mask).
    pub(crate) channels: u8,
}

/// Conservative upper bounds of the encoded document, each saturating at `u64::MAX`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PsdSizeEstimate {
    /// The whole file.
    pub(crate) total_bytes: u64,
    /// The layer-and-mask information section (layer records plus layer channel data).
    pub(crate) layer_info_bytes: u64,
    /// The largest single layer channel (compression code, row table and data).
    pub(crate) max_channel_bytes: u64,
}

/// Which length of a [`PsdSizeEstimate`] could not be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PsdLengthField {
    /// The whole file.
    Total,
    /// The layer-and-mask information section.
    LayerInfo,
    /// One layer channel.
    Channel,
}

/// Why a page cannot be written as a Photoshop file at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum PsdSizeError {
    /// A side exceeds what any PSB reader accepts.
    #[error("page {width}x{height} px exceeds the PSB side limit of {max} px")]
    SideTooLarge {
        /// Page width in pixels.
        width: u32,
        /// Page height in pixels.
        height: u32,
        /// The limit, [`PSB_MAX_SIDE_PX`].
        max: u32,
    },
    /// A length could reach 4 GiB, which the PSD writer would truncate to 32 bits.
    #[error("estimated {field:?} length of {bytes} bytes reaches the writable limit of {max} bytes")]
    LengthTooLarge {
        /// The length that is too large.
        field: PsdLengthField,
        /// Its estimated upper bound.
        bytes: u64,
        /// The limit, [`PSB_MAX_BYTES`].
        max: u64,
    },
}

/// Upper bound of one RLE channel of `width x height` pixels: compression code, row table and
/// PackBits' worst case per row.
fn channel_bytes_upper_bound(width: u32, height: u32) -> u64 {
    let width = u64::from(width);
    let rows = u64::from(height);
    let row_bytes = width.saturating_add(width / PACKBITS_RUN_BYTES).saturating_add(2);
    rows.saturating_mul(row_bytes).saturating_add(rows.saturating_mul(ROW_COUNT_ENTRY_BYTES)).saturating_add(COMPRESSION_CODE_BYTES)
}

/// Estimates the encoded size of a page document of `page` = `[width, height]` pixels holding
/// `layers` (every record the writer emits, groups and their dividers included) plus the
/// 4-channel composite.
///
/// The result is a conservative UPPER bound for either container (see the file header); every sum
/// and product saturates at `u64::MAX` instead of overflowing.
#[must_use]
pub(crate) fn estimate_psd_encoded_bytes(page: [u32; 2], layers: &[PsdLayerExtent]) -> PsdSizeEstimate {
    let mut layer_info_bytes: u64 = 0;
    let mut max_channel_bytes: u64 = 0;
    for layer in layers {
        let channel = channel_bytes_upper_bound(layer.width, layer.height);
        max_channel_bytes = max_channel_bytes.max(channel);
        let pixels = channel.saturating_mul(u64::from(layer.channels));
        layer_info_bytes = layer_info_bytes.saturating_add(LAYER_RECORD_ALLOWANCE_BYTES).saturating_add(pixels);
    }
    let composite = channel_bytes_upper_bound(page[0], page[1]).saturating_mul(COMPOSITE_CHANNELS);
    let total_bytes = layer_info_bytes.saturating_add(composite).saturating_add(DOCUMENT_OVERHEAD_BYTES);
    PsdSizeEstimate { total_bytes, layer_info_bytes, max_channel_bytes }
}

/// Chooses the container a page of `page` = `[width, height]` pixels with this `estimate` is
/// written in:
/// 1. refused when a side exceeds [`PSB_MAX_SIDE_PX`] or any of the three estimated lengths reaches
///    [`PSB_MAX_BYTES`];
/// 2. else `Psb` when a side exceeds [`PSD_MAX_SIDE_PX`] or `total_bytes + SIZE_MARGIN_BYTES`
///    exceeds [`PSD_MAX_BYTES`];
/// 3. else `Psd`.
///
/// # Errors
/// `PsdSizeError::SideTooLarge` for rule 1's side test, `PsdSizeError::LengthTooLarge` naming the
/// first length (total, layer info, channel) that reaches 4 GiB.
pub(crate) fn choose_psd_container(page: [u32; 2], estimate: &PsdSizeEstimate) -> Result<PsdContainer, PsdSizeError> {
    let [width, height] = page;
    if width > PSB_MAX_SIDE_PX || height > PSB_MAX_SIDE_PX {
        return Err(PsdSizeError::SideTooLarge { width, height, max: PSB_MAX_SIDE_PX });
    }
    let lengths = [
        (PsdLengthField::Total, estimate.total_bytes),
        (PsdLengthField::LayerInfo, estimate.layer_info_bytes),
        (PsdLengthField::Channel, estimate.max_channel_bytes),
    ];
    if let Some((field, bytes)) = lengths.into_iter().find(|(_, bytes)| *bytes >= PSB_MAX_BYTES) {
        return Err(PsdSizeError::LengthTooLarge { field, bytes, max: PSB_MAX_BYTES });
    }
    if width > PSD_MAX_SIDE_PX || height > PSD_MAX_SIDE_PX || estimate.total_bytes.saturating_add(SIZE_MARGIN_BYTES) > PSD_MAX_BYTES {
        return Ok(PsdContainer::Psb);
    }
    Ok(PsdContainer::Psd)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An estimate whose three lengths are all `bytes`.
    fn flat_estimate(bytes: u64) -> PsdSizeEstimate {
        PsdSizeEstimate { total_bytes: bytes, layer_info_bytes: bytes, max_channel_bytes: bytes }
    }

    /// The export's typical stack for a page: source and клин (full page) plus one text layer.
    fn typical_layers(page: [u32; 2]) -> Vec<PsdLayerExtent> {
        vec![
            PsdLayerExtent { width: page[0], height: page[1], channels: 4 },
            PsdLayerExtent { width: page[0], height: page[1], channels: 4 },
            PsdLayerExtent { width: 0, height: 0, channels: 4 },
            PsdLayerExtent { width: 300, height: 200, channels: 4 },
            PsdLayerExtent { width: 0, height: 0, channels: 4 },
        ]
    }

    #[test]
    fn side_of_30000_stays_psd_and_30001_on_either_side_is_psb() {
        let small = flat_estimate(1024);
        assert_eq!(choose_psd_container([30_000, 30_000], &small), Ok(PsdContainer::Psd));
        assert_eq!(choose_psd_container([30_001, 100], &small), Ok(PsdContainer::Psb));
        assert_eq!(choose_psd_container([100, 30_001], &small), Ok(PsdContainer::Psb));
    }

    #[test]
    fn a_760_by_30001_webtoon_page_is_written_as_psb() {
        let page = [760, 30_001];
        let estimate = estimate_psd_encoded_bytes(page, &typical_layers(page));
        assert!(estimate.total_bytes + SIZE_MARGIN_BYTES <= PSD_MAX_BYTES, "the size alone would fit a PSD: {estimate:?}");
        let container = choose_psd_container(page, &estimate);
        assert_eq!(container, Ok(PsdContainer::Psb));
        assert_eq!(container.map(PsdContainer::extension), Ok("psb"));
        assert_eq!(PsdContainer::Psd.extension(), "psd");
    }

    #[test]
    fn the_two_gib_threshold_includes_the_margin() {
        let page = [800, 1200];
        let at_limit = PSD_MAX_BYTES - SIZE_MARGIN_BYTES;
        let below = PsdSizeEstimate { total_bytes: at_limit, layer_info_bytes: 1, max_channel_bytes: 1 };
        assert_eq!(choose_psd_container(page, &below), Ok(PsdContainer::Psd));
        let above = PsdSizeEstimate { total_bytes: at_limit + 1, ..below };
        assert_eq!(choose_psd_container(page, &above), Ok(PsdContainer::Psb));
    }

    #[test]
    fn every_length_is_refused_at_exactly_four_gib_and_psb_just_below() {
        let page = [800, 1200];
        for field in [PsdLengthField::Total, PsdLengthField::LayerInfo, PsdLengthField::Channel] {
            // Only the field under test is large, so the refusal must name exactly it.
            let with = |bytes: u64| {
                let mut estimate = flat_estimate(1);
                match field {
                    PsdLengthField::Total => estimate.total_bytes = bytes,
                    PsdLengthField::LayerInfo => estimate.layer_info_bytes = bytes,
                    PsdLengthField::Channel => estimate.max_channel_bytes = bytes,
                }
                estimate
            };
            assert_eq!(choose_psd_container(page, &with(PSB_MAX_BYTES)), Err(PsdSizeError::LengthTooLarge { field, bytes: PSB_MAX_BYTES, max: PSB_MAX_BYTES }), "{field:?}");
            let just_below = choose_psd_container(page, &with(PSB_MAX_BYTES - 1));
            let expected = if field == PsdLengthField::Total { PsdContainer::Psb } else { PsdContainer::Psd };
            assert_eq!(just_below, Ok(expected), "{field:?}: below 4 GiB is writable; only the total selects PSB");
        }
        // A real estimate below 4 GiB everywhere but above 2 GiB in total is PSB.
        assert_eq!(choose_psd_container(page, &flat_estimate(PSB_MAX_BYTES - 1)), Ok(PsdContainer::Psb));
    }

    #[test]
    fn a_side_above_300000_is_refused() {
        let small = flat_estimate(1024);
        assert_eq!(choose_psd_container([300_000, 10], &small), Ok(PsdContainer::Psb));
        assert_eq!(choose_psd_container([10, 300_001], &small), Err(PsdSizeError::SideTooLarge { width: 10, height: 300_001, max: PSB_MAX_SIDE_PX }));
        assert_eq!(choose_psd_container([300_001, 10], &small), Err(PsdSizeError::SideTooLarge { width: 300_001, height: 10, max: PSB_MAX_SIDE_PX }));
    }

    #[test]
    fn huge_inputs_saturate_instead_of_overflowing() {
        let page = [u32::MAX, u32::MAX];
        let layers = vec![PsdLayerExtent { width: u32::MAX, height: u32::MAX, channels: u8::MAX }; 10_000];
        let estimate = estimate_psd_encoded_bytes(page, &layers);
        assert_eq!(estimate.total_bytes, u64::MAX);
        assert_eq!(estimate.layer_info_bytes, u64::MAX);
        assert_eq!(estimate.max_channel_bytes, u64::MAX);
        assert!(matches!(choose_psd_container(page, &estimate), Err(PsdSizeError::SideTooLarge { .. })));
        // Many empty records are charged their allowance each, without overflow.
        let records = vec![PsdLayerExtent { width: 0, height: 0, channels: 4 }; 10_000];
        let estimate = estimate_psd_encoded_bytes([1, 1], &records);
        assert_eq!(estimate.layer_info_bytes, 10_000 * (LAYER_RECORD_ALLOWANCE_BYTES + 4 * COMPRESSION_CODE_BYTES));
    }

    #[test]
    fn channel_bound_covers_the_packbits_worst_case_and_row_table() {
        // 1 row of 128 px: 128 literal bytes need 1 header byte; 4-byte row entry; 2-byte code.
        assert!(channel_bytes_upper_bound(128, 1) >= 128 + 1 + 4 + 2);
        assert_eq!(channel_bytes_upper_bound(0, 0), COMPRESSION_CODE_BYTES);
        assert_eq!(channel_bytes_upper_bound(10, 3), 3 * (10 + 2) + 3 * 4 + 2);
    }
}
