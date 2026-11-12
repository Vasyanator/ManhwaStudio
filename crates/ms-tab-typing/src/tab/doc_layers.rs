/*
File: tab/doc_layers.rs

Purpose:
Unified layer-document integration for the typing tab: projecting the shared
`LayerDoc` into this tab's per-page runtime state and routing edits back to it.
Covers band-Z reordering (text + raster interleaved, one-step moves as well as the
absolute "directly above this node" placement a duplicate needs), page-size resolution,
raster-layer loading, doc<->tab sync/route helpers, single-raster drawing, unified
hit-testing, per-frame canvas bookkeeping, layout-editor state queries, and the
GPU-cache snapshot/eviction methods on `TypingTextOverlayLayer`.

Ordering is NOT decided here: `ms_models::layer_model::ordering` owns it. This file projects its
inputs (`bands_by_page` from `ordering::doc_page_bands`, `groups_by_page` from the doc page's PS
groups, each runtime's `group_uid` / `visible`), answers band-Z through `ordering::band_z`
(`raster_band_z` / `overlay_band_z`), hands the canvas its plan inputs (`page_composite_inputs`), and
lets the overlay hit-test (`topmost_overlay_at`) skip what `ordering::composite_plan` omits; the
«Слои» panel rows (`unified_layer_rows`) are the same plan's order, reversed. `text_composite_key` / `text_composite_item` / `raster_composite_item` are
the one mapping of a text overlay / raster layer onto the owner's key / item, shared by the canvas
(`tab/draw_page.rs`) and the export flatten (`tab/export.rs`), so the two cannot build different plans.

The doc funnel (`route_to_doc_reporting`) enforces the projection invariant (ARCHITECTURE §12): a
page whose projection is stale is re-projected BEFORE any runtime placement is reconciled into the
doc, so the doc wins over older runtime state. The eye and the ⬆/⬇ reorder record their undo steps
here (`tab/undo.rs`).

Notes:
Extracted verbatim from `tab.rs`. Methods are `pub(super)` so `tab.rs` and sibling
submodules of `tab` can use them. `use super::*;` pulls in the parent module's
types and imports. Struct/enum definitions and the rest of the big
`impl TypingTextOverlayLayer` block remain in `tab.rs`; these methods reach the
private items that stay there as descendants of module `tab`.

Contracts:
- `sync_from_doc` is doc-authoritative for text: it reconciles-OR-CREATES — a doc Text node with no
  local runtime is MATERIALIZED (`helpers::text_runtime_from_doc_node`, mirroring the PS editor's
  `sync_view_from_doc`), which is what shows the text of a MIGRATED chapter (its `text_info.json` is
  retired, so the legacy loader populates nothing). The runtime's PNG `file_name` is rebuilt
  deterministically by `ms_models::layer_model::persist::text_image_file_name(page, uid)` (the name the doc's text flush
  writes). Creation is additive (append), so existing overlay indices (`selected_overlay_idx`, the
  upload queue) stay valid across a sync. Legacy `TextGroup`s are flattened into per-text bands ON READ
  by `layer_doc::ensure_page_loaded`, preserving the page-Y visual order; text order is FULLY MANUAL —
  every text is pinned with an explicit Z on one axis with rasters (text may sit below a raster), new
  text lands on top (`doc.add_node` -> max Z + 1).
- Projection inputs per page: `bands_by_page` (`ordering::doc_page_bands`), `groups_by_page` (the doc
  page's PS groups; disk: `PageRasters::groups`), per runtime `group_uid` + the text node's `visible`.
  `maybe_reproject_from_doc_version` reruns `sync_from_doc` on every page-revision bump, so a PS group
  eye / opacity (`LayerDoc::set_group_meta`) or PS text eye (`set_visibility`) reaches the canvas and
  the export live. `projected_page_revision` keeps one entry per page (set by `sync_from_doc` / the
  adopt-only path, removed by the doc-less fallbacks of `ensure_raster_layers_for_page`): an edit of
  page A never makes page B read stale (`page_projection_current`), and a page the PS tab edited
  re-projects on its own first use (shown, flattened or exported). A text carries no opacity of its own
  (item opacity 1.0); only its PS group dims it.
- Text mask clip is doc-owned for re-projection: `sync_from_doc` projects a stored `Some(mask_clip)`
  onto an existing runtime (the menu toggle writes the doc at once).
- Hit-tests skip what the composite plan omits: `topmost_overlay_at` per overlay,
  `composited_raster_flags` for the raster entries, and `unified_topmost_pointer_target`
  (`mesh_geometry.rs`, pure, overlay wins ties) compares the two winners by `ordering::composite_rank`.
- «Слои» rows (`unified_layer_rows` -> `order_unified_layer_rows`): every layer of the page — text,
  image, raster — top first, in EXACTLY the canvas composite order reversed (the rows enter
  `ordering::composite_plan` as order-only items in the fill pass's input order: band Z, overlay above
  raster at equal Z, newest on top among equal ranks; hidden rows stay listed). The eye
  (`toggle_overlay_visibility`: `LayerDoc::set_visibility` through `route_to_doc_reporting`, persisted
  by the deferred text save, shared with the PS text eye, one `Visibility` undo step); ⬆/⬇ through
  `move_overlay_in_unified_z` / `move_raster_in_unified_z` -> the uid-based core
  `move_node_in_unified_z` + a band-order save job (`enqueue_page_band_order`, like the PS editor's
  band move, so a later flush never clobbers it: `merge_preserved_text_fields` keeps the pinned Z).
- `apply_band_order` PINS every text node of the page at an explicit Z (dissolving any remaining
  legacy text-group auto-order; harmless, `write_page_text_payload` forces `pinned` anyway) and leaves
  a band whose uid is not in the on-disk tree at its stale Z — so a band-order write needs a WHOLE-PAGE
  save enqueued first (`persist_current_page_rasters`). `place_node_directly_above_in_unified_z` (the
  duplicate) relies on that.
- NO RE-PROJECTION WHILE A RUNTIME HOLDS GEOMETRY THE DOC LACKS (`reconcile_page_text_geometry_into_doc`).
  Settled gestures reach the doc at settle, but deferred non-gesture placement edits (visibility-limit
  clamp, centering reconcile) live only in the runtime until the deferred text save; a structural doc
  edit before that save would re-project from the stale node, revert the edit, and the eager structural
  save would make it permanent. The reconcile pushes live text geometry FIRST — only while the page's
  projection is current; a stale one is re-projected before (the doc wins, ARCHITECTURE §12;
  `undo.rs::projection_stale`). Exactly two call sites cover every path: `route_to_doc_reporting` (every
  structural doc edit: delete, duplicate, ▲▼, raster transform / deform / mask clip, effects) and
  `persist_current_page_rasters` (writes doc -> disk WITHOUT the funnel; pre-flush of both band-order
  writers). It takes the already-locked document and writes only on a real difference, so it cannot
  recurse (unlike `sync_overlay_state_into_doc`), costs no extra re-projection and keeps
  `route_to_doc_reporting`'s "a no-op changes nothing" contract.
- Whole-project async page PRELOAD (export, save, flatten need every page; residency is otherwise lazy):
  `begin_preload_all_pages` spawns ONE worker that decodes every not-yet-resident page through
  `LayerDoc::decode_page_payload` (a `Send` pure fn) and streams the payloads; it and the per-page decode
  pass `doc_legacy_text_dir` (the GATED legacy `text_images/` dir: `Some` only for an un-migrated
  chapter; set once per chapter in `render_jobs::ensure_loader_started` via
  `migrate::manifest_has_inline_text`), so legacy uid-less overlays reach the doc with the DETERMINISTIC
  `text_payload::stable_overlay_uid` (matching this tab's loader, no double render) and a migrated
  chapter never re-reads a stale `text_info.json`. `drive_page_preload` (every frame from `draw`, and
  from the studio's `drive_pending_save_preload` while a save waits — then up to 8 pages per frame
  instead of `TYPING_PRELOAD_APPLY_BATCH` (4); idempotent, left as is) applies through the MEMOIZED
  `LayerDoc::insert_decoded_page` (an already-resident page discards the payload) then `sync_from_doc`,
  so a preload never clobbers a resident page's unsaved edits nor resurrects a session deletion; the
  user's raster/overlay selection is saved/restored around the loop. `all_pages_loaded` is the cheap
  residency predicate; `preload_all_pages_active` / `preload_all_pages_progress` feed «Подготовка
  страниц N/M». A page whose decode fails (corrupt `layers.json` / `page_*.json`, a worker panic dropping
  the sender) never becomes resident, so consumers gate on PASS COMPLETION, never on residency; the
  driver counts such errors and logs one aggregated warning (plus per-page detail).
- Testing note: the deterministic cores are unit-tested (`all_page_indices_resident` transitions, the
  memoized apply preserving edits and deletions,
  `export_overlay_snapshot_is_empty_before_residency_and_populated_after`). The full async drive (worker,
  channel, batched apply) and the export-deferral transition need an `egui::Context` and multi-frame
  polling and are exercised only through the GUI drive point; their risky invariants are covered
  against `insert_decoded_page`, `build_export_overlay_snapshots` and `masks_loaded_for_dir`.
*/

use super::*;

impl TypingTextOverlayLayer {
    /// Stores the app-owned shared unified layer document (see `layer_doc`).
    pub(super) fn set_layer_doc(
        &mut self,
        doc: std::sync::Arc<std::sync::Mutex<ms_models::layer_model::layer_doc::LayerDoc>>,
    ) {
        self.layer_doc = Some(doc);
    }

    /// Flattens the page's unified bands (from `self.bands_by_page`) into one `BandRef` per node,
    /// bottom-to-top, expanding each `TextGroup` band into its member text overlays as `PinnedText`
    /// refs sub-ordered by ascending page-Y (lower on the page = lower in the stack), mirroring
    /// `draw_composite`'s tiebreak and the PS unified order. Used to move a SINGLE text within (or out
    /// of) its text group: once flattened, every text owns its own pinned band so it can be reordered
    /// independently. (This is the per-page on-demand pinning the guardrail allows; the `layer_idx`
    /// grouping axis is untouched for other pages.)
    pub(super) fn flatten_page_bands_to_refs(
        &self,
        page_idx: usize,
    ) -> Vec<ms_models::layer_model::persist::BandRef> {
        use ms_models::layer_model::ordering::Band;
        use ms_models::layer_model::persist;
        let Some(bands) = self.bands_by_page.get(&page_idx) else {
            return Vec::new();
        };
        let mut sorted: Vec<&Band> = bands.iter().collect();
        sorted.sort_by_key(|b| b.z());
        let mut order: Vec<persist::BandRef> = Vec::new();
        for band in sorted {
            match band {
                Band::Raster { uid, .. } => order.push(persist::BandRef::Raster(uid.clone())),
                // A transformation layer keeps its own place in the order (it renders nothing).
                Band::Surface { uid, .. } => order.push(persist::BandRef::Surface(uid.clone())),
                Band::PinnedText { uid, .. } => {
                    order.push(persist::BandRef::PinnedText(uid.clone()));
                }
                Band::TextGroup { member_uids, .. } => {
                    let mut members = member_uids.clone();
                    members.sort_by(|a, b| {
                        let ya = self.overlay_page_y(a);
                        let yb = self.overlay_page_y(b);
                        ya.partial_cmp(&yb).unwrap_or(std::cmp::Ordering::Equal)
                    });
                    for uid in members {
                        order.push(persist::BandRef::PinnedText(uid));
                    }
                }
            }
        }
        order
    }

