/*
File: region_edit_v2/frame.rs

Purpose:
The on-canvas region frame itself: the state a host tool hands around, the per-frame pass
that anchors it to a page, keeps it in view, senses its handles and chrome, paints it, and
the intent it reports back. This is the file a tool talks to; `geometry.rs` holds the maths,
`layers.rs` the pixels, `render.rs` the painting and `input.rs` the hit geometry.

Key structures:
- `RegionFrame`: page anchor, rectangle in source page pixels, masks and marks, result, the
  two brushes, drag
- `PaintTarget`: whether the brush paints the mask or the colour marks
- `FrameLock`, `FrameVisual`: the derived protection state and the colour it selects
- `FrameHost`, `FrameOutcome`, `FrameButtons`: the per-pass input, the reported intent and
  the enablement table the chrome and the dock panel share
- `PendingRequests`: what a dock panel queued for the next pass, re-checked before it acts

Key functions:
- `RegionFrame::update()`: the whole per-frame pass, run from `CleaningTool::draw_overlay_ui`
- `RegionFrame::set_constraints()`, `set_mask_layers()`, `set_allows_empty_mask()`: what a host
  pushes into the frame when the active consumer changes, or when its parameters do (D16); an
  equal layer count keeps the painted masks, the marks and the undo history (only the tints and
  names change), another count re-creates the stack and is refused on a locked frame
- `page_source_size()`: the source-pixel size of a page, i.e. the space `rect_px` lives in
- `RegionFrame::drag_active()`: whether a gesture of the frame is in flight
- `RegionFrame::replace_result_image()`, `set_result_settling()`: the host's live re-derivation of
  a pending result (same-size swap; «Применить» closed while settling)
- `paint_brush_cursor()`: the brush ring the frame has to own itself, because `tab.rs` draws no
  tool cursor over the frame (the frame's `Area` is not the canvas view)
- `RegionFrame::set_variant_row()`, `show_result()`, `request_variant()`: the host's generation
  variants as the frame sees them: one row to draw, one result layer to show
- `derive_lock()`, `derive_visual()`, `derive_buttons()`, `stroke_erases()`,
  `result_hidden()`, `chrome_hidden()`, `processing_scrim_shown()`, `keep_in_view_px()`,
  `initial_marks_size()`, `marks_disc_center_px()`: the pure rules
- `variant_row_layout()`, `variant_combo()`, `variant_label()`: the variant switcher, the two
  last ones shared with the dock panel
- `fold_pending()`: queued panel requests, dropped when the frame no longer allows them

Notes:
The pass runs inside ONE `egui::Area` sized to the HITBOX, never to the viewport: a
viewport-sized area makes egui report the pointer as "over an area" everywhere and kills
canvas wheel scrolling. The area sits on `Order::Middle`, below the dock panels
(`Order::Foreground`), which is also what makes `tab.rs`'s z-order occlusion test treat the
frame as canvas-blocking. Every hover and drag decision goes through a `Response` from
`Ui::interact`, never through a raw pointer position (`egui-docs/06-overlays.md` §5), and every
gesture through `InputFrame::gesture_for` on that `Response` (`crate::input`: `cleaning.frame.
{paint,erase,marks_rect}` on the body, `move` on the grip, `resize` on a handle — LEFT button by
default, rebindable; the chord is the one held at the press). The brush size and the stroke undo
are the host's `apply_input`.
Touch: the area is a touch capture layer of the canvas, so a finger on the frame BODY pans the
canvas (the body's primary drag paints the mask, never a finger's job), while the chrome around
it — strip, handles, button rows — is published as touch holes (`geometry::chrome_touch_holes`)
and a finger operates it through egui. The frame has no selection drag, so the host leaves the
canvas' long-press selection off.
The chrome row holds five buttons — «Применить», «Сравнить», «Скрыть рамку», «Отменить»,
«Стереть маску» — and «Сравнить» is a MOMENTARY HOLD, not a toggle: while its pointer button is
down the pending result layer is not painted, so the original pixels show through. «Скрыть
рамку» is a LATCHING toggle with the same enablement: while it is on, everything but the button
row and the result layer (strip, border, handles, marks, masks, status row) is skipped, so the
user sees how the result's edges join the page. That is why the row is sensed BEFORE the frame's
contents are painted, and the status row is painted only after the buttons were sensed.
While the host holds two or more generation variants a switcher row (◀ combo ▶) sits between the
button row and the status row; it is sensed with the buttons and stays with «Скрыть рамку». It
exists only on a locked frame, so its height never moves the rectangle, and it is fixed before
the pass (`set_variant_row`), so the hitbox, the rows and the touch holes of a pass agree.
The marks brush paints a colour layer under the masks with a brush of its OWN radius; in marks
mode `cleaning.frame.marks_rect` (Ctrl+drag over the body by default) draws an unfilled
rectangle. The canvas zoom drag cannot start over the frame (the router sees no canvas there), so
nothing has to be blocked for it.

Contracts:
- The lock is DERIVED, never assigned: `Processing` > `ResultPending` > `MaskPainted` > `Free`. A
  locked frame cannot be moved or resized and is NOT kept in view (it scrolls away and grows the
  arrow), which is what lets `MaskStack::resize` clear freely. A paint / erase stroke whose button
  is still down derives `MaskPainted` even on an empty mask (`drag_active()`): erasing the last
  pixel mid-stroke must not free the frame, or the page transition, the clamp and the resize a page
  change performs would run under the live stroke and drop its undo snapshot. A move/resize drag
  keeps the keep-in-view clamp on purpose (it IS "dragging stops at the viewport border").
- Handles lie wholly OUTSIDE the frame (half disc on a side, three-quarter disc on a corner), so the
  interior belongs to painting. The hitbox therefore grows by `FrameChrome::handle_margin` on every
  side, the chrome rows are measured from the handles' outer edge, and a corner is sensed through
  TWO `ui.interact` rects keyed by one `HandleKind`.
- The chrome does not inherit the frame's screen width: rows are at least `FrameChrome::min_row_w`,
  widened symmetrically about the centre (the hitbox grows with them), laid out from the HITBOX; a
  status that still does not fit is elided. `CHROME_MIN_W` is sized for the widest Russian /
  English caption of FIVE slots (`chrome_caption_slots_hold_the_russian_and_english_captions`).
- The frame is never the only way to resolve a pending result: the host's main panel offers
  «Применить» / «Отменить» too, through the same `FrameButtons` / `FrameOutcome`
  (`request_apply` / `request_cancel`, re-checked against the enablement table and folded at the
  TOP of the pass, so they survive the off-screen early return). «Обработать» has no chrome button
  (a run is always a panel action); slot order is «Применить», «Сравнить», «Скрыть рамку»,
  «Отменить», «Стереть маску». A panel must NOT repeat «Сравнить» / «Скрыть рамку», but does repeat
  the variant switcher (`request_variant`, the same `variant_combo`).
- «Сравнить» is enabled while a result is held (also under a further run, when «Применить» is
  closed; «Применить» also waits out a settling result, `set_result_settling`). `compare_held` is
  recomputed every drawn pass as "enabled AND `is_pointer_button_down_on`", never toggled, and
  `result_hidden` re-checks the enablement when painting, so a result applied or cancelled
  mid-hold never leaves the frame hiding a gone layer. The mask layers keep drawing.
- «Скрыть рамку» (`FrameButtons::hide_frame`, «Сравнить»'s enablement) flips the private
  `frame_hidden` latch, read only through `chrome_hidden(buttons, latch)`; cleared by
  `set_result(None)` and `reset()` (apply, cancel, deactivate, a dropped result), deliberately NOT
  by `cancel_gestures`, which runs on every off-screen pass. Hidden: strip (paint and sensing),
  border, handles, marks, masks, status row; kept: button row with its plate, result layer,
  off-screen arrow, unchanged hitbox. With «Сравнить» held too only the page and the row show.
- Red wins over green: a locked frame whose size stopped satisfying the consumer is red and its
  status says it must be released first.
- The consumer's shape is PUSHED in and never resizes the frame: `set_constraints` only
  re-validates (a refused rectangle turns red and blocks «Обработать», never snapped);
  `set_mask_layers` with the same count only re-tints / renames (`MaskStack::retint`: pixels,
  counters, active layer, marks, undo stay, under any lock), another count re-creates the stack
  and is refused (logged) unless the frame is free; `set_allows_empty_mask` relaxes only the
  non-empty-mask requirement of «Обработать».
- The frame applies nothing: `update` borrows the canvas SHARED and reports intent; the tool
  applies with `&mut CanvasView` and must refuse a result whose size differs from `rect_px`
  (`replace_overlay_region_px` silently rescales).
- Painting is refused while a result is pending or work runs, while a canvas zoom modifier
  (Ctrl/Cmd/`Z`) is held (except the marks rectangle; `Z` refuses in every mode), and while the
  host's marks eyedropper waits for its click (`set_painting_suppressed`).
- Two brushes, one policy: both are `MaskBrush`es; the first switch to marks creates the marks
  brush at `max(1, mask / 2)`. The mask value is a RADIUS, the marks value a DIAMETER (stroke and
  rectangle wall exactly that wide, cursor ring half of it, centred on the next stamp). The slider
  and the shared `brush.*` actions act on `active_brush_mut`.
- `cleaning.frame.marks_rect` in marks mode draws an unfilled rectangle (walls the marks size
  thick, inside the dragged rect, clamped to the frame; a one-axis drag is a line; live preview
  between marks and masks; one undo step on release; a release at the start commits nothing; the
  erase mode held at the press erases). In mask mode it paints nothing.
- Erasing follows `stroke_erases`: `cleaning.frame.erase` (right button, or the erase mode held at
  the press) erases, and the panel's `set_erase` turns `cleaning.frame.paint` into an erase. The
  brush ring is painted INSIDE the pass (`tab.rs` draws a tool cursor only over the canvas view).
  The stroke undo `cleaning.frame.undo_stroke` (the host's `apply_input`) shadows the clean-overlay
  undo while the frame is up.
- Gestures: another button's drag does nothing; the one raw read left is the pointer POSITION of a
  drag already claimed through a `Response`. The body senses `drag()` only, so a stroke starts at
  the press and a click paints a dot.
- `place_for_test` is how a CONSUMER's tests reach a placed frame; production code cannot set the
  rectangle, which keeps every placement inside the pass with its constraints and clamp.
- Every `t!` key of the frame lives under `cleaning.region_frame.*`.
Design and the decisions behind it: `dev-docs/region_edit_v2_plan.md` (§1, §2 D1-D6/D10, §10).
*/

use super::geometry::{
    self, FrameChrome, FrameConstraints, PageChoice, PageView, SizeViolation, chrome_touch_holes,
    hitbox_rect, keep_in_view_delta,
};
use super::input::{DragKind, DragState, HANDLE_RADIUS, HandleKind, correction_delta_to_px, handle_hit_rects, handle_points, moved_rect_px, resized_rect_px, screen_delta_to_px};
use super::layers::{Lineage, MaskLayerSpec, MaskStack, ResultLayer, hollow_rect_boxes};
use super::render;
use super::variants::{VariantPick, VariantPos, VariantRow};
use crate::input;
use ms_canvas::{CanvasView, OverlayRectPx};
use ms_input::{HitPhase, InputFrame, view};
use ms_tools::MaskBrush;
use ms_input::touch;
use egui::{Color32, Id, Pos2, Rect, Sense, Vec2, pos2, vec2};
use std::sync::Arc;

/// Id source of the frame's `egui::Area` and the stem of every widget id inside it.
///
/// A literal, never a localized caption: a widget id that changed with the interface
/// language would drop the frame's drag state on a language switch.
const FRAME_AREA_ID: &str = "cleaning_region_frame_v2";

/// Height of the drag strip above the frame, in screen points.
const TOP_STRIP_H: f32 = 20.0;
/// Height of the action button row below the frame, in screen points.
const BUTTONS_H: f32 = 24.0;
/// Height of the variant switcher row, in screen points.
const VARIANTS_H: f32 = 24.0;
/// Width of the switcher's combo, in screen points: «Генерация #12: 1/8» and the English label
/// fit with room for the arrow, and the three parts stay inside `CHROME_MIN_W`. A label carrying
/// an engine name may not fit: `variant_combo` truncates it and shows it whole on hover.
const VARIANT_COMBO_W: f32 = 240.0;
/// Height of the status line below the button row, in screen points.
const STATUS_H: f32 = 18.0;
/// Spacing at each seam between the frame and its chrome rows, in screen points.
const CHROME_GAP: f32 = 4.0;
/// Gap between two action buttons, in screen points.
const BUTTON_GAP: f32 = 4.0;
/// Smallest width the chrome rows may have, in screen points.
///
/// The rows carry a status sentence and FIVE captioned buttons, and they must NOT inherit
/// the frame's screen width: the canvas zooms down to 0.2, so a minimum-side frame is barely
/// a dozen points wide there and rows that narrow would spill their text over the artwork and
/// floor each button at a point.
///
/// Sized from the captions themselves, not guessed: at `egui::TextStyle::Button` (13 pt
/// proportional) the widest Russian caption, «Стереть маску», measures 85.1 pt and a button
/// adds `2 × button_padding.x` = 8 pt, so a slot must be at least 93.1 pt wide; five slots
/// separated by `BUTTON_GAP` need `5 × 93.1 + 4 × 4 = 481.5`. 500.0 gives a 96.8 pt slot, which
/// clears every Russian and English caption with a little headroom for a different UI font.
/// The longer Romance translations («Effacer le masque» at 103.4 pt) still do not fit and are
/// ELIDED by `chrome_button`'s `truncate()`; the tooltip always carries the full text.
/// `chrome_caption_slots_hold_the_russian_and_english_captions` keeps this claim honest.
const CHROME_MIN_W: f32 = 500.0;

/// Side of a freshly spawned frame, in source page pixels, before the consumer's constraints
/// snap it. Large enough to be a useful edit region on a manhwa strip and small enough to
/// fit a phone-sized page.
const DEFAULT_FRAME_SIDE_PX: usize = 512;

/// How much of the frame protects itself against being moved, resized or scrolled away.
///
/// DERIVED every frame by `derive_lock`, never assigned: the frame's protection must follow
/// its contents, and a stored flag would eventually disagree with them (D4 of the design).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameLock {
    /// Nothing is held: the frame may be moved, resized and kept in view.
    Free,
    /// The mask stack holds painted pixels.
    MaskPainted,
    /// A processed result is waiting to be applied or discarded.
    ResultPending,
    /// A consumer is working on this frame right now.
    Processing,
}

impl FrameLock {
    /// Whether the frame may be moved, resized, or auto-moved to stay in view.
    #[must_use]
    pub fn is_free(self) -> bool {
        matches!(self, Self::Free)
    }
}

/// Which colour the frame's inner stroke and status line take.
///
/// `Invalid` wins over `Occupied` (D6): a locked frame whose size stopped satisfying the
/// active consumer needs the user to act, and the colour reports the actionable fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameVisual {
    /// Light grey: free, movable, resizable.
    Free,
    /// Red: the size violates the active consumer's requirements.
    Invalid,
    /// Green: a mask, a pending result or running work is held.
    Occupied,
}

/// What the brush paints into: the active mask layer or the colour marks layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaintTarget {
    /// The active mask layer («Рисовать маску»), with the mask brush.
    Mask,
    /// The colour marks layer («Рисовать метки»), with the marks brush and colour.
    Marks,
}

/// The default marks colour: a vivid red that reads over almost any page — the red cell of
/// the preset palette the marks picker offers.
const DEFAULT_MARKS_COLOR: Color32 = Color32::from_rgb(230, 30, 30);

/// The marks brush SIZE (a diameter, see `RegionFrame::marks_brush`) the first switch to marks
/// mode starts from: half the mask brush's RADIUS, and never less than one pixel. The mask
/// disc is `2r + 1` px wide, so the marks stroke starts about a quarter of the mask stroke's
/// width: marks are thin annotations (arrows, outlines) drawn next to a mask that covers whole
/// areas. Afterwards each brush keeps its own value.
#[must_use]
fn initial_marks_size(mask_radius: usize) -> usize {
    (mask_radius / 2).max(1)
}

/// A fresh marks brush starting at `initial_marks_size` of `mask_brush`.
#[must_use]
fn marks_brush_from(mask_brush: &MaskBrush) -> MaskBrush {
    let mut brush = MaskBrush::default();
    // The answer says whether the clamp changed anything; a fresh brush has nothing to compare.
    brush.set_radius_px(initial_marks_size(mask_brush.radius_px()));
    brush
}

/// The centre, in continuous region-pixel coordinates (pixel `x` spans `x..x + 1`), of the
/// marks dot `diameter` px wide that a stroke anchored at pixel `anchor` paints: the anchor
/// pixel's centre for an odd diameter, its top-left corner for an even one (the rule of
/// `layers::Disc::of_diameter`). The cursor ring is drawn there so it encloses exactly the
/// pixels the next stamp will set.
#[must_use]
fn marks_disc_center_px(anchor: (i32, i32), diameter: usize) -> (f32, f32) {
    let shift = if diameter.is_multiple_of(2) { 0.0 } else { 0.5 };
    // The anchor comes from `scene_pointer_to_image_px`, which clamps into `0..size`, so the
    // negative branch of the conversion cannot be taken; `0` keeps it total.
    let coord = |v: i32| px_f32(usize::try_from(v).unwrap_or(0)) + shift;
    (coord(anchor.0), coord(anchor.1))
}

/// A `cleaning.frame.marks_rect` rectangle in flight: both corners in region pixels, and whether
/// its release erases (decided once, at the press, by the same rule a stroke uses).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MarksRectGesture {
    start: (i32, i32),
    end: (i32, i32),
    erase: bool,
}

/// What the host tool hands the frame for one pass.
#[derive(Debug, Clone, Copy)]
pub struct FrameHost<'a> {
    /// Rects of the dock panels drawn over the canvas this frame, in screen points. They are
    /// cut out of the viewport, so the frame never hides behind one.
    pub panel_rects: &'a [Rect],
    /// Number of pages in the project, i.e. the range `choose_page` may re-anchor into.
    pub page_count: usize,
    /// This frame's input: the frame's targeted gestures are resolved from it.
    pub input: &'a InputFrame,
}

/// What the frame asks the host tool to do, decided during one pass.
///
/// The frame never touches the clean overlay itself: `update` borrows the canvas shared, and
/// the tool performs the requested action with its own `&mut CanvasView`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameOutcome {
    /// The consumer should start processing the current region and mask.
    pub process_requested: bool,
    /// The pending result should be merged into the clean overlay.
    pub apply_requested: bool,
    /// The pending result should be dropped, or running work cancelled.
    pub cancel_requested: bool,
    /// Every mask layer should be cleared.
    pub clear_mask_requested: bool,
    /// The switcher asked for another generation variant.
    pub variant: Option<VariantPick>,
}

impl FrameOutcome {
    /// Merges another source of intent into this one.
    ///
    /// Every field is a REQUEST, so the union is the right combination: a dock panel and the
    /// frame's own button row can ask for the same action in one frame, and asking twice must
    /// mean the same as asking once. Two picks cannot both act: the first one stands.
    fn merge(&mut self, other: Self) {
        self.process_requested |= other.process_requested;
        self.apply_requested |= other.apply_requested;
        self.cancel_requested |= other.cancel_requested;
        self.clear_mask_requested |= other.clear_mask_requested;
        self.variant = self.variant.or(other.variant);
    }
}

/// Which of the six frame actions are currently available.
///
/// Decided once here so the frame's own button row and the dock panel that repeats these
/// actions can never disagree about what is allowed. «Сравнить» and «Скрыть рамку» are
/// chrome-only: a panel must not repeat them (a frame that scrolled out of view has nothing
/// to look at).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameButtons {
    /// «Обработать»: the size is valid, nothing is running and the mask is not empty. A held
    /// result does not close it: a further run adds a generation.
    pub process: bool,
    /// «Применить»: a result is held, is not being re-derived (`result_settling`) and nothing is
    /// running.
    pub apply: bool,
    /// «Сравнить»: a result is held, i.e. there is something to hide — also under a run, which
    /// leaves the shown result on screen. There is nothing to compare while the frame is free or
    /// a first run has not answered yet.
    pub compare: bool,
    /// «Скрыть рамку»: exactly `compare`'s condition, settling included. The latching toggle
    /// hides everything but the button row and the pending result, so the user can judge how
    /// the result's edges join the page — tuning a settling result with the frame hidden is its
    /// main use, so settling does not close it.
    pub hide_frame: bool,
    /// «Отменить»: a result is held, or work is running and can be cancelled. Under a run it
    /// stops the run alone; with nothing running it drops every held result (the host decides).
    pub cancel: bool,
    /// «Стереть маску»: the frame is not locked by a result or by work, and the mask stack holds
    /// something to erase — a mask pixel or a mark. Held results describe their mask.
    pub clear_mask: bool,
}

