/*
File: models/layer_model/persist/text.rs

Purpose:
Text-node persistence: the payload records (`TextPayloadOut`, `TextNodeIn`, `TextInlineIn`), the
whole-page text writer `write_page_text_payload` (+ its `ManifestTxn` operation), the preservation of
structural text fields across a rewrite (`merge_preserved_text_fields`), `load_page_text_nodes` and
the rendered-text PNG writer `write_text_image`. The text writer preserves the page's transformation
layers and each text's `surface_binding` (written only by the page's `SurfacesEdit`).
*/

use super::png::write_png;
use super::{ManifestTxn, PageSnapshot, TEXT_PAYLOAD_STORE, read_page_with_fallback, text_image_file_name};
use crate::layer_model::manifest::{
    CenteringFrameRec, DeformRec, GroupRec, LayerKindRec, LayerRec, PageLayers, PayloadRef, SurfaceBindingRec,
    TextCentersRec, TextGroupRec, TransformRec,
};
use ms_log::trace::cat;
use eframe::egui::ColorImage;
use std::collections::HashMap;
use std::path::Path;

/// The PS-owned order/identity fields of a text node — the subset that `write_page_text_payload`
/// merges (preserving PS pin / Z / group across a typing-side rewrite). Internal helper for the merge;
/// the full inline payload travels in [`TextPayloadOut`].
#[derive(Clone)]
struct TextIdent {
    uid: String,
    /// Band Z when `pinned`; ignored otherwise (the text group's band Z is used).
    z: u32,
    /// Text group (Группа текста N) this overlay belongs to.
    layer_idx: u32,
    /// True when the overlay was given an explicit Z in PS (no auto page-Y ordering).
    pinned: bool,
    group_uid: Option<String>,
    /// `pinned` was set implicitly by PS grouping (vs. an explicit user pin). Preserved across a
    /// typing rewrite so ungrouping can restore page-Y order.
    pinned_by_group: bool,
    /// Schema v5: the record's transformation-layer binding, carried across a rewrite (the doc writes
    /// bindings through the page's `Surfaces` structural edit, not through this writer).
    surface_binding: Option<SurfaceBindingRec>,
}

/// A TEXT node with its full inline payload, handed in for the schema-v3 whole-page text flush
/// (`write_page_text_payload`). Unlike a legacy text node (identity/order only, payload referenced
/// into `text_info.json`), this carries the render params, geometry, the rendered PNG name, and
/// mask-clip inline so `layers.json` is self-sufficient for text.
#[derive(Debug, Clone)]
pub struct TextPayloadOut {
    pub uid: String,
    pub name: String,
    pub z: u32,
    pub layer_idx: u32,
    pub pinned: bool,
    pub visible: bool,
    pub opacity: f32,
    pub group_uid: Option<String>,
    pub pinned_by_group: bool,
    /// Identity of the overlay payload this node renders from (kept in `payload_ref` for legacy
    /// readers). Usually equals `uid`.
    pub payload_uid: String,
    /// Opaque text render payload (was `text_info.json`'s `render_data`).
    pub render_data: serde_json::Value,
    /// Whether this TEXT node is a placed PNG image overlay rather than re-renderable text.
    pub is_image: bool,
    /// Canonical geometry (center-anchored, rotation in radians); encoded to disk degrees on write.
    pub transform: TransformRec,
    pub deform: Option<DeformRec>,
    /// Rendered text PNG filename (already on disk from the typing render). `None` ⇒ no image yet.
    pub rendered_file: Option<String>,
    pub mask_clip: Option<bool>,
    /// Schema v4: the renderer-measured centering-assist centers of `rendered_file`. `None` ⇒ never
    /// measured; a measurement with neither center MUST be passed as `None` (never as an empty
    /// record) so the JSON key is omitted.
    pub text_centers: Option<TextCentersRec>,
    /// Schema v4: the centering-assist guide rectangle bound to this node. `None` ⇒ no frame yet.
    pub centering_frame: Option<CenteringFrameRec>,
}