    /// Page-Y (vertical center) of an overlay by uid, for the page-Y sub-order of a text group.
    pub(super) fn overlay_page_y(&self, uid: &str) -> f32 {
        self.overlays
            .iter()
            .find(|o| o.uid == uid)
            .map_or(0.0, |o| o.center_page_px[1])
    }

    /// Moves an INDIVIDUAL text/image overlay one step in the page's UNIFIED band-Z order (text +
    /// raster interleaved), shared with the PS editor. `up` raises it toward the top, `down` lowers it.
    ///
    /// Routed exactly like the PS editor's band move: the page's bands are flattened so the target owns
    /// its own pinned band (a text inside a group is pinned OUT of the group's page-Y auto-order for
    /// this page only), the target is swapped one step, the new order is persisted as a band-order
    /// save job (`LayerDoc::enqueue_page_band_order`; pin + Z on disk — which a later text write then
    /// PRESERVES via `merge_preserved_text_fields`, so the reorder is never clobbered), and the SAME
    /// order is mirrored into the shared doc via `set_z_order` so both tabs re-project in step.
    pub(super) fn move_overlay_in_unified_z(
        &mut self,
        page_idx: usize,
        overlay_idx: usize,
        up: bool,
    ) {
        let Some(uid) = self.overlays.get(overlay_idx).map(|o| o.uid.clone()) else {
            return;
        };
        self.move_node_in_unified_z(page_idx, &uid, up);
    }

    /// Moves a RASTER one step in the page's unified band-Z order (text + raster interleaved). Resolves
    /// the raster's uid from `raster_layers_by_page[page][raster_idx]` and reuses the shared band-Z core.
    pub(super) fn move_raster_in_unified_z(
        &mut self,
        page_idx: usize,
        raster_idx: usize,
        up: bool,
    ) {
        let resolved = self
            .raster_layers_by_page
            .get(&page_idx)
            .and_then(|v| v.get(raster_idx))
            .map(|l| l.uid.clone());
        ms_log::trace_log!(
            cat::TYPING,
            "move_raster_in_unified_z page={} idx={} up={} uid={:?}",
            page_idx,
            raster_idx,
            up,
            resolved
        );
        let Some(uid) = resolved else {
            return;
        };
        self.move_node_in_unified_z(page_idx, &uid, up);
    }

    /// Uid-based core: moves the node `uid` (a raster, a text/image overlay or a transformation layer)
    /// one step in the page's
    /// unified band-Z order. Flattens the page's bands to per-node refs, swaps the target one step with
    /// its neighbour, persists the new band order (see [`Self::persist_unified_band_order`]), and
    /// mirrors the SAME order into the shared doc via `set_z_order`. Shared by the overlay and raster
    /// reorder entry points. A move that changed the doc's Z is recorded as ONE `ZOrder` undo step.
    pub(super) fn move_node_in_unified_z(&mut self, page_idx: usize, uid: &str, up: bool) {
        let before = self.doc_z_order_snapshot(page_idx);
        self.move_node_in_unified_z_unrecorded(page_idx, uid, up);
        self.record_z_order_change(page_idx, before);
    }

    /// The body of [`Self::move_node_in_unified_z`] without the undo record.
    fn move_node_in_unified_z_unrecorded(&mut self, page_idx: usize, uid: &str, up: bool) {
        use ms_models::layer_model::persist;
        let Some(primary) = self.layers_primary_dir.clone() else {
            return;
        };

        // Ensure every node the order names has a manifest record BEFORE the band order is applied:
        // `apply_band_order` silently SKIPS a band whose node is not yet in the manifest, so a raster's
        // (or a not-yet-written text's) new Z would never reach disk and would revert on the next
        // reload. Enqueueing the whole-page save first is sufficient: the saver applies the page's jobs
        // in FIFO order and runs the band order (a structural edit) after the raster and text parts.
        self.persist_current_page_rasters(page_idx);

        // Flatten to per-node bands, then swap the target one step with its neighbour.
        let mut order = self.flatten_page_bands_to_refs(page_idx);
        let n_raster_bands = order
            .iter()
            .filter(|b| matches!(b, persist::BandRef::Raster(_)))
            .count();
        let target_pos = order.iter().position(|b| {
            matches!(
                b,
                persist::BandRef::PinnedText(u) | persist::BandRef::Raster(u) | persist::BandRef::Surface(u) if u == uid
            )
        });
        ms_log::trace_log!(
            cat::TYPING,
            "move_node_in_unified_z uid={} up={} order_len={} raster_bands={} target_pos={:?}",
            uid,
            up,
            order.len(),
            n_raster_bands,
            target_pos
        );
        let Some(i) = target_pos else {
            return;
        };
        let j = if up { i + 1 } else { i.wrapping_sub(1) };
        if (up && j >= order.len()) || (!up && i == 0) {
            ms_log::trace_log!(
                cat::TYPING,
                "move_node_in_unified_z uid={} at-end i={} len={} -> no-op",
                uid,
                i,
                order.len()
            );
            return; // already at the requested end
        }
        order.swap(i, j);

        self.persist_unified_band_order(page_idx, &primary, &order, uid);
    }

    /// Persists `order` (bottom-to-top) as the page's unified band order and mirrors it into every place
    /// this tab reads Z from. The shared tail of the band-order writers (and of the doc-first raster
    /// create, which uses it to align the on-disk Z with the doc's).
    ///
    /// With a shared doc the write is a band-order save job (`LayerDoc::enqueue_page_band_order`, applied
    /// by the background saver after the page's earlier raster / text parts; synchronous
    /// `persist::save_page_band_order` only when no saver is enabled). Without a doc it is the
    /// synchronous `persist::save_page_band_order`. On success the cached bands for `page_idx` are
    /// dropped and the SAME order is mirrored into the shared doc via `set_z_order` — together with the
    /// pin state `apply_band_order` writes (every listed text pinned, every other text unpinned, the
    /// group-owned flag untouched) via `set_text_pin_meta`, because the PS editor reads its pin meta
    /// from the doc — so the doc (and, through its version bump, the PS tab) re-projects without a disk
    /// round-trip. When no doc is wired or the page is not resident, the cached rasters are dropped too
    /// so they reload from disk instead. A write failure is logged and leaves both the disk order and
    /// the projections untouched. `uid` names the node the reorder was about and only feeds the trace
    /// log.
    pub(super) fn persist_unified_band_order(
        &mut self,
        page_idx: usize,
        primary: &Path,
        order: &[ms_models::layer_model::persist::BandRef],
        uid: &str,
    ) {
        use ms_models::layer_model::persist;
        let fallback = self.layers_fallback_dir.clone();
        let written = match self.layer_doc.clone() {
            Some(doc) => match doc.lock() {
                Ok(mut guard) => guard.enqueue_page_band_order(page_idx, primary, fallback.as_deref(), order.to_vec()),
                Err(_) => Err("the shared layer document lock is poisoned".to_string()),
            },
            None => persist::save_page_band_order(primary, page_idx, order),
        };
        match written {
            Ok(()) => {
                // Drop the cached bands so the next projection rebuilds the new pinned-band order.
                self.bands_by_page.remove(&page_idx);
                // Mirror the SAME order into the shared doc so it (and, via its version bump, the PS
                // tab) re-projects without a disk round-trip.
                let node_order: Vec<String> = order
                    .iter()
                    .filter_map(|b| match b {
                        persist::BandRef::Raster(u) | persist::BandRef::PinnedText(u) | persist::BandRef::Surface(u) => {
                            Some(u.clone())
                        }
                        persist::BandRef::TextGroup(_) => None,
                    })
                    .collect();
                let pinned_texts: std::collections::HashSet<&str> = order
                    .iter()
                    .filter_map(|b| match b {
                        persist::BandRef::PinnedText(u) => Some(u.as_str()),
                        persist::BandRef::Raster(_) | persist::BandRef::TextGroup(_) | persist::BandRef::Surface(_) => None,
                    })
                    .collect();
                let routed = self.route_to_doc(page_idx, |doc| {
                    doc.set_z_order(page_idx, &node_order);
                    // Mirror `apply_band_order`'s pin rewrite: it unpins every text node on the page and
                    // re-pins exactly the listed ones, leaving `pinned_by_group` as it was.
                    let text_pins: Vec<(String, bool)> = doc
                        .page(page_idx)
                        .map(|page| {
                            page.nodes
                                .iter()
                                .filter(|n| {
                                    matches!(n.kind, ms_models::layer_model::layer_doc::NodeKind::Text)
                                })
                                .map(|n| (n.uid.clone(), n.text_pinned_by_group))
                                .collect()
                        })
                        .unwrap_or_default();
                    for (text_uid, by_group) in text_pins {
                        let pinned = pinned_texts.contains(text_uid.as_str());
                        doc.set_text_pin_meta(page_idx, &text_uid, pinned, by_group);
                    }
                });
                ms_log::trace_log!(
                    cat::TYPING,
                    "move_node_in_unified_z persisted+routed uid={} node_order_len={} routed={}",
                    uid,
                    node_order.len(),
                    routed
                );
                if !routed {
                    // No doc wired / page not resident: drop the raster cache too so it reloads.
                    self.raster_layers_by_page.remove(&page_idx);
                    self.invalidate_pending_page_loads();
                }
            }
            Err(e) => ms_log::runtime_log::log_warn(format!(
                "не удалось изменить порядок слоя в общем Z: {e}"
            )),
        }
    }

    /// Moves the node `uid` so it sits DIRECTLY ABOVE `anchor_uid` in the page's unified band-Z order,
    /// leaving every other band's relative order untouched. Used by layer duplication, where the copy is
    /// added on TOP of the stack and must drop back to just above its source.
    ///
    /// A save of the WHOLE page — rasters AND text — is enqueued first
    /// ([`Self::persist_current_page_rasters`]), ahead of the band order in the saver's FIFO, and that
    /// is load-bearing for BOTH kinds: `persist::apply_band_order` resolves every band against the
    /// ON-DISK node list and silently leaves a node it cannot find at its stale `z`. The order written
    /// here is the FLATTENED page, so it renumbers rasters as well as text; saving only the text would
    /// renumber the text around rasters whose `z` never moved, desyncing the two on disk (correct on
    /// canvas via the doc mirror, snapped back on the next reload). Same pre-save, same reason, as
    /// [`Self::move_node_in_unified_z`].
    ///
    /// **Pinning side effect** (shared with the ▲▼ reorder, and NOT specific to this helper):
    /// `apply_band_order` unpins every text node on the page and re-pins only the ones the order lists,
    /// so writing a band order PINS all of that page's text at explicit Zs and dissolves any remaining
    /// legacy text-group auto-ordering on it. For ▲▼ that is the user's explicit request; here it rides
    /// along with a duplicate, which is not — it is accepted because text is fully-manual
    /// pinned-with-explicit-Z anyway (`write_page_text_payload` forces `pinned` on every write), so the
    /// visual order is unchanged either way.
    ///
    /// **GUI thread**: nothing here writes synchronously while a background saver is enabled — the page
    /// save and the band order are both saver jobs, and the saver applies them in enqueue order, so the
    /// order is always applied against a manifest that already contains the node it is ordering.
    ///
    /// A no-op when no staging dir is wired (logged — the copy then keeps the top of the stack), when
    /// either uid has no band on the page, or when the node already sits directly above the anchor —
    /// which is exactly the case of an anchor that was itself the topmost band.
    pub(super) fn place_node_directly_above_in_unified_z(
        &mut self,
        page_idx: usize,
        anchor_uid: &str,
        uid: &str,
    ) {
        use ms_models::layer_model::persist;
        let Some(primary) = self.layers_primary_dir.clone() else {
            ms_log::runtime_log::log_warn(
                "[typing] layer order: no staging layers dir is wired, so the new layer keeps the top \
                 of the layer stack instead of dropping to just above its source.",
            );
            return;
        };
        // See the doc comment: EVERY node this order names — the new text node included — must already
        // exist in the manifest when the order is applied, or `apply_band_order` leaves it at its stale
        // z. The whole-page save writes both rasters and text, which is exactly the set
        // `flatten_page_bands_to_refs` emits bands for, and it is enqueued ahead of the band order.
        self.persist_current_page_rasters(page_idx);

        let mut order = self.flatten_page_bands_to_refs(page_idx);
        let position = |order: &[persist::BandRef], want: &str| {
            order.iter().position(|band| {
                matches!(
                    band,
                    persist::BandRef::PinnedText(u) | persist::BandRef::Raster(u) if u == want
                )
            })
        };
        let (Some(from), Some(anchor)) = (position(&order, uid), position(&order, anchor_uid)) else {
            ms_log::trace_log!(
                cat::TYPING,
                "place_node_directly_above_in_unified_z page={} uid={} anchor={} -> band(s) missing",
                page_idx,
                uid,
                anchor_uid
            );
            return;
        };
        // Target index AFTER the node itself is taken out of the order: removing it shifts every later
        // band down by one, so an anchor above the node lands at `anchor - 1` and one below stays put.
        let to = if from < anchor { anchor } else { anchor + 1 };
        if from == to {
            return; // already directly above the anchor
        }
        let band = order.remove(from);
        order.insert(to, band);
        self.persist_unified_band_order(page_idx, &primary, &order, uid);
    }

