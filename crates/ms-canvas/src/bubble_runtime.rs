/*
File: crates/ms-canvas/src/bubble_runtime.rs

Purpose:
Bubble runtime subsystem for `CanvasView`: mutable bubble state, shared-model sync,
undo/redo snapshots, clipboard flows, and pending write/delete queues.

Main responsibilities:
- own `BubbleRuntimeState`;
- apply bubble mutations outside of UI layout code;
- sync runtime bubbles with `BubblesModel` / project snapshot;
- keep undo/redo and internal whole-bubble clipboard consistent;
- log and preserve failed writes instead of silently dropping them.

Key structures:
- BubbleRuntimeState

Key functions:
- apply_machine_translation_result()
- flush_bubble_upserts_to_model(): the per-frame flush of pending upserts into `BubblesModel`
- flush_all_bubble_edits_now(): the persistence-point flush (debounced text and focused bubbles too)
- has_pending_bubble_edits(): whether an edit has not reached the model yet (close-time dirty check)
- sync_runtime_from_model_or_project(): the pull, gated by the model revision; the model-less
  fallback (`sync_runtime_from_project_bubbles`) alone skips an unchanged `bubbles_stamp`
- patch_bubble_extra_fields(): an immediate `extra` patch over the MODEL's record
- runtime_bubble_record(): the one runtime bubble -> model record serialization (flush + patch)
- sync_shared_models_while_hidden(): the same pull for a canvas that is not drawn (inactive tab)
- apply_pending_actions()
- note_model_write(): the one way a direct model write of runtime state updates `runtime_fingerprints`
- is_runtime_bubble_hidden(): the SINGLE hidden-hint visibility gate; every runtime-bubble scan
  that feeds drawing, hit-testing, or layout must consult it
- page_bubbles_bucketed(): the sole bubble-column scanner; applies the gate
- create_hint_bubble_at_pointer_shortcut() / promote_bubble_to_hint(): hint bubble creation
- note_focused_bubble_text_input(): per-frame widget-id registry + focused caret capture
- open_hangul_keyboard_session() / apply_hangul_keyboard_insert(): floating jamo keyboard; the
  panel is unbound from its field and inserts into the sticky `hangul_target` with a LIVE splice

Notes:
- This module intentionally excludes aside/on-top widget layout and scene drawing.
- Heavy filesystem persistence still happens through `BubblesModel` saver threads; GUI thread
  only mutates runtime state and shared model snapshots.

Undo / redo (`bubble_history: ActionHistory<BubbleSnapshotOp>`, op in `bubble_action.rs`):
- Observer-style: the call site mutates the model directly, then history is recorded.
  `capture_bubble_history_before_mutation` stages the pre-mutation snapshot + revision in
  `pending_history_before`; the next capture (or an undo / redo) finalizes it via
  `finalize_pending_history` with the then-current state as `after`. A staged snapshot whose
  revision still equals the model's produced no mutation and records nothing, so one gesture is one
  op. The engine enforces `BUBBLE_HISTORY_LIMIT` and truncates the redo branch on a fresh record.
- A user undo / redo (`run_bubble_history_step`) first asks the tab for ALL its own debounced
  drafts (`CanvasHooks::flush_bubble_text_drafts`, `BubbleDraftScope::All`), then commits the
  canvas' not-yet-written edits (queued or debounced upserts, focused bubbles) through
  `commit_pending_bubble_edits_before_history` (`UpsertFlushScope::HistoryCommit`: a running drag
  holds back only its own bubble), so such an edit is its own entry: undo reverts exactly it, and
  before a redo it truncates the redo branch like any new edit. The snapshot apply then drops what
  was not committed (the dragged bubble, a paste awaiting the clipboard) and RESETS those bubbles
  from the snapshot, so the runtime never keeps an edit no queue will write. No disk write is
  forced; the saver coalesces.
- `flush_bubble_upserts_to_model` debounces POSITIONAL writes while a continuous gesture is active
  (`aside_drag_state` / `on_top_drag_state` / `active_rect_handle` / `active_area_handle`): the
  runtime bubble follows the pointer, the model is written on release (one undo entry, one commit).
  Gesture-end handlers re-insert the dragged id into `pending_upsert`. A widget that stops being
  drawn mid-drag never gets `drag_stopped()`, so `lib.rs::commit_lingering_drag_gestures_on_pointer_up`
  (after the scene pass, primary pointer up) is the data-loss guard: it routes aside / on-top drags
  through `finish_*_drag` and mirrors the rect / area handle `drag_stopped` paths. A normally
  finishing gesture already cleared its state, so each gesture commits exactly once.

Fingerprints and caches:
- `bubble_fingerprint_with_hasher` covers the domain class and every class-specific `extra` key the
  canvas renders or edits (`bubble_class`, `text_areas`, `description`,
  `hint_show_outside_translation`); a change invisible to it does not propagate to other tabs.
- `remove_runtime_bubble` is the single full-removal path: it evicts the per-bubble image caches of
  `CanvasView` (`image_bubble_meta_cache`, `image_bubble_preview_cache`) so a reused id never serves
  a stale fingerprint / preview, and clears `hangul_target` when it points at the removed bubble.
- `page_bubbles_bucketed(page)` buckets a page's runtime bubbles into the four `(side, type)`
  columns in one pass; consumers read their column from that one result per page per pass.
- `hook_bubbles_revision()` folds `BubblesModel::revision()` with the runtime-only set
  (`runtime_bubbles` count + `next_bubble_id`), so a not-yet-flushed bubble bumps it; equality gate
  between frames only, not an ordering.

Hint bubbles (`BubbleClass::Hint`):
- Owns one `extra` key, `hint_show_outside_translation` (bool, absent == false), mirrored onto
  `RuntimeBubble::hint_show_outside` by `upsert_runtime_from_bubble` AND by
  `patch_bubble_extra_fields` (patching advances the model revision, so the model -> runtime sync
  would not re-apply it and the next positional flush would write the stale runtime value back).
- Creation: `create_hint_bubble_at_pointer_shortcut` -> `create_bubble_at` -> `promote_bubble_to_hint`,
  seeding the flag from `CanvasState::hint_show_outside_default`.
- `flush_bubble_upserts_to_model` REMOVES the key whenever the class is not `Hint` (class-owned: a
  hint -> text -> hint round trip re-seeds from the current default). Conversion itself is
  `lib.rs::set_bubble_class_for_bid`.

Hangul keyboard (panel drawn by `lib.rs::draw_hangul_keyboard_panel`):
- Two independent pieces of state: `hangul_keyboard: Option<HangulKeyboardState>` = "the panel is
  open" (widget latch / mode / placement only), and `hangul_target: Option<HangulInsertTarget>`
  (bubble id, field, captured `TextEdit` id) = a STICKY pointer to the last focused insert-eligible
  field. It is not rebuilt per frame (clicking a panel button steals focus); it changes when another
  eligible field is focused, its bubble is removed, or the project changes.
- `open_hangul_keyboard_session` opens the panel, seeds the target from the right-clicked field
  (id from the per-frame `bubble_text_edit_ids`, falling back to `focused_text_input`; `None` plus
  a warning when the field was not drawn this frame), and pre-latches the widget from the syllable
  before the caret (`hangul_seed_at_caret`, char only).
- `apply_hangul_keyboard_insert` reads the CURRENT caret each time (from `focused_text_input` when
  it matches the target, else egui's stored cursor for `target.text_edit_id`, else end of text;
  clamped) and turns it into the splice range via `hangul_insert_splice_range`: a non-empty
  selection is replaced in both modes; a collapsed caret `p` with `replace_previous && p > 0`
  targets `(p-1)..p`; else a plain insert at `p` (one `char`: syllables and compat jamo are single
  scalars). The splice goes through `helpers::splice_char_range`; caret + focus are restored through
  `target.text_edit_id`. The write uses `schedule_text_upsert` + `commit_text_upsert_now` (like
  `apply_paste_text`) and ADDITIONALLY stages `capture_bubble_history_before_mutation`, so one
  insert is one history entry. Ctrl+Z right after an insert goes to egui's `TextEdit` undoer (the
  input router matches no chord while a text edit has focus); the bubble entry applies once the
  field loses focus.
- `note_focused_bubble_text_input` records per drawn field the widget `Id` into
  `bubble_text_edit_ids` (always: a right-click does not focus a `TextEdit`) and, for the focused
  field only, the caret into `focused_text_input` and the sticky `hangul_target`. The registry and
  `focused_text_input` are cleared at the top of each `draw`; `hangul_target` is not. The id is
  CAPTURED from `response.id`, never rebuilt from a salt (`on_top_text` uses a ui-scoped
  `make_persistent_id` that cannot be reproduced outside its `Ui`).
- Eviction points: `remove_runtime_bubble` (panel stays open, shows the warning) and
  `close_hangul_session_on_project_change` (top of `sync_runtime_from_model_or_project`; clears panel
  AND target). The second is required because bubble ids are per project: a resync into another
  project updates colliding ids in place and never reaches `remove_runtime_bubble`. Its signal is
  `project.paths.bubbles_file`, which changes exactly on a project switch.
- KNOWN INCOMPLETE: the keyboard cannot type into an image bubble's per-area fields
  (`bubble_aside_ui.rs` salts `aside_img_original` / `aside_img_description` /
  `aside_img_translation`): they have no `context_menu` and never call
  `note_focused_bubble_text_input`, so they never become a target. Because the target is sticky,
  focusing such a field leaves the previous ordinary field as target, and an Insert splices into IT
  if it is still drawn. A fix needs (1) an area / description dimension on `BubbleTextField`
  (`types.rs`) and so on `bubble_text_edit_ids`, `FocusedBubbleTextInput`, `HangulInsertTarget`,
  `BubbleMenuCommand::OpenHangulKeyboard`, with every match revisited; (2) the menu + focus
  notification calls on the three fields; (3) a second write path, since area text lives in the
  per-frame `area_drafts` committed by `apply_image_area_edits`. Never widen the sticky target's
  validity instead: that misdirection is why it is validated against the per-frame registry.
*/

use super::helpers::{
    bubble_fingerprint, bubbles_stamp, clamp_char_range, default_text_area_box,
    hangul_seed_at_caret, hint_show_outside_from_extra, image_area_rect_from_bubble,
    normalize_image_text_areas, parse_image_text_areas, sanitize_clipboard_text,
    serialize_image_text_areas, side_to_string, splice_char_range, upsert_rect_coords_into_extra,
};
use super::bubble_action::BubbleSnapshotOp;
use super::bubble_merge::BubbleMergeRequest;
use super::types::{
    AsideDragState, AsideItem, BubbleAction, BubbleCopyPasteTarget, BubbleDraftScope, BubbleTextField,
    CanvasContextMenuTarget, CopiedBubbleData, FocusedBubbleTextInput, HangulInsertTarget,
    ImageTextArea, OnTopDragState, PageBubbleBuckets, PendingBubblePaste, RectCoords, RuntimeBubble,
};
use ms_widgets::HangulKeyboardState;
use super::{
    BUBBLE_HISTORY_LIMIT, BubbleClass, BubbleType, CanvasHooks, CanvasView,
    DUPLICATE_BUBBLE_OFFSET_PX, TEXT_UPSERT_DEBOUNCE_SECS, read_system_clipboard_text,
    rect_coords_from_bubble,
};
use ms_models::bubbles_model::{BubblesModel, SharedCanvasSettings};
use ms_project::{Bubble, ProjectData, Side};
use ms_log::runtime_log;
use eframe::egui;
use egui::{Pos2, Rect};
use ms_actions::ActionHistory;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

/// The subset of egui input events the canvas reacts to in `capture_clipboard_events`.
///
/// Extracted from `ctx.input` by reference so the per-frame events vector is not cloned;
/// only the small paste payload is copied out. Project-owned, so matches stay exhaustive.
#[derive(Debug)]
enum ClipboardEvent {
    Copy,
    Cut,
    Paste(String),
}

/// One sortable aside/on-top entry: `(item, vertical anchor, horizontal anchor, bubble id)`.
///
/// The trailing three fields are the sort key (vertical, then horizontal anchor, then id for
/// stability) used to order a column top-to-bottom before the keys are dropped.
type PageBubbleEntry = (AsideItem, f32, f32, i64);

/// Single-pass accumulator for the four `(side, type)` aside/on-top columns of one page.
///
/// Entries are routed into per-column vectors during one scan of the runtime bubbles, then each
/// column is sorted and the sort keys are dropped by [`Self::finish`].
#[derive(Default)]
struct PageBubbleBucketAccumulator {
    aside_left: Vec<PageBubbleEntry>,
    aside_right: Vec<PageBubbleEntry>,
    on_top_left: Vec<PageBubbleEntry>,
    on_top_right: Vec<PageBubbleEntry>,
}

impl PageBubbleBucketAccumulator {
    /// Routes one entry into the column for its `(displayed_type, side)`.
    ///
    /// Displayed bubble types resolve to Aside or OnTop only; a `Default` would be dropped here,
    /// matching the old per-call filter that compared against a concrete Aside/OnTop request.
    fn push(&mut self, displayed_type: BubbleType, side: Side, entry: PageBubbleEntry) {
        match (displayed_type, side) {
            (BubbleType::Aside, Side::Left) => self.aside_left.push(entry),
            (BubbleType::Aside, Side::Right) => self.aside_right.push(entry),
            (BubbleType::OnTop, Side::Left) => self.on_top_left.push(entry),
            (BubbleType::OnTop, Side::Right) => self.on_top_right.push(entry),
            (BubbleType::Default, Side::Left | Side::Right) => {}
        }
    }

    /// Sorts each column top-to-bottom and returns the ordered, key-stripped buckets.
    fn finish(self) -> PageBubbleBuckets {
        PageBubbleBuckets {
            aside_left: sort_page_bubble_column(self.aside_left),
            aside_right: sort_page_bubble_column(self.aside_right),
            on_top_left: sort_page_bubble_column(self.on_top_left),
            on_top_right: sort_page_bubble_column(self.on_top_right),
        }
    }
}

/// Sorts one column by `(vertical anchor, horizontal anchor, bubble id)` and drops the sort keys.
fn sort_page_bubble_column(mut entries: Vec<PageBubbleEntry>) -> Vec<AsideItem> {
    entries.sort_by(|a, b| {
        a.1.total_cmp(&b.1)
            .then_with(|| a.2.total_cmp(&b.2))
            .then_with(|| a.3.cmp(&b.3))
    });
    entries.into_iter().map(|(item, ..)| item).collect()
}

/// Reads the stored caret/selection of a `TextEdit` as a sorted CHAR range.
///
/// Returns `None` when egui has no cursor stored for `text_edit_id` yet (the field has never been
/// clicked into). egui 0.35 hands back a `Range<CharIndex>`, so the newtype is unwrapped with `.0`.
fn text_edit_char_range(ctx: &egui::Context, text_edit_id: egui::Id) -> Option<std::ops::Range<usize>> {
    let range = egui::TextEdit::load_state(ctx, text_edit_id)?
        .cursor
        .char_range()?
        .as_sorted_char_range();
    Some(range.start.0..range.end.0)
}

/// Computes the CHAR range a Hangul keyboard insert splices over, given the live caret/selection.
///
/// `sel` is the field's current caret as a sorted char range (already clamped to the text). A
/// non-empty selection is replaced in BOTH modes — typing over a selection replaces it, the
/// standard editor behaviour. For a collapsed caret at position `p`, `replace_previous` with
/// `p > 0` targets exactly the one char before the caret (`(p - 1)..p`); otherwise the range is
/// the empty `p..p` plain insertion point. It always spans one `char`, never a grapheme cluster:
/// precomposed Hangul syllables and compatibility jamo are single Unicode scalar values, so one
/// char is exactly one syllable/jamo.
fn hangul_insert_splice_range(
    sel: &std::ops::Range<usize>,
    replace_previous: bool,
) -> std::ops::Range<usize> {
    if sel.start != sel.end {
        return sel.clone();
    }
    let p = sel.start;
    if replace_previous && p > 0 {
        (p - 1)..p
    } else {
        p..p
    }
}

pub(super) struct BubbleRuntimeState {
    pub(super) runtime_bubbles: HashMap<i64, RuntimeBubble>,
    pub(super) selected_bubble: Option<i64>,
    pub(super) move_active_bid: Option<i64>,
    pub(super) active_rect_handle: Option<(i64, usize)>,
    /// Active image-bubble text-area resize handle as `(bubble_id, area_idx, handle_idx)`.
    pub(super) active_area_handle: Option<(i64, usize, usize)>,
    pub(super) aside_drag_state: Option<AsideDragState>,
    pub(super) on_top_drag_state: Option<OnTopDragState>,
    pub(super) next_bubble_id: i64,
    pub(super) pending_delete: HashSet<i64>,
    /// The merge a bubble menu asked for this frame, drained by `apply_pending_actions`
    /// (`bubble_merge.rs`).
    pub(super) pending_merge: Option<BubbleMergeRequest>,
    pub(super) pending_translate: HashSet<i64>,
    pub(super) pending_upsert: HashSet<i64>,
    pub(super) pending_text_upsert: HashMap<i64, f64>,
    pub(super) copied_bubble_data: Option<CopiedBubbleData>,
    pub(super) project_sync_stamp: u64,
    pub(super) runtime_fingerprints: HashMap<i64, u64>,
    pub(super) focused_bubbles: HashSet<i64>,
    pub(super) focused_text_input: Option<FocusedBubbleTextInput>,
    /// Per-frame `(bubble id, field) -> egui TextEdit id` registry, filled at draw time by
    /// `note_focused_bubble_text_input` for every drawn field (focused or not).
    ///
    /// The Hangul keyboard is opened from a RIGHT-click, and egui's `TextEdit` requests focus
    /// only on a primary click, so `focused_text_input` may well be `None` at that moment. This
    /// registry is what still yields the field's captured widget id. Cleared each frame together
    /// with `focused_text_input`.
    pub(super) bubble_text_edit_ids: HashMap<(i64, BubbleTextField), egui::Id>,
    /// Open floating Hangul jamo keyboard, or `None` when the panel is closed. Holds ONLY the
    /// widget's latch/mode state; the field it inserts into is the sticky `hangul_target`, not a
    /// field captured when the panel opened.
    pub(super) hangul_keyboard: Option<HangulKeyboardState>,
    /// Sticky insertion target for the open Hangul keyboard: the last bubble text field that held
    /// keyboard focus. Persists across panel-button clicks (which steal focus off the `TextEdit`)
    /// and is re-pointed whenever another insert-eligible field gains focus. Cleared when its
    /// bubble is removed or the project changes; independent of whether the panel is open.
    pub(super) hangul_target: Option<HangulInsertTarget>,
    /// `paths.bubbles_file` of the project the runtime is currently synced against, or `None`
    /// before the first sync. Bubble ids are per-project, so a change here means every id the
    /// runtime holds now refers to a different bubble; see
    /// `close_hangul_session_on_project_change`.
    pub(super) synced_project_file: Option<std::path::PathBuf>,
    pub(super) deferred_remote_bubbles: HashMap<i64, Bubble>,
    pub(super) deferred_remote_deletes: HashSet<i64>,
    pub(super) canvas_context_menu_target: Option<CanvasContextMenuTarget>,
    pub(super) bubble_context_menu_misspelled_word: Option<String>,
    pub(super) pending_bubble_paste: Option<PendingBubblePaste>,
    /// Bubble undo/redo history, delegated to the generic `ms-actions` engine.
    /// Holds full-snapshot ops (`BubbleSnapshotOp`); see `bubble_action.rs`.
    pub(super) bubble_history: ActionHistory<BubbleSnapshotOp>,
    /// Pre-mutation bubble snapshot + model revision staged by
    /// `capture_bubble_history_before_mutation`, awaiting the post-mutation state
    /// to be turned into a recorded op. See the history flow in the impl below.
    pub(super) pending_history_before: Option<(Arc<Vec<Bubble>>, u64)>,
    pub(super) synced_bubbles_revision: u64,
    pub(super) bubbles_model: Option<Arc<Mutex<BubblesModel>>>,
}

impl Default for BubbleRuntimeState {
    fn default() -> Self {
        Self {
            runtime_bubbles: HashMap::new(),
            selected_bubble: None,
            move_active_bid: None,
            active_rect_handle: None,
            active_area_handle: None,
            aside_drag_state: None,
            on_top_drag_state: None,
            next_bubble_id: 1,
            pending_delete: HashSet::new(),
            pending_merge: None,
            pending_translate: HashSet::new(),
            pending_upsert: HashSet::new(),
            pending_text_upsert: HashMap::new(),
            copied_bubble_data: None,
            project_sync_stamp: 0,
            runtime_fingerprints: HashMap::new(),
            focused_bubbles: HashSet::new(),
            focused_text_input: None,
            bubble_text_edit_ids: HashMap::new(),
            hangul_keyboard: None,
            hangul_target: None,
            synced_project_file: None,
            deferred_remote_bubbles: HashMap::new(),
            deferred_remote_deletes: HashSet::new(),
            canvas_context_menu_target: None,
            bubble_context_menu_misspelled_word: None,
            pending_bubble_paste: None,
            bubble_history: ActionHistory::new(BUBBLE_HISTORY_LIMIT),
            pending_history_before: None,
            synced_bubbles_revision: 0,
            bubbles_model: None,
        }
    }
}

impl BubbleRuntimeState {
    /// Returns true while a continuous positional drag/resize gesture is in progress.
    ///
    /// These are the per-frame "follow the pointer" gestures (aside drag, on-top drag, the
    /// 8-point rect resize, and an image text-area resize). Positional model writes are debounced
    /// while one is active and committed when it ends; one-shot placement (`move_active_bid`) is
    /// not included because it writes once per click, not every frame.
    pub(super) fn positional_drag_gesture_active(&self) -> bool {
        self.aside_drag_state.is_some()
            || self.on_top_drag_state.is_some()
            || self.active_rect_handle.is_some()
            || self.active_area_handle.is_some()
    }

    /// Ids of the bubbles a continuous positional gesture is moving right now (see
    /// [`Self::positional_drag_gesture_active`]); usually none or one.
    pub(super) fn positional_drag_bubble_ids(&self) -> impl Iterator<Item = i64> + '_ {
        self.aside_drag_state
            .map(|drag| drag.bid)
            .into_iter()
            .chain(self.on_top_drag_state.map(|drag| drag.bid))
            .chain(self.active_rect_handle.map(|(bid, _)| bid))
            .chain(self.active_area_handle.map(|(bid, _, _)| bid))
    }

    /// Records that this canvas itself wrote a record with `fingerprint` for bubble `bid` into the
    /// model. Every direct model write of runtime state (a flush, a paste, a merge, an MT result,
    /// an `extra` patch) goes through here once the write succeeded.
    ///
    /// `runtime_fingerprints` means "the model record this runtime already reflects". The history
    /// apply and the pull compare against it, so a write that leaves the old value behind makes
    /// them skip a bubble that really differs: undo reverted the model and left the new text in
    /// the runtime, and the next flush wrote it back.
    pub(super) fn note_model_write(&mut self, bid: i64, fingerprint: u64) {
        self.runtime_fingerprints.insert(bid, fingerprint);
    }

    /// Records the staged pre-mutation snapshot as a `BubbleSnapshotOp` if the model actually
    /// changed since it was staged, using `current`/`current_revision` as the mutation's `after`.
    ///
    /// Consumes `pending_history_before`. When the staged revision equals `current_revision` the
    /// model was not mutated (a no-op capture or a repeated capture of one unchanged state), so
    /// nothing is recorded — this is the revision-based dedup that keeps one gesture to one undo
    /// entry. Recording pushes onto `bubble_history` (clearing the redo branch and enforcing the
    /// history limit, both handled by the engine).
    fn finalize_pending_history(&mut self, current: &Arc<Vec<Bubble>>, current_revision: u64) {
        let Some((before, before_revision)) = self.pending_history_before.take() else {
            return;
        };
        if before_revision == current_revision {
            return;
        }
        let label = format!("bubbles {} -> {}", before.len(), current.len());
        self.bubble_history.record(BubbleSnapshotOp::new(
            label,
            before,
            Arc::clone(current),
        ));
    }
}

