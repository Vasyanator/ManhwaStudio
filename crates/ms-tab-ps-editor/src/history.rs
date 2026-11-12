/*
File: crates/ms-tab-ps-editor/src/history.rs

Purpose:
Undo/redo of the PS editor and the doc writers its edits go through. The tab keeps no undo stack of
its own: user layers record into the chapter's shared layer history inside `LayerDoc`
(`ms_models::layer_model::history`, shared with the typing tab, kept across page switches), and
`Клин` strokes into `CleanOverlaysModel`'s history, stamped with the layer history clock. One
keypress steps whichever of the two holds the most recent action: ONE chronology.

Key functions:
- `undo()` / `redo()` (pub): the undo gate, then `next_history_source` (the chronology rule) and
  either `doc_history_step` (+ re-projection of the shown page) or `clean_history_step` (+ in-place
  `Клин` refresh).
- `record_doc_edit()`, `settle_layer_placement()`: observer-style recording into the doc history.
- `own_deform()`: a placement's own mesh (never a transformation layer's materialized one).
- `write_clean_region_to_model()`: the one write-back path of `Клин` pixels (stamped).
- `write_group_meta()`, `write_text_visibility()`, `finish_group_opacity_gesture()`: doc-level
  writers that also record their step.
- `edit_doc_node()`, `flush_text_page()`, `refresh_view_if_doc_version_changed()`: doc mutation and
  re-projection helpers.

Notes:
A doc undo / redo persists its page itself (`UndoOutcome::persist`); this tab never persists after
one, it only refreshes its projection (and mirrors a raster delete / re-add into
`deleted_raster_uids`, which its doc-sourced page persist drops).

Chronology (`next_history_source`): undo compares the doc's top stamp (`peek_undo_seq`) with the
stamp of this tab's stroke on top of the clean stack (`peek_undo_stamp`); redo takes the older of
the two redo tops. Typing edits are doc entries, so they take part. An UNSTAMPED (cleaning-tab)
stroke on top of the clean stack is never undone here: the doc step runs if any and
`history_notice` says this tab's strokes beneath it are out of reach until it is undone in the
cleaning tab. A clean step applies only while its stamp is still on top (re-checked under the model
lock); on the shown page `refresh_clean_layer` refreshes `Клин` in place and the revision is adopted
under the write path's rule. Linear undo: a doc step recorded from PS drops this tab's stamped
strokes from the clean redo (`discard_stamped_redo`: the first stamped entry in redo order and
everything after it); a stamped stroke clears the doc redo (`LayerDoc::clear_redo`).
Gate (`history_blocker`): refused while a gesture lives only in this tab — a brush stroke union, a
text drag, an open layer / group opacity drag, an effects render in flight or queued — and, at the
key dispatch, while the pointer button is held (transform / deform drag).
Recording sites (inside the mutation's doc lock where possible; nothing when the doc refused or
nothing changed): raster pixels (`commit_pixel_region`, `RasterPixels`); placement (transform /
deform release and text drag through `settle_layer_placement` -> `LayerDoc::set_layer_placement`,
ONE `Geometry` step, tool gestures only when the press snapshot shows a change — never
`set_node_geometry` for a gesture, which would silently UNBIND a bound layer); adds
(`record_node_add`: panel add, copy / cut, rasterize) and deletes (`NodeLifecycle` with
`node_snapshot`; a cut also records one whole-image `RasterPixels` per cut source raster, a
rasterize is two steps); raster / text eye (`Visibility`); raster opacity (one `Opacity` per gesture,
`opacity_gesture`); group eye / opacity (`GroupMeta`, `group_opacity_gesture`). NOT undoable here:
merge-down, bake, effects, band / group reorders and grouping, base-layer visibility / opacity, the
active row; an older entry of a node they removed is skipped as `TargetGone`, one of a node they
changed applies its delta over the changed state.
`history_status_lines` feeds «Горячие клавиши»: the caption of the step each key would take
(`edit_op::layer_edit_kind_label` or a `Клин` stroke; a pixel step has one generic caption) and the
last notice. Keys (`handle_hotkeys`): Ctrl/Cmd+Z undo, Ctrl/Cmd+Shift+Z or Ctrl/Cmd+Y redo.
A child of the crate root (`lib.rs`); reaches the root's types, constants and imports through
`use super::*`.
*/

use super::*;

use ms_models::layer_model::history::{LayerEditOp, LayerEditKind, NodeGeometry, PagePersist, UndoOutcome};
use ms_models::layer_model::layer_doc::LayerDoc;
use ms_models::layer_model::manifest::DeformRec;
use ms_models::layer_model::surface::PlacementIntent;

/// Which way one history keypress walks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HistoryDir {
    Undo,
    Redo,
}

impl HistoryDir {
    /// Stable name for logs.
    fn name(self) -> &'static str {
        match self {
            HistoryDir::Undo => "undo",
            HistoryDir::Redo => "redo",
        }
    }
}

/// Which history holds the step one keypress takes ([`next_history_source`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HistorySource {
    /// The chapter's shared layer history in `LayerDoc` (PS and typing edits).
    Doc,
    /// A `Клин` stroke this tab made, in `CleanOverlaysModel`'s history.
    Clean,
}

