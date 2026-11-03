/*
File: crates/ms-config/src/edit_weight_format.rs

Purpose:
The ONE list of weight formats of the two reference-edit models without native package formats,
Fibo 2.0 Edit Turbo and Qwen Image 2.1 Turbo: the diffusion transformer (DiT: bf16 plus four GGUF
quants) and the Qwen3-VL text encoder (bf16 shards plus two GGUF quants). Both models offer the
same list, so there is one vocabulary; no other crate and nothing in the Python backend enumerates
these formats.

Key items:
- `EditDitFormat`: the DiT format, its frozen wire id (`wire` / `from_wire`), its GGUF quant token
  (`quant_token`), `is_gguf`; `all()` is the quality order, best first.
- `EditEncoderFormat`: the text-encoder format, same surface.

Notes:
- The files behind each format are pinned in `ms_sysprobe::ai_models::external_catalog`
  (`fibo2_edit_package_specs`, `qwen_image21_package_specs`); its tests require every format to
  resolve to a spec.
- Wire ids are persisted in the engines' settings files and sent to the backend: frozen.
- No `Default`: an engine's default format is its descriptor's decision, not a fact of this list.
*/

/// The weight format of the Fibo 2.0 Edit Turbo or Qwen Image 2.1 Turbo diffusion transformer.
///
/// `Bf16` is the Comfy-Org single file; the GGUF variants are single files dequantized per forward
/// by the backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EditDitFormat {
    /// Full precision bf16 single file.
    Bf16,
    /// GGUF `Q8_0`.
    Q80,
    /// GGUF `Q6_K`.
    Q6K,
    /// GGUF `Q5_K_M`.
    Q5KM,
    /// GGUF `Q4_K_M`.
    Q4KM,
}

/// Every DiT format, best quality first.
const ALL_DIT_FORMATS: [EditDitFormat; 5] = [EditDitFormat::Bf16, EditDitFormat::Q80, EditDitFormat::Q6K, EditDitFormat::Q5KM, EditDitFormat::Q4KM];

impl EditDitFormat {
    /// Every DiT format, best quality first (the order format rows and refusal suggestions use).
    #[must_use]
    pub fn all() -> &'static [Self] {
        &ALL_DIT_FORMATS
    }

    /// The frozen id this format is persisted and sent on the wire with (matches
    /// `^[a-z0-9_]{1,32}$`). A literal by design: never localized, never renamed.
    #[must_use]
    pub fn wire(self) -> &'static str {
        match self {
            Self::Bf16 => "bf16",
            Self::Q80 => "q8_0",
            Self::Q6K => "q6_k",
            Self::Q5KM => "q5_k_m",
            Self::Q4KM => "q4_k_m",
        }
    }

    /// Parses a persisted or received id (surrounding whitespace ignored, otherwise exact).
    /// `None` for an unknown id; the caller decides the fallback.
    #[must_use]
    pub fn from_wire(value: &str) -> Option<Self> {
        let value = value.trim();
        ALL_DIT_FORMATS.into_iter().find(|format| format.wire() == value)
    }

    /// The llama.cpp quantization name of a GGUF format (`"Q8_0"`, …), `None` for `Bf16`. A
    /// technical token shown as is in the UI.
    #[must_use]
    pub fn quant_token(self) -> Option<&'static str> {
        match self {
            Self::Bf16 => None,
            Self::Q80 => Some("Q8_0"),
            Self::Q6K => Some("Q6_K"),
            Self::Q5KM => Some("Q5_K_M"),
            Self::Q4KM => Some("Q4_K_M"),
        }
    }

    /// Whether the DiT is a GGUF file.
    #[must_use]
    pub fn is_gguf(self) -> bool {
        self.quant_token().is_some()
    }
}

/// The weight format of the Qwen3-VL text encoder of Fibo 2.0 Edit Turbo or Qwen Image 2.1 Turbo.
///
/// `Bf16` is the official repository's shards, vision tower included; a GGUF variant is the text
/// half only and needs the separate vision file (`*_VISION_PATH` of the catalog), because both
/// models take every reference through the vision tower too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EditEncoderFormat {
    /// Unquantized bf16 safetensors shards (`text_encoder/`).
    Bf16,
    /// GGUF `Q8_0`.
    Q80,
    /// GGUF `Q4_K_M`.
    Q4KM,
}

