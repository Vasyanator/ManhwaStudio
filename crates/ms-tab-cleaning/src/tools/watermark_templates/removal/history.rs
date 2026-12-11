/*
File: crates/ms-tab-cleaning/src/tools/watermark_templates/removal/history.rs

Purpose:
The LOCAL undo / redo history of the removal layers: brush strokes (keep masks), per-copy
parameter redos (parameters + restored pixels) and the user's cut overrides («Обработать как
необрезанный» / «…как обрезанный»). It lives beside the clean-overlay history and
shadows its Ctrl+Z only while it can undo / redo (`crate::input::WM_UNDO_READY` /
`WM_REDO_READY`, published by the tool), so "local first, then the clean history" stays
chronological: while the «Водяные знаки» tool is active no other clean writer runs.

Key structures:
- `HistoryEntry`: one undoable step (`Keep`: every layer one brush stroke touched; `Params`: one
  copy's parameter redo; `Cut`: one copy's cut state).
- `RemovalHistory`: the bounded undo stack and the redo stack.

Notes:
- Bounded by `HISTORY_MAX_ENTRIES` and `HISTORY_MAX_BYTES`; the oldest entries are dropped.
- An entry stores `Arc` handles of the before / after values, so recording costs no pixel copy;
  its byte weight is the size of those buffers (shared buffers are counted in every entry that
  holds them: an upper bound).
- Undo / redo of an entry whose layer vanished (applied, discarded) skips that layer; the entry
  still moves between the stacks.
- Cleared when «Применить в клин» starts, on «Отменить удаление» and when a new removal run
  starts (the controller calls `clear`).
*/

use std::collections::VecDeque;
use std::sync::Arc;

use ms_watermark::{RemovalParams, RemovalPatch};

use crate::watermark_removals::{CopyKey, CutState, WatermarkRemovals};

/// Most entries the undo stack keeps.
pub(super) const HISTORY_MAX_ENTRIES: usize = 64;

/// Most bytes (`HistoryEntry::bytes`) the undo and redo stacks keep together.
pub(super) const HISTORY_MAX_BYTES: u64 = 256 * 1024 * 1024;

/// One layer's keep mask before and after a brush stroke.
#[derive(Debug, Clone)]
pub(super) struct KeepChange {
    pub(super) key: CopyKey,
    pub(super) before: Arc<Vec<u8>>,
    pub(super) after: Arc<Vec<u8>>,
}

/// A layer's parameters with the restored pixels they produced.
#[derive(Debug, Clone)]
pub(super) struct ParamsState {
    pub(super) params: RemovalParams,
    pub(super) patch: Arc<RemovalPatch>,
}

/// One undoable step.
#[derive(Debug, Clone)]
pub(super) enum HistoryEntry {
    /// One brush stroke: every layer it changed.
    Keep(Vec<KeepChange>),
    /// One parameter redo of copy `key`.
    Params { key: CopyKey, before: ParamsState, after: ParamsState },
    /// The user changed copy `key`'s cut state (class only, no pixel).
    Cut { key: CopyKey, before: CutState, after: CutState },
}

impl HistoryEntry {
    /// The bytes the entry's buffers weigh (upper bound, see the file header).
    fn bytes(&self) -> u64 {
        let len = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
        let patch = |patch: &RemovalPatch| len(patch.restored.as_raw().len()).saturating_add(len(patch.written.len()));
        match self {
            Self::Keep(changes) => changes.iter().map(|change| len(change.before.len()).saturating_add(len(change.after.len()))).fold(0, u64::saturating_add),
            Self::Params { before, after, .. } => patch(&before.patch).saturating_add(patch(&after.patch)),
            Self::Cut { .. } => 0,
        }
    }

    /// The keys of the layers whose PIXELS the entry changes (a redo in flight for one of them is
    /// superseded when the entry is undone or redone). A `Cut` step changes no pixel, so it
    /// supersedes nothing.
    pub(super) fn keys(&self) -> Vec<CopyKey> {
        match self {
            Self::Keep(changes) => changes.iter().map(|change| change.key.clone()).collect(),
            Self::Params { key, .. } => vec![key.clone()],
            Self::Cut { .. } => Vec::new(),
        }
    }