/// A text node decoded back from `layers.json`, consumed by both tabs (the PS editor's text-layer
/// metadata and the doc's text-node loader). Order (`z`) is NOT carried — the unified band Z is
/// derived from the page's bands, not the node — so it is intentionally omitted.
pub struct TextNodeIn {
    pub uid: String,
    pub name: String,
    pub layer_idx: u32,
    pub pinned: bool,
    pub visible: bool,
    pub opacity: f32,
    pub group_uid: Option<String>,
    pub pinned_by_group: bool,
    pub payload_uid: String,
    /// Schema v5: the transformation-layer binding as stored (not yet checked against the page's
    /// surfaces; the doc load drops a binding to a missing or inert surface).
    pub surface_binding: Option<SurfaceBindingRec>,
    /// Schema v3 inline payload, present when the node carries its full text payload in `layers.json`
    /// (so the loader can build the text node without `text_info.json`). `None` for a legacy (v2) node.
    pub inline: Option<TextInlineIn>,
}

/// The inline TEXT payload decoded from a schema-v3 `layers.json` node: render params, geometry, the
/// rendered PNG name, and the mask-clip flag. Present only when the node is self-sufficient.
#[derive(Debug, Clone)]
pub struct TextInlineIn {
    pub render_data: serde_json::Value,
    /// Whether this inline TEXT node is a placed PNG image overlay.
    pub is_image: bool,
    pub transform: Option<TransformRec>,
    pub deform: Option<DeformRec>,
    /// Rendered text PNG filename in the layers dir (the node's displayed image).
    pub rendered_file: Option<String>,
    pub mask_clip: Option<bool>,
    /// Schema v4: the persisted centering-assist centers of `rendered_file`. `None` for a pre-v4 node
    /// (or one the assist never measured).
    pub text_centers: Option<TextCentersRec>,
    /// Schema v4: the persisted centering-assist guide rectangle. `None` for a pre-v4 node.
    pub centering_frame: Option<CenteringFrameRec>,
}

/// Writes a page's TEXT nodes with their FULL inline payload (schema v3) into `layers.json`,
/// preserving raster nodes (kind-filter), the page's PS groups, and rebuilding the text-group bands,
/// so it never clobbers rasters or `text_groups`. Each node carries `render_data` + geometry + the
/// rendered PNG name + `mask_clip` inline, making `layers.json` self-sufficient for text. This is the
/// single text writer (the former reference-only `text_info.json` writers were removed in A4–D).
///
/// The page is first seeded from the committed fallback (via `ensure_page_staged`) when the staging
/// manifest has no record of it, so rasters living ONLY in committed (the first text flush after a
/// chapter re-open, when the previous save removed the `_unsaved` dir) are carried onto the staged
/// page — otherwise the owned-page merge would whole-page-replace the committed page with a text-only
/// one and DROP the rasters.
///
/// PS-owned fields (`pinned` / `z` / `group_uid`) on an existing text node are carried onto the
/// incoming node by `merge_preserved_text_fields` (same as the typing rewrite), so a doc flush does
/// not clobber a pin / Z / PS group set in the PS editor; the incoming `pinned_by_group` (doc-owned)
/// is written as given. Does NO PNG IO: it only
/// records each node's rendered-PNG NAME in `rendered_file` and writes the manifest. Writing those
/// pixels is the CALLER's job — `LayerDoc::flush_page` / `flush_page_text` (and the saver worker that
/// replays them) call [`write_text_image`] for every text node whose in-memory render is dirty or
/// whose file is missing, immediately before calling this. The typing render itself never writes the
/// rendered text PNG. Runs under `MANIFEST_LOCK` as one manifest transaction ([`ManifestTxn`]).
pub fn write_page_text_payload(
    layers_dir: &Path,
    fallback_dir: Option<&Path>,
    page_idx: usize,
    nodes: &[TextPayloadOut],
) -> Result<(), String> {
    let mut txn = ManifestTxn::begin(layers_dir)?;
    txn.write_page_text_payload(fallback_dir, page_idx, nodes, false)?;
    txn.commit().map(|_wrote| ())
}