    /// Once-per-frame check: if the shared `LayerDoc` changed `current_page` since we last projected
    /// it (its `LayerDoc::page_revision` differs from that page's `projected_page_revision` entry),
    /// and we are idle (not loading/saving), re-project that page from the doc.
    ///
    /// The doc is the in-memory source of truth shared with the PS tab, so any edit of the page there
    /// (or our own that routed through the doc) advances its page revision; we just
    /// `sync_from_doc(current_page)` to rebuild this tab's projections. This is the in-memory cross-tab
    /// sync (no disk reload, no revision Arc). An edit of ANOTHER page leaves this page's revision
    /// alone, so it costs no re-projection here; that page is re-projected on its own when it is next
    /// shown, flattened or exported.
    pub(super) fn maybe_reproject_from_doc_version(&mut self, current_page: usize) {
        let Some(doc) = self.layer_doc.clone() else {
            return;
        };
        // Don't fight in-flight work; we'll pick the change up on a later frame.
        if self.loading_rx.is_some()
            || self.save_rx.is_some()
            || self.create_render_state.is_some()
            || self.create_raster_state.is_some()
            || self.raster_effects_state.is_some()
            || self.edit_render_rx.is_some()
        {
            return;
        }
        let Ok(guard) = doc.lock() else {
            return;
        };
        let projected = self.projected_page_revision.get(&current_page).copied();
        let revision = guard.page_revision(current_page);
        if projected == Some(revision) {
            return;
        }
        if guard.page(current_page).is_some() {
            ms_log::trace_log!(
                cat::SYNC,
                "reproject_from_doc page={} old_revision={:?} new_revision={} resident=true",
                current_page,
                projected,
                revision
            );
            self.sync_from_doc(current_page, &guard);
        } else {
            // The current page is not resident (e.g. just evicted by a self-write that will reload it
            // shortly). Adopt the revision so we don't spin; the page-load path re-projects on arrival.
            ms_log::trace_log!(
                cat::SYNC,
                "reproject_from_doc page={} old_revision={:?} new_revision={} resident=false adopt_only",
                current_page,
                projected,
                revision
            );
            self.projected_page_revision.insert(current_page, revision);
        }
    }

    /// True when this tab's projection of `page_idx` reflects the shared `LayerDoc`'s current
    /// revision of that page, i.e. a composite built from it now would not be stale. True when no doc
    /// is wired; when the page is not resident in the projection (`build_page_job` then projects it
    /// fresh from the doc); or when the page was last projected at its current page revision. An edit
    /// of another page never makes it read stale. False while a doc
    /// edit made elsewhere (the PS tab) still awaits [`Self::maybe_reproject_from_doc_version`] for
    /// this page. A poisoned doc lock reads as current: nothing can re-project from it any more, so
    /// waiting on it would block a caller forever; the composite then uses the last projection,
    /// exactly as the project export does.
    pub(super) fn page_projection_current(&self, page_idx: usize) -> bool {
        let Some(doc) = self.layer_doc.as_ref() else {
            return true;
        };
        if !self.raster_layers_by_page.contains_key(&page_idx) {
            return true;
        }
        doc.lock().map_or(true, |guard| self.projected_page_revision.get(&page_idx) == Some(&guard.page_revision(page_idx)))
    }

    /// Off-draw driver of the cross-tab sync, for callers that compose while this tab is NOT drawn
    /// (the image-set flatten-to-file). Polls every in-flight job that makes
    /// [`Self::maybe_reproject_from_doc_version`] back off (placement save, create / effects / edit
    /// renders — the same non-blocking polls `draw` runs), then re-projects `page_idx` (the page
    /// about to be composed, not necessarily the canvas's current one) when the doc moved since that
    /// page was projected. Safe to run in the same frame as `draw` (every poll is a `try_recv`; a
    /// result is applied exactly once by whichever caller sees it first).
    pub(super) fn drive_doc_sync_without_draw(&mut self, ctx: &egui::Context, page_idx: usize) {
        self.poll_doc_sync_blockers(ctx);
        self.maybe_reproject_from_doc_version(page_idx);
    }

    /// The whole-project export's form of [`Self::drive_doc_sync_without_draw`]: polls the same
    /// in-flight jobs once, then re-projects EVERY page of `project` whose projection lags the shared
    /// `LayerDoc` (a page already resident is never re-read by `build_page_job`, so a PS-tab edit
    /// made after its projection would otherwise be exported stale). Returns true when every page's
    /// projection is current ([`Self::page_projection_current`]); false while an in-flight job still
    /// holds a re-projection back — the caller then defers the export and calls this again on a later
    /// frame (never blocks). Each lagging page costs one in-memory `sync_from_doc` on the GUI thread
    /// (no I/O, but it clones the page's display images), so callers evaluate it LAST, only once the
    /// cheap export gates hold (`export_dispatch_ready`): during the whole-chapter preload every
    /// applied page is still being inserted and projected, so syncing before it drained is wasted
    /// work at best.
    ///
    /// Nothing is restored afterwards, deliberately: this is the same per-page sync `draw` runs on a
    /// page switch, and its selection effects are the correct ones — the tracked raster indices are
    /// remapped to their uid's new position (restoring the old index would retarget the selection,
    /// transform and drag to a different raster after a PS-tab reorder / delete), and a
    /// `pending_select_raster_uid` resolves only on the page its just-created raster belongs to.
    pub(super) fn drive_doc_sync_for_export(&mut self, ctx: &egui::Context, project: &ProjectData) -> bool {
        self.poll_doc_sync_blockers(ctx);
        let mut all_current = true;
        for page in &project.pages {
            self.maybe_reproject_from_doc_version(page.idx);
            all_current &= self.page_projection_current(page.idx);
        }
        all_current
    }

    /// Polls every in-flight job that makes [`Self::maybe_reproject_from_doc_version`] back off
    /// (placement save, create / effects / edit renders) — the same non-blocking `try_recv` polls
    /// `draw` runs — for the off-draw sync drivers above. A create status raised by one of them
    /// starts its display time on the next drawn frame (`polling_off_draw`).
    fn poll_doc_sync_blockers(&mut self, ctx: &egui::Context) {
        self.polling_off_draw = true;
        // The "did anything change" flags only drive `draw`'s repaint; every off-draw caller requests
        // a repaint itself while it is not ready.
        self.poll_save_jobs(ctx);
        self.poll_create_overlay_jobs(ctx);
        self.poll_create_raster_jobs(ctx);
        self.poll_raster_effects_jobs(ctx);
        self.poll_edit_overlay_jobs(ctx);
        self.polling_off_draw = false;
    }

    /// The tab's `StudioTab::poll_background` body: applies finished doc-first jobs (create
    /// overlay / raster, raster effects, edit renders — each writes the shared `LayerDoc` when
    /// polled — and the placement save, whose poll re-fires a parked save) even while the typing
    /// tab is not drawn, so the PS editor sees them and a parked write is not stranded until the
    /// user returns. Polling only, no re-projection (that stays with `draw` and the explicit
    /// off-draw drivers). Returns whether any of those jobs is still in flight: their workers wake
    /// no frame, so the caller keeps a slow repaint going meanwhile.
    pub(super) fn poll_doc_jobs_in_background(&mut self, ctx: &egui::Context) -> bool {
        self.poll_doc_sync_blockers(ctx);
        self.save_rx.is_some()
            || self.create_render_state.is_some()
            || self.create_raster_state.is_some()
            || self.raster_effects_state.is_some()
            || self.edit_render_rx.is_some()
    }

    /// Page pixel size `[w, h]` for `page_idx`, resolved lazily from the cached page image path
    /// (header-only `image_dimensions`) and memoized. Used for legacy-overlay uv→px decoding when the
    /// page is handed to the shared doc. Falls back to `[1, 1]` when unknown.
    pub(super) fn page_size_px(&mut self, page_idx: usize) -> [usize; 2] {
        if let Some(size) = self.page_sizes_px.get(&page_idx) {
            return *size;
        }
        let size = self
            .page_image_paths
            .get(&page_idx)
            .and_then(|path| image::image_dimensions(path).ok())
            .map(|(w, h)| [w as usize, h as usize])
            .unwrap_or([1, 1]);
        self.page_sizes_px.insert(page_idx, size);
        size
    }

    /// Pixel sizes for EVERY page of the chapter (memoized via [`Self::page_size_px`]). The shared doc
    /// needs the full map — not just the loaded page — because the legacy absolute-ribbon migration
    /// recovers a chapter-wide ribbon scale from every page's aspect ratio.
    pub(super) fn page_sizes_map(&mut self) -> HashMap<usize, [usize; 2]> {
        let pages: Vec<usize> = self.page_image_paths.keys().copied().collect();
        let mut out = HashMap::with_capacity(pages.len());
        for idx in pages {
            out.insert(idx, self.page_size_px(idx));
        }
        out
    }

    /// (Re)loads the PS raster layers for `page_idx` if not already cached for it, BLOCKING on the
    /// disk read and decode (`page_residency::load_page_from_disk`). For actions that need the page
    /// resident at once (raster creation, the export / flatten residency pass); the canvas draw and
    /// the «Слои» panel use the non-blocking `request_page_residency` instead.
    ///
    /// With a shared `LayerDoc`, decodes the full page payload before acquiring the doc lock, then
    /// inserts it with a brief lock and projects the doc-authoritative state. If that decode cannot
    /// produce a resident doc page, falls back to the disk-backed cache (`apply_page_load`).
    pub(super) fn ensure_raster_layers_for_page(&mut self, page_idx: usize) {
        if self.raster_layers_by_page.contains_key(&page_idx) {
            return;
        }
        let Some(request) = self.page_load_request(page_idx) else {
            self.insert_empty_page_projection(page_idx);
            return;
        };
        // The legacy ribbon migration requires every page's aspect ratio, not just this page.
        let page_sizes = if request.with_doc { self.page_sizes_map() } else { HashMap::new() };
        let outcome = load_page_from_disk(&request, &page_sizes);
        self.apply_page_load(&request, outcome);
    }

