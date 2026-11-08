/*
File: models/layer_model/persist/structural.rs

Purpose:
Structural page edits that move or regroup existing nodes without touching pixels: band order
(`BandRef`, `load_page_bands`, `save_page_band_order`), grouping (`GroupingEdit`,
`save_page_grouping`), the page's transformation layers and bindings (`SurfacesEdit`,
`save_page_surfaces`, `load_page_surfaces`), the shared `ManifestTxn` step
`apply_structural_page_edit`, and `ensure_page_staged`, which seeds a staging page from the committed
tree before any partial edit.
*/

use super::rasters::GroupMeta;
use super::{MANIFEST_FILE, ManifestTxn, PageSnapshot, read_manifest, read_page_with_fallback};
use crate::layer_model::manifest::{GroupRec, LayerKindRec, LayersManifest, PageLayers, SurfaceBindingRec, SurfaceRec};
use ms_log::trace::cat;
use std::path::Path;

/// Updates only the transform of an existing raster node (by uid) on `page_idx`. No PNG IO. A no-op
/// if the page or node is absent.
/// Ensures `page_idx` exists in `manifest`, seeding it from the `fallback_dir` manifest when absent.
/// This lets a targeted single-node edit (transform/effects) persist even for a page that currently
/// lives only in the committed (fallback) manifest — e.g. right after "save to project" cleared the
/// unsaved staging dir. Without it the edit would silently no-op (the unsaved manifest has no such
/// page yet), so a scale/effects change made in the typing tab would never reach PS or export.
///
/// Load-bearing: the DIRECT callers of `update_raster_geometry` / `update_raster_effects` (typing
/// tab's perspective-transform persist + effects-apply, PS editor's effects-apply) target a single node and bypass
/// `LayerDoc::flush_page` (which stages the whole page via `save_page_rasters`), so without this they
/// would silently no-op on a committed-only page. Kept for them.
pub(super) fn ensure_page_staged(
    manifest: &mut LayersManifest,
    page_idx: usize,
    fallback_dir: Option<&Path>,
) -> Result<(), String> {
    if manifest.page(page_idx).is_some() {
        return Ok(());
    }
    let Some(fb) = fallback_dir else {
        return Ok(());
    };
    if let Some(fb_manifest) = read_manifest(&fb.join(MANIFEST_FILE))?
        && let Some(fb_page) = fb_manifest.page(page_idx)
    {
        manifest.upsert_page(fb_page.clone());
    }
    Ok(())
}

/// One band in a desired unified order (bottom-to-top), as edited in the PS unified layer panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BandRef {
    /// A raster layer, by node uid.
    Raster(String),
    /// A text group, by `layer_idx`.
    TextGroup(u32),
    /// A pinned text overlay, by node uid.
    PinnedText(String),
    /// A transformation layer (schema v5 `surfaces` entry), by uid.
    Surface(String),
}

/// Loads the page's unified bands (bottom-to-top), reading the manifest from `primary_dir` then
/// `fallback_dir`. Both tabs use this to render in the same order.
pub fn load_page_bands(
    primary_dir: &Path,
    fallback_dir: Option<&Path>,
    page_idx: usize,
) -> Vec<crate::layer_model::ordering::Band> {
    // PER-PAGE fallback: a committed-only page (absent from the staging manifest) must still load its
    // committed band order so PS and typing render it in the same unified order.
    let bands = read_page_with_fallback(primary_dir, fallback_dir, page_idx)
        .ok()
        .flatten()
        .as_ref()
        .map(crate::layer_model::ordering::page_bands)
        .unwrap_or_default();
    ms_log::trace_log!(
        cat::PERSIST,
        "load_page_bands page={} bands={}",
        page_idx,
        bands.len()
    );
    bands
}

/// Rewrites a page's unified band Z from `order` (bottom-to-top): each raster node's Z, each text
/// group's band Z, and each pinned text's Z become the band index. Texts in a `TextGroup` band are
/// marked unpinned; a `PinnedText` band marks that text pinned at its Z (its `layer_idx` is kept, so
/// unpinning later returns it to its group). PS owns this ordering. A one-operation
/// [`ManifestTxn`] without a committed fallback: a page absent from `layers_dir`'s manifest is a
/// no-op (nothing written).
///
/// # Errors
/// The manifest could not be read or written.
pub fn save_page_band_order(
    layers_dir: &Path,
    page_idx: usize,
    order: &[BandRef],
) -> Result<(), String> {
    let mut txn = ManifestTxn::begin(layers_dir)?;
    txn.save_page_band_order(page_idx, order, None)?;
    txn.commit().map(|_wrote| ())
}