/// Body of [`write_page_text_payload`] applied to an open transaction. Returns whether the manifest
/// was modified.
///
/// `elide_if_unchanged`: when `true` and the page this write would produce serializes IDENTICALLY to
/// the page that is effective on disk right now (the staging page, or — when staging has none — the
/// committed page that would be seeded), the write is dropped and any seed undone, so the manifest is
/// left exactly as it was. This is safe because both readers of staging resolve a page per page:
/// `read_page_with_fallback` and the save-to-project merge see the same page either way. Callers must
/// pass `false` whenever the write is load-bearing beyond its content (e.g. a text PNG was just
/// written into the staging dir for this page).
pub(super) fn apply_write_page_text_payload(
    txn: &mut ManifestTxn,
    fallback_dir: Option<&Path>,
    page_idx: usize,
    nodes: &[TextPayloadOut],
    elide_if_unchanged: bool,
) -> Result<bool, String> {
    let _span = ms_log::trace_scope!(
        cat::PERSIST,
        "write_page_text_payload page={} text_nodes={}",
        page_idx,
        nodes.len()
    );
    let layers_dir = txn.layers_dir.clone();
    let layers_dir = layers_dir.as_path();
    let staged_before = txn.manifest.page(page_idx).is_some();

    // Whether this page was already known on disk (primary staging OR the committed fallback). A page
    // that EXISTED but is now emptied (last text deleted) must stay PRESENT-but-EMPTY in the manifest —
    // NOT be removed — so the delete is honored across the triangle: the per-page loader sees the
    // primary page (no committed fallback → no resurrected text), and the owned-page merge processes the
    // page (present in unsaved) and replaces committed text with the empty set. Removing it (or never
    // writing it) makes the page ABSENT, which the loader/merge both treat as "fall back to committed" →
    // the deleted text RESURRECTS. Only a page that never existed ANYWHERE is omitted.
    // A committed manifest that cannot be read counts as "page absent" here, as it always has; the
    // seeding below still surfaces that read error.
    let page_existed = staged_before
        || fallback_dir.is_some_and(|d| txn.fallback_page(d, page_idx).ok().flatten().is_some());

    // Nothing to write only when the page never existed anywhere AND there is no staging dir yet — i.e.
    // there is genuinely no page record to preserve. A previously-existing page emptied to nothing still
    // falls through so it is recorded PRESENT-but-EMPTY (deletion durability), even if the staging dir
    // must be created for it.
    if nodes.is_empty()
        && !page_existed
        && !ms_storage::global::storage().exists(layers_dir.to_string_lossy().as_ref())
    {
        return Ok(false);
    }

    // Seed the page from the committed fallback when the staging manifest has no record of it yet.
    // Without this, a text-only flush on a page whose rasters live ONLY in the committed manifest (e.g.
    // the first text edit after re-opening a chapter, when the `_unsaved` staging dir was removed by the
    // previous save-to-project) would read an EMPTY staging page below, preserve ZERO rasters, and write
    // a text-only page. `merge_unsaved_layers_into_committed` then treats the rasters as "unsaved wins"
    // and replaces the committed page wholesale — silently DROPPING the rasters. Seeding here (only when
    // the page is absent from staging, so a session that already staged a raster deletion is not undone)
    // carries the committed rasters/groups onto the staging page so the text replace keeps them. Mirrors
    // `update_raster_effects`/`update_raster_geometry`, which already stage via `ensure_page_staged`.
    txn.ensure_page_staged(page_idx, fallback_dir)?;
    // The page as it is effective on disk before this write (see `elide_if_unchanged`).
    let effective_before = elide_if_unchanged.then(|| PageSnapshot::of(&txn.manifest, page_idx));
    let manifest = &mut txn.manifest;

    // Keep every non-text node (rasters) plus the page's PS groups; replace only the text nodes.
    // Text groups (`text_groups`) are intentionally NOT carried: text is fully-manual pinned-with-Z now,
    // so any legacy group band is dropped (its members become pinned bands at their own Z).
    #[allow(clippy::type_complexity)]
    let (mut tree, groups, existing_text): (Vec<LayerRec>, Vec<GroupRec>, Vec<LayerRec>) = manifest
        .page(page_idx)
        .map(|p| {
            (
                p.tree
                    .iter()
                    .filter(|r| r.kind != LayerKindRec::Text)
                    .cloned()
                    .collect(),
                p.groups.clone(),
                p.tree
                    .iter()
                    .filter(|r| r.kind == LayerKindRec::Text)
                    .cloned()
                    .collect(),
            )
        })
        .unwrap_or_default();
    // The page's surfaces (schema v5 side table) are carried verbatim.
    let surfaces = manifest.page(page_idx).map(|p| p.surfaces.clone()).unwrap_or_default();

    // The doc carries the text-group axis (`layer_idx`) on each text node (typing sets it on create,
    // load projects it from disk), so the INCOMING value is authoritative — the doc is the source of
    // truth. `merge_preserved_text_fields` separately carries the PS-owned pin / z / group fields.
    let ident: Vec<TextIdent> = nodes
        .iter()
        .map(|n| TextIdent {
            uid: n.uid.clone(),
            z: n.z,
            layer_idx: n.layer_idx,
            pinned: n.pinned,
            group_uid: n.group_uid.clone(),
            pinned_by_group: n.pinned_by_group,
            surface_binding: None,
        })
        .collect();
    let mut merged_ident = merge_preserved_text_fields(&existing_text, &ident);

    // FULLY-MANUAL UNIFIED Z: text is always pinned-with-explicit-Z now (no auto-Y text groups). Force
    // every text pinned so it owns its own band at its Z (the doc-assigned unique Z, or a preserved
    // PS/typing-reordered Z from `merge_preserved_text_fields`). `rebuild_text_groups` is no longer
    // called — NO new `TextGroup` bands are created, and any legacy ones are dropped here (their members
    // are now pinned bands carrying their own Z, so the visual order is unchanged). `layer_idx` is kept
    // on each node purely as the historical group label; it no longer drives ordering.
    for ident in &mut merged_ident {
        ident.pinned = true;
    }
    let text_groups: Vec<TextGroupRec> = Vec::new();

    for (payload, ident) in nodes.iter().zip(merged_ident.iter()) {
        tree.push(text_payload_rec(payload, ident));
    }

    if tree.is_empty() && groups.is_empty() && surfaces.is_empty() && !page_existed {
        // Never-existed page emptied to nothing → omit it entirely (don't create a stray record).
        manifest.remove_page(page_idx);
    } else {
        // A previously-existing page stays present even when emptied (empty tree + empty groups), so the
        // deletion is durable. An empty PageLayers is benign for every reader: `page_bands` yields no
        // bands, the doc loads zero nodes, ordering has nothing to place.
        manifest.upsert_page(PageLayers {
            img_idx: page_idx,
            groups,
            text_groups,
            tree,
            surfaces,
        });
    }
    if let Some(before) = effective_before
        && before.same_as(&PageSnapshot::of(&txn.manifest, page_idx))
    {
        // Nothing the readers can observe would change: drop the write and undo a committed seed so
        // an unchanged page never materializes (or rewrites) the staging manifest.
        if !staged_before {
            txn.manifest.remove_page(page_idx);
        }
        ms_log::trace_log!(cat::PERSIST, "write_page_text_payload page={} unchanged, elided", page_idx);
        return Ok(false);
    }
    // Created only for a write that really happens, so an elided page leaves no stray staging dir.
    ms_storage::global::storage()
        .create_dir_all(layers_dir.to_string_lossy().as_ref())
        .map_err(|e| format!("create {}: {e}", layers_dir.display()))?;
    Ok(true)
}

