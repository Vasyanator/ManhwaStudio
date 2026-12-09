/*
File: crates/ms-canvas/src/types.rs

Purpose:
Пассивные типы canvas-модуля: публичные enum/DTO и внутренние runtime-снимки состояния.

Main responsibilities:
- хранить простые структуры данных без тяжёлой логики;
- задавать базовые enum-ы для bubble/canvas режимов;
- держать внутренние runtime payload-структуры для overlay/bubble/settings.

Key structures:
- CanvasUiStatus
- CanvasHintHelp / CanvasHintRow / CanvasBottomHint
- SourceTextureUploadBudget
- BubbleAction / BubbleClass / BubbleType / BubbleMode / BubbleTextField / BubbleCopyPasteTarget
- BubbleMenuContext / BubbleMenuCommand / BubbleMenuOutcome / BubbleMergeDirection / BubbleMergeRefusal
- FocusedBubbleTextInput / HangulInsertTarget
- RectCoords
- RuntimeBubble
- PendingZoomAnchor / PendingScrollOffset / PendingPageFocus (deferred viewport requests)
- OverlayPreparedTile / OverlayPreparedPage
- CanvasState

Notes:
- Типы, которые используются только внутри canvas runtime, помечены как `pub(crate)`.
- Поведение ограничено небольшими helper-методами без побочных эффектов.
- `CanvasState::with_layout` is the one `ms_project::CanvasLayout` -> `CanvasState` mapping;
  `CanvasState::default` is it applied to `ms_project::BASE_BUILTIN` (the layout table), and
  `settings::canvas_state_from_project` builds on it.
- `canvas_defaults_agree_across_the_three_mirrors` (bottom of this file) is the only one of the
  three canvas-default mirrors reachable from a crate this high (the other two are in `ms-project`
  and `ms-models`, both below); all three take their 13 layout fields from the `ms-project` layout
  table (`BASE_BUILTIN.factory()`).
- `BubbleTextField` has only `Original` / `Translation`: an image bubble's per-area fields have no
  identity here, which is why the Hangul keyboard cannot target them (`bubble_runtime.rs` header).
*/

use ms_widgets::bubble_status::{BubbleStatusRule, default_bubble_status_rules};
use ms_project::{BASE_BUILTIN, BubbleOrderMode, CanvasLayout, ProjectData, Side};
use eframe::egui;
use egui::{Pos2, Rect, Vec2};
use serde_json::{Map, Value};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

const SOURCE_REUPLOAD_TILE_BUDGET_PER_FRAME: usize = 2;
const SOURCE_REUPLOAD_BYTES_BUDGET_PER_FRAME: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct CanvasUiStatus {
    pub loaded_pages: usize,
    pub total_pages: usize,
    pub load_errors_count: usize,
}

/// Optional "?" help attached to a bottom-hint row, shown between the label and the keys.
///
/// Closed by design: every variant carries at least one payload, so "help is present but has
/// nothing to show" is unrepresentable. The text is expected to be already localized.
#[derive(Debug, Clone)]
pub enum CanvasHintHelp {
    /// Tooltip shows only this text line.
    // `dead_code`: mirrors `widgets::HelpHint::text`, which is shipped and documented, but no hint
    // row is text-only yet. Remove the allow at the first text-only `with_help` call; remove the
    // variant instead if the text-only tooltip is dropped from `HelpHint`.
    #[allow(dead_code)]
    Text(String),
    /// Tooltip shows only this animation.
    Animation(ms_gifs::Hint),
    /// Tooltip shows `text` above `animation`.
    // `dead_code`: mirrors `widgets::HelpHint::animated(..).with_text(..)`, shipped and documented,
    // but no hint row combines both yet. Same removal conditions as `Text`.
    #[allow(dead_code)]
    TextAndAnimation {
        text: String,
        animation: ms_gifs::Hint,
    },
}

/// One row of the canvas bottom hint: a localized action label and its key combination.
/// `keys` may be empty for a plain full-width informational line. `help == None` means the row
/// carries no "?" icon; build rows through [`CanvasHintRow::new`] / [`CanvasHintRow::with_help`].
#[derive(Debug, Clone)]
pub struct CanvasHintRow {
    pub label: String,
    pub keys: String,
    pub help: Option<CanvasHintHelp>,
}

impl CanvasHintRow {
    /// Creates a row with no help icon: `label` is the localized action description and `keys`
    /// its localized combination (empty `keys` renders as a full-width informational line).
    #[must_use]
    pub fn new(label: impl Into<String>, keys: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            keys: keys.into(),
            help: None,
        }
    }

    /// Attaches the "?" help icon drawn between the label and the keys, replacing any help set
    /// earlier on this builder.
    ///
    /// Only rows drawn by the bottom-hint panel may carry help: the icon's own tooltip cannot
    /// open inside a tooltip (see `scene.rs::draw_hint_rows_grid`).
    #[must_use]
    pub fn with_help(mut self, help: CanvasHintHelp) -> Self {
        self.help = Some(help);
        self
    }
}

/// Per-tab content of the collapsible bottom hint overlay.
/// `CanvasView.bottom_hint == None` hides the hint entirely for that tab.
#[derive(Debug, Clone, Default)]
pub struct CanvasBottomHint {
    pub rows: Vec<CanvasHintRow>,
}