/// Reassigns every band's Z to its index in `order` (bottom-to-top) and (un)pins text nodes: every
/// text starts unpinned, then each `PinnedText` band re-pins its node at its Z. Shared by
/// [`save_page_band_order`] and [`save_page_grouping`].
pub(super) fn apply_band_order(page: &mut PageLayers, order: &[BandRef]) {
    // Start by unpinning every text node; `PinnedText` bands below re-pin the ones that stay pinned.
    for node in page
        .tree
        .iter_mut()
        .filter(|r| r.kind == LayerKindRec::Text)
    {
        node.pinned = false;
    }
    for (z, band) in order.iter().enumerate() {
        let z = z as u32;
        match band {
            BandRef::Raster(uid) => {
                if let Some(node) = page
                    .tree
                    .iter_mut()
                    .find(|r| r.kind == LayerKindRec::Raster && &r.uid == uid)
                {
                    node.z = z;
                }
            }
            BandRef::TextGroup(layer_idx) => {
                if let Some(group) = page
                    .text_groups
                    .iter_mut()
                    .find(|g| g.layer_idx == *layer_idx)
                {
                    group.z = z;
                }
            }
            BandRef::PinnedText(uid) => {
                if let Some(node) = page
                    .tree
                    .iter_mut()
                    .find(|r| r.kind == LayerKindRec::Text && &r.uid == uid)
                {
                    node.pinned = true;
                    node.z = z;
                }
            }
            BandRef::Surface(uid) => {
                if let Some(surface) = page.surfaces.iter_mut().find(|s| &s.uid == uid) {
                    surface.z = z;
                }
            }
        }
    }
}

// Per-text reorder note: the typing tab's ⬆/⬇ arrows route a single overlay's band-Z move through the
// shared doc and `save_page_band_order` (see `TypingTextOverlayLayer::move_overlay_in_unified_z`),
// flattening the target's text group into per-overlay pinned bands in the tab from its live `Band`
// list. The former standalone `flatten_unified_order` / `move_node_one_step` (a separate disk RMW that
// would clobber the doc) were removed — the doc is the single source of truth.

/// A batched group-structure edit for the unified PS layer tree, applied in one locked manifest RMW
/// (no PNG IO). It changes membership (`group_uid` on raster AND text nodes), creates/removes
/// `GroupRec`s, toggles collapse, sets the unified band order, and records which texts were pinned
/// *implicitly* by grouping (so ungrouping can restore page-Y order). Fields are applied in this
/// order: remove groups → create groups → membership → collapse → band order → pin flags.
/// `Clone` so the doc can hand an owned copy to the background saver (`saver::StructuralEdit`).
#[derive(Debug, Clone, Default)]
pub struct GroupingEdit {
    /// Groups to create (members reference these by `uid`).
    pub new_groups: Vec<GroupMeta>,
    /// Group uids to delete; any node in one of them is ungrouped.
    pub remove_groups: Vec<String>,
    /// Node uid (raster or text) → new `group_uid` (`None` ungroups). Matched across the whole tree.
    pub set_membership: Vec<(String, Option<String>)>,
    /// Group uid → collapsed state.
    pub set_collapsed: Vec<(String, bool)>,
    /// Group uid → visibility.
    pub set_group_visible: Vec<(String, bool)>,
    /// Group uid → opacity.
    pub set_group_opacity: Vec<(String, f32)>,
    /// Complete unified order (bottom-to-top); each band's Z becomes its index, pins applied.
    pub order: Vec<BandRef>,
    /// Text uids whose pin is owned by grouping: sets `pinned_by_group = true`.
    pub pin_for_group: Vec<String>,
    /// Text uids leaving a group: clears `pinned_by_group` (the `pinned` flag itself follows `order`).
    pub unpin_for_group: Vec<String>,
}

/// Applies a [`GroupingEdit`] to one page's manifest in a single locked read-modify-write. Does not
/// touch PNGs; the PS editor mirrors the same membership/group changes into its in-memory stack so a
/// later `save_page_rasters` stays consistent. A one-operation [`ManifestTxn`] without a committed
/// fallback: returns `Ok(())` (a no-op, nothing written) if the page is absent.
///
/// # Errors
/// The manifest could not be read or written.
pub fn save_page_grouping(
    layers_dir: &Path,
    page_idx: usize,
    edit: &GroupingEdit,
) -> Result<(), String> {
    let mut txn = ManifestTxn::begin(layers_dir)?;
    txn.save_page_grouping(page_idx, edit, None)?;
    txn.commit().map(|_wrote| ())
}