/// Builds the schema-v3 `layers.json` record for a TEXT node with its full inline payload. `ident`
/// supplies the PS-owned order/identity fields after [`merge_preserved_text_fields`] (pin / z /
/// group); `payload` supplies the inline geometry + render params + rendered PNG name + mask-clip.
/// Geometry reuses the canonical `transform`/`deform` fields (same encoding as a raster: rotation in
/// radians); the rendered PNG name reuses `rendered_file` (a text node has no `base_file`/effects, so
/// the field unambiguously names the text render). A `payload_ref` into `text_info.json` is kept for
/// legacy-reader compatibility, but the inline payload is authoritative.
fn text_payload_rec(payload: &TextPayloadOut, ident: &TextIdent) -> LayerRec {
    LayerRec {
        uid: payload.uid.clone(),
        name: payload.name.clone(),
        kind: LayerKindRec::Text,
        z: ident.z,
        layer_idx: Some(ident.layer_idx),
        pinned: ident.pinned,
        pinned_by_group: ident.pinned_by_group,
        group_uid: ident.group_uid.clone(),
        visible: payload.visible,
        opacity: payload.opacity,
        transform: Some(payload.transform),
        deform: payload.deform.clone(),
        base_file: None,
        rendered_file: payload.rendered_file.clone(),
        image_size: None,
        effects: Vec::new(),
        payload_ref: Some(PayloadRef {
            store: TEXT_PAYLOAD_STORE.to_string(),
            uid: payload.payload_uid.clone(),
        }),
        render_data: Some(payload.render_data.clone()),
        overlay_is_image: payload.is_image.then_some(true),
        mask_clip: payload.mask_clip,
        // An all-`None` measurement is normalized away here so the JSON key is omitted rather than
        // written as an empty object (the `skip_serializing_if` contract asserted in the tests).
        text_centers: payload.text_centers.filter(|c| !c.is_empty()),
        centering_frame: payload.centering_frame,
        surface_binding: ident.surface_binding.clone(),
    }
}