/// The lock a frame is under, from the four facts that can hold it.
///
/// `mask_empty` means the frame holds NOTHING the user drew — no mask pixel and no mark: marks
/// are work exactly like a mask, and a resize would clear them just the same.
///
/// Precedence is `Processing` > `ResultPending` > `MaskPainted` > `Free`: the strongest
/// reason present is the one reported, so the status line names the state the user must
/// resolve first.
///
/// `stroke_in_flight` — a paint or erase stroke, or a marks rectangle, whose button is still
/// down — locks the frame
/// as `MaskPainted` even while the mask is empty. Without it, erasing the last painted pixel
/// mid-stroke unlocks the frame BEFORE the button is released, and the page transition, the
/// keep-in-view clamp and the mask resize they can trigger then run under the live stroke:
/// the frame moves out from under the pointer and the stroke's own undo snapshot is thrown
/// away. A gesture in flight is a reason to hold the frame, exactly like its contents are.
#[must_use]
fn derive_lock(processing: bool, has_result: bool, mask_empty: bool, stroke_in_flight: bool) -> FrameLock {
    if processing {
        FrameLock::Processing
    } else if has_result {
        FrameLock::ResultPending
    } else if mask_empty && !stroke_in_flight {
        FrameLock::Free
    } else {
        FrameLock::MaskPainted
    }
}

/// Whether a stroke ERASES: its gesture is an erasing one (`cleaning.frame.erase`, or the erase
/// mode held at a marks rectangle's press), or the panel's mode erases.
///
/// The region editor's rule: the erase gesture (right drag, or the erase mode held) erases
/// whatever mode the panel offers, and the panel's erase mode turns the paint gesture into an
/// erase as well.
#[must_use]
fn stroke_erases(gesture_erases: bool, mode_erase: bool) -> bool {
    gesture_erases || mode_erase
}

/// The colour state for a lock and an optional size violation (D6: red wins over green).
#[must_use]
fn derive_visual(lock: FrameLock, violation: Option<SizeViolation>) -> FrameVisual {
    if violation.is_some() {
        FrameVisual::Invalid
    } else if lock.is_free() {
        FrameVisual::Free
    } else {
        FrameVisual::Occupied
    }
}

/// The enablement of the six frame actions, from the table of the design (§15).
///
/// `has_result` is apart from `lock` because `Processing` outranks `ResultPending`: a further
/// run keeps a held result on screen. «Обработать» therefore needs only "not processing": such a
/// run adds a generation and replaces nothing, and it may start over a settling result too.
/// «Применить» closes under a run: releasing the frame there would pull it out from under the
/// work in flight. «Сравнить», «Скрыть рамку» and «Отменить» stay.
///
/// `allows_empty_mask` relaxes the non-empty-mask requirement, and nothing else (D16): a
/// consumer whose run regenerates the WHOLE region has nothing for the user to paint, so
/// demanding a stroke first would make its own mode unreachable. The size check and the lock
/// still apply unchanged.
///
/// `mask_empty` is about the MASK layers only — marks alone never enable «Обработать», they
/// annotate a run, they do not describe one — while «Стереть маску» clears the marks too, so it
/// is offered while either holds something (`marks_empty`). It follows the lock: under a result
/// or a run the mask describes work already handed over.
///
/// `result_settling` — the host is re-deriving the pending result from new post-process
/// settings — closes «Применить» only: applying then would merge an image the settings no
/// longer describe. «Сравнить», «Скрыть рамку» and «Отменить» stay, the shown (stale) result is
/// still real.
#[must_use]
fn derive_buttons(lock: FrameLock, violation: Option<SizeViolation>, mask_empty: bool, marks_empty: bool, allows_empty_mask: bool, result_settling: bool, has_result: bool) -> FrameButtons {
    let processing = matches!(lock, FrameLock::Processing);
    FrameButtons {
        process: violation.is_none() && !processing && (!mask_empty || allows_empty_mask),
        apply: has_result && !result_settling && !processing,
        compare: has_result,
        hide_frame: has_result,
        cancel: has_result || processing,
        clear_mask: matches!(lock, FrameLock::Free | FrameLock::MaskPainted) && (!mask_empty || !marks_empty),
    }
}

/// Whether the pending result layer must stay HIDDEN this frame, so the user sees the
/// original pixels under it.
///
/// `compare_held` is the momentary «Сравнить» button's state, settled when the button row is
/// sensed; this is read when the contents are painted. Re-checking `buttons.compare` here is
/// therefore not redundant: it is what guarantees that a result which disappeared between the
/// two — applied or cancelled from the dock panel, or dropped by the host tool — can never
/// leave the frame hiding something. A held flag alone is never allowed to hide anything.
#[must_use]
fn result_hidden(buttons: FrameButtons, compare_held: bool) -> bool {
    buttons.compare && compare_held
}

/// Whether the frame's own chrome — top strip, border, handles, marks, mask layers and status
/// row — must stay HIDDEN this frame, leaving only the button row and the pending result.
///
/// `frame_hidden` is the latch of the «Скрыть рамку» toggle. Re-checking `buttons.hide_frame`
/// at read time mirrors `result_hidden`: a latch whose result disappeared by a path that did not
/// clear it can never leave the user with an invisible frame. A latch alone hides nothing.
#[must_use]
fn chrome_hidden(buttons: FrameButtons, frame_hidden: bool) -> bool {
    buttons.hide_frame && frame_hidden
}

/// Whether the «обработка» scrim dims the frame: only while there is no result to look at. A
/// further run leaves the shown result clear, the user is judging it; the status line and the
/// engine panel report the run.
#[must_use]
fn processing_scrim_shown(lock: FrameLock, has_result: bool) -> bool {
    matches!(lock, FrameLock::Processing) && !has_result
}

/// The actions a dock panel queued for the next pass.
///
/// A panel body runs inside `CanvasView::draw` and may mutate only the tool, so it cannot act
/// on the canvas itself: it raises a flag here and `update` folds it into the outcome. Only
/// the actions with a `request_*` setter exist as fields — «Стереть маску» is not one,
/// because clearing the mask needs no canvas and a panel does it directly.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PendingRequests {
    process: bool,
    apply: bool,
    cancel: bool,
    variant: Option<VariantPick>,
}

/// Folds queued dock-panel requests into this pass's outcome, dropping every one the frame no
/// longer allows.
///
/// Re-checking against `buttons` is what lets a panel repeat the frame's own actions without
/// forking the enablement table: a request raised while an action was legal and consumed one
/// frame later, when it no longer is, is simply dropped.
fn fold_pending(pending: PendingRequests, buttons: FrameButtons, outcome: &mut FrameOutcome) {
    outcome.process_requested |= pending.process && buttons.process;
    outcome.apply_requested |= pending.apply && buttons.apply;
    outcome.cancel_requested |= pending.cancel && buttons.cancel;
}

/// The frame's screen rect: its page-pixel rectangle placed inside the page's screen rect.
///
/// `zoom` is `CanvasView::zoom()`, the same factor the canvas scales a page's source pixels
/// by, so this is the inverse of `screen_pos_to_page_px`. A non-finite or non-positive zoom
/// yields an empty rect at the page origin rather than a rect full of NaN.
#[must_use]
fn frame_screen_rect(page_screen: Rect, zoom: f32, rect_px: OverlayRectPx) -> Rect {
    if !zoom.is_finite() || zoom <= 0.0 {
        return Rect::from_min_size(page_screen.min, Vec2::ZERO);
    }
    let min = page_screen.min + vec2(px_f32(rect_px.x) * zoom, px_f32(rect_px.y) * zoom);
    Rect::from_min_size(min, vec2(px_f32(rect_px.w) * zoom, px_f32(rect_px.h) * zoom))
}

/// A screen position as source page pixels of `page_screen`, clamped to the page.
#[must_use]
fn screen_pos_to_page_px(page_screen: Rect, zoom: f32, pos: Pos2, page_w: usize, page_h: usize) -> (usize, usize) {
    if !zoom.is_finite() || zoom <= 0.0 {
        return (0, 0);
    }
    let x = ((pos.x - page_screen.left()) / zoom).round();
    let y = ((pos.y - page_screen.top()) / zoom).round();
    (clamp_px(x, page_w), clamp_px(y, page_h))
}

/// Rounds a page-pixel coordinate into `0..=limit`. A float-to-integer cast saturates in
/// Rust, and the clamp below runs first, so no value can wrap.
#[must_use]
fn clamp_px(v: f32, limit: usize) -> usize {
    if !v.is_finite() || v <= 0.0 {
        return 0;
    }
    let limit_f = px_f32(limit);
    if v >= limit_f { limit } else { v as usize }
}

/// A page-pixel count as `f32`.
///
/// Page pixel counts are at most a few tens of thousands, far inside the range where `f32`
/// represents every integer exactly, so this conversion is lossless for any input the canvas
/// can produce.
#[inline]
#[must_use]
fn px_f32(v: usize) -> f32 {
    // A count that does not fit `u32` cannot describe a page; saturating there keeps the
    // comparison monotonic instead of wrapping. The `as` cast is exact for every value a
    // page can produce (tens of thousands, far below 2^24).
    u32::try_from(v).unwrap_or(u32::MAX) as f32
}

/// The preview tints of `layers`, in declaration order — what `MaskStack` is built from.
#[must_use]
fn layer_tints(layers: &[MaskLayerSpec]) -> Vec<Color32> {
    layers.iter().map(|layer| layer.tint).collect()
}

/// The SOURCE pixel size of page `page_idx`, i.e. the coordinate space of every
/// `OverlayRectPx` on that page.
///
/// The clean overlay is authoritative when one is allocated. Otherwise the size is re-derived
/// from the page's screen rect and the zoom, because the canvas lays pages out as
/// `screen = source_px * zoom + translation`. `None` when the canvas has not laid the page out
/// yet or the zoom is unusable.
///
/// Public because a host tool needs exactly this number to describe the frame's rectangle to a
/// worker that crops the page file (`RegionLoadRequest::source_size`), and re-deriving it there
/// would be a second copy of a rule that has to agree with the frame's own placement.
#[must_use]
pub fn page_source_size(canvas: &CanvasView, page_idx: usize, zoom: f32) -> Option<[usize; 2]> {
    RegionFrame::page_placement(canvas, page_idx, zoom).map(|page| [page.w, page.h])
}

/// The chrome heights the frame lays its rows out with. One place, so the hitbox the
/// geometry clamps and the rows the pass paints can never disagree. `variants_row` says whether
/// the switcher row is up this pass (`RegionFrame::variant_row_shown`).
#[must_use]
fn chrome(variants_row: bool) -> FrameChrome {
    FrameChrome {
        top_strip_h: TOP_STRIP_H,
        buttons_h: BUTTONS_H,
        variants_h: if variants_row { VARIANTS_H } else { 0.0 },
        status_h: STATUS_H,
        gap: CHROME_GAP,
        min_row_w: CHROME_MIN_W,
        // The handles are painted and sensed OUTSIDE the frame, so the hitbox has to reach
        // that far too — and the rows are then pushed clear of them instead of overlapping.
        handle_margin: HANDLE_RADIUS,
    }
}

/// Where one page sits on screen this frame, and how large it is in source pixels.
///
/// Bundled because every conversion between the frame's page-pixel rectangle and its screen
/// rectangle needs all four values together, and passing them separately made a helper
/// exceed the argument budget without saying anything more.
#[derive(Debug, Clone, Copy)]
struct PagePlacement {
    /// The whole page on screen, in screen points.
    screen: Rect,
    /// The page's width in source pixels.
    w: usize,
    /// The page's height in source pixels.
    h: usize,
    /// `CanvasView::zoom()`: screen points per source pixel.
    zoom: f32,
}

impl PagePlacement {
    /// The screen rectangle of a page-pixel rectangle on this page.
    #[must_use]
    fn screen_rect(&self, rect_px: OverlayRectPx) -> Rect {
        frame_screen_rect(self.screen, self.zoom, rect_px)
    }
}

/// The frame rectangle after this frame's keep-in-view clamp (D3).
///
/// A LOCKED frame is returned unchanged: it is allowed to scroll out of view, and an arrow
/// then points at it. A free frame is translated by `keep_in_view_delta`, which also
/// implements "manual dragging stops at the viewport border" — there is deliberately no
/// second clamp for dragging anywhere in this module.
///
/// The correction is converted to page pixels TOWARD ZERO, so a sub-pixel overhang is left
/// uncorrected rather than overshot; that is what makes this per-frame clamp reach a fixed
/// point instead of alternating between two origins forever (`correction_delta_to_px`).
#[must_use]
fn keep_in_view_px(lock: FrameLock, rect_px: OverlayRectPx, page: &PagePlacement, usable: Rect) -> OverlayRectPx {
    if !lock.is_free() {
        return rect_px;
    }
    // A free frame holds no result, and only a result brings the switcher row.
    let delta = keep_in_view_delta(page.screen_rect(rect_px), &chrome(false), page.screen, usable);
    let (dx, dy) = correction_delta_to_px(delta, page.zoom);
    if dx == 0 && dy == 0 {
        return rect_px;
    }
    moved_rect_px(rect_px, (dx, dy), page.w, page.h)
}

/// The on-canvas selection frame: page anchor, contents, and the per-frame pass around them.
///
/// The authoritative state is `(page_idx, rect_px)` in SOURCE PAGE PIXELS (D2); the screen
/// rectangle is re-derived every frame and is never stored as truth. The frame owns no
/// `&mut CanvasView` and applies nothing: it reports intent through `FrameOutcome`.
pub struct RegionFrame {
    constraints: FrameConstraints,
    page_idx: Option<usize>,
    rect_px: Option<OverlayRectPx>,
    masks: MaskStack,
    /// What the active consumer declared about each mask layer: the tint the chips of the top
    /// strip are painted with, and the catalog key their tooltip resolves at draw time.
    /// Always exactly as long as the mask stack has layers.
    layers: Vec<MaskLayerSpec>,
    /// Whether the active consumer accepts a run with every mask layer empty (D16). It only
    /// relaxes `derive_buttons`' non-empty-mask requirement; the lock rules are untouched.
    allows_empty_mask: bool,
    result: Option<ResultLayer>,
    /// Whether the host is re-deriving the pending result from changed post-process settings.
    /// It closes «Применить» (`derive_buttons`) and names itself in the status line; it is NOT a
    /// lock reason and never touches `processing`, so the frame stays `ResultPending` and the
    /// shown result keeps its «Сравнить» / «Отменить». Only meaningful with a result.
    result_settling: bool,
    /// The host's generation variants, pushed before every pass; `Some` only while there are at
    /// least two. Only meaningful with a result (`variant_row_shown`).
    variant_row: Option<VariantRow>,
    processing: bool,
    drag: Option<DragState>,
    /// The mask brush. Its radius is independent of the marks brush's.
    brush: MaskBrush,
    /// The marks brush, `None` until the first switch to `PaintTarget::Marks`, which creates it
    /// at `initial_marks_size` of the mask brush; it keeps its own value from then on. Its
    /// `radius_px()` is read as a DIAMETER: the marks stroke and the Ctrl rectangle's walls are
    /// exactly that many pixels wide (`MaskStack::paint_marks_segment`), while the mask brush's
    /// value stays a radius like every other `MaskBrush`.
    marks_brush: Option<MaskBrush>,
    /// What a stroke paints into right now.
    paint_target: PaintTarget,
    /// The colour a marks stroke or rectangle paints with.
    marks_color: Color32,
    /// Whether a PRIMARY-button stroke erases instead of painting. The secondary button
    /// erases regardless of it, so this is the panel's mode, not the whole erase policy.
    erase: bool,
    /// Last mask pixel a stroke touched, so a fast drag paints a segment rather than dots.
    /// `Some` for exactly as long as the stroke's button is held, which is also what makes it
    /// the frame's "a stroke is in flight" flag (`derive_lock`, `drag_active`).
    last_paint_px: Option<(i32, i32)>,
    /// The Ctrl/Cmd+drag marks rectangle in flight, committed as ONE undo step on release.
    /// Locks the frame and counts as a gesture exactly like a stroke.
    marks_rect: Option<MarksRectGesture>,
    /// Set by the host while something outside the frame owns the next click — the marks
    /// colour eyedropper — so the press that samples a colour does not also paint.
    painting_suppressed: bool,
    /// Whether the chrome's «Сравнить» button is being HELD right now, which hides the pending
    /// result so the original pixels show through.
    ///
    /// Recomputed from scratch in every drawn pass (`draw_rows`) as "the button is enabled AND
    /// its pointer button is down on it" — never toggled and never accumulated, so it cannot
    /// outlive the press. Private on purpose: it is a momentary gesture, not frame state a
    /// host may set. `result_hidden` re-checks the enablement at read time as well.
    compare_held: bool,
    /// The latch of the chrome's «Скрыть рамку» toggle, flipped by a click on it.
    ///
    /// Private and read only through `chrome_hidden`, which re-checks the enablement. Cleared
    /// with the result it belongs to (`set_result(None)`, `reset`), and deliberately NOT by
    /// `cancel_gestures`: that runs on every off-screen or unlaid pass, and a toggle the user
    /// set must survive scrolling the frame away and back.
    frame_hidden: bool,
    /// Actions pressed in a dock panel, waiting to be folded into the next outcome.
    /// A panel body cannot act directly (it runs inside `CanvasView::draw`), so it raises
    /// these flags and the next pass consumes them — the `CleaningDockOut` rule at tool scope.
    pending: PendingRequests,
    /// Hitbox of the last drawn pass, clipped to the usable viewport, or `None` when the
    /// frame was not drawn. This is what `captures_pointer` answers from.
    hitbox: Option<Rect>,
    /// Source-pixel size of the page the frame was anchored to in the last pass that got past
    /// the anchor step, `[w, h]`; `None` before that. Read only by `snapped_size`, a display
    /// answer, so a page that changed size since then costs at most one stale hint.
    page_px: Option<[usize; 2]>,
}

impl std::fmt::Debug for RegionFrame {
    /// Hand-written because `MaskBrush` and the layer types carry buffers that would drown a
    /// derived `Debug` in pixel data.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegionFrame")
            .field("page_idx", &self.page_idx)
            .field("rect_px", &self.rect_px)
            .field("lock", &self.lock())
            .field("layers", &self.masks.layer_count())
            .field("allows_empty_mask", &self.allows_empty_mask)
            .field("has_result", &self.result.is_some())
            .finish()
    }
}

impl RegionFrame {
    /// Creates an UNPLACED frame with `layers.len()` mask layers.
    ///
    /// The frame places itself on the current page the first time `update` runs with a laid
    /// out canvas (D1: there is no rubber band, the frame simply appears). A run with an empty
    /// mask is refused until a consumer says otherwise through `set_allows_empty_mask`.
    #[must_use]
    pub fn new(constraints: FrameConstraints, layers: &[MaskLayerSpec]) -> Self {
        Self {
            constraints,
            page_idx: None,
            rect_px: None,
            // Zero geometry until the frame is placed; `resize` allocates the real buffers.
            masks: MaskStack::new(0, 0, &layer_tints(layers)),
            layers: layers.to_vec(),
            allows_empty_mask: false,
            result: None,
            result_settling: false,
            variant_row: None,
            processing: false,
            drag: None,
            brush: MaskBrush::default(),
            marks_brush: None,
            paint_target: PaintTarget::Mask,
            marks_color: DEFAULT_MARKS_COLOR,
            erase: false,
            last_paint_px: None,
            marks_rect: None,
            painting_suppressed: false,
            compare_held: false,
            frame_hidden: false,
            pending: PendingRequests::default(),
            hitbox: None,
            page_px: None,
        }
    }

    /// Places the frame at `rect` on page `page_idx` and sizes the mask stack to match — the
    /// state the placement step of `update` reaches.
    ///
    /// TEST ONLY. Real placement needs a laid-out `CanvasView` and happens inside the pass; a
    /// consumer's own tests would otherwise have no way to reach a placed frame at all, and the
    /// alternative — making the rectangle publicly settable — would let production code park a
    /// frame anywhere without the constraints or the clamp.
    #[cfg(test)]
    pub fn place_for_test(&mut self, page_idx: usize, rect: OverlayRectPx) {
        self.page_idx = Some(page_idx);
        self.rect_px = Some(rect);
        self.masks.resize(rect.w, rect.h);
    }

    #[must_use]
    pub fn constraints(&self) -> &FrameConstraints {
        &self.constraints
    }