impl CanvasView {
    pub fn set_bubbles_model(&mut self, model: Arc<Mutex<BubblesModel>>) {
        self.bubble_runtime.bubbles_model = Some(model);
        self.bubble_runtime.bubble_history.clear();
        self.bubble_runtime.pending_history_before = None;
    }

    pub fn delete_selected_bubble_shortcut(&mut self) -> bool {
        if !self.editable {
            return false;
        }
        let Some(bid) = self.bubble_runtime.selected_bubble else {
            return false;
        };
        self.bubble_runtime.pending_delete.insert(bid);
        true
    }

    pub fn is_bubble_move_mode_active(&self, bubble_id: i64) -> bool {
        self.bubble_runtime.move_active_bid == Some(bubble_id)
    }

    pub fn toggle_move_mode_for_bubble(&mut self, bubble_id: i64) -> bool {
        if !self.editable || !self.bubble_runtime.runtime_bubbles.contains_key(&bubble_id) {
            return false;
        }
        self.bubble_runtime.selected_bubble = Some(bubble_id);
        self.bubble_runtime.move_active_bid =
            if self.bubble_runtime.move_active_bid == Some(bubble_id) {
                None
            } else {
                Some(bubble_id)
            };
        true
    }

    pub fn request_delete_bubble(&mut self, bubble_id: i64) -> bool {
        if !self.editable || !self.bubble_runtime.runtime_bubbles.contains_key(&bubble_id) {
            return false;
        }
        self.bubble_runtime.selected_bubble = Some(bubble_id);
        self.bubble_runtime.pending_delete.insert(bubble_id);
        true
    }

    pub fn request_translate_bubble(&mut self, bubble_id: i64) -> bool {
        if !self.editable || !self.bubble_runtime.runtime_bubbles.contains_key(&bubble_id) {
            return false;
        }
        self.bubble_runtime.selected_bubble = Some(bubble_id);
        self.bubble_runtime.pending_translate.insert(bubble_id);
        true
    }

    pub fn set_bubble_texts_from_panel(
        &mut self,
        bubble_id: i64,
        text: Option<String>,
        original_text: Option<String>,
        now_s: f64,
        commit_now: bool,
    ) -> bool {
        let Some(bubble) = self.bubble_runtime.runtime_bubbles.get_mut(&bubble_id) else {
            return false;
        };

        let mut changed = false;
        if let Some(new_text) = text
            && bubble.text != new_text
        {
            bubble.text = new_text;
            changed = true;
        }
        if let Some(new_original_text) = original_text
            && bubble.original_text != new_original_text
        {
            bubble.original_text = new_original_text;
            changed = true;
        }

        if !changed {
            return true;
        }
        bubble.mounted = true;
        self.schedule_text_upsert(bubble_id, now_s);
        if commit_now {
            self.commit_text_upsert_now(bubble_id);
        }
        true
    }

    pub fn copy_bubble_text_to_clipboard(
        &mut self,
        ctx: &egui::Context,
        bubble_id: i64,
        field: BubbleTextField,
    ) -> bool {
        let Some(bubble) = self.bubble_runtime.runtime_bubbles.get(&bubble_id) else {
            return false;
        };
        let text = match field {
            BubbleTextField::Original => bubble.original_text.clone(),
            BubbleTextField::Translation => bubble.text.clone(),
        };
        ctx.copy_text(text);
        true
    }

    pub fn copy_selected_bubble_text_shortcut(
        &mut self,
        ctx: &egui::Context,
        field: BubbleTextField,
    ) -> bool {
        let Some(bubble_id) = self.bubble_runtime.selected_bubble else {
            return false;
        };
        self.copy_bubble_text_to_clipboard(ctx, bubble_id, field)
    }

    pub fn paste_bubble_text_from_clipboard(
        &mut self,
        ctx: &egui::Context,
        bubble_id: i64,
        field: BubbleTextField,
    ) -> Option<String> {
        if !self.editable || !self.bubble_runtime.runtime_bubbles.contains_key(&bubble_id) {
            return None;
        }
        let before = self
            .bubble_runtime
            .runtime_bubbles
            .get(&bubble_id)
            .map(|bubble| match field {
                BubbleTextField::Original => bubble.original_text.clone(),
                BubbleTextField::Translation => bubble.text.clone(),
            })
            .unwrap_or_default();
        let text = read_system_clipboard_text()?;
        self.apply_paste_text(bubble_id, field, text, ctx.input(|i| i.time));
        let after =
            self.bubble_runtime
                .runtime_bubbles
                .get(&bubble_id)
                .map(|bubble| match field {
                    BubbleTextField::Original => bubble.original_text.clone(),
                    BubbleTextField::Translation => bubble.text.clone(),
                })?;
        (before != after).then_some(after)
    }

    pub fn paste_selected_bubble_text_shortcut(
        &mut self,
        ctx: &egui::Context,
        field: BubbleTextField,
    ) -> Option<String> {
        let bubble_id = self.bubble_runtime.selected_bubble?;
        self.paste_bubble_text_from_clipboard(ctx, bubble_id, field)
    }

    pub fn create_bubble_at_pointer_shortcut(&mut self, pointer_pos: Pos2) -> bool {
        self.create_bubble_at_pointer(pointer_pos).is_some()
    }

    pub fn create_bubble_with_original_text_at_page_uv_rect(
        &mut self,
        page_idx: usize,
        uv_rect: [f32; 4],
        original_text: String,
    ) -> bool {
        if !self.editable {
            return false;
        }
        let mut rect_coords = RectCoords {
            p1: egui::pos2(uv_rect[0], uv_rect[1]),
            p2: egui::pos2(uv_rect[2], uv_rect[3]),
        }
        .normalized();
        rect_coords.p1.x = rect_coords.p1.x.clamp(0.0, 1.0);
        rect_coords.p1.y = rect_coords.p1.y.clamp(0.0, 1.0);
        rect_coords.p2.x = rect_coords.p2.x.clamp(0.0, 1.0);
        rect_coords.p2.y = rect_coords.p2.y.clamp(0.0, 1.0);

        let center = rect_coords.center_uv();
        let side = if center.x < 0.5 {
            Side::Left
        } else {
            Side::Right
        };
        let anchor_y = self
            .page_scene_rect(page_idx)
            .map(|rect| rect.top() + rect.height() * center.y)
            .unwrap_or(0.0);

        let id = self.bubble_runtime.next_bubble_id;
        self.bubble_runtime.next_bubble_id += 1;
        self.bubble_runtime.runtime_bubbles.insert(
            id,
            RuntimeBubble {
                id,
                img_idx: page_idx,
                img_u: center.x,
                img_v: center.y,
                side,
                bubble_class: BubbleClass::Text,
                bubble_type: BubbleType::Default,
                text: String::new(),
                original_text,
                rect_coords,
                anchor_y,
                max_width_px: self.state.bubble_min_width,
                height_px: 80.0,
                line_x: 0.0,
                mounted: false,
                text_areas: Vec::new(),
                image_block_rects: Vec::new(),
                // Only meaningful for hint bubbles; a freshly created bubble is a text bubble.
                hint_show_outside: false,
            },
        );
        self.bubble_runtime.pending_upsert.insert(id);
        self.bubble_runtime.selected_bubble = Some(id);
        true
    }

    fn create_bubble_at_pointer(&mut self, pointer_pos: Pos2) -> Option<i64> {
        if !self.editable {
            return None;
        }
        for (idx, rect) in self.scene.page_rects.iter().enumerate() {
            if rect.contains(pointer_pos) {
                return Some(self.create_bubble_at(idx, *rect, pointer_pos));
            }
        }
        None
    }

    /// Pulls the shared models into a canvas that is NOT being drawn (its tab is inactive), so a
    /// tab can apply background results through it (`apply_machine_translation_*`, bubble
    /// creation) exactly as during `draw`: clean overlays, bubbles and canvas settings by revision
    /// (`BubblesModel` / `CleanOverlaysModel`), then the deferred remote updates.
    ///
    /// Contract: call it only for a canvas that was not drawn in the previous frame, and before
    /// the first edit of the batch. The per-draw focus marks (`focused_bubbles`,
    /// `focused_text_input`) are stale for such a canvas — no widget of it is on screen — so they
    /// are cleared first; otherwise the bubble focused before the tab switch would keep deferring
    /// remote updates and a later whole-record upsert of it (an area translation, flushed by the
    /// studio's per-frame flush of inactive canvases) would carry stale fields over another
    /// tab's edit. After this call the runtime equals the model for every bubble not locked by a
    /// pending text upsert or paste (the studio commits text upserts of inactive canvases every
    /// frame). Cheap when nothing changed (revision checks under brief locks); no I/O.
    pub fn sync_shared_models_while_hidden(&mut self, project: &ProjectData) {
        self.bubble_runtime.focused_bubbles.clear();
        self.bubble_runtime.focused_text_input = None;
        self.overlay_runtime.sync_from_model();
        self.sync_runtime_from_model_or_project(project);
        self.apply_deferred_remote_updates();
    }

    pub fn flush_pending_bubble_upserts_now(&mut self, project: &ProjectData) {
        self.flush_bubble_upserts_to_model(project);
    }

    /// Pushes EVERY pending bubble edit of this canvas into the shared `BubblesModel` now, for a
    /// persistence point (save-to-project, a structural page op, the non-discard teardown). Unlike
    /// [`Self::flush_pending_bubble_upserts_now`] it first promotes each debounced text upsert
    /// regardless of its `TEXT_UPSERT_DEBOUNCE_SECS` timer, and it also writes a bubble whose text
    /// field is focused (its runtime text is the newest the user typed; the focus lock exists only
    /// to avoid per-keystroke writes). Still skipped: a bubble with a pending paste, and every
    /// positional write while a drag gesture runs (the gesture end re-queues it).
    ///
    /// Undo: the same as the regular flush — one history snapshot for the whole batch, none when
    /// nothing is written. Model sync: the canvas adopts the post-write model revision only when it
    /// had pulled every earlier change, so a canvas flushed while hidden still pulls the other
    /// canvases' edits on its next draw. No file I/O: the model hands its snapshot to the
    /// background bubbles saver (durability still comes only from that saver's barrier). Cheap and
    /// a no-op when nothing is pending, so it may run every frame (the studio flushes every
    /// non-active canvas each frame and all of them at a persistence point).
    pub fn flush_all_bubble_edits_now(&mut self, project: &ProjectData) {
        let debounced: Vec<i64> = self.bubble_runtime.pending_text_upsert.keys().copied().collect();
        for bid in debounced {
            self.commit_text_upsert_now(bid);
        }
        self.flush_bubble_upserts(project, UpsertFlushScope::Everything);
    }

    /// Whether this canvas holds a bubble edit that has not reached the shared `BubblesModel` yet:
    /// a queued upsert or a debounced text upsert of a bubble the runtime still holds, or a queued
    /// delete. Such an edit is invisible to the model's unsaved flag and to the staging probe until
    /// a flush (per frame, or [`Self::flush_all_bubble_edits_now`] at a persistence point) writes
    /// it. Always `false` without a bound model: nothing would ever be written, so nothing is
    /// pending. Ids of bubbles the runtime no longer holds are ignored (the next flush drops them
    /// without a write). Cheap (no lock, no I/O), so the studio may ask it on every close check.
    #[must_use]
    pub fn has_pending_bubble_edits(&self) -> bool {
        let runtime = &self.bubble_runtime;
        if runtime.bubbles_model.is_none() {
            return false;
        }
        !runtime.pending_delete.is_empty()
            || runtime.pending_upsert.iter().chain(runtime.pending_text_upsert.keys()).any(|bid| runtime.runtime_bubbles.contains_key(bid))
    }

    pub fn apply_machine_translation_result(
        &mut self,
        bubble_id: i64,
        translated_text: String,
    ) -> bool {
        // Image bubbles keep their text in `text_areas`; the persist/flush path derives the
        // canonical text from `text_areas[0]`, so a result written only to the legacy `text`
        // field would be overwritten by the stale area on the next flush. Route image bubbles
        // through the area-aware path, preserving the existing area-0 original.
        let image_area_original = self
            .bubble_runtime
            .runtime_bubbles
            .get(&bubble_id)
            .filter(|rt| rt.bubble_class == BubbleClass::Image && !rt.text_areas.is_empty())
            .map(|rt| rt.text_areas[0].original.clone());
        if let Some(original) = image_area_original {
            return self
                .apply_machine_translation_areas(bubble_id, vec![(original, translated_text)]);
        }
        let Some(rt) = self.bubble_runtime.runtime_bubbles.get_mut(&bubble_id) else {
            return false;
        };
        rt.text = translated_text.clone();
        rt.mounted = true;
        self.bubble_runtime.pending_text_upsert.remove(&bubble_id);
        self.bubble_runtime.pending_upsert.insert(bubble_id);

        let Some(model) = self.bubble_runtime.bubbles_model.as_ref().map(Arc::clone) else {
            return true;
        };

        self.capture_bubble_history_before_mutation();
        let (update_result, written) = {
            let Ok(mut locked) = model.lock() else {
                runtime_log::log_warn(format!(
                    "[canvas::bubble_runtime] failed to lock BubblesModel for translation result; bubble_id={bubble_id}"
                ));
                return false;
            };
            let result = locked.update_translation_result_deferred_save(bubble_id, translated_text, "translated");
            (result, locked.with_bubble(bubble_id, bubble_fingerprint))
        };
        match update_result {
            Ok(Some((revision, save_task))) => {
                save_task.persist();
                self.bubble_runtime.synced_bubbles_revision = revision;
                self.bubble_runtime.pending_upsert.remove(&bubble_id);
                if let Some(fingerprint) = written {
                    self.bubble_runtime.note_model_write(bubble_id, fingerprint);
                }
                true
            }
            Ok(None) => true,
            Err(err) => {
                runtime_log::log_error(format!(
                    "[canvas::bubble_runtime] failed to persist translation result; bubble_id={bubble_id}; error={err:#}"
                ));
                false
            }
        }
    }

    pub fn apply_machine_translation_result_with_original(
        &mut self,
        bubble_id: i64,
        original_text: String,
        translated_text: String,
    ) -> bool {
        // Image bubbles store text per area in `text_areas`, and the persist/flush path reads the
        // canonical text from `text_areas[0]`. Writing only the legacy fields here would be
        // discarded on the next flush, so route single-area image results through the area-aware
        // path that updates `text_areas[0]` and mirrors it back to the legacy fields.
        let is_image_with_areas = self
            .bubble_runtime
            .runtime_bubbles
            .get(&bubble_id)
            .is_some_and(|rt| rt.bubble_class == BubbleClass::Image && !rt.text_areas.is_empty());
        if is_image_with_areas {
            return self.apply_machine_translation_areas(
                bubble_id,
                vec![(original_text, translated_text)],
            );
        }
        let Some(rt) = self.bubble_runtime.runtime_bubbles.get_mut(&bubble_id) else {
            return false;
        };
        rt.original_text = original_text.clone();
        rt.text = translated_text.clone();
        rt.mounted = true;
        self.bubble_runtime.pending_text_upsert.remove(&bubble_id);
        self.bubble_runtime.pending_upsert.insert(bubble_id);

        let Some(model) = self.bubble_runtime.bubbles_model.as_ref().map(Arc::clone) else {
            return true;
        };

        self.capture_bubble_history_before_mutation();
        let (update_result, written) = {
            let Ok(mut locked) = model.lock() else {
                runtime_log::log_warn(format!(
                    "[canvas::bubble_runtime] failed to lock BubblesModel for multimodal translation result; bubble_id={bubble_id}"
                ));
                return false;
            };
            let result = locked.update_translation_and_original_deferred_save(
                bubble_id,
                original_text,
                translated_text,
                "translated",
            );
            (result, locked.with_bubble(bubble_id, bubble_fingerprint))
        };
        match update_result {
            Ok(Some((revision, save_task))) => {
                save_task.persist();
                self.bubble_runtime.synced_bubbles_revision = revision;
                self.bubble_runtime.pending_upsert.remove(&bubble_id);
                if let Some(fingerprint) = written {
                    self.bubble_runtime.note_model_write(bubble_id, fingerprint);
                }
                true
            }
            Ok(None) => true,
            Err(err) => {
                runtime_log::log_error(format!(
                    "[canvas::bubble_runtime] failed to persist multimodal translation result; bubble_id={bubble_id}; error={err:#}"
                ));
                false
            }
        }
    }

    /// Applies a per-area AI translation result to an image bubble.
    ///
    /// Used for both multi-area image bubbles and single-area ones (the legacy single-result
    /// apply paths delegate here, since image-bubble text is canonically stored in `text_areas`).
    /// `areas` holds `(original_text, translation)` in text-area order; entry `i` updates
    /// `text_areas[i]`. Area 0 is mirrored to the legacy fields. Returns `false` when the bubble is
    /// missing or has no text areas. Persistence is routed through the normal pending-upsert flush
    /// (which serializes `text_areas` and mirrors area 0), so the result is captured for undo and
    /// saved like any other area edit.
    pub fn apply_machine_translation_areas(
        &mut self,
        bubble_id: i64,
        areas: Vec<(String, String)>,
    ) -> bool {
        let Some(rt) = self.bubble_runtime.runtime_bubbles.get_mut(&bubble_id) else {
            return false;
        };
        if rt.text_areas.is_empty() || areas.is_empty() {
            return false;
        }
        for (idx, (original, translation)) in areas.iter().enumerate() {
            if let Some(area) = rt.text_areas.get_mut(idx) {
                area.original = original.clone();
                area.translation = translation.clone();
            }
        }
        if let Some(first) = rt.text_areas.first() {
            rt.original_text = first.original.clone();
            rt.text = first.translation.clone();
        }
        rt.mounted = true;
        self.bubble_runtime.pending_text_upsert.remove(&bubble_id);
        self.capture_bubble_history_before_mutation();
        self.bubble_runtime.pending_upsert.insert(bubble_id);
        true
    }

    /// Writes `patch` into the `extra` of bubble `bubble_id` in the model at once, as one undo
    /// entry, together with the whole runtime bubble serialized as the flush does it (pending
    /// text and image-area edits included, so they are written, not dropped). The base `extra` is
    /// the model's record (the project copy only for a bubble the model has not seen yet); patched
    /// keys the runtime mirrors (the image rect, a hint's visibility, an image bubble's area-0
    /// description) are mirrored first, so neither this write nor a later flush writes the old
    /// values back. The post-write model revision is adopted only when the canvas had pulled
    /// every earlier change.
    ///
    /// Returns `true` when the patch is in the model (an empty patch, or one changing nothing,
    /// included) and `false` when it could not be written: no model, no such runtime bubble, a
    /// poisoned model lock at write time or a failed model write (both logged).
    pub fn patch_bubble_extra_fields(
        &mut self,
        project: &ProjectData,
        bubble_id: i64,
        patch: &Map<String, Value>,
    ) -> bool {
        if patch.is_empty() {
            return true;
        }
        let Some(model) = self.bubble_runtime.bubbles_model.as_ref().map(Arc::clone) else {
            return false;
        };
        let Some(rt) = self.bubble_runtime.runtime_bubbles.get(&bubble_id) else {
            return false;
        };
        let rt_rect_coords = rt.rect_coords;
        // The base is the MODEL's `extra` (as in the flush): `project.bubbles` is the studio's
        // frame-start copy, a frame behind, so an `extra` write of this or the previous frame
        // (another patch, a merge, an undo) would be reverted by patching on top of it. The
        // project copy is only the fallback for a bubble the model has not seen yet.
        let mut extra = self.bubble_extra_from_model_or_project(project, bubble_id);
        upsert_rect_coords_into_extra(&mut extra, rt_rect_coords);
        let mut changed = false;
        for (key, value) in patch {
            if extra.get(key) != Some(value) {
                extra.insert(key.clone(), value.clone());
                changed = true;
            }
        }
        if !changed {
            return true;
        }

        // The record is the RUNTIME bubble serialized exactly as the flush does it
        // (`runtime_bubble_record`), so pending edits of the bubble (text, image areas) are
        // written with the patch rather than dropped. The patched keys the runtime mirrors are
        // applied to a working copy first, so the serialization does not write their old runtime
        // values back over the patch; the copy replaces the runtime bubble only once the write
        // succeeded.
        let mut next = rt.clone();
        // When the patch changes the image-area rect (e.g. a Shift+Q crop selection sets
        // `crop_rect` + `rect_coords`), the runtime rect follows it: this call advances the model
        // revision, so the regular model->runtime sync would not re-apply it. Only a patched rect
        // reacts, so unrelated footer patches do not revert a stale crop rect over a freshly
        // resized runtime rect.
        if patch.contains_key("rect_coords") || patch.contains_key("crop_rect") {
            let patched_record = Bubble {
                id: next.id,
                img_idx: next.img_idx,
                img_u: next.img_u,
                img_v: next.img_v,
                side: Some(side_to_string(next.side)),
                bubble_class: Some(next.bubble_class.as_str().to_string()),
                bubble_type: Some(next.bubble_type.as_str().to_string()),
                text: String::new(),
                original_text: String::new(),
                extra: extra.clone(),
            };
            let patched_rect = if next.bubble_class == BubbleClass::Image {
                image_area_rect_from_bubble(&patched_record)
            } else {
                rect_coords_from_bubble(&patched_record)
            };
            if let Some(rect) = patched_rect {
                let rect = rect.normalized();
                next.rect_coords = rect;
                if next.bubble_class == BubbleClass::Image {
                    normalize_image_text_areas(&mut next.text_areas, rect);
                }
                // Height/anchor change with the new rect; re-measure on next layout.
                next.mounted = false;
            }
        }
        // The runtime copy is what the visibility gate reads and what the serialization writes,
        // so a footer toggle not mirrored here would be written back as its old value.
        if patch.contains_key("hint_show_outside_translation") {
            next.hint_show_outside = hint_show_outside_from_extra(patch);
        }
        // An image bubble's `extra.description` is the mirror of area 0's description, and the
        // serialization writes the mirror FROM area 0.
        if let Some(description) = patch.get("description").and_then(Value::as_str)
            && next.bubble_class == BubbleClass::Image
            && let Some(first) = next.text_areas.first_mut()
        {
            first.description = description.to_string();
        }
        let rec = runtime_bubble_record(&next, extra);

        self.capture_bubble_history_before_mutation();
        let fingerprint = bubble_fingerprint(&rec);
        let Ok(mut locked) = model.lock() else {
            runtime_log::log_warn(format!(
                "[canvas::bubble_runtime] failed to lock BubblesModel for extra patch; bubble_id={bubble_id}"
            ));
            return false;
        };
        // As in the full flush: a canvas behind the model must still pull what it missed, so the
        // post-write revision is adopted only when every earlier change was already pulled.
        let in_sync_before = locked.revision() == self.bubble_runtime.synced_bubbles_revision;
        match locked.create_or_replace(rec) {
            Ok(()) => {
                if in_sync_before {
                    self.bubble_runtime.synced_bubbles_revision = locked.revision();
                }
                drop(locked);
                self.bubble_runtime.note_model_write(bubble_id, fingerprint);
                // The record carries the runtime's pending edits of this bubble: nothing is left
                // for the flush.
                self.bubble_runtime.pending_upsert.remove(&bubble_id);
                self.bubble_runtime.pending_text_upsert.remove(&bubble_id);
                self.bubble_runtime.runtime_bubbles.insert(bubble_id, next);
                true
            }
            Err(err) => {
                runtime_log::log_error(format!(
                    "[canvas::bubble_runtime] failed to persist bubble extra patch; bubble_id={bubble_id}; error={err:#}"
                ));
                false
            }
        }
    }

