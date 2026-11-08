/*
File: models/layer_model/persist/merge.rs

Purpose:
The "save to project" step for the layers manifest: `merge_unsaved_layers_into_committed` merges
the staging manifest into the committed one per page, honouring text-page ownership.
*/

use super::{MANIFEST_FILE, MANIFEST_LOCK, read_manifest, write_manifest};
use crate::layer_model::manifest::{LayerKindRec, LayerRec, LayersManifest};
use ms_log::trace::cat;
use std::collections::HashSet;
use std::path::Path;

/// Merges the UNSAVED staging `layers.json` (`unsaved_layers_dir`) INTO the committed one
/// (`committed_layers_dir`) PER PAGE, and writes the merged result to the committed location. This is
/// the "save to project" step for `layers.json` — it must NOT be a file-level overwrite, because the
/// doc session's unsaved manifest only holds the pages the user actually visited, while the committed
/// manifest may carry more pages (e.g. all 23 written by the eager migration).
///
/// OWNERSHIP, two axes:
/// - A page present ONLY in the committed manifest (not in unsaved at all) is PRESERVED entirely (the
///   ВВД/13 truncation fix — never drop a committed page the session never touched).
/// - A page present in BOTH: for RASTERS/groups the unsaved page wins (the PS/typing session is
///   authoritative). For TEXT, the unsaved page wins ONLY when `owned_text_pages` contains it — i.e.
///   the session actually LOADED that page's text into the doc, so the unsaved text (including
///   DELETIONS) is authoritative. When the page is NOT owned (e.g. a PS raster-only edit on a page
///   whose text was never loaded), the committed page's TEXT nodes + text-group bands are PRESERVED —
///   otherwise the unsaved page's missing text would silently DROP the committed text (HIGH data loss),
///   while a naive "preserve absent text" would RESURRECT a legitimately-deleted text. Honoring
///   ownership avoids both. The committed text set is authoritative even when it is empty, so stale
///   unowned staging text cannot resurrect a committed deletion.
///
/// Transformation layers (schema v5 `surfaces`) follow the page: a page in both takes the staging
/// side table (like `groups`), while the committed text nodes kept for an unowned page keep their
/// committed `surface_binding` (a binding whose surface is gone reads as unbound).
///
/// `schema_version` is taken as the max of the two (never downgrade). No-op when there is no unsaved
/// manifest. Returns whether anything was written.
pub fn merge_unsaved_layers_into_committed(
    committed_layers_dir: &Path,
    unsaved_layers_dir: &Path,
    owned_text_pages: &HashSet<usize>,
) -> Result<bool, String> {
    let _span = ms_log::trace_scope!(
        cat::PERSIST,
        "merge_unsaved_layers_into_committed owned_text_pages={}",
        owned_text_pages.len()
    );
    let unsaved_path = unsaved_layers_dir.join(MANIFEST_FILE);
    let _guard = MANIFEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(unsaved) = read_manifest(&unsaved_path)? else {
        ms_log::trace_log!(
            cat::PERSIST,
            "merge_unsaved_layers_into_committed -> no unsaved manifest (no-op)"
        );
        return Ok(false); // nothing staged — committed stays as-is
    };
    let committed_path = committed_layers_dir.join(MANIFEST_FILE);
    let mut merged = read_manifest(&committed_path)?.unwrap_or_else(LayersManifest::empty);

    for mut page in unsaved.pages {
        let page_idx = page.img_idx;
        // For a page the session did NOT own text on, make the COMMITTED text nodes + text-group bands
        // authoritative on the unsaved (raster) page. An empty committed text set must also replace
        // stale unsaved text, so a committed deletion cannot be resurrected by the whole-page replace.
        if !owned_text_pages.contains(&page_idx)
            && let Some(committed_page) = merged.page(page_idx)
        {
            let committed_text: Vec<LayerRec> = committed_page
                .tree
                .iter()
                .filter(|r| r.kind == LayerKindRec::Text)
                .cloned()
                .collect();
            page.tree.retain(|r| r.kind != LayerKindRec::Text);
            page.tree.extend(committed_text);
            page.text_groups = committed_page.text_groups.clone();
        }
        merged.upsert_page(page);
    }
    merged.schema_version = merged.schema_version.max(unsaved.schema_version);
    ms_log::trace_log!(
        cat::PERSIST,
        "merge_unsaved_layers_into_committed merged_pages={} -> {}",
        merged.pages.len(),
        committed_path.display()
    );
    ms_storage::global::storage()
        .create_dir_all(committed_layers_dir.to_string_lossy().as_ref())
        .map_err(|e| format!("create {}: {e}", committed_layers_dir.display()))?;
    write_manifest(&committed_path, &merged)?;
    Ok(true)
}
