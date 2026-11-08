/*
File: models/layer_model/persist/rasters.rs

Purpose:
Raster (normal) layer persistence: the save / load records (`RasterLayerOut` / `RasterLayerIn`,
`PageRasters`, `GroupMeta`), the whole-page raster writer `save_page_rasters` (+ its `ManifestTxn`
operation `apply_save_page_rasters`), `load_page_rasters`, the single-layer `add_page_raster`, the
in-place `update_raster_geometry` / `update_raster_effects`, and the post-commit pruning of
unreferenced `ps_p{page}_*` PNGs. The writers preserve the page's transformation layers and each
raster's `surface_binding` (written only by the page's `SurfacesEdit`).
*/

use super::png::{read_png_with_fallback, write_png};
use super::structural::ensure_page_staged;
use super::{
    MANIFEST_FILE, MANIFEST_LOCK, ManifestTxn, PageSnapshot, base_file_name, page_file_prefix, read_manifest,
    read_page_with_fallback, rendered_file_name, write_manifest,
};
use crate::layer_model::manifest::{
    DeformRec, GroupRec, LayerKindRec, LayerRec, LayersManifest, PageLayers, SurfaceBindingRec, TransformRec,
};
use ms_log::trace::cat;
use eframe::egui::ColorImage;
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// A raster layer handed in for saving (pixels borrowed from the live stack).
pub struct RasterLayerOut<'a> {
    pub uid: String,
    pub name: String,
    pub visible: bool,
    pub opacity: f32,
    pub transform: TransformRec,
    /// Optional mesh-deform grid (cols×rows control points, absolute page px). When present the
    /// layer is positioned by this mesh rather than its affine `transform` (mirrors text deform).
    pub deform: Option<DeformRec>,
    /// Stable uid of the group this layer belongs to, if any.
    pub group_uid: Option<String>,
    /// The display image. Written as the base PNG only when `pixels_dirty` (the layer's *base* pixels
    /// actually changed) or the layer has no recorded base PNG yet; otherwise the on-disk base PNG,
    /// `rendered_file` and `effects` chain are preserved from the manifest so a non-destructive effects
    /// chain set by another tab survives a whole-page save. `None` = pixels not carried (legal only for
    /// a clean layer whose PNG is recorded); a layer that needs its PNG written fails the write.
    pub image: Option<&'a ColorImage>,
    /// Size of the base pixels in px (`[width, height]`); recorded as `image_size` when a preserved
    /// record has none. Equals `image.size` whenever `image` is `Some`.
    pub image_size: [usize; 2],
    /// True when this layer's *base* pixels were edited (paint/cut/merge/effects-bake), so the base
    /// PNG must be rewritten and any non-destructive effects chain dropped (baked in).
    pub pixels_dirty: bool,
    /// Optional mask-clip flag (typing tab): whether the raster is clipped to the page mask. `None`/
    /// `Some(false)` ⇒ no clip (rasters default OFF). Round-trips through `LayerRec.mask_clip`.
    pub mask_clip: Option<bool>,
}

/// A raster layer decoded back from disk.
pub struct RasterLayerIn {
    pub uid: String,
    pub name: String,
    pub visible: bool,
    pub opacity: f32,
    pub transform: TransformRec,
    /// Optional mesh-deform grid decoded from disk (absolute page px). `None` for affine rasters.
    pub deform: Option<DeformRec>,
    pub group_uid: Option<String>,
    /// Optional mask-clip flag decoded from disk. `None`/`Some(false)` ⇒ no clip (rasters default OFF).
    pub mask_clip: Option<bool>,
    /// The display image: the post-effects render (`rendered_file`) when effects are present,
    /// otherwise the base PNG.
    pub image: ColorImage,
    /// The pre-effects (base) pixels, decoded from `base_file`. Equals `image` when no effects are
    /// present; with effects it is the original so the chain stays reversible. Falls back to a clone
    /// of `image` if the base PNG cannot be decoded.
    pub base_image: ColorImage,
    /// The base (pre-effects) PNG name, so callers can re-render the effects chain from the original.
    pub base_file: String,
    /// Post-effects chain (non-destructive). Empty = no effects.
    pub effects: Vec<serde_json::Value>,
    /// Schema v5: the transformation-layer binding as stored (not yet checked against the page's
    /// surfaces; the doc load drops a binding to a missing or inert surface).
    pub surface_binding: Option<SurfaceBindingRec>,
}

