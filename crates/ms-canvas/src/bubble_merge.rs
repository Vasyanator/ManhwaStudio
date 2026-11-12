/*
File: crates/ms-canvas/src/bubble_merge.rs

Purpose:
The bubble menu's "merge with previous / next": a text bubble absorbs its neighbour in the reading
order, as one undoable gesture.

Main responsibilities:
- the neighbour rule (`merge_neighbours`) and the join rule (`merged_field`), both pure;
- the menu section (`CanvasView::show_bubble_merge_section`) with the grey neighbour snippet;
- the drain (`CanvasView::drain_pending_merge`, run by `apply_pending_actions`).

Key structures:
- BubbleMergeRequest: the queued `pending_merge` slot's value.
- MergeNeighbours: the two ids the menu offers.

Key functions:
- BubbleRuntimeState::merge_conflict(): the one transient-conflict predicate of the menu and the drain.

Notes:
- A merge does not go through `pending_upsert` + `pending_delete`: the regular flush holds a focused
  bubble back while the delete is immediate, so the absorbed text would leave the model before the
  kept bubble received it, as two undo entries. It is one direct `BubblesModel::merge_into` instead.
- It runs from `apply_pending_actions`, after the scene pass: a card's write-back of its live text
  runs after that card's menu command, so a merge applied from the menu would be overwritten.
- Texts a tab still debounces outside the canvas (the translation bubbles panel) are pulled in
  first through `CanvasHooks::flush_bubble_text_drafts`; the tab's panel is drawn
  after this drain, so a draft left there would overwrite the merged bubble later.
- The order is `ms_project::bubble_order` over the model's order, the composition panel's order.
- Neighbours: only `Text` bubbles, other classes skipped, pages crossed, unplaced records not in
  the order; found by one allocation-free scan per open frame that equals a stable sort. An item
  with no neighbour, a bubble not in the model yet, or a `merge_conflict` (a drag, a pending paste
  or delete on either bubble) is disabled. The translation panel's card menu has no merge.
- Join: each of `text` / `original_text` joins on a new line, absorbed text first for "previous",
  last for "next", a blank side adding nothing; the kept bubble keeps id, geometry, type, `extra`.
- Drain: re-validates ids, classes, gesture, paste and delete (a refusal is logged, reported through
  `CanvasHooks::on_bubble_merge_refused`, not retried); flushes pending edits first so typing keeps
  its own undo entry; takes ONE history capture; tells the hooks `Delete` for the absorbed id. One
  undo restores both bubbles in the runtime and the model.
*/

use super::bubble_runtime::BubbleRuntimeState;
use super::helpers::bubble_fingerprint;
use super::types::{BubbleAction, BubbleDraftScope, BubbleMenuCommand, BubbleMenuOutcome, BubbleMergeDirection, BubbleMergeRefusal, RuntimeBubble};
use super::{BubbleClass, CanvasHooks, CanvasView};
use eframe::egui;
use egui::AtomExt as _;
use ms_log::runtime_log;
use ms_project::bubble_order::BubbleSortKey;
use ms_project::{Bubble, BubbleOrderMode, ProjectData};
use std::cmp::Ordering;
use std::sync::Arc;

/// Longest snippet kept before egui's own pixel truncation, in chars. Only bounds the work per
/// frame; the visible length is [`MERGE_SNIPPET_MAX_WIDTH_PX`].
const MERGE_SNIPPET_MAX_CHARS: usize = 80;
/// Width of the grey snippet in a merge item, in UI points.
const MERGE_SNIPPET_MAX_WIDTH_PX: f32 = 180.0;

/// A merge a bubble menu queued for this frame's `apply_pending_actions`.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) struct BubbleMergeRequest {
    /// The bubble that stays.
    kept: i64,
    /// The bubble that disappears.
    absorbed: i64,
    /// Which side of `kept` the absorbed text lands on.
    direction: BubbleMergeDirection,
}

/// The bubbles a menu offers to merge with; `None` where there is nothing in that direction.
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
struct MergeNeighbours {
    previous: Option<i64>,
    next: Option<i64>,
}

/// The nearest bubbles before and after `bubble_id` in the reading order `mode`, among the bubbles
/// `is_mergeable` accepts; others are skipped, never a stop. `bubbles` is in the model's order,
/// which breaks ties. Crosses pages. Unplaced records (`img_idx == usize::MAX`) have no place in
/// the order, so an unplaced or unknown `bubble_id` has no neighbours.
///
/// Runs on every frame a menu is open, on the GUI thread, so it is one O(n) scan without an
/// allocation. The answer is what a stable sort would give: the comparator is a partial key, and
/// the slice position is what a stable sort falls back to on equal keys.
fn merge_neighbours(bubbles: &[Bubble], mode: BubbleOrderMode, bubble_id: i64, is_mergeable: impl Fn(i64) -> bool) -> MergeNeighbours {
    /// A candidate's place in the order: its slice position and its sort key.
    type Rank = (usize, BubbleSortKey);
    let is_placed = |bubble: &Bubble| bubble.img_idx != usize::MAX;
    let Some((current_position, current)) = bubbles.iter().enumerate().find(|(_, bubble)| bubble.id == bubble_id && is_placed(bubble)) else {
        return MergeNeighbours::default();
    };
    let compare = |a: Rank, b: Rank| mode.compare(a.1, b.1).then(a.0.cmp(&b.0));
    let current_rank = (current_position, BubbleSortKey::of(current));
    let mut previous: Option<(Rank, i64)> = None;
    let mut next: Option<(Rank, i64)> = None;
    for (position, bubble) in bubbles.iter().enumerate() {
        if position == current_position || !is_placed(bubble) || !is_mergeable(bubble.id) {
            continue;
        }
        let rank = (position, BubbleSortKey::of(bubble));
        match compare(rank, current_rank) {
            Ordering::Less => {
                if previous.is_none_or(|(best, _)| compare(rank, best) == Ordering::Greater) {
                    previous = Some((rank, bubble.id));
                }
            }
            Ordering::Greater => {
                if next.is_none_or(|(best, _)| compare(rank, best) == Ordering::Less) {
                    next = Some((rank, bubble.id));
                }
            }
            // Positions differ, so two different bubbles never compare equal.
            Ordering::Equal => {}
        }
    }
    MergeNeighbours { previous: previous.map(|(_, id)| id), next: next.map(|(_, id)| id) }
}