/// Carries each existing text node's PS-owned fields (`pinned`, `z`, and the unified-tree
/// `group_uid`) and its schema-v5 `surface_binding` (written only by the page's `Surfaces`
/// structural edit) onto the matching incoming node, so a typing-side rewrite (which only knows overlay
/// properties and always sends `group_uid: None`) does not clobber a pin / Z / PS group membership
/// set in the PS editor. Without preserving `group_uid` here, every typing autosave would silently
/// ungroup texts that the PS tree put into a group. `pinned_by_group` is NOT carried: the doc node
/// owns it (`LayerNode.text_pinned_by_group`, decoded from disk and updated by
/// `LayerDoc::set_text_pin_meta` alongside every grouping edit), so the incoming value is
/// authoritative.
fn merge_preserved_text_fields(existing_text: &[LayerRec], nodes: &[TextIdent]) -> Vec<TextIdent> {
    let existing: HashMap<&str, &LayerRec> =
        existing_text.iter().map(|r| (r.uid.as_str(), r)).collect();
    nodes
        .iter()
        .map(|n| {
            let mut node = n.clone();
            if let Some(rec) = existing.get(n.uid.as_str()) {
                // Carry the PS-owned `group_uid` (PS-tree membership) regardless.
                node.group_uid = rec.group_uid.clone();
                // Carry the transformation-layer binding: only the `Surfaces` structural edit writes it.
                node.surface_binding = rec.surface_binding.clone();
                // Preserve the explicit band Z ONLY from an already-PINNED disk node (a PS/typing reorder
                // authority). A legacy UNPINNED (text-group) disk node must NOT clobber the incoming
                // (doc) Z — that doc Z is the per-text flattened order computed on read, and clobbering it
                // with the group's shared Z would collapse every group member back onto one band, losing
                // the manual order. Text is always pinned-with-explicit-Z now (see `write_page_text_payload`).
                if rec.pinned {
                    node.pinned = true;
                    node.z = rec.z;
                }
            }
            node
        })
        .collect()
}

// `rebuild_text_groups` was retired: text is fully-manual pinned-with-explicit-Z now, so
// `write_page_text_payload` never creates `TextGroup` bands. Legacy groups are flattened into per-text
// pinned bands on read (`layer_doc::ensure_page_loaded`) and dropped on the next write.