/// The one-chronology rule: which history a keypress steps, from the stamps on top of the two stacks.
///
/// `doc_seq` is the doc entry's record stamp (`LayerDoc::peek_undo_seq` / `peek_redo_seq`);
/// `clean_stamp` is the stamp of this tab's `Клин` entry on top of the clean stack
/// (`peek_undo_stamp` / `peek_redo_stamp`; `None` when the top is empty or another writer's): the
/// layer history clock when the stroke was made. A doc entry stamped ABOVE a stroke's clock was
/// recorded after it. Undo takes the newer of the two; redo takes the one undone LAST, i.e. the
/// older of the two tops (a doc entry at or below the stroke's clock).
#[must_use]
pub(crate) fn next_history_source(dir: HistoryDir, doc_seq: Option<u64>, clean_stamp: Option<u64>) -> Option<HistorySource> {
    match (doc_seq, clean_stamp) {
        (None, None) => None,
        (Some(_), None) => Some(HistorySource::Doc),
        (None, Some(_)) => Some(HistorySource::Clean),
        (Some(seq), Some(stamp)) => {
            let doc_newer = seq > stamp;
            let doc = match dir {
                HistoryDir::Undo => doc_newer,
                HistoryDir::Redo => !doc_newer,
            };
            Some(if doc { HistorySource::Doc } else { HistorySource::Clean })
        }
    }
}

/// What the two histories offer one keypress: the stamps on top and whether the clean stack's top is
/// another writer's entry (a cleaning-tab stroke), which this tab never undoes.
#[derive(Debug, Clone, Copy, Default)]
struct HistoryTops {
    doc_seq: Option<u64>,
    doc_kind: Option<LayerEditKind>,
    clean_stamp: Option<u64>,
    clean_foreign: bool,
}

impl PsEditorTabState {
    /// Undoes this tab's most recent action and returns whether anything changed: the newest of the
    /// shared layer history's top entry (a PS or typing layer edit, possibly of a page not shown) and
    /// this tab's top `Клин` stroke. A cleaning-tab stroke on top of the clean history is never
    /// undone here (a notice says so in «Горячие клавиши»). Refused while a gesture of this tab is in
    /// flight (see `history_blocker`).
    pub fn undo(&mut self, project: &ProjectData) -> bool {
        self.history_step(HistoryDir::Undo, project)
    }

    /// Redoes the step undone last; the mirror of [`Self::undo`].
    pub fn redo(&mut self, project: &ProjectData) -> bool {
        self.history_step(HistoryDir::Redo, project)
    }

    /// The shared body of `undo` / `redo`: the gate, then the chronology rule.
    fn history_step(&mut self, dir: HistoryDir, project: &ProjectData) -> bool {
        if let Some(blocker) = self.history_blocker() {
            ms_log::trace_log!(cat::PS_EDITOR, "{} refused: {} in flight", dir.name(), blocker);
            return false;
        }
        let tops = self.history_tops(dir);
        // Only this tab's own strokes make the notice relevant: a cleaning-tab stroke above them
        // hides them from the chronology until it is undone in the cleaning tab.
        self.history_notice = (tops.clean_foreign && self.made_clean_strokes).then(|| {
            tf!(
                "ps_editor.hotkeys.foreign_clean_notice",
                layer = t!("ps_editor.layers.clean_base_name"),
                tab = t!("app.tab.cleaning")
            )
        });
        match next_history_source(dir, tops.doc_seq, tops.clean_stamp) {
            Some(HistorySource::Doc) => self.doc_history_step(dir, project),
            Some(HistorySource::Clean) => tops.clean_stamp.is_some_and(|stamp| self.clean_history_step(dir, stamp)),
            None => false,
        }
    }