/// One text field of a merged bubble: the absorbed text on a new line, before the kept text for
/// [`BubbleMergeDirection::Previous`] and after it for [`BubbleMergeDirection::Next`]. A side that
/// is empty after trimming contributes nothing, so no blank line appears; the text that is used
/// stays exactly as it was.
fn merged_field(kept: &str, absorbed: &str, direction: BubbleMergeDirection) -> String {
    if absorbed.trim().is_empty() {
        return kept.to_owned();
    }
    if kept.trim().is_empty() {
        return absorbed.to_owned();
    }
    match direction {
        BubbleMergeDirection::Previous => format!("{absorbed}\n{kept}"),
        BubbleMergeDirection::Next => format!("{kept}\n{absorbed}"),
    }
}

/// The one-line preview of `text` for a merge item: whitespace runs (line breaks included, a button
/// would honour them) become one space, and the result is capped at [`MERGE_SNIPPET_MAX_CHARS`].
/// `None` when nothing is left to show.
fn merge_snippet(text: &str) -> Option<String> {
    let mut snippet = String::new();
    let mut chars = 0;
    for word in text.split_whitespace() {
        for ch in (chars != 0).then_some(' ').into_iter().chain(word.chars()) {
            if chars == MERGE_SNIPPET_MAX_CHARS {
                snippet.push('…');
                return Some(snippet);
            }
            snippet.push(ch);
            chars += 1;
        }
    }
    (!snippet.is_empty()).then_some(snippet)
}

impl BubbleRuntimeState {
    /// The runtime bubble `bid`, when it exists and is a text bubble (its live class, which an
    /// unflushed conversion may already have changed).
    fn runtime_text_bubble(&self, bid: i64) -> Option<&RuntimeBubble> {
        self.runtime_bubbles.get(&bid).filter(|bubble| bubble.bubble_class == BubbleClass::Text)
    }

    /// The transient reason a merge of `kept` and `absorbed` cannot run now, if any: the one
    /// predicate behind both the menu (the item is disabled) and the drain (the merge is refused),
    /// so the two cannot drift.
    fn merge_conflict(&self, kept: i64, absorbed: i64) -> Option<BubbleMergeRefusal> {
        if self.positional_drag_gesture_active() {
            return Some(BubbleMergeRefusal::GestureRunning);
        }
        if self.pending_bubble_paste.is_some_and(|pending| pending.bid == kept || pending.bid == absorbed) {
            return Some(BubbleMergeRefusal::PastePending);
        }
        if self.pending_delete.contains(&kept) || self.pending_delete.contains(&absorbed) {
            return Some(BubbleMergeRefusal::DeletePending);
        }
        None
    }

    /// The neighbours of `bid` in `mode` over the model's snapshot (an O(1) `Arc`, then the one
    /// scan of [`merge_neighbours`]). None without a model or while `bid` has not reached the model.
    fn merge_neighbours_of(&self, bid: i64, mode: BubbleOrderMode) -> MergeNeighbours {
        let Some(model) = self.bubbles_model.as_ref() else {
            return MergeNeighbours::default();
        };
        let Ok(locked) = model.lock() else {
            runtime_log::log_warn(format!("[canvas::bubble_merge] failed to lock BubblesModel for merge neighbours; bubble_id={bid}"));
            return MergeNeighbours::default();
        };
        let bubbles = locked.snapshot_shared();
        drop(locked);
        merge_neighbours(&bubbles, mode, bid, |id| self.runtime_text_bubble(id).is_some())
    }
}

impl CanvasView {
    /// Draws the two merge items of the bubble menu, or nothing on a read-only canvas or for a
    /// bubble that is not a text bubble. An item without a neighbour, or with a transient conflict
    /// on either bubble ([`BubbleRuntimeState::merge_conflict`]), stays visible and disabled.
    /// The chosen item becomes `outcome.command`.
    pub(super) fn show_bubble_merge_section(&self, ui: &mut egui::Ui, bid: i64, outcome: &mut BubbleMenuOutcome) {
        if !self.editable || self.bubble_runtime.runtime_text_bubble(bid).is_none() {
            return;
        }
        ui.separator();
        let neighbours = self.bubble_runtime.merge_neighbours_of(bid, self.state.bubble_order_mode);
        let tooltip = t!("canvas.bubble_menu.merge_order_tooltip");
        let items = [
            (BubbleMergeDirection::Previous, neighbours.previous, t!("canvas.bubble_menu.merge_with_previous")),
            (BubbleMergeDirection::Next, neighbours.next, t!("canvas.bubble_menu.merge_with_next")),
        ];
        for (direction, neighbour, label) in items {
            let snippet = neighbour.and_then(|id| self.bubble_runtime.runtime_bubbles.get(&id)).and_then(|bubble| merge_snippet(bubble.display_text()));
            // `Extend`: a menu's `Ui` wraps, and the wrapped text an atom layout shrinks first would
            // be the label, not the snippet.
            let mut button = egui::Button::new(label).wrap_mode(egui::TextWrapMode::Extend);
            if let Some(snippet) = snippet {
                // The neighbour may be off-screen, so no card covered its glyphs this frame.
                ms_widgets::ui_fonts::ensure_covers(ui.ctx(), &snippet);
                button = button.shortcut_text(egui::RichText::new(snippet).atom_max_width(MERGE_SNIPPET_MAX_WIDTH_PX));
            }
            let enabled = neighbour.is_some_and(|id| self.bubble_runtime.merge_conflict(bid, id).is_none());
            let response = ui.add_enabled(enabled, button).on_hover_text(tooltip).on_disabled_hover_text(tooltip);
            if let Some(neighbour) = neighbour.filter(|_| response.clicked()) {
                outcome.command = Some(BubbleMenuCommand::MergeWith { neighbour, direction });
                outcome.interacted = true;
                ui.close();
            }
        }
    }

    /// Queues the merge a menu chose, for this frame's `apply_pending_actions`.
    pub(super) fn request_bubble_merge(&mut self, kept: i64, absorbed: i64, direction: BubbleMergeDirection) {
        self.bubble_runtime.pending_merge = Some(BubbleMergeRequest { kept, absorbed, direction });
    }