    /// Rebuilds the per-page projections (`raster_layers_by_page`, `overlays`, `bands_by_page`) for
    /// `page_idx` from the resident `LayerDoc` page, which is the source of truth for MODEL state
    /// (transform, deform, effects, display pixels, render_data, z, visibility, opacity, group).
    ///
    /// Runtime/GPU/UI state is kept LOCAL and matched to nodes by `uid`:
    /// - Rasters: a fresh `TypingRasterLayer` per doc Raster node; the GPU texture is preserved
    ///   across rebuilds via `raster_texture_generations` and only dropped (forcing re-upload) when
    ///   the node's `generation` changed.
    /// - Overlays: each doc Text node is reconciled onto the existing `TypingOverlayRuntime` with the
    ///   same uid — its MODEL fields are updated from the node while runtime fields (texture, upload
    ///   state, payload tracking) are preserved; the GPU texture is re-uploaded only on a generation
    ///   change. A stored `Some(mask_clip)` is projected too (doc-owned since the menu toggle writes
    ///   it at once; a change re-clips the texture). Runtime REMOVAL stays owned by
    ///   `remove_overlay` / `remove_overlay_runtime` (an undo that deleted the node) / the disk
    ///   loader, so the projected overlay indices are stable across a sync.
    /// - Bands: `ordering::doc_page_bands` (one `Raster`/`PinnedText` band per node at its node `z`);
    ///   groups: the page's PS unified groups (`groups_by_page`), the composite plan's group fold.
    pub(super) fn sync_from_doc(
        &mut self,
        page_idx: usize,
        doc: &ms_models::layer_model::layer_doc::LayerDoc,
    ) {
        use ms_models::layer_model::layer_doc::NodeBody;
        let _sync_span = ms_log::trace_scope!(
            cat::SYNC,
            "sync_from_doc page={} page_revision={}",
            page_idx,
            doc.page_revision(page_idx)
        );
        let Some(page) = doc.page(page_idx) else {
            return;
        };
        // --- Transformation layers first: the layers bound to one whose shape changed (or that
        // appeared / vanished) re-clip below. ---
        let changed_surfaces = self.transform_layers.project_page(page_idx, &page.nodes);

        // --- Rasters: one projected layer per doc Raster node, texture preserved by generation. ---
        // Capture the OLD positional → uid mapping before the rebuild. `selected_raster_idx`,
        // `transform_mode_raster_idx`, and `raster_drag_state.raster_idx` are positions into THIS page's
        // raster list, which `sync_from_doc` rebuilds in z-order every reproject. After a raster reorder
        // (⬆/⬇, or a PS reorder that reprojects), a positional index would point at a DIFFERENT raster, so
        // a transform/delete would hit the wrong layer. We resolve each tracked index to its uid here and
        // remap to the uid's NEW position after the rebuild (clearing it if the raster is gone).
        let prev_raster_uids: Vec<String> = self
            .raster_layers_by_page
            .get(&page_idx)
            .map(|layers| layers.iter().map(|l| l.uid.clone()).collect())
            .unwrap_or_default();
        // Only capture the selected raster's uid when the selection BELONGS to this page; otherwise
        // `prev_raster_uids` (this page's list) would resolve the wrong uid for a selection on another
        // page and the remap below would retarget the selection to a stranger raster.
        let selected_raster_uid = self
            .selected_raster_idx
            .filter(|_| self.selected_raster_page == Some(page_idx))
            .and_then(|i| prev_raster_uids.get(i).cloned());
        let transform_raster_uid = self
            .transform_mode_raster_idx
            .and_then(|i| prev_raster_uids.get(i).cloned());
        let drag_raster_uid = self
            .raster_drag_state
            .as_ref()
            .and_then(|d| prev_raster_uids.get(d.raster_idx).cloned());
        // Same treatment for an open RASTER move session (`tab/move_layer.rs`): a reproject can land
        // mid-gesture (a PS-tab edit bumps the doc version), and without the uid remap the session
        // would keep writing — and persisting — a positional index that now names a stranger raster.
        let move_raster_uid = self.move_session.as_ref().and_then(|session| {
            match session.target {
                TypingLayerMoveTarget::Raster(idx) if session.page_idx == page_idx => {
                    prev_raster_uids.get(idx).cloned()
                }
                TypingLayerMoveTarget::Raster(_) | TypingLayerMoveTarget::Overlay(_) => None,
            }
        });

        // Texture, binding and mesh of each projected raster: a texture also carries the outline clip
        // of a warp-enabled binding, so it is kept only while the clip it was cut with still holds.
        type PrevRaster = (egui::TextureHandle, Option<ms_models::layer_model::manifest::SurfaceBindingRec>, Option<Vec<[f32; 2]>>);
        let mut prev_rasters: HashMap<String, PrevRaster> = self
            .raster_layers_by_page
            .remove(&page_idx)
            .map(|layers| {
                layers
                    .into_iter()
                    .filter_map(|l| {
                        let points = l.deform.map(|d| d.points_px);
                        l.texture.map(|t| (l.uid, (t, l.surface_binding, points)))
                    })
                    .collect()
            })
            .unwrap_or_default();

        let mut rasters: Vec<TypingRasterLayer> = Vec::new();
        for node in &page.nodes {
            let NodeBody::Raster {
                display_image,
                effects,
                base_file,
                mask_clip,
                ..
            } = &node.body
            else {
                continue;
            };
            // Preserve the GPU texture when the generation the texture was built from is unchanged. The
            // mask-clip toggle bumps the node generation, so this invalidates the texture (and the
            // cached clipped image below) → re-clip + re-upload.
            let cache_key = (page_idx, node.uid.clone());
            let gen_unchanged =
                self.raster_texture_generations.get(&cache_key).copied() == Some(node.generation);
            let texture = if gen_unchanged {
                prev_rasters.remove(&node.uid).and_then(|(texture, binding, points)| {
                    let clip_holds = binding == node.surface_binding
                        && (!transform_layer::warp_active(node.surface_binding.as_ref())
                            || (points.as_deref() == node.deform.as_ref().map(|d| d.points_px.as_slice())
                                && !node.surface_binding.as_ref().is_some_and(|b| changed_surfaces.contains(&b.surface_uid))));
                    clip_holds.then_some(texture)
                })
            } else {
                self.raster_texture_generations
                    .insert(cache_key, node.generation);
                None
            };
            rasters.push(TypingRasterLayer {
                uid: node.uid.clone(),
                name: node.name.clone(),
                visible: node.visible,
                opacity: node.opacity,
                transform: node.transform,
                image: display_image.clone(),
                base_file: base_file.clone(),
                effects: effects.clone(),
                deform: node.deform.clone(),
                mask_clip_enabled: mask_clip.unwrap_or(false),
                group_uid: node.group_uid.clone(),
                surface_binding: node.surface_binding.clone(),
                // A generation change (e.g. a mask-clip toggle) invalidates the cached clipped image.
                clipped_image: None,
                clip_stale: false,
                texture,
            });
        }
        // Any textures left in `prev_rasters` belonged to nodes whose generation changed (or which
        // are gone); they are dropped here, freeing their GPU handles.
        drop(prev_rasters);

        // Remap the tracked raster indices to their uid's NEW position in the rebuilt z-ordered list, so
        // a reorder doesn't silently retarget selection / transform / drag to a different raster. Only
        // touch a field when we resolved a uid for THIS page above (so a selection on another page, or a
        // freshly-set index, is left alone). A uid that's gone (deleted) clears the field.
        if let Some(uid) = &selected_raster_uid {
            // The selection belonged to THIS page (guarded at capture). Re-resolve its index; a gone
            // uid clears both the index and the page so the pair stays in lock-step.
            match rasters.iter().position(|l| &l.uid == uid) {
                Some(new_idx) => {
                    self.selected_raster_idx = Some(new_idx);
                    self.selected_raster_page = Some(page_idx);
                }
                None => {
                    self.selected_raster_idx = None;
                    self.selected_raster_page = None;
                }
            }
        }
        if let Some(uid) = &transform_raster_uid {
            self.transform_mode_raster_idx = rasters.iter().position(|l| &l.uid == uid);
        }
        if let Some(uid) = &drag_raster_uid {
            match rasters.iter().position(|l| &l.uid == uid) {
                Some(new_idx) => {
                    if let Some(drag) = self.raster_drag_state.as_mut() {
                        drag.raster_idx = new_idx;
                    }
                }
                None => self.raster_drag_state = None,
            }
        }
        if let Some(uid) = &move_raster_uid {
            match rasters.iter().position(|l| &l.uid == uid) {
                Some(new_idx) => {
                    if let Some(session) = self.move_session.as_mut() {
                        session.target = TypingLayerMoveTarget::Raster(new_idx);
                    }
                }
                // The raster is gone: nothing to move and nothing to persist, so drop the session.
                None => self.move_session = None,
            }
        }

        self.raster_layers_by_page.insert(page_idx, rasters);

        // --- Overlays: reconcile-OR-CREATE doc Text nodes onto the local runtimes by uid (this page). ---
        // The doc is the source of truth for text. For a runtime that already exists (in-session-created,
        // already-projected, or loaded from legacy `text_info.json`) we reconcile its MODEL fields. For a
        // doc Text node with NO local runtime we MATERIALIZE one from the node (mirrors PS's
        // `sync_view_from_doc`). Without this, a MIGRATED chapter — whose `text_info.json` is retired to
        // `.bak`, so the legacy disk loader populates no `self.overlays` — would show no text in the
        // typing tab even though PS and the doc carry it. The runtime's deterministic rendered-PNG name
        // (`text_image_file_name`) is the same the doc's text flush writes, so a later placement-save
        // round-trips.
        // The deform mesh control points are stored in absolute PAGE pixels, so the runtime mesh must be
        // clamped against the page size — NOT the text bitmap size (`image.size`). Passing the (much
        // smaller) bitmap size collapses the full-page control points into a degenerate box near the page
        // origin, making deformed text vanish on the frame after a drag-release round-trips through the
        // doc. Resolved once here because `page` holds an immutable borrow of `doc` across the loop.
        let page_size_px = self.page_size_px(page_idx);
        let mut to_requeue: Vec<usize> = Vec::new();
        for node in &page.nodes {
            let NodeBody::Text {
                render_data,
                image,
                is_image,
                mask_clip,
                extra_centers,
                centering_frame,
                ..
            } = &node.body
            else {
                continue;
            };
            let center = [node.transform.cx, node.transform.cy];
            let angle_deg = node.transform.rotation.to_degrees();
            let user_scale = node.transform.scale;
            let size_px = image.size;
            let deform_mesh = node.deform.as_ref().and_then(|d| {
                TypingOverlayDeformMesh::new(d.cols, d.rows, d.points_px.clone(), page_size_px)
            });
            let render_data_json = if render_data.is_null() {
                None
            } else {
                Some(render_data.clone())
            };

            let cache_key = (page_idx, node.uid.clone());
            let existing_idx = self
                .overlays
                .iter()
                .position(|o| o.uid == node.uid && o.page_idx == page_idx);

            match existing_idx {
                Some(idx) => {
                    // Reconcile MODEL fields; preserve runtime/payload-tracking fields.
                    let pixels_changed = self.raster_texture_generations.get(&cache_key).copied()
                        != Some(node.generation);
                    let rt = &mut self.overlays[idx];
                    // The outline clip of a warp-enabled binding is cut into the texture: a changed
                    // binding, mesh or transformation-layer shape re-uploads it.
                    let surface_clip_changed = rt.surface_binding != node.surface_binding
                        || (transform_layer::warp_active(node.surface_binding.as_ref())
                            && (rt.deform_mesh != deform_mesh
                                || node.surface_binding.as_ref().is_some_and(|b| changed_surfaces.contains(&b.surface_uid))));
                    rt.center_page_px = center;
                    rt.angle_deg = angle_deg;
                    rt.user_scale = user_scale;
                    rt.deform_mesh = deform_mesh;
                    rt.surface_binding.clone_from(&node.surface_binding);
                    rt.render_data_json = render_data_json;
                    rt.group_uid = node.group_uid.clone();
                    rt.visible = node.visible;
                    // A stored mask clip is doc-owned (the menu toggle writes it at once and an undo
                    // restores it); `None` is an older node that never stored one and leaves the
                    // runtime's value alone. A change re-clips the texture.
                    let mask_clip_changed = mask_clip.is_some_and(|stored| stored != rt.mask_clip_enabled);
                    if let Some(stored) = *mask_clip {
                        rt.mask_clip_enabled = stored;
                    }
                    if mask_clip_changed || surface_clip_changed {
                        rt.display_texture_stale = true;
                    }
                    rt.kind = if *is_image {
                        TypingOverlayKind::Image
                    } else {
                        TypingOverlayKind::Text
                    };
                    if pixels_changed {
                        rt.size_px = size_px;
                        rt.source_rgba = color_image_to_rgba(image);
                        // Centering-assist centers: take them from the doc node, which stores them in
                        // the SAME mutation as the pixels (`set_text_render`). Projecting them here
                        // rather than resetting is what makes the mean/median centers survive a render:
                        // every render routes through the doc and re-projects on the same call stack, so
                        // a reset would wipe the centers the render had just produced. Nodes loaded from
                        // disk carry all-`None`, which correctly clears stale centers.
                        rt.extra = extra_centers.clone();
                        rt.display_texture_stale = true;
                        self.raster_texture_generations
                            .insert(cache_key, node.generation);
                        to_requeue.push(idx);
                    } else if mask_clip_changed || surface_clip_changed {
                        to_requeue.push(idx);
                    }
                    // Centering-assist guide frame (schema v4): the RUNTIME is the live owner, so the
                    // doc may only SEED a runtime that has no frame yet — never clobber one (a corner
                    // drag or a reconciliation in progress must win, and the doc copy lags by one
                    // placement sync). Deliberately NOT gated on `pixels_changed`: the frame is an
                    // anchor the user placed, not a property of the pixels, so a page whose text never
                    // re-rendered this session must still recover its stored frame.
                    if rt.centering_frame.is_none()
                        && let Some(rec) = *centering_frame
                    {
                        rt.centering_frame = Some(CenteringFrame::from_rec(rec));
                    }
                }
                None => {
                    // CREATE: materialize a runtime from the doc node (migrated-chapter case).
                    let placement = OverlayPlacement {
                        center_page_px: center,
                        scale: user_scale,
                        rotation_deg: angle_deg,
                        deform_mesh,
                        mask_clip_enabled: mask_clip.unwrap_or(false),
                        layer_idx: node.text_layer_idx.unwrap_or(0) as usize,
                    };
                    let mut runtime = text_runtime_from_doc_node(
                        &node.uid,
                        page_idx,
                        placement,
                        *is_image,
                        render_data_json,
                        size_px,
                        color_image_to_rgba(image),
                    );
                    // Assigned here rather than threaded through the constructor: the centers belong
                    // to the node's pixels, which were just projected above.
                    runtime.extra = extra_centers.clone();
                    // Same rationale as `extra`: seeded here instead of widening the constructor.
                    runtime.centering_frame = centering_frame.map(CenteringFrame::from_rec);
                    // Composite metadata (PS group + own visibility), same rationale.
                    runtime.group_uid = node.group_uid.clone();
                    runtime.visible = node.visible;
                    runtime.surface_binding.clone_from(&node.surface_binding);
                    self.overlays.push(runtime);
                    let idx = self.overlays.len() - 1;
                    // Mark the texture generation as projected so a subsequent sync doesn't needlessly
                    // re-upload, and queue this frame's upload so it renders immediately.
                    self.raster_texture_generations
                        .insert(cache_key, node.generation);
                    to_requeue.push(idx);
                }
            }
        }
        for idx in to_requeue {
            self.queue_overlay_texture_upload(idx);
        }
        // Note: runtime REMOVAL is owned by `remove_overlay` (which also fixes the positional upload
        // queue + selection indices) and by the disk loader on a full reload; `sync_from_doc` does
        // not drop runtimes, so the projected overlay indices stay stable across a sync.

        // --- Bands + groups: the owner derives the bands from the doc node z; the PS groups are the
        // group-fold input of the composite plan. Rewritten together so they never describe two
        // different projections of the page. ---
        self.bands_by_page
            .insert(page_idx, ms_models::layer_model::ordering::doc_page_bands(page));
        self.groups_by_page.insert(page_idx, page.groups.clone());

        // A just-created raster asked to be selected once its page synced — resolve by uid now.
        if let Some((pending_page, uid)) = self.pending_select_raster_uid.clone()
            && pending_page == page_idx
            && let Some(idx) = self
                .raster_layers_by_page
                .get(&page_idx)
                .and_then(|ls| ls.iter().position(|l| l.uid == uid))
        {
            self.selected_raster_idx = Some(idx);
            self.selected_raster_page = Some(page_idx);
            self.selected_overlay_idx = None;
            self.pending_select_raster_uid = None;
        }

        // Everything above restored this page's geometry FROM THE DOCUMENT — both the raster
        // projection and the overlay runtimes. An in-flight move gesture has NOT reached the document
        // yet (it only does on settle), so without this the reprojection silently reverts the move
        // and the settle then persists the reverted state. Re-applying `base + delta` is idempotent,
        // so it costs nothing when the reprojection did not disturb the moved layer. Runs LAST, after
        // both stores and after the raster uid remap that keeps the session addressing its own layer.
        self.reapply_layer_move_after_reproject(page_idx);

        // Record the page revision we just projected THIS page at, so the per-frame
        // `maybe_reproject_from_doc_version` check does not redundantly re-project it until the doc
        // changes this page again. Other pages keep their own entries: this sync did not refresh them.
        self.projected_page_revision.insert(page_idx, doc.page_revision(page_idx));
    }