/// A layer group's metadata (single-level groups; `parent_uid` is reserved for future nesting).
#[derive(Debug, Clone)]
pub struct GroupMeta {
    pub uid: String,
    pub name: String,
    pub visible: bool,
    pub opacity: f32,
    /// Panel-only collapse state (children hidden in the PS layers panel).
    pub collapsed: bool,
}

/// Everything decoded for a page: its groups plus its raster layers (bottom-to-top).
pub struct PageRasters {
    pub groups: Vec<GroupMeta>,
    pub layers: Vec<RasterLayerIn>,
}

/// Writes (or clears) the persisted raster layers for one page in `layers_dir`.
///
/// The page entry in `layers.json` is rewritten from `layers` (ordered bottom-to-top). The caller
/// (the PS editor) is authoritative only over the rasters it actually loaded into its stack: a
/// raster node already in the manifest whose uid is **not** in `layers` is preserved verbatim
/// (effects + PNGs intact) — it belongs to another tab (e.g. the typing tab added/effected it while
/// the PS stack was stale or had never loaded it). Only uids listed in `removed_uids` (rasters the
/// PS editor explicitly deleted/merged away this session) are dropped from the manifest and pruned.
/// Any base PNG for this page that is no longer referenced is deleted. When nothing is written and
/// the page had nothing persisted, this is a no-op (it does not create an empty manifest or directory).
///
/// One manifest transaction ([`ManifestTxn`]): the unreferenced PNGs are pruned only AFTER the new
/// manifest is written, so a failed write never leaves the old manifest naming a deleted file.
///
/// This entry point knows no committed tree, so it never seeds a page that is absent from
/// `layers_dir` (see [`ManifestTxn::save_page_rasters`] for the seeding variant a staging writer
/// should use). A page already recorded in `layers_dir` that is emptied stays PRESENT-but-EMPTY.
pub fn save_page_rasters(
    layers_dir: &Path,
    page_idx: usize,
    layers: &[RasterLayerOut],
    groups: &[GroupMeta],
    removed_uids: &[String],
) -> Result<(), String> {
    let mut txn = ManifestTxn::begin(layers_dir)?;
    txn.save_page_rasters(page_idx, layers, groups, removed_uids, None)?;
    txn.commit().map(|_wrote| ())
}