#[derive(Debug, Clone, Copy)]
pub struct SourceTextureUploadBudget {
    tile_budget: usize,
    bytes_budget: usize,
}

impl SourceTextureUploadBudget {
    #[must_use]
    pub fn new(tile_budget: usize, bytes_budget: usize) -> Self {
        Self {
            tile_budget,
            bytes_budget,
        }
    }

    #[must_use]
    pub fn source_page_reupload_default() -> Self {
        Self::new(
            SOURCE_REUPLOAD_TILE_BUDGET_PER_FRAME,
            SOURCE_REUPLOAD_BYTES_BUDGET_PER_FRAME,
        )
    }

    pub(crate) fn try_consume(&mut self, bytes: usize) -> bool {
        if self.tile_budget == 0 || self.bytes_budget < bytes {
            return false;
        }
        self.tile_budget -= 1;
        self.bytes_budget -= bytes;
        true
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CanvasFrameParams {
    pub(crate) canvas_rect: Rect,
    pub(crate) suppress_wheel_scroll: bool,
    pub(crate) zoom_drag_active: bool,
    pub(crate) overlays_enabled: bool,
    pub(crate) space_pan_drag_enabled: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CanvasScenePageFrame {
    pub(crate) page_idx: usize,
    pub(crate) row_rect: Rect,
    pub(crate) image_rect: Rect,
    pub(crate) page_in_view: bool,
}

/// Deferred view anchor consumed by the next scene pass (`CanvasSceneState::pending_zoom_anchor`):
/// the scroll offset is chosen so that `world_focus` (world points) lands at `viewport_local`
/// (screen points from the viewport's top-left) at the zoom of that pass. A zoom anchor keeps one
/// point fixed; a finger pan / pinch moves it (`CanvasView::capture_pending_view_anchor`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct PendingZoomAnchor {
    pub(crate) viewport_local: Vec2,
    pub(crate) world_focus: Vec2,
}

/// Deferred scroll-offset request consumed by the next scene pass (`CanvasSceneState::
/// pending_scroll_offset`). At most one is pending; newer navigation intents replace it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum PendingScrollOffset {
    /// A SCROLL-OFFSET-space offset computed against this canvas' own strip (an applied page
    /// focus); requested as-is.
    Absolute(Vec2),
    /// A strip-independent position from a `CanvasViewportSnapshot`: the horizontal offset from
    /// the centered offset (screen points) plus the raw vertical offset. Resolved into an absolute
    /// offset by the scene pass only AFTER it has computed this frame's strip widths, because the
    /// receiving canvas' aside presence (and with it its strip width) is rebuilt in `draw`.
    FromCenter { scroll_x_from_center: f32, scroll_y: f32 },
}

/// Deferred `CanvasView::focus_page` request. Recorded when the target page's world rect (or its
/// page-info-derived center) is not resolvable yet and applied by the draw pass once it is.
/// `center_px == None` means "the center of the page in source pixels", resolved from
/// `PageImageInfo` at apply time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PendingPageFocus {
    pub(crate) page_idx: usize,
    pub(crate) center_px: Option<Vec2>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct OverlayUploadBudget {
    pub(crate) tile_budget: usize,
    pub(crate) bytes_budget: usize,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum BubbleAction {
    Translate,
    Delete,
}

/// Domain class of a bubble, persisted as the `bubble_class` wire token.
///
/// `Text` is an ordinary replica, `Image` is a group of image text areas, and `Hint` is a
/// one-line author note anchored to a page point that is injected into the composed
/// translation prompt. Neither `Image` nor `Hint` is a display type: both are pinned to
/// [`BubbleType::Aside`] by the canvas.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum BubbleClass {
    Text,
    Image,
    Hint,
}

impl BubbleClass {
    /// Returns the persisted wire token. This is the one exhaustive `match` over the class.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::Hint => "hint",
        }
    }

    /// Parses a persisted `bubble_class` token, case-insensitively.
    ///
    /// Total and infallible: an unknown token falls back to [`BubbleClass::Text`]. There is no
    /// bubble-format version field, so this is also the forward-compatibility contract — a
    /// project containing `"hint"` bubbles opened in an older build renders them as ordinary
    /// text bubbles. The class-specific `extra` payload is round-tripped untouched by
    /// `Bubble`'s flattened `extra` map, so re-opening in a build that knows the token
    /// restores the class fully.
    // `clippy::should_implement_trait` only fires now that these types are exported from a
    // library crate rather than a private module of the binary. `FromStr` is the wrong trait
    // here: every one of these parsers is TOTAL and infallible (an unknown token falls back to
    // a documented default, which is the forward-compatibility contract of the stored value),
    // so implementing it would force an uninhabited error type and a `?` at every call site.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(raw: &str) -> Self {
        if raw.eq_ignore_ascii_case("image") {
            Self::Image
        } else if raw.eq_ignore_ascii_case("hint") {
            Self::Hint
        } else {
            Self::Text
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum BubbleType {
    Default,
    Aside,
    OnTop,
}

impl BubbleType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Aside => "aside",
            Self::OnTop => "on_top",
        }
    }

    // Total, infallible parser; `FromStr` is the wrong trait for it — see `BubbleClass::from_str`.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(raw: &str) -> Self {
        if raw.eq_ignore_ascii_case("default") {
            Self::Default
        } else if raw.eq_ignore_ascii_case("on_top") {
            Self::OnTop
        } else {
            Self::Aside
        }
    }

    pub fn resolved(self, fallback: BubbleType) -> BubbleType {
        match self {
            Self::Default => match fallback {
                Self::Default => Self::Aside,
                other => other,
            },
            other => other,
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum BubbleMode {
    Aside,
    OnTop,
    Hybrid,
}

impl BubbleMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Aside => "aside",
            Self::OnTop => "on_top",
            Self::Hybrid => "hybrid",
        }
    }

    // Total, infallible parser; `FromStr` is the wrong trait for it — see `BubbleClass::from_str`.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(raw: &str) -> Self {
        if raw.eq_ignore_ascii_case("hybrid") {
            Self::Hybrid
        } else if raw.eq_ignore_ascii_case("on_top") {
            Self::OnTop
        } else {
            Self::Aside
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum AsideBubbleCompactMode {
    None,
    Moderate,
    Strong,
}

impl AsideBubbleCompactMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Moderate => "moderate",
            Self::Strong => "strong",
        }
    }

    // Total, infallible parser; `FromStr` is the wrong trait for it — see `BubbleClass::from_str`.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(raw: &str) -> Self {
        if raw.eq_ignore_ascii_case("moderate") {
            Self::Moderate
        } else if raw.eq_ignore_ascii_case("strong") {
            Self::Strong
        } else {
            Self::None
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum AsideBubbleSideMode {
    Auto,
    Left,
    Right,
}

impl AsideBubbleSideMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Left => "left",
            Self::Right => "right",
        }
    }

    // Total, infallible parser; `FromStr` is the wrong trait for it — see `BubbleClass::from_str`.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(raw: &str) -> Self {
        if raw.eq_ignore_ascii_case("left") {
            Self::Left
        } else if raw.eq_ignore_ascii_case("right") {
            Self::Right
        } else {
            Self::Auto
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum OnTopFocusMode {
    Around,
    Aside,
}

impl OnTopFocusMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Around => "around",
            Self::Aside => "aside",
        }
    }

    // Total, infallible parser; `FromStr` is the wrong trait for it — see `BubbleClass::from_str`.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(raw: &str) -> Self {
        if raw.eq_ignore_ascii_case("aside") {
            Self::Aside
        } else {
            Self::Around
        }
    }
}