    /// Routes an edit to the shared `LayerDoc`: locks it, runs `edit` against the resident page (it
    /// must already be loaded via `ensure_raster_layers_for_page`), then rebuilds the per-page
    /// projections from the doc with `sync_from_doc`. No-op (returns false) if no doc is wired; the
    /// caller then keeps its legacy local-cache + disk path. Returns true when the doc handled it.
    ///
    /// The edit is ASSUMED to have changed something — the document is marked changed and
    /// re-projected unconditionally. A caller whose closure can legitimately do nothing (e.g. the
    /// node it targets is absent) must use [`Self::route_to_doc_reporting`] instead, so a no-op does
    /// not bump the version and does not mark the layer dirty for a write that has nothing to write.
    pub(super) fn route_to_doc<F>(&mut self, page_idx: usize, edit: F) -> bool
    where
        F: FnOnce(&mut ms_models::layer_model::layer_doc::LayerDoc),
    {
        self.route_to_doc_reporting(page_idx, |doc| {
            edit(doc);
            true
        })
    }

    /// [`Self::route_to_doc`] for an edit that reports whether it CHANGED anything.
    ///
    /// `edit` returns `false` when it left the document exactly as it found it (typically: the node
    /// it targets is not on the page, or its value already equals the new one). The document is then
    /// neither marked changed nor re-projected, and this returns `false` — indistinguishable, by
    /// design, from "no doc wired": in both cases the caller owes the doc no write. Marking a
    /// no-op edit as changed costs a whole-page re-projection plus a redundant rewrite of
    /// `layers.json` on the next flush.
    ///
    /// A page whose projection is stale is re-projected from the doc BEFORE that reconcile (the doc
    /// wins over older runtime state, ARCHITECTURE §12).
    ///
    /// Returns `true` when the doc was wired, the page resident, AND either `edit` reported a change or
    /// the pre-edit geometry reconcile below found live geometry the doc did not have.
    pub(super) fn route_to_doc_reporting<F>(&mut self, page_idx: usize, edit: F) -> bool
    where
        F: FnOnce(&mut ms_models::layer_model::layer_doc::LayerDoc) -> bool,
    {
        let Some(doc) = self.layer_doc.clone() else {
            return false;
        };
        let Ok(mut guard) = doc.lock() else {
            return false;
        };
        if guard.page(page_idx).is_none() {
            // The page is not resident in the doc; let the caller fall back to its legacy path.
            return false;
        }
        // INVARIANT (ARCHITECTURE §12): the runtime writes placement into the doc only while its
        // projection of the page is current. A stale page (a PS-tab edit or a doc undo not projected
        // yet) means the doc wins: re-project it first, so the reconcile below writes back exactly
        // what the doc holds instead of the runtime's older state.
        if self.projection_stale(page_idx, &guard) {
            ms_log::trace_log!(cat::SYNC, "route_to_doc page={} stale projection: doc wins, re-projecting first", page_idx);
            self.sync_from_doc(page_idx, &guard);
        }
        // INVARIANT (see `reconcile_page_text_geometry_into_doc`): no re-projection may run while a
        // runtime holds text geometry the doc does not have. This is the single funnel every structural
        // doc edit passes through, so reconciling HERE closes the whole class at once instead of once
        // per caller.
        let geometry_reconciled =
            reconcile_page_text_geometry_into_doc(&self.overlays, page_idx, &mut guard);
        if !edit(&mut guard) && !geometry_reconciled {
            return false;
        }
        // Guarantee a cross-tab notification even if `edit` mutated node fields directly via
        // `node_mut` (which does not bump). One extra page bump if `edit` already bumped: harmless,
        // the sync below records the resulting revision.
        guard.mark_page_changed(page_idx);
        self.sync_from_doc(page_idx, &guard);
        true
    }