    /// Writes the entry's `before` (`undo`) or `after` values into `store`; a vanished layer is
    /// skipped. Returns whether some layer changed.
    fn write(&self, store: &mut WatermarkRemovals, undo: bool) -> bool {
        match self {
            Self::Keep(changes) => changes.iter().fold(false, |changed, change| {
                let value = if undo { &change.before } else { &change.after };
                store.set_keep(&change.key, Arc::clone(value)) || changed
            }),
            Self::Params { key, before, after } => {
                let state = if undo { before } else { after };
                store.set_patch(key, state.params, Arc::clone(&state.patch))
            }
            Self::Cut { key, before, after } => store.set_cut(key, if undo { *before } else { *after }),
        }
    }
}

/// The local history (see the file header).
#[derive(Debug, Default)]
pub(super) struct RemovalHistory {
    undo: VecDeque<HistoryEntry>,
    redo: Vec<HistoryEntry>,
    /// Bytes of every entry on both stacks.
    bytes: u64,
}

impl RemovalHistory {
    /// Whether an undo is possible (the tool publishes `WM_UNDO_READY` exactly then).
    pub(super) fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    /// Whether a redo is possible (the tool publishes `WM_REDO_READY` exactly then).
    pub(super) fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Records a new step: the redo stack is dropped, then the oldest entries go until the
    /// limits hold (an entry heavier than `HISTORY_MAX_BYTES` alone is not kept at all).
    pub(super) fn record(&mut self, entry: HistoryEntry) {
        for dropped in self.redo.drain(..) {
            self.bytes = self.bytes.saturating_sub(dropped.bytes());
        }
        self.bytes = self.bytes.saturating_add(entry.bytes());
        self.undo.push_back(entry);
        while self.undo.len() > HISTORY_MAX_ENTRIES || self.bytes > HISTORY_MAX_BYTES {
            let Some(oldest) = self.undo.pop_front() else { break };
            self.bytes = self.bytes.saturating_sub(oldest.bytes());
        }
    }

    /// Undoes the newest step into `store`; returns the entry's keys (`None`: nothing to undo).
    pub(super) fn undo(&mut self, store: &mut WatermarkRemovals) -> Option<Vec<CopyKey>> {
        let entry = self.undo.pop_back()?;
        entry.write(store, true);
        let keys = entry.keys();
        self.redo.push(entry);
        Some(keys)
    }

    /// Redoes the newest undone step into `store`; returns the entry's keys (`None`: nothing to
    /// redo).
    pub(super) fn redo(&mut self, store: &mut WatermarkRemovals) -> Option<Vec<CopyKey>> {
        let entry = self.redo.pop()?;
        entry.write(store, false);
        let keys = entry.keys();
        self.undo.push_back(entry);
        Some(keys)
    }

    /// Drops every step.
    pub(super) fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watermark_removals::RemovalClass;
    use crate::watermark_removals::tests::{key, layer};
    use image::{Rgb, RgbImage};
    use ms_watermark::PxRect;

    fn store_with(keys: &[u32]) -> WatermarkRemovals {
        let mut store = WatermarkRemovals::default();
        let layers = keys.iter().map(|&id| layer(key(id), RemovalClass::Textured, [2, 2], &[(0, PxRect { x: 0, y: 0, w: 2, h: 2 })], [1, 1, 1])).collect();
        store.append(layers, Vec::new());
        store
    }

    fn keep_entry(id: u32, before: u8, after: u8) -> HistoryEntry {
        HistoryEntry::Keep(vec![KeepChange { key: key(id), before: Arc::new(vec![before; 4]), after: Arc::new(vec![after; 4]) }])
    }