    /// Why a history step must wait, or `None`. A step re-projects the page from the doc (or refreshes
    /// `Клин`), which would silently discard a gesture whose live state is still only in this tab: a
    /// brush stroke not yet committed, a text drag, or an opacity drag whose single undo step is
    /// recorded only when it ends; and an effects render in flight would land its job-start state on
    /// top of the step. Transform / deform drags are refused at the key dispatch instead
    /// (`handle_hotkeys`: pointer button held), because their press snapshots can outlive a gesture
    /// that ended without a release on the canvas.
    fn history_blocker(&self) -> Option<&'static str> {
        if self.brush_stroke_dirty.is_some() {
            Some("brush stroke")
        } else if self.dragging_text_layer.is_some() {
            Some("text drag")
        } else if self.opacity_gesture.is_some() {
            Some("layer opacity drag")
        } else if self.group_opacity_gesture.is_some() {
            Some("group opacity drag")
        } else if self.raster_effects_state.is_some() || self.pending_raster_effects.is_some() {
            Some("raster effects render")
        } else {
            None
        }
    }

    /// Reads the tops of both histories for `dir`, each under its own brief lock (never both at
    /// once). A poisoned lock reads as an empty history (logged).
    fn history_tops(&self, dir: HistoryDir) -> HistoryTops {
        let mut tops = HistoryTops::default();
        if let Some(doc) = self.layer_doc.as_ref() {
            match doc.lock() {
                Ok(guard) => {
                    (tops.doc_seq, tops.doc_kind) = match dir {
                        HistoryDir::Undo => (guard.peek_undo_seq(), guard.peek_undo_kind()),
                        HistoryDir::Redo => (guard.peek_redo_seq(), guard.peek_redo_kind()),
                    };
                }
                Err(_) => ms_log::runtime_log::log_error("[ps_editor] history: the shared layer doc lock is poisoned"),
            }
        }
        if let Some(model) = self.overlays_model.as_ref() {
            match model.lock() {
                Ok(locked) => {
                    let (stamp, any) = match dir {
                        HistoryDir::Undo => (locked.peek_undo_stamp(), locked.can_undo_overlay_history()),
                        HistoryDir::Redo => (locked.peek_redo_stamp(), locked.can_redo_overlay_history()),
                    };
                    tops.clean_stamp = stamp;
                    tops.clean_foreign = any && stamp.is_none();
                }
                Err(_) => ms_log::runtime_log::log_error("[ps_editor] history: the clean overlay model lock is poisoned"),
            }
        }
        tops
    }

    /// One step of the shared layer history: the doc applies and persists it; this tab then refreshes
    /// its projection when the step changed the shown page. Returns whether a step applied.
    fn doc_history_step(&mut self, dir: HistoryDir, project: &ProjectData) -> bool {
        let Some(doc) = self.layer_doc.clone() else {
            return false;
        };
        let result = {
            let Ok(mut guard) = doc.lock() else {
                ms_log::runtime_log::log_error(format!(
                    "[ps_editor] {}: the shared layer doc lock is poisoned; nothing was changed",
                    dir.name()
                ));
                return false;
            };
            let layers_dir = &project.paths.unsaved_layers_dir;
            let fallback_dir = Some(project.paths.layers_dir.as_path());
            match dir {
                HistoryDir::Undo => guard.undo(layers_dir, fallback_dir),
                HistoryDir::Redo => guard.redo(layers_dir, fallback_dir),
            }
        };
        match result {
            Ok(Some(outcome)) => {
                self.after_doc_history_step(&outcome);
                true
            }
            Ok(None) => false,
            Err(err) => {
                // The doc logged the failure and dropped that page's entries. A corrupt pixel payload
                // may still have changed the page, so the shown page is re-projected regardless.
                ms_log::runtime_log::log_warn(format!("[ps_editor] {}: {err}", dir.name()));
                let page_idx = err.page();
                if self.active_page_idx == Some(page_idx) {
                    self.materialize_text_runtime_from_doc(page_idx);
                    self.sync_view_from_doc(page_idx);
                }
                false
            }
        }
    }

    /// Brings the tab in line with an applied doc step: the deletion bookkeeping its page persist
    /// reads, then a re-projection of the shown page (which adopts the doc for every layer, since the
    /// gate guarantees no stroke is open).
    fn after_doc_history_step(&mut self, outcome: &UndoOutcome) {
        let page_idx = outcome.page;
        match &outcome.persist {
            // The doc saved the page without this raster; mirror the live delete's bookkeeping.
            PagePersist::WholePageDroppingRaster(uid) => {
                self.deleted_raster_uids.entry(page_idx).or_default().insert(uid.clone());
            }
            PagePersist::Text | PagePersist::WholePage | PagePersist::WholePageThenBandOrder => {}
        }
        if outcome.applied == LayerEditKind::AddLayer
            && let Some(set) = self.deleted_raster_uids.get_mut(&page_idx)
        {
            // A re-added raster must not be dropped again by the next page persist.
            for uid in &outcome.uids {
                set.remove(uid);
            }
        }
        ms_log::trace_log!(
            cat::PS_EDITOR,
            "history step applied page={} kind={} uids={} skipped={} shown={:?}",
            page_idx,
            outcome.applied.label_id(),
            outcome.uids.len(),
            outcome.skipped,
            self.active_page_idx
        );
        let shown = self.active_page_idx == Some(page_idx)
            && self.stack.as_ref().is_some_and(|s| s.page_idx() == page_idx);
        if shown {
            self.materialize_text_runtime_from_doc(page_idx);
            self.sync_view_from_doc(page_idx);
        }
    }

    /// One step of this tab's `Клин` strokes in the clean-overlay model's history, applied only while
    /// the model's top entry is still the stroke stamped `stamp` (re-checked under the model lock).
    /// When the step changed the shown page, the `Клин` layer is refreshed in place from the model; a
    /// step on another page is picked up by that page's next load. Returns whether the model moved.
    fn clean_history_step(&mut self, dir: HistoryDir, stamp: u64) -> bool {
        let Some(model) = self.overlays_model.clone() else {
            return false;
        };
        let Ok(mut locked) = model.lock() else {
            ms_log::runtime_log::log_error(format!(
                "[ps_editor] Клин {}: the clean overlay model lock is poisoned; nothing was changed",
                dir.name()
            ));
            return false;
        };
        let top = match dir {
            HistoryDir::Undo => locked.peek_undo_stamp(),
            HistoryDir::Redo => locked.peek_redo_stamp(),
        };
        if top != Some(stamp) {
            ms_log::trace_log!(cat::SYNC, "clean {} skipped: the top entry changed since it was read", dir.name());
            return false;
        }
        let shown_page = self.stack.as_ref().map(LayerStack::page_idx);
        let revision_before = locked.revision();
        let stamp_before = shown_page.and_then(|page| locked.page_change_revision(page));
        let moved = match dir {
            HistoryDir::Undo => locked.undo_overlay_history(),
            HistoryDir::Redo => locked.redo_overlay_history(),
        };
        if !moved {
            return false;
        }
        let Some(page_idx) = shown_page else {
            return true;
        };
        if locked.page_change_revision(page_idx) == stamp_before {
            ms_log::trace_log!(cat::SYNC, "clean {} changed another page; page {} untouched", dir.name(), page_idx);
            return true;
        }
        // The model's premultiplied display copy, the same pixels a page load builds the layer from.
        let refreshed = locked.get(page_idx).cloned();
        // Same adoption rule as `write_clean_region_to_model`: only when no foreign change was
        // pending, so a background writer's bump still triggers its reconciling reload.
        let adopt = (self.last_overlay_revision == revision_before).then(|| locked.revision());
        drop(locked);
        if self.refresh_clean_layer(page_idx, refreshed)
            && let Some(revision) = adopt
        {
            self.last_overlay_revision = revision;
        }
        true
    }

    /// Replaces the `Клин` layer's pixels of the shown page with `image` (the model's overlay, or
    /// transparent when the model holds none) and re-uploads it. Returns `false`, leaving the layer
    /// as it was, when the page is not shown or the overlay's size differs from the page (the legacy
    /// mismatch a page load answers with a transparent layer; logged, and the stale revision makes
    /// the next page sync reload it).
    fn refresh_clean_layer(&mut self, page_idx: usize, image: Option<ColorImage>) -> bool {
        let Some(stack) = self.stack.as_mut().filter(|s| s.page_idx() == page_idx) else {
            return false;
        };
        let page_size = stack.size();
        let image = image.unwrap_or_else(|| ColorImage::filled(page_size, Color32::TRANSPARENT));
        if image.size != page_size {
            ms_log::runtime_log::log_error(format!(
                "[ps_editor] Клин history step on page {page_idx}: the model overlay is {}x{} px, the \
                 editor page is {}x{} px; the layer was not refreshed",
                image.size[0], image.size[1], page_size[0], page_size[1]
            ));
            return false;
        }
        let Some(clean_id) = stack.layers().iter().find(|l| l.kind == LayerKind::Clean).map(|l| l.id) else {
            return false;
        };
        let Some(layer) = stack.layer_mut(clean_id) else {
            return false;
        };
        layer.base_image = image.clone();
        layer.image = image;
        layer.pixels_dirty = false;
        if let Some(cache) = self.render_cache.get_mut(&clean_id) {
            cache.mark_all_dirty();
        }
        true
    }

    /// The «Горячие клавиши» panel's description of what undo / redo act on now: the caption of the
    /// step each key would take under the one chronology (a layer edit's kind, or a `Клин` stroke),
    /// and the notice of the last keypress, if any. Takes each history's lock briefly.
    pub(crate) fn history_status_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for dir in [HistoryDir::Undo, HistoryDir::Redo] {
            let tops = self.history_tops(dir);
            let action = match next_history_source(dir, tops.doc_seq, tops.clean_stamp) {
                Some(HistorySource::Doc) => tops.doc_kind.map(|kind| edit_op::layer_edit_kind_label(kind).to_string()),
                Some(HistorySource::Clean) => {
                    Some(tf!("ps_editor.edit_op.clean_stroke", layer = t!("ps_editor.layers.clean_base_name")))
                }
                None => None,
            };
            if let Some(action) = action {
                lines.push(match dir {
                    HistoryDir::Undo => tf!("ps_editor.hotkeys.next_undo_status", action = action),
                    HistoryDir::Redo => tf!("ps_editor.hotkeys.next_redo_status", action = action),
                });
            }
        }
        if let Some(notice) = &self.history_notice {
            lines.push(notice.clone());
        }
        lines
    }

    /// The shared layer history's clock (`LayerDoc::history_clock`), the stamp of a `Клин` write; 0
    /// without a doc (no layer history to order against) or with a poisoned lock (logged).
    fn layer_history_clock(&self) -> u64 {
        match self.layer_doc.as_ref().map(|doc| doc.lock()) {
            Some(Ok(guard)) => guard.history_clock(),
            Some(Err(_)) => {
                ms_log::runtime_log::log_error("[ps_editor] the shared layer doc lock is poisoned; a Клин stroke is stamped 0");
                0
            }
            None => 0,
        }
    }

    /// Records `op` into the chapter's shared layer history, observer style: the edit has ALREADY
    /// been applied to the doc. A tab-local edit made without a resident doc page (the legacy
    /// fallbacks) has no doc twin to undo, so its op is not recorded.
    pub(crate) fn record_doc_edit(&self, op: LayerEditOp) {
        let Some(doc) = self.layer_doc.as_ref() else {
            return;
        };
        let Ok(mut guard) = doc.lock() else {
            ms_log::runtime_log::log_error(format!(
                "[ps_editor] the shared layer doc lock is poisoned; the {} step was not recorded",
                op.kind().label_id()
            ));
            return;
        };
        if guard.page(op.page()).is_none() {
            ms_log::trace_log!(cat::PS_EDITOR, "record skipped: page {} not resident in the doc", op.page());
            return;
        }
        guard.record_edit(op);
        drop(guard);
        self.end_clean_redo_future();
    }

    /// A NEW PS edit recorded in the doc history also ends this tab's redo future in the clean
    /// history: its own undone `Клин` strokes are dropped from the clean redo branch
    /// (`CleanOverlaysModel::discard_stamped_redo`; a cleaning-tab step redone before them stays).
    /// The mirror of the doc-redo clear in `write_clean_region_to_model`. Typing edits do not come
    /// here, so they leave the clean redo alone.
    pub(crate) fn end_clean_redo_future(&self) {
        let Some(model) = self.overlays_model.as_ref() else {
            return;
        };
        match model.lock() {
            Ok(mut locked) => {
                if locked.discard_stamped_redo() {
                    ms_log::trace_log!(cat::PS_EDITOR, "a new layer edit dropped the undone Клин strokes from redo");
                }
            }
            Err(_) => ms_log::runtime_log::log_error("[ps_editor] the clean overlay model lock is poisoned; its redo was not ended"),
        }
    }

    /// A NEW PS `Клин` stroke ends the redo future of the doc history as well (the clean model's own
    /// redo is already cleared by the stroke's record), so a redo never re-applies a layer edit
    /// undone before the stroke. The doc redo is cleared whole: it is one linear future.
    fn end_doc_redo_future(&self) {
        let Some(doc) = self.layer_doc.as_ref() else {
            return;
        };
        match doc.lock() {
            Ok(mut guard) => guard.clear_redo(),
            Err(_) => ms_log::runtime_log::log_error("[ps_editor] the shared layer doc lock is poisoned; its redo was not ended"),
        }
    }

    /// Writes the `Клин` base layer's CURRENT pixels over the page-space rect `(x, y, w, h)` back
    /// into the shared `CleanOverlaysModel`, and re-establishes `base_image == image` over the same
    /// rect.
    ///
    /// This is the ONE write-back path for every Clean-layer pixel edit (brush commit, cut,
    /// merge-into), so the rules below hold exactly once. The model records each accepted write in
    /// its own undo history, stamped with the layer history clock, which is how the one chronology
    /// of this tab's undo finds and orders it:
    /// - only the given rect is pushed — a ribbon page can be ~800x19000 px, so the whole buffer is
    ///   never sent (two full-page RGBA copies plus a tiled diff, on the GUI thread, under the lock
    ///   the autosave worker shares). The brush passes its stroke union, the cut the selection
    ///   bounds, a merge the upper layer's `page_footprint_rect` (the only region a merge changes);
    ///   an upper layer covering the whole page still costs a whole page;
    /// - `chunk` is a raw crop of the premultiplied `Layer::image`; the model converts it to
    ///   straight RGBA itself;
    /// - the model write happens FIRST and the local commit (`base_image` mirror, `pixels_dirty`)
    ///   only after the model accepted it — otherwise a rejected write would leave the edit alive
    ///   solely in this tab's stack, to die unnoticed at the next reload;
    /// - the write is REFUSED when `CleanOverlaysModel::overlay_size` (the page size the model
    ///   REMEMBERS and normalizes writes to) differs from the stack's page: `replace_region` would
    ///   scale the chunk into the model's size, landing a brush stroke scaled and misaligned. That
    ///   legacy mismatch is the case `page_loader` answers with a transparent page-sized `Клин`, so
    ///   it is a real state, and a silent rescale is exactly the incorrect fallback the project
    ///   forbids. A detached page (no buffer, size still remembered) is covered too;
    /// - `last_overlay_revision` is adopted IN THE SAME LOCK SCOPE, but ONLY when it still equals
    ///   the revision read just before our own write — i.e. when nothing foreign changed the model
    ///   while this tab was away. Adopting it unconditionally would swallow a background writer's
    ///   bump (the page manager's clean-attach worker is one) and permanently suppress the reload
    ///   that reconciles it, leaving the tab painting on stale pixels for the rest of the session
    ///   (this tab resyncs only on tab entry, which is why `canvas::overlay_runtime::
    ///   replace_overlay_region` may adopt unconditionally and this path may not).
    ///   Declining to adopt costs one redundant full-page reload at the next
    ///   `sync_view_from_canvas`; it never costs the user's work, which the model already holds and
    ///   the reload restores from `overlay_rgba`.
    /// - `pixels_dirty` is cleared: the shared model (and its autosave worker) owns Clean
    ///   persistence, and `persist_current_page` deliberately never writes base layers.
    ///
    /// Returns `true` when the model accepted the region. `false` means the stack is absent or on
    /// another page, the rect is empty after clamping, there is no Clean layer, no model is bound,
    /// the model's lock is poisoned, or the overlay size mismatched — the first three are ordinary
    /// no-ops, the rest are logged with context.
    pub(crate) fn write_clean_region_to_model(
        &mut self,
        page_idx: usize,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
    ) -> bool {
        // Phase 1 — crop the chunk out of the stack, mutating nothing. The local commit is phase 3,
        // after the model has actually taken the pixels.
        let Some(stack) = self.stack.as_ref() else {
            return false;
        };
        if stack.page_idx() != page_idx {
            return false;
        }
        let page_size = stack.size();
        let Some(clean) = stack.layers().iter().find(|l| l.kind == LayerKind::Clean) else {
            return false;
        };
        let clean_id = clean.id;
        // Clamp the requested rect into the layer image; an empty result is a no-op.
        let [iw, ih] = clean.image.size;
        let x0 = x.min(iw);
        let y0 = y.min(ih);
        let x1 = x.saturating_add(w).min(iw);
        let y1 = y.saturating_add(h).min(ih);
        if x0 >= x1 || y0 >= y1 {
            return false;
        }
        let (cw, ch) = (x1 - x0, y1 - y0);
        let mut pixels: Vec<Color32> = Vec::with_capacity(cw.saturating_mul(ch));
        for row in y0..y1 {
            let start = row * iw + x0;
            let Some(span) = clean.image.pixels.get(start..start + cw) else {
                // Clamped above, so this cannot happen; bail out instead of panicking.
                return false;
            };
            pixels.extend_from_slice(span);
        }
        let chunk = ColorImage::new([cw, ch], pixels);

        // Phase 2 — push to the shared model, stamped with the layer history clock (read under its
        // own brief lock BEFORE the model lock: never both at once) so the one chronology can order
        // this stroke against the layer edits.
        let stamp = self.layer_history_clock();
        let Some(model) = self.overlays_model.as_ref() else {
            ms_log::runtime_log::log_error(format!(
                "[ps_editor] no clean overlay model is bound; the Клин edit on page {page_idx} \
                 rect ({x0},{y0},{cw},{ch}) was not shared"
            ));
            return false;
        };
        let Ok(mut locked) = model.lock() else {
            ms_log::runtime_log::log_error(format!(
                "[ps_editor] clean overlay model lock poisoned; the Клин edit on page {page_idx} \
                 rect ({x0},{y0},{cw},{ch}) was not shared"
            ));
            return false;
        };
        // Refuse rather than let `replace_region` scale our chunk into a differently-sized overlay.
        // `overlay_size` is the REMEMBERED page size, which is what the model normalizes a write to;
        // a materialized-buffer check (`get`) would miss a detached page, where no buffer exists yet
        // the remembered size still drives the rescale.
        if let Some(model_size) = locked.overlay_size(page_idx)
            && model_size != page_size
        {
            drop(locked);
            ms_log::runtime_log::log_error(format!(
                "[ps_editor] clean overlay size mismatch on page {page_idx}: model has \
                 {}x{} px, the editor page is {}x{} px; the Клин edit was refused instead of \
                 being rescaled",
                model_size[0], model_size[1], page_size[0], page_size[1]
            ));
            return false;
        }
        // Read the revision BEFORE our write so the adoption below can tell our own bump apart from
        // a foreign one that landed while this tab was not syncing.
        let revision_before = locked.revision();
        let region = ms_models::clean_overlays_model::RegionPx { x: x0, y: y0, w: cw, h: ch };
        let accepted = locked.replace_region_stamped(page_idx, page_size, region, &chunk, stamp);
        // Same lock scope as the write: adopt the revision our own write just produced, so the next
        // `sync_view_from_canvas` does not mistake it for another tab's edit and reload the page.
        // Conditional on purpose — see the doc comment: if a foreign writer bumped the revision
        // while we were away, adopting now would hide that edit from the reload forever.
        if accepted && self.last_overlay_revision == revision_before {
            self.last_overlay_revision = locked.revision();
        }
        drop(locked);
        ms_log::trace_log!(
            cat::SYNC,
            "clean_write page={} rect=({},{},{},{}) accepted={} rev_before={} rev_known={}",
            page_idx,
            x0,
            y0,
            cw,
            ch,
            accepted,
            revision_before,
            self.last_overlay_revision
        );
        if !accepted {
            ms_log::runtime_log::log_error(format!(
                "[ps_editor] the clean overlay model rejected the Клин edit on page {page_idx} \
                 rect ({x0},{y0},{cw},{ch}); the local pixels were left uncommitted"
            ));
            return false;
        }
        // A new PS edit: the layer history's redo future ends too (one chronology).
        self.end_doc_redo_future();

        // Phase 3 — the model holds the write, so commit the local bookkeeping.
        self.made_clean_strokes = true;
        let Some(layer) = self.stack.as_mut().and_then(|s| s.layer_mut(clean_id)) else {
            return false;
        };
        // An editable layer keeps `base_image == image` once an edit is committed (the brush reads the
        // pre-stroke pixels from `base_image`), the same invariant a committed raster edit keeps.
        if layer.base_image.size == layer.image.size {
            for row in y0..y1 {
                let start = row * iw + x0;
                let (Some(src), Some(dst)) = (
                    layer.image.pixels.get(start..start + cw),
                    layer.base_image.pixels.get_mut(start..start + cw),
                ) else {
                    continue;
                };
                dst.copy_from_slice(src);
            }
        }
        layer.pixels_dirty = false;
        true
    }

    /// The composite meta of the stack group `group_uid`, or `None` when the stack has no such group.
    pub(crate) fn group_meta_value(&self, group_uid: &str) -> Option<GroupMetaValue> {
        self.stack
            .as_ref()
            .and_then(|s| s.group_by_uid(group_uid))
            .map(|g| GroupMetaValue {
                visible: g.visible,
                opacity: g.opacity,
            })
    }

    /// Writes a PS unified group's composite meta into the shared doc (`LayerDoc::set_group_meta`)
    /// and re-projects the stack from it. With `persist_now = Some(project)` the page save is enqueued
    /// at once (`route_to_doc`: a discrete eye toggle); with `None` persistence is deferred to the
    /// tab-switch / page-leave flush (`edit_doc_node`: live opacity drag steps). Without a resident
    /// doc page the stack group is written directly and the page marked dirty (the legacy local path;
    /// `persist_current_page` writes stack groups). Returns whether the doc took the edit (only then
    /// is it undoable).
    pub(crate) fn write_group_meta(
        &mut self,
        page_idx: usize,
        group_uid: &str,
        value: GroupMetaValue,
        persist_now: Option<&ProjectData>,
    ) -> bool {
        let edit = |doc: &mut LayerDoc| {
            if !doc.set_group_meta(page_idx, group_uid, value.visible, value.opacity) {
                // The stack group has no doc twin (or a NaN opacity reached here): the projection that
                // follows drops / keeps the stack group exactly as the doc says.
                ms_log::trace_log!(
                    cat::SYNC,
                    "write_group_meta: doc refused page={} uid={} opacity={}",
                    page_idx,
                    group_uid,
                    value.opacity
                );
            }
        };
        let routed = match persist_now {
            Some(project) => self.route_to_doc(page_idx, project, edit),
            None => self.edit_doc_node(page_idx, edit),
        };
        if !routed {
            if let Some(g) = self.stack.as_mut().and_then(|s| group_mut_by_uid(s, group_uid)) {
                g.visible = value.visible;
                g.opacity = value.opacity;
            }
            self.layers_dirty = true;
        }
        routed
    }

    /// Writes a text node's visibility into the shared doc (`LayerDoc::set_visibility`), records it
    /// as one undo step and re-projects the text runtimes from it. Returns `true` when the doc took
    /// the edit (the caller then owes the page a text save); `false` means no doc page was resident
    /// and only the local runtime changed (nothing to persist or undo: such a page has no doc text
    /// payload).
    pub(crate) fn write_text_visibility(&mut self, page_idx: usize, text_uid: &str, visible: bool) -> bool {
        let routed = self.edit_doc_node(page_idx, |doc| {
            let Some(before) = node_visible(doc, page_idx, text_uid) else {
                return;
            };
            doc.set_visibility(page_idx, text_uid, visible);
            if before != visible {
                doc.record_edit(LayerEditOp::Visibility {
                    page: page_idx,
                    uid: text_uid.to_owned(),
                    before,
                    after: visible,
                });
            }
        });
        if !routed && let Some(layer) = self.text_layers.iter_mut().find(|t| t.uid == text_uid) {
            layer.visible = visible;
        }
        routed
    }

    /// Closes an open group-opacity drag (`group_opacity_gesture`): records ONE
    /// `LayerEditOp::GroupMeta` for the whole gesture when the value actually moved. Called on the
    /// first panel frame without a group-opacity change, and before a drag on another group starts.
    pub(crate) fn finish_group_opacity_gesture(&mut self) {
        let Some((page_idx, group_uid, before)) = self.group_opacity_gesture.take() else {
            return;
        };
        let Some(after) = self.group_meta_value(&group_uid) else {
            return;
        };
        if (after.opacity - before.opacity).abs() > f32::EPSILON || after.visible != before.visible {
            self.record_doc_edit(LayerEditOp::GroupMeta {
                page: page_idx,
                group_uid,
                before,
                after,
            });
        }
    }

    /// Resolves a raster `LayerId` to its stable doc uid (the cross-tab identity).
    pub(crate) fn raster_uid(&self, id: LayerId) -> Option<String> {
        self.stack
            .as_ref()
            .and_then(|s| s.layer(id))
            .filter(|l| l.kind == LayerKind::Raster)
            .map(|l| l.uid.to_string())
    }

    /// Mutates the shared `LayerDoc` in memory for a high-frequency / live edit (e.g. an opacity
    /// slider or a visibility toggle) and re-projects, WITHOUT flushing to disk or bumping the
    /// revision — matching the legacy behavior where such edits persisted only on page-leave. Returns
    /// false (caller keeps its legacy local-only path) when no doc is wired or the page isn't resident.
    pub(crate) fn edit_doc_node<F>(&mut self, page_idx: usize, edit: F) -> bool
    where
        F: FnOnce(&mut ms_models::layer_model::layer_doc::LayerDoc),
    {
        let Some(doc) = self.layer_doc.clone() else {
            return false;
        };
        // Whether `edit` recorded a history step (the doc's history clock moved).
        let recorded;
        {
            let Ok(mut guard) = doc.lock() else {
                return false;
            };
            if guard.page(page_idx).is_none() {
                return false;
            }
            let revision_before = guard.page_revision(page_idx);
            let clock_before = guard.history_clock();
            edit(&mut guard);
            recorded = guard.history_clock() != clock_before;
            // Guarantee a cross-tab notification even if `edit` mutated node fields directly via
            // `node_mut` (which does not bump); skipped when a mutator already bumped THIS page, so
            // one edit (e.g. one opacity drag tick) is one revision step.
            if guard.page_revision(page_idx) == revision_before {
                guard.mark_page_changed(page_idx);
            }
        }
        if recorded {
            self.end_clean_redo_future();
        }
        // This edit only changed in-memory MODEL state (it deferred disk persistence to page-leave /
        // tab-switch), so the page now needs a flush on the next tab-switch.
        self.layers_dirty = true;
        self.sync_view_from_doc(page_idx);
        true
    }

    /// Flushes the shared doc's TEXT payload for `page_idx` into the staging `layers.json` (inline v3),
    /// after a PS-side text edit routed through `edit_doc_node`. Text-only — leaves rasters on disk
    /// untouched. The doc is the sole text writer; PS no longer writes `text_info.json`.
    pub(crate) fn flush_text_page(&mut self, page_idx: usize, project: &ProjectData) {
        let Some(doc) = self.layer_doc.clone() else {
            return;
        };
        let Ok(mut guard) = doc.lock() else {
            return;
        };
        // ASYNC text-only persist: enqueue to the background saver (falls back to sync flush when no
        // saver is enabled). The save-to-project/app-close barriers guarantee the enqueued text lands.
        if let Err(err) = guard.enqueue_page_text_save(
            page_idx,
            &project.paths.unsaved_layers_dir,
            Some(&project.paths.layers_dir),
        ) {
            ms_log::runtime_log::log_warn(format!("[ps_editor] doc text flush: {err}"));
        }
    }

    /// Per-frame cross-tab sync: re-project the active page when the shared `LayerDoc` changed THAT
    /// page (its `page_revision` advanced, or the active page differs from the last projected one)
    /// since this tab last projected. Any edit of the page in the typing tab (or our own that routed
    /// through the doc) advances its page revision; an edit of another page does not. This is the
    /// in-memory cross-tab path (replacing the old disk-revision bridge). Cheap when nothing changed:
    /// one lock and one map lookup.
    pub(crate) fn refresh_view_if_doc_version_changed(&mut self) {
        let Some(doc) = self.layer_doc.clone() else {
            return;
        };
        // No active page: nothing to project (re-checked next frame, still only a field read).
        let Some(page_idx) = self.active_page_idx else {
            return;
        };
        let current = match doc.lock() {
            Ok(guard) => (page_idx, guard.page_revision(page_idx)),
            Err(_) => return,
        };
        if Some(current) == self.last_projected_revision {
            return;
        }
        if self.dragging_text_layer.is_some() {
            return; // don't yank a layer out from under an in-progress drag
        }
        ms_log::trace_log!(
            cat::SYNC,
            "page_revision_changed old={:?} new={:?} -> reproject",
            self.last_projected_revision,
            current
        );
        // Materialize the text-layer RUNTIMES from the doc (so a text layer the typing tab just created
        // has a local `PsTextLayer` for the projection to reconcile onto — no disk read), then project
        // the shared doc over the stack rasters / text model / bands. `sync_view_from_doc` updates
        // `last_projected_revision` and keeps the live pixels of an open brush stroke.
        self.materialize_text_runtime_from_doc(page_idx);
        self.sync_view_from_doc(page_idx);
    }
}