    /// Draws a single cached read-only PS raster layer (by page + index) into `painter`, lazily
    /// uploading its texture via `ctx`. Uses the same page-px -> scene mapping (`scene_from_page_px`)
    /// as the text overlays. `opacity` is the composite-plan step opacity (the layer's own opacity
    /// folded with its PS group, finite and in `(0, 1]`): the caller only passes rasters the plan keeps,
    /// so visibility is not re-checked here. The tint applies to the affine quad AND the deform mesh.
    pub(super) fn draw_one_raster_layer(
        &mut self,
        ctx: &egui::Context,
        painter: &egui::Painter,
        view: PageView,
        raster_idx: usize,
        opacity: f32,
    ) {
        let page_idx = view.page_idx;
        let Some(layer) = self
            .raster_layers_by_page
            .get_mut(&page_idx)
            .and_then(|layers| layers.get_mut(raster_idx))
        else {
            return;
        };
        let tint = composite_step_tint(opacity);
        let [w, h] = layer.image.size;
        if w == 0 || h == 0 {
            return;
        }
        // The clipped image while a clip applies (page mask and / or the transformation-layer outline;
        // precomputed in `prepare_raster_mask_clips`, which clears it when none does), else the plain
        // display image.
        let upload_image = layer
            .clipped_image
            .as_ref()
            .unwrap_or(&layer.image)
            .clone();
        let texture = layer.texture.get_or_insert_with(|| {
            ctx.load_texture(
                "typing_ps_raster_layer",
                upload_image,
                TextureOptions::LINEAR,
            )
        });
        let texture_id = texture.id();
        // Deformed raster: positioned by its cols×rows mesh (absolute page px), exactly like a
        // deformed text overlay. The affine transform does not apply while deformed.
        if let Some(grid) = &layer.deform
            && grid.cols >= 2
            && grid.rows >= 2
            && grid.points_px.len() == grid.cols * grid.rows
        {
            let mesh_scene: Vec<Pos2> = grid
                .points_px
                .iter()
                .map(|p| view.scene_from_page_px(*p))
                .collect();
            draw_textured_deform_mesh(
                painter,
                texture_id,
                &mesh_scene,
                grid.cols,
                grid.rows,
                tint,
            );
            return;
        }
        // Transform: center in page px, uniform scale, rotation (radians). Corners are the
        // image quad centered on (cx, cy), scaled and rotated, then mapped page-px -> scene.
        let cx = layer.transform.cx;
        let cy = layer.transform.cy;
        let scale = layer.transform.scale;
        let (sin_a, cos_a) = layer.transform.rotation.sin_cos();
        let hw = w as f32 * 0.5 * scale;
        let hh = h as f32 * 0.5 * scale;
        // Local corner offsets (top-left, top-right, bottom-right, bottom-left).
        let corners = [(-hw, -hh), (hw, -hh), (hw, hh), (-hw, hh)];
        let mut quad = [Pos2::ZERO; 4];
        for (i, (dx, dy)) in corners.iter().enumerate() {
            let rx = dx * cos_a - dy * sin_a;
            let ry = dx * sin_a + dy * cos_a;
            quad[i] = view.scene_from_page_px([cx + rx, cy + ry]);
        }
        let mut mesh = Mesh::with_texture(texture.id());
        let uvs = [
            Pos2::new(0.0, 0.0),
            Pos2::new(1.0, 0.0),
            Pos2::new(1.0, 1.0),
            Pos2::new(0.0, 1.0),
        ];
        for i in 0..4 {
            mesh.vertices.push(egui::epaint::Vertex {
                pos: quad[i],
                uv: uvs[i],
                color: tint,
            });
        }
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
        painter.add(egui::Shape::mesh(mesh));
    }

    /// Unified band Z for a raster (by uid) on `page_idx`, by the owner rule `ordering::band_z`: the Z
    /// of the matching `Raster` band, or a top-of-stack key (`bands.len()`) for an unsaved raster not
    /// yet in the manifest. A page with no cached bands answers 0.
    pub(super) fn raster_band_z(&self, page_idx: usize, uid: &str) -> u32 {
        use ms_models::layer_model::ordering::{CompositeKey, band_z};
        self.bands_by_page
            .get(&page_idx)
            .map_or(0, |bands| band_z(bands, CompositeKey::Raster { uid }))
    }

    /// Unified band Z for an overlay on `page_idx`, by the owner rule `ordering::band_z`: the Z of the
    /// `PinnedText` band with `uid`; else of the `TextGroup` band whose `layer_idx` matches (membership
    /// is not checked); else a top-of-stack key (`bands.len()`). A page with no cached bands answers 0.
    pub(super) fn overlay_band_z(&self, page_idx: usize, uid: &str, layer_idx: usize) -> u32 {
        self.bands_by_page.get(&page_idx).map_or(0, |bands| {
            ms_models::layer_model::ordering::band_z(bands, text_composite_key(uid, layer_idx))
        })
    }

    /// The TOPMOST text/image overlay whose scene quad contains `pointer` on `page_idx`, as
    /// `(overlay_idx, unified band-Z)`, or `None` if no overlay is under the pointer. Used by the unified
    /// click hit-test so a raster cannot steal a click that lands on a higher-Z overlay (and vice-versa
    /// once text can sit below a raster). An overlay the composite plan omits (its doc node hidden, or
    /// inside a hidden PS group) is not hit. Among overlays (one kind) the higher band-Z wins and a
    /// later overlay wins a tie, matching the stable input-order tie rule of `ordering::composite_plan`.
    pub(super) fn topmost_overlay_at(
        &self,
        view: PageView,
        pointer: Option<Pos2>,
    ) -> Option<(usize, u32)> {
        use ms_models::layer_model::ordering::composite_plan;
        let page_idx = view.page_idx;
        let p = pointer?;
        let (bands, groups) = self.page_composite_inputs(page_idx);
        let mut best: Option<(usize, u32)> = None;
        for (idx, overlay) in self.overlays.iter().enumerate() {
            if overlay.page_idx != page_idx || overlay.texture.is_none() {
                continue;
            }
            let quad = overlay_quad_scene(overlay, view);
            if !point_in_quad(p, &quad) {
                continue;
            }
            let item = text_composite_item(
                &overlay.uid,
                overlay.layer_idx,
                overlay.group_uid.as_deref(),
                overlay.visible,
            );
            // A one-item plan answers "is this overlay composited at all" with the owner's own
            // visibility / group-fold rule, so the hit-test cannot drift from the draw and export.
            let Some(step) = composite_plan(bands, &groups, &[item]).first().copied() else {
                continue;
            };
            if best.is_none_or(|(_, bz)| step.z >= bz) {
                best = Some((idx, step.z));
            }
        }
        best
    }

    /// The composite-plan inputs of `page_idx`: its cached bands (empty when none are cached) and its
    /// PS unified groups as group folds (empty when none). Every canvas consumer of
    /// `ordering::composite_plan` on this page takes its inputs from here.
    pub(super) fn page_composite_inputs(
        &self,
        page_idx: usize,
    ) -> (
        &[ms_models::layer_model::ordering::Band],
        Vec<ms_models::layer_model::ordering::GroupFold<'_>>,
    ) {
        let bands = self.bands_by_page.get(&page_idx).map_or(&[][..], Vec::as_slice);
        let groups = self
            .groups_by_page
            .get(&page_idx)
            .map(|groups| groups.iter().map(ms_models::layer_model::ordering::GroupFold::from).collect())
            .unwrap_or_default();
        (bands, groups)
    }

    /// The «Слои» panel rows of `page_idx`, top of the stack first, in exactly the canvas composite
    /// order reversed: rasters in cache order then the page's overlays in overlay-index order (the
    /// fill pass's input order) go through `order_unified_layer_rows` over this page's cached bands.
    /// Hidden rows are listed (the panel shows them); see `order_unified_layer_rows`.
    pub(super) fn unified_layer_rows(&self, page_idx: usize) -> Vec<TypingLayerRow> {
        let bands = self.bands_by_page.get(&page_idx).map_or(&[][..], Vec::as_slice);
        let mut rows: Vec<(TypingLayerRow, ms_models::layer_model::ordering::CompositeKey<'_>)> = Vec::new();
        if let Some(rasters) = self.raster_layers_by_page.get(&page_idx) {
            rows.extend(rasters.iter().enumerate().map(|(raster_idx, raster)| {
                (
                    TypingLayerRow::Raster(raster_idx),
                    ms_models::layer_model::ordering::CompositeKey::Raster { uid: &raster.uid },
                )
            }));
        }
        rows.extend(
            self.overlays
                .iter()
                .enumerate()
                .filter(|(_, overlay)| overlay.page_idx == page_idx)
                .map(|(overlay_idx, overlay)| {
                    (TypingLayerRow::Overlay(overlay_idx), text_composite_key(&overlay.uid, overlay.layer_idx))
                }),
        );
        // Transformation layers are listed by their own Z (they render nothing; the list is the
        // only composite consumer that builds a `Surface` key).
        rows.extend(
            self.transform_layers
                .page_surfaces(page_idx)
                .iter()
                .enumerate()
                .map(|(surface_idx, surface)| (TypingLayerRow::Surface(surface_idx), ms_models::layer_model::ordering::CompositeKey::Surface { uid: &surface.uid })),
        );
        order_unified_layer_rows(bands, &rows)
    }

    /// Flips the doc visibility of overlay `overlay_idx` on `page_idx` (the «Слои» row eye).
    ///
    /// The text node's `visible` is doc-owned and shared with the PS editor's text eye, so the edit
    /// goes through the doc (`set_visibility`) and the runtime is re-projected from it; the text
    /// payload carries `visible`, so the change is persisted by the ordinary deferred text save
    /// (`mark_placement_save_dirty`). The flip is ONE `Visibility` undo step. With
    /// no doc wired, or the page not resident, nothing changes (a runtime-only flip would show a
    /// state the save would never write) and a warning is logged. Returns whether the doc changed.
    pub(super) fn toggle_overlay_visibility(&mut self, page_idx: usize, overlay_idx: usize) -> bool {
        let Some((uid, visible)) = self
            .overlays
            .get(overlay_idx)
            .filter(|overlay| overlay.page_idx == page_idx)
            .map(|overlay| (overlay.uid.clone(), overlay.visible))
        else {
            return false;
        };
        let changed = self.route_to_doc_reporting(page_idx, |doc| {
            // `LayerDoc::node` is test-only; production reads go through `page().nodes`.
            let differs = doc
                .page(page_idx)
                .and_then(|page| page.nodes.iter().find(|node| node.uid == uid))
                .is_some_and(|node| node.visible == visible);
            if differs {
                doc.set_visibility(page_idx, &uid, !visible);
            }
            differs
        });
        if changed {
            self.record_layer_edit(ms_models::layer_model::history::LayerEditOp::Visibility { page: page_idx, uid, before: visible, after: !visible });
            self.mark_placement_save_dirty();
        } else {
            ms_log::runtime_log::log_warn(format!(
                "[typing] layer visibility not changed: page {page_idx} uid {uid} has no resident doc text node"
            ));
        }
        changed
    }

    pub(super) fn begin_canvas_frame(&mut self) {
        self.primary_pointer_targets_overlay_this_frame = false;
    }

    pub(super) fn layout_editor_active(&self) -> bool {
        self.layout_editor.is_some()
    }

    pub(super) fn layout_editor_editing_active(&self) -> bool {
        self.layout_editor
            .as_ref()
            .is_some_and(|editor| editor.mode == TypingLayoutEditorMode::Editing)
    }

    pub(super) fn next_shape_variant_preview_id(&mut self) -> u64 {
        self.shape_variant_preview_next_id = self.shape_variant_preview_next_id.wrapping_add(1);
        self.shape_variant_preview_next_id
    }

    pub(super) fn primary_pointer_targets_overlay_this_frame(&self) -> bool {
        self.primary_pointer_targets_overlay_this_frame
    }

    pub(super) fn gpu_memory_snapshot(
        &self,
        pinned_pages: &BTreeSet<usize>,
    ) -> Vec<CacheResourceInfo> {
        self.overlays
            .iter()
            .enumerate()
            .filter(|(_, overlay)| overlay.texture.is_some())
            .map(|(idx, overlay)| CacheResourceInfo {
                id: format!("typing-text-overlay-gpu:{idx}:{}", overlay.file_name),
                kind: CacheResourceKind::TextOverlayGpu,
                page_idx: Some(overlay.page_idx),
                estimated_bytes: u64::try_from(
                    overlay.size_px[0]
                        .saturating_mul(overlay.size_px[1])
                        .saturating_mul(4),
                )
                .unwrap_or(u64::MAX),
                last_used_frame: overlay.last_texture_used_frame,
                reload_cost: CacheReloadCost::RebuildFromModel,
                dirty: false,
                visible: pinned_pages.contains(&overlay.page_idx),
                reconstructable: !overlay.source_rgba.is_empty(),
            })
            .chain(self.surface_vector_textures().into_iter().map(|(idx, uid, bytes)| {
                // A «Векторный» product's canvas texture: rebuilt from its kept pixels after eviction.
                let overlay = &self.overlays[idx];
                CacheResourceInfo {
                    id: format!("{SURFACE_VECTOR_GPU_ID_PREFIX}{uid}"),
                    kind: CacheResourceKind::TextOverlayGpu,
                    page_idx: Some(overlay.page_idx),
                    estimated_bytes: bytes,
                    last_used_frame: overlay.last_texture_used_frame,
                    reload_cost: CacheReloadCost::RebuildFromModel,
                    dirty: false,
                    visible: pinned_pages.contains(&overlay.page_idx),
                    reconstructable: true,
                }
            }))
            .collect()
    }

    pub(super) fn evict_gpu_cache(
        &mut self,
        request: &CacheEvictionRequest,
    ) -> CacheEvictionReport {
        let snapshot = self.gpu_memory_snapshot(&request.pinned_pages);
        let candidates = select_eviction_candidates(&snapshot, request);
        let mut evicted = Vec::new();
        let mut freed = 0_u64;
        for resource in candidates.resources {
            if let Some(uid) = resource.id.strip_prefix(SURFACE_VECTOR_GPU_ID_PREFIX) {
                if self.transform_layers.vector.evict_texture(uid) {
                    freed = freed.saturating_add(resource.estimated_bytes);
                    evicted.push(resource);
                }
                continue;
            }
            let Some(idx) = resource
                .id
                .strip_prefix("typing-text-overlay-gpu:")
                .and_then(|tail| tail.split(':').next())
                .and_then(|raw| raw.parse::<usize>().ok())
            else {
                continue;
            };
            let Some(overlay) = self.overlays.get_mut(idx) else {
                continue;
            };
            if overlay.texture.take().is_some() {
                overlay.display_texture_stale = true;
                overlay.last_texture_used_frame = 0;
                freed = freed.saturating_add(resource.estimated_bytes);
                evicted.push(resource);
            }
        }
        CacheEvictionReport {
            resources: evicted,
            estimated_freed_bytes: freed,
        }
    }
}

/// Id prefix of a «Векторный» product texture in the GPU accounting (followed by the text uid).
const SURFACE_VECTOR_GPU_ID_PREFIX: &str = "typing-surface-vector-gpu:";

/// Max pages applied per frame by [`TypingTextOverlayLayer::drive_page_preload`]. Applying a decoded
/// page projects it (`sync_from_doc`: RGBA clones + texture-upload queueing), which is bounded work,
/// so a small constant keeps any single frame from stalling while the preload still makes steady
/// progress. Decode itself is off-thread and unaffected by this cap.
const TYPING_PRELOAD_APPLY_BATCH: usize = 4;

/// Async, non-blocking "preload all pages" primitive (Phase 1 of the whole-project residency work).
///
/// Whole-project operations (export to folder/PSD, project save) need EVERY page resident, but the
/// typing tab loads per-page layer data lazily (only visited pages). A synchronous residency loop
/// would block the GUI thread (forbidden, CLAUDE.md §5), so this pre-pass decodes the missing pages
/// off the GUI thread (`LayerDoc::decode_page_payload`, a `Send` pure fn) and applies the ready
/// payloads on the GUI thread in bounded batches through the SAME memoized load path a lazy visit
/// uses — so it never clobbers an already-resident page's unsaved edits and never resurrects a
/// session deletion.
// Phase 2 wires these into the export path: the export trigger in `TypingTabState::draw` defers a
// to-folder/PSD export behind `begin_preload_all_pages` when `!all_pages_loaded`, shows a
// `preload_all_pages_progress` indicator while `preload_all_pages_active`, and runs the export once the
// preload drains. The per-frame driver (`drive_page_preload`) is called every frame from
// `TypingTabState::draw`. (Project-save integration is still a later phase but uses the same primitive.)
impl TypingTextOverlayLayer {
    /// True iff every page in `project.pages` is already fully resident here: present in
    /// `raster_layers_by_page` (this tab's projection) AND in the shared doc's loaded pages. Cheap,
    /// no I/O (one brief doc lock + `HashMap` lookups). Returns false when no doc is wired (nothing
    /// can be resident in the doc sense).
    #[must_use]
    pub fn all_pages_loaded(&self, project: &ProjectData) -> bool {
        let indices: Vec<usize> = project.pages.iter().map(|p| p.idx).collect();
        self.all_page_indices_resident(&indices)
    }

