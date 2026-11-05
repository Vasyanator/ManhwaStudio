/*
FILE HEADER (widgets/hover_card.rs)
- Purpose: a hover "card" — tooltip-like content attached to any widget `Response` that
  stays open while the pointer is on it, can be scrolled with the mouse wheel and whose
  text can be selected and copied.
- Why not `Response::on_hover_ui`: an egui 0.36 tooltip closes on ANY wheel event
  (`Tooltip::should_show_tooltip` returns false while `time_since_last_scroll <
  tooltip_delay`, egui-0.36.2/src/containers/tooltip.rs:256-264, checked before the
  "stay open while hovering an interactive tooltip" branch at :266-291), so a tooltip
  cannot host a wheel-scrolled list. It also forces `selectable_labels = false`
  (tooltip.rs:142-149).
- Key items:
  - `show_hover_card`: the public entry; `card_open` is its pure open/keep-open rule.
- Mechanism: an `egui::Popup` of kind `Tooltip` (drawn on `Order::Tooltip`, popup.rs:145-151)
  opened with `Popup::open(bool)`, so it keeps no `Memory` popup state and registers no
  open popup on the parent layer (popup.rs:551-558); `Popup::is_any_open` and the input
  router's popup gate therefore never see it. The open decision is recomputed every frame:
  it OPENS when egui would show a tooltip for the anchor (same delay and grace time), and
  STAYS open while the pointer is on the anchor, on the card (plus the gap between them) or
  moving toward the card — the same ray test egui uses for interactive tooltips
  (tooltip.rs:276-289). "Was open last frame" is the popup area's response of the previous
  pass (`Context::read_response`), the very test `Popup::show` uses (popup.rs:512-517).
*/

use eframe::egui;
use egui::{Pos2, Rect, Vec2};

/// Gap between the anchor and the card, in logical points (egui's tooltip gap,
/// egui-0.36.2/src/containers/tooltip.rs:42).
const CARD_GAP_PT: f32 = 4.0;

/// Shows `add_contents` in a hover card attached to `anchor`.
///
/// The card opens after the regular tooltip delay while `anchor` is hovered and enabled,
/// and stays open while the pointer rests on the anchor, travels toward the card or is on
/// the card itself, so the user can scroll a `ScrollArea` inside it with the wheel and
/// select its text (labels in the card are selectable; Ctrl+C copies the selection). A click
/// on the anchor closes it, like a tooltip. Call it every frame right after drawing `anchor`;
/// the card id is derived from `anchor.id`, so two anchors never share a card.
pub fn show_hover_card(anchor: &egui::Response, add_contents: impl FnOnce(&mut egui::Ui)) {
    let ctx = &anchor.ctx;
    let card_id = anchor.id.with("ms_hover_card");
    // Only a card that was actually shown last pass has a meaningful rect to keep it open by.
    let last_card_rect = ctx
        .read_response(card_id)
        .and(egui::AreaState::load(ctx, card_id))
        .map(|state| state.rect());
    let (pointer_pos, pointer_dir) = ctx.input(|i| (i.pointer.hover_pos(), i.pointer.direction()));
    let open = card_open(&CardInputs {
        enabled: anchor.enabled(),
        anchor_clicked: anchor.clicked(),
        tooltip_due: egui::Tooltip::should_show_tooltip(anchor, true),
        anchor_rect: anchor.rect,
        last_card_rect,
        pointer_pos,
        pointer_dir,
    });

    let width = ctx.global_style().spacing.tooltip_width;
    egui::Popup::from_response(anchor)
        .id(card_id)
        .kind(egui::PopupKind::Tooltip)
        .gap(CARD_GAP_PT)
        .width(width)
        .sense(egui::Sense::hover())
        .open(open)
        .show(|ui| {
            // Selectable labels are interactive widgets: they let the user select and copy
            // the card's text (egui-0.36.2/src/response.rs:651-663).
            ui.style_mut().interaction.selectable_labels = true;
            add_contents(ui);
        });
}