/// Settles one placement gesture of raster / text node `uid` into the doc through the ONE placement
/// entry point, `LayerDoc::set_layer_placement` (`make_intent(current)` names the new placement), so
/// the doc resolves the layer's binding to a transformation layer and materializes it: a drag that
/// ends on a surface binds the layer and the warp appears on release (the drag itself previews the
/// flat affine placement). When `record`, ONE `LayerEditOp::Geometry` is recorded whose `before` is
/// the placement the doc held until now (the gesture mutated only the tab's runtime) and whose
/// `after` is what the doc resolved, binding included, so undo restores both.
///
/// An `Affine` intent whose transform and mesh equal the doc's current ones writes NOTHING (a click
/// without a move): re-resolving it could silently rebind or, with the materialized mesh as an own
/// mesh, unbind the layer. Nothing is recorded when the resolved placement equals the old one.
/// Returns whether the doc holds the intended placement; a refused write is logged.
pub(crate) fn settle_layer_placement(
    doc: &mut LayerDoc,
    page_idx: usize,
    uid: &str,
    make_intent: impl FnOnce(&NodeGeometry) -> PlacementIntent,
    record: bool,
) -> bool {
    let Some(current) = doc.node_geometry(page_idx, uid) else {
        ms_log::runtime_log::log_warn(format!(
            "[ps_editor] placement of {uid} on page {page_idx} not written: the node is not in the doc"
        ));
        return false;
    };
    let intent = make_intent(&current);
    if let PlacementIntent::Affine { transform, deform } = &intent
        && transform_eq(*transform, current.transform)
        && deform_eq(deform, &current.deform)
    {
        return true;
    }
    match doc.set_layer_placement(page_idx, uid, intent) {
        Ok(before) => {
            if record
                && let Some(after) = doc.node_geometry(page_idx, uid)
                && !geometry_eq(&before, &after)
            {
                doc.record_edit(LayerEditOp::Geometry {
                    page: page_idx,
                    uid: uid.to_owned(),
                    before,
                    after,
                });
            }
            true
        }
        Err(err) => {
            ms_log::runtime_log::log_warn(format!("[ps_editor] placement of {uid} on page {page_idx} not written: {err}"));
            false
        }
    }
}