    #[test]
    fn keep_steps_undo_and_redo_and_skip_a_vanished_layer() {
        let mut store = store_with(&[0]);
        let mut history = RemovalHistory::default();
        assert!(!history.can_undo() && !history.can_redo());
        store.set_keep(&key(0), Arc::new(vec![0; 4]));
        history.record(HistoryEntry::Keep(vec![
            KeepChange { key: key(0), before: Arc::new(vec![255; 4]), after: Arc::new(vec![0; 4]) },
            KeepChange { key: key(7), before: Arc::new(vec![255; 4]), after: Arc::new(vec![0; 4]) },
        ]));
        assert!(history.can_undo());
        assert_eq!(history.undo(&mut store), Some(vec![key(0), key(7)]));
        assert_eq!(*store.layer(&key(0)).expect("kept").keep, vec![255; 4], "undo restores the mask; the vanished key 7 is skipped");
        assert!(history.can_redo() && !history.can_undo());
        assert!(history.redo(&mut store).is_some());
        assert_eq!(*store.layer(&key(0)).expect("kept").keep, vec![0; 4]);
        assert!(history.undo(&mut store).is_some());
        history.record(keep_entry(0, 255, 9));
        assert!(!history.can_redo(), "a new step drops the redo stack");
    }

    #[test]
    fn a_params_step_swaps_parameters_and_pixels_and_keeps_the_mask() {
        let mut store = store_with(&[0]);
        store.set_keep(&key(0), Arc::new(vec![1, 2, 3, 4]));
        let before = ParamsState { params: store.layer(&key(0)).expect("a layer").params, patch: Arc::clone(&store.layer(&key(0)).expect("a layer").patch) };
        let mut params = before.params;
        params.strength = 1.2;
        let after = ParamsState { params, patch: Arc::new(RemovalPatch { restored: RgbImage::from_pixel(2, 2, Rgb([50, 50, 50])), written: vec![true; 4] }) };
        store.set_patch(&key(0), after.params, Arc::clone(&after.patch));
        let mut history = RemovalHistory::default();
        history.record(HistoryEntry::Params { key: key(0), before: before.clone(), after });
        assert!(history.undo(&mut store).is_some());
        let layer = store.layer(&key(0)).expect("a layer");
        assert_eq!(layer.params, before.params);
        assert!(Arc::ptr_eq(&layer.patch, &before.patch));
        assert_eq!(*layer.keep, vec![1, 2, 3, 4], "the mask is not part of a params step");
        assert!(history.redo(&mut store).is_some());
        assert!((store.layer(&key(0)).expect("a layer").params.strength - 1.2).abs() < 1e-6);
    }

    #[test]
    fn a_cut_step_swaps_the_cut_state_and_supersedes_no_redo() {
        let mut store = store_with(&[0]);
        store.set_cut(&key(0), CutState::Cut);
        store.set_cut(&key(0), CutState::ClearedByUser);
        let mut history = RemovalHistory::default();
        history.record(HistoryEntry::Cut { key: key(0), before: CutState::Cut, after: CutState::ClearedByUser });
        assert_eq!(history.bytes, 0, "a cut step holds no buffer");
        assert_eq!(history.undo(&mut store), Some(Vec::new()), "no pixel changes: a running redo stays");
        assert_eq!(store.layer(&key(0)).expect("a layer").class(), RemovalClass::TexturedCut);
        assert!(history.redo(&mut store).is_some());
        assert_eq!(store.layer(&key(0)).expect("a layer").cut, CutState::ClearedByUser);
        assert_eq!(store.layer(&key(0)).expect("a layer").class(), RemovalClass::Textured);
    }

    #[test]
    fn the_oldest_steps_go_past_the_limits() {
        let mut history = RemovalHistory::default();
        for n in 0..HISTORY_MAX_ENTRIES + 5 {
            history.record(keep_entry(u32::try_from(n).expect("small"), 0, 1));
        }
        assert_eq!(history.undo.len(), HISTORY_MAX_ENTRIES);
        assert_eq!(history.undo.front().map(HistoryEntry::keys), Some(vec![key(5)]), "the five oldest were dropped");
        let huge = usize::try_from(HISTORY_MAX_BYTES / 2).expect("fits");
        history.record(HistoryEntry::Keep(vec![KeepChange { key: key(99), before: Arc::new(vec![0; huge]), after: Arc::new(vec![0; huge]) }]));
        assert_eq!(history.undo.len(), 1, "a step of the whole byte budget leaves room for nothing else");
        assert!(history.bytes <= HISTORY_MAX_BYTES);
        history.clear();
        assert!(!history.can_undo() && history.bytes == 0);
    }
}