/// Applies `edit` to one page record in place, in the documented [`GroupingEdit`] field order. Pure
/// (no IO); shared by [`ManifestTxn::save_page_grouping`].
pub(super) fn apply_grouping_edit(page: &mut PageLayers, edit: &GroupingEdit) {
    // Remove groups, ungrouping their members.
    if !edit.remove_groups.is_empty() {
        page.groups.retain(|g| !edit.remove_groups.contains(&g.uid));
        for node in &mut page.tree {
            if let Some(g) = &node.group_uid
                && edit.remove_groups.contains(g)
            {
                node.group_uid = None;
            }
        }
    }
    // Create groups.
    for g in &edit.new_groups {
        if !page.groups.iter().any(|e| e.uid == g.uid) {
            page.groups.push(GroupRec {
                uid: g.uid.clone(),
                name: g.name.clone(),
                visible: g.visible,
                opacity: g.opacity,
                collapsed: g.collapsed,
                parent_uid: None,
            });
        }
    }
    // Membership (raster + text nodes, matched by uid).
    for (node_uid, group_uid) in &edit.set_membership {
        if let Some(node) = page.tree.iter_mut().find(|r| &r.uid == node_uid) {
            node.group_uid = group_uid.clone();
        }
    }
    // Collapse / visibility / opacity.
    for (group_uid, collapsed) in &edit.set_collapsed {
        if let Some(g) = page.groups.iter_mut().find(|g| &g.uid == group_uid) {
            g.collapsed = *collapsed;
        }
    }
    for (group_uid, visible) in &edit.set_group_visible {
        if let Some(g) = page.groups.iter_mut().find(|g| &g.uid == group_uid) {
            g.visible = *visible;
        }
    }
    for (group_uid, opacity) in &edit.set_group_opacity {
        if let Some(g) = page.groups.iter_mut().find(|g| &g.uid == group_uid) {
            g.opacity = *opacity;
        }
    }
    // Unified order (Z + pins).
    if !edit.order.is_empty() {
        apply_band_order(page, &edit.order);
    }
    // Pin ownership flags (after `order`, which set the `pinned` bit itself).
    for uid in &edit.pin_for_group {
        if let Some(node) = page
            .tree
            .iter_mut()
            .find(|r| r.kind == LayerKindRec::Text && &r.uid == uid)
        {
            node.pinned_by_group = true;
        }
    }
    for uid in &edit.unpin_for_group {
        if let Some(node) = page
            .tree
            .iter_mut()
            .find(|r| r.kind == LayerKindRec::Text && &r.uid == uid)
        {
            node.pinned_by_group = false;
        }
    }

    // Drop text-group bands that no longer have any unpinned member (e.g. their only text was just
    // pinned into a PS group), so an empty band doesn't linger in the unified Z order.
    let live_text_groups: std::collections::BTreeSet<u32> = page
        .tree
        .iter()
        .filter(|r| r.kind == LayerKindRec::Text && !r.pinned)
        .filter_map(|r| r.layer_idx)
        .collect();
    page.text_groups
        .retain(|g| live_text_groups.contains(&g.layer_idx));

}

/// Applies one STRUCTURAL page edit (band order / grouping) to an open transaction: no PNG IO, only
/// the page record changes.
///
/// `fallback_dir` (the committed layers dir, when `txn` edits a staging manifest) seeds a page staging
/// has no record of, so the edit is not silently lost on a committed-only page; the seed is undone
/// when the edit leaves the seeded page unchanged, so a no-op stages nothing. A page absent from both
/// is a no-op (`Ok(false)`). A page that was already staged always counts as modified (`Ok(true)`),
/// matching the historical free functions, which rewrote the manifest whenever the page existed.
///
/// # Errors
/// The committed fallback manifest could not be read for seeding.
pub(super) fn apply_structural_page_edit(
    txn: &mut ManifestTxn,
    page_idx: usize,
    fallback_dir: Option<&Path>,
    edit: impl FnOnce(&mut PageLayers),
) -> Result<bool, String> {
    let staged_before = txn.manifest.page(page_idx).is_some();
    txn.ensure_page_staged(page_idx, fallback_dir)?;
    let seeded_before = (!staged_before).then(|| PageSnapshot::of(&txn.manifest, page_idx));
    let Some(page) = txn.manifest.pages.iter_mut().find(|p| p.img_idx == page_idx) else {
        return Ok(false);
    };
    edit(page);
    if let Some(before) = seeded_before
        && before.same_as(&PageSnapshot::of(&txn.manifest, page_idx))
    {
        // The seeded committed page is unchanged: undo the seed so a no-op edit stages nothing.
        txn.manifest.remove_page(page_idx);
        return Ok(false);
    }
    Ok(true)
}

/// The page's complete transformation-layer state as the doc holds it (schema v5): every surface
/// record (with its unified `z`) and the binding of every raster / text node the doc holds
/// (`None` = unbound). Applied as one structural edit (`StructuralEdit::Surfaces`): `surfaces`
/// REPLACES the page's side table, each listed binding replaces its node's; a node the edit does not
/// list keeps its record's binding. Forward compatibility: a listed `None` does NOT clear a record
/// binding to an INERT surface the edit keeps (an unknown mapping kind of a newer build; the doc
/// reads such bindings as unbound), so a newer build's bindings survive with its surfaces. Edits are
/// full-page states, so applying several in order equals applying the last.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SurfacesEdit {
    pub surfaces: Vec<SurfaceRec>,
    pub bindings: Vec<(String, Option<SurfaceBindingRec>)>,
}