    /// Publishes the size requirements of the consumer that is active now (D16).
    ///
    /// The rectangle is deliberately NOT snapped to them: a frame whose current size the new
    /// consumer refuses turns RED and says so, which is exactly the state `FrameVisual::Invalid`
    /// and `status.invalid_size` exist for. Snapping instead would silently move a rectangle the
    /// user placed, and would do it at the moment their attention is on the consumer list.
    pub fn set_constraints(&mut self, constraints: FrameConstraints) {
        self.constraints = constraints;
    }

    /// Publishes the mask layers of the consumer that is active now (D16).
    ///
    /// Three cases, by what the new declaration would do to painted work:
    /// - identical: a no-op that never disturbs the stack;
    /// - the SAME layer count: the layers keep their pixels, their counters, the active index,
    ///   the marks and the whole undo history, and only take the new tints and names
    ///   (`MaskStack::retint`). Nothing is destroyed, so it is allowed under any lock;
    /// - another count: the stack is re-created over the CURRENT geometry, every layer empty.
    ///   That destroys painted work, so it is REFUSED (logged, otherwise a no-op) unless the
    ///   frame is free; the host's switch rule (D15, `RegionEditHost::engine_switch_refusal`)
    ///   never asks for it on a locked frame.
    pub fn set_mask_layers(&mut self, layers: &[MaskLayerSpec]) {
        if self.layers == layers {
            return;
        }
        if self.layers.len() == layers.len() {
            if self.masks.retint(&layer_tints(layers)) {
                self.layers = layers.to_vec();
            } else {
                // `layers` is always exactly as long as the stack has layers; restated here so
                // a broken invariant is reported rather than leaving names and tints apart.
                ms_log::runtime_log::log_error(format!(
                    "[region-edit-v2] the mask stack has {} layer(s) but the frame declares {}; the new tints are refused",
                    self.masks.layer_count(),
                    self.layers.len()
                ));
            }
            return;
        }
        if !self.lock().is_free() {
            ms_log::runtime_log::log_warn(format!(
                "[region-edit-v2] refused to replace the {} mask layer(s) with {}: the frame is locked ({:?}), so the switch would discard painted work",
                self.layers.len(),
                layers.len(),
                self.lock()
            ));
            return;
        }
        let (w, h) = self.masks.size();
        self.masks = MaskStack::new(w, h, &layer_tints(layers));
        self.layers = layers.to_vec();
    }

    /// Publishes whether the active consumer accepts an empty mask (D16).
    ///
    /// Re-pushed every frame by the host, because a consumer may derive it from one of its own
    /// parameters: a copy taken once at the consumer switch would keep blocking «Обработать»
    /// after that parameter changed, or keep allowing it after it changed back.
    pub fn set_allows_empty_mask(&mut self, allow: bool) {
        self.allows_empty_mask = allow;
    }

    /// Localized name of mask layer `idx`, or its 1-based number when the layer was declared
    /// without a resolvable key. Resolved on every call so it follows a language switch.
    #[must_use]
    pub fn layer_label(&self, idx: usize) -> String {
        self.layers.get(idx).map_or_else(
            || idx.saturating_add(1).to_string(),
            |layer| ms_i18n::lookup(layer.label_key).unwrap_or(layer.label_key).to_string(),
        )
    }

    /// Whether the frame has an anchor and a rectangle, i.e. whether it can be drawn.
    #[must_use]
    pub fn is_placed(&self) -> bool {
        self.page_idx.is_some() && self.rect_px.is_some()
    }

    #[must_use]
    pub fn page_idx(&self) -> Option<usize> {
        self.page_idx
    }

    /// The frame rectangle in SOURCE PAGE PIXELS — the units
    /// `CanvasView::replace_overlay_region_px` consumes.
    #[must_use]
    pub fn rect_px(&self) -> Option<OverlayRectPx> {
        self.rect_px
    }

    /// The lock the frame is under, derived from its contents (D4).
    #[must_use]
    pub fn lock(&self) -> FrameLock {
        derive_lock(self.processing, self.result.is_some(), self.masks.is_blank(), self.stroke_in_flight())
    }

    /// Whether a paint gesture's button is still down: a stroke or a marks rectangle.
    #[must_use]
    fn stroke_in_flight(&self) -> bool {
        self.last_paint_px.is_some() || self.marks_rect.is_some()
    }

    /// The colour state, i.e. the lock combined with the size check (D6).
    #[must_use]
    pub fn visual(&self) -> FrameVisual {
        derive_visual(self.lock(), self.size_violation())
    }

    /// How the current size fails the active constraints, or `None` while it satisfies them.
    /// An unplaced frame has no size and therefore no violation.
    #[must_use]
    pub fn size_violation(&self) -> Option<SizeViolation> {
        let rect = self.rect_px?;
        geometry::check_size(rect.w, rect.h, &self.constraints)
    }

    /// The size `geometry::snap_size` settles the current rectangle on, within the page the
    /// frame was last drawn on, or `None` before the first drawn pass.
    ///
    /// Display only — the panel's "nearest valid size" line under an invalid frame. The frame
    /// never applies it on its own: a rectangle the consumer refuses stays where the user put
    /// it and turns red (D16).
    #[must_use]
    pub fn snapped_size(&self) -> Option<(usize, usize)> {
        let rect = self.rect_px?;
        let [page_w, page_h] = self.page_px?;
        Some(geometry::snap_size(rect.w, rect.h, page_w, page_h, &self.constraints))
    }

    /// Which of the six frame actions are available right now.
    #[must_use]
    pub fn buttons(&self) -> FrameButtons {
        derive_buttons(self.lock(), self.size_violation(), self.masks.is_empty(), self.masks.marks_is_empty(), self.allows_empty_mask, self.result_settling, self.result.is_some())
    }

    #[must_use]
    pub fn masks(&self) -> &MaskStack {
        &self.masks
    }

    pub fn masks_mut(&mut self) -> &mut MaskStack {
        &mut self.masks
    }

    #[must_use]
    pub fn result(&self) -> Option<&ResultLayer> {
        self.result.as_ref()
    }

    /// Stores or drops the pending processed result. Dropping it also ends the settling, the
    /// variant row and the «Скрыть рамку» latch, all of which describe the result.
    ///
    /// The frame does NOT validate the result's size against `rect_px`: applying it is the
    /// tool's job and so is that check (D7) — `replace_overlay_region_px` would silently
    /// rescale a mismatched image.
    pub fn set_result(&mut self, result: Option<ResultLayer>) {
        if result.is_none() {
            // Settling describes a result; nothing can settle once it is gone.
            self.result_settling = false;
            // Neither can the frame stay hidden: the next result starts with a visible frame.
            self.frame_hidden = false;
            self.variant_row = None;
        }
        self.result = result;
    }

    /// Shows `image` as the pending result: in the existing layer (same size only, one full
    /// upload, see `ResultLayer::show_shared`), or as a new layer when none is pending. `lineage`
    /// is `image`'s stream. Returns `false`, having changed nothing, when the size differs.
    ///
    /// The frame holds one result layer however many variants the host holds; the host decides
    /// which one this is. No size check against `rect_px`, as in `set_result`.
    pub fn show_result(&mut self, image: Arc<egui::ColorImage>, lineage: Option<u64>) -> bool {
        match self.result.as_mut() {
            Some(result) => result.show_shared(image, lineage),
            None => {
                let layer = ResultLayer::from_shared(image);
                self.result = Some(match lineage {
                    Some(id) => layer.in_lineage(id),
                    None => layer,
                });
                true
            }
        }
    }

    /// Publishes the host's generation variants for the next pass. Called BEFORE `update`, so
    /// one pass lays its hitbox and its rows out from one answer.
    pub fn set_variant_row(&mut self, row: Option<VariantRow>) {
        self.variant_row = row;
    }

    /// The variants to switch between, `None` while there is no row to draw.
    #[must_use]
    pub fn variant_row(&self) -> Option<&VariantRow> {
        self.variant_row.as_ref().filter(|_| self.result.is_some())
    }

    /// Whether the switcher row is up.
    #[must_use]
    fn variant_row_shown(&self) -> bool {
        self.variant_row().is_some()
    }

    /// Queues a variant pick made in a dock panel: a locked frame may be out of view, and the
    /// result the panel can apply is the one the pick selects. Dropped when the row is gone by
    /// the next pass.
    pub fn request_variant(&mut self, pick: VariantPick) {
        self.pending.variant = Some(pick);
    }

    /// Replaces the pending result's pixels in place (same size only; `lineage` decides whether a
    /// patch upload suffices, see `ResultLayer::replace_image`). Returns `false`, having changed
    /// nothing, when there is no pending result or the size differs.
    pub fn replace_result_image(&mut self, image: egui::ColorImage, lineage: Option<Lineage>) -> bool {
        self.result.as_mut().is_some_and(|result| result.replace_image(image, lineage))
    }

    /// Marks the pending result as being re-derived (`true`) or current (`false`). Ignored
    /// (kept `false`) while no result is pending.
    pub fn set_result_settling(&mut self, settling: bool) {
        self.result_settling = settling && self.result.is_some();
    }

    /// Whether the pending result is being re-derived right now.
    #[must_use]
    pub fn result_settling(&self) -> bool {
        self.result_settling
    }

    /// Marks the frame as being processed by a consumer, which locks it (D4).
    pub fn set_processing(&mut self, on: bool) {
        self.processing = on;
        if on {
            // A run starts from the mask as it is; a stroke may not continue into it.
            self.last_paint_px = None;
            self.marks_rect = None;
        }
    }

    /// The brush of the CURRENT paint target — the mask brush or the marks brush. The host
    /// tool routes the panel slider, wheel events and the size shortcuts through this, so the
    /// radius policy lives in ONE place (`MaskBrush`) and always acts on the brush in use.
    pub fn active_brush_mut(&mut self) -> &mut MaskBrush {
        match self.paint_target {
            PaintTarget::Mask => &mut self.brush,
            // `set_paint_target` creates the marks brush before the target can become `Marks`;
            // the insert is the same initialization, restated so this accessor is total.
            PaintTarget::Marks => self.marks_brush.get_or_insert_with(|| marks_brush_from(&self.brush)),
        }
    }

    /// The brush of the current paint target, read-only.
    #[must_use]
    fn active_brush(&self) -> &MaskBrush {
        match (self.paint_target, self.marks_brush.as_ref()) {
            (PaintTarget::Marks, Some(marks)) => marks,
            (PaintTarget::Marks, None) | (PaintTarget::Mask, _) => &self.brush,
        }
    }

    /// What the brush paints into right now.
    #[must_use]
    pub fn paint_target(&self) -> PaintTarget {
        self.paint_target
    }

    /// Switches what the brush paints into. The first switch to `Marks` creates the marks
    /// brush at half the mask brush's radius, read as a diameter (`initial_marks_size`); later
    /// switches keep both values as the user left them. A gesture in flight is ended without commit.
    pub fn set_paint_target(&mut self, target: PaintTarget) {
        if target == self.paint_target {
            return;
        }
        if target == PaintTarget::Marks && self.marks_brush.is_none() {
            self.marks_brush = Some(marks_brush_from(&self.brush));
        }
        self.paint_target = target;
        self.last_paint_px = None;
        self.marks_rect = None;
    }

    /// The colour marks are painted with.
    #[must_use]
    pub fn marks_color(&self) -> Color32 {
        self.marks_color
    }

    /// Sets the colour of the next marks stroke or rectangle; marks already drawn keep theirs.
    pub fn set_marks_color(&mut self, color: Color32) {
        self.marks_color = color;
    }

    /// Suppresses painting (and the brush ring) while `on`: the host sets it while the marks
    /// colour eyedropper waits for its sampling click, so that click does not paint too. A
    /// gesture in flight ends without commit.
    pub fn set_painting_suppressed(&mut self, on: bool) {
        self.painting_suppressed = on;
        if on {
            self.last_paint_px = None;
            self.marks_rect = None;
        }
    }

    /// Whether a primary-button stroke currently ERASES instead of painting.
    #[must_use]
    pub fn erase(&self) -> bool {
        self.erase
    }

    /// Sets the primary-button stroke mode. The secondary button erases whatever this says,
    /// so clearing it never takes the "undo a stray stroke" gesture away.
    pub fn set_erase(&mut self, erase: bool) {
        self.erase = erase;
    }

    /// Queues a «Обработать» press made in a dock panel.
    ///
    /// The request is honoured by the next `update` only if `buttons().process` still allows
    /// it, so a panel cannot start a run the frame refuses.
    pub fn request_process(&mut self) {
        self.pending.process = true;
    }

    /// Queues a «Применить» press made in a dock panel.
    ///
    /// The frame's own button row is not the only way to resolve a pending result: at a low
    /// zoom that row is a few points wide, and a result-pending frame is LOCKED, so a user who
    /// could not reach it would have no way out at all. Both surfaces route through the same
    /// `FrameOutcome` and the same `buttons()` table.
    pub fn request_apply(&mut self) {
        self.pending.apply = true;
    }

    /// Queues a «Отменить» press made in a dock panel. Same reason and same re-check as
    /// `request_apply`.
    pub fn request_cancel(&mut self) {
        self.pending.cancel = true;
    }

    /// Releases the frame: clears every mask layer, drops the pending result, the processing
    /// flag and the «Скрыть рамку» latch. The PLACEMENT is kept — after applying a result the user usually
    /// wants to move the same frame on, not to hunt for it again.
    pub fn reset(&mut self) {
        self.masks.clear_all();
        self.result = None;
        self.result_settling = false;
        self.variant_row = None;
        self.frame_hidden = false;
        self.processing = false;
        self.cancel_gestures();
        self.pending = PendingRequests::default();
    }

    /// Ends every gesture in flight, so no drag or stroke survives into a pass that cannot
    /// continue it (a canvas without a layout, or a frame whose page vanished).
    fn cancel_gestures(&mut self) {
        self.drag = None;
        self.last_paint_px = None;
        // An uncommitted rectangle is dropped, never committed: the geometry it was measured
        // against is gone for this pass.
        self.marks_rect = None;
        // A hold is a gesture too: nothing may keep hiding a result the frame no longer draws.
        self.compare_held = false;
    }

    /// Whether a gesture of the frame is in flight: a move or resize drag, or a paint/erase
    /// stroke whose button is still down.
    ///
    /// An engine reads it as "the user's hand is off the frame" (`set_region`'s `settled`). A
    /// stroke counts because it is exactly as much a live gesture as a drag.
    #[must_use]
    pub fn drag_active(&self) -> bool {
        self.drag.is_some() || self.stroke_in_flight()
    }

    /// Whether `pos` (screen points) lies on the frame's hitbox — the frame plus its top
    /// strip and its two rows below — as the LAST drawn pass recorded it.
    ///
    /// The test probe of the recorded hitbox (the one the touch layout publishes): in the product
    /// the frame's `Order::Middle` area occludes the canvas view for the input router on its own.
    #[cfg(test)]
    #[must_use]
    pub fn captures_pointer(&self, pos: Pos2) -> bool {
        self.hitbox.is_some_and(|rect| rect.contains(pos))
    }

    /// The localized status line: what the frame is doing, or what stops it.
    #[must_use]
    pub fn status_text(&self) -> String {
        if !self.is_placed() {
            return t!("cleaning.region_frame.status.unplaced").to_string();
        }
        let lock = self.lock();
        if self.size_violation().is_some() {
            // D6: a locked frame that became invalid must say that it has to be released
            // first, because resizing it is exactly what the lock forbids.
            return if lock.is_free() {
                t!("cleaning.region_frame.status.invalid_size").to_string()
            } else {
                t!("cleaning.region_frame.status.invalid_size_locked").to_string()
            };
        }
        match lock {
            FrameLock::Free => t!("cleaning.region_frame.status.free").to_string(),
            // Only marks hold the frame: saying "a mask is painted" would send the user looking
            // for a mask that is not there.
            FrameLock::MaskPainted if self.masks.is_empty() && !self.masks.marks_is_empty() => {
                t!("cleaning.region_frame.status.marks_drawn").to_string()
            }
            FrameLock::MaskPainted => t!("cleaning.region_frame.status.mask_painted").to_string(),
            // The status names the recompute while it runs, so a disabled «Применить» says why.
            FrameLock::ResultPending if self.result_settling => t!("cleaning.region_frame.status.result_settling").to_string(),
            FrameLock::ResultPending => t!("cleaning.region_frame.status.result_pending").to_string(),
            FrameLock::Processing => t!("cleaning.region_frame.status.processing").to_string(),
        }
    }

    /// Whether a stroke may reach the mask right now.
    ///
    /// Painting is refused while a consumer is running and while a result waits to be applied
    /// or dropped: in both states the mask describes work already handed over, and editing it
    /// would make the pending result describe a mask that no longer exists.
    #[must_use]
    fn mask_paintable(&self) -> bool {
        matches!(self.lock(), FrameLock::Free | FrameLock::MaskPainted)
    }

    /// Where page `page_idx` sits this frame and how large it is in SOURCE PIXELS.
    ///
    /// The overlay image is authoritative for the size when one is allocated for the page.
    /// Otherwise it is re-derived from the page's screen rect and the zoom, because the
    /// canvas lays pages out as `screen = source_px * zoom + translation` — the same
    /// derivation `CanvasView::page_source_size_from_scene` makes from its private world
    /// rects. `None` when the canvas has not laid the page out yet.
    #[must_use]
    fn page_placement(canvas: &CanvasView, page_idx: usize, zoom: f32) -> Option<PagePlacement> {
        let screen = canvas.page_scene_rect(page_idx)?;
        if let Some([w, h]) = canvas.overlay_size(page_idx) {
            return Some(PagePlacement { screen, w, h, zoom });
        }
        if !zoom.is_finite() || zoom <= 0.0 {
            return None;
        }
        let w = clamp_px((screen.width() / zoom).round(), usize::MAX).max(1);
        let h = clamp_px((screen.height() / zoom).round(), usize::MAX).max(1);
        Some(PagePlacement { screen, w, h, zoom })
    }

    /// Places an unplaced frame on the canvas' current page, centred in the usable viewport.
    ///
    /// Returns `false` when the canvas cannot say where that page is yet, in which case the
    /// caller skips the whole pass and tries again next frame.
    fn ensure_placed(&mut self, canvas: &CanvasView, usable: Rect, zoom: f32) -> bool {
        if self.is_placed() {
            return true;
        }
        let page_idx = canvas.current_page_idx();
        let Some(page) = Self::page_placement(canvas, page_idx, zoom) else {
            return false;
        };
        // The same snap a resize drag uses, so the first rectangle is already the one the
        // consumer accepts on this page (or, when none fits, the red one a drag would reach).
        let (w, h) = geometry::snap_size(
            DEFAULT_FRAME_SIDE_PX.min(page.w),
            DEFAULT_FRAME_SIDE_PX.min(page.h),
            page.w,
            page.h,
            &self.constraints,
        );

        // Centre on the visible part of the page when there is one, so a frame spawned while
        // the page is half scrolled away still appears where the user is looking.
        let visible = page.screen.intersect(usable);
        let anchor = if visible.is_positive() { visible.center() } else { page.screen.center() };
        let (cx, cy) = screen_pos_to_page_px(page.screen, zoom, anchor, page.w, page.h);
        let rect = OverlayRectPx {
            x: cx.saturating_sub(w / 2).min(page.w.saturating_sub(w)),
            y: cy.saturating_sub(h / 2).min(page.h.saturating_sub(h)),
            w,
            h,
        };
        self.page_idx = Some(page_idx);
        self.rect_px = Some(rect);
        self.masks.resize(w, h);
        true
    }

    /// Re-anchors the frame to `next_page`, keeping its size and its screen position as far
    /// as the new page allows. Called only for a free frame, so clearing the mask stack on a
    /// geometry change cannot lose work (D4).
    fn move_to_page(&mut self, canvas: &CanvasView, next_page: usize, frame_screen: Rect, zoom: f32) {
        let Some(rect_px) = self.rect_px else {
            return;
        };
        let Some(page) = Self::page_placement(canvas, next_page, zoom) else {
            return;
        };
        let (x, y) = screen_pos_to_page_px(page.screen, zoom, frame_screen.min, page.w, page.h);
        let w = rect_px.w.min(page.w).max(1);
        let h = rect_px.h.min(page.h).max(1);
        self.page_idx = Some(next_page);
        self.rect_px = Some(OverlayRectPx {
            x: x.min(page.w.saturating_sub(w)),
            y: y.min(page.h.saturating_sub(h)),
            w,
            h,
        });
        if (w, h) != (rect_px.w, rect_px.h) {
            self.masks.resize(w, h);
        }
    }