    /// Stages the pre-mutation bubble state for undo, exactly once per logical change.
    ///
    /// Snapshots the model as a shared `Arc` (O(1)) with its revision and stages it as the
    /// `before` of the upcoming mutation. Before staging, it finalizes any previously staged
    /// mutation using the now-current state as that mutation's `after`, recording a
    /// `BubbleSnapshotOp` into the history. Recording is deduplicated by revision: the model
    /// revision is monotonic and bumped on every mutation, so repeated captures while the model
    /// is unchanged (e.g. the per-frame flush calls during one continuous drag, which is
    /// debounced and writes the model only on release) do not produce an op. The undo migration
    /// keeps this behavior on the generic `ms-actions` engine.
    pub(super) fn capture_bubble_history_before_mutation(&mut self) {
        let Some(model) = self.bubble_runtime.bubbles_model.as_ref().map(Arc::clone) else {
            return;
        };
        let (bubbles, revision) = {
            let Ok(locked) = model.lock() else {
                runtime_log::log_warn(
                    "[canvas::bubble_runtime] failed to lock BubblesModel for undo snapshot",
                );
                return;
            };
            (locked.snapshot_shared(), locked.revision())
        };
        // The current state is the `after` of any prior staged-but-unrecorded mutation.
        self.bubble_runtime
            .finalize_pending_history(&bubbles, revision);
        // Stage this state as the `before` of the mutation the caller is about to perform.
        self.bubble_runtime.pending_history_before = Some((bubbles, revision));
    }

    /// Runs one undo or redo of the bubble history as the user asked for it: first the hosting
    /// tab hands over ALL its own still-debounced drafts (`CanvasHooks::flush_bubble_text_drafts`
    /// with `BubbleDraftScope::All`), then [`Self::try_undo_bubbles_history`] /
    /// [`Self::try_redo_bubbles_history`] commits every pending edit as its own entry and steps.
    /// So the step never skips an edit that is not in history yet. `now_s` is the egui time the
    /// drafts are stamped with. Returns whether an entry was applied.
    pub(super) fn run_bubble_history_step(&mut self, project: &ProjectData, hooks: &mut dyn CanvasHooks, step: BubbleHistoryStep, now_s: f64) -> bool {
        hooks.flush_bubble_text_drafts(self, project, BubbleDraftScope::All, now_s);
        match step {
            BubbleHistoryStep::Undo => self.try_undo_bubbles_history(project),
            BubbleHistoryStep::Redo => self.try_redo_bubbles_history(project),
        }
    }

    /// Undoes the newest bubble history entry in the model and re-projects the runtime from it.
    ///
    /// An edit of this canvas that has not reached the model yet (a queued or debounced upsert)
    /// is committed FIRST through [`Self::commit_pending_bubble_edits_before_history`], so it
    /// becomes its own history entry and this undo reverts exactly that edit (redo restores it).
    /// `project` is the fallback source of a bubble's `extra` for that commit. Returns `true` when
    /// an entry was undone; `false` without a model, on a poisoned lock, on an empty history or
    /// when the snapshot could not be applied (logged).
    pub(super) fn try_undo_bubbles_history(&mut self, project: &ProjectData) -> bool {
        let Some(model) = self.bubble_runtime.bubbles_model.as_ref().map(Arc::clone) else {
            return false;
        };
        self.commit_pending_bubble_edits_before_history(project);
        let Ok(mut locked) = model.lock() else {
            runtime_log::log_warn(
                "[canvas::bubble_runtime] failed to lock BubblesModel for undo operation",
            );
            return false;
        };
        // Finalize the just-completed edit (staged, not yet recorded) so it is undoable.
        let current = locked.snapshot_shared();
        let current_revision = locked.revision();
        self.bubble_runtime
            .finalize_pending_history(&current, current_revision);
        match self.bubble_runtime.bubble_history.undo(&mut *locked) {
            Ok(true) => {
                let restored = locked.snapshot_shared();
                let revision = locked.revision();
                drop(locked);
                self.apply_bubbles_history_snapshot(restored.as_ref(), revision);
                true
            }
            Ok(false) => false,
            Err(err) => {
                runtime_log::log_error(format!(
                    "[canvas::bubble_runtime] failed to apply undo snapshot; error={err}"
                ));
                false
            }
        }
    }

    /// Redoes the newest undone bubble history entry and re-projects the runtime from it.
    ///
    /// A not-yet-committed edit of this canvas is committed first, exactly as for undo: it is a new
    /// edit, so recording it truncates the redo branch and the redo then finds nothing (`false`)
    /// while the runtime and the model both keep the edit. Dropping the edit instead (the snapshot
    /// apply clears every pending queue) would lose typed text silently. Same return contract as
    /// [`Self::try_undo_bubbles_history`].
    pub(super) fn try_redo_bubbles_history(&mut self, project: &ProjectData) -> bool {
        let Some(model) = self.bubble_runtime.bubbles_model.as_ref().map(Arc::clone) else {
            return false;
        };
        self.commit_pending_bubble_edits_before_history(project);
        let Ok(mut locked) = model.lock() else {
            runtime_log::log_warn(
                "[canvas::bubble_runtime] failed to lock BubblesModel for redo operation",
            );
            return false;
        };
        // Finalizing here records any fresh edit, which truncates the redo branch (a new edit
        // abandons the redoable future) exactly as before the migration.
        let current = locked.snapshot_shared();
        let current_revision = locked.revision();
        self.bubble_runtime
            .finalize_pending_history(&current, current_revision);
        match self.bubble_runtime.bubble_history.redo(&mut *locked) {
            Ok(true) => {
                let restored = locked.snapshot_shared();
                let revision = locked.revision();
                drop(locked);
                self.apply_bubbles_history_snapshot(restored.as_ref(), revision);
                true
            }
            Ok(false) => false,
            Err(err) => {
                runtime_log::log_error(format!(
                    "[canvas::bubble_runtime] failed to apply redo snapshot; error={err}"
                ));
                false
            }
        }
    }

    /// Writes every edit of this canvas still waiting for the model (queued upserts, debounced text
    /// upserts, focused bubbles) through the regular model path before a history step, so the step
    /// never discards it: `apply_bubbles_history_snapshot` clears those queues. The write stages
    /// its own history `before` (one entry for the batch); the history step's finalize records it.
    /// A drag gesture in progress does not hold the other bubbles back (unlike the per-frame and
    /// persistence-point flushes): only the dragged bubble waits.
    ///
    /// No file I/O and no saver barrier: the model hands its snapshot to the coalescing bubbles
    /// saver, which persists whatever state the history step leaves. NOT committed: the dragged
    /// bubble (the step cancels its gesture) and a bubble whose paste still waits for the
    /// clipboard; the snapshot apply then resets both from the restored model record, so the
    /// runtime never keeps an edit that will not be written. A no-op when nothing is pending.
    fn commit_pending_bubble_edits_before_history(&mut self, project: &ProjectData) {
        if self.bubble_runtime.pending_upsert.is_empty() && self.bubble_runtime.pending_text_upsert.is_empty() {
            return;
        }
        let debounced: Vec<i64> = self.bubble_runtime.pending_text_upsert.keys().copied().collect();
        for bid in debounced {
            self.commit_text_upsert_now(bid);
        }
        self.flush_bubble_upserts(project, UpsertFlushScope::HistoryCommit);
    }

    /// Re-projects the runtime onto `bubbles` (the model state a history step produced, at model
    /// `revision`): drops every pending queue and gesture, removes bubbles absent from the snapshot
    /// and upserts every bubble whose fingerprint differs. Callers commit pending edits first
    /// (`commit_pending_bubble_edits_before_history`); whatever is still queued here is discarded.
    fn apply_bubbles_history_snapshot(&mut self, bubbles: &[Bubble], revision: u64) {
        // Bubbles whose uncommitted runtime edit is dropped below (queued upsert, debounced text,
        // dragged, pending paste): forget the model record they reflect, so the loop re-projects
        // them from the snapshot. Otherwise an unchanged record is skipped and the runtime keeps an
        // edit no queue will ever write.
        let runtime = &self.bubble_runtime;
        let dropped: Vec<i64> = runtime
            .pending_upsert
            .iter()
            .chain(runtime.pending_text_upsert.keys())
            .copied()
            .chain(runtime.positional_drag_bubble_ids())
            .chain(runtime.pending_bubble_paste.map(|paste| paste.bid))
            .collect();
        for bid in dropped {
            self.bubble_runtime.runtime_fingerprints.remove(&bid);
        }
        self.bubble_runtime.pending_delete.clear();
        self.bubble_runtime.pending_merge = None;
        self.bubble_runtime.pending_translate.clear();
        self.bubble_runtime.pending_upsert.clear();
        self.bubble_runtime.pending_text_upsert.clear();
        self.bubble_runtime.pending_bubble_paste = None;
        self.bubble_runtime.move_active_bid = None;
        self.bubble_runtime.active_rect_handle = None;
        self.bubble_runtime.active_area_handle = None;
        self.bubble_runtime.aside_drag_state = None;
        self.bubble_runtime.on_top_drag_state = None;
        self.bubble_runtime.canvas_context_menu_target = None;
        self.bubble_runtime.focused_bubbles.clear();
        self.bubble_runtime.deferred_remote_bubbles.clear();
        self.bubble_runtime.deferred_remote_deletes.clear();
        self.scene.on_top_hit_rects.clear();
        let target_by_id: HashMap<i64, &Bubble> =
            bubbles.iter().map(|bubble| (bubble.id, bubble)).collect();
        let to_remove: Vec<i64> = self
            .bubble_runtime
            .runtime_bubbles
            .keys()
            .copied()
            .filter(|bid| !target_by_id.contains_key(bid))
            .collect();
        for bid in to_remove {
            self.remove_runtime_bubble(bid);
        }

        for bubble in bubbles {
            let fingerprint = bubble_fingerprint(bubble);
            let needs_upsert = self
                .bubble_runtime
                .runtime_fingerprints
                .get(&bubble.id)
                .copied()
                .map(|prev| prev != fingerprint)
                .unwrap_or(true)
                || !self.bubble_runtime.runtime_bubbles.contains_key(&bubble.id);
            if needs_upsert {
                self.upsert_runtime_from_bubble(bubble, fingerprint);
            }
        }
        let mut next_id = 1i64;
        for bubble in bubbles {
            next_id = next_id.max(bubble.id.saturating_add(1));
        }
        self.bubble_runtime.next_bubble_id = next_id;
        self.bubble_runtime.project_sync_stamp = bubbles_stamp(bubbles);
        self.bubble_runtime.synced_bubbles_revision = revision;
        if self
            .bubble_runtime
            .selected_bubble
            .is_some_and(|bid| !self.bubble_runtime.runtime_bubbles.contains_key(&bid))
        {
            self.bubble_runtime.selected_bubble = None;
        }
    }

    fn build_copied_bubble_data(
        &self,
        project: &ProjectData,
        bid: i64,
    ) -> Option<CopiedBubbleData> {
        let bubble = self.bubble_runtime.runtime_bubbles.get(&bid)?;
        Some(CopiedBubbleData {
            bubble_type: bubble.bubble_type,
            bubble_class: bubble.bubble_class,
            text: bubble.text.clone(),
            original_text: bubble.original_text.clone(),
            extra: self.bubble_extra_without_rect_coords(project, bid),
        })
    }

    pub(super) fn copy_whole_bubble_to_internal_buffer(
        &mut self,
        project: &ProjectData,
        bid: i64,
    ) -> bool {
        let Some(payload) = self.build_copied_bubble_data(project, bid) else {
            return false;
        };
        self.bubble_runtime.copied_bubble_data = Some(payload);
        true
    }

    fn apply_copied_bubble_data_to_bid(
        &mut self,
        project: &ProjectData,
        bid: i64,
        payload: &CopiedBubbleData,
        now_s: f64,
    ) -> bool {
        let Some(current_rt) = self.bubble_runtime.runtime_bubbles.get(&bid).cloned() else {
            return false;
        };
        let bubble_type_changed = current_rt.bubble_type != payload.bubble_type;
        let text_changed =
            current_rt.text != payload.text || current_rt.original_text != payload.original_text;
        let extra_changed = self.bubble_extra_without_rect_coords(project, bid) != payload.extra;
        if !bubble_type_changed && !text_changed && !extra_changed {
            return false;
        }

        if let Some(rt) = self.bubble_runtime.runtime_bubbles.get_mut(&bid) {
            rt.bubble_type = payload.bubble_type;
            rt.bubble_class = payload.bubble_class;
            rt.text = payload.text.clone();
            rt.original_text = payload.original_text.clone();
            rt.mounted = true;
        }

        let Some(updated_rt) = self.bubble_runtime.runtime_bubbles.get(&bid).cloned() else {
            return false;
        };
        let mut extra = payload.extra.clone();
        upsert_rect_coords_into_extra(&mut extra, updated_rt.rect_coords);

        if let Some(model) = self.bubble_runtime.bubbles_model.as_ref().map(Arc::clone) {
            self.capture_bubble_history_before_mutation();
            match model.lock() {
                Ok(mut locked) => {
                    let rec = Bubble {
                        id: updated_rt.id,
                        img_idx: updated_rt.img_idx,
                        img_u: updated_rt.img_u,
                        img_v: updated_rt.img_v,
                        side: Some(side_to_string(updated_rt.side)),
                        bubble_class: Some(updated_rt.bubble_class.as_str().to_string()),
                        bubble_type: Some(updated_rt.bubble_type.as_str().to_string()),
                        text: updated_rt.text.clone(),
                        original_text: updated_rt.original_text.clone(),
                        extra,
                    };
                    let fingerprint = bubble_fingerprint(&rec);
                    match locked.create_or_replace(rec) {
                        Ok(()) => {
                            self.bubble_runtime.synced_bubbles_revision = locked.revision();
                            self.bubble_runtime.note_model_write(bid, fingerprint);
                            self.bubble_runtime.pending_upsert.remove(&bid);
                            self.bubble_runtime.pending_text_upsert.remove(&bid);
                            return true;
                        }
                        Err(err) => {
                            runtime_log::log_error(format!(
                                "[canvas::bubble_runtime] failed to persist copied bubble payload; bubble_id={bid}; error={err:#}"
                            ));
                        }
                    }
                }
                Err(_) => runtime_log::log_warn(format!(
                    "[canvas::bubble_runtime] failed to lock BubblesModel while applying copied bubble payload; bubble_id={bid}"
                )),
            }
        }

        if text_changed || bubble_type_changed {
            self.schedule_text_upsert(bid, now_s);
            self.commit_text_upsert_now(bid);
        }
        if extra_changed {
            self.bubble_runtime.pending_upsert.insert(bid);
        }
        true
    }

    pub(super) fn paste_copied_whole_bubble_into_bid(
        &mut self,
        project: &ProjectData,
        bid: i64,
        now_s: f64,
    ) -> bool {
        let Some(payload) = self.bubble_runtime.copied_bubble_data.clone() else {
            return false;
        };
        self.apply_copied_bubble_data_to_bid(project, bid, &payload, now_s)
    }

    fn paste_copied_whole_bubble_into_focused_or_create(
        &mut self,
        project: &ProjectData,
        pointer_pos: Option<Pos2>,
        now_s: f64,
    ) -> bool {
        if !self.editable || self.bubble_runtime.copied_bubble_data.is_none() {
            return false;
        }
        if let Some(bid) = self
            .bubble_runtime
            .selected_bubble
            .filter(|bid| self.bubble_runtime.runtime_bubbles.contains_key(bid))
        {
            return self.paste_copied_whole_bubble_into_bid(project, bid, now_s);
        }
        let Some(pos) = pointer_pos else {
            return false;
        };
        let Some(new_bid) = self.create_bubble_at_pointer(pos) else {
            return false;
        };
        self.paste_copied_whole_bubble_into_bid(project, new_bid, now_s)
    }

    pub(super) fn duplicate_bubble_below(
        &mut self,
        project: &ProjectData,
        bid: i64,
        now_s: f64,
    ) -> bool {
        if !self.editable {
            return false;
        }
        let Some(source) = self.bubble_runtime.runtime_bubbles.get(&bid).cloned() else {
            return false;
        };
        let Some(page_rect) = self.page_scene_rect(source.img_idx) else {
            return false;
        };
        let Some(payload) = self.build_copied_bubble_data(project, bid) else {
            return false;
        };
        self.bubble_runtime.copied_bubble_data = Some(payload.clone());

        let src_x = page_rect.left() + page_rect.width() * source.img_u.clamp(0.0, 1.0);
        let src_y = page_rect.top() + page_rect.height() * source.img_v.clamp(0.0, 1.0);
        let scene_pos = egui::pos2(
            src_x.clamp(page_rect.left(), page_rect.right()),
            (src_y + DUPLICATE_BUBBLE_OFFSET_PX).clamp(page_rect.top(), page_rect.bottom()),
        );
        let new_bid = self.create_bubble_at(source.img_idx, page_rect, scene_pos);
        self.bubble_runtime.selected_bubble = Some(new_bid);
        self.apply_copied_bubble_data_to_bid(project, new_bid, &payload, now_s)
    }

    pub(super) fn duplicate_focused_bubble_shortcut(
        &mut self,
        project: &ProjectData,
        now_s: f64,
    ) -> bool {
        let Some(bid) = self.bubble_runtime.selected_bubble else {
            return false;
        };
        self.duplicate_bubble_below(project, bid, now_s)
    }

    fn copy_from_focused_bubble_shortcut(&mut self, project: &ProjectData) -> bool {
        let Some(bid) = self.bubble_runtime.selected_bubble else {
            return false;
        };
        self.copy_whole_bubble_to_internal_buffer(project, bid)
    }

    fn cut_focused_bubble_shortcut(&mut self, project: &ProjectData) -> bool {
        if !self.editable {
            return false;
        }
        let Some(bid) = self.bubble_runtime.selected_bubble else {
            return false;
        };
        if !self.bubble_runtime.runtime_bubbles.contains_key(&bid) {
            return false;
        }
        if !self.copy_whole_bubble_to_internal_buffer(project, bid) {
            return false;
        }
        self.bubble_runtime.pending_delete.insert(bid);
        true
    }

    fn copy_focused_text_input_shortcut(
        &mut self,
        ctx: &egui::Context,
        focused: &FocusedBubbleTextInput,
    ) -> bool {
        let Some(bubble) = self.bubble_runtime.runtime_bubbles.get(&focused.bid) else {
            return false;
        };
        let text = match focused.field {
            BubbleTextField::Original => bubble.original_text.clone(),
            BubbleTextField::Translation => bubble.text.clone(),
        };
        ctx.copy_text(text);
        true
    }

    /// Records one bubble text field's widget id, and its caret when the field has focus.
    ///
    /// Called by the aside/on-top layers once per drawn field, every frame. The widget `Id` is
    /// taken from `response.id` — the only reliable source, since the three field flavours derive
    /// their ids differently and two of them are not reproducible outside their owning `Ui`.
    /// The id registry is filled unconditionally (the Hangul keyboard opens from a right-click,
    /// which does not focus the field); `focused_text_input` is still written only for the field
    /// that actually holds focus. The focused field also becomes the sticky Hangul insert target
    /// (`hangul_target`), which — unlike `focused_text_input` — is NOT cleared each frame, so the
    /// open panel keeps inserting here after a panel-button click steals focus off the `TextEdit`.
    pub(super) fn note_focused_bubble_text_input(
        &mut self,
        ctx: &egui::Context,
        bid: i64,
        field: BubbleTextField,
        response: &egui::Response,
    ) {
        self.bubble_runtime
            .bubble_text_edit_ids
            .insert((bid, field), response.id);
        if !response.has_focus() {
            return;
        }
        let char_range = text_edit_char_range(ctx, response.id);
        let has_selection = char_range.as_ref().is_some_and(|range| !range.is_empty());
        self.bubble_runtime.focused_text_input = Some(FocusedBubbleTextInput {
            bid,
            field,
            has_selection,
            text_edit_id: response.id,
            char_range,
        });
        // Re-point the sticky Hangul insert target at whatever field currently holds focus, so an
        // open panel follows the caret instead of the field it was opened on.
        self.bubble_runtime.hangul_target = Some(HangulInsertTarget {
            bid,
            field,
            text_edit_id: response.id,
        });
    }

    fn paste_into_focused_bubble_or_create_shortcut(
        &mut self,
        project: &ProjectData,
        pointer_pos: Option<Pos2>,
        now_s: f64,
    ) -> bool {
        self.paste_copied_whole_bubble_into_focused_or_create(project, pointer_pos, now_s)
    }