/// Every encoder format, best quality first.
const ALL_ENCODER_FORMATS: [EditEncoderFormat; 3] = [EditEncoderFormat::Bf16, EditEncoderFormat::Q80, EditEncoderFormat::Q4KM];

impl EditEncoderFormat {
    /// Every encoder format, best quality first.
    #[must_use]
    pub fn all() -> &'static [Self] {
        &ALL_ENCODER_FORMATS
    }

    /// The frozen id this format is persisted and sent on the wire with (matches
    /// `^[a-z0-9_]{1,32}$`). A literal by design: never localized, never renamed.
    #[must_use]
    pub fn wire(self) -> &'static str {
        match self {
            Self::Bf16 => "bf16",
            Self::Q80 => "q8_0",
            Self::Q4KM => "q4_k_m",
        }
    }

    /// Parses a persisted or received id (surrounding whitespace ignored, otherwise exact).
    /// `None` for an unknown id; the caller decides the fallback.
    #[must_use]
    pub fn from_wire(value: &str) -> Option<Self> {
        let value = value.trim();
        ALL_ENCODER_FORMATS.into_iter().find(|format| format.wire() == value)
    }

    /// The llama.cpp quantization name of a GGUF format (`"Q8_0"`, `"Q4_K_M"`), `None` for
    /// `Bf16`. A technical token shown as is in the UI.
    #[must_use]
    pub fn quant_token(self) -> Option<&'static str> {
        match self {
            Self::Bf16 => None,
            Self::Q80 => Some("Q8_0"),
            Self::Q4KM => Some("Q4_K_M"),
        }
    }

    /// Whether the encoder is a single GGUF file rather than the bf16 shards folder.
    #[must_use]
    pub fn is_gguf(self) -> bool {
        self.quant_token().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Asserts the wire-id grammar `^[a-z0-9_]{1,32}$`.
    fn assert_wire_grammar(id: &str) {
        assert!(!id.is_empty() && id.len() <= 32, "{id}");
        assert!(id.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'), "{id}");
    }

    #[test]
    fn dit_wire_ids_round_trip_and_are_frozen() {
        let ids: Vec<&str> = EditDitFormat::all().iter().map(|format| format.wire()).collect();
        assert_eq!(ids, ["bf16", "q8_0", "q6_k", "q5_k_m", "q4_k_m"]);
        for &format in EditDitFormat::all() {
            assert_eq!(EditDitFormat::from_wire(format.wire()), Some(format));
            assert_wire_grammar(format.wire());
            assert_eq!(format.is_gguf(), format != EditDitFormat::Bf16);
            if let Some(token) = format.quant_token() {
                // The token is the wire id in upper case: one spelling, two casings.
                assert_eq!(token.to_ascii_lowercase(), format.wire());
            }
        }
        assert_eq!(EditDitFormat::from_wire(" q6_k "), Some(EditDitFormat::Q6K));
        assert_eq!(EditDitFormat::from_wire("Q8_0"), None);
        assert_eq!(EditDitFormat::from_wire("fp8r"), None, "the BFL formats belong to FLUX.3 alone");
        assert_eq!(EditDitFormat::from_wire(""), None);
    }

    #[test]
    fn encoder_wire_ids_round_trip_and_are_frozen() {
        let ids: Vec<&str> = EditEncoderFormat::all().iter().map(|format| format.wire()).collect();
        assert_eq!(ids, ["bf16", "q8_0", "q4_k_m"]);
        for &format in EditEncoderFormat::all() {
            assert_eq!(EditEncoderFormat::from_wire(format.wire()), Some(format));
            assert_wire_grammar(format.wire());
            assert_eq!(format.is_gguf(), format != EditEncoderFormat::Bf16);
            if let Some(token) = format.quant_token() {
                assert_eq!(token.to_ascii_lowercase(), format.wire());
            }
        }
        assert_eq!(EditEncoderFormat::from_wire(" q4_k_m "), Some(EditEncoderFormat::Q4KM));
        assert_eq!(EditEncoderFormat::from_wire("q6_k"), None);
        assert_eq!(EditEncoderFormat::from_wire(""), None);
    }

    /// Every encoder id is also a DiT id with the same token (one vocabulary).
    #[test]
    fn encoder_ids_are_dit_ids() {
        for &format in EditEncoderFormat::all() {
            let dit = EditDitFormat::from_wire(format.wire());
            assert_eq!(dit.map(EditDitFormat::quant_token), Some(format.quant_token()), "{format:?}");
        }
    }
}
