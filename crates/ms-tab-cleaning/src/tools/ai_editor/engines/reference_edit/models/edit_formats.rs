/*
File: cleaning/tools/ai_editor/engines/reference_edit/models/edit_formats.rs

Purpose:
The weight formats Fibo 2.0 Edit Turbo and Qwen Image 2.1 Turbo share: one vocabulary
(`ms_config::{EditDitFormat, EditEncoderFormat}`) as `FormatChoice` tables, the way back from a
table row to the config enum, the default selection and the format captions. Both descriptors bind
these items; a test proves the tables equal the vocabulary.

Key items:
- `EDIT_DIT_FORMATS`, `EDIT_ENCODER_FORMATS`, `EDIT_DEFAULT_DIT`, `EDIT_DEFAULT_ENCODER`
- `edit_dit_of()`, `edit_encoder_of()`, `edit_dit_label()`, `edit_dit_hint()`, `edit_encoder_label()`

Notes:
The config enums have no `Default` on purpose (a default is an engine's decision), so the default
selection lives here: a GGUF DiT and a GGUF text encoder, the smallest quants the catalog pins.
The encoder default therefore needs the vision file, which the catalog bundle fetches with it.
*/

// The text encoder is captioned by FLUX.3's rule: the same two captions, one owner.
pub(super) use super::flux3::encoder_name as edit_encoder_label;
use super::*;
use ms_config::{EditDitFormat, EditEncoderFormat};

/// The default DiT of both models.
pub(super) const EDIT_DEFAULT_DIT: FormatChoice = FormatChoice { wire: "q4_k_m", quant: Some("Q4_K_M") };
/// The default text encoder of both models (a GGUF text half plus the vision file).
pub(super) const EDIT_DEFAULT_ENCODER: FormatChoice = FormatChoice { wire: "q4_k_m", quant: Some("Q4_K_M") };

/// Every DiT format, in `EditDitFormat::all` (quality) order; a test pins the agreement.
pub(super) static EDIT_DIT_FORMATS: [FormatChoice; 5] = [
    FormatChoice { wire: "bf16", quant: None },
    FormatChoice { wire: "q8_0", quant: Some("Q8_0") },
    FormatChoice { wire: "q6_k", quant: Some("Q6_K") },
    FormatChoice { wire: "q5_k_m", quant: Some("Q5_K_M") },
    EDIT_DEFAULT_DIT,
];

/// Every text-encoder format, in `EditEncoderFormat::all` order; a test pins the agreement.
pub(super) static EDIT_ENCODER_FORMATS: [FormatChoice; 3] = [FormatChoice { wire: "bf16", quant: None }, FormatChoice { wire: "q8_0", quant: Some("Q8_0") }, EDIT_DEFAULT_ENCODER];

/// The config format of a table row. The tables are the vocabulary (pinned by a test), so the
/// fallback is unreachable for a value that came from one of these descriptors.
pub(super) fn edit_dit_of(format: FormatChoice) -> EditDitFormat {
    EditDitFormat::from_wire(format.wire).unwrap_or(EditDitFormat::Q4KM)
}

/// The config format of an encoder table row, same rule as [`edit_dit_of`].
pub(super) fn edit_encoder_of(format: FormatChoice) -> EditEncoderFormat {
    EditEncoderFormat::from_wire(format.wire).unwrap_or(EditEncoderFormat::Q4KM)
}

/// The localized name of a DiT format: BF16 by its caption, a GGUF one as `GGUF` with its quant
/// token (a technical literal, `dev-docs/i18n_exclusions.md`).
pub(super) fn edit_dit_label(format: FormatChoice) -> String {
    match format.quant {
        None => t!("cleaning.tools.reference_edit.dit_format_bf16_label").to_string(),
        Some(quant) => tf!("cleaning.tools.reference_edit.format_gguf_label", quant = quant),
    }
}

/// The hover of one DiT format row: what choosing it costs.
pub(super) fn edit_dit_hint(format: FormatChoice) -> &'static str {
    if format.is_gguf() { t!("cleaning.tools.reference_edit.format_gguf_hint") } else { t!("cleaning.tools.reference_edit.dit_format_bf16_hint") }
}