    pub(super) fn capture_clipboard_events(&mut self, project: &ProjectData, ctx: &egui::Context) {
        let keyboard_input_active = ctx.egui_wants_keyboard_input();
        // Inspect events by reference inside the input closure and copy out only the few
        // clipboard variants we act on (Copy/Cut and the small paste payload), instead of
        // cloning the whole per-frame events vector (key/pointer/text events included).
        let clipboard_events: Vec<ClipboardEvent> = ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|ev| match ev {
                    egui::Event::Copy => Some(ClipboardEvent::Copy),
                    egui::Event::Cut => Some(ClipboardEvent::Cut),
                    egui::Event::Paste(text) => Some(ClipboardEvent::Paste(text.clone())),
                    _ => None,
                })
                .collect()
        });
        for ev in clipboard_events {
            match ev {
                ClipboardEvent::Copy => {
                    // Cloned out of the runtime so the `&mut self` copy call below is free of the
                    // borrow; the struct is small (two ids, a flag and an optional range).
                    if let Some(focused) = self.bubble_runtime.focused_text_input.clone() {
                        if focused.has_selection {
                            continue;
                        }
                        if !self.copy_focused_text_input_shortcut(ctx, &focused) {
                            runtime_log::log_warn(format!(
                                "[canvas::bubble_runtime] failed to copy focused bubble text; bubble_id={}",
                                focused.bid
                            ));
                        }
                        continue;
                    }
                    if keyboard_input_active {
                        continue;
                    }
                    if !self.copy_from_focused_bubble_shortcut(project)
                        && self.bubble_runtime.selected_bubble.is_some()
                    {
                        runtime_log::log_warn(
                            "[canvas::bubble_runtime] failed to copy focused bubble payload",
                        );
                    }
                }
                ClipboardEvent::Cut => {
                    if self.bubble_runtime.focused_text_input.is_some() || keyboard_input_active {
                        continue;
                    }
                    if !self.cut_focused_bubble_shortcut(project)
                        && self.bubble_runtime.selected_bubble.is_some()
                    {
                        runtime_log::log_warn(
                            "[canvas::bubble_runtime] failed to cut focused bubble payload",
                        );
                    }
                }
                ClipboardEvent::Paste(mut text) => {
                    text = sanitize_clipboard_text(&text);
                    if let Some(pending) = self.bubble_runtime.pending_bubble_paste.take() {
                        let now_s = ctx.input(|i| i.time);
                        self.apply_paste_text(pending.bid, pending.field, text, now_s);
                        continue;
                    }
                    if self.bubble_runtime.focused_text_input.is_some() || keyboard_input_active {
                        continue;
                    }
                    if !self.editable {
                        continue;
                    }
                    let now_s = ctx.input(|i| i.time);
                    if !self.paste_into_focused_bubble_or_create_shortcut(
                        project,
                        ctx.pointer_latest_pos(),
                        now_s,
                    ) {
                        runtime_log::log_warn(
                            "[canvas::bubble_runtime] failed to paste copied bubble into focused bubble or create a new one",
                        );
                    }
                }
            }
        }
    }

    pub(super) fn request_paste_from_clipboard(
        &mut self,
        ctx: &egui::Context,
        bid: i64,
        field: BubbleTextField,
    ) {
        self.bubble_runtime.pending_bubble_paste = Some(PendingBubblePaste { bid, field });
        ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaste);
    }

    fn apply_paste_text(&mut self, bid: i64, field: BubbleTextField, text: String, now_s: f64) {
        let Some(bubble) = self.bubble_runtime.runtime_bubbles.get_mut(&bid) else {
            return;
        };
        let changed = match field {
            BubbleTextField::Original => {
                if bubble.original_text == text {
                    false
                } else {
                    bubble.original_text = text;
                    true
                }
            }
            BubbleTextField::Translation => {
                if bubble.text == text {
                    false
                } else {
                    bubble.text = text;
                    true
                }
            }
        };
        if !changed {
            return;
        }
        bubble.mounted = true;
        self.schedule_text_upsert(bid, now_s);
        self.commit_text_upsert_now(bid);
    }

    /// Returns a copy of one runtime bubble text field, or `None` when the bubble is gone.
    pub(super) fn runtime_bubble_field_text(
        &self,
        bid: i64,
        field: BubbleTextField,
    ) -> Option<String> {
        let bubble = self.bubble_runtime.runtime_bubbles.get(&bid)?;
        Some(match field {
            BubbleTextField::Original => bubble.original_text.clone(),
            BubbleTextField::Translation => bubble.text.clone(),
        })
    }

    /// Opens the floating Hangul keyboard and seeds its sticky insert target from `bid` / `field`.
    ///
    /// Opening no longer BINDS the panel to a field: it only sets `hangul_keyboard` (widget state)
    /// and points the sticky `hangul_target` at the right-clicked field so the panel works before
    /// the user focuses anything. A right-click does not focus an egui `TextEdit`, so the field's
    /// `TextEdit` id is resolved from the per-frame `bubble_text_edit_ids` registry (falling back
    /// to `focused_text_input` when it matches). If the field was not drawn this frame, the panel
    /// still opens with `hangul_target = None` (the red warning explains why) and a warning is
    /// logged. When a target resolves, the widget is pre-latched from the syllable immediately
    /// before that field's caret (via [`hangul_seed_at_caret`]), which presets its placement to
    /// replace-previous.
    pub(super) fn open_hangul_keyboard_session(
        &mut self,
        ctx: &egui::Context,
        bid: i64,
        field: BubbleTextField,
    ) {
        let mut state = HangulKeyboardState::default();
        // Resolve the target field's TextEdit id: registry first (covers the right-click-without-
        // focus case), then the focus tracker when it happens to match.
        let text_edit_id = self
            .bubble_runtime
            .bubble_text_edit_ids
            .get(&(bid, field))
            .copied()
            .or_else(|| {
                self.bubble_runtime
                    .focused_text_input
                    .as_ref()
                    .filter(|focused| focused.bid == bid && focused.field == field)
                    .map(|focused| focused.text_edit_id)
            });
        match text_edit_id {
            Some(text_edit_id) => {
                self.bubble_runtime.hangul_target = Some(HangulInsertTarget {
                    bid,
                    field,
                    text_edit_id,
                });
                // Pre-latch the widget from the syllable before the caret, as a convenience. The
                // caret comes from the focus tracker (if it matches), else egui's stored cursor,
                // else end-of-text — only used to find that one char; the range is discarded.
                if let Some(text) = self.runtime_bubble_field_text(bid, field) {
                    let char_count = text.chars().count();
                    let caret = self
                        .bubble_runtime
                        .focused_text_input
                        .as_ref()
                        .filter(|focused| focused.bid == bid && focused.field == field)
                        .and_then(|focused| focused.char_range.clone())
                        .or_else(|| text_edit_char_range(ctx, text_edit_id))
                        .map_or(char_count..char_count, |range| {
                            clamp_char_range(&text, &range)
                        });
                    if let Some((syllable, _range)) = hangul_seed_at_caret(&text, &caret) {
                        // `load_syllable` returns whether a syllable was pre-latched; opening does
                        // not depend on that outcome, only on its side effect (placement default).
                        let _ = state.load_syllable(syllable);
                    }
                }
            }
            None => {
                // The field is not on screen this frame (collapsed/read-only layout), so there is
                // no widget id to insert through yet. Open anyway with no target: the panel shows
                // the red warning until an insert-eligible field is focused.
                self.bubble_runtime.hangul_target = None;
                runtime_log::log_warn(format!(
                    "[canvas::bubble_runtime] Hangul keyboard opened without a target: text field was not drawn this frame; bubble_id={bid}; field={field:?}"
                ));
            }
        }
        self.bubble_runtime.hangul_keyboard = Some(state);
        ctx.request_repaint();
    }

    /// Splices one Hangul keyboard insert into `target`'s field, computing the range LIVE.
    ///
    /// The replace-previous decision is not stored — it is recomputed here from the CURRENT caret,
    /// so there is no range that can go stale under the panel (an OCR/MT result rewriting the
    /// field between opening and inserting simply changes where the live caret sits). The live
    /// caret/selection comes from the focus tracker when it still matches `target`, otherwise from
    /// egui's stored cursor for `target.text_edit_id`, otherwise end-of-text; it is clamped, and
    /// [`hangul_insert_splice_range`] turns it into the splice range (see there for the mode rules).
    ///
    /// The runtime text is written through the same `schedule_text_upsert` +
    /// `commit_text_upsert_now` pair as `apply_paste_text`; unlike that path it also stages a
    /// bubble-history snapshot first (`capture_bubble_history_before_mutation`), so one insert is
    /// one entry in the canvas bubble history. Afterwards the caret is restored and focus handed
    /// back through `target.text_edit_id`.
    ///
    /// Returns `false`, with the cause logged, when the bubble vanished or the splice could not be
    /// computed; the caller then drops the stale target (but keeps the panel open).
    pub(super) fn apply_hangul_keyboard_insert(
        &mut self,
        ctx: &egui::Context,
        target: HangulInsertTarget,
        insert: &str,
        replace_previous: bool,
        now_s: f64,
    ) -> bool {
        let Some(text) = self.runtime_bubble_field_text(target.bid, target.field) else {
            runtime_log::log_warn(format!(
                "[canvas::bubble_runtime] Hangul keyboard insert dropped: runtime bubble is missing; bubble_id={}",
                target.bid
            ));
            return false;
        };
        let char_count = text.chars().count();
        // Live caret: the focus tracker when it still matches this target, else egui's stored
        // cursor for the field, else the end of the text. Always clamped to the current text.
        let sel = self
            .bubble_runtime
            .focused_text_input
            .as_ref()
            .filter(|focused| focused.bid == target.bid && focused.field == target.field)
            .and_then(|focused| focused.char_range.clone())
            .or_else(|| text_edit_char_range(ctx, target.text_edit_id))
            .map_or(char_count..char_count, |range| {
                clamp_char_range(&text, &range)
            });
        let splice_range = hangul_insert_splice_range(&sel, replace_previous);
        let Some((spliced, new_caret)) = splice_char_range(&text, &splice_range, insert) else {
            runtime_log::log_warn(format!(
                "[canvas::bubble_runtime] Hangul keyboard insert dropped: char/byte conversion failed; bubble_id={}; field={:?}",
                target.bid, target.field
            ));
            return false;
        };
        self.capture_bubble_history_before_mutation();
        let Some(bubble) = self.bubble_runtime.runtime_bubbles.get_mut(&target.bid) else {
            // Unreachable: `runtime_bubble_field_text` above already proved the bubble exists and
            // nothing between the two lookups can remove it. Logged rather than silent, so a
            // future refactor that breaks that invariant is diagnosable. The snapshot staged just
            // above is harmless here: `finalize_pending_history` deduplicates by model revision,
            // and no mutation followed, so nothing is recorded.
            runtime_log::log_error(format!(
                "[canvas::bubble_runtime] Hangul keyboard insert dropped: runtime bubble disappeared between the read and the write; bubble_id={}; field={:?}",
                target.bid, target.field
            ));
            return false;
        };
        match target.field {
            BubbleTextField::Original => bubble.original_text = spliced,
            BubbleTextField::Translation => bubble.text = spliced,
        }
        bubble.mounted = true;
        self.schedule_text_upsert(target.bid, now_s);
        self.commit_text_upsert_now(target.bid);
        // Restore the caret and hand focus back. The field was drawn earlier this frame, so both
        // take effect on the next frame — which is why the repaint request below is mandatory.
        let mut state = egui::TextEdit::load_state(ctx, target.text_edit_id).unwrap_or_default();
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::two(
                egui::text::CCursor::new(new_caret),
                egui::text::CCursor::new(new_caret),
            )));
        state.store(ctx, target.text_edit_id);
        ctx.memory_mut(|mem| mem.request_focus(target.text_edit_id));
        ctx.request_repaint();
        true
    }

    /// Closes the Hangul keyboard and clears its target when the canvas starts syncing against a
    /// DIFFERENT project, and records the new project identity.
    ///
    /// The insert target is keyed by bubble id, and ids are per-project. A resync into another
    /// project updates every id present in BOTH projects in place through `upsert_runtime_from_bubble`
    /// and never reaches `remove_runtime_bubble` (which only evicts the target), so an open panel
    /// targeting bubble 5 would silently retarget to the new project's bubble 5. A project switch
    /// invalidates everything, so both the panel and the target are dropped. `paths.bubbles_file`
    /// is the cheapest signal that covers this: it changes exactly on a project switch and never
    /// on an edit, and this is the single per-frame entry point of the resync path.
    fn close_hangul_session_on_project_change(&mut self, project: &ProjectData) {
        let current = project.paths.bubbles_file.as_path();
        if self.bubble_runtime.synced_project_file.as_deref() == Some(current) {
            return;
        }
        self.bubble_runtime.synced_project_file = Some(current.to_path_buf());
        self.bubble_runtime.hangul_target = None;
        if self.bubble_runtime.hangul_keyboard.take().is_some() {
            runtime_log::log_info(
                "[canvas::bubble_runtime] Hangul keyboard closed: the canvas is syncing against a different project",
            );
        }
    }

    pub(super) fn sync_runtime_from_model_or_project(&mut self, project: &ProjectData) {
        self.close_hangul_session_on_project_change(project);
        if let Some(model) = self.bubble_runtime.bubbles_model.clone() {
            let mut model_bubbles: Option<(u64, Vec<Bubble>)> = None;
            let mut model_canvas: Option<(u64, SharedCanvasSettings)> = None;
            match model.lock() {
                Ok(locked) => {
                    let bubbles_revision = locked.revision();
                    if bubbles_revision != self.bubble_runtime.synced_bubbles_revision
                        || self.bubble_runtime.runtime_bubbles.is_empty()
                    {
                        model_bubbles = Some((bubbles_revision, locked.snapshot()));
                    }
                    let canvas_revision = locked.canvas_revision();
                    if canvas_revision != self.settings_runtime.synced_canvas_revision {
                        model_canvas = Some((canvas_revision, locked.canvas_snapshot()));
                    }
                }
                Err(_) => {
                    runtime_log::log_warn(
                        "[canvas::bubble_runtime] failed to lock BubblesModel during runtime sync; falling back to project bubbles",
                    );
                    self.sync_runtime_from_project_bubbles(project);
                    return;
                }
            }
            if let Some((revision, bubbles)) = model_bubbles {
                self.sync_runtime_from_bubbles(&bubbles);
                self.bubble_runtime.synced_bubbles_revision = revision;
            }
            if let Some((revision, canvas)) = model_canvas {
                self.apply_canvas_snapshot(&canvas);
                self.settings_runtime.synced_canvas_revision = revision;
            }
            return;
        }
        self.sync_runtime_from_project_bubbles(project);
    }

    /// The pull without a model: reconciles against `project.bubbles`, polled every frame, so an
    /// unchanged list (same `bubbles_stamp` as the last reconcile) is skipped.
    ///
    /// The stamp gate is only valid here, where nothing but the project list can change it. The
    /// model path is gated by the model revision instead and must not consult the stamp: a foreign
    /// write that restores exactly the list this canvas last pulled (another canvas's undo past
    /// this canvas's own flushed edit) has the old stamp but differs from the runtime.
    fn sync_runtime_from_project_bubbles(&mut self, project: &ProjectData) {
        let bubbles = project.bubbles.as_slice();
        if self.bubble_runtime.project_sync_stamp == bubbles_stamp(bubbles)
            && !self.bubble_runtime.runtime_bubbles.is_empty()
        {
            return;
        }
        self.sync_runtime_from_bubbles(bubbles);
    }

    /// Reconciles the runtime with `bubbles` bubble by bubble: a record whose fingerprint the
    /// runtime already reflects is skipped, a locally locked bubble's change or removal is
    /// deferred, everything else is upserted or removed. Records the list's stamp for
    /// [`Self::sync_runtime_from_project_bubbles`].
    fn sync_runtime_from_bubbles(&mut self, bubbles: &[Bubble]) {
        let stamp = bubbles_stamp(bubbles);
        let mut seen = HashSet::with_capacity(bubbles.len());
        let mut next_bubble_id = 1;
        for bubble in bubbles {
            seen.insert(bubble.id);
            self.bubble_runtime
                .deferred_remote_deletes
                .remove(&bubble.id);
            next_bubble_id = next_bubble_id.max(bubble.id + 1);
            let fingerprint = bubble_fingerprint(bubble);
            if self.is_bubble_locally_locked(bubble.id) {
                let should_defer = self
                    .bubble_runtime
                    .runtime_fingerprints
                    .get(&bubble.id)
                    .copied()
                    .map(|f| f != fingerprint)
                    .unwrap_or(true);
                if should_defer {
                    self.bubble_runtime
                        .deferred_remote_bubbles
                        .insert(bubble.id, bubble.clone());
                }
                continue;
            }
            self.bubble_runtime
                .deferred_remote_bubbles
                .remove(&bubble.id);
            let unchanged = self
                .bubble_runtime
                .runtime_fingerprints
                .get(&bubble.id)
                .copied()
                .map(|f| f == fingerprint)
                .unwrap_or(false);
            if unchanged && self.bubble_runtime.runtime_bubbles.contains_key(&bubble.id) {
                continue;
            }
            self.upsert_runtime_from_bubble(bubble, fingerprint);
        }

        let removed: Vec<i64> = self
            .bubble_runtime
            .runtime_bubbles
            .keys()
            .copied()
            .filter(|id| !seen.contains(id))
            .collect();
        for bid in removed {
            if self.is_bubble_locally_locked(bid) {
                self.bubble_runtime.deferred_remote_deletes.insert(bid);
                self.bubble_runtime.deferred_remote_bubbles.remove(&bid);
                continue;
            }
            self.remove_runtime_bubble(bid);
        }

        self.bubble_runtime.next_bubble_id = next_bubble_id;
        self.bubble_runtime.project_sync_stamp = stamp;
    }

    pub(super) fn apply_deferred_remote_updates(&mut self) {
        if !self.bubble_runtime.deferred_remote_bubbles.is_empty() {
            let mut ready = Vec::new();
            for bid in self.bubble_runtime.deferred_remote_bubbles.keys().copied() {
                if !self.is_bubble_locally_locked(bid) {
                    ready.push(bid);
                }
            }
            for bid in ready {
                if let Some(bubble) = self.bubble_runtime.deferred_remote_bubbles.remove(&bid) {
                    let fingerprint = bubble_fingerprint(&bubble);
                    self.upsert_runtime_from_bubble(&bubble, fingerprint);
                }
            }
        }

        if !self.bubble_runtime.deferred_remote_deletes.is_empty() {
            let mut ready = Vec::new();
            for bid in self.bubble_runtime.deferred_remote_deletes.iter().copied() {
                if !self.is_bubble_locally_locked(bid) {
                    ready.push(bid);
                }
            }
            for bid in ready {
                self.bubble_runtime.deferred_remote_deletes.remove(&bid);
                self.remove_runtime_bubble(bid);
            }
        }
    }

    fn upsert_runtime_from_bubble(&mut self, bubble: &Bubble, fingerprint: u64) {
        let side = super::bubble_side(bubble);
        let bubble_type = self.effective_bubble_type_for_record(bubble);
        let bubble_class = self.effective_bubble_class_for_record(bubble);
        let new_u = bubble.img_u.clamp(0.0, 1.0);
        let new_v = bubble.img_v.clamp(0.0, 1.0);
        let (min_margin_u, min_margin_v) = self.bubble_min_uv_margin_for_page(bubble.img_idx);
        // For image bubbles the single red rect is the image area (the page-crop region for
        // page-crop bubbles); text bubbles use their plain `rect_coords`.
        let coords_from_record = if bubble_class == BubbleClass::Image {
            image_area_rect_from_bubble(bubble)
        } else {
            rect_coords_from_bubble(bubble)
        };
        // Image bubbles carry their own text areas; text bubbles keep this empty.
        let text_areas = parse_image_text_areas(bubble);
        // Hint bubbles carry their visibility flag in `extra`; other classes read `false` here and
        // never persist the key back (see `flush_bubble_upserts_to_model`).
        let hint_show_outside = hint_show_outside_from_extra(&bubble.extra);
        if let Some(existing) = self.bubble_runtime.runtime_bubbles.get_mut(&bubble.id) {
            let du = new_u - existing.img_u;
            let dv = new_v - existing.img_v;
            existing.img_idx = bubble.img_idx;
            existing.side = side;
            existing.bubble_class = bubble_class;
            existing.bubble_type = bubble_type;
            existing.text = bubble.text.clone();
            existing.original_text = bubble.original_text.clone();
            if let Some(coords) = coords_from_record {
                existing.rect_coords = coords.normalized();
            } else if du.abs() > f32::EPSILON || dv.abs() > f32::EPSILON {
                let rc = existing.rect_coords;
                existing.rect_coords = RectCoords {
                    p1: egui::pos2(
                        (rc.p1.x + du).clamp(0.0, 1.0),
                        (rc.p1.y + dv).clamp(0.0, 1.0),
                    ),
                    p2: egui::pos2(
                        (rc.p2.x + du).clamp(0.0, 1.0),
                        (rc.p2.y + dv).clamp(0.0, 1.0),
                    ),
                }
                .normalized();
            }
            let anchor = Self::clamp_anchor_to_rect(
                new_u,
                new_v,
                existing.rect_coords,
                min_margin_u,
                min_margin_v,
            );
            existing.img_u = anchor.x;
            existing.img_v = anchor.y;
            existing.text_areas = text_areas;
            existing.hint_show_outside = hint_show_outside;
        } else {
            let rect_coords = coords_from_record.unwrap_or_else(|| {
                self.default_rect_coords_for_page_idx(bubble.img_idx, new_u, new_v)
            });
            let rect_coords = rect_coords.normalized();
            let anchor =
                Self::clamp_anchor_to_rect(new_u, new_v, rect_coords, min_margin_u, min_margin_v);
            self.bubble_runtime.runtime_bubbles.insert(
                bubble.id,
                RuntimeBubble {
                    id: bubble.id,
                    img_idx: bubble.img_idx,
                    img_u: anchor.x,
                    img_v: anchor.y,
                    side,
                    bubble_class,
                    bubble_type,
                    text: bubble.text.clone(),
                    original_text: bubble.original_text.clone(),
                    rect_coords,
                    anchor_y: 0.0,
                    max_width_px: self.state.bubble_min_width,
                    height_px: 80.0,
                    line_x: 0.0,
                    mounted: false,
                    text_areas,
                    image_block_rects: Vec::new(),
                    hint_show_outside,
                },
            );
        }
        self.bubble_runtime
            .runtime_fingerprints
            .insert(bubble.id, fingerprint);
    }

    /// True when `bubble` must not appear on THIS canvas at all.
    ///
    /// This is the single hidden-hint gate: a [`BubbleClass::Hint`] whose per-bubble
    /// `hint_show_outside` flag is off is invisible outside the translation tab (`editable ==
    /// false`, i.e. cleaning and typing). "Invisible" means more than "not painted": such a bubble
    /// must not be bucketed, hit-tested, focusable, or counted for layout, otherwise it betrays its
    /// own existence (e.g. by reserving an aside gutter on an otherwise bubble-free page).
    ///
    /// EVERY scan of `runtime_bubbles` that feeds drawing, hit-testing, or layout must consult this
    /// predicate — see the contract note in `crates/ms-canvas/src/MODULE_README.md`.
    pub(super) fn is_runtime_bubble_hidden(&self, bubble: &RuntimeBubble) -> bool {
        bubble.bubble_class == BubbleClass::Hint && !self.editable && !bubble.hint_show_outside
    }

    /// Buckets every runtime bubble on `page_idx` into the four aside/on-top columns in one pass.
    ///
    /// Each column is ordered by vertical anchor, then horizontal anchor, then bubble id (for a
    /// stable order), with read-only image-area splitting: a read-only image bubble contributes one
    /// item per text area routed to the side of that area's own anchor, while text bubbles and
    /// editable image bubbles contribute one item (`area_idx = None`). This is the single full scan
    /// of the page's runtime bubbles per frame; callers read the column they need via
    /// [`PageBubbleBuckets::bucket`].
    pub(super) fn page_bubbles_bucketed(&self, page_idx: usize) -> PageBubbleBuckets {
        let mut acc = PageBubbleBucketAccumulator::default();
        for b in self.bubble_runtime.runtime_bubbles.values() {
            if b.img_idx != page_idx {
                continue;
            }
            // Hint visibility gate (shared predicate). This function is the SOLE bubble-column
            // scanner (see `MODULE_README.md`), so one skip removes the bubble from both aside
            // columns, from both on-top columns, and from focus hit-testing.
            if self.is_runtime_bubble_hidden(b) {
                continue;
            }
            let displayed_type = self.displayed_bubble_type_for_runtime(b);
            if !self.editable && b.bubble_class == BubbleClass::Image && !b.text_areas.is_empty() {
                // Read-only image bubble: split into one item per text area, routed to the side of
                // that area's own anchor.
                for (idx, area) in b.text_areas.iter().enumerate() {
                    let area_side = if area.anchor.x < 0.5 {
                        Side::Left
                    } else {
                        Side::Right
                    };
                    acc.push(
                        displayed_type,
                        area_side,
                        (
                            AsideItem {
                                bid: b.id,
                                area_idx: Some(idx),
                            },
                            area.anchor.y,
                            area.anchor.x,
                            b.id,
                        ),
                    );
                }
            } else {
                acc.push(
                    displayed_type,
                    b.side,
                    (
                        AsideItem {
                            bid: b.id,
                            area_idx: None,
                        },
                        b.img_v,
                        b.img_u,
                        b.id,
                    ),
                );
            }
        }
        acc.finish()
    }

    pub(super) fn apply_pending_actions(&mut self, ctx: &egui::Context, project: &ProjectData, hooks: &mut dyn CanvasHooks) {
        let mut pending_translate: Vec<i64> =
            self.bubble_runtime.pending_translate.drain().collect();
        pending_translate.sort_unstable();
        for bid in pending_translate {
            hooks.on_bubble_action(BubbleAction::Translate, bid);
        }

        // Before the deletes: a merge refuses while either bubble is queued for deletion.
        self.drain_pending_merge(ctx, project, hooks);

        if !self.bubble_runtime.pending_delete.is_empty()
            && self.bubble_runtime.bubbles_model.is_some()
        {
            self.capture_bubble_history_before_mutation();
        }

        let mut pending_delete: Vec<i64> = self.bubble_runtime.pending_delete.drain().collect();
        pending_delete.sort_unstable();
        for bid in pending_delete {
            if let Some(model) = &self.bubble_runtime.bubbles_model {
                let delete_result = match model.lock() {
                    Ok(mut locked) => {
                        let result = locked.delete(bid);
                        if result.is_ok() {
                            self.bubble_runtime.synced_bubbles_revision = locked.revision();
                        }
                        result
                    }
                    Err(_) => {
                        runtime_log::log_warn(format!(
                            "[canvas::bubble_runtime] failed to lock BubblesModel for delete; bubble_id={bid}"
                        ));
                        self.bubble_runtime.pending_delete.insert(bid);
                        continue;
                    }
                };
                if let Err(err) = delete_result {
                    runtime_log::log_error(format!(
                        "[canvas::bubble_runtime] failed to delete bubble from model; bubble_id={bid}; error={err:#}"
                    ));
                    self.bubble_runtime.pending_delete.insert(bid);
                    continue;
                }
            }
            self.remove_runtime_bubble(bid);
            hooks.on_bubble_action(BubbleAction::Delete, bid);
        }
    }

    pub(super) fn schedule_text_upsert(&mut self, bid: i64, now_s: f64) {
        self.bubble_runtime.pending_text_upsert.insert(bid, now_s);
    }

    pub(super) fn commit_text_upsert_now(&mut self, bid: i64) {
        self.bubble_runtime.pending_text_upsert.remove(&bid);
        self.bubble_runtime.pending_upsert.insert(bid);
    }

    pub(super) fn promote_debounced_text_upserts(&mut self, now_s: f64) {
        if self.bubble_runtime.pending_text_upsert.is_empty() {
            return;
        }
        let ready: Vec<i64> = self
            .bubble_runtime
            .pending_text_upsert
            .iter()
            .filter_map(|(bid, changed_at)| {
                if now_s - *changed_at >= TEXT_UPSERT_DEBOUNCE_SECS {
                    Some(*bid)
                } else {
                    None
                }
            })
            .collect();
        for bid in ready {
            self.commit_text_upsert_now(bid);
        }
    }

    pub(super) fn flush_bubble_upserts_to_model(&mut self, project: &ProjectData) {
        self.flush_bubble_upserts(project, UpsertFlushScope::Regular);
    }

    /// Whether `scope` holds `bid` back from this flush: the regular per-frame flush skips every
    /// locally locked bubble (focused, debounced text, pending paste); a full flush only a bubble
    /// with a pending paste.
    fn upsert_held_back(&self, bid: i64, scope: UpsertFlushScope) -> bool {
        match scope {
            UpsertFlushScope::Regular => self.is_bubble_locally_locked(bid),
            UpsertFlushScope::Everything => self.bubble_runtime.pending_bubble_paste.is_some_and(|pending| pending.bid == bid),
            UpsertFlushScope::HistoryCommit => {
                self.bubble_runtime.pending_bubble_paste.is_some_and(|pending| pending.bid == bid)
                    || self.bubble_runtime.positional_drag_bubble_ids().any(|dragged| dragged == bid)
            }
        }
    }

    /// The pending-upsert flush shared by [`Self::flush_bubble_upserts_to_model`] and
    /// [`Self::flush_all_bubble_edits_now`]; `scope` only decides which locked bubbles wait.
    fn flush_bubble_upserts(&mut self, project: &ProjectData, scope: UpsertFlushScope) {
        let Some(model) = self.bubble_runtime.bubbles_model.as_ref().map(Arc::clone) else {
            return;
        };
        if self.bubble_runtime.pending_upsert.is_empty() {
            return;
        }
        // Debounce positional model writes during a continuous drag/resize: the runtime bubble
        // already follows the pointer this frame (visual state is live), but committing every frame
        // would run `create_or_replace` -> `Arc::make_mut` (full Vec deep clone) + a save snapshot
        // per frame. The pending ids stay queued; the gesture-end handlers re-insert the dragged id
        // into `pending_upsert`, so the final position is committed on release. Text upserts use
        // their own time-based debounce and do not overlap a drag in practice.
        // The history commit writes around the drag instead: `upsert_held_back` keeps only the
        // dragged bubble, since the history step that follows cancels the gesture anyway.
        if scope != UpsertFlushScope::HistoryCommit && self.bubble_runtime.positional_drag_gesture_active() {
            return;
        }
        let mut pending: Vec<i64> = self.bubble_runtime.pending_upsert.iter().copied().collect();
        pending.sort_unstable();
        let will_flush = pending.iter().any(|bid| {
            !self.upsert_held_back(*bid, scope)
                && self.bubble_runtime.runtime_bubbles.contains_key(bid)
        });
        if !will_flush {
            return;
        }
        self.capture_bubble_history_before_mutation();
        let Ok(mut locked) = model.lock() else {
            runtime_log::log_warn(
                "[canvas::bubble_runtime] failed to lock BubblesModel for pending upsert flush",
            );
            return;
        };
        // Whether this canvas has pulled every model change so far. A full flush can run on a canvas
        // that is not drawn (another tab is active) while other canvases moved the model on; adopting
        // the post-write revision then would make its next draw skip the pull and keep stale copies.
        let in_sync_before = locked.revision() == self.bubble_runtime.synced_bubbles_revision;
        let mut had_success = false;
        for bid in pending {
            if self.upsert_held_back(bid, scope) {
                continue;
            }
            let Some(rt) = self.bubble_runtime.runtime_bubbles.get(&bid) else {
                self.bubble_runtime.pending_upsert.remove(&bid);
                continue;
            };
            // Read only this bubble's `extra` from the model by id (no full snapshot clone);
            // fall back to the loaded project bubble when the model has not seen this id yet.
            let extra = locked.extra_of(bid).cloned().or_else(|| {
                project
                    .bubbles
                    .iter()
                    .find(|b| b.id == bid)
                    .map(|b| b.extra.clone())
            });
            let rec = runtime_bubble_record(rt, extra.unwrap_or_default());
            let fingerprint = bubble_fingerprint(&rec);
            match locked.create_or_replace(rec) {
                Ok(()) => {
                    had_success = true;
                    self.bubble_runtime.note_model_write(bid, fingerprint);
                    self.bubble_runtime.pending_text_upsert.remove(&bid);
                    self.bubble_runtime.pending_upsert.remove(&bid);
                }
                Err(err) => runtime_log::log_error(format!(
                    "[canvas::bubble_runtime] failed to flush bubble upsert; bubble_id={bid}; error={err:#}"
                )),
            }
        }
        // The regular flush runs right after its draw's pull and adopts the revision as before; a
        // full flush adopts it only when every change up to its own writes was already pulled.
        let adopt_revision = match scope {
            UpsertFlushScope::Regular => true,
            UpsertFlushScope::Everything | UpsertFlushScope::HistoryCommit => in_sync_before,
        };
        if had_success && adopt_revision {
            self.bubble_runtime.synced_bubbles_revision = locked.revision();
        }
    }

    pub(super) fn create_bubble_from_canvas_context_menu(
        &mut self,
        ctx: &egui::Context,
        project: &ProjectData,
        paste_target: Option<BubbleCopyPasteTarget>,
    ) -> bool {
        let Some(target) = self.bubble_runtime.canvas_context_menu_target else {
            return false;
        };
        let Some(page_rect) = self
            .scene
            .page_rects
            .get(target.page_idx)
            .copied()
            .filter(|rect| rect.is_positive())
        else {
            return false;
        };
        let scene_pos = egui::pos2(
            page_rect.left() + page_rect.width() * target.page_uv.x.clamp(0.0, 1.0),
            page_rect.top() + page_rect.height() * target.page_uv.y.clamp(0.0, 1.0),
        );
        let new_bid = self.create_bubble_at(target.page_idx, page_rect, scene_pos);
        if let Some(field) = paste_target.and_then(BubbleCopyPasteTarget::as_text_field) {
            self.request_paste_from_clipboard(ctx, new_bid, field);
        } else if paste_target == Some(BubbleCopyPasteTarget::WholeBubble)
            && !self.paste_copied_whole_bubble_into_bid(project, new_bid, ctx.input(|i| i.time))
        {
            runtime_log::log_warn(format!(
                "[canvas::bubble_runtime] failed to apply copied bubble payload to new bubble from context menu; bubble_id={new_bid}"
            ));
        }
        true
    }

    pub fn create_image_bubble_from_canvas_context_menu(
        &mut self,
        ctx: &egui::Context,
        _project: &ProjectData,
    ) -> bool {
        let Some(target) = self.bubble_runtime.canvas_context_menu_target else {
            return false;
        };
        let Some(page_rect) = self
            .scene
            .page_rects
            .get(target.page_idx)
            .copied()
            .filter(|rect| rect.is_positive())
        else {
            return false;
        };
        let scene_pos = egui::pos2(
            page_rect.left() + page_rect.width() * target.page_uv.x.clamp(0.0, 1.0),
            page_rect.top() + page_rect.height() * target.page_uv.y.clamp(0.0, 1.0),
        );
        self.create_image_bubble_at_scene_pos(ctx, scene_pos)
            .is_some()
    }

    pub fn create_image_bubble_at_pointer_shortcut(
        &mut self,
        ctx: &egui::Context,
        pointer_pos: Pos2,
    ) -> bool {
        self.create_image_bubble_at_scene_pos(ctx, pointer_pos)
            .is_some()
    }

    pub fn create_image_bubble_at_scene_pos(
        &mut self,
        ctx: &egui::Context,
        scene_pos: Pos2,
    ) -> Option<i64> {
        if !self.editable {
            return None;
        }
        let (page_idx, page_rect) = self
            .scene
            .page_rects
            .iter()
            .enumerate()
            .find_map(|(idx, rect)| rect.contains(scene_pos).then_some((idx, *rect)))?;
        let new_bid = self.create_bubble_at(page_idx, page_rect, scene_pos);
        self.promote_bubble_to_external_image(ctx, new_bid);
        Some(new_bid)
    }

    fn promote_bubble_to_external_image(&mut self, ctx: &egui::Context, bid: i64) {
        if let Some(rt) = self.bubble_runtime.runtime_bubbles.get_mut(&bid) {
            rt.bubble_class = BubbleClass::Image;
            rt.bubble_type = BubbleType::Aside;
            rt.text.clear();
            rt.original_text.clear();
            // Start with a single small text-area box around the bubble anchor (a sub-box of the
            // red image area, not covering it).
            let anchor = egui::pos2(rt.img_u, rt.img_v);
            rt.text_areas = vec![ImageTextArea {
                area_rect: default_text_area_box(rt.rect_coords, anchor),
                anchor,
                original: String::new(),
                description: String::new(),
                translation: String::new(),
            }];
        }
        let mut extra = Map::new();
        extra.insert(
            "image_source_type".to_string(),
            Value::String("external".to_string()),
        );
        extra.insert("description".to_string(), Value::String(String::new()));
        if let Some(rt) = self.bubble_runtime.runtime_bubbles.get(&bid) {
            upsert_rect_coords_into_extra(&mut extra, rt.rect_coords);
            extra.insert(
                "text_areas".to_string(),
                serialize_image_text_areas(&rt.text_areas),
            );
            if let Some(model) = self.bubble_runtime.bubbles_model.as_ref().map(Arc::clone) {
                let rec = Bubble {
                    id: rt.id,
                    img_idx: rt.img_idx,
                    img_u: rt.img_u,
                    img_v: rt.img_v,
                    side: Some(side_to_string(rt.side)),
                    bubble_class: Some(rt.bubble_class.as_str().to_string()),
                    bubble_type: Some(rt.bubble_type.as_str().to_string()),
                    text: rt.text.clone(),
                    original_text: rt.original_text.clone(),
                    extra,
                };
                let fingerprint = bubble_fingerprint(&rec);
                if let Ok(mut locked) = model.lock()
                    && locked.create_or_replace(rec).is_ok()
                {
                    self.bubble_runtime.synced_bubbles_revision = locked.revision();
                    self.bubble_runtime.note_model_write(bid, fingerprint);
                    self.bubble_runtime.pending_upsert.remove(&bid);
                }
            }
        }
        self.bubble_runtime.pending_upsert.insert(bid);
        self.bubble_runtime.selected_bubble = Some(bid);
        self.bubble_runtime.canvas_context_menu_target = None;
        ctx.request_repaint();
    }

    /// Creates a hint bubble at `pointer_pos` and selects it; returns whether one was created.
    ///
    /// A no-op returning `false` when the canvas is read-only or when the pointer is not over a
    /// page. Bound to the rebindable `H` hotkey of the translation tab.
    pub fn create_hint_bubble_at_pointer_shortcut(
        &mut self,
        ctx: &egui::Context,
        pointer_pos: Pos2,
    ) -> bool {
        if !self.editable {
            return false;
        }
        let Some((page_idx, page_rect)) = self
            .scene
            .page_rects
            .iter()
            .enumerate()
            .find_map(|(idx, rect)| rect.contains(pointer_pos).then_some((idx, *rect)))
        else {
            return false;
        };
        let new_bid = self.create_bubble_at(page_idx, page_rect, pointer_pos);
        self.promote_bubble_to_hint(ctx, new_bid);
        true
    }

    /// Turns the runtime bubble `bid` into a [`BubbleClass::Hint`] and seeds its visibility flag.
    ///
    /// Pins `bubble_type` to [`BubbleType::Aside`] (a hint is never an on-top bubble) and seeds
    /// `hint_show_outside` from the user-level `CanvasState::hint_show_outside_default`. The text
    /// fields are left untouched: `Bubble.text` is the hint's single canonical line. Persistence
    /// goes through the ordinary `pending_upsert` -> `flush_bubble_upserts_to_model` path, which
    /// owns writing `extra["hint_show_outside_translation"]`.
    fn promote_bubble_to_hint(&mut self, ctx: &egui::Context, bid: i64) {
        let show_outside = self.state.hint_show_outside_default;
        if let Some(rt) = self.bubble_runtime.runtime_bubbles.get_mut(&bid) {
            rt.bubble_class = BubbleClass::Hint;
            rt.bubble_type = BubbleType::Aside;
            rt.hint_show_outside = show_outside;
            rt.mounted = false;
        }
        self.bubble_runtime.pending_upsert.insert(bid);
        self.bubble_runtime.selected_bubble = Some(bid);
        self.bubble_runtime.canvas_context_menu_target = None;
        ctx.request_repaint();
    }

    fn create_bubble_at(&mut self, page_idx: usize, page_rect: Rect, scene_pos: Pos2) -> i64 {
        let side = if scene_pos.x < page_rect.center().x {
            Side::Left
        } else {
            Side::Right
        };
        let uv = Self::uv_from_scene(page_rect, scene_pos);
        let id = self.bubble_runtime.next_bubble_id;
        self.bubble_runtime.next_bubble_id += 1;

        self.bubble_runtime.runtime_bubbles.insert(
            id,
            RuntimeBubble {
                id,
                img_idx: page_idx,
                img_u: uv.x,
                img_v: uv.y,
                side,
                bubble_class: BubbleClass::Text,
                bubble_type: BubbleType::Default,
                text: String::new(),
                original_text: String::new(),
                rect_coords: self.default_rect_coords_for_page(page_idx, page_rect, uv.x, uv.y),
                anchor_y: scene_pos.y,
                max_width_px: self.state.bubble_min_width,
                height_px: 80.0,
                line_x: 0.0,
                mounted: false,
                text_areas: Vec::new(),
                image_block_rects: Vec::new(),
                // Only meaningful for hint bubbles; a freshly created bubble is a text bubble.
                hint_show_outside: false,
            },
        );
        self.bubble_runtime.pending_upsert.insert(id);
        self.bubble_runtime.selected_bubble = Some(id);
        id
    }

    pub(super) fn place_or_move_bubble(
        &mut self,
        bid: i64,
        page_idx: usize,
        page_rect: Rect,
        scene_pos: Pos2,
    ) {
        let side = if scene_pos.x < page_rect.center().x {
            Side::Left
        } else {
            Side::Right
        };
        let uv = Self::uv_from_scene(page_rect, scene_pos);
        if let Some(b) = self.bubble_runtime.runtime_bubbles.get_mut(&bid) {
            b.img_idx = page_idx;
            b.side = side;
        }
        self.move_bubble_anchor(bid, uv.x, uv.y, true);
        if let Some(b) = self.bubble_runtime.runtime_bubbles.get_mut(&bid) {
            b.side = side;
        }
    }

    pub(super) fn remove_runtime_bubble(&mut self, bid: i64) {
        self.bubble_runtime.runtime_bubbles.remove(&bid);
        self.bubble_runtime.runtime_fingerprints.remove(&bid);
        self.bubble_runtime.pending_upsert.remove(&bid);
        self.bubble_runtime.pending_text_upsert.remove(&bid);
        self.bubble_runtime.focused_bubbles.remove(&bid);
        self.bubble_runtime.deferred_remote_bubbles.remove(&bid);
        self.bubble_runtime.deferred_remote_deletes.remove(&bid);
        if self
            .bubble_runtime
            .pending_bubble_paste
            .is_some_and(|pending| pending.bid == bid)
        {
            self.bubble_runtime.pending_bubble_paste = None;
        }
        // The sticky Hangul insert target may point at this bubble; a removed bubble leaves it at
        // a dead id, so it is cleared here alongside the per-bubble caches. The panel itself stays
        // OPEN (it is unbound from any field) and shows the red warning until another field is
        // focused — that is the whole point of decoupling the panel from its insertion target.
        if self
            .bubble_runtime
            .hangul_target
            .is_some_and(|target| target.bid == bid)
        {
            self.bubble_runtime.hangul_target = None;
        }
        if self.bubble_runtime.selected_bubble == Some(bid) {
            self.bubble_runtime.selected_bubble = None;
        }
        if self.bubble_runtime.move_active_bid == Some(bid) {
            self.bubble_runtime.move_active_bid = None;
        }
        if self
            .bubble_runtime
            .active_rect_handle
            .is_some_and(|(handle_bid, _)| handle_bid == bid)
        {
            self.bubble_runtime.active_rect_handle = None;
        }
        // A handle left on a removed bubble would keep `positional_drag_gesture_active` true (every
        // positional flush and merge of OTHER bubbles waits) until the pointer-up fallback, which
        // would then queue an upsert for the dead id; same rule as the rect handle above.
        if self
            .bubble_runtime
            .active_area_handle
            .is_some_and(|(handle_bid, _, _)| handle_bid == bid)
        {
            self.bubble_runtime.active_area_handle = None;
        }
        if self
            .bubble_runtime
            .aside_drag_state
            .is_some_and(|state| state.bid == bid)
        {
            self.bubble_runtime.aside_drag_state = None;
        }
        if self
            .bubble_runtime
            .on_top_drag_state
            .is_some_and(|state| state.bid == bid)
        {
            self.bubble_runtime.on_top_drag_state = None;
        }
        if self
            .bubble_runtime
            .focused_text_input
            .as_ref()
            .is_some_and(|focused| focused.bid == bid)
        {
            self.bubble_runtime.focused_text_input = None;
        }
        self.bubble_runtime
            .bubble_text_edit_ids
            .retain(|(entry_bid, _), _| *entry_bid != bid);
        self.scene.on_top_hit_rects.remove(&bid);
        // Evict per-bubble image caches so deleted ids do not leak across a session and a
        // reused bubble id cannot serve a stale fingerprint/preview from the previous bubble.
        self.image_bubble_meta_cache.remove(&bid);
        self.image_bubble_preview_cache.remove(&bid);
    }
}