impl SurfacesEdit {
    /// Whether the edit carries nothing to record on a page that has no record yet: no surface and
    /// no binding.
    #[must_use]
    pub fn is_blank(&self) -> bool {
        self.surfaces.is_empty() && self.bindings.iter().all(|(_, binding)| binding.is_none())
    }
}

/// Applies a [`SurfacesEdit`] to one page record in place (see its contract). Pure.
pub(super) fn apply_surfaces_edit(page: &mut PageLayers, edit: &SurfacesEdit) {
    page.surfaces.clone_from(&edit.surfaces);
    // Surfaces this build cannot use (kept verbatim): a record bound to one keeps that binding.
    let inert: std::collections::HashSet<&str> = edit
        .surfaces
        .iter()
        .filter(|s| {
            crate::layer_model::surface::geometry::validate_outline(&s.outline_px).is_err()
                || crate::layer_model::surface::mapping::Homography::from_rec(&s.mapping).is_err()
        })
        .map(|s| s.uid.as_str())
        .collect();
    for (uid, binding) in &edit.bindings {
        if let Some(node) = page
            .tree
            .iter_mut()
            .find(|r| matches!(r.kind, LayerKindRec::Raster | LayerKindRec::Text) && &r.uid == uid)
        {
            let keeps_inert = binding.is_none() && node.surface_binding.as_ref().is_some_and(|b| inert.contains(b.surface_uid.as_str()));
            if !keeps_inert {
                node.surface_binding.clone_from(binding);
            }
        }
    }
}

/// [`apply_surfaces_edit`] as a transaction step. Unlike [`apply_structural_page_edit`], a page
/// recorded nowhere (staging nor committed) is CREATED when the edit is not blank: a page whose only
/// content is a transformation layer still needs its record. A blank edit on such a page is a no-op.
/// Seeding and the "unchanged seed stages nothing" rule are those of `apply_structural_page_edit`.
///
/// # Errors
/// The committed fallback manifest could not be read for seeding, or the layers directory could not
/// be created for a new page.
pub(super) fn apply_surfaces_page_edit(
    txn: &mut ManifestTxn,
    page_idx: usize,
    fallback_dir: Option<&Path>,
    edit: &SurfacesEdit,
) -> Result<bool, String> {
    txn.ensure_page_staged(page_idx, fallback_dir)?;
    if txn.manifest.page(page_idx).is_none() {
        if edit.is_blank() {
            return Ok(false);
        }
        // `write_manifest` needs the directory; the raster / text writers create it the same way.
        ms_storage::global::storage()
            .create_dir_all(txn.layers_dir.to_string_lossy().as_ref())
            .map_err(|e| format!("create {}: {e}", txn.layers_dir.display()))?;
        txn.manifest.upsert_page(PageLayers {
            img_idx: page_idx,
            groups: Vec::new(),
            text_groups: Vec::new(),
            tree: Vec::new(),
            surfaces: Vec::new(),
        });
        let Some(page) = txn.manifest.pages.iter_mut().find(|p| p.img_idx == page_idx) else {
            return Ok(false);
        };
        apply_surfaces_edit(page, edit);
        return Ok(true);
    }
    apply_structural_page_edit(txn, page_idx, fallback_dir, |page| apply_surfaces_edit(page, edit))
}

/// Loads the page's transformation layers (schema v5 side table), staging page first, else the
/// committed one (the per-page fallback every page loader uses). Empty for an absent page.
///
/// # Errors
/// A manifest exists but cannot be read or parsed.
pub fn load_page_surfaces(primary_dir: &Path, fallback_dir: Option<&Path>, page_idx: usize) -> Result<Vec<SurfaceRec>, String> {
    let surfaces = read_page_with_fallback(primary_dir, fallback_dir, page_idx)?.map(|page| page.surfaces).unwrap_or_default();
    ms_log::trace_log!(cat::PERSIST, "load_page_surfaces page={} surfaces={}", page_idx, surfaces.len());
    Ok(surfaces)
}

/// Writes a page's [`SurfacesEdit`] in a one-operation [`ManifestTxn`] without a committed fallback
/// (the synchronous fallback of the doc's queued surfaces save).
///
/// # Errors
/// The manifest could not be read or written, or the directory could not be created.
pub fn save_page_surfaces(layers_dir: &Path, page_idx: usize, edit: &SurfacesEdit) -> Result<(), String> {
    let mut txn = ManifestTxn::begin(layers_dir)?;
    txn.save_page_surfaces(page_idx, edit, None)?;
    txn.commit().map(|_wrote| ())
}
