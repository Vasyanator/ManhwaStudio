/*
File: crates/ms-config/src/flux1_fill.rs

Purpose:
The ONE list of FLUX.1 Fill GGUF quants. No other crate and nothing in the Python backend may
enumerate them once their consumers moved here; an unknown quant is refused, never mapped to a
default.

Key items:
- `Flux1FillQuant`: one quant, its frozen token (`wire`, `from_key`); `all()` runs small to large.

Notes:
- The file of each quant is pinned in `ms_sysprobe::ai_models::external_catalog`
  (`flux1_fill_gguf_spec`); its tests require every quant to resolve to one spec.
- The tokens are persisted in the tool's settings and sent to the backend: frozen.
*/

/// One GGUF quantization of the FLUX.1 Fill transformer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Flux1FillQuant {
    /// `Q3_K_S`.
    Q3KS,
    /// `Q4_0`.
    Q40,
    /// `Q4_1`.
    Q41,
    /// `Q4_K_S`.
    Q4KS,
    /// `Q5_0`.
    Q50,
    /// `Q5_1`.
    Q51,
    /// `Q5_K_S`.
    Q5KS,
    /// `Q6_K`.
    Q6K,
    /// `Q8_0`, the best quality (about 12.7 GB).
    #[default]
    Q80,
}

impl Flux1FillQuant {
    /// Every quant, smallest file first.
    #[must_use]
    pub const fn all() -> &'static [Self] {
        &[Self::Q3KS, Self::Q40, Self::Q41, Self::Q4KS, Self::Q50, Self::Q51, Self::Q5KS, Self::Q6K, Self::Q80]
    }

    /// The frozen token: the quant in the upstream file name, persisted and sent to the backend.
    #[must_use]
    pub const fn wire(self) -> &'static str {
        match self {
            Self::Q3KS => "Q3_K_S",
            Self::Q40 => "Q4_0",
            Self::Q41 => "Q4_1",
            Self::Q4KS => "Q4_K_S",
            Self::Q50 => "Q5_0",
            Self::Q51 => "Q5_1",
            Self::Q5KS => "Q5_K_S",
            Self::Q6K => "Q6_K",
            Self::Q80 => "Q8_0",
        }
    }

    /// Parses a persisted token (trimmed, ASCII case-insensitive); `None` for an unknown one,
    /// which the caller refuses or replaces by its own decision.
    #[must_use]
    pub fn from_key(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        Self::all().iter().copied().find(|quant| quant.wire().eq_ignore_ascii_case(raw))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_round_trip_and_are_distinct() {
        for &quant in Flux1FillQuant::all() {
            assert_eq!(Flux1FillQuant::from_key(quant.wire()), Some(quant));
        }
        let mut tokens = Flux1FillQuant::all().iter().map(|quant| quant.wire()).collect::<Vec<_>>();
        tokens.sort_unstable();
        tokens.dedup();
        assert_eq!(tokens.len(), Flux1FillQuant::all().len());
    }

    #[test]
    fn from_key_normalizes_and_refuses_the_unknown() {
        assert_eq!(Flux1FillQuant::from_key(" q6_k "), Some(Flux1FillQuant::Q6K));
        assert_eq!(Flux1FillQuant::from_key("Q7_0"), None);
        assert_eq!(Flux1FillQuant::from_key(""), None);
    }

    #[test]
    fn the_default_is_the_best_quant_and_the_order_ends_there() {
        assert_eq!(Flux1FillQuant::default(), Flux1FillQuant::Q80);
        assert_eq!(Flux1FillQuant::all().last(), Some(&Flux1FillQuant::Q80));
    }
}