/// The model record of runtime bubble `rt` over `extra` (the record's current `extra`, whose
/// unknown keys survive): geometry, class, type and texts come from the runtime, `rect_coords`
/// is written from it, an image bubble's areas are serialized with area 0 mirrored to the legacy
/// text fields and `extra.description` (and a page crop's `crop_rect` set to the red rect), and a
/// hint's class-owned key is written or dropped. The one serialization of a runtime bubble,
/// shared by the flush and `CanvasView::patch_bubble_extra_fields`.
fn runtime_bubble_record(rt: &RuntimeBubble, mut extra: Map<String, Value>) -> Bubble {
    upsert_rect_coords_into_extra(&mut extra, rt.rect_coords);
    // For image bubbles persist all text areas; area 0's text is mirrored to the legacy
    // record fields (and extra.description) so it stays the single canonical primary.
    let (record_text, record_original) =
        if rt.bubble_class == BubbleClass::Image && !rt.text_areas.is_empty() {
            extra.insert(
                "text_areas".to_string(),
                serialize_image_text_areas(&rt.text_areas),
            );
            // The image area rect (red) lives in `rect_coords`; for page-crop bubbles keep the
            // crop region equal to it so the loader/preview crop matches the canvas red rect.
            if extra
                .get("image_source_type")
                .and_then(Value::as_str)
                .unwrap_or("external")
                == "page_crop"
            {
                let coords = rt.rect_coords.normalized();
                extra.insert(
                    "crop_rect".to_string(),
                    Value::Array(vec![
                        Value::from(f64::from(coords.p1.x)),
                        Value::from(f64::from(coords.p1.y)),
                        Value::from(f64::from(coords.p2.x)),
                        Value::from(f64::from(coords.p2.y)),
                    ]),
                );
            }
            // SAFETY (index): this arm is only entered when `!rt.text_areas.is_empty()`
            // (the `if` guard above), so index 0 is always in bounds.
            let first = &rt.text_areas[0];
            extra.insert(
                "description".to_string(),
                Value::String(first.description.clone()),
            );
            (first.translation.clone(), first.original.clone())
        } else {
            (rt.text.clone(), rt.original_text.clone())
        };
    // Hint bubbles own one extra key. Written into the EXISTING map (never a fresh one) so
    // unknown keys of the record survive, exactly like the image branch above. The key is
    // CLASS-OWNED, so it is dropped again as soon as the bubble stops being a hint: that
    // keeps a hint -> text -> hint round trip deterministic (the second conversion re-seeds
    // from the current default instead of resurrecting a stale per-bubble value) and stops
    // a plain text bubble from carrying a meaningless flag through save/load.
    if rt.bubble_class == BubbleClass::Hint {
        extra.insert(
            "hint_show_outside_translation".to_string(),
            Value::Bool(rt.hint_show_outside),
        );
    } else {
        extra.remove("hint_show_outside_translation");
    }
    Bubble {
        id: rt.id,
        img_idx: rt.img_idx,
        img_u: rt.img_u,
        img_v: rt.img_v,
        side: Some(side_to_string(rt.side)),
        bubble_class: Some(rt.bubble_class.as_str().to_string()),
        bubble_type: Some(rt.bubble_type.as_str().to_string()),
        text: record_text,
        original_text: record_original,
        extra,
    }
}

/// Which locally locked bubbles a pending-upsert flush holds back (`upsert_held_back`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpsertFlushScope {
    /// The per-frame flush: focused, debounced-text and pending-paste bubbles wait.
    Regular,
    /// A persistence point (`flush_all_bubble_edits_now`): only a pending paste waits.
    Everything,
    /// The commit before an undo / redo (`commit_pending_bubble_edits_before_history`): a pending
    /// paste and the bubbles a running drag moves wait; a drag does not stop the other writes.
    HistoryCommit,
}