/// Everything `card_open` decides from, captured for one frame.
#[derive(Debug, Clone, Copy)]
struct CardInputs {
    /// Whether the anchor widget is enabled (a disabled anchor never shows the card,
    /// mirroring `Tooltip::for_enabled`).
    enabled: bool,
    /// The anchor was clicked this frame (a click dismisses the card, like a tooltip).
    anchor_clicked: bool,
    /// egui would show a tooltip for the anchor this frame (delay and grace time elapsed).
    tooltip_due: bool,
    /// Screen rect of the anchor widget.
    anchor_rect: Rect,
    /// Screen rect of the card as shown last frame, `None` when it was not shown.
    last_card_rect: Option<Rect>,
    /// Pointer position, `None` when the pointer is outside the window.
    pointer_pos: Option<Pos2>,
    /// Pointer movement direction (`Vec2::ZERO` when still).
    pointer_dir: Vec2,
}

/// Whether the card is shown this frame: it opens when a tooltip would, and an already shown
/// card stays while the pointer is on the anchor, on the card (including the gap between
/// them) or moving toward the card.
fn card_open(inputs: &CardInputs) -> bool {
    if !inputs.enabled || inputs.anchor_clicked {
        return false;
    }
    if inputs.tooltip_due {
        return true;
    }
    let (Some(card_rect), Some(pos)) = (inputs.last_card_rect, inputs.pointer_pos) else {
        return false;
    };
    if inputs.anchor_rect.contains(pos) || card_rect.expand(CARD_GAP_PT).contains(pos) {
        return true;
    }
    inputs.pointer_dir != Vec2::ZERO && card_rect.intersects_ray(pos, inputs.pointer_dir.normalized())
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{pos2, vec2};

    /// Anchor at (0,0)-(100,20); a card 6 pt below it, 100x200.
    fn inputs() -> CardInputs {
        CardInputs {
            enabled: true,
            anchor_clicked: false,
            tooltip_due: false,
            anchor_rect: Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 20.0)),
            last_card_rect: Some(Rect::from_min_size(pos2(0.0, 24.0), vec2(100.0, 200.0))),
            pointer_pos: Some(pos2(50.0, 100.0)),
            pointer_dir: Vec2::ZERO,
        }
    }

    #[test]
    fn opens_when_a_tooltip_would_show() {
        let closed = CardInputs { last_card_rect: None, pointer_pos: Some(pos2(50.0, 10.0)), tooltip_due: true, ..inputs() };
        assert!(card_open(&closed));
    }

    #[test]
    fn stays_open_while_the_pointer_is_on_the_card() {
        assert!(card_open(&inputs()));
    }

    #[test]
    fn stays_open_while_the_pointer_rests_on_the_anchor() {
        assert!(card_open(&CardInputs { pointer_pos: Some(pos2(50.0, 10.0)), ..inputs() }));
    }

    #[test]
    fn stays_open_across_the_gap() {
        assert!(card_open(&CardInputs { pointer_pos: Some(pos2(50.0, 22.0)), ..inputs() }));
    }

    #[test]
    fn stays_open_while_moving_toward_the_card() {
        let moving = CardInputs { pointer_pos: Some(pos2(150.0, 100.0)), pointer_dir: vec2(-1.0, 0.0), ..inputs() };
        assert!(card_open(&moving));
    }

    #[test]
    fn closes_when_the_pointer_leaves() {
        assert!(!card_open(&CardInputs { pointer_pos: Some(pos2(150.0, 100.0)), ..inputs() }));
        let away = CardInputs { pointer_pos: Some(pos2(150.0, 100.0)), pointer_dir: vec2(1.0, 0.0), ..inputs() };
        assert!(!card_open(&away));
        assert!(!card_open(&CardInputs { pointer_pos: None, ..inputs() }));
    }

    #[test]
    fn a_card_not_shown_last_frame_does_not_keep_itself_open() {
        assert!(!card_open(&CardInputs { last_card_rect: None, ..inputs() }));
    }

    #[test]
    fn a_click_or_a_disabled_anchor_closes_it() {
        assert!(!card_open(&CardInputs { anchor_clicked: true, tooltip_due: true, ..inputs() }));
        assert!(!card_open(&CardInputs { enabled: false, tooltip_due: true, ..inputs() }));
    }
}
