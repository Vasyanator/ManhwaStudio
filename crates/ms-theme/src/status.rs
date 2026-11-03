/*
File: crates/ms-theme/src/status.rs

Purpose:
Status (severity) colours of studio TEXT and labels on dark panels: error, warning, success and
in-progress messages, toasts and status lines; plus the fills of a destructive button at rest and
once armed, the colour of a glyph painted on an error/warning fill (badges), and the translucent
fill that flashes behind a panel section the app draws the user's eye to.

Key structures:
- Severity

Key constants:
- ERROR, WARNING, SUCCESS, INFO, DESTRUCTIVE_IDLE_FILL, DESTRUCTIVE_ARMED_FILL, ON_STATUS_FILL,
  ATTENTION_FLASH_FILL

Notes:
These are panel-text shades, deliberately softer than the canvas chrome in `canvas.rs`, which must
stay readable over arbitrary page images. `ERROR` and `WARNING` are also installed into
`Visuals::error_fg_color` / `warn_fg_color` by `crate::apply`, so `ui.visuals()` agrees with them.
*/

use egui::Color32;

/// Error text: failed operations, rejected input, error toasts.
pub const ERROR: Color32 = Color32::from_rgb(240, 102, 102);

/// Warning text: degraded or partial results, recoverable problems, "check this" notices.
pub const WARNING: Color32 = Color32::from_rgb(225, 180, 60);

/// Success text: completed operations, "saved"/"deleted" confirmations, healthy status.
pub const SUCCESS: Color32 = Color32::from_rgb(42, 168, 88);

/// In-progress / neutral notice text: "loading…", "downloading model…" toasts.
///
/// Taken from the only existing use (`Color32::GOLD`); it sits close to [`WARNING`] and is the
/// first candidate for retuning.
pub const INFO: Color32 = Color32::from_rgb(255, 215, 0);

/// Fill of a two-step destructive button AT REST, before its first click arms it.
///
/// Red already, because the action is destructive whether or not the confirm step has been
/// reached; muted, so [`DESTRUCTIVE_ARMED_FILL`] still reads as an escalation.
pub const DESTRUCTIVE_IDLE_FILL: Color32 = Color32::from_rgb(105, 38, 38);

/// Fill of a destructive button once it is ARMED (second click confirms the deletion).
pub const DESTRUCTIVE_ARMED_FILL: Color32 = Color32::from_rgb(150, 40, 40);

/// A glyph (e.g. the "!" of a warning badge) painted ON a shape filled with [`ERROR`] or
/// [`WARNING`]: white reads on both fills.
pub const ON_STATUS_FILL: Color32 = Color32::WHITE;

/// Background of a panel section the app draws the user's eye to (e.g. the cleaning region
/// editor's «Постобработка» after a generation), painted BEHIND the section's widgets.
///
/// A translucent yellow, premultiplied (rgb 255/205/40 at alpha 0.3): it reads as a highlight on
/// the dark panel while the white widget text over it stays legible. A pulsing caller scales it
/// with `Color32::gamma_multiply`, which keeps it premultiplied.
pub const ATTENTION_FLASH_FILL: Color32 = Color32::from_rgba_unmultiplied_const(255, 205, 40, 77);

/// Severity of a status message; picks its text colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Severity {
    /// Neutral or in-progress notice ([`INFO`]).
    Info,
    /// Completed successfully ([`SUCCESS`]).
    Success,
    /// Recoverable problem or partial result ([`WARNING`]).
    Warning,
    /// Failure ([`ERROR`]).
    Error,
}

impl Severity {
    /// Text colour of a message of this severity, on a dark panel.
    #[must_use]
    pub const fn color(self) -> Color32 {
        match self {
            Self::Info => INFO,
            Self::Success => SUCCESS,
            Self::Warning => WARNING,
            Self::Error => ERROR,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ATTENTION_FLASH_FILL, ERROR, INFO, SUCCESS, Severity, WARNING};

    #[test]
    fn severity_maps_to_its_constant() {
        assert_eq!(Severity::Info.color(), INFO);
        assert_eq!(Severity::Success.color(), SUCCESS);
        assert_eq!(Severity::Warning.color(), WARNING);
        assert_eq!(Severity::Error.color(), ERROR);
    }

    #[test]
    fn severities_are_distinct() {
        let colors = [INFO, SUCCESS, WARNING, ERROR];
        for (i, a) in colors.iter().enumerate() {
            for b in &colors[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    /// The flash fill is translucent (it must not hide the widgets drawn over it) and its
    /// premultiplied channels never exceed its alpha.
    #[test]
    fn the_attention_fill_is_translucent_and_premultiplied() {
        let [r, g, b, a] = ATTENTION_FLASH_FILL.to_array();
        assert!(a > 0 && a < 128, "alpha {a}");
        assert!(r <= a && g <= a && b <= a);
        assert!(r > b, "yellow: red over blue");
    }
}