    /// Residency check for an explicit page-index set (the testable core of [`Self::all_pages_loaded`]):
    /// true iff every index is present in `raster_layers_by_page` AND in the doc's loaded pages. A
    /// missing/unwired doc yields false. Takes one brief doc lock; no I/O.
    #[must_use]
    pub(super) fn all_page_indices_resident(&self, page_indices: &[usize]) -> bool {
        let Some(doc) = self.layer_doc.as_ref() else {
            return false;
        };
        let Ok(guard) = doc.lock() else {
            return false;
        };
        page_indices
            .iter()
            .all(|idx| self.raster_layers_by_page.contains_key(idx) && guard.page(*idx).is_some())
    }

    /// Starts (or no-ops) an async preload of every not-yet-resident page. Idempotent: a no-op if a
    /// preload is already running or every page is already resident. Otherwise it spawns ONE worker
    /// that decodes the missing pages off the GUI thread and streams the payloads; the GUI thread
    /// applies them via [`Self::drive_page_preload`]. Resident pages are left untouched (they are not
    /// targets, and the apply path is memoized), so unsaved edits and session deletions survive.
    ///
    /// No-op with a logged warning when no shared doc or no layers dir is wired (nothing to insert
    /// into / decode from).
    pub fn begin_preload_all_pages(&mut self, project: &ProjectData) {
        if self.preload_all_state.is_some() {
            return; // already running (idempotent)
        }
        let Some(doc) = self.layer_doc.clone() else {
            ms_log::runtime_log::log_warn(
                "[typing] preload all pages: no shared layer document wired; skipping",
            );
            return;
        };
        let Some(primary) = self.layers_primary_dir.clone() else {
            ms_log::runtime_log::log_warn(
                "[typing] preload all pages: no layers directory wired yet; skipping",
            );
            return;
        };
        let fallback = self.layers_fallback_dir.clone();
        // The gated legacy `text_images/` dir (None once migrated) is captured before the spawn so the
        // worker decodes un-migrated legacy chapters identically to the GUI-thread page load.
        let legacy = self.doc_legacy_text_dir.clone();

        // Target = every page NOT yet fully resident (projected here AND loaded in the doc). Computed
        // under a single doc lock. Already-resident pages are excluded, so the pass never re-decodes
        // or re-applies them (which also protects their in-memory edits).
        let targets: Vec<usize> = {
            let Ok(guard) = doc.lock() else {
                ms_log::runtime_log::log_warn(
                    "[typing] preload all pages: layer document lock poisoned; skipping",
                );
                return;
            };
            project
                .pages
                .iter()
                .map(|p| p.idx)
                .filter(|idx| {
                    !(self.raster_layers_by_page.contains_key(idx) && guard.page(*idx).is_some())
                })
                .collect()
        };
        if targets.is_empty() {
            return; // already all resident
        }

        // Page paths for the worker's page-size map. The absolute-ribbon legacy migration inside
        // `decode_page_payload` recovers a chapter-wide scale from EVERY page's aspect, so the worker
        // builds the FULL chapter map (mirrors the initial loader's `load_typing_page_sizes`).
        let page_paths: Vec<(usize, PathBuf)> = project
            .pages
            .iter()
            .map(|page| (page.idx, page.path.clone()))
            .collect();

        let total = targets.len();
        ms_log::trace_log!(
            cat::PERSIST,
            "preload_all_pages begin targets={} total_pages={}",
            total,
            project.pages.len()
        );
        let targets_for_thread = targets.clone();
        let (tx, rx) = mpsc::channel::<TypingPreloadPageResponse>();
        thread::spawn(move || {
            // Full chapter page-size map (header-only reads) built OFF the GUI thread.
            let page_sizes = load_typing_page_sizes(&page_paths);
            for page in targets_for_thread {
                // Pure, lock-free decode (disk I/O + PNG decode + legacy migration). The GUI thread
                // inserts it through the memoized path, so a page that became resident meanwhile is
                // discarded rather than clobbered.
                let result = ms_models::layer_model::layer_doc::LayerDoc::decode_page_payload(
                    page,
                    &primary,
                    fallback.as_deref(),
                    legacy.as_deref(),
                    &page_sizes,
                );
                if tx.send((page, result)).is_err() {
                    break; // receiver dropped (tab reset / project switch)
                }
            }
        });

        self.preload_all_progress = (0, total);
        self.preload_all_state = Some(TypingPreloadAllState {
            rx,
            remaining: targets.into_iter().collect(),
            total,
            decode_errors: 0,
        });
    }

    /// True while a preload pass is running (pages still pending apply). Cheap flag read.
    #[must_use]
    pub fn preload_all_pages_active(&self) -> bool {
        self.preload_all_state.is_some()
    }

    /// `(done, total)` for a progress label: `total` is the number of pages that needed loading when
    /// the current preload began, `done` is how many have since been applied. Refreshed each frame by
    /// [`Self::drive_page_preload`]; `(0, 0)` when no preload has run. Cheap getter (no doc lock).
    #[must_use]
    pub fn preload_all_pages_progress(&self) -> (usize, usize) {
        self.preload_all_progress
    }

    /// Stores a to-folder/PSD export deferred until the whole-project preload finishes (Phase 2).
    /// Overwrites any previously pending request. The caller is expected to have started the preload
    /// (`begin_preload_all_pages`) so the gate can later become ready.
    pub(super) fn set_pending_export(&mut self, pending: PendingTypingExport) {
        self.pending_export_after_preload = Some(pending);
    }

    /// True while an export is deferred behind the whole-project preload. Cheap flag read; used to
    /// drive the "preparing pages N/M" indicator.
    #[must_use]
    pub(super) fn has_pending_export(&self) -> bool {
        self.pending_export_after_preload.is_some()
    }

    /// Takes the deferred export IFF the whole-project preload PASS has fully drained
    /// (`!preload_all_pages_active`). Returns `None` (leaving the request pending) while the pass is
    /// still running. The caller then captures the mask snapshot and dispatches
    /// `request_export`.
    ///
    /// Gating on pass COMPLETION rather than full residency (`all_pages_loaded`) is deliberate and
    /// required for correctness: a page whose decode genuinely fails (corrupt `layers.json`/
    /// `page_*.json`, or a worker panic that drops the sender) is dropped from the pass and NEVER
    /// becomes resident, so a residency gate would hang the export forever. The export tolerates a
    /// non-resident page — its in-function residency pass skips a page it cannot project and
    /// `export_overlay_snapshots_for_page` omits it — so dispatching once the pass drains is safe. The
    /// caller separately gates on `TypingMaskLayer::masks_loaded` (masks always complete, so no hang).
    #[must_use]
    pub(super) fn take_pending_export_if_ready(
        &mut self,
        _project: &ProjectData,
    ) -> Option<PendingTypingExport> {
        if !self.has_pending_export() {
            return None;
        }
        if self.preload_all_pages_active() {
            return None; // preload pass still running; keep waiting until it drains
        }
        self.pending_export_after_preload.take()
    }