/// Which way a user-requested bubble history step goes (`run_bubble_history_step`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BubbleHistoryStep {
    Undo,
    Redo,
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::types::{BubbleClass, BubbleType, ImageTextArea, RectCoords};
    use ms_project::Side;

    /// Builds a minimal image runtime bubble with `area_count` text areas and inserts it into
    /// `canvas`. Each area starts empty so a translation result can be observed landing in it.
    fn insert_image_bubble_with_areas(canvas: &mut CanvasView, bubble_id: i64, area_count: usize) {
        let rect = RectCoords {
            p1: egui::pos2(0.1, 0.1),
            p2: egui::pos2(0.5, 0.5),
        };
        let text_areas = (0..area_count)
            .map(|_| ImageTextArea {
                area_rect: rect,
                anchor: egui::pos2(0.2, 0.2),
                original: String::new(),
                description: String::new(),
                translation: String::new(),
            })
            .collect::<Vec<_>>();
        canvas.bubble_runtime.runtime_bubbles.insert(
            bubble_id,
            RuntimeBubble {
                id: bubble_id,
                img_idx: 0,
                img_u: 0.3,
                img_v: 0.3,
                side: Side::Left,
                bubble_class: BubbleClass::Image,
                bubble_type: BubbleType::Default,
                text: String::new(),
                original_text: String::new(),
                rect_coords: rect,
                anchor_y: 0.0,
                max_width_px: 200.0,
                height_px: 80.0,
                line_x: 0.0,
                mounted: false,
                text_areas,
                image_block_rects: Vec::new(),
                hint_show_outside: false,
            },
        );
    }

    #[test]
    fn single_area_image_translation_lands_in_text_areas_not_just_legacy_text() {
        // Regression: single-area image bubbles route through the legacy
        // `apply_machine_translation_result_with_original`, but image-bubble text is canonically
        // stored in `text_areas[0]`. The result must reach `text_areas[0]`, otherwise the flush
        // (which reads `text_areas[0]`) discards it.
        let mut canvas = CanvasView::default();
        insert_image_bubble_with_areas(&mut canvas, 7, 1);

        let applied = canvas.apply_machine_translation_result_with_original(
            7,
            "HELLO".to_string(),
            "Привет".to_string(),
        );

        assert!(applied);
        let rt = &canvas.bubble_runtime.runtime_bubbles[&7];
        assert_eq!(rt.text_areas.len(), 1);
        assert_eq!(rt.text_areas[0].original, "HELLO");
        assert_eq!(rt.text_areas[0].translation, "Привет");
        // Area 0 is mirrored back to the legacy fields so renderers/flush stay consistent.
        assert_eq!(rt.original_text, "HELLO");
        assert_eq!(rt.text, "Привет");
        assert!(canvas.bubble_runtime.pending_upsert.contains(&7));
    }

    #[test]
    fn multi_area_image_translation_updates_each_area_in_order() {
        let mut canvas = CanvasView::default();
        insert_image_bubble_with_areas(&mut canvas, 9, 2);

        let applied = canvas.apply_machine_translation_areas(
            9,
            vec![
                ("A".to_string(), "А".to_string()),
                ("B".to_string(), "Б".to_string()),
            ],
        );

        assert!(applied);
        let rt = &canvas.bubble_runtime.runtime_bubbles[&9];
        assert_eq!(rt.text_areas.len(), 2);
        assert_eq!(rt.text_areas[0].translation, "А");
        assert_eq!(rt.text_areas[1].original, "B");
        assert_eq!(rt.text_areas[1].translation, "Б");
        // Area 0 mirrors to the legacy fields.
        assert_eq!(rt.text, "А");
        assert_eq!(rt.original_text, "A");
    }

    #[test]
    fn image_bubble_without_text_areas_uses_legacy_text_field() {
        // An image bubble that has never been expanded keeps `text_areas` empty; the legacy path
        // must still write the plain `text`/`original_text` fields used by the flush fallback.
        let mut canvas = CanvasView::default();
        insert_image_bubble_with_areas(&mut canvas, 11, 0);

        let applied = canvas.apply_machine_translation_result_with_original(
            11,
            "SIGN".to_string(),
            "Вывеска".to_string(),
        );

        assert!(applied);
        let rt = &canvas.bubble_runtime.runtime_bubbles[&11];
        assert!(rt.text_areas.is_empty());
        assert_eq!(rt.original_text, "SIGN");
        assert_eq!(rt.text, "Вывеска");
    }

    #[test]
    fn remove_runtime_bubble_evicts_image_caches() {
        // Regression: deleting a bubble must drop its per-id image fingerprint/preview cache
        // entries, otherwise they leak for the whole session and a reused id can serve a stale
        // fingerprint/preview from the previous bubble.
        use super::super::ImageBubblePreviewCacheEntry;
        use web_time::Instant;

        let mut canvas = CanvasView::default();
        insert_image_bubble_with_areas(&mut canvas, 21, 1);
        canvas
            .image_bubble_meta_cache
            .insert(21, (Instant::now(), "len:mtime".to_string()));
        canvas.image_bubble_preview_cache.insert(
            21,
            ImageBubblePreviewCacheEntry {
                key: "len:mtime".to_string(),
                texture: None,
                size_px: [4, 4],
                error: None,
            },
        );

        canvas.remove_runtime_bubble(21);

        assert!(!canvas.image_bubble_meta_cache.contains_key(&21));
        assert!(!canvas.image_bubble_preview_cache.contains_key(&21));
        assert!(!canvas.bubble_runtime.runtime_bubbles.contains_key(&21));
    }

    /// Inserts a minimal TEXT runtime bubble whose original field holds `original`.
    fn insert_text_bubble(canvas: &mut CanvasView, bubble_id: i64, original: &str) {
        let rect = RectCoords {
            p1: egui::pos2(0.1, 0.1),
            p2: egui::pos2(0.5, 0.5),
        };
        canvas.bubble_runtime.runtime_bubbles.insert(
            bubble_id,
            RuntimeBubble {
                id: bubble_id,
                img_idx: 0,
                img_u: 0.3,
                img_v: 0.3,
                side: Side::Left,
                bubble_class: BubbleClass::Text,
                bubble_type: BubbleType::Aside,
                text: String::new(),
                original_text: original.to_string(),
                rect_coords: rect,
                anchor_y: 0.0,
                max_width_px: 200.0,
                height_px: 80.0,
                line_x: 0.0,
                mounted: false,
                text_areas: Vec::new(),
                image_block_rects: Vec::new(),
                hint_show_outside: false,
            },
        );
    }

    /// A fixed `TextEdit` id shared by the Hangul insert tests below.
    fn hangul_test_field_id() -> egui::Id {
        egui::Id::new("test_hangul_field")
    }

    /// Builds an insert target for `bid`'s ORIGINAL field on the fixed test `TextEdit` id.
    fn hangul_target(bid: i64) -> HangulInsertTarget {
        HangulInsertTarget {
            bid,
            field: BubbleTextField::Original,
            text_edit_id: hangul_test_field_id(),
        }
    }

    /// Points `focused_text_input` at `bid`'s ORIGINAL field with the given live char range, so
    /// `apply_hangul_keyboard_insert` reads that caret/selection instead of egui's stored cursor.
    fn set_focused_original_caret(
        canvas: &mut CanvasView,
        bid: i64,
        char_range: std::ops::Range<usize>,
    ) {
        let has_selection = !char_range.is_empty();
        canvas.bubble_runtime.focused_text_input = Some(FocusedBubbleTextInput {
            bid,
            field: BubbleTextField::Original,
            has_selection,
            text_edit_id: hangul_test_field_id(),
            char_range: Some(char_range),
        });
    }

    #[test]
    fn hangul_insert_splice_range_covers_append_replace_and_selection() {
        // Collapsed caret, append mode: the empty insertion point at the caret.
        assert_eq!(hangul_insert_splice_range(&(2..2), false), 2..2);
        // Collapsed caret, replace-previous with p > 0: exactly the char before the caret.
        assert_eq!(hangul_insert_splice_range(&(3..3), true), 2..3);
        // Collapsed caret at 0, replace-previous: nothing precedes it, so degrade to a plain
        // insertion at 0 rather than an out-of-range replace.
        assert_eq!(hangul_insert_splice_range(&(0..0), true), 0..0);
        // A non-empty selection is replaced in BOTH modes.
        assert_eq!(hangul_insert_splice_range(&(1..3), false), 1..3);
        assert_eq!(hangul_insert_splice_range(&(1..3), true), 1..3);
    }

    #[test]
    fn hangul_insert_appends_then_replace_previous_overwrites_prior_syllable() {
        // Multi-byte Hangul (each syllable is 3 UTF-8 bytes): an append lands one char before the
        // caret's char index, and a replace-previous overwrites exactly the one syllable before it,
        // proving the char↔byte conversion in the splice does not corrupt neighbours.
        let ctx = egui::Context::default();
        let mut canvas = CanvasView::default();
        insert_text_bubble(&mut canvas, 5, "각나");
        let target = hangul_target(5);

        // Append at the end (caret 2..2): "각나" -> "각나다".
        set_focused_original_caret(&mut canvas, 5, 2..2);
        assert!(canvas.apply_hangul_keyboard_insert(&ctx, target, "다", false, 0.0));
        assert_eq!(
            canvas
                .runtime_bubble_field_text(5, BubbleTextField::Original)
                .as_deref(),
            Some("각나다")
        );
        assert!(canvas.bubble_runtime.pending_upsert.contains(&5));

        // Replace-previous at the end (caret 3..3): overwrites only '다' -> "각나라".
        set_focused_original_caret(&mut canvas, 5, 3..3);
        assert!(canvas.apply_hangul_keyboard_insert(&ctx, target, "라", true, 0.0));
        assert_eq!(
            canvas
                .runtime_bubble_field_text(5, BubbleTextField::Original)
                .as_deref(),
            Some("각나라"),
            "replace-previous must overwrite exactly the preceding multi-byte syllable"
        );
    }

    #[test]
    fn hangul_insert_over_a_selection_replaces_the_selection() {
        // A non-empty selection is replaced regardless of the replace-previous flag.
        let ctx = egui::Context::default();
        let mut canvas = CanvasView::default();
        insert_text_bubble(&mut canvas, 5, "각나다");
        let target = hangul_target(5);

        // Select the middle char "나" (1..2) and insert with replace_previous=false.
        set_focused_original_caret(&mut canvas, 5, 1..2);
        assert!(canvas.apply_hangul_keyboard_insert(&ctx, target, "X", false, 0.0));
        assert_eq!(
            canvas
                .runtime_bubble_field_text(5, BubbleTextField::Original)
                .as_deref(),
            Some("각X다")
        );
    }

    #[test]
    fn removing_the_targeted_bubble_clears_the_target_but_keeps_the_panel_open() {
        // Unbinding regression: the panel is decoupled from its insertion field, so deleting the
        // targeted bubble must only clear `hangul_target` (the panel then shows the red warning),
        // NOT close the whole panel.
        let mut canvas = CanvasView::default();
        insert_text_bubble(&mut canvas, 5, "각");
        canvas.bubble_runtime.hangul_keyboard = Some(HangulKeyboardState::default());
        canvas.bubble_runtime.hangul_target = Some(hangul_target(5));

        canvas.remove_runtime_bubble(5);

        assert!(
            canvas.bubble_runtime.hangul_target.is_none(),
            "the target must be cleared when its bubble is removed"
        );
        assert!(
            canvas.bubble_runtime.hangul_keyboard.is_some(),
            "the panel must stay open after its target's bubble is removed"
        );
    }

    #[test]
    fn project_change_closes_the_panel_and_clears_the_target() {
        // A project switch invalidates everything (bubble ids are per-project), so both the panel
        // and the target are dropped.
        let mut canvas = CanvasView::default();
        canvas.bubble_runtime.hangul_keyboard = Some(HangulKeyboardState::default());
        canvas.bubble_runtime.hangul_target = Some(hangul_target(5));
        canvas.bubble_runtime.synced_project_file = Some(std::path::PathBuf::from("/old/bubbles"));

        let mut project = empty_project();
        project.paths.bubbles_file = std::path::PathBuf::from("/new/bubbles");
        canvas.close_hangul_session_on_project_change(&project);

        assert!(canvas.bubble_runtime.hangul_keyboard.is_none());
        assert!(canvas.bubble_runtime.hangul_target.is_none());
    }

    use ms_project::{CanvasSettings, ProjectPaths};

    /// Builds an empty in-memory `ProjectData` (no pages, no bubbles) for runtime tests.
    ///
    /// Only `bubbles` is read by the bubble-runtime flush/sync paths exercised here; all paths are
    /// empty placeholders and nothing is written to disk by the project itself.
    pub(crate) fn empty_project() -> ProjectData {
        let empty = || std::path::PathBuf::new();
        ProjectData {
            project_dir: empty(),
            image_dir: empty(),
            pages: Vec::new(),
            bubbles: Arc::new(Vec::new()),
            paths: ProjectPaths {
                project_dir: empty(),
                title_dir: empty(),
                notes_file: empty(),
                char_favorites_file: empty(),
                color_presets_file: empty(),
                bubbles_file: empty(),
                src_dir: empty(),
                clean_layers_dir: empty(),
                cleaned_dir: empty(),
                alt_vers_dir: empty(),
                saved_dir: empty(),
                image_bubbles_dir: empty(),
                text_images_dir: empty(),
                layers_dir: empty(),
                text_detection_dir: empty(),
                characters_dir: empty(),
                terms_file: empty(),
                settings_file: empty(),
                unsaved_dir: empty(),
                unsaved_bubbles_file: empty(),
                unsaved_clean_layers_dir: empty(),
                unsaved_image_bubbles_dir: empty(),
                unsaved_text_images_dir: empty(),
                unsaved_layers_dir: empty(),
            },
            comic_type: None,
            canvas_settings: CanvasSettings::default(),
            settings_data: Value::Null,
            session: Default::default(),
        }
    }

    /// A test `BubblesModel` shared as the canvas holds it, staged in its own temp directory.
    ///
    /// Derefs to the shared `Arc<Mutex<BubblesModel>>`. On drop it first joins the model's saver
    /// (`shutdown_saver`) and only then removes the directory: the saver creates missing parent
    /// directories, so a write landing after the removal would bring the directory back.
    pub(crate) struct TestBubblesModel {
        model: Arc<Mutex<BubblesModel>>,
        /// Removed after `Drop::drop` joined the saver (fields drop after it).
        _dir: tempfile::TempDir,
    }

    impl std::ops::Deref for TestBubblesModel {
        type Target = Arc<Mutex<BubblesModel>>;

        fn deref(&self) -> &Self::Target {
            &self.model
        }
    }

    impl Drop for TestBubblesModel {
        fn drop(&mut self) {
            // A test that panicked while holding the lock poisoned it; the saver still has to stop.
            let mut model = self.model.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Err(err) = model.shutdown_saver() {
                eprintln!("[canvas::bubble_runtime tests] bubbles saver shutdown failed; the temp dir may be recreated: {err}");
            }
        }
    }

    /// Builds a `BubblesModel` staged in a unique temp directory (removed with the returned
    /// fixture), so the background saver never touches a real project and tests do not collide.
    pub(crate) fn test_model(bubbles: Vec<Bubble>) -> TestBubblesModel {
        let dir = tempfile::Builder::new()
            .prefix("manhwastudio_bubble_runtime_test_")
            .tempdir()
            .unwrap_or_else(|err| panic!("test temp dir could not be created: {err}"));
        let model = BubblesModel::new(
            bubbles,
            dir.path().join("bubbles.json"),
            dir.path().join("unsaved_bubbles.json"),
            SharedCanvasSettings::default(),
            None,
        );
        TestBubblesModel { model: Arc::new(Mutex::new(model)), _dir: dir }
    }

    /// Builds a persisted text `Bubble` record at the given page/anchor.
    pub(crate) fn text_bubble_record(id: i64, img_idx: usize, u: f32, v: f32, side: Side) -> Bubble {
        Bubble {
            id,
            img_idx,
            img_u: u,
            img_v: v,
            side: Some(side_to_string(side)),
            bubble_class: Some("text".to_string()),
            bubble_type: Some("aside".to_string()),
            text: String::new(),
            original_text: String::new(),
            extra: Map::new(),
        }
    }

    /// Inserts a plain text runtime bubble (no image areas) into `canvas`.
    fn insert_text_runtime_bubble(
        canvas: &mut CanvasView,
        id: i64,
        img_idx: usize,
        u: f32,
        v: f32,
        side: Side,
        bubble_type: BubbleType,
    ) {
        canvas.bubble_runtime.runtime_bubbles.insert(
            id,
            RuntimeBubble {
                id,
                img_idx,
                img_u: u,
                img_v: v,
                side,
                bubble_class: BubbleClass::Text,
                bubble_type,
                text: String::new(),
                original_text: String::new(),
                rect_coords: RectCoords {
                    p1: egui::pos2((u - 0.05).max(0.0), (v - 0.05).max(0.0)),
                    p2: egui::pos2((u + 0.05).min(1.0), (v + 0.05).min(1.0)),
                },
                anchor_y: 0.0,
                max_width_px: 200.0,
                height_px: 80.0,
                line_x: 0.0,
                mounted: true,
                text_areas: Vec::new(),
                image_block_rects: Vec::new(),
                hint_show_outside: false,
            },
        );
    }

    #[test]
    fn drag_gesture_pushes_single_undo_entry_and_debounces_positional_flush() {
        // A continuous positional drag must (1) write the model only on release (debounced), not
        // every frame, and (2) push exactly one undo entry capturing the pre-gesture state.
        let project = empty_project();
        let model = test_model(vec![text_bubble_record(1, 0, 0.30, 0.30, Side::Left)]);
        let mut canvas = CanvasView::default();
        canvas.set_bubbles_model(Arc::clone(&model));
        canvas.sync_runtime_from_model_or_project(&project);
        let revision_before = model.lock().expect("lock model").revision();

        // Gesture start: a drag state is active and the bubble follows the pointer each frame.
        canvas.bubble_runtime.aside_drag_state = Some(AsideDragState {
            bid: 1,
            target: super::super::types::AsideDragTarget::BubbleBody,
            last_pointer_pos: egui::pos2(0.0, 0.0),
            moved: true,
        });
        for step in 1..=5u16 {
            let u = 0.30 + 0.05 * f32::from(step);
            canvas.move_bubble_anchor_impl(1, u, 0.30, true, true);
            // Per-frame flush during the active drag is debounced: the model is not written, so its
            // revision stays unchanged and no undo entry is captured yet.
            canvas.flush_bubble_upserts_to_model(&project);
        }
        assert_eq!(
            model.lock().expect("lock model").revision(),
            revision_before,
            "model must not be written while the drag is active"
        );
        // No mutation happened, so nothing is staged or recorded for undo yet.
        assert!(!canvas.bubble_runtime.bubble_history.can_undo());
        assert!(canvas.bubble_runtime.pending_history_before.is_none());
        // The dragged bubble's final runtime position followed the pointer live.
        let final_u = canvas.bubble_runtime.runtime_bubbles[&1].img_u;
        assert!(
            (final_u - 0.55).abs() < 1e-4,
            "runtime anchor must track pointer: {final_u}"
        );

        // Gesture end: clearing the drag state and re-queuing the upsert (as finish_*_drag does)
        // commits the final position on the next flush.
        canvas.bubble_runtime.aside_drag_state = None;
        canvas.bubble_runtime.pending_upsert.insert(1);
        canvas.flush_bubble_upserts_to_model(&project);

        // The model now holds the committed final position.
        let committed_u = model
            .lock()
            .expect("lock model")
            .with_bubble(1, |b| b.img_u)
            .expect("bubble 1 exists");
        assert!(
            (committed_u - 0.55).abs() < 1e-4,
            "final position must commit: {committed_u}"
        );

        // Exactly one undoable entry: undo restores the pre-gesture anchor, and a second undo
        // finds nothing (the whole drag collapsed into a single history op).
        assert!(canvas.try_undo_bubbles_history(&project));
        let undone_u = model
            .lock()
            .expect("lock model")
            .with_bubble(1, |b| b.img_u)
            .expect("bubble 1 exists");
        assert!(
            (undone_u - 0.30).abs() < 1e-4,
            "undo must restore the pre-gesture anchor: {undone_u}"
        );
        assert!(!canvas.try_undo_bubbles_history(&project));

        // Redo returns to the committed final position.
        assert!(canvas.try_redo_bubbles_history(&project));
        let redone_u = model
            .lock()
            .expect("lock model")
            .with_bubble(1, |b| b.img_u)
            .expect("bubble 1 exists");
        assert!(
            (redone_u - 0.55).abs() < 1e-4,
            "redo must restore the committed anchor: {redone_u}"
        );
    }

    /// A text edit still inside its debounce window, on a bubble whose field is focused: the
    /// regular flush holds it back; the persistence-point flush writes it at once, records exactly
    /// one undo entry, and leaves nothing pending.
    #[test]
    fn flush_all_bubble_edits_writes_debounced_text_of_a_focused_bubble_with_one_undo_entry() {
        let project = empty_project();
        let model = test_model(vec![text_bubble_record(1, 0, 0.30, 0.30, Side::Left)]);
        let mut canvas = CanvasView::default();
        canvas.set_bubbles_model(Arc::clone(&model));
        canvas.sync_runtime_from_model_or_project(&project);
        let revision_before = model.lock().expect("lock model").revision();
        let model_text = |model: &Arc<Mutex<BubblesModel>>| model.lock().expect("lock model").with_bubble(1, |b| b.text.clone()).expect("bubble 1 exists");

        // The user types into bubble 1; the write waits on its debounce timer and the field is focused.
        canvas.bubble_runtime.runtime_bubbles.get_mut(&1).expect("runtime bubble 1").text = "typed".to_string();
        canvas.schedule_text_upsert(1, 0.0);
        canvas.bubble_runtime.focused_bubbles.insert(1);

        canvas.flush_pending_bubble_upserts_now(&project);
        assert_eq!(model.lock().expect("lock model").revision(), revision_before, "the regular flush keeps the debounce");
        assert_eq!(model_text(&model), "");

        canvas.flush_all_bubble_edits_now(&project);
        assert_eq!(model_text(&model), "typed", "the debounced text reaches the model");
        assert!(canvas.bubble_runtime.pending_text_upsert.is_empty());
        assert!(canvas.bubble_runtime.pending_upsert.is_empty());
        // Nothing left: a second full flush writes nothing.
        let revision_after = model.lock().expect("lock model").revision();
        canvas.flush_all_bubble_edits_now(&project);
        assert_eq!(model.lock().expect("lock model").revision(), revision_after);

        // One undo entry for the flush: undo restores the empty text, a second undo finds nothing.
        assert!(canvas.try_undo_bubbles_history(&project));
        assert_eq!(model_text(&model), "");
        assert!(!canvas.try_undo_bubbles_history(&project));
    }

    /// The live text of bubble 1 in the runtime, the state an undo must have reverted.
    fn runtime_text(canvas: &CanvasView) -> &str {
        canvas.bubble_runtime.runtime_bubbles[&1].text.as_str()
    }

    /// A canvas bound to a model holding one text bubble with `text`, synced from it.
    fn canvas_with_one_bubble(text: &str) -> (CanvasView, TestBubblesModel, ProjectData) {
        let project = empty_project();
        let mut record = text_bubble_record(1, 0, 0.30, 0.30, Side::Left);
        record.text = text.to_string();
        let model = test_model(vec![record]);
        let mut canvas = CanvasView::default();
        canvas.set_bubbles_model(Arc::clone(&model));
        canvas.sync_runtime_from_model_or_project(&project);
        (canvas, model, project)
    }

    /// A foreign write that restores exactly the list this canvas last pulled (here: after the
    /// canvas flushed its own edit) still reaches the runtime: the whole-list stamp of that list
    /// equals the one of the last pull, so a stamp gate on the model path would skip it.
    #[test]
    fn a_foreign_write_restoring_the_last_pulled_list_reaches_the_runtime() {
        let (mut canvas, model, project) = canvas_with_one_bubble("pulled");
        let pulled = model.lock().expect("lock model").snapshot();

        canvas.bubble_runtime.runtime_bubbles.get_mut(&1).expect("runtime bubble 1").text = "typed".to_string();
        canvas.commit_text_upsert_now(1);
        canvas.flush_bubble_upserts_to_model(&project);
        assert_eq!(model.lock().expect("lock model").with_bubble(1, |b| b.text.clone()).as_deref(), Some("typed"));

        // Another canvas's undo (or any other writer) puts the pulled list back.
        model.lock().expect("lock model").reset(pulled).expect("foreign reset");
        canvas.sync_runtime_from_model_or_project(&project);
        assert_eq!(runtime_text(&canvas), "pulled");
    }

    /// Without a model the pull follows `project.bubbles`, and an unchanged list is skipped
    /// (the stamp gate), while a changed one is applied.
    #[test]
    fn the_model_less_pull_skips_only_an_unchanged_project_list() {
        let mut project = empty_project();
        let mut record = text_bubble_record(1, 0, 0.30, 0.30, Side::Left);
        record.text = "first".to_string();
        project.bubbles = Arc::new(vec![record.clone()]);
        let mut canvas = CanvasView::default();
        canvas.sync_runtime_from_model_or_project(&project);
        assert_eq!(runtime_text(&canvas), "first");

        // A local runtime edit is not reverted by re-pulling the same list.
        canvas.bubble_runtime.runtime_bubbles.get_mut(&1).expect("runtime bubble 1").text = "local".to_string();
        canvas.sync_runtime_from_model_or_project(&project);
        assert_eq!(runtime_text(&canvas), "local");

        record.text = "second".to_string();
        project.bubbles = Arc::new(vec![record]);
        canvas.sync_runtime_from_model_or_project(&project);
        assert_eq!(runtime_text(&canvas), "second");
    }

    /// Removing a bubble ends an image text-area resize on it, as it ends a rect resize, so the
    /// positional flush of the other bubbles does not wait for a gesture that cannot end.
    #[test]
    fn removing_a_bubble_clears_its_area_handle_only() {
        let mut canvas = CanvasView::default();
        insert_image_bubble_with_areas(&mut canvas, 1, 2);
        insert_image_bubble_with_areas(&mut canvas, 2, 1);

        canvas.bubble_runtime.active_area_handle = Some((2, 0, 3));
        canvas.remove_runtime_bubble(1);
        assert_eq!(canvas.bubble_runtime.active_area_handle, Some((2, 0, 3)), "another bubble's gesture stays");

        canvas.remove_runtime_bubble(2);
        assert!(canvas.bubble_runtime.active_area_handle.is_none());
        assert!(!canvas.bubble_runtime.positional_drag_gesture_active());
    }

    /// An `extra` patch builds on the MODEL's record, not on the project copy a frame behind:
    /// a key another writer just put into the model survives the patch.
    #[test]
    fn an_extra_patch_keeps_a_model_write_the_project_copy_does_not_show_yet() {
        let (mut canvas, model, project) = canvas_with_one_bubble("pulled");
        let mut record = model.lock().expect("lock model").with_bubble(1, Bubble::clone).expect("bubble 1 exists");
        record.extra.insert("character_name".to_string(), Value::String("Ann".to_string()));
        model.lock().expect("lock model").create_or_replace(record).expect("model-side write");
        assert!(project.bubbles.is_empty(), "the project copy does not show the write");

        let mut patch = Map::new();
        patch.insert("clarification".to_string(), Value::String("shouting".to_string()));
        assert!(canvas.patch_bubble_extra_fields(&project, 1, &patch));

        let extra = model.lock().expect("lock model").extra_of(1).cloned().expect("bubble 1 exists");
        assert_eq!(extra.get("character_name").and_then(Value::as_str), Some("Ann"), "the model write survived");
        assert_eq!(extra.get("clarification").and_then(Value::as_str), Some("shouting"));
    }

    /// A `description` patch of an image bubble reaches area 0, whose description the flush
    /// writes back as `extra.description`: a later flush keeps the patched text.
    #[test]
    fn an_image_description_patch_survives_the_next_flush() {
        let project = empty_project();
        let mut record = text_bubble_record(1, 0, 0.30, 0.30, Side::Left);
        record.bubble_class = Some(BubbleClass::Image.as_str().to_string());
        record.extra.insert("description".to_string(), Value::String("old".to_string()));
        let model = test_model(vec![record]);
        let mut canvas = CanvasView::default();
        canvas.set_bubbles_model(Arc::clone(&model));
        canvas.sync_runtime_from_model_or_project(&project);
        assert_eq!(canvas.bubble_runtime.runtime_bubbles[&1].text_areas[0].description, "old");

        let mut patch = Map::new();
        patch.insert("description".to_string(), Value::String("new".to_string()));
        assert!(canvas.patch_bubble_extra_fields(&project, 1, &patch));
        assert_eq!(canvas.bubble_runtime.runtime_bubbles[&1].text_areas[0].description, "new");

        // Any later flush of the bubble (a drag, a text edit) writes the mirror from area 0.
        canvas.bubble_runtime.pending_upsert.insert(1);
        canvas.flush_bubble_upserts_to_model(&project);
        let description = model.lock().expect("lock model").extra_of(1).and_then(|extra| extra.get("description").cloned());
        assert_eq!(description, Some(Value::String("new".to_string())));
    }

    /// A canvas that is behind the model keeps its old synced revision across an `extra` patch,
    /// so the next pull still brings in the change it missed (here: another bubble's text).
    #[test]
    fn an_extra_patch_of_a_canvas_behind_the_model_does_not_skip_the_missed_change() {
        let project = empty_project();
        let model = test_model(vec![text_bubble_record(1, 0, 0.30, 0.30, Side::Left), text_bubble_record(2, 0, 0.60, 0.60, Side::Left)]);
        let mut canvas = CanvasView::default();
        canvas.set_bubbles_model(Arc::clone(&model));
        canvas.sync_runtime_from_model_or_project(&project);

        let mut other = model.lock().expect("lock model").with_bubble(2, Bubble::clone).expect("bubble 2 exists");
        other.text = "foreign".to_string();
        model.lock().expect("lock model").create_or_replace(other).expect("foreign write");
        let missed = model.lock().expect("lock model").revision();

        let mut patch = Map::new();
        patch.insert("clarification".to_string(), Value::String("shouting".to_string()));
        assert!(canvas.patch_bubble_extra_fields(&project, 1, &patch));
        assert!(canvas.bubble_runtime.synced_bubbles_revision < missed, "the missed revision is not adopted");

        canvas.sync_runtime_from_model_or_project(&project);
        assert_eq!(canvas.bubble_runtime.runtime_bubbles[&2].text, "foreign");
        assert_eq!(canvas.bubble_runtime.synced_bubbles_revision, model.lock().expect("lock model").revision());
    }

    /// An `extra` patch of an image bubble writes the record the flush would write: area 0's
    /// texts in the legacy fields and the runtime's areas (a pending area edit and a new area
    /// included), so the pending edit is written rather than dropped with the pending upsert.
    #[test]
    fn an_image_patch_writes_the_pending_area_edits() {
        let project = empty_project();
        let mut record = text_bubble_record(1, 0, 0.30, 0.30, Side::Left);
        record.bubble_class = Some(BubbleClass::Image.as_str().to_string());
        let model = test_model(vec![record]);
        let mut canvas = CanvasView::default();
        canvas.set_bubbles_model(Arc::clone(&model));
        canvas.sync_runtime_from_model_or_project(&project);
        {
            let rt = canvas.bubble_runtime.runtime_bubbles.get_mut(&1).expect("runtime bubble 1");
            rt.text_areas[0].translation = "pending translation".to_string();
            let mut added = rt.text_areas[0].clone();
            added.translation = "second area".to_string();
            rt.text_areas.push(added);
        }
        canvas.bubble_runtime.pending_upsert.insert(1);

        let mut patch = Map::new();
        patch.insert("description".to_string(), Value::String("described".to_string()));
        assert!(canvas.patch_bubble_extra_fields(&project, 1, &patch));
        assert!(!canvas.bubble_runtime.pending_upsert.contains(&1), "nothing left for the flush");

        let stored = model.lock().expect("lock model").with_bubble(1, Bubble::clone).expect("bubble 1 exists");
        assert_eq!(stored.text, "pending translation");
        let areas = parse_image_text_areas(&stored);
        assert_eq!(areas.len(), 2);
        assert_eq!(areas[1].translation, "second area");
        assert_eq!(areas[0].description, "described");
        assert_eq!(stored.extra.get("description").and_then(Value::as_str), Some("described"));
    }

    /// Applying an undo snapshot ends an image text-area resize, like every other gesture.
    #[test]
    fn an_undo_snapshot_clears_the_area_handle() {
        let (mut canvas, model, _project) = canvas_with_one_bubble("pulled");
        canvas.bubble_runtime.active_area_handle = Some((1, 0, 2));
        let (bubbles, revision) = {
            let locked = model.lock().expect("lock model");
            (locked.snapshot(), locked.revision())
        };
        canvas.apply_bubbles_history_snapshot(&bubbles, revision);
        assert!(canvas.bubble_runtime.active_area_handle.is_none());
    }

    /// The fixture removes its temp directory, and the joined saver cannot bring it back.
    #[test]
    fn the_test_model_fixture_leaves_no_directory_behind() {
        let model = test_model(vec![text_bubble_record(1, 0, 0.30, 0.30, Side::Left)]);
        let dir = model._dir.path().to_path_buf();
        model.lock().expect("lock model").create_or_replace(text_bubble_record(2, 0, 0.5, 0.5, Side::Left)).expect("write");
        drop(model);
        assert!(!dir.exists());
    }

    /// The first edit after a pull: undo and redo reach the RUNTIME, and nothing is left for a
    /// flush to write back over the undone model.
    #[test]
    fn undo_of_a_flushed_edit_reverts_the_runtime_too() {
        let (mut canvas, model, project) = canvas_with_one_bubble("pulled");
        let model_text = || model.lock().expect("lock model").with_bubble(1, |b| b.text.clone()).expect("bubble 1 exists");

        canvas.bubble_runtime.runtime_bubbles.get_mut(&1).expect("runtime bubble 1").text = "typed".to_string();
        canvas.commit_text_upsert_now(1);
        canvas.flush_bubble_upserts_to_model(&project);
        assert_eq!(model_text(), "typed");

        assert!(canvas.try_undo_bubbles_history(&project));
        assert_eq!(model_text(), "pulled");
        assert_eq!(runtime_text(&canvas), "pulled");

        // A later regular flush of the same bubble must not resurrect the undone text.
        canvas.commit_text_upsert_now(1);
        canvas.flush_bubble_upserts_to_model(&project);
        assert_eq!(model_text(), "pulled");
    }

    /// Undo and redo of a flushed edit, each checked in the runtime.
    #[test]
    fn redo_of_a_flushed_edit_restores_the_runtime() {
        let (mut canvas, model, project) = canvas_with_one_bubble("pulled");

        canvas.bubble_runtime.runtime_bubbles.get_mut(&1).expect("runtime bubble 1").text = "typed".to_string();
        canvas.commit_text_upsert_now(1);
        canvas.flush_bubble_upserts_to_model(&project);

        assert!(canvas.try_undo_bubbles_history(&project));
        assert_eq!(runtime_text(&canvas), "pulled");
        assert!(canvas.try_redo_bubbles_history(&project));
        assert_eq!(runtime_text(&canvas), "typed");
        assert_eq!(model.lock().expect("lock model").with_bubble(1, |b| b.text.clone()).as_deref(), Some("typed"));
        assert!(canvas.try_undo_bubbles_history(&project));
        assert_eq!(runtime_text(&canvas), "pulled");
    }

    /// An edit still inside its debounce window (focused field, not yet in the model) is committed
    /// as its own history entry by the undo, which then reverts exactly it; redo brings it back.
    #[test]
    fn undo_commits_a_debounced_edit_as_its_own_entry_and_reverts_it() {
        let (mut canvas, model, project) = canvas_with_one_bubble("pulled");
        let model_text = || model.lock().expect("lock model").with_bubble(1, |b| b.text.clone()).expect("bubble 1 exists");

        canvas.bubble_runtime.runtime_bubbles.get_mut(&1).expect("runtime bubble 1").text = "typed".to_string();
        canvas.schedule_text_upsert(1, 0.0);
        canvas.bubble_runtime.focused_bubbles.insert(1);
        assert_eq!(model_text(), "pulled", "the edit is still debounced");

        assert!(canvas.try_undo_bubbles_history(&project), "the committed edit is undoable");
        assert_eq!(model_text(), "pulled");
        assert_eq!(runtime_text(&canvas), "pulled");
        assert!(!canvas.has_pending_bubble_edits(), "nothing left to write back over the undo");
        assert!(!canvas.try_undo_bubbles_history(&project), "the edit was exactly one entry");

        assert!(canvas.try_redo_bubbles_history(&project));
        assert_eq!(model_text(), "typed");
        assert_eq!(runtime_text(&canvas), "typed");
    }

    /// An undo after an earlier committed edit and a newer debounced one reverts only the newer.
    #[test]
    fn undo_with_a_debounced_edit_on_top_of_a_flushed_one_reverts_only_the_debounced_one() {
        let (mut canvas, model, project) = canvas_with_one_bubble("pulled");
        let model_text = || model.lock().expect("lock model").with_bubble(1, |b| b.text.clone()).expect("bubble 1 exists");

        canvas.bubble_runtime.runtime_bubbles.get_mut(&1).expect("runtime bubble 1").text = "first".to_string();
        canvas.commit_text_upsert_now(1);
        canvas.flush_bubble_upserts_to_model(&project);
        canvas.bubble_runtime.runtime_bubbles.get_mut(&1).expect("runtime bubble 1").text = "second".to_string();
        canvas.schedule_text_upsert(1, 0.0);

        assert!(canvas.try_undo_bubbles_history(&project));
        assert_eq!(model_text(), "first");
        assert_eq!(runtime_text(&canvas), "first");
        assert!(canvas.try_undo_bubbles_history(&project));
        assert_eq!(runtime_text(&canvas), "pulled");
    }

    /// A debounced edit before a redo is a new edit: it is committed, truncates the redo branch,
    /// and the redo finds nothing while the runtime and the model keep the edit.
    #[test]
    fn redo_commits_a_debounced_edit_and_truncates_the_redo_branch() {
        let (mut canvas, model, project) = canvas_with_one_bubble("pulled");
        let model_text = || model.lock().expect("lock model").with_bubble(1, |b| b.text.clone()).expect("bubble 1 exists");

        canvas.bubble_runtime.runtime_bubbles.get_mut(&1).expect("runtime bubble 1").text = "first".to_string();
        canvas.commit_text_upsert_now(1);
        canvas.flush_bubble_upserts_to_model(&project);
        assert!(canvas.try_undo_bubbles_history(&project));
        assert_eq!(runtime_text(&canvas), "pulled");

        canvas.bubble_runtime.runtime_bubbles.get_mut(&1).expect("runtime bubble 1").text = "other".to_string();
        canvas.schedule_text_upsert(1, 0.0);
        assert!(!canvas.try_redo_bubbles_history(&project), "the new edit abandoned the redoable future");
        assert_eq!(model_text(), "other");
        assert_eq!(runtime_text(&canvas), "other");
        assert!(!canvas.has_pending_bubble_edits());
        assert!(canvas.try_undo_bubbles_history(&project));
        assert_eq!(runtime_text(&canvas), "pulled");
    }

    /// L1: an undo during another bubble's drag still commits the debounced text of bubble 1 as
    /// its own entry and reverts it; the dragged bubble 2 is the only one held back, and the
    /// cancelled drag's uncommitted position is reset from the model instead of lingering.
    #[test]
    fn an_undo_during_a_drag_commits_the_other_bubbles_and_resets_the_dragged_one() {
        let project = empty_project();
        let model = test_model(vec![text_bubble_record(1, 0, 0.30, 0.30, Side::Left), text_bubble_record(2, 0, 0.30, 0.60, Side::Left)]);
        let mut canvas = CanvasView::default();
        canvas.set_bubbles_model(Arc::clone(&model));
        canvas.sync_runtime_from_model_or_project(&project);
        let model_text = |bid: i64| model.lock().expect("lock model").with_bubble(bid, |b| b.text.clone()).expect("bubble exists");
        let model_u = |bid: i64| model.lock().expect("lock model").with_bubble(bid, |b| b.img_u).expect("bubble exists");

        canvas.bubble_runtime.runtime_bubbles.get_mut(&1).expect("runtime bubble 1").text = "typed".to_string();
        canvas.schedule_text_upsert(1, 0.0);
        canvas.bubble_runtime.aside_drag_state = Some(AsideDragState {
            bid: 2,
            target: super::super::types::AsideDragTarget::BubbleBody,
            last_pointer_pos: egui::pos2(0.0, 0.0),
            moved: true,
        });
        canvas.move_bubble_anchor_impl(2, 0.70, 0.60, true, true);

        assert!(canvas.try_undo_bubbles_history(&project), "bubble 1's text was committed, then undone");
        assert_eq!(model_text(1), "");
        assert_eq!(runtime_text(&canvas), "");
        assert!((model_u(2) - 0.30).abs() < 1e-4, "the drag never reached the model");
        let runtime_u = canvas.bubble_runtime.runtime_bubbles[&2].img_u;
        assert!((runtime_u - 0.30).abs() < 1e-4, "the cancelled drag is reset from the model: {runtime_u}");
        assert!(canvas.bubble_runtime.aside_drag_state.is_none());
        assert!(!canvas.has_pending_bubble_edits());

        assert!(canvas.try_redo_bubbles_history(&project));
        assert_eq!(model_text(1), "typed");
        assert_eq!(runtime_text(&canvas), "typed");
    }

    /// Without a pending edit an undo records nothing extra and the model revision moves only by the
    /// undo's own reset.
    #[test]
    fn undo_without_a_pending_edit_is_unchanged() {
        let (mut canvas, model, project) = canvas_with_one_bubble("pulled");
        let revision = model.lock().expect("lock model").revision();
        assert!(!canvas.try_undo_bubbles_history(&project), "a fresh canvas has nothing to undo");
        assert_eq!(model.lock().expect("lock model").revision(), revision, "nothing pending: nothing written");

        canvas.bubble_runtime.runtime_bubbles.get_mut(&1).expect("runtime bubble 1").text = "typed".to_string();
        canvas.commit_text_upsert_now(1);
        canvas.flush_bubble_upserts_to_model(&project);
        let after_flush = model.lock().expect("lock model").revision();
        assert!(canvas.try_undo_bubbles_history(&project));
        assert_eq!(model.lock().expect("lock model").revision(), after_flush + 1, "only the undo's reset writes the model");
        assert_eq!(runtime_text(&canvas), "pulled");
    }

    /// A whole-bubble paste writes the model directly: undo and redo reach the runtime as well.
    #[test]
    fn undo_and_redo_of_a_whole_bubble_paste_reach_the_runtime() {
        let (mut canvas, model, project) = canvas_with_one_bubble("pulled");
        canvas.bubble_runtime.copied_bubble_data = Some(CopiedBubbleData {
            bubble_type: BubbleType::Aside,
            bubble_class: BubbleClass::Text,
            text: "pasted".to_string(),
            original_text: "pasted original".to_string(),
            extra: Map::new(),
        });

        assert!(canvas.paste_copied_whole_bubble_into_bid(&project, 1, 0.0));
        assert_eq!(model.lock().expect("lock model").with_bubble(1, |b| b.text.clone()).as_deref(), Some("pasted"));

        assert!(canvas.try_undo_bubbles_history(&project));
        assert_eq!(runtime_text(&canvas), "pulled");
        assert_eq!(canvas.bubble_runtime.runtime_bubbles[&1].original_text, "");
        assert!(canvas.try_redo_bubbles_history(&project));
        assert_eq!(runtime_text(&canvas), "pasted");
        assert_eq!(canvas.bubble_runtime.runtime_bubbles[&1].original_text, "pasted original");
    }

    /// A machine translation result writes the model directly: undo reaches the runtime as well.
    #[test]
    fn undo_of_a_machine_translation_result_reaches_the_runtime() {
        let (mut canvas, _model, project) = canvas_with_one_bubble("pulled");

        assert!(canvas.apply_machine_translation_result(1, "translated".to_string()));
        assert_eq!(runtime_text(&canvas), "translated");

        assert!(canvas.try_undo_bubbles_history(&project));
        assert_eq!(runtime_text(&canvas), "pulled");
        assert!(canvas.try_redo_bubbles_history(&project));
        assert_eq!(runtime_text(&canvas), "translated");
    }

    /// The fingerprint names what was written, so a pull seeing this canvas' own record defers
    /// nothing for a bubble still locked by its focus: the echo is not a remote update.
    #[test]
    fn a_pull_of_an_own_write_defers_nothing_for_a_locked_bubble() {
        let (mut canvas, model, project) = canvas_with_one_bubble("pulled");
        canvas.bubble_runtime.runtime_bubbles.get_mut(&1).expect("runtime bubble 1").text = "typed".to_string();
        canvas.bubble_runtime.pending_upsert.insert(1);
        canvas.bubble_runtime.focused_bubbles.insert(1);
        canvas.flush_all_bubble_edits_now(&project);
        let unrelated = text_bubble_record(2, 0, 0.60, 0.60, Side::Left);
        model.lock().expect("lock model").create_or_replace(unrelated).expect("foreign write");

        canvas.sync_runtime_from_model_or_project(&project);

        assert!(canvas.bubble_runtime.deferred_remote_bubbles.is_empty());
    }

    /// Two canvases on one model edit the same bubble: the left (inactive) canvas holds an OLDER
    /// debounced edit, the active canvas a NEWER one. Flushed in the studio's order — the left
    /// canvas when its tab is left (or first in a persistence fan-out), the active canvas last —
    /// the newest text is what the model ends with, and it was written exactly once (one revision
    /// step per canvas write). Each canvas records at most one undo entry for its flush. The left
    /// canvas did not adopt a revision past changes it never pulled, so its next sync shows the
    /// newest text.
    #[test]
    fn two_canvases_editing_one_bubble_commit_the_newest_edit() {
        let project = empty_project();
        let model = test_model(vec![text_bubble_record(1, 0, 0.30, 0.30, Side::Left)]);
        let model_text = || model.lock().expect("lock model").with_bubble(1, |b| b.text.clone()).expect("bubble 1 exists");
        let revision = || model.lock().expect("lock model").revision();
        let mut left = CanvasView::default();
        let mut active = CanvasView::default();
        for canvas in [&mut left, &mut active] {
            canvas.set_bubbles_model(Arc::clone(&model));
            canvas.sync_runtime_from_model_or_project(&project);
        }
        // Older edit in the left canvas, still debounced and focused; then the newer one in the active canvas.
        left.bubble_runtime.runtime_bubbles.get_mut(&1).expect("left bubble 1").text = "older".to_string();
        left.schedule_text_upsert(1, 0.0);
        left.bubble_runtime.focused_bubbles.insert(1);
        active.bubble_runtime.runtime_bubbles.get_mut(&1).expect("active bubble 1").text = "newer".to_string();
        active.schedule_text_upsert(1, 0.5);
        active.bubble_runtime.focused_bubbles.insert(1);
        let start = revision();

        left.flush_all_bubble_edits_now(&project);
        assert_eq!(model_text(), "older");
        assert_eq!(revision(), start + 1, "the left canvas writes once");
        active.flush_all_bubble_edits_now(&project);
        assert_eq!(model_text(), "newer", "the active canvas, flushed last, wins");
        assert_eq!(revision(), start + 2, "the newest edit is written exactly once");
        // A repeated fan-out writes nothing more.
        left.flush_all_bubble_edits_now(&project);
        active.flush_all_bubble_edits_now(&project);
        assert_eq!(revision(), start + 2);

        // The left canvas adopted only its own write; the active one was not in sync either (the
        // left canvas wrote after its pull), so both pull the model on their next sync.
        assert_eq!(left.bubble_runtime.synced_bubbles_revision, start + 1);
        assert_eq!(active.bubble_runtime.synced_bubbles_revision, start);
        left.bubble_runtime.focused_bubbles.clear();
        left.sync_runtime_from_model_or_project(&project);
        assert_eq!(left.bubble_runtime.runtime_bubbles[&1].text, "newer", "the left canvas shows the newest text on return");

        // At most one undo entry per canvas flush: the active canvas undoes its one write.
        assert!(active.try_undo_bubbles_history(&project));
        assert_eq!(model_text(), "older");
        assert!(!active.try_undo_bubbles_history(&project));
    }

    /// `has_pending_bubble_edits` sees a queued or debounced edit until a flush wrote it, sees a
    /// queued delete, ignores ids the runtime no longer holds, and is always false without a model.
    #[test]
    fn has_pending_bubble_edits_tracks_unflushed_edits() {
        let project = empty_project();
        let mut unbound = CanvasView::default();
        unbound.bubble_runtime.pending_delete.insert(1);
        assert!(!unbound.has_pending_bubble_edits(), "no model bound: nothing would be written");

        let model = test_model(vec![text_bubble_record(1, 0, 0.30, 0.30, Side::Left)]);
        let mut canvas = CanvasView::default();
        canvas.set_bubbles_model(Arc::clone(&model));
        canvas.sync_runtime_from_model_or_project(&project);
        assert!(!canvas.has_pending_bubble_edits(), "a freshly synced canvas holds nothing");

        // A debounced text edit of a focused bubble: pending until the persistence-point flush.
        canvas.bubble_runtime.runtime_bubbles.get_mut(&1).expect("runtime bubble 1").text = "typed".to_string();
        canvas.schedule_text_upsert(1, 0.0);
        canvas.bubble_runtime.focused_bubbles.insert(1);
        assert!(canvas.has_pending_bubble_edits());
        canvas.flush_pending_bubble_upserts_now(&project);
        assert!(canvas.has_pending_bubble_edits(), "the regular flush keeps the debounce");
        canvas.flush_all_bubble_edits_now(&project);
        assert!(!canvas.has_pending_bubble_edits(), "written: nothing pending");

        // A queued upsert of a bubble the runtime no longer holds is not an edit.
        canvas.bubble_runtime.pending_upsert.insert(99);
        assert!(!canvas.has_pending_bubble_edits());
        canvas.bubble_runtime.pending_upsert.insert(1);
        assert!(canvas.has_pending_bubble_edits(), "a queued upsert of a held bubble is pending");
        canvas.flush_all_bubble_edits_now(&project);
        assert!(!canvas.has_pending_bubble_edits(), "the flush wrote bubble 1 and dropped the stale id");

        canvas.bubble_runtime.pending_delete.insert(1);
        assert!(canvas.has_pending_bubble_edits(), "a queued delete is pending");
    }

    /// A bubble with a pending paste is held back even by the persistence-point flush.
    #[test]
    fn flush_all_bubble_edits_holds_back_a_pending_paste() {
        let project = empty_project();
        let model = test_model(vec![text_bubble_record(1, 0, 0.30, 0.30, Side::Left)]);
        let mut canvas = CanvasView::default();
        canvas.set_bubbles_model(Arc::clone(&model));
        canvas.sync_runtime_from_model_or_project(&project);
        let revision_before = model.lock().expect("lock model").revision();
        canvas.bubble_runtime.runtime_bubbles.get_mut(&1).expect("runtime bubble 1").text = "pasting".to_string();
        canvas.bubble_runtime.pending_upsert.insert(1);
        canvas.bubble_runtime.pending_bubble_paste = Some(PendingBubblePaste { bid: 1, field: BubbleTextField::Translation });

        canvas.flush_all_bubble_edits_now(&project);
        assert_eq!(model.lock().expect("lock model").revision(), revision_before);
        assert!(canvas.bubble_runtime.pending_upsert.contains(&1), "the paste's upsert stays queued");
    }

    #[test]
    fn pointer_up_fallback_commits_lingering_aside_drag_exactly_once() {
        // DATA-LOSS regression: if a positional aside drag's page scrolls off-screen mid-drag, the
        // widget never delivers `drag_stopped()`, so `finish_aside_drag` never runs from the widget
        // path. The per-frame pointer-up fallback must commit the final runtime position exactly
        // once and clear the drag-state, so the move is not lost on reload.
        let project = empty_project();
        let model = test_model(vec![text_bubble_record(1, 0, 0.30, 0.30, Side::Left)]);
        let mut canvas = CanvasView::default();
        canvas.set_bubbles_model(Arc::clone(&model));
        canvas.sync_runtime_from_model_or_project(&project);

        // Simulate an in-progress drag that already moved the runtime bubble to its final position
        // (as the per-frame pointer-follow does), but whose widget never delivered `drag_stopped`.
        canvas.bubble_runtime.aside_drag_state = Some(AsideDragState {
            bid: 1,
            target: super::super::types::AsideDragTarget::BubbleBody,
            last_pointer_pos: egui::pos2(0.0, 0.0),
            moved: true,
        });
        canvas.move_bubble_anchor_impl(1, 0.62, 0.30, true, true);
        let runtime_u = canvas.bubble_runtime.runtime_bubbles[&1].img_u;

        // Pointer-up fallback: commits the lingering gesture and clears the drag-state.
        canvas.commit_lingering_drag_gestures_on_pointer_up();
        assert!(
            canvas.bubble_runtime.aside_drag_state.is_none(),
            "fallback must clear the lingering drag-state"
        );
        assert!(
            canvas.bubble_runtime.pending_upsert.contains(&1),
            "fallback must re-queue the dragged id so the final position commits"
        );

        // Exactly one commit: flush writes the runtime position to the model.
        canvas.flush_bubble_upserts_to_model(&project);
        assert!(
            !canvas.bubble_runtime.pending_upsert.contains(&1),
            "the queued upsert must be consumed by exactly one flush"
        );
        let committed_u = model
            .lock()
            .expect("lock model")
            .with_bubble(1, |b| b.img_u)
            .expect("bubble 1 exists");
        assert!(
            (committed_u - runtime_u).abs() < 1e-4,
            "committed position must equal the runtime position: {committed_u} vs {runtime_u}"
        );

        // Double-commit guard: a second fallback with the state already cleared is a no-op.
        canvas.commit_lingering_drag_gestures_on_pointer_up();
        assert!(
            canvas.bubble_runtime.pending_upsert.is_empty(),
            "fallback must not re-queue once the gesture state is cleared"
        );
    }

    #[test]
    fn pointer_up_fallback_commits_lingering_handle_gestures() {
        // The rect/area resize-handle paths normally clear `active_*_handle` on `drag_stopped`; if
        // the widget never delivers it, the fallback must clear them and re-queue the upsert.
        let project = empty_project();
        let model = test_model(vec![text_bubble_record(1, 0, 0.30, 0.30, Side::Left)]);
        let mut canvas = CanvasView::default();
        canvas.set_bubbles_model(Arc::clone(&model));
        canvas.sync_runtime_from_model_or_project(&project);

        canvas.bubble_runtime.active_rect_handle = Some((1, 2));
        canvas.bubble_runtime.active_area_handle = Some((1, 0, 4));
        canvas.commit_lingering_drag_gestures_on_pointer_up();

        assert!(canvas.bubble_runtime.active_rect_handle.is_none());
        assert!(canvas.bubble_runtime.active_area_handle.is_none());
        assert!(canvas.bubble_runtime.pending_upsert.contains(&1));
    }

    #[test]
    fn rect_handle_resize_commits_final_rect_on_normal_release() {
        // Regression (possible data loss): the rect-handle resize debounces model writes while
        // `active_rect_handle` is set (see `positional_drag_gesture_active`). The on-screen
        // resize path (`bubble_on_top_ui::resize_rect_by_handle`) re-queues the dragged id in
        // `pending_upsert` every dragged frame; the `drag_stopped` handler then only clears the
        // handle. This test simulates that gesture with real runtime/model state and asserts the
        // final rect is committed to the model on a normal release, so the resize is not lost.
        let project = empty_project();
        let model = test_model(vec![text_bubble_record(1, 0, 0.30, 0.30, Side::Left)]);
        let mut canvas = CanvasView::default();
        canvas.set_bubbles_model(Arc::clone(&model));
        canvas.sync_runtime_from_model_or_project(&project);
        insert_text_runtime_bubble(&mut canvas, 1, 0, 0.30, 0.30, Side::Left, BubbleType::Aside);

        // Frame 1 of the drag: handle becomes active, the runtime rect follows the pointer, and the
        // resize fn re-queues the id. The debounced flush must be a no-op while the gesture runs.
        canvas.bubble_runtime.active_rect_handle = Some((1, 4));
        let mid_rect = RectCoords {
            p1: egui::pos2(0.20, 0.20),
            p2: egui::pos2(0.40, 0.40),
        };
        canvas
            .bubble_runtime
            .runtime_bubbles
            .get_mut(&1)
            .expect("bubble 1")
            .rect_coords = mid_rect;
        canvas.bubble_runtime.pending_upsert.insert(1);
        canvas.flush_bubble_upserts_to_model(&project);
        assert!(
            canvas.bubble_runtime.pending_upsert.contains(&1),
            "the flush must stay debounced while the rect-handle gesture is active"
        );
        assert!(
            model
                .lock()
                .expect("lock model")
                .with_bubble(1, rect_coords_from_bubble)
                .flatten()
                .is_none(),
            "no rect must be written to the model mid-gesture"
        );

        // Final dragged frame: the runtime rect reaches its on-screen position and is re-queued one
        // last time (mirrors `resize_rect_by_handle`'s per-frame `pending_upsert.insert`).
        let final_rect = RectCoords {
            p1: egui::pos2(0.15, 0.10),
            p2: egui::pos2(0.55, 0.62),
        };
        canvas
            .bubble_runtime
            .runtime_bubbles
            .get_mut(&1)
            .expect("bubble 1")
            .rect_coords = final_rect;
        canvas.bubble_runtime.pending_upsert.insert(1);

        // Normal on-screen release: `draw_rect_handles`'s `drag_stopped` only clears the handle. The
        // id is still queued from the final frame, so the next flush must commit the final rect.
        canvas.bubble_runtime.active_rect_handle = None;
        assert!(
            canvas.bubble_runtime.pending_upsert.contains(&1),
            "the final dragged frame must leave the id queued for the post-release flush"
        );

        canvas.flush_bubble_upserts_to_model(&project);
        assert!(
            !canvas.bubble_runtime.pending_upsert.contains(&1),
            "the queued upsert must be consumed by exactly one post-release flush"
        );
        let committed = model
            .lock()
            .expect("lock model")
            .with_bubble(1, rect_coords_from_bubble)
            .flatten()
            .expect("the final rect must be persisted to the model")
            .normalized();
        let expected = final_rect.normalized();
        assert!(
            (committed.p1.x - expected.p1.x).abs() < 1e-4
                && (committed.p1.y - expected.p1.y).abs() < 1e-4
                && (committed.p2.x - expected.p2.x).abs() < 1e-4
                && (committed.p2.y - expected.p2.y).abs() < 1e-4,
            "committed rect must equal the final on-screen rect: {committed:?} vs {expected:?}"
        );
    }

    #[test]
    fn sync_while_hidden_pulls_a_foreign_edit_of_the_bubble_focused_before_the_tab_switch() {
        // The bubble focused in the last draw before the tab switch must not keep deferring remote
        // updates: a hidden canvas has no widget on screen, and a stale runtime copy would later be
        // upserted as a whole record over the other tab's edit.
        let project = empty_project();
        let model = test_model(vec![text_bubble_record(1, 0, 0.40, 0.40, Side::Left)]);
        let mut canvas = CanvasView::default();
        canvas.set_bubbles_model(Arc::clone(&model));
        canvas.sync_runtime_from_model_or_project(&project);
        canvas.bubble_runtime.focused_bubbles.insert(1);
        let mut foreign = text_bubble_record(1, 0, 0.40, 0.40, Side::Left);
        foreign.text = "foreign".to_string();
        model.lock().expect("lock model").create_or_replace(foreign).expect("foreign write");

        canvas.sync_shared_models_while_hidden(&project);

        assert_eq!(canvas.bubble_runtime.runtime_bubbles.get(&1).map(|b| b.text.as_str()), Some("foreign"));
        assert!(canvas.bubble_runtime.deferred_remote_bubbles.is_empty());
        assert!(canvas.bubble_runtime.focused_bubbles.is_empty());
        let revision = model.lock().expect("lock model").revision();
        assert_eq!(canvas.bubble_runtime.synced_bubbles_revision, revision);
    }

    #[test]
    fn hook_bubbles_revision_changes_when_runtime_only_bubble_appears() {
        // A bubble that lives only in `runtime_bubbles` (created but not yet flushed) must bump the
        // fingerprint so a caller gating per-frame work on it does not miss the new bubble.
        let project = empty_project();
        let model = test_model(Vec::new());
        let mut canvas = CanvasView::default();
        canvas.set_bubbles_model(Arc::clone(&model));
        canvas.sync_runtime_from_model_or_project(&project);

        let before = canvas.hook_bubbles_revision();
        insert_text_runtime_bubble(&mut canvas, 1, 0, 0.20, 0.30, Side::Left, BubbleType::Aside);
        let after = canvas.hook_bubbles_revision();
        assert_ne!(
            before, after,
            "a runtime-only bubble must change the bubbles-revision fingerprint"
        );
    }

    #[test]
    fn capture_history_dedups_by_revision_not_content() {
        // Repeated captures with no intervening model mutation share a revision and must not
        // create an undoable entry; each real mutation yields exactly one. Dedup is by revision,
        // not content, so this is proven by how many undos succeed.
        let project = empty_project();
        let model = test_model(vec![text_bubble_record(1, 0, 0.40, 0.40, Side::Left)]);
        let mut canvas = CanvasView::default();
        canvas.set_bubbles_model(Arc::clone(&model));
        canvas.sync_runtime_from_model_or_project(&project);

        // Two captures, no mutation: nothing becomes undoable.
        canvas.capture_bubble_history_before_mutation();
        canvas.capture_bubble_history_before_mutation();
        assert!(
            !canvas.bubble_runtime.bubble_history.can_undo(),
            "repeat capture of an unchanged model records nothing"
        );

        // First real mutation.
        canvas
            .bubble_runtime
            .runtime_bubbles
            .get_mut(&1)
            .expect("bubble 1")
            .img_u = 0.60;
        canvas.bubble_runtime.pending_upsert.insert(1);
        canvas.flush_bubble_upserts_to_model(&project);

        // Second real mutation.
        canvas
            .bubble_runtime
            .runtime_bubbles
            .get_mut(&1)
            .expect("bubble 1")
            .img_u = 0.20;
        canvas.bubble_runtime.pending_upsert.insert(1);
        canvas.flush_bubble_upserts_to_model(&project);

        let anchor = |model: &Arc<Mutex<BubblesModel>>| {
            model
                .lock()
                .expect("lock model")
                .with_bubble(1, |b| b.img_u)
                .expect("bubble 1 exists")
        };

        // Exactly two mutations are undoable, restored in reverse order; the earlier no-op
        // captures added nothing.
        assert!(canvas.try_undo_bubbles_history(&project));
        assert!((anchor(&model) - 0.60).abs() < 1e-4);
        assert!(canvas.try_undo_bubbles_history(&project));
        assert!((anchor(&model) - 0.40).abs() < 1e-4);
        assert!(!canvas.try_undo_bubbles_history(&project));
    }

    #[test]
    fn page_bubbles_bucketed_filters_and_orders_each_column() {
        // The single-pass bucketing must (1) keep only the requested page, (2) route each bubble to
        // its (side, displayed-type) column, and (3) order each column by vertical anchor, then
        // horizontal anchor, then bubble id. Assertions use inline expected ids derived by hand from
        // the inputs (an independent reference), not the bucketer's own output.
        let mut canvas = CanvasView::default();
        // Mixed page/side/type bubbles, plus one on another page that must be excluded. Bubbles 2
        // and 7 share a vertical anchor (0.10) to exercise the horizontal-then-id tiebreak.
        insert_text_runtime_bubble(&mut canvas, 1, 0, 0.20, 0.30, Side::Left, BubbleType::Aside);
        insert_text_runtime_bubble(&mut canvas, 2, 0, 0.10, 0.10, Side::Left, BubbleType::Aside);
        insert_text_runtime_bubble(
            &mut canvas,
            3,
            0,
            0.80,
            0.50,
            Side::Right,
            BubbleType::Aside,
        );
        insert_text_runtime_bubble(&mut canvas, 4, 0, 0.30, 0.20, Side::Left, BubbleType::OnTop);
        insert_text_runtime_bubble(
            &mut canvas,
            5,
            0,
            0.90,
            0.40,
            Side::Right,
            BubbleType::OnTop,
        );
        insert_text_runtime_bubble(&mut canvas, 6, 0, 0.15, 0.05, Side::Left, BubbleType::Aside);
        insert_text_runtime_bubble(&mut canvas, 7, 0, 0.25, 0.10, Side::Left, BubbleType::Aside);
        // Other-page bubble (must be excluded entirely).
        insert_text_runtime_bubble(
            &mut canvas,
            99,
            1,
            0.20,
            0.20,
            Side::Left,
            BubbleType::Aside,
        );

        let buckets = canvas.page_bubbles_bucketed(0);
        let ids = |side, bubble_type| {
            buckets
                .bucket(side, bubble_type)
                .iter()
                .map(|item| item.bid)
                .collect::<Vec<i64>>()
        };

        // Left aside: 6@v0.05, then the v0.10 pair ordered by horizontal anchor (2@u0.10 before
        // 7@u0.25), then 1@v0.30. Excludes the other-page bubble 99.
        assert_eq!(ids(Side::Left, BubbleType::Aside), vec![6, 2, 7, 1]);
        // Right aside: only bubble 3.
        assert_eq!(ids(Side::Right, BubbleType::Aside), vec![3]);
        // Left on-top: only bubble 4.
        assert_eq!(ids(Side::Left, BubbleType::OnTop), vec![4]);
        // Right on-top: only bubble 5.
        assert_eq!(ids(Side::Right, BubbleType::OnTop), vec![5]);
    }

    #[test]
    fn page_bubbles_bucketed_orders_equal_anchors_by_bubble_id() {
        // Final tiebreak: two bubbles sharing both anchors must order by ascending bubble id so the
        // ordering is stable frame-to-frame.
        let mut canvas = CanvasView::default();
        insert_text_runtime_bubble(
            &mut canvas,
            20,
            0,
            0.40,
            0.40,
            Side::Left,
            BubbleType::Aside,
        );
        insert_text_runtime_bubble(
            &mut canvas,
            10,
            0,
            0.40,
            0.40,
            Side::Left,
            BubbleType::Aside,
        );

        let order: Vec<i64> = canvas
            .page_bubbles_bucketed(0)
            .bucket(Side::Left, BubbleType::Aside)
            .iter()
            .map(|item| item.bid)
            .collect();
        assert_eq!(order, vec![10, 20]);
    }

    #[test]
    fn page_bubbles_bucketed_hides_hints_outside_the_translation_tab() {
        // The gate: a hint whose per-bubble flag is off must disappear from every column of a
        // read-only canvas (cleaning/typing) while text bubbles and opted-in hints stay.
        let mut canvas = CanvasView::default();
        insert_text_runtime_bubble(&mut canvas, 1, 0, 0.20, 0.10, Side::Left, BubbleType::Aside);
        insert_text_runtime_bubble(&mut canvas, 2, 0, 0.20, 0.20, Side::Left, BubbleType::Aside);
        insert_text_runtime_bubble(&mut canvas, 3, 0, 0.20, 0.30, Side::Left, BubbleType::OnTop);
        for (bid, show_outside) in [(2, false), (3, true)] {
            let rt = canvas
                .bubble_runtime
                .runtime_bubbles
                .get_mut(&bid)
                .expect("test bubble was just inserted");
            rt.bubble_class = BubbleClass::Hint;
            rt.hint_show_outside = show_outside;
        }
        let aside_ids = |canvas: &CanvasView| {
            canvas
                .page_bubbles_bucketed(0)
                .bucket(Side::Left, BubbleType::Aside)
                .iter()
                .map(|item| item.bid)
                .collect::<Vec<i64>>()
        };

        // Editable (translation tab): every hint is visible, and hints are forced into the aside
        // column even though bubble 3 asked for the on-top display type.
        assert_eq!(aside_ids(&canvas), vec![1, 2, 3]);

        // Read-only (cleaning/typing): only the opted-in hint survives.
        canvas.editable = false;
        assert_eq!(aside_ids(&canvas), vec![1, 3]);
    }

    #[test]
    fn converting_to_hint_folds_a_lone_original_into_the_single_line() {
        // A hint owns exactly ONE line, in `text`. Converting a bubble that carried only an
        // ORIGINAL (an OCR'd, not yet translated replica) must move that text into `text` instead
        // of producing a blank hint whose content is invisible to every hint code path.
        let mut canvas = CanvasView::default();
        canvas.state.hint_show_outside_default = true;
        insert_text_runtime_bubble(&mut canvas, 1, 0, 0.20, 0.20, Side::Left, BubbleType::OnTop);
        canvas
            .bubble_runtime
            .runtime_bubbles
            .get_mut(&1)
            .expect("test bubble was just inserted")
            .original_text = "ОРИГИНАЛ".to_string();

        assert!(canvas.set_bubble_class_for_bid(1, BubbleClass::Hint));

        let rt = &canvas.bubble_runtime.runtime_bubbles[&1];
        assert_eq!(rt.text, "ОРИГИНАЛ");
        assert!(rt.original_text.is_empty());
        // A hint is never an on-top bubble, and its flag is seeded from the user-level default.
        assert_eq!(rt.bubble_type, BubbleType::Aside);
        assert!(rt.hint_show_outside);
        assert!(canvas.bubble_runtime.pending_upsert.contains(&1));
    }

    #[test]
    fn converting_to_hint_never_destroys_an_original_that_has_no_home() {
        // Deliberate exception to "a hint's `original_text` is empty": when `text` already holds
        // the line, dropping the original would silently destroy user-typed text. It is kept (no
        // hint code path reads it) and returns when the bubble is converted back to a text bubble.
        let mut canvas = CanvasView::default();
        insert_text_runtime_bubble(&mut canvas, 1, 0, 0.20, 0.20, Side::Left, BubbleType::Aside);
        {
            let rt = canvas
                .bubble_runtime
                .runtime_bubbles
                .get_mut(&1)
                .expect("test bubble was just inserted");
            rt.text = "ПЕРЕВОД".to_string();
            rt.original_text = "ОРИГИНАЛ".to_string();
        }

        assert!(canvas.set_bubble_class_for_bid(1, BubbleClass::Hint));

        let rt = &canvas.bubble_runtime.runtime_bubbles[&1];
        assert_eq!(rt.text, "ПЕРЕВОД");
        assert_eq!(rt.original_text, "ОРИГИНАЛ");
    }

    #[test]
    fn class_round_trip_drops_and_reseeds_the_hint_extra_key() {
        // `hint_show_outside_translation` is CLASS-OWNED: it must vanish from the persisted record
        // as soon as the bubble stops being a hint, so that hint -> text -> hint re-seeds from the
        // current user default instead of resurrecting the stale per-bubble value.
        let project = empty_project();
        let mut extra = Map::new();
        extra.insert(
            "hint_show_outside_translation".to_string(),
            Value::Bool(true),
        );
        let record = Bubble {
            id: 1,
            img_idx: 0,
            img_u: 0.30,
            img_v: 0.30,
            side: Some(side_to_string(Side::Left)),
            bubble_class: Some("hint".to_string()),
            bubble_type: Some("aside".to_string()),
            text: "подсказка".to_string(),
            original_text: String::new(),
            extra,
        };
        let model = test_model(vec![record]);
        let mut canvas = CanvasView::default();
        canvas.set_bubbles_model(Arc::clone(&model));
        canvas.sync_runtime_from_model_or_project(&project);
        assert!(canvas.bubble_runtime.runtime_bubbles[&1].hint_show_outside);

        let stored_flag = |model: &Arc<Mutex<BubblesModel>>| -> Option<Value> {
            model
                .lock()
                .expect("lock model")
                .extra_of(1)
                .and_then(|extra| extra.get("hint_show_outside_translation").cloned())
        };

        // hint -> text: the key is removed from `extra`, and the runtime mirror is reset.
        assert!(canvas.set_bubble_class_for_bid(1, BubbleClass::Text));
        assert!(!canvas.bubble_runtime.runtime_bubbles[&1].hint_show_outside);
        canvas.flush_bubble_upserts_to_model(&project);
        assert_eq!(stored_flag(&model), None);

        // text -> hint: re-seeded from the CURRENT default (false here), not from the true that
        // the bubble carried before the first conversion.
        canvas.state.hint_show_outside_default = false;
        assert!(canvas.set_bubble_class_for_bid(1, BubbleClass::Hint));
        canvas.flush_bubble_upserts_to_model(&project);
        assert_eq!(stored_flag(&model), Some(Value::Bool(false)));
    }
}