    /// Runs the queued merge, if any, and tells the hooks the absorbed bubble was deleted. First
    /// the hooks hand over their still-debounced texts of both bubbles
    /// (`CanvasHooks::flush_bubble_text_drafts`). A refused merge is logged, reported
    /// to the hooks (the tab tells the user) and dropped, not retried: nothing changed apart from
    /// those texts reaching the runtime, and the user can choose it again.
    pub(super) fn drain_pending_merge(&mut self, ctx: &egui::Context, project: &ProjectData, hooks: &mut dyn CanvasHooks) {
        let Some(request) = self.bubble_runtime.pending_merge.take() else {
            return;
        };
        // The tab's own drafts of either bubble (panel typing inside its debounce) reach the
        // runtime first, so the merge's flush writes them and the join includes them; left with the
        // tab they would overwrite the kept bubble once their debounce ends.
        let now_s = ctx.input(|input| input.time);
        hooks.flush_bubble_text_drafts(self, project, BubbleDraftScope::Bubbles(&[request.kept, request.absorbed]), now_s);
        match self.merge_bubbles(project, request) {
            Ok(()) => hooks.on_bubble_action(BubbleAction::Delete, request.absorbed),
            Err(refusal) => {
                runtime_log::log_warn(format!(
                    "[canvas::bubble_merge] merge refused; kept={}; absorbed={}; reason={refusal:?}",
                    request.kept, request.absorbed
                ));
                hooks.on_bubble_merge_refused(ctx, refusal);
            }
        }
    }