    /// Per-frame driver of the async preload: polls the decode channel and APPLIES up to
    /// [`TYPING_PRELOAD_APPLY_BATCH`] ready pages this frame on the GUI thread. Each apply moves the
    /// decoded payload into the doc via the MEMOIZED [`LayerDoc::insert_decoded_page`] (an
    /// already-resident page discards the stale payload, so unsaved edits and session deletions are
    /// never clobbered / resurrected) and then finalizes this tab's projection with `sync_from_doc`
    /// (bands/rasters/overlays), exactly like a lazy `ensure_raster_layers_for_page` visit.
    ///
    /// The user's raster/overlay SELECTION is snapshotted and restored around the apply loop
    /// (projecting non-current pages resolves `pending_select_raster_uid`), so a background preload
    /// never changes what the user has selected. Returns true while the pass is still active (the
    /// caller should keep requesting repaints so decode results keep draining).
    pub fn drive_page_preload(&mut self) -> bool {
        if self.preload_all_state.is_none() {
            return false;
        }
        let Some(doc) = self.layer_doc.clone() else {
            // Doc vanished (should not happen mid-session); abandon the pass rather than spin.
            self.preload_all_state = None;
            return false;
        };

        // Snapshot the selection so projecting non-current pages (which resolves any
        // `pending_select_raster_uid`) cannot change what the user has selected. Mirrors the
        // export path's save/restore around its projection loop.
        let saved_selected_raster = self.selected_raster_idx;
        let saved_selected_raster_page = self.selected_raster_page;
        let saved_selected_overlay = self.selected_overlay_idx;
        let saved_pending_select = self.pending_select_raster_uid.clone();

        let mut applied = 0usize;
        let mut disconnected = false;
        while applied < TYPING_PRELOAD_APPLY_BATCH {
            let message = {
                let Some(state) = self.preload_all_state.as_ref() else {
                    break;
                };
                match state.rx.try_recv() {
                    Ok(msg) => Some(msg),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        None
                    }
                }
            };
            let Some((page_idx, result)) = message else {
                break;
            };
            match result {
                Ok(payload) => {
                    if let Ok(mut guard) = doc.lock() {
                        // Memoized: discards the payload if the page is already resident (its live
                        // in-memory edits/deletions win); otherwise moves it in and bumps the version.
                        guard.insert_decoded_page(page_idx, payload);
                        // Finalize this tab's per-page projection from the (now resident) doc page.
                        self.sync_from_doc(page_idx, &guard);
                    } else {
                        ms_log::runtime_log::log_warn(format!(
                            "[typing] preload apply page {page_idx}: layer document lock poisoned"
                        ));
                    }
                }
                Err(err) => {
                    // Decode failed for this page: log the detailed cause and drop it from the
                    // remaining set so the pass still completes (a residency gate would hang here).
                    // The page stays unresident; its committed on-disk data is used as-is and it will
                    // lazy-load when visited. An aggregated one-time warning is emitted on completion.
                    ms_log::runtime_log::log_warn(format!(
                        "[typing] preload decode page {page_idx} failed: {err}"
                    ));
                    if let Some(state) = self.preload_all_state.as_mut() {
                        state.decode_errors = state.decode_errors.saturating_add(1);
                    }
                }
            }
            if let Some(state) = self.preload_all_state.as_mut() {
                state.remaining.remove(&page_idx);
            }
            applied += 1;
        }

        // Restore the user's selection (the preload is side-effect-free w.r.t. selection).
        self.selected_raster_idx = saved_selected_raster;
        self.selected_raster_page = saved_selected_raster_page;
        self.selected_overlay_idx = saved_selected_overlay;
        self.pending_select_raster_uid = saved_pending_select;

        // Refresh progress and detect completion.
        let complete = match self.preload_all_state.as_ref() {
            Some(state) => {
                self.preload_all_progress = (
                    state.total.saturating_sub(state.remaining.len()),
                    state.total,
                );
                // Done when every target has been applied. `disconnected` is a safety net: if the
                // worker died early (never sent every target), the closed channel still completes the
                // pass instead of leaving it stuck forever.
                state.remaining.is_empty() || disconnected
            }
            None => true,
        };
        if complete {
            if let Some(state) = self.preload_all_state.take() {
                // Freeze the final progress at total/total so a label reads complete on the last frame.
                self.preload_all_progress = (state.total, state.total);
                ms_log::trace_log!(
                    cat::PERSIST,
                    "preload_all_pages complete total={} remaining={} decode_errors={}",
                    state.total,
                    state.remaining.len(),
                    state.decode_errors
                );
                // One-time aggregated warning: if any page failed to decode, the deferred export/save
                // proceeds WITHOUT those pages (gated on pass completion, not full residency). Surface
                // it once here instead of proceeding silently; per-page detail was already logged above.
                if state.decode_errors > 0 {
                    ms_log::runtime_log::log_warn(format!(
                        "[typing] preload all pages: {} of {} page(s) failed to decode; the export/save \
                         will proceed without them (their committed on-disk data is used as-is)",
                        state.decode_errors, state.total
                    ));
                }
            }
            return false;
        }
        true
    }
}

/// Pushes every runtime's LIVE text geometry (affine transform + deform grid) for `page_idx` into the
/// matching doc Text node, and reports whether anything actually differed. Pure w.r.t. the tab: it takes
/// the runtimes by reference and the already-locked document, so it can run inside the doc funnel
/// without re-locking or recursing (unlike `sync_overlay_state_into_doc`, which routes per page).
///
/// **The invariant it exists to hold: no `sync_from_doc` may run while a runtime holds text geometry the
/// doc does not have.** A settled text drag lives ONLY in the runtime — `settle_layer_move`'s overlay
/// branch deliberately marks the placement save dirty and writes nothing to the doc, because a doc write
/// per gesture would cost a whole-page re-projection. Any structural edit routed to the doc before that
/// deferred save lands re-projects the page and overwrites `center_page_px` / `angle_deg` / `user_scale` /
/// `deform_mesh` from the STALE node, silently undoing the drag — and the eager structural save that
/// follows then makes the revert durable. Reconciling first makes the re-projection write back exactly
/// what it read.
///
/// Only fields `sync_from_doc`'s reconcile branch overwrites are pushed, and only for UNBOUND layers (a
/// layer bound to a transformation layer reaches the doc through its settle's
/// `set_layer_placement`). `mask_clip`, `layer_idx` and the centering frame are NOT: that branch leaves them alone on an existing runtime, and
/// `sync_overlay_state_into_doc` remains their owner at save time.
///
/// Comparison is EXACT (`!=` on the raw `f32`s): the question is not "are these nearly equal" but "does
/// the doc hold precisely what the projection would write back". Non-finite geometry therefore reports a
/// change on every call; that is pathological state, not a supported one.
pub(super) fn reconcile_page_text_geometry_into_doc(
    overlays: &[TypingOverlayRuntime],
    page_idx: usize,
    doc: &mut ms_models::layer_model::layer_doc::LayerDoc,
) -> bool {
    use ms_models::layer_model::layer_doc::NodeBody;
    let mut changed = false;
    for overlay in overlays.iter().filter(|o| o.page_idx == page_idx) {
        let transform = overlay.transform_rec();
        let deform = overlay.deform_mesh.as_ref().map(|mesh| {
            ms_models::layer_model::manifest::DeformRec {
                cols: mesh.cols,
                rows: mesh.rows,
                points_px: mesh.points_px.clone(),
            }
        });
        // A runtime with no node (an image overlay created in-session, or one that outlived its node)
        // is not projected from the doc either, so it has nothing to reconcile.
        let Some(node) = doc.node_mut(page_idx, &overlay.uid) else {
            continue;
        };
        if !matches!(node.body, NodeBody::Text { .. }) {
            continue;
        }
        // A layer bound to a transformation layer is placed only through
        // `LayerDoc::set_layer_placement` (its settle): its runtime mesh is a clamped preview of the
        // binding's materialized cache, and writing it here would desynchronize the two.
        if overlay.surface_binding.is_some() || node.surface_binding.is_some() {
            continue;
        }
        if node.transform.cx != transform.cx
            || node.transform.cy != transform.cy
            || node.transform.rotation != transform.rotation
            || node.transform.scale != transform.scale
        {
            node.transform = transform;
            changed = true;
        }
        let deform_differs = match (node.deform.as_ref(), deform.as_ref()) {
            (None, None) => false,
            (Some(a), Some(b)) => {
                a.cols != b.cols || a.rows != b.rows || a.points_px != b.points_px
            }
            _ => true,
        };
        if deform_differs {
            node.deform = deform;
            changed = true;
        }
    }
    changed
}

/// The band key of a text/image overlay for `ordering::band_z`: its doc uid first, then its legacy
/// «Группа текста N» `layer_idx`. A `layer_idx` beyond `u32` saturates, so it can only miss a group.
pub(super) fn text_composite_key(uid: &str, layer_idx: usize) -> ms_models::layer_model::ordering::CompositeKey<'_> {
    ms_models::layer_model::ordering::CompositeKey::Text {
        uid,
        layer_idx: u32::try_from(layer_idx).unwrap_or(u32::MAX),
    }
}

/// The `ordering::composite_plan` input for a text/image overlay. A text has no opacity of its own
/// (neither this tab nor the PS editor exposes one), so its item opacity is 1.0 and only its PS group
/// can dim it; `visible` is the doc node's own visibility.
pub(super) fn text_composite_item<'a>(
    uid: &'a str,
    layer_idx: usize,
    group_uid: Option<&'a str>,
    visible: bool,
) -> ms_models::layer_model::ordering::CompositeItem<'a> {
    ms_models::layer_model::ordering::CompositeItem {
        key: text_composite_key(uid, layer_idx),
        group_uid,
        visible,
        opacity: 1.0,
    }
}

/// The `ordering::composite_plan` input for a PS raster layer: keyed by its node uid, with its own
/// visibility and opacity and its PS unified group. Shared by the canvas fill pass, the raster
/// hit-test and the export flatten, so all three plan rasters identically.
pub(super) fn raster_composite_item<'a>(
    uid: &'a str,
    group_uid: Option<&'a str>,
    visible: bool,
    opacity: f32,
) -> ms_models::layer_model::ordering::CompositeItem<'a> {
    ms_models::layer_model::ordering::CompositeItem {
        key: ms_models::layer_model::ordering::CompositeKey::Raster { uid },
        group_uid,
        visible,
        opacity,
    }
}

/// The premultiplied white vertex tint that draws a texture at a composite-plan step `opacity`.
/// egui textures and vertex colours are premultiplied (`egui-docs/02-painting.md`, "Colors"), so all
/// four channels scale: `Color32::from_white_alpha(a)` is `[a, a, a, a]`. 1.0 gives `Color32::WHITE`
/// (the texture unchanged); a NaN or non-positive opacity gives fully transparent.
pub(super) fn composite_step_tint(opacity: f32) -> Color32 {
    let scaled = (opacity * 255.0).round();
    if scaled.is_nan() || scaled <= 0.0 {
        return Color32::TRANSPARENT;
    }
    // Clamped to 1..=255 just above, so the float -> u8 conversion cannot truncate or wrap.
    Color32::from_white_alpha(scaled.min(255.0) as u8)
}