/// How per-bubble translation status is shown on the canvas vertical scrollbar.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum TranslationStatusDisplay {
    /// Nothing is drawn on the scrollbar.
    None,
    /// Each bubble paints a stripe from itself down to the next bubble (the last
    /// bubble gets only a short tail).
    UntilNext,
    /// Each bubble paints a thin fixed-height mark at its own position only.
    Marks,
}

impl TranslationStatusDisplay {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::UntilNext => "until_next",
            Self::Marks => "marks",
        }
    }

    // Total, infallible parser; `FromStr` is the wrong trait for it — see `BubbleClass::from_str`.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(raw: &str) -> Self {
        if raw.eq_ignore_ascii_case("none") {
            Self::None
        } else if raw.eq_ignore_ascii_case("marks") {
            Self::Marks
        } else {
            Self::UntilNext
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RectCoords {
    pub p1: Pos2,
    pub p2: Pos2,
}

impl RectCoords {
    pub fn normalized(self) -> Self {
        Self {
            p1: egui::pos2(self.p1.x.min(self.p2.x), self.p1.y.min(self.p2.y)),
            p2: egui::pos2(self.p1.x.max(self.p2.x), self.p1.y.max(self.p2.y)),
        }
    }

    pub(crate) fn center_uv(self) -> Pos2 {
        egui::pos2((self.p1.x + self.p2.x) * 0.5, (self.p1.y + self.p2.y) * 0.5)
    }
}

/// One independently-placed text region of a multi-area `ImageBubble`.
///
/// Geometry is normalized to the page image (0..1). `area_rect` is constrained to live inside the
/// bubble's red `rect_coords`; `anchor` is constrained to live inside `area_rect`. `original` /
/// `description` / `translation` hold this area's text. Area 0's text mirrors the legacy
/// `Bubble.text` / `Bubble.original_text` / `extra.description` fields; areas >= 1 are stored only
/// inside `extra["text_areas"]`.
#[derive(Debug, Clone)]
pub struct ImageTextArea {
    pub area_rect: RectCoords,
    pub anchor: Pos2,
    pub original: String,
    pub description: String,
    pub translation: String,
}

impl ImageTextArea {
    /// Read-only display text for this area: translation, then original, then description.
    pub(crate) fn readonly_text(&self) -> &str {
        let translation = self.translation.trim();
        if !translation.is_empty() {
            return translation;
        }
        let original = self.original.trim();
        if !original.is_empty() {
            return original;
        }
        self.description.trim()
    }
}

/// Returns the distinct outline/link color for image-bubble text area `index`.
///
/// Colors follow the rainbow in reverse starting at blue (blue → green → yellow → orange → red →
/// violet) so area 0 is the canvas-selection blue and later areas cycle through visually distinct
/// hues; each area's rect, anchor point, and link line share one recognizable color.
#[must_use]
pub(crate) fn image_area_palette(index: usize) -> egui::Color32 {
    const PALETTE: [egui::Color32; 6] = [
        ms_theme::canvas::SELECTION,
        egui::Color32::from_rgb(46, 204, 113),
        egui::Color32::from_rgb(241, 196, 15),
        egui::Color32::from_rgb(230, 126, 34),
        egui::Color32::from_rgb(231, 76, 60),
        egui::Color32::from_rgb(155, 89, 182),
    ];
    PALETTE[index % PALETTE.len()]
}

/// Picks the aside side for a multi-area image bubble from the signed-distance weight of its
/// anchors: `Side::Left` when the sum of `(anchor_u - 0.5)` over all areas is negative.
///
/// A single far-left anchor outweighs several anchors slightly right of center, matching the
/// requested behavior. Falls back to `Side::Right` when there are no areas.
#[must_use]
pub(crate) fn image_bubble_side_from_areas(areas: &[ImageTextArea]) -> Side {
    let weight: f32 = areas.iter().map(|area| area.anchor.x - 0.5).sum();
    if weight < 0.0 {
        Side::Left
    } else {
        Side::Right
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RuntimeBubble {
    pub(crate) id: i64,
    pub(crate) img_idx: usize,
    pub(crate) img_u: f32,
    pub(crate) img_v: f32,
    pub(crate) side: Side,
    pub(crate) bubble_class: BubbleClass,
    pub(crate) bubble_type: BubbleType,
    pub(crate) text: String,
    pub(crate) original_text: String,
    pub(crate) rect_coords: RectCoords,
    pub(crate) anchor_y: f32,
    pub(crate) max_width_px: f32,
    pub(crate) height_px: f32,
    pub(crate) line_x: f32,
    pub(crate) mounted: bool,
    /// Text areas for a multi-area `ImageBubble`. Empty for text bubbles and for image bubbles
    /// that have never been expanded; otherwise area 0 mirrors the legacy text fields and later
    /// areas carry their own text. Always normalized so each `area_rect` sits inside `rect_coords`
    /// and each `anchor` sits inside its `area_rect`.
    pub(crate) text_areas: Vec<ImageTextArea>,
    /// Transient per-area card "row block" rectangles in scene coordinates, recorded during the
    /// last editable layout. Used to route card-body drags and to target each area's link line at
    /// its block center. Index matches `text_areas`; empty until laid out.
    pub(crate) image_block_rects: Vec<Rect>,
    /// Runtime mirror of `extra["hint_show_outside_translation"]`, meaningful only for
    /// [`BubbleClass::Hint`]. When false the hint is hidden in the read-only tabs (cleaning,
    /// typing); see the visibility gate in `bubble_runtime::page_bubbles_bucketed`. Kept in sync
    /// by `upsert_runtime_from_bubble` and `patch_bubble_extra_fields`, and written back by
    /// `flush_bubble_upserts_to_model`.
    pub(crate) hint_show_outside: bool,
}

impl RuntimeBubble {
    pub(crate) fn display_text(&self) -> &str {
        let txt = self.text.trim();
        if txt.is_empty() {
            self.original_text.trim()
        } else {
            txt
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum AsideDragTarget {
    /// Text bubble: move the bubble anchor (and red rect when it would leave the anchor behind).
    BubbleBody,
    /// Text bubble: move the red rect, keeping the anchor inside it.
    RectArea,
    /// Image bubble: move the red `rect_coords` and shift every text area + anchor with it.
    ImageRedRect,
    /// Image bubble: move text area `idx`'s rect (and its anchor) inside the red rect.
    ImageAreaRect(usize),
    /// Image bubble: move text area `idx`'s anchor point inside its own `area_rect`.
    ImageAreaAnchor(usize),
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct AsideDragState {
    pub(crate) bid: i64,
    pub(crate) target: AsideDragTarget,
    pub(crate) last_pointer_pos: Pos2,
    pub(crate) moved: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct OnTopDragState {
    pub(crate) bid: i64,
    pub(crate) last_pointer_pos: Pos2,
    pub(crate) moved: bool,
}

/// Which of a text bubble's two editable string fields an operation targets.
///
/// `Hash` is required because the per-frame text-edit id registry
/// (`BubbleRuntimeState::bubble_text_edit_ids`) is keyed by `(bubble id, field)`.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub enum BubbleTextField {
    Original,
    Translation,
}

/// Identity and text content a bubble context menu needs to render and act.
///
/// Borrowed, per-frame input built at each call site right before the menu closure runs;
/// it is never stored. `original_text`/`translated_text` are the live edit-buffer contents
/// (not the persisted bubble fields) so "Copy original"/"Copy translation" reflect in-progress
/// edits. The word-under-pointer used by the spellcheck exclusion items is NOT carried here:
/// the menu reads it from `bubble_context_menu_misspelled_word`, which each call site sets on
/// the right-click before opening the menu.
#[derive(Debug, Clone, Copy)]
pub struct BubbleMenuContext<'a> {
    /// Project used for spellcheck-disable lookups on this bubble's fields.
    pub project: &'a ProjectData,
    /// Target bubble id.
    pub bubble_id: i64,
    /// Current display type of the bubble; gates the "make default/aside/on-top" items.
    pub bubble_type: BubbleType,
    /// Live original-text buffer; copied verbatim by "Copy original".
    pub original_text: &'a str,
    /// Live translation-text buffer; copied verbatim by "Copy translation".
    pub translated_text: &'a str,
    /// The text field whose context menu this is; `None` for the bubble-body menu.
    ///
    /// Gates the per-field items (currently the Hangul keyboard entry), which are meaningless
    /// without a target field and a caret inside it.
    pub field: Option<BubbleTextField>,
}

/// Which reading-order neighbour of a bubble a merge absorbs. The neighbour's text lands before
/// the bubble's own for [`Self::Previous`], after it for [`Self::Next`].
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum BubbleMergeDirection {
    /// The nearest text bubble before this one.
    Previous,
    /// The nearest text bubble after this one.
    Next,
}

/// Which of the tab's own still-debounced bubble text drafts `CanvasHooks::flush_bubble_text_drafts`
/// must hand to the canvas now.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum BubbleDraftScope<'a> {
    /// Only these bubbles' drafts (a merge: `[kept, absorbed]`).
    Bubbles(&'a [i64]),
    /// Every draft the tab holds (an undo / redo, which must not skip an edit not yet in history).
    All,
}

/// Why a merge the menu queued did nothing. Nothing changed and the request is not retried: the
/// user can choose it again. The menu computed the request earlier, so any of these can
/// legitimately happen at drain time (`CanvasHooks::on_bubble_merge_refused`).
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum BubbleMergeRefusal {
    /// A positional drag is running: its model write waits for the release.
    GestureRunning,
    /// A clipboard paste is about to land in one of the two bubbles.
    PastePending,
    /// One of the two bubbles is queued for deletion.
    DeletePending,
    /// No `BubblesModel` is bound, so there is nothing to write to.
    NoModel,
    /// A bubble is gone, is the same one twice, or stopped being a text bubble.
    NotMergeable,
    /// The model lock is poisoned.
    ModelLock,
    /// The model refused the write.
    ModelWrite,
}

/// A single deferred mutation requested by a bubble context menu.
///
/// The menu itself performs only borrow-free side effects inline (clipboard copies, spellcheck
/// toggles, exclusion-word queuing). Everything that mutates bubble/runtime state is returned as
/// one of these variants and applied by the caller after the menu closure releases its borrows.
/// At most one command can be produced per menu invocation (every item calls `ui.close()`).
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum BubbleMenuCommand {
    /// Copy the whole bubble into the internal buffer.
    CopyWhole,
    /// Duplicate this bubble below itself.
    Duplicate,
    /// Paste the copied whole-bubble payload into this bubble.
    PasteWhole,
    /// Paste clipboard text into the given bubble field.
    PasteText(BubbleTextField),
    /// Switch this bubble to the given display type.
    SwitchType(BubbleType),
    /// Open the floating Hangul jamo keyboard for the given bubble field.
    OpenHangulKeyboard(BubbleTextField),
    /// Absorb the text bubble `neighbour` into this bubble. Queued, not applied here: the merge
    /// runs after the scene pass, in `apply_pending_actions` (`bubble_merge.rs`).
    MergeWith {
        /// The bubble that disappears. May be stale by drain time, which re-validates it.
        neighbour: i64,
        /// Which side of this bubble `neighbour` is on.
        direction: BubbleMergeDirection,
    },
}

/// Result of rendering a bubble context menu.
///
/// `interacted` is load-bearing: it mirrors the previous `interacted_with_bubble` out-flag and is
/// set by every menu item (including the borrow-free ones that produce no `command`), so callers
/// still re-select the bubble on any interaction. `command`, when present, is applied after the
/// menu closure returns.
#[derive(Debug, Clone, Copy, Default)]
pub struct BubbleMenuOutcome {
    /// Deferred mutation to apply after the menu closure releases its borrows, if any.
    pub command: Option<BubbleMenuCommand>,
    /// Whether the user interacted with any menu item this frame.
    pub interacted: bool,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum BubbleCopyPasteTarget {
    Original,
    Translation,
    WholeBubble,
}

impl BubbleCopyPasteTarget {
    pub(crate) fn as_text_field(self) -> Option<BubbleTextField> {
        match self {
            Self::Original => Some(BubbleTextField::Original),
            Self::Translation => Some(BubbleTextField::Translation),
            Self::WholeBubble => None,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CopiedBubbleData {
    pub(crate) bubble_class: BubbleClass,
    pub(crate) bubble_type: BubbleType,
    pub(crate) text: String,
    pub(crate) original_text: String,
    pub(crate) extra: Map<String, Value>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PendingBubblePaste {
    pub(crate) bid: i64,
    pub(crate) field: BubbleTextField,
}

/// Snapshot of the bubble text field that holds keyboard focus this frame.
///
/// Rebuilt every frame by `note_focused_bubble_text_input` from the live widget `Response`;
/// `None` when no bubble field is focused. Not `Copy`: `char_range` owns a `Range<usize>`.
#[derive(Debug, Clone)]
pub(crate) struct FocusedBubbleTextInput {
    pub(crate) bid: i64,
    pub(crate) field: BubbleTextField,
    pub(crate) has_selection: bool,
    /// Id of the focused `egui::TextEdit`, CAPTURED from its `Response` at draw time.
    ///
    /// Never reconstructed from an `id_salt`: the aside wrappers use an absolute
    /// `Id::new(salt)`, the on-top translation field a ui-scoped `make_persistent_id`, and the
    /// image-area description field egui's own parent-scoped `TextEdit::id_salt`. The last two
    /// are not reproducible without the owning `Ui`, and a captured id cannot silently drift
    /// when a salt is renamed.
    pub(crate) text_edit_id: egui::Id,
    /// Caret / selection of that field in CHARS (sorted, `start <= end`), or `None` when egui
    /// has no stored cursor for it yet.
    pub(crate) char_range: Option<Range<usize>>,
}

/// The bubble text field a floating Hangul keyboard insert currently targets.
///
/// The open panel (`BubbleRuntimeState::hangul_keyboard`) is unbound from any field: it inserts
/// into whichever field last held keyboard focus, tracked here as a STICKY target. Unlike
/// `FocusedBubbleTextInput`, this is not rebuilt or cleared every frame — clicking a panel button
/// steals focus off the `TextEdit`, so a per-frame target would vanish the moment the user acts.
/// It persists until a different field is focused, the bubble is removed, or the project changes.
///
/// It carries no caret: the insert path reads the live caret from the focus tracker (or egui's
/// stored cursor for `text_edit_id`) each time, so there is no stored range to go stale.
#[derive(Debug, Clone, Copy)]
pub(crate) struct HangulInsertTarget {
    pub(crate) bid: i64,
    pub(crate) field: BubbleTextField,
    /// Captured id of the field's `TextEdit`, used to read the live caret and restore caret +
    /// focus after an insert.
    pub(crate) text_edit_id: egui::Id,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CanvasContextMenuTarget {
    pub(crate) page_idx: usize,
    pub(crate) page_uv: Pos2,
}

#[derive(Clone, Copy)]
pub(crate) struct BubbleLink {
    pub(crate) img_u: f32,
    pub(crate) img_v: f32,
    pub(crate) target_x: f32,
    pub(crate) target_y: f32,
    /// Link line color. Lets a single image bubble draw one differently-colored line per text area.
    pub(crate) color: egui::Color32,
}

/// All four per-`(side, type)` aside/on-top bubble columns for one page.
///
/// `CanvasView::page_bubbles_bucketed` fills this in a single runtime-bubble scan per page (per
/// pass), replacing four separate per-column scans of every runtime bubble. Each field is a
/// top-to-bottom ordered `Vec<AsideItem>` for one `(side, type)` consumer. Only Aside/OnTop appear
/// because displayed bubble types resolve to one of those two (never Default).
#[derive(Clone, Debug, Default)]
pub(crate) struct PageBubbleBuckets {
    pub(crate) aside_left: Vec<AsideItem>,
    pub(crate) aside_right: Vec<AsideItem>,
    pub(crate) on_top_left: Vec<AsideItem>,
    pub(crate) on_top_right: Vec<AsideItem>,
}

impl PageBubbleBuckets {
    /// Returns the bucket matching one `(side, bubble_type)` consumer.
    ///
    /// `bubble_type` is the displayed type; `Default` never occurs as a displayed type, so it maps
    /// to the (empty) aside bucket for that side rather than panicking.
    #[must_use]
    pub(crate) fn bucket(&self, side: Side, bubble_type: BubbleType) -> &[AsideItem] {
        match (bubble_type, side) {
            (BubbleType::Aside | BubbleType::Default, Side::Left) => &self.aside_left,
            (BubbleType::Aside | BubbleType::Default, Side::Right) => &self.aside_right,
            (BubbleType::OnTop, Side::Left) => &self.on_top_left,
            (BubbleType::OnTop, Side::Right) => &self.on_top_right,
        }
    }
}

/// One renderable entry in an aside column.
///
/// `area_idx` is `None` for text bubbles and for editable image bubbles (which render all their
/// areas inside one card). For a read-only image bubble it is `Some(i)`, so the bubble splits into
/// one ordinary aside card per text area, each placed by its own anchor.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AsideItem {
    pub(crate) bid: i64,
    pub(crate) area_idx: Option<usize>,
}

#[derive(Clone)]
pub(crate) struct OverlayTextureTile {
    pub(crate) texture: egui::TextureHandle,
    pub(crate) origin_px: [usize; 2],
    pub(crate) size_px: [usize; 2],
}

/// One page's clean-overlay GPU textures. `tiles[i]` is tile `i` of the row-major
/// `TileGrid::new(size, runtime tile side)` (`OverlayRuntimeState::overlay_tile_side`); the
/// vector grows in that order while a prepare uploads, so it may be a prefix of the grid.
#[derive(Clone)]
pub(crate) struct OverlayTexturePage {
    pub(crate) size: [usize; 2],
    pub(crate) texture_options: egui::TextureOptions,
    pub(crate) tiles: Vec<OverlayTextureTile>,
}

/// A full-page tiling job for the overlay prepare worker.
#[derive(Clone)]
pub(crate) struct OverlayPrepareRequest {
    pub(crate) page_idx: usize,
    pub(crate) job_id: u64,
    pub(crate) image: Arc<egui::ColorImage>,
    /// Tile side in pixels (>= 1) the worker cuts `image` with: the runtime's side at request
    /// time, taken on the GUI thread from the backend's `max_texture_side`.
    pub(crate) tile_side: usize,
}

#[derive(Clone)]
pub(crate) struct OverlayPreparedTile {
    pub(crate) tile_idx: usize,
    pub(crate) origin_px: [usize; 2],
    pub(crate) size_px: [usize; 2],
    pub(crate) rgba: Vec<u8>,
}

#[derive(Clone)]
pub(crate) struct OverlayPrepareResult {
    pub(crate) page_idx: usize,
    pub(crate) job_id: u64,
    pub(crate) size: [usize; 2],
    pub(crate) tiles: Vec<OverlayPreparedTile>,
}

#[derive(Clone)]
pub(crate) struct OverlayPreparedPage {
    pub(crate) size: [usize; 2],
    pub(crate) tiles: Vec<OverlayPreparedTile>,
    pub(crate) next_upload_tile: usize,
}

/// One canvas settings write queued to a `CanvasView`'s settings saver (`workers.rs`).
///
/// `snapshot` is what the canvas published. With `bubbles_model` bound, the saver writes the
/// model's NEWEST shared snapshot instead, read under each target document's lock, so the savers
/// of several canvases of one session never leave an older snapshot on disk; `snapshot` is then
/// only the fallback for a poisoned model lock.
pub(crate) struct CanvasSettingsSaveRequest {
    pub(crate) project_settings_file: PathBuf,
    pub(crate) user_settings_file: PathBuf,
    pub(crate) snapshot: ms_models::bubbles_model::SharedCanvasSettings,
    pub(crate) bubbles_model: Option<Arc<std::sync::Mutex<ms_models::bubbles_model::BubblesModel>>>,
}

#[derive(Debug, Clone, Copy)]
pub struct OverlayRectPx {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

pub struct CanvasState {
    pub zoom: f32,
    pub bubble_mode: BubbleMode,
    pub hybrid_editable_bubble_type: BubbleType,
    pub hybrid_readonly_bubble_type: BubbleType,
    pub show_bubbles: bool,
    pub show_bubble_status: bool,
    pub bubble_status_rules: Vec<BubbleStatusRule>,
    pub bubble_opacity: f32,
    pub page_spacing: f32,
    pub separate_pages: bool,
    pub edge_margin: f32,
    pub side_margin: f32,
    pub bubble_min_width: f32,
    pub bubble_max_width: f32,
    pub aside_compact_mode: AsideBubbleCompactMode,
    pub aside_side_mode: AsideBubbleSideMode,
    /// When true, a side may split its aside bubbles into two side-by-side columns
    /// (near/far) where horizontal viewport room allows; see `bubble_aside_ui`.
    pub aside_second_column: bool,
    pub on_top_focus_mode: OnTopFocusMode,
    pub scale_bubbles: bool,
    pub aside_scale_pct: i32,
    pub auto_insert_last_character: bool,
    pub spellcheck_original: bool,
    pub spellcheck_translation: bool,
    pub tabs_autosync_enabled: bool,
    pub cache_pages: bool,
    pub translation_status_display: TranslationStatusDisplay,
    /// Initial value of `extra["hint_show_outside_translation"]` for a NEWLY created hint bubble.
    /// A cross-project user preference; existing hints keep their own per-bubble value.
    pub hint_show_outside_default: bool,
    /// The chapter's bubble reading order. A per-title canvas parameter outside the layout set: no
    /// layout preset owns it and Settings has no control for it, the Translation tab's Composition
    /// panel switches it. Stored as `composition.method` (`ms_project::bubble_order`).
    pub bubble_order_mode: BubbleOrderMode,
}

impl Default for CanvasState {
    /// [`CanvasState::with_layout`] of `ms_project::BASE_BUILTIN`, the one layout table.
    fn default() -> Self {
        Self::with_layout(&BASE_BUILTIN.factory())
    }
}

impl CanvasState {
    /// The default view state with the 13 layout fields taken from `layout` — the one
    /// `CanvasLayout` -> `CanvasState` mapping (also the base of `canvas_state_from_project`).
    ///
    /// Modes parse through each enum's total `from_str`; the display types resolve `default`
    /// with the `on_top` (editable) / `aside` (readonly) fallbacks; px become world units
    /// through `pixel_setting_to_f32`. Nothing is clamped. Every other field is a fixed default.
    pub(crate) fn with_layout(layout: &CanvasLayout) -> Self {
        let CanvasLayout {
            separate_pages,
            page_spacing_px,
            vertical_edge_margin_px,
            aside_compact_mode,
            aside_min_width_px,
            aside_max_width_px,
            aside_scale_pct,
            aside_side_mode,
            scale_bubbles,
            aside_second_column,
            editable_bubble_type,
            readonly_bubble_type,
            on_top_focus_mode,
        } = layout;
        Self {
            zoom: 1.0,
            bubble_mode: BubbleMode::Hybrid,
            hybrid_editable_bubble_type: BubbleType::from_str(editable_bubble_type).resolved(BubbleType::OnTop),
            hybrid_readonly_bubble_type: BubbleType::from_str(readonly_bubble_type).resolved(BubbleType::Aside),
            show_bubbles: true,
            show_bubble_status: false,
            bubble_status_rules: default_bubble_status_rules(),
            bubble_opacity: 1.0,
            page_spacing: pixel_setting_to_f32(*page_spacing_px),
            separate_pages: *separate_pages,
            edge_margin: pixel_setting_to_f32(*vertical_edge_margin_px),
            side_margin: 20.0,
            bubble_min_width: pixel_setting_to_f32(*aside_min_width_px),
            bubble_max_width: pixel_setting_to_f32(*aside_max_width_px),
            aside_compact_mode: AsideBubbleCompactMode::from_str(aside_compact_mode),
            aside_side_mode: AsideBubbleSideMode::from_str(aside_side_mode),
            aside_second_column: *aside_second_column,
            on_top_focus_mode: OnTopFocusMode::from_str(on_top_focus_mode),
            scale_bubbles: *scale_bubbles,
            aside_scale_pct: *aside_scale_pct,
            auto_insert_last_character: true,
            spellcheck_original: false,
            spellcheck_translation: true,
            tabs_autosync_enabled: true,
            cache_pages: true,
            // Same value as `CanvasSettings::default` and `SharedCanvasSettings::default`;
            // `canvas_defaults_agree_across_the_three_mirrors` at the bottom of this file keeps the
            // three in step.
            translation_status_display: TranslationStatusDisplay::Marks,
            hint_show_outside_default: false,
            bubble_order_mode: BubbleOrderMode::Height,
        }
    }
}

/// A project's pixel-valued canvas setting as the canvas' `f32` world units.
///
/// Rounds to the nearest representable `f32` (exact for |v| <= 2^24, far beyond any meaningful
/// pixel length); the open path has always converted these fields this way, so the conversion is
/// kept bit-identical rather than rejecting or clamping large values.
pub(crate) fn pixel_setting_to_f32(value: i32) -> f32 {
    value as f32
}

#[cfg(test)]
mod tests {
    use super::CanvasState;

    /// The same canvas defaults are declared in THREE places and must agree.
    ///
    /// `project::CanvasSettings::default` (`crates/ms-project`), `SharedCanvasSettings::default`
    /// (`crates/ms-models/src/bubbles_model.rs`) and `CanvasState::default` (this file) each
    /// spell out the same user-facing values in a different representation. Their 13 layout
    /// fields all come from `ms_project::BASE_BUILTIN` (the layout table) and are compared in
    /// full here; of the other fields, the shared settings and the canvas state are compared in
    /// full too, and the project settings on the fields this test names (extend it when you
    /// touch another one). The JSON copies in `config::user_config_defaults` /
    /// `project_config_defaults` are checked on the named non-layout field; they carry no layout
    /// key (the layout is per title).
    ///
    /// It lives next to the third mirror because that is the only one of the three that is
    /// still reachable from here: `ms-models` sits BELOW the canvas and cannot name
    /// `CanvasState`.
    #[test]
    fn canvas_defaults_agree_across_the_three_mirrors() {
        let project = ms_project::CanvasSettings::default();
        let shared = ms_models::bubbles_model::SharedCanvasSettings::default();
        let state = CanvasState::default();
        let state_shared = crate::settings::shared_settings_from_state(&state);

        let base = ms_project::BASE_BUILTIN.factory();
        assert_eq!(ms_project::CanvasLayout::of(&project), base);
        assert_eq!(shared.layout(), base);
        assert_eq!(state_shared.layout(), base);
        assert_eq!(state_shared, shared);

        assert_eq!(project.translation_status_display, "marks");
        assert_eq!(shared.translation_status_display, project.translation_status_display);
        assert_eq!(state.translation_status_display.as_str(), project.translation_status_display);

        assert!(project.aside_second_column);
        assert_eq!(shared.aside_second_column, project.aside_second_column);
        assert_eq!(state.aside_second_column, project.aside_second_column);

        assert_eq!(project.bubble_order_mode, ms_project::BubbleOrderMode::Height);
        assert_eq!(shared.bubble_order_mode, project.bubble_order_mode);
        assert_eq!(state.bubble_order_mode, project.bubble_order_mode);

        for defaults in [
            ms_config::user_config_defaults(),
            ms_config::project_config_defaults(),
        ] {
            // The two documents spell the section differently — `user_config_defaults`
            // uses TitleCase sections, `project_config_defaults` a lowercase `canvas`
            // object — so accept either rather than hard-coding one.
            let canvas = defaults
                .get("Canvas")
                .or_else(|| defaults.get("canvas"))
                .unwrap_or_else(|| panic!("defaults must carry a canvas section"));
            assert_eq!(
                canvas.get("translation_status_display").and_then(|v| v.as_str()),
                Some(project.translation_status_display.as_str())
            );
            // Layout keys are not defaulted in the trees at all (per-title layout; guarded in
            // full by `ms-project` `defaults_trees_carry_no_layout_key`).
            assert!(canvas.get("aside_second_column").is_none());
        }
    }
}