/// Body of [`save_page_rasters`] applied to an open transaction's in-memory `manifest`. Writes the
/// dirty/new base PNGs immediately (a PNG must exist before a manifest names it) and schedules the
/// page's orphan prune for after the commit. Returns whether the manifest was modified (`false` for
/// the "nothing to write and nothing recorded" no-op, and for a seeded page the write would not
/// change).
///
/// `fallback_dir` is the committed layers dir when `txn` edits a staging manifest: a page absent from
/// staging is first seeded from it (the per-page "absent in staging == committed" contract), so the
/// committed text and unowned rasters are carried and an emptied page can be recorded as an explicit
/// PRESENT-but-EMPTY override instead of falling back to committed.
pub(super) fn apply_save_page_rasters(
    txn: &mut ManifestTxn,
    page_idx: usize,
    layers: &[RasterLayerOut],
    groups: &[GroupMeta],
    removed_uids: &[String],
    fallback_dir: Option<&Path>,
) -> Result<bool, String> {
    let _span = ms_log::trace_scope!(
        cat::PERSIST,
        "save_page_rasters page={} layers={} groups={} removed={}",
        page_idx,
        layers.len(),
        groups.len(),
        removed_uids.len()
    );
    let layers_dir = txn.layers_dir.clone();
    let layers_dir = layers_dir.as_path();
    // Seed a page staging has no record of from the committed fallback, mirroring the text / effects
    // writers. Without it an absent staging page means "committed wins": deleting its last raster
    // could not be expressed (the page stayed absent, so loader and merge fell back to the committed
    // rasters), and a partial raster edit staged a page without the committed text.
    let staged_before = txn.manifest.page(page_idx).is_some();
    txn.ensure_page_staged(page_idx, fallback_dir)?;
    // A page recorded anywhere (staging, or committed via the seed) is kept PRESENT even when emptied.
    let page_existed = txn.manifest.page(page_idx).is_some();
    let seeded_before = (page_existed && !staged_before).then(|| PageSnapshot::of_unordered(&txn.manifest, page_idx));
    let mut wrote_png = false;
    let manifest = &mut txn.manifest;

    // Text nodes and their group bands (written by the typing tab) must survive a raster rewrite.
    let preserved: Vec<LayerRec> = manifest
        .page(page_idx)
        .map(|p| {
            p.tree
                .iter()
                .filter(|r| r.kind != LayerKindRec::Raster)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    // Raster nodes the caller does not own — present in the manifest but absent from `layers` and
    // not explicitly removed — belong to another tab (it added/effected them while this caller's
    // stack was stale). Preserve them verbatim so a whole-page raster save never clobbers another
    // tab's rasters or their non-destructive effects.
    let out_uids: HashSet<&str> = layers.iter().map(|l| l.uid.as_str()).collect();
    let removed_set: HashSet<&str> = removed_uids.iter().map(|s| s.as_str()).collect();
    let preserved_rasters: Vec<LayerRec> = manifest
        .page(page_idx)
        .map(|p| {
            p.tree
                .iter()
                .filter(|r| {
                    r.kind == LayerKindRec::Raster
                        && !out_uids.contains(r.uid.as_str())
                        && !removed_set.contains(r.uid.as_str())
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let preserved_text_groups = manifest
        .page(page_idx)
        .map(|p| p.text_groups.clone())
        .unwrap_or_default();
    // Raster band Z is stable: an existing layer keeps its Z (set by content saves or PS band
    // reordering); a brand-new layer is placed on top of every current band.
    let existing_raster_z: HashMap<String, u32> = manifest
        .page(page_idx)
        .map(|p| {
            p.tree
                .iter()
                .filter(|r| r.kind == LayerKindRec::Raster)
                .map(|r| (r.uid.clone(), r.z))
                .collect()
        })
        .unwrap_or_default();
    // Non-destructive effects: when a raster's base pixels were NOT edited, preserve its on-disk
    // base PNG + rendered PNG + effects chain + base `image_size` (another tab may own the effects).
    type ExistingRaster = (
        Option<String>,
        Option<String>,
        Vec<serde_json::Value>,
        Option<[usize; 2]>,
    );
    let existing_rasters: HashMap<String, ExistingRaster> = manifest
        .page(page_idx)
        .map(|p| {
            p.tree
                .iter()
                .filter(|r| r.kind == LayerKindRec::Raster)
                .map(|r| {
                    (
                        r.uid.clone(),
                        (
                            r.base_file.clone(),
                            r.rendered_file.clone(),
                            r.effects.clone(),
                            r.image_size,
                        ),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    // Mask-clip: a writer that does not own the flag (e.g. the PS editor, whose `Layer` has no
    // mask-clip) passes `None`; preserve the existing on-disk value in that case so a typing-set clip
    // is never clobbered by a PS whole-page save. `Some(_)` from the writer (the doc flush) wins.
    let existing_mask_clip: HashMap<String, Option<bool>> = manifest
        .page(page_idx)
        .map(|p| {
            p.tree
                .iter()
                .filter(|r| r.kind == LayerKindRec::Raster)
                .map(|r| (r.uid.clone(), r.mask_clip))
                .collect()
        })
        .unwrap_or_default();
    // Transformation-layer bindings are written by the page's `Surfaces` structural edit (the doc
    // owns them); this writer preserves whatever the record already carries.
    let existing_binding: HashMap<String, Option<SurfaceBindingRec>> = manifest
        .page(page_idx)
        .map(|p| {
            p.tree
                .iter()
                .filter(|r| r.kind == LayerKindRec::Raster)
                .map(|r| (r.uid.clone(), r.surface_binding.clone()))
                .collect()
        })
        .unwrap_or_default();
    // The page's surfaces (schema v5 side table) are carried verbatim.
    let preserved_surfaces = manifest.page(page_idx).map(|p| p.surfaces.clone()).unwrap_or_default();
    let mut next_top_z = manifest
        .page(page_idx)
        .map(|p| {
            p.tree
                .iter()
                .map(|r| r.z)
                .chain(p.text_groups.iter().map(|g| g.z))
                .chain(p.surfaces.iter().map(|s| s.z))
                .max()
                .map_or(0, |m| m + 1)
        })
        .unwrap_or(0);

    // Nothing to write and nothing recorded before: avoid creating empty artifacts on bare page
    // visits.
    let layers_dir_str = layers_dir.to_string_lossy();
    if layers.is_empty()
        && groups.is_empty()
        && !page_existed
        && !ms_storage::global::storage().exists(layers_dir_str.as_ref())
    {
        return Ok(false);
    }

    ms_storage::global::storage()
        .create_dir_all(layers_dir_str.as_ref())
        .map_err(|e| format!("create {}: {e}", layers_dir.display()))?;

    // Preserved (other-tab) rasters are carried verbatim; their PNGs survive the deferred prune
    // because the final page still references them.
    let mut recs: Vec<LayerRec> = preserved;
    recs.extend(preserved_rasters);
    for layer in layers.iter() {
        let z = existing_raster_z
            .get(&layer.uid)
            .copied()
            .unwrap_or_else(|| {
                let z = next_top_z;
                next_top_z += 1;
                z
            });
        let existing = existing_rasters.get(&layer.uid);
        // Preserve the original base PNG + effects when the base pixels were not edited, so a
        // non-destructive effects chain (set by the typing tab) survives a PS whole-page save.
        let (base_file, rendered_file, effects, image_size) = match existing {
            Some((Some(base), rendered, eff, size)) if !layer.pixels_dirty => {
                (
                    base.clone(),
                    rendered.clone(),
                    eff.clone(),
                    size.unwrap_or(layer.image_size),
                )
            }
            _ => {
                // Dirty or new: (re)write the base PNG from the (display==base) image; effects bake in.
                // Without carried pixels there is nothing to write; failing (the transaction's guard
                // rolls the page back) keeps the caller's dirty state so its next save carries them.
                let Some(image) = layer.image else {
                    return Err(format!("raster {}: base pixels not carried and no persisted PNG", layer.uid));
                };
                let file = base_file_name(page_idx, &layer.uid);
                write_png(&layers_dir.join(&file), image)?;
                wrote_png = true;
                (file, None, Vec::new(), image.size)
            }
        };
        recs.push(LayerRec {
            uid: layer.uid.clone(),
            name: layer.name.clone(),
            kind: LayerKindRec::Raster,
            z,
            layer_idx: None,
            pinned: false,
            pinned_by_group: false,
            group_uid: layer.group_uid.clone(),
            visible: layer.visible,
            opacity: layer.opacity,
            transform: Some(layer.transform),
            deform: layer.deform.clone(),
            base_file: Some(base_file),
            rendered_file,
            image_size: Some(image_size),
            effects,
            payload_ref: None,
            render_data: None,
            overlay_is_image: None,
            // The owning writer's value wins; a non-owning writer (PS, `None`) preserves the on-disk one.
            mask_clip: layer
                .mask_clip
                .or_else(|| existing_mask_clip.get(&layer.uid).copied().flatten()),
            // TEXT-only fields (schema v4): a raster has no centering-assist state.
            text_centers: None,
            centering_frame: None,
            surface_binding: existing_binding.get(&layer.uid).cloned().flatten(),
        });
    }

    let group_recs: Vec<GroupRec> = groups
        .iter()
        .map(|g| GroupRec {
            uid: g.uid.clone(),
            name: g.name.clone(),
            visible: g.visible,
            opacity: g.opacity,
            collapsed: g.collapsed,
            parent_uid: None,
        })
        .collect();

    // WRITE-keep-present (same rule as the text writer): only a page recorded NOWHERE that is still
    // empty is omitted. An emptied page that existed stays as an explicit PRESENT-but-EMPTY record:
    // absent would mean "fall back to committed" to the loader and the merge, resurrecting the deleted
    // rasters (or, for a staged text tombstone, the deleted committed text).
    if recs.is_empty() && group_recs.is_empty() && preserved_surfaces.is_empty() && !page_existed {
        manifest.remove_page(page_idx);
        ms_log::trace_log!(
            cat::PERSIST,
            "save_page_rasters page={} never recorded and empty, omitted",
            page_idx
        );
    } else {
        ms_log::trace_log!(
            cat::PERSIST,
            "save_page_rasters page={} recs={} groups={}",
            page_idx,
            recs.len(),
            group_recs.len()
        );
        manifest.upsert_page(PageLayers {
            img_idx: page_idx,
            groups: group_recs,
            text_groups: preserved_text_groups,
            tree: recs,
            surfaces: preserved_surfaces,
        });
    }
    if let Some(before) = seeded_before
        && !wrote_png
        && before.same_as(&PageSnapshot::of_unordered(&txn.manifest, page_idx))
    {
        // The seeded committed page is unchanged: undo the seed so a no-op save stages nothing.
        txn.manifest.remove_page(page_idx);
        ms_log::trace_log!(cat::PERSIST, "save_page_rasters page={} unchanged vs committed, elided", page_idx);
        return Ok(false);
    }
    // Orphan PNGs are pruned only after the manifest naming the new page set is written.
    txn.cleanup.prune_pages.push(page_idx);
    Ok(true)
}

/// Loads the persisted raster layers for one page, ordered bottom-to-top.
///
/// `primary_dir` (the unsaved staging dir) is consulted first for both the manifest and each PNG,
/// falling back to `fallback_dir` (the main layers dir). Nodes that are not yet materializable
/// (text / group) or whose PNG is missing are skipped with a warning. Missing dirs yield an empty
/// list rather than an error.
pub fn load_page_rasters(
    primary_dir: &Path,
    fallback_dir: Option<&Path>,
    page_idx: usize,
) -> Result<PageRasters, String> {
    let _span = ms_log::trace_scope!(cat::PERSIST, "load_page_rasters page={}", page_idx);
    let empty = || PageRasters {
        groups: Vec::new(),
        layers: Vec::new(),
    };
    // PER-PAGE fallback: a committed-only page (absent from the staging manifest) must still load its
    // committed rasters/groups (the PNGs are then resolved from either dir below).
    let Some(page) = read_page_with_fallback(primary_dir, fallback_dir, page_idx)? else {
        ms_log::trace_log!(
            cat::PERSIST,
            "load_page_rasters page={} -> no manifest page (empty)",
            page_idx
        );
        return Ok(empty());
    };

    let groups: Vec<GroupMeta> = page
        .groups
        .iter()
        .map(|g| GroupMeta {
            uid: g.uid.clone(),
            name: g.name.clone(),
            visible: g.visible,
            opacity: g.opacity,
            collapsed: g.collapsed,
        })
        .collect();

    let mut nodes: Vec<&LayerRec> = page.tree.iter().collect();
    nodes.sort_by_key(|rec| rec.z);

    let mut out = Vec::new();
    for rec in nodes {
        if rec.kind != LayerKindRec::Raster {
            // Text / group nodes are not materializable into a raster layer in this phase.
            continue;
        }
        let Some(base_file) = rec.base_file.clone() else {
            continue;
        };
        let Some(transform) = rec.transform else {
            ms_log::runtime_log::log_warn(format!(
                "[layers] raster {base_file} for page {page_idx} has no transform, skipping"
            ));
            continue;
        };
        // Non-destructive effects: display the rendered (post-effects) PNG when present, else the
        // base. Only the base's size is recorded in `image_size`, so the size check applies only to
        // the base load.
        let has_effects = !rec.effects.is_empty();
        let display_file = match (has_effects, rec.rendered_file.as_deref()) {
            (true, Some(rendered)) => rendered,
            _ => base_file.as_str(),
        };
        let image = match read_png_with_fallback(primary_dir, fallback_dir, display_file) {
            Some(img) => img,
            None => {
                ms_log::runtime_log::log_warn(format!(
                    "[layers] missing image {display_file} for page {page_idx}, skipping layer"
                ));
                continue;
            }
        };
        if display_file == base_file.as_str()
            && let Some(expected) = rec.image_size
            && image.size != expected
        {
            ms_log::runtime_log::log_warn(format!(
                "[layers] {base_file}: size {:?} != recorded {:?}, skipping",
                image.size, expected
            ));
            continue;
        }
        // The pre-effects base pixels (so effects stay reversible). Reuse `image` when it already is
        // the base; otherwise decode the base PNG, falling back to the display image on failure.
        let base_image = if display_file == base_file.as_str() {
            image.clone()
        } else {
            read_png_with_fallback(primary_dir, fallback_dir, base_file.as_str())
                .unwrap_or_else(|| image.clone())
        };
        out.push(RasterLayerIn {
            uid: rec.uid.clone(),
            name: rec.name.clone(),
            visible: rec.visible,
            opacity: rec.opacity,
            transform,
            deform: rec.deform.clone(),
            group_uid: rec.group_uid.clone(),
            mask_clip: rec.mask_clip,
            image,
            base_image,
            base_file,
            effects: rec.effects.clone(),
            surface_binding: rec.surface_binding.clone(),
        });
    }
    ms_log::trace_log!(
        cat::PERSIST,
        "load_page_rasters page={} -> rasters={} groups={}",
        page_idx,
        out.len(),
        groups.len()
    );
    Ok(PageRasters {
        groups,
        layers: out,
    })
}

/// One new raster node for [`add_page_raster`]: where it goes, its node fields and its pixels.
pub struct PageRasterSpec<'a> {
    /// Page the raster is appended to.
    pub page_idx: usize,
    /// Stable node uid; also names the PNG (`ps_p{page:04}_{uid}.png`).
    pub uid: &'a str,
    /// Display name of the node.
    pub name: &'a str,
    pub visible: bool,
    /// Node opacity in `0.0..=1.0`.
    pub opacity: f32,
    pub transform: TransformRec,
    /// The raster pixels, written as the node's base PNG.
    pub image: &'a ColorImage,
}

/// Appends a single new raster node (`spec`) on top of its page's current band stack and writes its
/// PNG (`ps_p{page:04}_{uid}.png`) into `layers_dir`, preserving every other node / group /
/// text-group. A page absent from `layers_dir`'s manifest is first seeded from `fallback_dir`'s
/// (the committed tree). Returns the PNG file name. Used by tabs (e.g. the typing tab adding an
/// external image as a raster) that need to add one raster without rewriting the whole page like
/// `save_page_rasters` does.
///
/// # Errors
/// A message naming the path when the manifest cannot be read or written, or the directory or
/// PNG cannot be created.
pub fn add_page_raster(
    layers_dir: &Path,
    fallback_dir: Option<&Path>,
    spec: &PageRasterSpec<'_>,
) -> Result<String, String> {
    let PageRasterSpec { page_idx, uid, name, visible, opacity, transform, image } = *spec;
    let _span = ms_log::trace_scope!(
        cat::PERSIST,
        "add_page_raster page={} uid={} size={}x{}",
        page_idx,
        uid,
        image.size[0],
        image.size[1]
    );
    let manifest_path = layers_dir.join(MANIFEST_FILE);
    let _guard = MANIFEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut manifest = read_manifest(&manifest_path)?.unwrap_or_else(LayersManifest::empty);
    ms_storage::global::storage()
        .create_dir_all(layers_dir.to_string_lossy().as_ref())
        .map_err(|e| format!("create {}: {e}", layers_dir.display()))?;

    let file = base_file_name(page_idx, uid);
    write_png(&layers_dir.join(&file), image)?;

    // DATA-SAFETY: seed the committed page (its TEXT + rasters + groups) into the staging manifest when
    // this page is not yet staged. Creating a bare `tree: Vec::new()` page (the old behaviour) staged a
    // TEXT-LESS page on top of a typeset committed page; the doc reload then saw zero text and the
    // save-to-project merge dropped the committed text. Seeding mirrors `read_page_with_fallback`.
    ensure_page_staged(&mut manifest, page_idx, fallback_dir)?;

    // Reuse-or-create the page entry; the new raster gets a Z above every existing band.
    let page = match manifest.pages.iter_mut().find(|p| p.img_idx == page_idx) {
        Some(p) => p,
        None => {
            manifest.upsert_page(PageLayers {
                img_idx: page_idx,
                groups: Vec::new(),
                text_groups: Vec::new(),
                tree: Vec::new(),
                surfaces: Vec::new(),
            });
            manifest
                .pages
                .iter_mut()
                .find(|p| p.img_idx == page_idx)
                .expect("just inserted")
        }
    };
    let top_z = page
        .tree
        .iter()
        .map(|r| r.z)
        .chain(page.text_groups.iter().map(|g| g.z))
        .chain(page.surfaces.iter().map(|s| s.z))
        .max()
        .map_or(0, |m| m + 1);
    page.tree.push(LayerRec {
        uid: uid.to_string(),
        name: name.to_string(),
        kind: LayerKindRec::Raster,
        z: top_z,
        layer_idx: None,
        pinned: false,
        pinned_by_group: false,
        group_uid: None,
        visible,
        opacity,
        transform: Some(transform),
        deform: None,
        base_file: Some(file.clone()),
        rendered_file: None,
        image_size: Some(image.size),
        effects: Vec::new(),
        payload_ref: None,
        render_data: None,
        overlay_is_image: None,
        mask_clip: None,
        // TEXT-only fields (schema v4): a raster has no centering-assist state.
        text_centers: None,
        centering_frame: None,
        // A new raster is unbound; binding happens through the doc's placement.
        surface_binding: None,
    });
    write_manifest(&manifest_path, &manifest)?;
    Ok(file)
}

/// Updates a single raster node's transform AND deform mesh (no PNG IO) — used by the typing tab's
/// raster perspective transform mode, where a mesh-handle drag changes both the deform grid and the
/// affine transform (kept in sync). Single-node and staging-aware: `ensure_page_staged` seeds a
/// committed-only page so the edit is not silently lost. A no-op if the page or node is absent.
///
/// `deform` is written verbatim, so `None` CLEARS an existing mesh — pass the node's current mesh
/// when only the transform changes.
pub fn update_raster_geometry(
    layers_dir: &Path,
    page_idx: usize,
    uid: &str,
    transform: TransformRec,
    deform: Option<DeformRec>,
    fallback_dir: Option<&Path>,
) -> Result<(), String> {
    let _span = ms_log::trace_scope!(
        cat::PERSIST,
        "update_raster_geometry page={} uid={} has_deform={}",
        page_idx,
        uid,
        deform.is_some()
    );
    let manifest_path = layers_dir.join(MANIFEST_FILE);
    let _guard = MANIFEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut manifest = read_manifest(&manifest_path)?.unwrap_or_else(LayersManifest::empty);
    ensure_page_staged(&mut manifest, page_idx, fallback_dir)?;
    let Some(page) = manifest.pages.iter_mut().find(|p| p.img_idx == page_idx) else {
        return Ok(());
    };
    if let Some(node) = page
        .tree
        .iter_mut()
        .find(|r| r.kind == LayerKindRec::Raster && r.uid == uid)
    {
        node.transform = Some(transform);
        node.deform = deform;
        ms_storage::global::storage()
            .create_dir_all(layers_dir.to_string_lossy().as_ref())
            .map_err(|e| format!("create {}: {e}", layers_dir.display()))?;
        write_manifest(&manifest_path, &manifest)?;
    }
    Ok(())
}

/// Sets a raster's non-destructive effects chain. With `rendered` (the post-effects pixels), writes
/// the rendered PNG (`rendered_file_name`) and records `rendered_file`; without it (empty chain),
/// clears `rendered_file` and deletes any stale rendered PNG. The base PNG is never touched, so the
/// effects stay fully reversible across restarts. A no-op if the page or node is absent.
///
/// One manifest transaction ([`ManifestTxn`]); a replaced rendered PNG is deleted only after the
/// manifest that no longer names it is written.
pub fn update_raster_effects(
    layers_dir: &Path,
    page_idx: usize,
    uid: &str,
    effects: &[serde_json::Value],
    rendered: Option<&ColorImage>,
    fallback_dir: Option<&Path>,
) -> Result<(), String> {
    let mut txn = ManifestTxn::begin(layers_dir)?;
    txn.update_raster_effects(page_idx, uid, effects, rendered, fallback_dir)?;
    txn.commit().map(|_wrote| ())
}

/// Body of [`update_raster_effects`] applied to an open transaction. Writes the new `_fx` PNG
/// immediately and schedules the removal of a replaced one for after the commit. Returns whether the
/// manifest was modified (`false` when the page or node is absent).
pub(super) fn apply_update_raster_effects(
    txn: &mut ManifestTxn,
    page_idx: usize,
    uid: &str,
    effects: &[serde_json::Value],
    rendered: Option<&ColorImage>,
    fallback_dir: Option<&Path>,
) -> Result<bool, String> {
    let _span = ms_log::trace_scope!(
        cat::PERSIST,
        "update_raster_effects page={} uid={} effects_len={} has_rendered={}",
        page_idx,
        uid,
        effects.len(),
        rendered.is_some()
    );
    txn.ensure_page_staged(page_idx, fallback_dir)?;
    let layers_dir = txn.layers_dir.clone();
    let Some(page) = txn.manifest.pages.iter_mut().find(|p| p.img_idx == page_idx) else {
        return Ok(false);
    };
    let Some(node) = page
        .tree
        .iter_mut()
        .find(|r| r.kind == LayerKindRec::Raster && r.uid == uid)
    else {
        return Ok(false);
    };
    ms_storage::global::storage()
        .create_dir_all(layers_dir.to_string_lossy().as_ref())
        .map_err(|e| format!("create {}: {e}", layers_dir.display()))?;
    let old_rendered = node.rendered_file.clone();
    match (effects.is_empty(), rendered) {
        (false, Some(image)) => {
            let fx = rendered_file_name(page_idx, uid);
            write_png(&layers_dir.join(&fx), image)?;
            node.rendered_file = Some(fx);
            node.effects = effects.to_vec();
        }
        _ => {
            // No effects: drop the chain and remove the stale rendered PNG.
            node.rendered_file = None;
            node.effects = Vec::new();
        }
    }
    // A now-unreferenced old rendered PNG is removed after the commit (never before: until the new
    // manifest is written the old one still names it).
    if let Some(old) = old_rendered
        && node.rendered_file.as_deref() != Some(old.as_str())
    {
        txn.cleanup.remove_files.push((page_idx, old));
    }
    Ok(true)
}

/// Removes this page's `ps_p{page:04}_*.png` files (base, `_fx` and `_text` renders) whose name is
/// not in `keep` — the files the committed page references.
pub(super) fn prune_orphan_pngs(layers_dir: &Path, page_idx: usize, keep: &HashSet<&str>) {
    let prefix = page_file_prefix(page_idx);
    let Ok(entries) = ms_storage::global::storage().read_dir(layers_dir.to_string_lossy().as_ref())
    else {
        return;
    };
    for entry in entries {
        // `DirEntry.name` is only the final component; rebuild the child path by joining the dir.
        let name = entry.name;
        if name.starts_with(&prefix) && name.ends_with(".png") && !keep.contains(name.as_str()) {
            let child = layers_dir.join(&name);
            let _ = ms_storage::global::storage().remove_file(child.to_string_lossy().as_ref());
        }
    }
}