    /// Merges `request.absorbed` into `request.kept` in the model and the runtime, as one undo
    /// entry. The kept bubble keeps its id, geometry, type and `extra`, only its two text fields
    /// change; undo restores the absorbed bubble with everything it had.
    ///
    /// The order matters: pending edits are flushed BEFORE the history capture, so typing still
    /// inside its debounce lands in its own undo entry rather than vanishing with this one.
    ///
    /// # Errors
    /// Returns a [`BubbleMergeRefusal`] with the model and the runtime unchanged, apart from that
    /// flush. A model write failure is logged here, with its error.
    fn merge_bubbles(&mut self, project: &ProjectData, request: BubbleMergeRequest) -> Result<(), BubbleMergeRefusal> {
        let BubbleMergeRequest { kept, absorbed, direction } = request;
        let runtime = &self.bubble_runtime;
        if let Some(conflict) = runtime.merge_conflict(kept, absorbed) {
            return Err(conflict);
        }
        let Some(model) = runtime.bubbles_model.as_ref().map(Arc::clone) else {
            return Err(BubbleMergeRefusal::NoModel);
        };
        if kept == absorbed || runtime.runtime_text_bubble(kept).is_none() || runtime.runtime_text_bubble(absorbed).is_none() {
            return Err(BubbleMergeRefusal::NotMergeable);
        }

        self.flush_all_bubble_edits_now(project);
        self.capture_bubble_history_before_mutation();

        let runtime = &self.bubble_runtime;
        let (Some(kept_bubble), Some(absorbed_bubble)) = (runtime.runtime_text_bubble(kept), runtime.runtime_text_bubble(absorbed)) else {
            return Err(BubbleMergeRefusal::NotMergeable);
        };
        // The runtime holds the live text; everything else of the kept record stays the model's.
        let text = merged_field(&kept_bubble.text, &absorbed_bubble.text, direction);
        let original_text = merged_field(&kept_bubble.original_text, &absorbed_bubble.original_text, direction);
        let Ok(mut locked) = model.lock() else {
            return Err(BubbleMergeRefusal::ModelLock);
        };
        let Some(mut record) = locked.with_bubble(kept, Bubble::clone) else {
            return Err(BubbleMergeRefusal::NotMergeable);
        };
        record.text.clone_from(&text);
        record.original_text.clone_from(&original_text);
        let fingerprint = bubble_fingerprint(&record);
        // As in the full flush: a canvas behind the model must still pull what it missed.
        let in_sync = locked.revision() == self.bubble_runtime.synced_bubbles_revision;
        if let Err(err) = locked.merge_into(record, absorbed) {
            runtime_log::log_error(format!("[canvas::bubble_merge] failed to merge bubbles in the model; kept={kept}; absorbed={absorbed}; error={err:#}"));
            return Err(BubbleMergeRefusal::ModelWrite);
        }
        if in_sync {
            self.bubble_runtime.synced_bubbles_revision = locked.revision();
        }
        drop(locked);

        self.bubble_runtime.note_model_write(kept, fingerprint);
        self.bubble_runtime.deferred_remote_bubbles.remove(&kept);
        if let Some(bubble) = self.bubble_runtime.runtime_bubbles.get_mut(&kept) {
            bubble.text = text;
            bubble.original_text = original_text;
            // The card's height changed with its text; re-measure on the next layout.
            bubble.mounted = false;
        }
        self.remove_runtime_bubble(absorbed);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bubble_runtime::BubbleHistoryStep;
    use crate::bubble_runtime::tests::{empty_project, test_model, text_bubble_record};
    use ms_models::bubbles_model::BubblesModel;
    use ms_project::Side;
    use ms_project::bubble_order::compare_bubbles;
    use serde_json::Value;
    use std::sync::Mutex;

    /// Records every bubble action and merge refusal the canvas reports.
    #[derive(Default)]
    struct RecordingHooks {
        actions: Vec<(BubbleAction, i64)>,
        refusals: Vec<BubbleMergeRefusal>,
    }

    impl CanvasHooks for RecordingHooks {
        fn on_bubble_action(&mut self, action: BubbleAction, bubble_id: i64) {
            self.actions.push((action, bubble_id));
        }

        fn on_bubble_merge_refused(&mut self, _ctx: &egui::Context, refusal: BubbleMergeRefusal) {
            self.refusals.push(refusal);
        }
    }

    /// The neighbours the old way: a stable sort of the placed bubbles, then a walk from the
    /// current one. The oracle [`merge_neighbours`] must equal.
    fn sorted_neighbours(bubbles: &[Bubble], mode: BubbleOrderMode, bubble_id: i64, is_mergeable: impl Fn(i64) -> bool) -> MergeNeighbours {
        let mut placed: Vec<&Bubble> = bubbles.iter().filter(|bubble| bubble.img_idx != usize::MAX).collect();
        placed.sort_by(|a, b| compare_bubbles(mode, a, b));
        let Some(position) = placed.iter().position(|bubble| bubble.id == bubble_id) else {
            return MergeNeighbours::default();
        };
        let (before, after) = placed.split_at(position);
        let nearest = |candidate: &&&Bubble| is_mergeable(candidate.id);
        MergeNeighbours {
            previous: before.iter().rev().find(nearest).map(|bubble| bubble.id),
            next: after.iter().skip(1).find(nearest).map(|bubble| bubble.id),
        }
    }

    /// A text bubble record on page `img_idx` at height `img_v` with both text fields set.
    fn record(id: i64, img_idx: usize, img_v: f32, text: &str, original_text: &str) -> Bubble {
        let mut bubble = text_bubble_record(id, img_idx, 0.5, img_v, Side::Left);
        bubble.text = text.to_string();
        bubble.original_text = original_text.to_string();
        bubble
    }

    /// `(id, text, original_text)` of every bubble of the model, in the model's order.
    fn model_state(model: &Arc<Mutex<BubblesModel>>) -> Vec<(i64, String, String)> {
        model.lock().expect("lock model").snapshot().into_iter().map(|bubble| (bubble.id, bubble.text, bubble.original_text)).collect()
    }

    /// `bubbles` as JSON: `Bubble` has no `PartialEq`, its wire form is the full comparison.
    fn records_json(bubbles: &[Bubble]) -> Value {
        serde_json::to_value(bubbles).expect("bubbles serialize")
    }

    /// Every record of the model, complete.
    fn records(model: &Arc<Mutex<BubblesModel>>) -> Value {
        records_json(&model.lock().expect("lock model").snapshot())
    }

    /// `(id, text, original_text)` of every runtime bubble, by id.
    fn runtime_state(canvas: &CanvasView) -> Vec<(i64, String, String)> {
        let mut state: Vec<_> = canvas.bubble_runtime.runtime_bubbles.values().map(|bubble| (bubble.id, bubble.text.clone(), bubble.original_text.clone())).collect();
        state.sort_unstable();
        state
    }

    /// A canvas bound to `model` and synced from it.
    fn synced_canvas(model: &Arc<Mutex<BubblesModel>>) -> CanvasView {
        let mut canvas = CanvasView::default();
        canvas.set_bubbles_model(Arc::clone(model));
        canvas.sync_runtime_from_model_or_project(&empty_project());
        canvas
    }

    /// Queues a merge and drains it the way a frame does.
    fn merge(canvas: &mut CanvasView, kept: i64, absorbed: i64, direction: BubbleMergeDirection) -> Vec<(BubbleAction, i64)> {
        canvas.request_bubble_merge(kept, absorbed, direction);
        let mut hooks = RecordingHooks::default();
        canvas.apply_pending_actions(&egui::Context::default(), &empty_project(), &mut hooks);
        assert!(hooks.refusals.is_empty(), "a merge that ran reports no refusal");
        hooks.actions
    }

    /// The tuple of one bubble's state, for the expected values below.
    fn row(id: i64, text: &str, original_text: &str) -> (i64, String, String) {
        (id, text.to_string(), original_text.to_string())
    }

    #[test]
    fn merged_field_joins_on_a_new_line_on_the_requested_side() {
        assert_eq!(merged_field("kept", "other", BubbleMergeDirection::Previous), "other\nkept");
        assert_eq!(merged_field("kept", "other", BubbleMergeDirection::Next), "kept\nother");
    }

    #[test]
    fn merged_field_takes_the_other_side_verbatim_when_one_is_blank() {
        for direction in [BubbleMergeDirection::Previous, BubbleMergeDirection::Next] {
            assert_eq!(merged_field("", " other ", direction), " other ");
            assert_eq!(merged_field(" \n", "other\n", direction), "other\n");
            assert_eq!(merged_field(" kept ", "", direction), " kept ");
            assert_eq!(merged_field("kept\n", "  ", direction), "kept\n");
            assert_eq!(merged_field("", "", direction), "");
        }
    }

    #[test]
    fn merge_snippet_collapses_whitespace_and_caps_by_chars() {
        assert_eq!(merge_snippet("  one\n\ntwo\t three "), Some("one two three".to_string()));
        assert_eq!(merge_snippet(" \n "), None);
        assert_eq!(merge_snippet(&"я".repeat(MERGE_SNIPPET_MAX_CHARS)), Some("я".repeat(MERGE_SNIPPET_MAX_CHARS)));
        let capped = merge_snippet(&"я".repeat(MERGE_SNIPPET_MAX_CHARS + 1)).expect("a snippet");
        assert_eq!(capped, format!("{}…", "я".repeat(MERGE_SNIPPET_MAX_CHARS)));
    }

    #[test]
    fn neighbours_follow_the_order_mode_and_cross_pages() {
        let mut low_first = record(1, 0, 0.8, "", "");
        low_first.extra.insert("bubble_order".to_string(), Value::from(1));
        let mut high_second = record(2, 0, 0.2, "", "");
        high_second.extra.insert("bubble_order".to_string(), Value::from(2));
        let bubbles = vec![low_first, high_second, record(3, 1, 0.1, "", "")];
        let any = |_: i64| true;

        assert_eq!(merge_neighbours(&bubbles, BubbleOrderMode::Height, 1, any), MergeNeighbours { previous: Some(2), next: Some(3) });
        assert_eq!(merge_neighbours(&bubbles, BubbleOrderMode::Order, 1, any), MergeNeighbours { previous: None, next: Some(2) });
        assert_eq!(merge_neighbours(&bubbles, BubbleOrderMode::Order, 3, any), MergeNeighbours { previous: Some(2), next: None });
    }

    #[test]
    fn neighbours_skip_non_mergeable_bubbles_and_unplaced_records() {
        let mut unplaced = record(5, 0, 0.45, "", "");
        unplaced.img_idx = usize::MAX;
        let bubbles = vec![record(1, 0, 0.1, "", ""), record(2, 0, 0.2, "", ""), record(3, 0, 0.3, "", ""), unplaced, record(4, 0, 0.4, "", "")];
        let text_only = |id: i64| id != 2;

        assert_eq!(merge_neighbours(&bubbles, BubbleOrderMode::Height, 3, text_only), MergeNeighbours { previous: Some(1), next: Some(4) });
        assert_eq!(merge_neighbours(&bubbles, BubbleOrderMode::Height, 4, text_only), MergeNeighbours { previous: Some(3), next: None });
        assert_eq!(merge_neighbours(&bubbles, BubbleOrderMode::Height, 1, |id| id == 1), MergeNeighbours::default());
    }

    /// The scan equals a stable sort on generated chapters: heavy ties in page, height and order
    /// number in both modes, unplaced records, skipped bubbles, ids unrelated to the slice order.
    #[test]
    fn neighbours_equal_a_stable_sort_of_the_chapter() {
        // A fixed linear congruential sequence: the cases must be the same on every run.
        let mut state = 0x2545_f491_u32;
        let mut draw = move |bound: u32| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 16) % bound
        };
        for _ in 0..200 {
            let len = usize::try_from(draw(14)).expect("a small length") + 1;
            let bubbles: Vec<Bubble> = (0..len)
                .map(|index| {
                    let id = i64::from(draw(1000)) * 100 + i64::try_from(index).expect("a small index");
                    let page = if draw(5) == 0 { usize::MAX } else { usize::try_from(draw(3)).expect("a small page") };
                    let height = [0.1, 0.5, 0.9][usize::try_from(draw(3)).expect("a small index")];
                    let mut bubble = record(id, page, height, "", "");
                    if draw(2) == 0 {
                        bubble.extra.insert("bubble_order".to_string(), Value::from(draw(3)));
                    }
                    bubble
                })
                .collect();
            let skipped = i64::from(draw(4)) + 2;
            let is_text = |id: i64| id % skipped != 0;
            for mode in [BubbleOrderMode::Height, BubbleOrderMode::Order] {
                for bubble in &bubbles {
                    assert_eq!(merge_neighbours(&bubbles, mode, bubble.id, is_text), sorted_neighbours(&bubbles, mode, bubble.id, is_text), "{mode:?}, bubble {}", bubble.id);
                }
                assert_eq!(merge_neighbours(&bubbles, mode, -1, is_text), MergeNeighbours::default());
            }
        }
    }

    /// Equal keys keep the model's order, as the composition does: no id tie-break.
    #[test]
    fn neighbours_keep_the_model_order_on_equal_keys() {
        let bubbles = vec![record(9, 0, 0.5, "", ""), record(3, 0, 0.5, "", ""), record(7, 0, 0.5, "", "")];

        assert_eq!(merge_neighbours(&bubbles, BubbleOrderMode::Height, 3, |_| true), MergeNeighbours { previous: Some(9), next: Some(7) });
    }

    #[test]
    fn a_bubble_outside_the_order_has_no_neighbours() {
        let mut unplaced = record(2, 0, 0.5, "", "");
        unplaced.img_idx = usize::MAX;
        let bubbles = vec![record(1, 0, 0.1, "", ""), unplaced];

        assert_eq!(merge_neighbours(&bubbles, BubbleOrderMode::Height, 2, |_| true), MergeNeighbours::default());
        assert_eq!(merge_neighbours(&bubbles, BubbleOrderMode::Height, 7, |_| true), MergeNeighbours::default());
    }

    /// The menu reads classes from the runtime, so an unflushed conversion already counts.
    #[test]
    fn menu_neighbours_use_the_live_class_and_the_canvas_order() {
        let model = test_model(vec![record(1, 0, 0.1, "", ""), record(2, 0, 0.2, "", ""), record(3, 0, 0.3, "", "")]);
        let mut canvas = synced_canvas(&model);
        canvas.bubble_runtime.runtime_bubbles.get_mut(&2).expect("runtime bubble 2").bubble_class = BubbleClass::Hint;

        let neighbours = canvas.bubble_runtime.merge_neighbours_of(3, BubbleOrderMode::Height);

        assert_eq!(neighbours, MergeNeighbours { previous: Some(1), next: None });
        assert_eq!(canvas.bubble_runtime.merge_neighbours_of(99, BubbleOrderMode::Height), MergeNeighbours::default(), "not in the model yet");
    }

    #[test]
    fn merge_with_previous_undoes_and_redoes_in_runtime_and_model() {
        let model = test_model(vec![record(1, 0, 0.1, "first", "one"), record(2, 0, 0.2, "second", "two")]);
        let mut canvas = synced_canvas(&model);
        canvas.bubble_runtime.selected_bubble = Some(2);
        let before = model_state(&model);
        let revision = model.lock().expect("lock model").revision();

        let actions = merge(&mut canvas, 2, 1, BubbleMergeDirection::Previous);

        assert_eq!(actions, vec![(BubbleAction::Delete, 1)]);
        let merged = vec![row(2, "first\nsecond", "one\ntwo")];
        assert_eq!(model_state(&model), merged);
        assert_eq!(runtime_state(&canvas), merged);
        assert_eq!(model.lock().expect("lock model").revision(), revision + 1, "one model write for one gesture");
        assert_eq!(canvas.bubble_runtime.synced_bubbles_revision, revision + 1);
        assert!(!canvas.bubble_runtime.runtime_bubbles[&2].mounted, "the kept card re-measures");
        assert_eq!(canvas.bubble_runtime.selected_bubble, Some(2));

        assert!(canvas.try_undo_bubbles_history(&empty_project()));
        assert_eq!(model_state(&model), before);
        assert_eq!(runtime_state(&canvas), before);
        assert!(!canvas.try_undo_bubbles_history(&empty_project()), "exactly one undo entry");

        assert!(canvas.try_redo_bubbles_history(&empty_project()));
        assert_eq!(model_state(&model), merged);
        assert_eq!(runtime_state(&canvas), merged);

        assert!(canvas.try_undo_bubbles_history(&empty_project()));
        assert_eq!(runtime_state(&canvas), before);
        // Nothing stale is left for a flush to write back.
        canvas.flush_all_bubble_edits_now(&empty_project());
        assert_eq!(model_state(&model), before);
    }

    #[test]
    fn merge_with_next_undoes_and_redoes_in_runtime_and_model() {
        let model = test_model(vec![record(1, 0, 0.1, "first", "one"), record(2, 0, 0.2, "second", ""), record(3, 0, 0.3, "third", "three")]);
        let mut canvas = synced_canvas(&model);
        let before = model_state(&model);

        let actions = merge(&mut canvas, 2, 3, BubbleMergeDirection::Next);

        assert_eq!(actions, vec![(BubbleAction::Delete, 3)]);
        let merged = vec![row(1, "first", "one"), row(2, "second\nthird", "three")];
        assert_eq!(model_state(&model), merged);
        assert_eq!(runtime_state(&canvas), merged);

        assert!(canvas.try_undo_bubbles_history(&empty_project()));
        assert_eq!(model_state(&model), before);
        assert_eq!(runtime_state(&canvas), before);
        assert!(!canvas.try_undo_bubbles_history(&empty_project()));

        assert!(canvas.try_redo_bubbles_history(&empty_project()));
        assert_eq!(model_state(&model), merged);
        assert_eq!(runtime_state(&canvas), merged);
    }

    /// The kept record stays as it was but for its text; undo returns the absorbed record whole.
    #[test]
    fn merge_keeps_the_kept_extra_and_undo_restores_the_absorbed_extra() {
        let mut kept = record(1, 0, 0.1, "kept", "");
        kept.extra.insert("character_name".to_string(), Value::from("Ann"));
        let mut absorbed = record(2, 3, 0.2, "absorbed", "");
        absorbed.extra.insert("character_name".to_string(), Value::from("Bob"));
        let model = test_model(vec![kept.clone(), absorbed.clone()]);
        let mut canvas = synced_canvas(&model);

        merge(&mut canvas, 1, 2, BubbleMergeDirection::Next);

        let mut expected = kept.clone();
        expected.text = "kept\nabsorbed".to_string();
        assert_eq!(records(&model), records_json(&[expected]));

        assert!(canvas.try_undo_bubbles_history(&empty_project()));
        assert_eq!(records(&model), records_json(&[kept, absorbed]));
    }

    /// Typing of both bubbles still inside its debounce is merged, and stays undoable on its own:
    /// the first undo takes back the merge only, the second the typing.
    #[test]
    fn merge_flushes_debounced_typing_into_its_own_undo_entry() {
        let model = test_model(vec![record(1, 0, 0.1, "first", ""), record(2, 0, 0.2, "second", "")]);
        let mut canvas = synced_canvas(&model);
        let initial = model_state(&model);
        for (bid, text) in [(1, "first typed"), (2, "second typed")] {
            canvas.bubble_runtime.runtime_bubbles.get_mut(&bid).expect("runtime bubble").text = text.to_string();
            canvas.schedule_text_upsert(bid, 0.0);
        }
        canvas.bubble_runtime.focused_bubbles.insert(2);

        merge(&mut canvas, 2, 1, BubbleMergeDirection::Previous);

        let merged = vec![row(2, "first typed\nsecond typed", "")];
        assert_eq!(model_state(&model), merged);
        assert_eq!(runtime_state(&canvas), merged);

        assert!(canvas.try_undo_bubbles_history(&empty_project()));
        let typed = vec![row(1, "first typed", ""), row(2, "second typed", "")];
        assert_eq!(model_state(&model), typed);
        assert_eq!(runtime_state(&canvas), typed);

        assert!(canvas.try_undo_bubbles_history(&empty_project()));
        assert_eq!(model_state(&model), initial);
        assert_eq!(runtime_state(&canvas), initial);
    }

    /// Both empty fields of a neighbour leave the kept text alone: the bubble still goes.
    #[test]
    fn merging_an_empty_neighbour_only_removes_it() {
        let model = test_model(vec![record(1, 0, 0.1, "", ""), record(2, 0, 0.2, "kept", "orig")]);
        let mut canvas = synced_canvas(&model);

        merge(&mut canvas, 2, 1, BubbleMergeDirection::Previous);

        assert_eq!(model_state(&model), vec![row(2, "kept", "orig")]);
    }

    /// A deferred remote update of the kept bubble predates the merge and must not undo it.
    #[test]
    fn merge_drops_a_deferred_remote_update_of_the_kept_bubble() {
        let model = test_model(vec![record(1, 0, 0.1, "a", ""), record(2, 0, 0.2, "b", "")]);
        let mut canvas = synced_canvas(&model);
        canvas.bubble_runtime.deferred_remote_bubbles.insert(2, record(2, 0, 0.2, "stale", ""));

        merge(&mut canvas, 2, 1, BubbleMergeDirection::Previous);
        canvas.apply_deferred_remote_updates();

        assert_eq!(runtime_state(&canvas), vec![row(2, "a\nb", "")]);
    }

    /// Everything the drain re-validates: each refused merge leaves both sides untouched, reports
    /// its refusal to the hooks and no action, and records no undo entry.
    #[test]
    fn a_refused_merge_changes_nothing() {
        type Setup = fn(&mut CanvasView);
        let cases: [(BubbleMergeRefusal, Setup); 5] = [
            (BubbleMergeRefusal::GestureRunning, |canvas| canvas.bubble_runtime.active_area_handle = Some((1, 0, 0))),
            (BubbleMergeRefusal::PastePending, |canvas| canvas.bubble_runtime.pending_bubble_paste = Some(crate::types::PendingBubblePaste { bid: 2, field: crate::types::BubbleTextField::Translation })),
            (BubbleMergeRefusal::DeletePending, |canvas| {
                canvas.bubble_runtime.pending_delete.insert(1);
            }),
            (BubbleMergeRefusal::NotMergeable, |canvas| canvas.bubble_runtime.runtime_bubbles.get_mut(&1).expect("runtime bubble 1").bubble_class = BubbleClass::Image),
            (BubbleMergeRefusal::NotMergeable, |canvas| canvas.remove_runtime_bubble(1)),
        ];
        for (refusal, setup) in cases {
            let model = test_model(vec![record(1, 0, 0.1, "a", ""), record(2, 0, 0.2, "b", "")]);
            let mut canvas = synced_canvas(&model);
            let before = model_state(&model);
            let revision = model.lock().expect("lock model").revision();
            setup(&mut canvas);

            canvas.request_bubble_merge(2, 1, BubbleMergeDirection::Previous);
            let mut hooks = RecordingHooks::default();
            canvas.drain_pending_merge(&egui::Context::default(), &empty_project(), &mut hooks);

            assert_eq!(model_state(&model), before, "{refusal:?}");
            assert_eq!(model.lock().expect("lock model").revision(), revision, "{refusal:?}");
            assert!(hooks.actions.is_empty(), "{refusal:?}");
            assert_eq!(hooks.refusals, vec![refusal], "the tab hears of it exactly once");
            assert!(canvas.bubble_runtime.pending_merge.is_none(), "{refusal:?}: not retried");
            assert!(!canvas.try_undo_bubbles_history(&empty_project()), "{refusal:?}: no undo entry");
        }
    }

    /// Runs the menu section for `bid` headless, one frame per entry of `frames` (the raw events of
    /// that frame). Returns the last frame's outcome, and the width and height the section took.
    fn run_section(canvas: &CanvasView, bid: i64, frames: Vec<Vec<egui::Event>>) -> (BubbleMenuOutcome, egui::Vec2) {
        let ctx = egui::Context::default();
        let mut outcome = BubbleMenuOutcome::default();
        let mut size = egui::Vec2::ZERO;
        for events in frames {
            let screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0)));
            let input = egui::RawInput { screen_rect, events, ..Default::default() };
            ctx.run_ui(input, |ui| {
                // Sized by its content on the first frame, as a menu's popup is.
                let area = egui::Area::new(egui::Id::new("merge_section_test")).fixed_pos(egui::Pos2::ZERO).show(ui.ctx(), |ui| {
                    outcome = BubbleMenuOutcome::default();
                    canvas.show_bubble_merge_section(ui, bid, &mut outcome);
                });
                size = area.response.rect.size();
            })
            .drop_without_applying_deltas();
        }
        (outcome, size)
    }

    /// A pointer click at `pos`, spread over the frames egui needs to see hover, press and release.
    fn click_frames(pos: egui::Pos2) -> Vec<Vec<egui::Event>> {
        let button = |pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
        vec![vec![egui::Event::PointerMoved(pos)], vec![egui::Event::PointerMoved(pos)], vec![button(true)], vec![button(false)]]
    }

    /// Only a text bubble on an editable canvas gets the section.
    #[test]
    fn the_section_shows_only_for_a_text_bubble_on_an_editable_canvas() {
        let mut hint = record(2, 0, 0.2, "", "");
        hint.bubble_class = Some("hint".to_string());
        let model = test_model(vec![record(1, 0, 0.1, "", ""), hint]);
        let mut canvas = synced_canvas(&model);

        assert!(run_section(&canvas, 1, vec![vec![]]).1.y > 0.0);
        assert_eq!(run_section(&canvas, 2, vec![vec![]]).1.y, 0.0, "a hint bubble");
        assert_eq!(run_section(&canvas, 9, vec![vec![]]).1.y, 0.0, "an unknown bubble");
        canvas.editable = false;
        assert_eq!(run_section(&canvas, 1, vec![vec![]]).1.y, 0.0, "a read-only canvas");
    }

    /// A click on the first item queues the merge with the previous bubble; with no neighbour in
    /// that direction the same click does nothing.
    #[test]
    fn clicking_an_item_returns_the_merge_command_only_when_it_has_a_neighbour() {
        let model = test_model(vec![record(1, 0, 0.1, "first", ""), record(2, 0, 0.2, "second", "")]);
        let canvas = synced_canvas(&model);
        let first_item = egui::pos2(20.0, 18.0);

        let (outcome, _) = run_section(&canvas, 2, click_frames(first_item));
        assert_eq!(outcome.command, Some(BubbleMenuCommand::MergeWith { neighbour: 1, direction: BubbleMergeDirection::Previous }));
        assert!(outcome.interacted);

        let (outcome, _) = run_section(&canvas, 1, click_frames(first_item));
        assert_eq!(outcome.command, None);
        assert!(!outcome.interacted);
    }

    /// A conflict on either bubble disables the item, so the click never queues a merge that the
    /// drain would refuse.
    #[test]
    fn a_known_conflict_disables_the_item() {
        type Setup = fn(&mut CanvasView);
        let cases: [Setup; 3] = [
            |canvas| canvas.bubble_runtime.pending_bubble_paste = Some(crate::types::PendingBubblePaste { bid: 2, field: crate::types::BubbleTextField::Translation }),
            |canvas| canvas.bubble_runtime.pending_bubble_paste = Some(crate::types::PendingBubblePaste { bid: 1, field: crate::types::BubbleTextField::Original }),
            |canvas| {
                canvas.bubble_runtime.pending_delete.insert(1);
            },
        ];
        for setup in cases {
            let model = test_model(vec![record(1, 0, 0.1, "first", ""), record(2, 0, 0.2, "second", "")]);
            let mut canvas = synced_canvas(&model);
            setup(&mut canvas);

            let (outcome, _) = run_section(&canvas, 2, click_frames(egui::pos2(20.0, 18.0)));

            assert_eq!(outcome.command, None);
            assert!(!outcome.interacted);
        }
    }

    /// The snippet takes room, but no more than its cap, however long the neighbour's text is.
    #[test]
    fn the_snippet_widens_an_item_up_to_its_cap() {
        let long = "word ".repeat(40);
        let model = test_model(vec![record(1, 0, 0.1, "", ""), record(2, 0, 0.2, "", ""), record(3, 0, 0.3, &long, "")]);
        let canvas = synced_canvas(&model);

        let without_snippet = run_section(&canvas, 1, vec![vec![]]).1.x;
        let with_snippet = run_section(&canvas, 2, vec![vec![]]).1.x;

        assert!(with_snippet > without_snippet + MERGE_SNIPPET_MAX_WIDTH_PX * 0.5, "{without_snippet} -> {with_snippet}");
        assert!(with_snippet < without_snippet + MERGE_SNIPPET_MAX_WIDTH_PX * 1.5, "{without_snippet} -> {with_snippet}");
    }

    /// A tab that still debounces typed texts outside the canvas, as the translation bubbles
    /// panel does: it hands them over when asked and records the ids it was asked for.
    #[derive(Default)]
    struct DraftHooks {
        drafts: std::collections::HashMap<i64, (String, String)>,
        asked: Vec<Vec<i64>>,
    }

    impl CanvasHooks for DraftHooks {
        fn flush_bubble_text_drafts(&mut self, canvas: &mut CanvasView, _project: &ProjectData, scope: BubbleDraftScope<'_>, now_s: f64) {
            let bubble_ids: Vec<i64> = match scope {
                BubbleDraftScope::Bubbles(ids) => ids.to_vec(),
                BubbleDraftScope::All => {
                    let mut all: Vec<i64> = self.drafts.keys().copied().collect();
                    all.sort_unstable();
                    all
                }
            };
            self.asked.push(bubble_ids.clone());
            for bubble_id in bubble_ids {
                if let Some((text, original_text)) = self.drafts.remove(&bubble_id) {
                    assert!(canvas.set_bubble_texts_from_panel(bubble_id, Some(text), Some(original_text), now_s, true));
                }
            }
        }
    }

    /// S-111: a draft the tab still debounces (the panel's 0.30 s) when the user undoes is handed
    /// over first and committed as its own entry, so the undo reverts exactly that draft and leaves
    /// the previous entry (another bubble's committed edit) alone; redo brings the draft back.
    #[test]
    fn an_undo_takes_every_tab_draft_as_its_own_entry_first() {
        let model = test_model(vec![record(1, 0, 0.1, "one", ""), record(2, 0, 0.2, "two", "")]);
        let mut canvas = synced_canvas(&model);
        let project = empty_project();
        // The previous entry: bubble 1's committed edit.
        canvas.bubble_runtime.runtime_bubbles.get_mut(&1).expect("runtime bubble 1").text = "one edited".to_string();
        canvas.commit_text_upsert_now(1);
        canvas.flush_bubble_upserts_to_model(&project);
        let mut hooks = DraftHooks::default();
        hooks.drafts.insert(2, ("two drafted".to_string(), String::new()));

        assert!(canvas.run_bubble_history_step(&project, &mut hooks, BubbleHistoryStep::Undo, 5.0));

        assert_eq!(hooks.asked, vec![vec![2]], "the undo asked for every draft");
        assert!(hooks.drafts.is_empty());
        let after_undo = vec![row(1, "one edited", ""), row(2, "two", "")];
        assert_eq!(model_state(&model), after_undo, "only the draft was reverted");
        assert_eq!(runtime_state(&canvas), after_undo);
        assert!(!canvas.has_pending_bubble_edits(), "nothing is left to write the draft back");

        assert!(canvas.run_bubble_history_step(&project, &mut hooks, BubbleHistoryStep::Redo, 5.1));
        let after_redo = vec![row(1, "one edited", ""), row(2, "two drafted", "")];
        assert_eq!(model_state(&model), after_redo);
        assert_eq!(runtime_state(&canvas), after_redo);

        assert!(canvas.run_bubble_history_step(&project, &mut hooks, BubbleHistoryStep::Undo, 5.2));
        assert!(canvas.run_bubble_history_step(&project, &mut hooks, BubbleHistoryStep::Undo, 5.3));
        assert_eq!(model_state(&model), vec![row(1, "one", ""), row(2, "two", "")], "the previous entry is still there");
    }

    /// A draft the tab still debounces for either bubble is part of the merge (and keeps its own
    /// undo entry), so nothing is left to overwrite the merged bubble afterwards.
    #[test]
    fn the_tabs_pending_drafts_are_merged_not_left_to_overwrite_the_result() {
        let model = test_model(vec![record(1, 0, 0.1, "first", "one"), record(2, 0, 0.2, "second", "two")]);
        let mut canvas = synced_canvas(&model);
        let before = model_state(&model);
        let mut hooks = DraftHooks::default();
        hooks.drafts.insert(2, ("second typed".to_string(), "two".to_string()));
        hooks.drafts.insert(1, ("first typed".to_string(), "one".to_string()));

        canvas.request_bubble_merge(2, 1, BubbleMergeDirection::Previous);
        canvas.apply_pending_actions(&egui::Context::default(), &empty_project(), &mut hooks);

        assert_eq!(hooks.asked, vec![vec![2, 1]]);
        assert!(hooks.drafts.is_empty(), "both drafts were handed over");
        let merged = vec![row(2, "first typed\nsecond typed", "one\ntwo")];
        assert_eq!(model_state(&model), merged);
        assert_eq!(runtime_state(&canvas), merged);

        assert!(canvas.try_undo_bubbles_history(&empty_project()));
        assert_eq!(model_state(&model), vec![row(1, "first typed", "one"), row(2, "second typed", "two")], "the drafts keep their own undo entry");
        assert!(canvas.try_undo_bubbles_history(&empty_project()));
        assert_eq!(model_state(&model), before);
    }

    /// A refused merge still takes the drafts: they reach the runtime and the regular flush.
    #[test]
    fn a_refused_merge_still_takes_the_drafts_into_the_runtime() {
        let model = test_model(vec![record(1, 0, 0.1, "first", ""), record(2, 0, 0.2, "second", "")]);
        let mut canvas = synced_canvas(&model);
        canvas.bubble_runtime.pending_delete.insert(1);
        let mut hooks = DraftHooks::default();
        hooks.drafts.insert(2, ("second typed".to_string(), String::new()));

        canvas.request_bubble_merge(2, 1, BubbleMergeDirection::Previous);
        canvas.drain_pending_merge(&egui::Context::default(), &empty_project(), &mut hooks);

        assert_eq!(canvas.bubble_runtime.runtime_bubbles[&2].text, "second typed");
        assert!(canvas.bubble_runtime.pending_upsert.contains(&2), "the regular flush writes it");
    }

    #[test]
    fn a_merge_without_a_model_is_refused() {
        let mut canvas = CanvasView::default();
        let project = empty_project();
        canvas.request_bubble_merge(2, 1, BubbleMergeDirection::Previous);
        let mut hooks = RecordingHooks::default();

        canvas.drain_pending_merge(&egui::Context::default(), &project, &mut hooks);

        assert!(hooks.actions.is_empty());
        assert_eq!(hooks.refusals, vec![BubbleMergeRefusal::NoModel]);
    }
}