    /// The page transition rule of the design, fed with every page the project has.
    ///
    /// Enumerating all pages is cheap — `page_scene_rect` is a vector lookup — and it is what
    /// makes the rule order-independent: `choose_page` picks the largest visible candidate
    /// itself.
    #[must_use]
    fn page_choice(canvas: &CanvasView, page_idx: usize, page_screen: Rect, frame_size: Vec2, usable: Rect, page_count: usize) -> PageChoice {
        let current = PageView { page_idx, visible: page_screen.intersect(usable) };
        let candidates: Vec<PageView> = (0..page_count)
            .filter(|idx| *idx != page_idx)
            .filter_map(|idx| {
                let rect = canvas.page_scene_rect(idx)?;
                Some(PageView { page_idx: idx, visible: rect.intersect(usable) })
            })
            .collect();
        geometry::choose_page(&current, frame_size, &candidates)
    }

    /// The whole per-frame pass: anchor, keep in view, sense, paint, and report intent.
    ///
    /// `canvas` is borrowed SHARED on purpose — the frame decides, the tool acts. Run this
    /// from `CleaningTool::draw_overlay_ui`, which is the only hook that owns the context,
    /// the canvas and the project at once.
    #[must_use]
    pub fn update(&mut self, ctx: &egui::Context, canvas: &CanvasView, host: FrameHost<'_>) -> FrameOutcome {
        let mut outcome = FrameOutcome::default();
        self.hitbox = None;

        // 0. Dock-panel requests are folded FIRST, so they survive every early return below.
        //    A locked frame may be scrolled off-screen, and its panel is then the only
        //    surface that can resolve it — dropping the request there would strand the frame.
        let pending = std::mem::take(&mut self.pending);
        fold_pending(pending, self.buttons(), &mut outcome);
        outcome.variant = pending.variant.filter(|_| self.variant_row_shown());

        let Some(viewport) = canvas.visible_scene_rect() else {
            // The canvas has not laid out yet; a gesture cannot be continued against geometry
            // that does not exist.
            self.cancel_gestures();
            return outcome;
        };
        let zoom = canvas.zoom();
        // A frame that has not been placed yet has no hitbox to measure the panels against,
        // so the viewport itself stands in for one: every overlapping panel then lands in the
        // both-axes branch of the cut rule and is charged by least area, which is the
        // conservative reading and still order-independent.
        let placement_usable = geometry::usable_viewport_for(viewport, viewport, host.panel_rects);
        if !self.ensure_placed(canvas, placement_usable, zoom) {
            self.cancel_gestures();
            return outcome;
        }
        let Some(anchor) = self.resolve_anchor(canvas, zoom) else {
            self.cancel_gestures();
            return outcome;
        };
        let lock = self.lock();
        let frame_screen = anchor.page.screen_rect(anchor.rect_px);
        // The dock panels are cut RELATIVE to the frame's own hitbox, so a right-docked panel
        // that happens to start near the top of the viewport costs the frame the right edge
        // and never a full-width band across the top. Derived from the hitbox the frame has
        // right now and deliberately not recomputed after the page transition below: a
        // transition preserves the frame's screen position, and the next pass re-derives this
        // anyway — the same per-frame convergence the keep-in-view clamp already relies on.
        let chrome = chrome(self.variant_row_shown());
        let usable = geometry::usable_viewport_for(hitbox_rect(frame_screen, &chrome), viewport, host.panel_rects);

        // 1. Page transition — only for a free frame, and only while nothing is being
        //    dragged: re-anchoring under a live drag would move the frame out from under the
        //    pointer. Re-resolving afterwards is what keeps the rest of the pass working on
        //    the NEW page's geometry rather than one frame behind it.
        let anchor = if lock.is_free()
            && self.drag.is_none()
            && let PageChoice::MoveTo(next) =
                Self::page_choice(canvas, anchor.page_idx, anchor.page.screen, frame_screen.size(), usable, host.page_count)
        {
            self.move_to_page(canvas, next, frame_screen, zoom);
            let Some(moved) = self.resolve_anchor(canvas, zoom) else {
                self.cancel_gestures();
                return outcome;
            };
            moved
        } else {
            anchor
        };

        // 2. Keep-in-view (D3). The same call also implements "manual dragging stops at the
        //    viewport border"; there is no second clamp for dragging anywhere.
        let rect_px = keep_in_view_px(lock, anchor.rect_px, &anchor.page, usable);
        self.rect_px = Some(rect_px);
        self.page_px = Some([anchor.page.w, anchor.page.h]);
        let frame_screen = anchor.page.screen_rect(rect_px);

        let hitbox = hitbox_rect(frame_screen, &chrome);
        // 3. Off-screen: only a locked frame can get here (a free one was just pulled back),
        //    and it gets an arrow instead of a chrome nobody could reach.
        if !hitbox.intersect(usable).is_positive() {
            if let Some(arrow) = geometry::offscreen_arrow(frame_screen, usable) {
                let painter = ctx
                    .layer_painter(egui::LayerId::new(egui::Order::Middle, Id::new((FRAME_AREA_ID, "arrow"))))
                    .with_clip_rect(usable);
                render::paint_offscreen_arrow(&painter, &arrow, self.visual());
            }
            // Nothing can be sensed this frame, so no gesture can continue either.
            self.cancel_gestures();
            return outcome;
        }

        // 4. The interactive pass. ONE area, sized to the hitbox (never to the viewport) and
        //    on `Order::Middle` so the dock panels on `Order::Foreground` stay above it.
        let area = egui::Area::new(Id::new(FRAME_AREA_ID))
            .order(egui::Order::Middle)
            .fixed_pos(hitbox.min)
            .constrain(false)
            .movable(false)
            .interactable(true)
            .show(ctx, |ui| {
                ui.set_clip_rect(usable);
                self.pass(ui, PassCtx { page: anchor.page, usable, hitbox, frame_screen, lock }, host.input)
            });
        // 5. The frame's own chrome asks for the same actions as the dock panel, so the two
        //    are merged rather than one replacing the other.
        outcome.merge(area.inner);
        self.publish_touch_layout(ctx, canvas, anchor.page);
        outcome
    }

    /// Registers this frame's area as a touch capture layer of `canvas` (a finger on the body
    /// pans) and its chrome as touch holes (a finger there operates the strip, the handles and
    /// the buttons). Uses the rectangle the pass settled on, like the painting does.
    fn publish_touch_layout(&self, ctx: &egui::Context, canvas: &CanvasView, page: PagePlacement) {
        let owner = canvas.touch_owner_id();
        touch::publish_capture_layer(ctx, owner, egui::LayerId::new(egui::Order::Middle, Id::new(FRAME_AREA_ID)));
        let (Some(hitbox), Some(rect_px)) = (self.hitbox, self.rect_px) else {
            return;
        };
        for hole in chrome_touch_holes(hitbox, page.screen_rect(rect_px)) {
            touch::publish_hole(ctx, owner, hole);
        }
    }

    /// Everything the pass needs about the page the frame is anchored to, this frame.
    ///
    /// `None` when the frame is not placed, when the canvas cannot say where its page is, or
    /// when the page has no usable size — in each case the caller skips the pass entirely
    /// rather than deriving a screen rect from missing geometry.
    #[must_use]
    fn resolve_anchor(&self, canvas: &CanvasView, zoom: f32) -> Option<PageAnchor> {
        let page_idx = self.page_idx?;
        let rect_px = self.rect_px?;
        let page = Self::page_placement(canvas, page_idx, zoom)?;
        Some(PageAnchor { page_idx, rect_px, page })
    }

    /// Senses the frame's widgets, applies what they did and paints the result.
    fn pass(&mut self, ui: &mut egui::Ui, cx: PassCtx, input: &InputFrame) -> FrameOutcome {
        let mut outcome = FrameOutcome::default();
        let strip = Rect::from_min_max(cx.hitbox.min, pos2(cx.hitbox.max.x, cx.hitbox.min.y + TOP_STRIP_H));

        // A hover sensor over the whole hitbox gives the area its size (and therefore its
        // entry in egui's layer hit-test) and swallows hover that would otherwise reach the
        // canvas between the widgets. Allocated FIRST: a later allocation wins the pointer,
        // so every real control below stays reachable (`egui-docs/06-overlays.md` §6).
        ui.allocate_rect(cx.hitbox, Sense::hover());

        // A hidden frame has no strip to grab: sensing the grip would still claim its pointer
        // and set the move cursor over an empty spot. The hitbox above stays as it is, so the
        // button row neither jumps nor stops capturing the pointer while hidden.
        if !chrome_hidden(self.buttons(), self.frame_hidden) {
            self.sense_strip_drag(ui, strip, input);
        }
        if cx.lock.is_free() {
            self.sense_handles(ui, cx.frame_screen, input);
        }
        // Drag-only: such a widget is dragged from the press on (egui `interaction.rs`), so a
        // click without movement still paints a dot.
        let body = ui.interact(cx.frame_screen, Id::new((FRAME_AREA_ID, "body")), Sense::drag());
        self.sense_mask_painting(ui, &body, cx.frame_screen, input);
        // The pointer of a drag already claimed through a `Response`: the occlusion test ran
        // when the drag started, so following it raw afterwards is what egui itself does.
        let pointer = ui.ctx().input(|i| i.pointer.interact_pos());
        self.apply_drag(pointer, cx);

        // The drag may have moved or resized the frame; everything below is painted at the
        // rectangle it settled on, so the frame follows the pointer without a frame of lag.
        let Some(rect_px) = self.rect_px else {
            return outcome;
        };
        let frame_screen = cx.page.screen_rect(rect_px);
        let hitbox = hitbox_rect(frame_screen, &chrome(self.variant_row_shown()));
        self.hitbox = Some(hitbox.intersect(cx.usable));

        let lock = self.lock();
        let visual = derive_visual(lock, self.size_violation());
        // The button row is sensed BEFORE the contents are painted, because «Сравнить» is a
        // MOMENTARY hold: the frame must react in the very frame the press arrives, or the
        // result would stay visible until the next unrelated input event repaints the canvas.
        // The rows lie strictly below the frame body and below the bottom handles, so drawing
        // them first changes neither the picture nor any widget's pointer claim.
        self.draw_rows(ui, hitbox, frame_screen.bottom(), visual, &mut outcome);
        // Read AFTER the button row was sensed, so a click on «Скрыть рамку» takes effect in
        // the very frame it lands in, exactly like the «Сравнить» hold.
        let chrome_hidden = chrome_hidden(self.buttons(), self.frame_hidden);
        self.paint_contents(ui, frame_screen, rect_px, lock, chrome_hidden);
        if !chrome_hidden {
            render::paint_frame_border(ui.painter(), frame_screen, visual);
            render::paint_handles(ui.painter(), frame_screen, visual, lock.is_free());
            let strip = Rect::from_min_max(hitbox.min, pos2(hitbox.max.x, hitbox.min.y + TOP_STRIP_H));
            self.draw_strip(ui, strip);
        }
        // Last, so the ring sits above the mask previews, the border and the chrome.
        self.paint_brush_cursor(ui, &body, frame_screen, rect_px);
        outcome
    }

    /// Paints the marks, the mask layers over them and, on top, the pending result (§6 of the
    /// design: marks, then masks in index order, the result last). A marks rectangle in
    /// flight is previewed between the marks and the masks, where it will land.
    ///
    /// The result is SKIPPED while «Сравнить» is held (`result_hidden`), which is the whole
    /// point of that button: the user sees the original pixels under the pending result. The
    /// mask layers and the marks keep drawing in both states — they are the user's own marking,
    /// equally present before and after the run, and blinking them would disturb the comparison.
    ///
    /// `chrome_hidden` (the «Скрыть рамку» toggle, `chrome_hidden()`) skips the marks, the marks
    /// rectangle preview and the mask layers instead, keeping the result: the user wants to see
    /// the result alone against the page.
    fn paint_contents(&mut self, ui: &mut egui::Ui, frame_screen: Rect, rect_px: OverlayRectPx, lock: FrameLock, chrome_hidden: bool) {
        let ctx = ui.ctx().clone();
        self.masks.ensure_textures(&ctx);
        if !chrome_hidden {
            self.masks.draw_marks(ui.painter(), frame_screen);
            self.paint_marks_rect_preview(ui, frame_screen, rect_px);
            self.masks.draw_masks(ui.painter(), frame_screen);
        }
        let hidden = result_hidden(self.buttons(), self.compare_held);
        if let Some(result) = self.result.as_mut()
            && !hidden
        {
            result.ensure_texture(&ctx);
            result.draw(ui.painter(), frame_screen);
        }
        if processing_scrim_shown(lock, self.result.is_some()) {
            render::paint_processing_scrim(ui.painter(), frame_screen);
        }
    }