/// The mesh of `geometry` that belongs to the layer itself: its deform grid when unbound, `None`
/// when it is bound to a transformation layer (that grid is the materialized result of the binding,
/// a cache the doc recomputes). An `Affine` placement intent carries this, because `Some(mesh)`
/// there means "own mesh", which the doc never binds.
#[must_use]
pub(crate) fn own_deform(geometry: &NodeGeometry) -> Option<DeformRec> {
    if geometry.surface_binding.is_some() {
        None
    } else {
        geometry.deform.clone()
    }
}

/// Adds `node` on top of `page_idx` and records the ADD as one `NodeLifecycle` step, with the node as
/// the doc now holds it (its Z included): undo deletes it, redo re-adds it at that Z. Returns whether
/// the doc took the node (a non-resident page refuses it; nothing is recorded then).
pub(crate) fn record_node_add(doc: &mut LayerDoc, page_idx: usize, node: ms_models::layer_model::layer_doc::LayerNode) -> bool {
    let uid = node.uid.clone();
    if !doc.add_node(page_idx, node) {
        return false;
    }
    if let Some(added) = doc.node_snapshot(page_idx, &uid) {
        doc.record_edit(LayerEditOp::node_lifecycle(page_idx, added, LifecycleDir::Added));
    }
    true
}

/// The doc visibility of node `uid` on `page_idx`, or `None` when the page or node is absent: the
/// `before` of a recorded eye toggle.
#[must_use]
pub(crate) fn node_visible(doc: &LayerDoc, page_idx: usize, uid: &str) -> Option<bool> {
    doc.page(page_idx)?.nodes.iter().find(|n| n.uid == uid).map(|n| n.visible)
}

/// Exact equality of two placements (`NodeGeometry` has no `PartialEq`): identical transform
/// scalars, structurally equal meshes and the same surface binding (a placement that only bound or
/// unbound the layer is a real change). Decides whether a settled gesture is worth an undo step.
#[must_use]
pub(crate) fn geometry_eq(a: &NodeGeometry, b: &NodeGeometry) -> bool {
    transform_eq(a.transform, b.transform) && deform_eq(&a.deform, &b.deform) && a.surface_binding == b.surface_binding
}

/// Exact equality of two affine placements (`TransformRec` has no `PartialEq`).
#[must_use]
fn transform_eq(a: TransformRec, b: TransformRec) -> bool {
    a.cx == b.cx && a.cy == b.cy && a.rotation == b.rotation && a.scale == b.scale
}