/// Loads the text-overlay nodes for one page (ordered by `z`), resolving the manifest from
/// `primary_dir` then `fallback_dir`. Nodes without a `text_info` payload reference are skipped.
pub fn load_page_text_nodes(
    primary_dir: &Path,
    fallback_dir: Option<&Path>,
    page_idx: usize,
) -> Result<Vec<TextNodeIn>, String> {
    // PER-PAGE fallback: a committed-only page (absent from the staging manifest) must still load its
    // committed text — otherwise a save would replace it with an empty staging page (data loss).
    let Some(page) = read_page_with_fallback(primary_dir, fallback_dir, page_idx)? else {
        return Ok(Vec::new());
    };

    let mut nodes: Vec<&LayerRec> = page
        .tree
        .iter()
        .filter(|r| r.kind == LayerKindRec::Text)
        .collect();
    nodes.sort_by_key(|r| r.z);

    let out: Vec<TextNodeIn> = nodes
        .into_iter()
        .filter_map(|r| {
            // A v3 inline node carries its full payload in `render_data` and may have no `payload_ref`;
            // a legacy (v2) node has only a `payload_ref` into `text_info.json`. Keep either.
            let payload_uid = r
                .payload_ref
                .as_ref()
                .filter(|p| p.store == TEXT_PAYLOAD_STORE)
                .map(|p| p.uid.clone());
            let is_image = r.overlay_is_image.unwrap_or(false);
            // JSON `null` deserializes as `Option::None`, which is the expected image-overlay
            // representation. The marker therefore also establishes that this is a self-sufficient
            // inline payload; reconstruct its non-re-renderable params as `Value::Null`.
            let inline = (r.render_data.is_some() || is_image).then(|| TextInlineIn {
                render_data: r.render_data.clone().unwrap_or(serde_json::Value::Null),
                is_image,
                transform: r.transform,
                deform: r.deform.clone(),
                rendered_file: r.rendered_file.clone(),
                mask_clip: r.mask_clip,
                // Defensive: a hand-edited file could carry an all-`None` record; treat it as absent
                // so downstream never distinguishes "measured nothing" from "never measured".
                text_centers: r.text_centers.filter(|c| !c.is_empty()),
                centering_frame: r.centering_frame,
            });
            if payload_uid.is_none() && inline.is_none() {
                // Neither a legacy reference nor an inline payload — nothing to materialize.
                return None;
            }
            // For an inline node without a payload_ref, fall back to the node's own uid as the payload
            // identity (the rendered PNG is keyed by uid).
            let payload_uid = payload_uid.unwrap_or_else(|| r.uid.clone());
            Some(TextNodeIn {
                uid: r.uid.clone(),
                name: r.name.clone(),
                layer_idx: r.layer_idx.unwrap_or(0),
                pinned: r.pinned,
                visible: r.visible,
                opacity: r.opacity,
                group_uid: r.group_uid.clone(),
                pinned_by_group: r.pinned_by_group,
                payload_uid,
                surface_binding: r.surface_binding.clone(),
                inline,
            })
        })
        .collect();
    ms_log::trace_log!(
        cat::PERSIST,
        "load_page_text_nodes page={} text_nodes={}",
        page_idx,
        out.len()
    );
    Ok(out)
}

/// Writes a TEXT node's rendered image to `ps_p{page:04}_{uid}_text.png` in `layers_dir` and returns
/// the filename. Used by the doc's text flush when the in-memory render is dirty (the typing tab
/// otherwise already wrote the PNG; flush need not re-encode an unchanged image). Creates the dir.
pub fn write_text_image(
    layers_dir: &Path,
    page_idx: usize,
    uid: &str,
    image: &ColorImage,
) -> Result<String, String> {
    ms_storage::global::storage()
        .create_dir_all(layers_dir.to_string_lossy().as_ref())
        .map_err(|e| format!("create {}: {e}", layers_dir.display()))?;
    let file = text_image_file_name(page_idx, uid);
    ms_log::trace_log!(
        cat::PERSIST,
        "write_text_image page={} uid={} file={} size={}x{}",
        page_idx,
        uid,
        file,
        image.size[0],
        image.size[1]
    );
    write_png(&layers_dir.join(&file), image)?;
    Ok(file)
}