    /// Senses the drag grip of the top strip and starts / ends a move drag
    /// (`cleaning.frame.move`; another button's drag does nothing).
    fn sense_strip_drag(&mut self, ui: &mut egui::Ui, strip: Rect, input: &InputFrame) {
        let grip = self.grip_rect(strip);
        let response = ui.interact(grip, Id::new((FRAME_AREA_ID, "grip")), Sense::click_and_drag());
        let phase = input.gesture_for(&response, &[(input::TARGET_FRAME_GRIP, true)]).filter(|hit| hit.action == input::FRAME_MOVE).map(|hit| hit.phase);
        if phase == Some(HitPhase::DragStarted)
            && self.lock().is_free()
            && let (Some(origin), Some(start)) = (response.interact_pointer_pos(), self.rect_px)
        {
            self.drag = Some(DragState { kind: DragKind::Move, origin, start });
        }
        if response.drag_stopped() && matches!(self.drag.map(|d| d.kind), Some(DragKind::Move)) {
            self.drag = None;
        }
        if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Move);
        }
    }

    /// Senses the eight resize handles and starts / ends a resize drag.
    ///
    /// A corner handle occupies an L-shaped area — the three quadrants of its box that lie
    /// outside the frame — which no single rectangle describes, so it is sensed through TWO
    /// `ui.interact` calls with distinct ids. Both drive the SAME handle: the drag state is
    /// keyed by `HandleKind`, never by the rectangle the pointer happened to grab, so which
    /// of the two `Response`s reports the gesture makes no difference to what it does.
    ///
    /// A resize is `cleaning.frame.resize` on either rect; another button's drag does nothing.
    fn sense_handles(&mut self, ui: &mut egui::Ui, frame_screen: Rect, input: &InputFrame) {
        let points = handle_points(frame_screen);
        for (handle, point) in HandleKind::ALL.into_iter().zip(points) {
            let (primary, secondary) = handle_hit_rects(point, handle);
            let response = ui.interact(primary, Id::new((FRAME_AREA_ID, "handle", handle.id_suffix())), Sense::click_and_drag());
            // The id must differ from the first one: two widgets sharing an id in the same
            // frame collide in egui's widget map and only one of them keeps its interaction.
            let corner = secondary
                .map(|rect| ui.interact(rect, Id::new((FRAME_AREA_ID, "handle_corner", handle.id_suffix())), Sense::click_and_drag()));

            let resize_started = |response: &egui::Response| {
                input
                    .gesture_for(response, &[(input::TARGET_FRAME_HANDLE, true)])
                    .is_some_and(|hit| hit.action == input::FRAME_RESIZE && hit.phase == HitPhase::DragStarted)
            };
            let started = resize_started(&response) || corner.as_ref().is_some_and(resize_started);
            let origin = response
                .interact_pointer_pos()
                .or_else(|| corner.as_ref().and_then(egui::Response::interact_pointer_pos));
            if started
                && let (Some(origin), Some(start)) = (origin, self.rect_px)
            {
                self.drag = Some(DragState { kind: DragKind::Resize(handle), origin, start });
            }
            let stopped = response.drag_stopped() || corner.as_ref().is_some_and(egui::Response::drag_stopped);
            if stopped && matches!(self.drag.map(|d| d.kind), Some(DragKind::Resize(_))) {
                self.drag = None;
            }
        }
    }

    /// Applies the live drag to `rect_px`, measured from the anchor captured when it started.
    ///
    /// A resize re-sizes the mask stack, which CLEARS it — legal only because a non-empty
    /// stack locks the frame and no drag can start on a locked one (D4).
    fn apply_drag(&mut self, pointer: Option<Pos2>, cx: PassCtx) {
        let Some(drag) = self.drag else {
            return;
        };
        let Some(pointer) = pointer else {
            return;
        };
        if !self.lock().is_free() {
            self.drag = None;
            return;
        }
        let delta = screen_delta_to_px(pointer - drag.origin, cx.page.zoom);
        let next = match drag.kind {
            DragKind::Move => moved_rect_px(drag.start, delta, cx.page.w, cx.page.h),
            DragKind::Resize(handle) => resized_rect_px(drag.start, handle, delta, cx.page.w, cx.page.h, &self.constraints),
        };
        // The same per-frame clamp as everywhere else: this is what makes a manual drag stop
        // at the viewport border, and there is deliberately no second clamp for it (D3).
        let next = keep_in_view_px(FrameLock::Free, next, &cx.page, cx.usable);
        if self.masks.size() != (next.w, next.h) {
            self.masks.resize(next.w, next.h);
        }
        self.rect_px = Some(next);
    }

    /// Paints a stroke into the active mask layer, or into the marks layer, while the body is
    /// being dragged; in marks mode `cleaning.frame.marks_rect` draws an unfilled rectangle.
    ///
    /// The gesture comes from `InputFrame::gesture_for` on the body's `Response`, resolved with
    /// the chord held at the PRESS: `cleaning.frame.paint` paints (or erases in the panel's
    /// erase mode), `cleaning.frame.erase` always erases — by default the right button or the
    /// erase mode held, the one gesture users expect for undoing a stray stroke (the same rule
    /// the FLUX.2 klein engine follows, `tools/ai_editor/engines/flux2_klein/`). A stroke starts
    /// only at its press, never halfway through a drag. While the view zoom modifier is held a
    /// paint / erase drag does not start (Z+drag never leaves a stroke behind). A marks stroke and
    /// a marks rectangle follow the same erase rule and erase to transparent.
    fn sense_mask_painting(&mut self, ui: &mut egui::Ui, body: &egui::Response, frame_screen: Rect, input: &InputFrame) {
        let Some(rect_px) = self.rect_px else {
            return;
        };
        if !self.mask_paintable() || self.drag.is_some() || self.painting_suppressed {
            self.last_paint_px = None;
            self.marks_rect = None;
            return;
        }
        let image_size = [rect_px.w, rect_px.h];
        let hit = input.gesture_for(body, &[(input::TARGET_FRAME_BODY, true)]);
        let pointer_px = || body.interact_pointer_pos().map(|pointer| super::super::base::scene_pointer_to_image_px(pointer, frame_screen, image_size));
        // A rectangle in flight follows the pointer until its drag ends and is committed then —
        // whatever the modifiers do meanwhile, so letting go of the rectangle mode early neither
        // drops the rectangle nor turns the rest of the drag into a stroke.
        if let Some(mut gesture) = self.marks_rect {
            let running = hit.as_ref().is_some_and(|hit| hit.action == input::FRAME_MARKS_RECT && matches!(hit.phase, HitPhase::DragStarted | HitPhase::Dragging));
            if running {
                if let Some(at) = pointer_px() {
                    gesture.end = at;
                }
                self.marks_rect = Some(gesture);
            } else {
                self.marks_rect = None;
                self.commit_marks_rect(gesture);
            }
            ui.ctx().request_repaint();
            return;
        }
        let Some(hit) = hit else {
            self.last_paint_px = None;
            return;
        };
        if hit.action == input::FRAME_MARKS_RECT {
            // Mask mode has no rectangle: the gesture paints nothing there.
            self.last_paint_px = None;
            if hit.phase == HitPhase::DragStarted
                && self.paint_target == PaintTarget::Marks
                && let Some(at) = pointer_px()
            {
                let erase = stroke_erases(hit.params.contains(&input::ERASE_MODE), self.erase);
                self.marks_rect = Some(MarksRectGesture { start: at, end: at, erase });
                ui.ctx().request_repaint();
            }
            return;
        }
        let stroke = hit.action == input::FRAME_PAINT || hit.action == input::FRAME_ERASE;
        let starting = hit.phase == HitPhase::DragStarted;
        let continuing = hit.phase == HitPhase::Dragging && self.last_paint_px.is_some();
        if !stroke || !(starting || continuing) || (starting && input.mode_active(view::ZOOM_MODIFIER)) {
            self.last_paint_px = None;
            return;
        }
        let Some(to) = pointer_px() else {
            self.last_paint_px = None;
            return;
        };
        let from = self.last_paint_px.unwrap_or(to);
        let erase = stroke_erases(hit.action == input::FRAME_ERASE, self.erase);
        // A radius for the mask writer, a diameter for the marks writer (`marks_brush`).
        let size = self.active_brush().radius_px();
        // One snapshot per stroke, taken before the first segment reaches the buffer, into the
        // one history both layers share.
        match self.paint_target {
            PaintTarget::Mask => {
                if starting {
                    self.masks.push_undo();
                }
                self.masks.paint_segment(from, to, size, erase);
            }
            PaintTarget::Marks => {
                if starting {
                    self.masks.push_marks_undo();
                }
                self.masks.paint_marks_segment(from, to, size, self.marks_color, erase);
            }
        }
        self.last_paint_px = Some(to);
        ui.ctx().request_repaint();
    }

    /// Wall thickness of a marks rectangle, in region pixels: the marks brush's size, which is
    /// a diameter (`marks_brush`), so a wall is exactly as wide as a stroke of the same brush.
    #[must_use]
    fn marks_rect_thickness(&self) -> usize {
        self.active_brush().radius_px().max(1)
    }

    /// Commits a released marks rectangle into the marks layer as ONE undo step.
    ///
    /// A press released where it started is a Ctrl+click, not a rectangle: it leaves nothing
    /// behind and takes no undo step, so a stray click never drops a dot on the marks.
    fn commit_marks_rect(&mut self, gesture: MarksRectGesture) {
        if gesture.start == gesture.end {
            return;
        }
        let (w, h) = self.masks.size();
        let boxes = hollow_rect_boxes(w, h, gesture.start, gesture.end, self.marks_rect_thickness());
        if boxes.is_empty() {
            return;
        }
        self.masks.push_marks_undo();
        self.masks.paint_marks_boxes(&boxes, self.marks_color, gesture.erase);
    }

    /// Paints the marks rectangle in flight exactly where its release will land: the pixel
    /// boxes `hollow_rect_boxes` yields, mapped onto the frame's screen rect.
    fn paint_marks_rect_preview(&self, ui: &egui::Ui, frame_screen: Rect, rect_px: OverlayRectPx) {
        let Some(gesture) = self.marks_rect else {
            return;
        };
        if rect_px.w == 0 || rect_px.h == 0 {
            return;
        }
        let scale = vec2(frame_screen.width() / px_f32(rect_px.w), frame_screen.height() / px_f32(rect_px.h));
        let to_screen = |x: usize, y: usize| frame_screen.min + vec2(px_f32(x) * scale.x, px_f32(y) * scale.y);
        let boxes: Vec<Rect> = hollow_rect_boxes(rect_px.w, rect_px.h, gesture.start, gesture.end, self.marks_rect_thickness())
            .into_iter()
            .map(|(x0, y0, x1, y1)| Rect::from_min_max(to_screen(x0, y0), to_screen(x1, y1)))
            .collect();
        render::paint_marks_rect_preview(ui.painter(), &boxes, (!gesture.erase).then_some(self.marks_color));
    }

    /// Paints the brush ring over the frame body, above everything else the pass drew.
    ///
    /// It lives here and not in `CleaningTool::draw_cursor` because
    /// `tab.rs::draw_active_tool_cursor` draws a tool cursor only while the pointer is on the
    /// canvas view, and the frame's `Area` is not the canvas — a ring requested from that hook
    /// could therefore never appear over the one rectangle it belongs to.
    /// Nothing is drawn while a stroke could not reach the mask, so the ring never advertises
    /// an edit the frame would refuse. The ring is the CURRENT brush's: in mask mode
    /// `MaskBrush`'s own radius ring at the pointer; in marks mode a ring of HALF the marks size
    /// (a diameter, `marks_brush`) around the centre of the dot the next stamp will paint
    /// (`marks_disc_center_px`), with a thin cross of the marks colour on that centre.
    fn paint_brush_cursor(&self, ui: &mut egui::Ui, body: &egui::Response, frame_screen: Rect, rect_px: OverlayRectPx) {
        if !self.mask_paintable() || self.painting_suppressed || !body.contains_pointer() {
            return;
        }
        // The hover DECISION came from the `Response` above; this reads only the position to
        // draw at, and `interact_pos` is what keeps the ring under the pointer during a stroke.
        let Some(pointer) = ui
            .ctx()
            .input(|i| i.pointer.interact_pos().or_else(|| i.pointer.hover_pos()))
        else {
            return;
        };
        let image_size = [rect_px.w, rect_px.h];
        match self.paint_target {
            PaintTarget::Mask => self.active_brush().draw_circle_cursor_on_image(ui, frame_screen, image_size, pointer),
            PaintTarget::Marks => {
                if !frame_screen.contains(pointer) || rect_px.w == 0 || rect_px.h == 0 {
                    return;
                }
                let diameter = self.active_brush().radius_px().max(1);
                // The same pointer -> pixel mapping the stroke uses, so the ring sits on the dot
                // the stamp will actually paint.
                let anchor = super::super::base::scene_pointer_to_image_px(pointer, frame_screen, image_size);
                let (cx, cy) = marks_disc_center_px(anchor, diameter);
                let scale = vec2(frame_screen.width() / px_f32(rect_px.w), frame_screen.height() / px_f32(rect_px.h));
                let center = frame_screen.min + vec2(cx * scale.x, cy * scale.y);
                let radius = px_f32(diameter) * 0.5 * (scale.x + scale.y) * 0.5;
                ui.ctx().set_cursor_icon(egui::CursorIcon::None);
                render::paint_brush_ring(ui.painter(), center, radius);
                render::paint_crosshair(ui.painter(), center, self.marks_color);
            }
        }
    }

    /// Rect of the drag grip: the strip minus the mask-layer chips on its right.
    #[must_use]
    fn grip_rect(&self, strip: Rect) -> Rect {
        let count = self.masks.layer_count();
        if count == 0 {
            return strip;
        }
        let leftmost = render::layer_chip_rect(strip, 0, count);
        Rect::from_min_max(strip.min, pos2(leftmost.left().max(strip.left()) - 2.0, strip.max.y)).intersect(strip)
    }

    /// Paints the top strip and senses its mask-layer chips.
    fn draw_strip(&mut self, ui: &mut egui::Ui, strip: Rect) {
        render::paint_row_background(ui.painter(), strip);
        render::paint_grip(ui.painter(), self.grip_rect(strip), matches!(self.drag.map(|d| d.kind), Some(DragKind::Move)));

        let count = self.masks.layer_count();
        let active = self.masks.active();
        for idx in 0..count {
            let rect = render::layer_chip_rect(strip, idx, count);
            // The tooltip names the layer the ACTIVE consumer declared, so a chip does not stay
            // an anonymous coloured square when the consumer changes what its layers mean.
            let response = ui
                .interact(rect, Id::new((FRAME_AREA_ID, "layer", idx)), Sense::click())
                .on_hover_text(tf!("cleaning.region_frame.layer_tooltip", name = self.layer_label(idx)));
            let tint = self.layers.get(idx).map_or(Color32::GRAY, |layer| layer.tint);
            render::paint_layer_chip(ui.painter(), rect, idx.saturating_add(1), idx == active, tint);
            if response.clicked() {
                self.masks.set_active(idx);
            }
        }
    }

    /// Paints the button row and the status line below the frame, records what was pressed,
    /// settles `compare_held` for this frame and flips the «Скрыть рамку» latch on its click.
    ///
    /// The rows take their horizontal extent from the HITBOX, not from the frame's screen
    /// rect: the hitbox is the frame widened to `CHROME_MIN_W` when the zoom made the frame
    /// narrower than its own chrome, and it is also what the keep-in-view clamp holds inside
    /// the viewport, so laying the rows out anywhere else would put them where nothing
    /// guarantees they are reachable.
    ///
    /// Runs BEFORE `paint_contents` in the pass: «Сравнить» is a momentary hold and its effect
    /// on the result layer must land in the same frame as the press. For the same reason the
    /// status row is painted only AFTER the buttons were sensed: «Скрыть рамку» hides it, and
    /// a status painted first would survive the frame of the click.
    fn draw_rows(&mut self, ui: &mut egui::Ui, hitbox: Rect, frame_bottom: f32, visual: FrameVisual, outcome: &mut FrameOutcome) {
        // Measured from the outer edge of the bottom handles, not from the frame itself, or
        // the button row would be painted over the two corner discs and the bottom midpoint one.
        let buttons_top = frame_bottom + HANDLE_RADIUS + CHROME_GAP;
        let buttons = Rect::from_min_max(pos2(hitbox.left(), buttons_top), pos2(hitbox.right(), buttons_top + BUTTONS_H));
        let variants = self.variant_row_shown().then(|| {
            let top = buttons.bottom() + CHROME_GAP;
            Rect::from_min_max(pos2(hitbox.left(), top), pos2(hitbox.right(), top + VARIANTS_H))
        });
        let status_top = variants.map_or(buttons.bottom(), |row| row.bottom()) + CHROME_GAP;
        let status = Rect::from_min_max(pos2(hitbox.left(), status_top), pos2(hitbox.right(), status_top + STATUS_H));

        render::paint_row_background(ui.painter(), buttons);
        self.sense_buttons(ui, buttons, outcome);
        // Before the hidden return: switching variants is what the hidden frame is for, so the
        // row stays with the buttons.
        if let Some(row) = variants {
            render::paint_row_background(ui.painter(), row);
            self.sense_variant_row(ui, row, outcome);
        }

        if chrome_hidden(self.buttons(), self.frame_hidden) {
            return;
        }
        render::paint_row_background(ui.painter(), status);
        // The frame size sits at the right end of the status row; the status line is elided to
        // end before it (minus a gap), so the two never overlap however narrow the frame is.
        let status_text_rect = match self.rect_px {
            Some(rect_px) => {
                let size_label = tf!("cleaning.region_frame.size_label", width = rect_px.w, height = rect_px.h);
                let size_left = render::paint_size_text(ui.painter(), status, &size_label, visual);
                Rect::from_min_max(status.min, pos2((size_left - CHROME_GAP).max(status.left()), status.bottom()))
            }
            None => status,
        };
        render::paint_status_text(ui.painter(), status_text_rect, &self.status_text(), visual);
    }

    /// Senses the five buttons of the chrome row laid out in `row`: records the requests in
    /// `outcome`, settles `compare_held` and flips the `frame_hidden` latch.
    ///
    /// Slot order: «Применить», «Сравнить», «Скрыть рамку», «Отменить», «Стереть маску».
    fn sense_buttons(&mut self, ui: &mut egui::Ui, row: Rect, outcome: &mut FrameOutcome) {
        let enabled = self.buttons();
        // «Сравнить» and «Скрыть рамку» sit next to «Применить»: all three act on the pending
        // result, and they are enabled by (nearly) the same condition.
        let slots = split_row(row, 5);
        if chrome_button(ui, slots[0], "apply", t!("cleaning.region_frame.button.apply"), enabled.apply, false).clicked() {
            outcome.apply_requested = true;
        }
        let compare = chrome_button(ui, slots[1], "compare", t!("cleaning.region_frame.button.compare"), enabled.compare, false)
            .on_hover_text(t!("cleaning.region_frame.button.compare_tooltip"));
        // Recomputed from scratch, never toggled: the hold ends by itself when the pointer
        // button is released, and ANDing it with the enablement means applying or cancelling
        // the result cannot strand the frame with an invisible one.
        self.compare_held = enabled.compare && compare.is_pointer_button_down_on();
        let hidden = chrome_hidden(enabled, self.frame_hidden);
        if chrome_button(ui, slots[2], "hide_frame", t!("cleaning.region_frame.button.hide_frame"), enabled.hide_frame, hidden)
            .on_hover_text(t!("cleaning.region_frame.button.hide_frame_tooltip"))
            .clicked()
        {
            // Flipped from the EFFECTIVE state, not from the raw latch, so a click always does
            // what the button's selected look promises.
            self.frame_hidden = !hidden;
        }
        if chrome_button(ui, slots[3], "cancel", t!("cleaning.region_frame.button.cancel"), enabled.cancel, false).clicked() {
            outcome.cancel_requested = true;
        }
        if chrome_button(ui, slots[4], "clear_mask", t!("cleaning.region_frame.button.clear_mask"), enabled.clear_mask, false).clicked() {
            outcome.clear_mask_requested = true;
        }
    }

    /// Senses the variant switcher laid out in `row`: ◀, the combo, ▶. A pick lands in `outcome`;
    /// the host performs it, so a frame never decides which image it shows.
    fn sense_variant_row(&self, ui: &mut egui::Ui, row: Rect, outcome: &mut FrameOutcome) {
        let Some(variants) = self.variant_row() else {
            return;
        };
        let [prev, combo, next] = variant_row_layout(row);
        if chrome_button(ui, prev, "variant_prev", "◀", true, false).on_hover_text(t!("cleaning.region_frame.variant_prev_tooltip")).clicked() {
            outcome.variant = Some(VariantPick::Prev);
        }
        let builder = egui::UiBuilder::new().max_rect(combo).id_salt((FRAME_AREA_ID, "variants"));
        let picked = ui
            .scope_builder(builder, |ui| {
                // What actually sets a combo button's height, as for `Button`.
                ui.spacing_mut().interact_size.y = VARIANTS_H;
                variant_combo(ui, (FRAME_AREA_ID, "variant_combo"), combo.width(), variants)
            })
            .inner;
        if picked.is_some() {
            outcome.variant = picked;
        }
        if chrome_button(ui, next, "variant_next", "▶", true, false).on_hover_text(t!("cleaning.region_frame.variant_next_tooltip")).clicked() {
            outcome.variant = Some(VariantPick::Next);
        }
    }
}

/// The three cells of the variant switcher in `row`, left to right: the arrows, `BUTTONS_H` wide,
/// around the combo, the group centred on the row. Pure.
#[must_use]
fn variant_row_layout(row: Rect) -> [Rect; 3] {
    let width = BUTTONS_H + BUTTON_GAP + VARIANT_COMBO_W + BUTTON_GAP + BUTTONS_H;
    let left = row.center().x - width / 2.0;
    let cell = |left: f32, width: f32| Rect::from_min_size(pos2(left, row.top()), vec2(width, row.height()));
    let combo_left = left + BUTTONS_H + BUTTON_GAP;
    [cell(left, BUTTONS_H), cell(combo_left, VARIANT_COMBO_W), cell(combo_left + VARIANT_COMBO_W + BUTTON_GAP, BUTTONS_H)]
}

/// The label of one variant: «Генерация #X: N/Y», or «Генерация #X: N/Y · <engine>» when
/// `engine` names the engine that produced it (`VariantRow::engine_titles`: only while the held
/// variants come from two or more engines). Resolved per call, so it follows a language switch.
#[must_use]
pub(super) fn variant_label(pos: VariantPos, engine: Option<&str>) -> String {
    match engine {
        Some(engine) => tf!("cleaning.region_frame.variant_engine_label", generation = pos.generation, n = pos.n, of = pos.of, engine = engine),
        None => tf!("cleaning.region_frame.variant_label", generation = pos.generation, n = pos.n, of = pos.of),
    }
}

/// The label of flat variant `index` of `row`, engine name included while the row carries them.
#[must_use]
fn row_variant_label(row: &VariantRow, index: usize) -> String {
    let engine = row.engine_titles.as_ref().and_then(|titles| titles.get(index)).map(String::as_str);
    row.order.pos(index).map_or_else(String::new, |pos| variant_label(pos, engine))
}

/// The variant combo, shared by the chrome row and the dock panel. Returns the pick when the
/// user chose another variant. The wheel over it cycles the variants and wraps, as the arrows do.
///
/// The selected text is TRUNCATED to the combo's width: with an engine name it may be longer
/// than the frame's fixed `VARIANT_COMBO_W`, and egui's default would either wrap it onto a
/// second line (a vertical layout, or the panel's wrapping row: `Ui::wrap_mode`,
/// `egui-0.36.2/src/ui.rs:589-606`), growing the button out of its 24 pt row, or extend the
/// button past its cell. `ComboBox::truncate` (`egui-0.36.2/src/containers/combo_box.rs:180`) lays
/// the text out against the available width (`:350-358`) and elides it. The full label is the
/// hover text while engine names are shown; the popup rows lay out unwrapped (`:411`), whole.
///
/// Its popup is a `Foreground` area of its own, so the frame's clip rect does not cut it
/// (`egui-docs/06-overlays.md` §7).
pub(super) fn variant_combo(ui: &mut egui::Ui, id_salt: impl std::hash::Hash + std::fmt::Debug, width: f32, row: &VariantRow) -> Option<VariantPick> {
    let mut flat = row.shown;
    let response = ms_widgets::WheelComboBox::from_id_salt(id_salt).width(width).truncate().show_index(ui, &mut flat, row.order.len(), |index| row_variant_label(row, index));
    if row.engine_titles.is_some() {
        response.on_hover_text(row_variant_label(row, row.shown));
    }
    (flat != row.shown).then_some(VariantPick::At(flat))
}

/// The page the frame is anchored to, resolved for one frame.
#[derive(Debug, Clone, Copy)]
struct PageAnchor {
    page_idx: usize,
    rect_px: OverlayRectPx,
    page: PagePlacement,
}

/// The per-pass geometry `RegionFrame::pass` and its helpers share.
///
/// A plain bundle rather than a growing argument list; every field is settled before the
/// pass starts and none of them changes inside it.
#[derive(Debug, Clone, Copy)]
struct PassCtx {
    page: PagePlacement,
    usable: Rect,
    hitbox: Rect,
    frame_screen: Rect,
    lock: FrameLock,
}

/// Splits a row into `count` equally wide slots separated by `BUTTON_GAP`.
///
/// `count` is a small literal at every call site; a zero would divide by zero, so it is
/// floored at one and yields the whole row.
#[must_use]
fn split_row(row: Rect, count: usize) -> Vec<Rect> {
    let count = count.max(1);
    let slots = f32::from(u16::try_from(count).unwrap_or(u16::MAX));
    let width = ((row.width() - BUTTON_GAP * (slots - 1.0)) / slots).max(1.0);
    (0..count)
        .map(|idx| {
            let step = f32::from(u16::try_from(idx).unwrap_or(u16::MAX));
            let left = row.left() + step * (width + BUTTON_GAP);
            Rect::from_min_size(pos2(left, row.top()), vec2(width, row.height()))
        })
        .collect()
}

/// One button of the chrome row. Returns the button's own `Response`.
///
/// The `Response` rather than a `bool`, because the row holds CLICK buttons (`.clicked()`),
/// the latching «Скрыть рамку» toggle and the momentary «Сравнить» hold
/// (`.is_pointer_button_down_on()`): a second, subtly different button construction living next
/// to this one would eventually drift from it in the disabled scope, the id salt, the truncation
/// or the minimum size. `selected` paints the button in egui's selected style
/// (`Button::selected`), which is how a latched toggle shows that it is on; every other button
/// passes `false`.
///
/// `id_suffix` is a non-localized literal so the widget id survives a language switch; the
/// caption is the localized text and is never an id source. The caption is TRUNCATED to the
/// slot: `CHROME_MIN_W` is sized to hold the five Russian and English chrome captions, but a
/// longer translation must be elided rather than painted over the neighbouring button.
#[must_use]
fn chrome_button(ui: &mut egui::Ui, rect: Rect, id_suffix: &'static str, label: &str, enabled: bool, selected: bool) -> egui::Response {
    let mut builder = egui::UiBuilder::new().max_rect(rect).id_salt((FRAME_AREA_ID, id_suffix));
    if !enabled {
        builder = builder.disabled();
    }
    ui.scope_builder(builder, |ui| ui.put(rect, egui::Button::new(label).selected(selected).truncate().min_size(rect.size())))
        .inner
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::test_support::InputBench;

    fn free_constraints() -> FrameConstraints {
        FrameConstraints { multiple: 1, min_side: 1, ..FrameConstraints::UNCONSTRAINED }
    }

    /// One layer spec per tint, all naming the same catalog key: the tests care about the
    /// layer COUNT and the tints, never about the labels.
    fn test_layers(tints: &[Color32]) -> Vec<MaskLayerSpec> {
        tints
            .iter()
            .map(|tint| MaskLayerSpec { tint: *tint, label_key: "cleaning.region_frame.status.free" })
            .collect()
    }

    fn rect_px(x: usize, y: usize, w: usize, h: usize) -> OverlayRectPx {
        OverlayRectPx { x, y, w, h }
    }

    fn screen(x0: f32, y0: f32, x1: f32, y1: f32) -> Rect {
        Rect::from_min_max(pos2(x0, y0), pos2(x1, y1))
    }

    // -----------------------------------------------------------------------------------
    // Lock derivation
    // -----------------------------------------------------------------------------------

    #[test]
    fn lock_is_free_only_when_nothing_is_held() {
        assert_eq!(derive_lock(false, false, true, false), FrameLock::Free);
        assert_eq!(derive_lock(false, false, false, false), FrameLock::MaskPainted);
        assert_eq!(derive_lock(false, true, true, false), FrameLock::ResultPending);
        assert_eq!(derive_lock(true, false, true, false), FrameLock::Processing);
    }

    #[test]
    fn lock_precedence_is_processing_result_mask() {
        // Every combination that could hold two reasons at once must report the strongest.
        assert_eq!(derive_lock(true, true, false, false), FrameLock::Processing);
        assert_eq!(derive_lock(true, false, false, false), FrameLock::Processing);
        assert_eq!(derive_lock(true, true, true, false), FrameLock::Processing);
        assert_eq!(derive_lock(false, true, false, false), FrameLock::ResultPending);
    }

    #[test]
    fn a_stroke_in_flight_locks_an_empty_mask() {
        // The button is still down, so the frame must stay held even with nothing painted.
        assert_eq!(derive_lock(false, false, true, true), FrameLock::MaskPainted);
        // The stronger reasons still win over it.
        assert_eq!(derive_lock(true, false, true, true), FrameLock::Processing);
        assert_eq!(derive_lock(false, true, true, true), FrameLock::ResultPending);
    }

    // -----------------------------------------------------------------------------------
    // Visual selection (D6)
    // -----------------------------------------------------------------------------------

    #[test]
    fn visual_follows_the_lock_when_the_size_is_valid() {
        assert_eq!(derive_visual(FrameLock::Free, None), FrameVisual::Free);
        assert_eq!(derive_visual(FrameLock::MaskPainted, None), FrameVisual::Occupied);
        assert_eq!(derive_visual(FrameLock::ResultPending, None), FrameVisual::Occupied);
        assert_eq!(derive_visual(FrameLock::Processing, None), FrameVisual::Occupied);
    }

    #[test]
    fn invalid_size_wins_over_occupied() {
        // D6: red over green, in every locked state, not just the free one.
        for lock in [FrameLock::Free, FrameLock::MaskPainted, FrameLock::ResultPending, FrameLock::Processing] {
            assert_eq!(derive_visual(lock, Some(SizeViolation::NotMultiple)), FrameVisual::Invalid, "lock {lock:?}");
        }
    }

    // -----------------------------------------------------------------------------------
    // Button enablement (§10.3)
    // -----------------------------------------------------------------------------------

    #[test]
    fn buttons_of_a_free_frame_with_an_empty_mask() {
        let b = derive_buttons(FrameLock::Free, None, true, true, false, false, false);
        assert_eq!(b, FrameButtons { process: false, apply: false, compare: false, hide_frame: false, cancel: false, clear_mask: false });
    }

    #[test]
    fn buttons_of_a_painted_frame() {
        let b = derive_buttons(FrameLock::MaskPainted, None, false, true, false, false, false);
        assert_eq!(b, FrameButtons { process: true, apply: false, compare: false, hide_frame: false, cancel: false, clear_mask: true });
    }

    #[test]
    fn buttons_of_a_painted_frame_with_an_invalid_size() {
        let b = derive_buttons(FrameLock::MaskPainted, Some(SizeViolation::TooSmall), false, true, false, false, false);
        assert!(!b.process, "an invalid size must block processing");
        assert!(!b.compare, "there is no result to compare against yet");
        assert!(b.clear_mask, "erasing the mask is how the user gets back to a free frame");
    }

    /// A held result leaves «Обработать» open (a further run adds a generation) and locks the
    /// mask it was made from.
    #[test]
    fn buttons_of_a_pending_result() {
        let b = derive_buttons(FrameLock::ResultPending, None, false, true, false, false, true);
        assert_eq!(b, FrameButtons { process: true, apply: true, compare: true, hide_frame: true, cancel: true, clear_mask: false });
    }

    /// A result being re-derived from new post-process settings cannot be applied (it would
    /// merge an image the settings no longer describe), but stays comparable and cancellable.
    #[test]
    fn buttons_of_a_settling_result() {
        let b = derive_buttons(FrameLock::ResultPending, None, false, true, false, true, true);
        assert_eq!(b, FrameButtons { process: true, apply: false, compare: true, hide_frame: true, cancel: true, clear_mask: false });
    }

    /// Settling needs a result, ends with it, and is named by the status line.
    #[test]
    fn settling_follows_the_pending_result() {
        let mut frame = RegionFrame::new(FrameConstraints::UNCONSTRAINED, &[]);
        frame.set_result_settling(true);
        assert!(!frame.result_settling(), "nothing settles without a result");
        frame.set_result(Some(ResultLayer::new(egui::ColorImage::filled([2, 2], Color32::WHITE))));
        frame.set_result_settling(true);
        assert!(frame.result_settling());
        assert!(!frame.buttons().apply && frame.buttons().compare);
        assert!(frame.replace_result_image(egui::ColorImage::filled([2, 2], Color32::BLACK), None));
        assert!(!frame.replace_result_image(egui::ColorImage::filled([3, 2], Color32::BLACK), None), "another size is refused");
        frame.set_result(None);
        assert!(!frame.result_settling(), "dropping the result ends the settling");
        frame.set_result(Some(ResultLayer::new(egui::ColorImage::filled([2, 2], Color32::WHITE))));
        frame.set_result_settling(true);
        frame.reset();
        assert!(!frame.result_settling(), "`reset` ends it too");
    }

    #[test]
    fn buttons_while_processing() {
        let b = derive_buttons(FrameLock::Processing, None, false, true, false, false, false);
        // No result exists yet, so there is nothing for «Сравнить» to hide.
        assert_eq!(b, FrameButtons { process: false, apply: false, compare: false, hide_frame: false, cancel: true, clear_mask: false });
    }

    /// A further run leaves the held result on screen: it can be looked at and looked under, it
    /// cannot be applied, and no second run starts.
    #[test]
    fn buttons_while_processing_over_a_result() {
        let b = derive_buttons(FrameLock::Processing, None, false, true, false, false, true);
        assert_eq!(b, FrameButtons { process: false, apply: false, compare: true, hide_frame: true, cancel: true, clear_mask: false });
    }

    /// A mask or marks may be erased only on an unlocked frame, whatever the stack holds.
    #[test]
    fn the_mask_cannot_be_cleared_while_results_are_held() {
        for (mask_empty, marks_empty) in [(false, true), (true, false), (false, false)] {
            assert!(derive_buttons(FrameLock::MaskPainted, None, mask_empty, marks_empty, false, false, false).clear_mask);
            assert!(!derive_buttons(FrameLock::ResultPending, None, mask_empty, marks_empty, false, false, true).clear_mask);
            assert!(!derive_buttons(FrameLock::Processing, None, mask_empty, marks_empty, false, false, true).clear_mask);
        }
    }

    /// The scrim dims only a frame with no result to judge.
    #[test]
    fn no_scrim_over_a_shown_result() {
        assert!(processing_scrim_shown(FrameLock::Processing, false));
        assert!(!processing_scrim_shown(FrameLock::Processing, true));
        assert!(!processing_scrim_shown(FrameLock::ResultPending, true));
    }

    /// A row of two variants, the second one shown.
    fn two_variant_row() -> VariantRow {
        use super::super::variants::{Variant, VariantStore};
        let image = Arc::new(egui::ColorImage::filled([2, 2], Color32::WHITE));
        let mut store = VariantStore::default();
        store.push_generation(Variant::final_pixels(Arc::clone(&image), 0), 1);
        store.push_generation(Variant::final_pixels(image, 0), 1);
        store.row(|_| String::new()).expect("two variants make a row")
    }

    /// The row takes hitbox height exactly while it is drawn: with a result and a row.
    #[test]
    fn the_row_grows_the_hitbox_only_while_shown() {
        let mut frame = frame_with_a_result();
        assert!(!frame.variant_row_shown());
        frame.set_variant_row(Some(two_variant_row()));
        assert!(frame.variant_row_shown());
        let body = screen(100.0, 100.0, 700.0, 300.0);
        let with = hitbox_rect(body, &chrome(frame.variant_row_shown()));
        assert_eq!(with.height(), hitbox_rect(body, &chrome(false)).height() + VARIANTS_H + CHROME_GAP);
        frame.result = None;
        assert!(!frame.variant_row_shown(), "a row without a result is not drawn");
        assert!(frame.variant_row().is_none());
    }

    /// A pick queued in the panel reaches the outcome only while the row still exists.
    #[test]
    fn a_queued_variant_pick_survives_only_while_the_row_is_shown() {
        let mut bench = InputBench::new(screen(0.0, 0.0, 400.0, 300.0));
        let canvas = CanvasView::default();
        let mut frame = frame_with_a_result();
        frame.set_variant_row(Some(two_variant_row()));
        frame.request_variant(VariantPick::Next);
        let mut outcome = FrameOutcome::default();
        bench.frame(egui::Modifiers::NONE, Vec::new(), &[], |ui, input| {
            outcome = frame.update(ui.ctx(), &canvas, FrameHost { panel_rects: &[], page_count: 1, input });
        });
        assert_eq!(outcome.variant, Some(VariantPick::Next), "the fold survives every early return");

        frame.request_variant(VariantPick::Next);
        frame.set_variant_row(None);
        bench.frame(egui::Modifiers::NONE, Vec::new(), &[], |ui, input| {
            outcome = frame.update(ui.ctx(), &canvas, FrameHost { panel_rects: &[], page_count: 1, input });
        });
        assert_eq!(outcome.variant, None, "no row: nothing to pick from");
    }

    /// The engine name joins the label only when the caller passes one.
    #[test]
    fn variant_label_names_the_engine_only_when_given() {
        // The text checks below read the PROCESS-GLOBAL catalog, which degrades to the bare key
        // with none installed: install the reference one under the shared lock.
        let _locale_guard = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().expect("locale lock");
        let en = ms_i18n::LocaleTag::parse("en").expect("en tag is valid");
        ms_i18n::set_locale(&en).expect("en catalog installs");
        let pos = VariantPos { generation: 2, n: 1, of: 3 };
        assert_eq!(variant_label(pos, None), tf!("cleaning.region_frame.variant_label", generation = 2, n = 1, of = 3));
        let named = variant_label(pos, Some("LaMa"));
        assert_eq!(named, tf!("cleaning.region_frame.variant_engine_label", generation = 2, n = 1, of = 3, engine = "LaMa"));
        assert!(named.contains("LaMa") && named.starts_with(&variant_label(pos, None)));
        let row = VariantRow { order: two_variant_row().order, shown: 0, engine_titles: Some(vec!["A".to_string(), "B".to_string()]) };
        assert!(row_variant_label(&row, 1).ends_with('B'), "a row's label names the engine of that very index");
        assert_eq!(row_variant_label(&VariantRow { engine_titles: None, ..row }, 1), variant_label(VariantPos { generation: 2, n: 1, of: 1 }, None));
    }

    #[test]
    fn variant_row_layout_is_centred() {
        let row = screen(100.0, 300.0, 700.0, 324.0);
        let [prev, combo, next] = variant_row_layout(row);
        assert_eq!(combo.center().x, row.center().x);
        assert_eq!((prev.width(), next.width(), combo.width()), (BUTTONS_H, BUTTONS_H, VARIANT_COMBO_W));
        assert_eq!(combo.left() - prev.right(), BUTTON_GAP);
        assert_eq!(next.left() - combo.right(), BUTTON_GAP);
        assert_eq!((prev.top(), prev.bottom()), (row.top(), row.bottom()));
        assert!(next.right() - prev.left() <= CHROME_MIN_W, "the group fits the narrowest chrome");
    }

    #[test]
    fn outcomes_merge_keeps_the_first_pick() {
        let mut outcome = FrameOutcome { variant: Some(VariantPick::Prev), ..FrameOutcome::default() };
        outcome.merge(FrameOutcome { variant: Some(VariantPick::Next), ..FrameOutcome::default() });
        assert_eq!(outcome.variant, Some(VariantPick::Prev));
        let mut outcome = FrameOutcome::default();
        outcome.merge(FrameOutcome { variant: Some(VariantPick::Next), ..FrameOutcome::default() });
        assert_eq!(outcome.variant, Some(VariantPick::Next));
    }

    /// The row describes results: both ways of dropping them drop it too.
    #[test]
    fn the_row_dies_with_the_result() {
        let mut frame = frame_with_a_result();
        frame.set_variant_row(Some(two_variant_row()));
        frame.set_result(None);
        assert!(frame.variant_row.is_none(), "`set_result(None)` drops the row");

        let mut frame = frame_with_a_result();
        frame.set_variant_row(Some(two_variant_row()));
        frame.reset();
        assert!(frame.variant_row.is_none(), "`reset` drops it too");
    }

    // -----------------------------------------------------------------------------------
    // Page pixel <-> screen conversions
    // -----------------------------------------------------------------------------------

    #[test]
    fn screen_rect_at_zoom_one_is_the_page_rect_offset() {
        let page = screen(100.0, 200.0, 900.0, 1400.0);
        let r = frame_screen_rect(page, 1.0, rect_px(50, 60, 200, 300));
        assert_eq!(r, screen(150.0, 260.0, 350.0, 560.0));
    }

    #[test]
    fn screen_rect_scales_by_a_non_integer_zoom() {
        let page = screen(100.0, 200.0, 900.0, 1400.0);
        let r = frame_screen_rect(page, 0.75, rect_px(40, 80, 200, 400));
        assert!((r.min.x - 130.0).abs() < 1e-3, "{r:?}");
        assert!((r.min.y - 260.0).abs() < 1e-3, "{r:?}");
        assert!((r.width() - 150.0).abs() < 1e-3, "{r:?}");
        assert!((r.height() - 300.0).abs() < 1e-3, "{r:?}");
    }

    #[test]
    fn screen_pos_round_trips_back_to_page_pixels() {
        let page = screen(100.0, 200.0, 900.0, 1400.0);
        for zoom in [1.0_f32, 0.75, 1.6] {
            let start = rect_px(64, 128, 32, 32);
            let r = frame_screen_rect(page, zoom, start);
            let (x, y) = screen_pos_to_page_px(page, zoom, r.min, 800, 1200);
            assert_eq!((x, y), (start.x, start.y), "zoom {zoom}");
        }
    }

    #[test]
    fn a_degenerate_zoom_produces_no_geometry_instead_of_nan() {
        let page = screen(0.0, 0.0, 100.0, 100.0);
        for zoom in [0.0_f32, -1.0, f32::NAN] {
            let r = frame_screen_rect(page, zoom, rect_px(10, 10, 20, 20));
            assert!(r.width() == 0.0 && r.height() == 0.0, "zoom {zoom}: {r:?}");
            assert_eq!(screen_pos_to_page_px(page, zoom, pos2(50.0, 50.0), 100, 100), (0, 0));
        }
    }

    #[test]
    fn screen_pos_is_clamped_to_the_page() {
        let page = screen(0.0, 0.0, 100.0, 100.0);
        assert_eq!(screen_pos_to_page_px(page, 1.0, pos2(-40.0, -40.0), 100, 100), (0, 0));
        assert_eq!(screen_pos_to_page_px(page, 1.0, pos2(400.0, 400.0), 100, 100), (100, 100));
    }

    // -----------------------------------------------------------------------------------
    // Keep-in-view (D3 / D4)
    // -----------------------------------------------------------------------------------

    #[test]
    fn keep_in_view_pulls_a_free_frame_back_and_leaves_a_locked_one_alone() {
        // A tall page, a short viewport, and a frame far below the visible part of it.
        let page = screen(0.0, 0.0, 800.0, 4000.0);
        let usable = screen(0.0, 0.0, 800.0, 600.0);
        // x is chosen so the 400 pt-wide chrome (the frame is only 200 pt) sits comfortably
        // inside the usable rect: this case is about the Y correction, and an x that needed
        // one too would stop it proving "only the y axis needed a correction".
        let start = rect_px(300, 2000, 200, 200);

        let placement = PagePlacement { screen: page, w: 800, h: 4000, zoom: 1.0 };
        let free = keep_in_view_px(FrameLock::Free, start, &placement, usable);
        assert_ne!(free.y, start.y, "a free frame must be pulled into the viewport");
        let pulled = frame_screen_rect(page, 1.0, free);
        let hitbox = hitbox_rect(pulled, &chrome(false));
        assert!(usable.contains_rect(hitbox), "hitbox {hitbox:?} outside {usable:?}");
        assert_eq!((free.x, free.w, free.h), (start.x, start.w, start.h), "only the y axis needed a correction");

        for lock in [FrameLock::MaskPainted, FrameLock::ResultPending, FrameLock::Processing] {
            let locked = keep_in_view_px(lock, start, &placement, usable);
            assert_eq!((locked.x, locked.y), (start.x, start.y), "lock {lock:?} must not move the frame");
        }
    }

    /// The half-pixel oscillation: at zoom 1.25 a 0.625 pt overhang is exactly half a source
    /// pixel, so rounding the correction to the nearest pixel overshoots, the opposite edge
    /// then hangs out by the same 0.625 pt, and `rect_px.x` alternates between two values for
    /// as long as the frame is drawn. Truncating toward zero tolerates the sub-pixel residual
    /// and the very first frame is already a fixed point.
    #[test]
    fn keep_in_view_reaches_a_fixed_point_at_a_half_pixel_overhang() {
        let page = screen(0.0, 0.0, 2000.0, 4000.0);
        // 516 pt wide, exactly the HITBOX width (the 500 pt frame plus the 8 pt the side
        // handles stick out on each side), placed so the hitbox hangs over its left edge by
        // half a source pixel and would hang over the right edge by the same if corrected.
        let usable = screen(0.125, 0.0, 516.125, 3000.0);
        let placement = PagePlacement { screen: page, w: 1600, h: 3200, zoom: 1.25 };
        // y is chosen so only the x axis has anything to correct.
        let start = rect_px(6, 100, 400, 400);

        let n1 = keep_in_view_px(FrameLock::Free, start, &placement, usable);
        let n2 = keep_in_view_px(FrameLock::Free, n1, &placement, usable);
        assert_eq!((n1.x, n1.y), (start.x, start.y), "a half-pixel overhang must not be overshot");
        assert_eq!((n2.x, n2.y), (n1.x, n1.y), "frame N+1 must be a fixed point");
    }

    #[test]
    fn keep_in_view_is_a_no_op_for_a_frame_that_already_fits() {
        let page = screen(0.0, 0.0, 800.0, 4000.0);
        let usable = screen(0.0, 0.0, 800.0, 600.0);
        // Centred at x = 300, so the hitbox — widened to `CHROME_MIN_W` about the frame's
        // centre — fits the viewport as well; a frame whose CHROME overhangs is not one that fits.
        let start = rect_px(200, 100, 200, 200);
        let placement = PagePlacement { screen: page, w: 800, h: 4000, zoom: 1.0 };
        let kept = keep_in_view_px(FrameLock::Free, start, &placement, usable);
        assert_eq!((kept.x, kept.y), (start.x, start.y));
    }

    // -----------------------------------------------------------------------------------
    // Pointer capture over the hitbox
    // -----------------------------------------------------------------------------------

    fn placed_frame(body: Rect) -> RegionFrame {
        let mut frame = RegionFrame::new(free_constraints(), &test_layers(&[Color32::RED, Color32::GREEN]));
        frame.page_idx = Some(0);
        frame.rect_px = Some(rect_px(0, 0, 100, 100));
        frame.hitbox = Some(hitbox_rect(body, &chrome(false)));
        frame
    }

    #[test]
    fn captures_pointer_covers_the_body_the_strip_and_both_rows() {
        // Wider than `CHROME_MIN_W`, so the hitbox is the frame's own width plus the margin
        // the handles stick out into — that is the case this test is written for, and it is
        // why the body must stay wider than the minimum chrome width (500 > 400).
        let body = screen(200.0, 300.0, 700.0, 500.0);
        let frame = placed_frame(body);

        assert!(frame.captures_pointer(body.center()), "the frame body");
        // The top strip sits one gap above the handles, which stick out of the body.
        let strip_y = body.top() - HANDLE_RADIUS - CHROME_GAP - TOP_STRIP_H / 2.0;
        assert!(frame.captures_pointer(pos2(body.center().x, strip_y)), "the top strip");
        // The button row sits one gap below them, the status line one gap below that.
        let buttons_y = body.bottom() + HANDLE_RADIUS + CHROME_GAP + BUTTONS_H / 2.0;
        assert!(frame.captures_pointer(pos2(body.center().x, buttons_y)), "the button row");
        let status_y = body.bottom() + HANDLE_RADIUS + CHROME_GAP + BUTTONS_H + CHROME_GAP + STATUS_H / 2.0;
        assert!(frame.captures_pointer(pos2(body.center().x, status_y)), "the status line");
    }

    #[test]
    fn captures_pointer_is_false_just_outside_the_hitbox() {
        // Again wider than `CHROME_MIN_W`: the horizontal assertions below are about the
        // handle margin, and a frame narrower than the chrome would put the hitbox edge at the
        // widened row instead, so the test would stop proving what it was written to prove.
        let body = screen(200.0, 300.0, 700.0, 500.0);
        let frame = placed_frame(body);
        let above = body.top() - chrome(false).above() - 1.0;
        let below = body.bottom() + chrome(false).below() + 1.0;
        assert!(!frame.captures_pointer(pos2(body.center().x, above)), "above the strip");
        assert!(!frame.captures_pointer(pos2(body.center().x, below)), "below the status line");
        // The side handles stick out by `HANDLE_RADIUS`, so the hitbox does too.
        assert!(frame.captures_pointer(pos2(body.left() - 1.0, body.center().y)), "the left handle");
        assert!(!frame.captures_pointer(pos2(body.left() - HANDLE_RADIUS - 1.0, body.center().y)), "left of the handles");
        assert!(!frame.captures_pointer(pos2(body.right() + HANDLE_RADIUS + 1.0, body.center().y)), "right of the handles");
    }

    // -----------------------------------------------------------------------------------
    // Resize handles
    // -----------------------------------------------------------------------------------

    /// Drives `sense_handles` through a real `egui::Context` and reports which gesture a press
    /// at `grab` followed by a drag started.
    ///
    /// Three frames, because egui hit-tests against the widget rects registered in the
    /// PREVIOUS frame: one to register the handles, one to press, one to move far enough that
    /// a `click_and_drag` widget resolves the press as a drag rather than a click.
    fn drag_started_at(body: Rect, grab: Pos2) -> Option<DragKind> {
        drag_started_by(body, grab, egui::PointerButton::Primary)
    }

    /// [`drag_started_at`] with any pointer button.
    fn drag_started_by(body: Rect, grab: Pos2, button: egui::PointerButton) -> Option<DragKind> {
        let mut frame = placed_frame(body);
        let hitbox = hitbox_rect(body, &chrome(false));
        let mut bench = InputBench::new(hitbox.expand(100.0));
        let none = egui::Modifiers::NONE;
        for events in [
            Vec::new(),
            vec![egui::Event::PointerMoved(grab), press_by(grab, button, none, true)],
            vec![egui::Event::PointerMoved(grab + vec2(40.0, 40.0))],
        ] {
            bench.frame(none, events, &[input::REGION_FRAME], |ui, input| {
                // Same order as the real pass: the occluding hover sensor first, so the
                // handles allocated after it keep the pointer.
                ui.allocate_rect(hitbox, Sense::hover());
                frame.sense_handles(ui, body, input);
            });
        }
        frame.drag.map(|drag| drag.kind)
    }

    /// A corner handle's area is L-shaped and therefore sensed through TWO rectangles. Both
    /// must start a drag of the SAME handle, or grabbing the short arm of the L would resize
    /// the wrong edge — or nothing at all.
    #[test]
    fn either_rect_of_a_corner_handle_drags_that_same_handle() {
        let body = screen(200.0, 300.0, 500.0, 500.0);
        for (handle, point) in HandleKind::ALL.into_iter().zip(handle_points(body)) {
            if !handle.is_corner() {
                continue;
            }
            let (band, stub) = handle_hit_rects(point, handle);
            let stub = stub.expect("a corner handle has two hit rectangles");
            for (name, rect) in [("band", band), ("stub", stub)] {
                assert_eq!(
                    drag_started_at(body, rect.center()),
                    Some(DragKind::Resize(handle)),
                    "{handle:?}: a press on its {name} rect did not start that handle's resize"
                );
            }
        }
    }

    /// A side midpoint is sensed through one rectangle, and pressing it must start that
    /// handle's resize rather than fall through to the frame body.
    #[test]
    fn a_side_handle_drags_from_its_single_rect() {
        let body = screen(200.0, 300.0, 500.0, 500.0);
        for (handle, point) in HandleKind::ALL.into_iter().zip(handle_points(body)) {
            if handle.is_corner() {
                continue;
            }
            let (rect, second) = handle_hit_rects(point, handle);
            assert!(second.is_none(), "{handle:?} is not a corner and needs no second rect");
            assert_eq!(drag_started_at(body, rect.center()), Some(DragKind::Resize(handle)), "{handle:?}");
        }
    }

    #[test]
    fn an_undrawn_frame_captures_nothing() {
        let frame = RegionFrame::new(free_constraints(), &test_layers(&[Color32::RED]));
        assert!(!frame.captures_pointer(pos2(0.0, 0.0)));
        assert!(!frame.is_placed());
    }

    // -----------------------------------------------------------------------------------
    // Chrome layout
    // -----------------------------------------------------------------------------------

    #[test]
    fn split_row_fills_the_row_without_overlapping() {
        let row = screen(0.0, 0.0, 300.0, 24.0);
        for count in [3, 4, 5] {
            let slots = split_row(row, count);
            assert_eq!(slots.len(), count);
            assert!((slots[0].left() - row.left()).abs() < 1e-3, "count {count}: {:?}", slots[0]);
            let last = slots[count - 1];
            assert!((last.right() - row.right()).abs() < 1e-3, "count {count}: {last:?}");
            for pair in slots.windows(2) {
                assert!(pair[0].right() <= pair[1].left(), "count {count}: slots must not overlap: {pair:?}");
                assert!((pair[1].left() - pair[0].right() - BUTTON_GAP).abs() < 1e-3, "count {count}: one gap between slots");
            }
        }
    }

    // -----------------------------------------------------------------------------------
    // «Сравнить»: a momentary hold, never a toggle
    // -----------------------------------------------------------------------------------

    /// A frame holding a 4x4 pending result, so `buttons().compare` is enabled.
    fn frame_with_a_result() -> RegionFrame {
        let mut frame = RegionFrame::new(free_constraints(), &test_layers(&[Color32::RED]));
        frame.page_idx = Some(0);
        frame.rect_px = Some(rect_px(0, 0, 4, 4));
        frame.set_result(Some(ResultLayer::new(egui::ColorImage::filled([4, 4], Color32::WHITE))));
        frame
    }

    /// The whole point of the button: while it is held the result layer is not painted, so the
    /// original pixels under it show through.
    #[test]
    fn holding_compare_hides_the_pending_result() {
        let mut frame = frame_with_a_result();
        assert!(frame.buttons().compare, "a pending result is exactly when comparing is offered");
        assert!(!result_hidden(frame.buttons(), frame.compare_held), "nothing is hidden until the button is held");

        frame.compare_held = true;
        assert!(result_hidden(frame.buttons(), frame.compare_held), "a held «Сравнить» must hide the result");
    }

    /// The hold may not outlive the thing it hides. `compare_held` is settled when the button
    /// row is sensed and read when the contents are painted; if the result is applied or
    /// cancelled in between — from the dock panel, or by the host tool — a stale flag would
    /// leave the frame hiding a layer that no longer exists, with no way to get the picture
    /// back until the next press.
    #[test]
    fn a_held_compare_cannot_survive_the_result_disappearing() {
        let mut frame = frame_with_a_result();
        frame.compare_held = true;
        assert!(result_hidden(frame.buttons(), frame.compare_held));

        // The host applied or cancelled the result.
        frame.set_result(None);
        assert!(!frame.buttons().compare, "with no result there is nothing to compare");
        assert!(!result_hidden(frame.buttons(), frame.compare_held), "a stale hold must hide nothing");

        // And releasing the frame drops the flag outright, like every other gesture in flight.
        let mut frame = frame_with_a_result();
        frame.compare_held = true;
        frame.reset();
        assert!(!frame.compare_held, "`reset` ends the hold with the other gestures");
    }

    /// «Сравнить» follows the held result and nothing else: a user who can see a result can
    /// always look under it, also under a further run, when «Применить» is closed.
    #[test]
    fn compare_is_offered_exactly_while_a_result_is_held() {
        for lock in [FrameLock::Free, FrameLock::MaskPainted, FrameLock::ResultPending, FrameLock::Processing] {
            for mask_empty in [false, true] {
                for has_result in [false, true] {
                    let b = derive_buttons(lock, None, mask_empty, true, false, false, has_result);
                    assert_eq!(b.compare, has_result, "lock {lock:?}, mask_empty {mask_empty}");
                }
            }
        }
    }

    // -----------------------------------------------------------------------------------
    // «Скрыть рамку»: a latching toggle with «Сравнить»'s enablement
    // -----------------------------------------------------------------------------------

    /// The toggle is offered exactly when «Сравнить» is — settling included, since tuning a
    /// settling result with the frame hidden is its main use — and never anywhere else.
    #[test]
    fn hide_frame_is_offered_exactly_when_compare_is() {
        for lock in [FrameLock::Free, FrameLock::MaskPainted, FrameLock::ResultPending, FrameLock::Processing] {
            for violation in [None, Some(SizeViolation::TooSmall)] {
                for mask_empty in [false, true] {
                    for settling in [false, true] {
                        for has_result in [false, true] {
                            let b = derive_buttons(lock, violation, mask_empty, true, false, settling, has_result);
                            assert_eq!(b.hide_frame, b.compare, "lock {lock:?}, violation {violation:?}, mask_empty {mask_empty}, settling {settling}");
                        }
                    }
                }
            }
        }
    }

    /// Neither the latch nor the enablement alone hides anything.
    #[test]
    fn chrome_hidden_needs_both_the_latch_and_the_enablement() {
        let on = derive_buttons(FrameLock::ResultPending, None, false, true, false, false, true);
        let off = derive_buttons(FrameLock::MaskPainted, None, false, true, false, false, false);
        assert!(chrome_hidden(on, true));
        assert!(!chrome_hidden(on, false), "an enabled toggle that is off hides nothing");
        assert!(!chrome_hidden(off, true), "a stale latch without a result hides nothing");
        assert!(!chrome_hidden(off, false));
    }

    /// The latch belongs to the result: dropping the result or releasing the frame clears it,
    /// so the next result always starts with a visible frame. Ending the gestures — which every
    /// off-screen pass does — must NOT clear it, or scrolling would undo the user's toggle.
    #[test]
    fn the_hide_frame_latch_dies_with_the_result_and_survives_scrolling() {
        let mut frame = frame_with_a_result();
        frame.frame_hidden = true;
        frame.cancel_gestures();
        assert!(frame.frame_hidden, "an off-screen pass keeps the toggle");
        assert!(chrome_hidden(frame.buttons(), frame.frame_hidden));

        frame.set_result(None);
        assert!(!frame.frame_hidden, "`set_result(None)` clears the latch");

        let mut frame = frame_with_a_result();
        frame.frame_hidden = true;
        frame.reset();
        assert!(!frame.frame_hidden, "`reset` clears the latch");
    }

    /// Clicks slot 2 of a chrome row through a real `egui::Context` and the cleaning input
    /// router: one frame to register the buttons, one to press, one to release.
    fn click_hide_frame_slot(frame: &mut RegionFrame) -> FrameOutcome {
        let row = screen(100.0, 100.0, 100.0 + CHROME_MIN_W, 100.0 + BUTTONS_H);
        let at = split_row(row, 5)[2].center();
        let mut bench = InputBench::new(row.expand(100.0));
        let none = egui::Modifiers::NONE;
        let mut outcome = FrameOutcome::default();
        for events in [vec![egui::Event::PointerMoved(at)], vec![press(at, none, true)], vec![press(at, none, false)]] {
            bench.frame(none, events, &[input::REGION_FRAME], |ui, _input| {
                frame.sense_buttons(ui, row, &mut outcome);
            });
        }
        outcome
    }

    /// A click on slot 2 flips the latch and requests nothing; a second click flips it back.
    #[test]
    fn a_click_on_hide_frame_toggles_the_latch() {
        let mut frame = frame_with_a_result();
        let outcome = click_hide_frame_slot(&mut frame);
        assert!(frame.frame_hidden, "the first click hides the frame");
        assert!(chrome_hidden(frame.buttons(), frame.frame_hidden));
        assert_eq!(outcome, FrameOutcome::default(), "the toggle is not a request");

        click_hide_frame_slot(&mut frame);
        assert!(!frame.frame_hidden, "the second click shows it again");
    }

    /// Without a pending result the button is disabled, and a click on it does nothing.
    #[test]
    fn a_disabled_hide_frame_ignores_the_click() {
        let mut frame = RegionFrame::new(free_constraints(), &test_layers(&[Color32::RED]));
        frame.place_for_test(0, rect_px(0, 0, 4, 4));
        assert!(!frame.buttons().hide_frame);
        click_hide_frame_slot(&mut frame);
        assert!(!frame.frame_hidden, "a disabled toggle cannot latch");
    }

    /// `CHROME_MIN_W` claims to hold the FIVE chrome captions in Russian and English; this is
    /// what keeps that claim honest. The captions are read out of the shipped catalogs, so
    /// adding a button or lengthening a caption fails here instead of silently eliding in the
    /// running app. Measured with egui's own default proportional font, which is a proxy for
    /// the bundled UI stack — hence the headroom `CHROME_MIN_W` carries.
    #[test]
    fn chrome_caption_slots_hold_the_russian_and_english_captions() {
        let keys = [
            "cleaning.region_frame.button.apply",
            "cleaning.region_frame.button.compare",
            "cleaning.region_frame.button.hide_frame",
            "cleaning.region_frame.button.cancel",
            "cleaning.region_frame.button.clear_mask",
        ];
        let row = Rect::from_min_max(pos2(0.0, 0.0), pos2(CHROME_MIN_W, BUTTONS_H));
        let slot_w = split_row(row, keys.len())[0].width();

        let ctx = egui::Context::default();
        // Headless pass: the font-atlas upload has no renderer to apply it, and egui 0.36 panics
        // when a `TexturesDelta` is dropped unapplied, so the deltas are discarded explicitly.
        ctx.run_ui(egui::RawInput::default(), |ui| {
            let font_id = egui::TextStyle::Button.resolve(ui.style());
            // A `Button` lays its caption out inside the slot minus its horizontal padding on
            // both sides; anything wider is what `truncate()` elides.
            let text_w = slot_w - 2.0 * ui.spacing().button_padding.x;
            for (tag, source) in ms_i18n::embedded_locales() {
                if *tag != "ru" && *tag != "en" {
                    continue;
                }
                let catalog: serde_json::Value = serde_json::from_str(source).expect("a shipped catalog is valid JSON");
                for key in keys {
                    let caption = catalog.get(key).and_then(serde_json::Value::as_str).unwrap_or_else(|| panic!("{tag}: {key} is missing"));
                    let galley = ui.painter().layout_no_wrap(caption.to_owned(), font_id.clone(), Color32::WHITE);
                    assert!(
                        galley.size().x <= text_w,
                        "{tag}: «{caption}» needs {:.1} pt but a chrome slot offers {text_w:.1} pt — raise CHROME_MIN_W",
                        galley.size().x
                    );
                }
            }
        })
        .drop_without_applying_deltas();
    }

    /// The chrome must not inherit the frame's SCREEN width. The canvas zooms down to 0.2, so
    /// a 64 px minimum-side frame is 12.8 pt wide there — a plate that could hold neither the
    /// status sentence nor five captioned buttons, and text that would spill over the page.
    #[test]
    fn a_frame_narrower_than_the_chrome_still_gets_readable_rows() {
        let narrow = Rect::from_min_size(pos2(400.0, 300.0), vec2(12.8, 12.8));
        let hitbox = hitbox_rect(narrow, &chrome(false));
        assert!((hitbox.width() - CHROME_MIN_W).abs() < 1e-3, "{hitbox:?}");
        assert!((hitbox.center().x - narrow.center().x).abs() < 1e-3, "the chrome stays centred on the frame");

        // The button row is laid out on that width, so every one of the FIVE slots stays
        // clickable — and wide enough for a caption, which is the sizing rule of `CHROME_MIN_W`.
        let row = Rect::from_min_max(pos2(hitbox.left(), 0.0), pos2(hitbox.right(), BUTTONS_H));
        for slot in split_row(row, 5) {
            assert!(slot.width() > 20.0, "a chrome button slot must stay usable: {slot:?}");
        }

        // And the widened hitbox is what `captures_pointer` answers from, so the pointer over
        // those buttons belongs to the frame rather than to the canvas.
        let frame = placed_frame(narrow);
        assert!(frame.captures_pointer(pos2(hitbox.left() + 1.0, narrow.center().y)));
    }

    // -----------------------------------------------------------------------------------
    // A stroke is a gesture (the erase-the-last-pixel-while-held regression)
    // -----------------------------------------------------------------------------------

    /// Erasing the last painted pixel while the button is STILL DOWN used to unlock the frame
    /// mid-gesture: the mask counter reached zero, `derive_lock` answered `Free`, and the page
    /// transition, the keep-in-view clamp and the `MaskStack::resize` a page change performs
    /// all ran under the live stroke — destroying the stroke's own undo snapshot.
    #[test]
    fn erasing_the_last_pixel_of_a_held_stroke_does_not_unlock_the_frame() {
        let page = screen(0.0, 0.0, 800.0, 4000.0);
        let usable = screen(0.0, 0.0, 800.0, 600.0);
        let placement = PagePlacement { screen: page, w: 800, h: 4000, zoom: 1.0 };
        let start = rect_px(100, 2000, 200, 200);

        let mut frame = RegionFrame::new(free_constraints(), &test_layers(&[Color32::RED]));
        frame.page_idx = Some(0);
        frame.rect_px = Some(start);
        frame.masks.resize(start.w, start.h);

        // The stroke paints a dot and then erases it, all without releasing the button.
        frame.masks.push_undo();
        frame.last_paint_px = Some((40, 40));
        frame.masks.paint_segment((40, 40), (40, 40), 3, false);
        assert!(!frame.masks.is_empty(), "the dot must have reached the mask");
        frame.masks.paint_segment((40, 40), (40, 40), 8, true);
        assert!(frame.masks.is_empty(), "the stroke erased everything it had painted");

        assert_eq!(frame.lock(), FrameLock::MaskPainted, "a stroke in flight must hold the frame");
        assert!(frame.drag_active(), "a stroke is a gesture: canvas drag-scroll stays blocked");
        let kept = keep_in_view_px(frame.lock(), start, &placement, usable);
        assert_eq!((kept.x, kept.y), (start.x, start.y), "the frame must not be re-anchored under the stroke");

        // Releasing the button ends the gesture and the empty mask frees the frame again.
        frame.last_paint_px = None;
        assert_eq!(frame.lock(), FrameLock::Free);
        assert!(!frame.drag_active());
        let released = keep_in_view_px(frame.lock(), start, &placement, usable);
        assert_ne!(released.y, start.y, "once free, the frame is pulled back into view again");
    }

    // -----------------------------------------------------------------------------------
    // Dock-panel requests (the frame is never the only surface)
    // -----------------------------------------------------------------------------------

    #[test]
    fn a_queued_panel_request_is_dropped_when_the_action_is_no_longer_allowed() {
        let pending = PendingRequests { process: true, apply: true, cancel: true, ..PendingRequests::default() };

        // A pending result: all three are allowed; `resolve_actions` picks among them.
        let mut outcome = FrameOutcome::default();
        fold_pending(pending, derive_buttons(FrameLock::ResultPending, None, false, true, false, false, true), &mut outcome);
        assert_eq!(
            outcome,
            FrameOutcome { process_requested: true, apply_requested: true, cancel_requested: true, clear_mask_requested: false, variant: None }
        );

        // A free frame with an empty mask allows none of the three.
        let mut outcome = FrameOutcome::default();
        fold_pending(pending, derive_buttons(FrameLock::Free, None, true, true, false, false, false), &mut outcome);
        assert_eq!(outcome, FrameOutcome::default());
    }

    // -----------------------------------------------------------------------------------
    // The consumer-switch setters (D16)
    // -----------------------------------------------------------------------------------

    /// A consumer that refuses the frame's current size must leave it RED rather than snap it:
    /// the switch is the first moment at which a placed, valid frame can become invalid, and
    /// silently resizing it would move a rectangle the user placed by hand.
    #[test]
    fn new_constraints_turn_an_unsatisfying_frame_red_instead_of_resizing_it() {
        let mut frame = RegionFrame::new(free_constraints(), &test_layers(&[Color32::RED]));
        frame.page_idx = Some(0);
        frame.rect_px = Some(rect_px(0, 0, 100, 100));
        assert_eq!(frame.visual(), FrameVisual::Free);

        frame.set_constraints(FrameConstraints { multiple: 64, min_side: 64, ..FrameConstraints::UNCONSTRAINED });
        assert_eq!(frame.size_violation(), Some(SizeViolation::NotMultiple));
        assert_eq!(frame.visual(), FrameVisual::Invalid);
        let kept = frame.rect_px().expect("the frame was given a rectangle above");
        assert_eq!((kept.x, kept.y, kept.w, kept.h), (0, 0, 100, 100), "the rectangle must not be snapped");
        assert!(!frame.buttons().process, "an invalid size blocks the run");
    }

    #[test]
    fn a_new_layer_declaration_rebuilds_the_stack_and_an_identical_one_does_not() {
        let mut frame = RegionFrame::new(free_constraints(), &test_layers(&[Color32::RED, Color32::GREEN]));
        frame.masks.resize(8, 8);
        assert_eq!(frame.masks().layer_count(), 2);

        // A different declaration: the stack is re-created over the same geometry.
        frame.set_mask_layers(&test_layers(&[Color32::BLUE]));
        assert_eq!(frame.masks().layer_count(), 1);
        assert_eq!(frame.masks().size(), (8, 8));
        assert_eq!(frame.layer_label(0), t!("cleaning.region_frame.status.free"));
        assert_eq!(frame.layer_label(9), "10", "a layer nobody declared falls back to its number");

        // An identical declaration must not disturb anything, so a per-frame push is free.
        frame.masks.paint_segment((1, 1), (2, 2), 1, false);
        assert!(!frame.masks().is_empty());
        frame.set_mask_layers(&test_layers(&[Color32::BLUE]));
        assert!(!frame.masks().is_empty(), "an unchanged declaration must keep the painted mask");
    }

    /// An engine switch to the same layer count keeps everything the user made — the painted
    /// mask, its undo, the marks with their undo and the marks brush — under any lock, and only
    /// the tints and the layer names change.
    #[test]
    fn an_equal_count_declaration_retints_under_a_lock() {
        let first = [MaskLayerSpec { tint: Color32::RED, label_key: "cleaning.region_frame.status.free" }];
        let second = [MaskLayerSpec { tint: Color32::BLUE, label_key: "cleaning.region_frame.status.processing" }];
        let mut frame = RegionFrame::new(free_constraints(), &first);
        frame.masks.resize(8, 8);
        frame.masks.push_undo();
        frame.masks.paint_segment((1, 1), (2, 2), 1, false);
        frame.masks.push_marks_undo();
        frame.masks.paint_marks_segment((5, 5), (6, 6), 1, Color32::GREEN, false);
        frame.set_paint_target(PaintTarget::Marks);
        assert!(frame.active_brush_mut().set_radius_px(7));
        assert_eq!(frame.lock(), FrameLock::MaskPainted);
        let (mask, marks) = (frame.masks().bytes(0).to_vec(), frame.masks().marks_rgba().to_vec());

        frame.set_mask_layers(&second);
        assert_eq!(frame.layers, second, "the new declaration is published");
        assert_eq!(frame.layer_label(0), t!("cleaning.region_frame.status.processing"), "the layer takes its new name");
        assert_eq!((frame.masks().bytes(0), frame.masks().marks_rgba()), (&mask[..], &marks[..]), "the pixels stay");
        assert_eq!((frame.paint_target(), frame.active_brush().radius_px()), (PaintTarget::Marks, 7), "so does the marks brush");
        assert!(frame.masks_mut().undo(), "the marks step undoes");
        assert!(frame.masks().marks_is_empty());
        assert!(frame.masks_mut().undo(), "and so does the mask step");
        assert!(frame.masks().is_empty());

        // The same under a pending result: nothing there is the stack's to lose either.
        frame.masks.paint_segment((1, 1), (2, 2), 1, false);
        frame.set_result(Some(ResultLayer::new(egui::ColorImage::filled([8, 8], Color32::WHITE))));
        assert_eq!(frame.lock(), FrameLock::ResultPending);
        frame.set_mask_layers(&first);
        assert_eq!(frame.layer_label(0), t!("cleaning.region_frame.status.free"));
        assert!(!frame.masks().is_empty());
    }

    /// D15's rule, enforced by the frame itself: a locked frame protects painted work even if a
    /// caller asks for a switch to ANOTHER layer count anyway.
    #[test]
    fn a_locked_frame_refuses_a_layer_switch() {
        let mut frame = RegionFrame::new(free_constraints(), &test_layers(&[Color32::RED]));
        frame.masks.resize(8, 8);
        frame.masks.paint_segment((1, 1), (2, 2), 1, false);
        assert_eq!(frame.lock(), FrameLock::MaskPainted);

        frame.set_mask_layers(&test_layers(&[Color32::BLUE, Color32::GREEN]));
        assert_eq!(frame.masks().layer_count(), 1, "the stack must survive the refused switch");
        assert!(!frame.masks().is_empty(), "and so must the painted mask");
    }

    /// «Работа без маски»: the run button must come alive with nothing painted, and only
    /// because of this flag — the size check and the lock stay in force.
    #[test]
    fn allowing_an_empty_mask_unblocks_the_run_and_nothing_else() {
        let mut frame = RegionFrame::new(free_constraints(), &test_layers(&[Color32::RED]));
        frame.page_idx = Some(0);
        frame.rect_px = Some(rect_px(0, 0, 64, 64));
        assert!(!frame.buttons().process, "an empty mask blocks the run by default");

        frame.set_allows_empty_mask(true);
        assert!(frame.buttons().process);
        assert!(!frame.buttons().clear_mask, "there is still nothing to erase");

        // An invalid size still wins over the relaxation.
        frame.set_constraints(FrameConstraints { multiple: 64, min_side: 4096, ..FrameConstraints::UNCONSTRAINED });
        assert!(!frame.buttons().process);
    }

    #[test]
    fn a_request_queued_by_a_panel_is_kept_until_a_pass_consumes_it() {
        let mut frame = RegionFrame::new(free_constraints(), &test_layers(&[Color32::RED]));
        assert_eq!(frame.pending, PendingRequests::default());
        frame.request_apply();
        frame.request_cancel();
        frame.request_process();
        assert_eq!(frame.pending, PendingRequests { process: true, apply: true, cancel: true, variant: None });
        // `reset` releases the frame, so nothing queued against the released state survives.
        frame.reset();
        assert_eq!(frame.pending, PendingRequests::default());
    }

    /// The frame's own chrome and the dock panel ask for the same actions; one must not
    /// replace the other, or a panel press made in the same frame as a chrome press is lost.
    #[test]
    fn outcomes_from_the_two_surfaces_are_merged_not_replaced() {
        let mut outcome = FrameOutcome { apply_requested: true, ..FrameOutcome::default() };
        outcome.merge(FrameOutcome { clear_mask_requested: true, ..FrameOutcome::default() });
        assert!(outcome.apply_requested && outcome.clear_mask_requested);
    }

    // -----------------------------------------------------------------------------------
    // The brush: the region editor's gestures, on the canvas
    // -----------------------------------------------------------------------------------

    /// The erase rule is the region editor's: the erase gesture erases whatever mode the panel
    /// offers, and the panel's erase mode turns the paint gesture into an erase as well.
    #[test]
    fn the_erase_rule_matches_the_region_editors() {
        assert!(!stroke_erases(false, false), "a plain paint gesture paints");
        assert!(stroke_erases(true, false), "the erase gesture erases");
        assert!(stroke_erases(false, true), "the panel's erase mode erases");
        assert!(stroke_erases(true, true));
    }

    // -----------------------------------------------------------------------------------
    // The marks brush
    // -----------------------------------------------------------------------------------

    /// The first marks size is half the mask RADIUS, read as a diameter — a stroke about a
    /// quarter as wide as the mask's `2r + 1` — and never smaller than one pixel.
    #[test]
    fn the_marks_size_starts_at_half_the_mask_radius() {
        assert_eq!(initial_marks_size(24), 12);
        assert_eq!(initial_marks_size(200), 100);
        assert_eq!(initial_marks_size(7), 3);
        assert_eq!(initial_marks_size(3), 1);
        assert_eq!(initial_marks_size(1), 1);
        assert_eq!(initial_marks_size(0), 1);
    }

    /// The marks cursor is centred on the dot the stamp paints: a pixel centre for an odd
    /// size, the anchor's top-left corner for an even one.
    #[test]
    fn the_marks_cursor_centre_follows_the_dot() {
        assert_eq!(marks_disc_center_px((8, 5), 1), (8.5, 5.5));
        assert_eq!(marks_disc_center_px((8, 5), 3), (8.5, 5.5));
        assert_eq!(marks_disc_center_px((8, 5), 2), (8.0, 5.0));
        assert_eq!(marks_disc_center_px((8, 5), 4), (8.0, 5.0));
    }

    /// The first switch creates the marks brush from the mask brush; afterwards each brush
    /// keeps its own radius, and the shared accessor always edits the brush in use.
    #[test]
    fn the_two_brushes_keep_separate_radii() {
        let mut frame = RegionFrame::new(free_constraints(), &test_layers(&[Color32::RED]));
        frame.active_brush_mut().set_radius_px(40);
        frame.set_paint_target(PaintTarget::Marks);
        assert_eq!(frame.active_brush_mut().radius_px(), 20, "half the mask brush's radius");

        frame.active_brush_mut().set_radius_px(3);
        frame.set_paint_target(PaintTarget::Mask);
        assert_eq!(frame.active_brush_mut().radius_px(), 40, "the mask brush is untouched");
        frame.active_brush_mut().set_radius_px(80);
        frame.set_paint_target(PaintTarget::Marks);
        assert_eq!(frame.active_brush_mut().radius_px(), 3, "the marks brush is not re-derived on later switches");
    }

    /// Marks alone hold the frame (a resize would clear them) and say so in the status line,
    /// but they never enable «Обработать»: they annotate a run, they do not describe one.
    #[test]
    fn marks_alone_lock_the_frame_without_enabling_the_run() {
        let mut frame = RegionFrame::new(free_constraints(), &test_layers(&[Color32::RED]));
        frame.place_for_test(0, rect_px(0, 0, 32, 32));
        frame.masks.paint_marks_segment((10, 10), (20, 10), 2, Color32::RED, false);
        assert_eq!(frame.lock(), FrameLock::MaskPainted);
        assert_eq!(frame.status_text(), t!("cleaning.region_frame.status.marks_drawn"));
        let buttons = frame.buttons();
        assert!(!buttons.process, "marks are not a mask");
        assert!(buttons.clear_mask, "«Стереть маску» clears the marks too");

        frame.masks.paint_segment((5, 5), (5, 5), 2, false);
        assert_eq!(frame.status_text(), t!("cleaning.region_frame.status.mask_painted"), "a mask is named when there is one");
        assert!(frame.buttons().process);
    }

    #[test]
    fn marks_count_in_the_button_table_for_clearing_only() {
        let b = derive_buttons(FrameLock::MaskPainted, None, true, false, false, false, false);
        assert_eq!(b, FrameButtons { process: false, apply: false, compare: false, hide_frame: false, cancel: false, clear_mask: true });
        let b = derive_buttons(FrameLock::MaskPainted, None, true, false, true, false, false);
        assert!(b.process, "an engine that runs without a mask still may");
    }

    /// Drives `sense_mask_painting` through a real `egui::Context` and the cleaning input router,
    /// one pass per entry, the way the real pass runs it: the hover sensor, then the body, then
    /// the painting.
    fn drive_body(frame: &mut RegionFrame, body: Rect, passes: Vec<(egui::Modifiers, Vec<egui::Event>)>) {
        let hitbox = hitbox_rect(body, &chrome(false));
        let mut bench = InputBench::new(hitbox.expand(200.0));
        for (modifiers, events) in passes {
            bench.frame(modifiers, events, &[input::REGION_FRAME], |ui, input| {
                // Allocated first to occlude, exactly as the real pass does.
                ui.allocate_rect(hitbox, Sense::hover());
                let response = ui.interact(body, Id::new((FRAME_AREA_ID, "body")), Sense::drag());
                frame.sense_mask_painting(ui, &response, body, input);
            });
        }
    }

    fn press(pos: Pos2, modifiers: egui::Modifiers, pressed: bool) -> egui::Event {
        press_by(pos, egui::PointerButton::Primary, modifiers, pressed)
    }

    fn press_by(pos: Pos2, button: egui::PointerButton, modifiers: egui::Modifiers, pressed: bool) -> egui::Event {
        egui::Event::PointerButton { pos, button, pressed, modifiers }
    }

    /// A Ctrl+drag in marks mode, over a 100x100 frame drawn 1:1 at (200, 300).
    fn ctrl_drag(frame: &mut RegionFrame, from: Pos2, to: Pos2) {
        let body = screen(200.0, 300.0, 300.0, 400.0);
        let ctrl = egui::Modifiers { ctrl: true, command: true, ..egui::Modifiers::NONE };
        drive_body(
            frame,
            body,
            vec![
                (ctrl, vec![egui::Event::PointerMoved(from)]),
                (ctrl, vec![press(from, ctrl, true)]),
                (ctrl, vec![egui::Event::PointerMoved(to)]),
                (ctrl, vec![egui::Event::PointerMoved(to)]),
                (ctrl, vec![press(to, ctrl, false)]),
            ],
        );
    }

    /// Ctrl+drag in marks mode draws an UNFILLED rectangle whose walls are exactly the marks
    /// size thick (the size is a diameter), committed on release as one undo step.
    #[test]
    fn ctrl_drag_in_marks_mode_commits_a_hollow_rectangle() {
        let mut frame = RegionFrame::new(free_constraints(), &test_layers(&[Color32::RED]));
        frame.place_for_test(0, rect_px(0, 0, 100, 100));
        frame.set_paint_target(PaintTarget::Marks);
        frame.active_brush_mut().set_radius_px(2);
        frame.set_marks_color(Color32::BLUE);
        ctrl_drag(&mut frame, pos2(210.0, 310.0), pos2(260.0, 370.0));

        assert!(frame.marks_rect.is_none(), "the release ends the gesture");
        assert!(frame.masks().is_empty(), "the rectangle never reaches a mask layer");
        let px = |x: usize, y: usize| {
            let at = (y * 100 + x) * 4;
            frame.masks().marks_rgba()[at..at + 4].to_vec()
        };
        assert_eq!(px(10, 10), vec![0, 0, 255, 255], "the start corner");
        assert_eq!(px(60, 70), vec![0, 0, 255, 255], "the end corner");
        assert_eq!(px(11, 40), vec![0, 0, 255, 255], "inside a 2 px wall");
        assert_eq!(px(12, 40), vec![0, 0, 0, 0], "just past the wall");
        assert_eq!(px(35, 11), vec![0, 0, 255, 255], "inside the 2 px top wall");
        assert_eq!(px(35, 12), vec![0, 0, 0, 0], "just below the top wall");
        assert_eq!(px(35, 40), vec![0, 0, 0, 0], "the interior stays empty");
        assert_eq!(px(61, 40), vec![0, 0, 0, 0], "outside the rectangle");

        assert!(frame.masks_mut().undo(), "the rectangle is one undo step");
        assert!(frame.masks().is_blank());
    }

    /// In mask mode Ctrl still belongs to the canvas zoom: nothing is painted, nothing starts.
    #[test]
    fn ctrl_drag_in_mask_mode_paints_nothing() {
        let mut frame = RegionFrame::new(free_constraints(), &test_layers(&[Color32::RED]));
        frame.place_for_test(0, rect_px(0, 0, 100, 100));
        ctrl_drag(&mut frame, pos2(210.0, 310.0), pos2(260.0, 370.0));
        assert!(frame.masks().is_blank());
        assert!(!frame.drag_active());
    }

    /// A plain drag in marks mode is a colour stroke into the marks layer only.
    #[test]
    fn a_plain_drag_in_marks_mode_paints_the_marks() {
        let mut frame = RegionFrame::new(free_constraints(), &test_layers(&[Color32::RED]));
        frame.place_for_test(0, rect_px(0, 0, 100, 100));
        frame.set_paint_target(PaintTarget::Marks);
        let body = screen(200.0, 300.0, 300.0, 400.0);
        let none = egui::Modifiers::NONE;
        let (from, to) = (pos2(220.0, 320.0), pos2(250.0, 320.0));
        drive_body(
            &mut frame,
            body,
            vec![
                (none, vec![egui::Event::PointerMoved(from)]),
                (none, vec![press(from, none, true)]),
                (none, vec![egui::Event::PointerMoved(to)]),
                (none, vec![press(to, none, false)]),
            ],
        );
        assert!(!frame.masks().marks_is_empty());
        assert!(frame.masks().is_empty());
        let at = (20 * 100 + 35) * 4;
        assert_eq!(&frame.masks().marks_rgba()[at..at + 4], &[230, 30, 30, 255], "the default red, along the stroke");
    }

    /// The right button erases through `cleaning.frame.erase`; a drag held with the view zoom
    /// modifier `Z` leaves nothing behind (Z+drag is the zoom everywhere).
    #[test]
    fn a_right_drag_erases_and_a_z_drag_paints_nothing() {
        let mut frame = RegionFrame::new(free_constraints(), &test_layers(&[Color32::RED]));
        frame.place_for_test(0, rect_px(0, 0, 100, 100));
        frame.masks.paint_segment((25, 20), (55, 20), 2, false);
        let body = screen(200.0, 300.0, 300.0, 400.0);
        let none = egui::Modifiers::NONE;
        let (from, to) = (pos2(220.0, 320.0), pos2(260.0, 320.0));
        drive_body(
            &mut frame,
            body,
            vec![
                (none, vec![egui::Event::PointerMoved(from)]),
                (none, vec![press_by(from, egui::PointerButton::Secondary, none, true)]),
                (none, vec![egui::Event::PointerMoved(to)]),
                (none, vec![press_by(to, egui::PointerButton::Secondary, none, false)]),
            ],
        );
        assert!(frame.masks().is_blank(), "the right drag erased the painted line");

        let mut frame = RegionFrame::new(free_constraints(), &test_layers(&[Color32::RED]));
        frame.place_for_test(0, rect_px(0, 0, 100, 100));
        let z_down = egui::Event::Key { key: egui::Key::Z, physical_key: Some(egui::Key::Z), pressed: true, repeat: false, modifiers: none };
        drive_body(
            &mut frame,
            body,
            vec![
                (none, vec![egui::Event::PointerMoved(from), z_down]),
                (none, vec![press(from, none, true)]),
                (none, vec![egui::Event::PointerMoved(to)]),
                (none, vec![press(to, none, false)]),
            ],
        );
        assert!(frame.masks().is_blank(), "Z+drag paints nothing");
        assert!(!frame.drag_active());
    }

    /// A handle resizes the frame with the left button only (any-button drags used to resize and
    /// move it).
    #[test]
    fn only_the_left_button_resizes_the_frame() {
        let body = screen(200.0, 300.0, 500.0, 500.0);
        let Some((handle, point)) = HandleKind::ALL.into_iter().zip(handle_points(body)).find(|(handle, _)| handle.is_corner()) else {
            panic!("a frame has corner handles");
        };
        let corner = handle_hit_rects(point, handle).0.center();
        assert_eq!(drag_started_at(body, corner), Some(DragKind::Resize(handle)), "the left button resizes");
        assert_eq!(drag_started_by(body, corner, egui::PointerButton::Secondary), None, "the right button does not");
        assert_eq!(drag_started_by(body, corner, egui::PointerButton::Middle), None, "nor does the middle one");
    }

    /// While the host's eyedropper waits for its click, that click must not paint.
    #[test]
    fn suppressed_painting_leaves_the_layers_alone() {
        let mut frame = RegionFrame::new(free_constraints(), &test_layers(&[Color32::RED]));
        frame.place_for_test(0, rect_px(0, 0, 100, 100));
        frame.set_painting_suppressed(true);
        let body = screen(200.0, 300.0, 300.0, 400.0);
        let none = egui::Modifiers::NONE;
        let at = pos2(220.0, 320.0);
        drive_body(&mut frame, body, vec![(none, vec![egui::Event::PointerMoved(at)]), (none, vec![press(at, none, true)]), (none, vec![press(at, none, false)])]);
        assert!(frame.masks().is_blank());
    }

    #[test]
    fn frame_lock_is_derived_from_the_frames_own_contents() {
        let mut frame = RegionFrame::new(free_constraints(), &test_layers(&[Color32::RED]));
        assert_eq!(frame.lock(), FrameLock::Free);
        frame.set_processing(true);
        assert_eq!(frame.lock(), FrameLock::Processing);
        frame.set_processing(false);
        assert_eq!(frame.lock(), FrameLock::Free);
    }
}

