/*
File: models/layer_model/persist/mod.rs

Purpose:
Disk save/load for the layer model. Phase 1 persists the PS editor's normal (raster) layers only:
each layer's pre-effects base pixels go to a PNG in the layers dir, and the per-page tree is
recorded in `layers.json` (see `manifest.rs`). Text / group / effects nodes are part of the schema
but not produced yet; the loader skips any node it cannot yet materialize so a future writer cannot
break an older reader.

Staging:
Saves are written to the chapter's `*_unsaved/layers/` dir; the existing project-merge step copies
it into the main `layers/` on "save to project". Loads read the unsaved dir first and fall back to
the main dir (both for the manifest and for each PNG), mirroring how `text_images/` is loaded.

Transactions:
`ManifestTxn` is the one read-modify-write of a manifest under `MANIFEST_LOCK`; the page writers
(`save_page_rasters`, `write_page_text_payload`, `update_raster_effects`, and the structural
`save_page_band_order` / `save_page_grouping` / `save_page_surfaces`) are operations on it, so a caller that saves many
pages (the layer saver) commits once; the free functions of the same names are one-operation
transactions. PNGs are written before the manifest
names them; unreferenced PNGs are deleted only after the commit. Staging manifests are written
without fsync (`chapter_docs::chapter_doc_durability`).

Absent vs. empty in staging:
A page ABSENT from the staging manifest means "use the committed page" (per-page loader fallback and
merge). A deletion that empties a page that exists anywhere is therefore recorded as a
PRESENT-but-EMPTY page, never by removing it; both the raster and the text writer follow this rule.

Layout:
This file owns what every page writer shares: the file-name scheme, the manifest read / write,
`read_page_with_fallback`, `MANIFEST_LOCK` and the `ManifestTxn` transaction (with its checkpoint
and "unchanged" snapshot). The page operations live in submodules and are re-exported here, so the
public paths stay `persist::X`:
- `rasters`: raster layer save / load / add / geometry / effects, orphan-PNG pruning.
- `text`: text-node payload writer and loader, rendered-text PNGs.
- `structural`: band order, grouping edits, the page's transformation layers + bindings
  (`SurfacesEdit`), staging seeding (`ensure_page_staged`).
- `merge`: the "save to project" merge of the staging manifest into the committed one.
- `png`: PNG read (with staging fallback) and write through `ms_storage`.
*/

mod merge;
mod png;
mod rasters;
mod structural;
mod text;
#[cfg(test)]
mod tests;

pub use merge::merge_unsaved_layers_into_committed;
pub use rasters::{
    GroupMeta, PageRasterSpec, PageRasters, RasterLayerIn, RasterLayerOut, add_page_raster, load_page_rasters,
    save_page_rasters, update_raster_effects, update_raster_geometry,
};
pub use structural::{
    BandRef, GroupingEdit, SurfacesEdit, load_page_bands, load_page_surfaces, save_page_band_order, save_page_grouping,
    save_page_surfaces,
};
pub use text::{TextInlineIn, TextNodeIn, TextPayloadOut, load_page_text_nodes, write_page_text_payload, write_text_image};

use rasters::{apply_save_page_rasters, apply_update_raster_effects, prune_orphan_pngs};
use structural::{apply_band_order, apply_grouping_edit, apply_structural_page_edit, apply_surfaces_page_edit};
use text::apply_write_page_text_payload;

use super::manifest::{LayersManifest, PageLayers};
use ms_log::trace::cat;
use eframe::egui::ColorImage;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const MANIFEST_FILE: &str = "layers.json";

/// Logical store name used in a text node's `payload_ref`: the overlay payload (render params +
/// geometry) lives in `text_info.json`, in the same `layers/` folder.
pub const TEXT_PAYLOAD_STORE: &str = "text_info";

/// Serializes every `layers.json` read-modify-write. The manifest is shared by two independent
/// subsystems — the PS editor writes raster nodes, the typing tab writes text nodes — and the
/// typing save runs on a worker thread, so concurrent RMW must not interleave.
///
/// It stays in addition to the `ms_docstore` per-document lock because it guards a MULTI-STEP
/// critical section (manifest read, per-page edit, PNG writes/pruning, manifest write), not just
/// the whole-document write. Lock order is fixed: `MANIFEST_LOCK` first, then the document lock
/// taken inside `write_manifest` (`ms_docstore::write`). Nothing may take them the other way round.
static MANIFEST_LOCK: Mutex<()> = Mutex::new(());

/// Per-page base-PNG filename: `ps_p{page:04}_{uid}.png`. Public so a tab building a doc raster node
/// (`LayerNode.base_file`) names it exactly as `save_page_rasters` / `add_page_raster` write it.
#[must_use]
pub fn base_file_name(page_idx: usize, uid: &str) -> String {
    format!("ps_p{page_idx:04}_{uid}.png")
}

/// Per-page post-effects (rendered) PNG filename for a raster: `ps_p{page:04}_{uid}_fx.png`.
#[must_use]
pub fn rendered_file_name(page_idx: usize, uid: &str) -> String {
    format!("ps_p{page_idx:04}_{uid}_fx.png")
}

/// Prefix shared by every base PNG of a page, used to detect orphans to prune.
fn page_file_prefix(page_idx: usize) -> String {
    format!("ps_p{page_idx:04}_")
}

/// Per-page rendered-text PNG filename for a TEXT node: `ps_p{page:04}_{uid}_text.png`. Keyed by uid
/// so a text re-render overwrites in place; distinct from the raster `_fx` suffix.
#[must_use]
pub fn text_image_file_name(page_idx: usize, uid: &str) -> String {
    format!("ps_p{page_idx:04}_{uid}_text.png")
}

/// Reads `layers.json`, migrating any older on-disk format up to the current canonical shape. All
/// version/compat handling lives in `compat`; every reader here sees only a current-version manifest.
fn read_manifest(path: &Path) -> Result<Option<LayersManifest>, String> {
    super::compat::read_manifest(path)
}

/// Resolves one page with a PER-PAGE fallback: returns the PRIMARY (unsaved/staging) manifest's page
/// when present, else the COMMITTED (`fallback_dir`) manifest's page. This is load-bearing: a session
/// that has staged ANY page makes the primary `layers.json` EXIST, but a committed-only page X is NOT in
/// it (`primary.page(X) == None`). A manifest-level fallback ("only when the primary file is absent")
/// then returns empty for page X — so opening it loads ZERO text/rasters into the doc, and a later save
/// REPLACES the committed page with the empty staging one (DATA LOSS). Per-page fallback loads page X's
/// real committed content into the doc, so the owned/whole-page-replace merge stays faithful. READ-only.
fn read_page_with_fallback(
    primary_dir: &Path,
    fallback_dir: Option<&Path>,
    page_idx: usize,
) -> Result<Option<PageLayers>, String> {
    if let Some(m) = read_manifest(&primary_dir.join(MANIFEST_FILE))?
        && let Some(page) = m.page(page_idx)
    {
        return Ok(Some(page.clone()));
    }
    if let Some(dir) = fallback_dir
        && let Some(m) = read_manifest(&dir.join(MANIFEST_FILE))?
        && let Some(page) = m.page(page_idx)
    {
        return Ok(Some(page.clone()));
    }
    Ok(None)
}

/// Replaces the whole `layers.json` at `path` with `manifest` through `ms_docstore` (atomic
/// temp+rename on native). An existing manifest keeps its format (`.json` or `.db`); a NEW one is
/// created in the chapter's format (`ms_page_ops::chapter_docs::chapter_doc_for_write`, docstore
/// rule B.3). JSON bytes match the historical writer: 2-space pretty, struct field order, no
/// trailing newline. The parent directory must already exist (callers create it), as before.
/// Callers hold `MANIFEST_LOCK`; the document lock is taken inside (order: MANIFEST_LOCK → doc lock).
/// Durability comes from `ms_page_ops::chapter_docs::chapter_doc_durability`: a `{chapter}_unsaved`
/// staging manifest is not fsynced (JSON only; `.db` ignores it), a committed one is (`Contents`).
fn write_manifest(path: &Path, manifest: &LayersManifest) -> Result<(), String> {
    use ms_page_ops::chapter_docs;
    let kind = ms_docstore::DocKind::Layers;
    let durability = chapter_docs::chapter_doc_durability(path, kind, ms_docstore::Durability::Contents);
    let opts = ms_docstore::WriteOptions { create_parent_dirs: false, durability, ..ms_docstore::WriteOptions::default() };
    ms_docstore::write(&chapter_docs::chapter_doc_for_write(path, kind), manifest, opts)
        .map(|_fingerprint| ())
        .map_err(|e| match e {
            ms_docstore::DocStoreError::Serialize { cause, .. } => format!("serialize manifest: {cause}"),
            other => format!("write {}: {other}", path.display()),
        })
}

/// File removals a [`ManifestTxn`] defers until its manifest write has succeeded. Deleting a file the
/// OLD manifest still names before the NEW manifest is on disk would leave a dangling reference if
/// the write then failed; deferring keeps "a PNG named by the manifest exists" true at every step.
#[derive(Debug, Default)]
struct DeferredCleanup {
    /// Pages whose `ps_p{page:04}_*.png` files not referenced by the final page are pruned
    /// (scheduled by a raster save).
    prune_pages: Vec<usize>,
    /// `(page, file name)` of individual PNGs that became unreferenced (a replaced `_fx` render).
    remove_files: Vec<(usize, String)>,
}

/// The state of one page inside a [`ManifestTxn`] before an operation, restored by
/// [`ManifestTxn::rollback`] so a failed (or panicked) operation leaves no partial edit behind.
#[derive(Debug)]
pub(super) struct PageCheckpoint {
    page_idx: usize,
    page: Option<PageLayers>,
    touched: bool,
    prune_len: usize,
    remove_len: usize,
}

/// A page's serialized on-disk form, for the "would this write change anything" comparison.
#[derive(Debug)]
enum PageSnapshot {
    Absent,
    Value(serde_json::Value),
    /// Serialization failed; never equal to anything, so the comparison errs on the side of writing.
    Unknown,
}

impl PageSnapshot {
    /// The page as it reads back from disk: serialized, parsed and serialized again, so an in-memory
    /// value that the store would normalize (e.g. an inline image overlay's `render_data:
    /// Some(Null)`, which reads back as `None`) compares equal to the record already on disk.
    fn of(manifest: &LayersManifest, page_idx: usize) -> Self {
        let Some(page) = manifest.page(page_idx) else {
            return Self::Absent;
        };
        serde_json::to_value(page)
            .and_then(serde_json::from_value::<PageLayers>)
            .and_then(|read_back| serde_json::to_value(&read_back))
            .map_or(Self::Unknown, Self::Value)
    }

    /// Like [`of`](Self::of), but with the page's `tree` sorted by each node's serialized form, so two
    /// pages holding the same nodes in a different `tree` order compare equal. For the raster writer,
    /// which rebuilds `tree` in its own order (preserved nodes first) while readers order by `z`.
    fn of_unordered(manifest: &LayersManifest, page_idx: usize) -> Self {
        let Self::Value(mut value) = Self::of(manifest, page_idx) else {
            return Self::of(manifest, page_idx);
        };
        if let Some(tree) = value.get_mut("tree").and_then(serde_json::Value::as_array_mut) {
            tree.sort_by_cached_key(serde_json::Value::to_string);
        }
        Self::Value(value)
    }

    /// Whether both snapshots serialize identically (an `Unknown` side is never the same).
    fn same_as(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Absent, Self::Absent) => true,
            (Self::Value(a), Self::Value(b)) => a == b,
            _ => false,
        }
    }
}

/// ONE read-modify-write of a layers manifest (`layers.json` / `layers.db`) that any number of page
/// operations share, so a batch of page saves costs one document commit instead of one per page.
///
/// Holds `MANIFEST_LOCK` from [`begin`](Self::begin) until it is committed or dropped (lock order:
/// `MANIFEST_LOCK` → the document lock taken by the single write). Every operation is atomic within
/// the transaction: on `Err` its page is restored from a checkpoint, so one failing page never leaves
/// a half-edited record for the others' commit. PNGs an operation must reference are written during
/// the operation (before the manifest can name them); files that become unreferenced are deleted only
/// after [`commit`](Self::commit) wrote the manifest. Dropping a transaction without committing
/// writes no manifest (PNGs already written stay as unreferenced files for a later prune).
/// Not `Send` (it holds a `MutexGuard`): use it on the thread that began it.
pub struct ManifestTxn {
    layers_dir: PathBuf,
    manifest_path: PathBuf,
    manifest: LayersManifest,
    /// Whether any operation modified `manifest` (an untouched transaction commits without writing).
    touched: bool,
    cleanup: DeferredCleanup,
    /// Committed-tree manifests read at most once per transaction (seeding + `page_existed`).
    fallback_cache: HashMap<PathBuf, Result<Option<LayersManifest>, String>>,
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl ManifestTxn {
    /// Takes `MANIFEST_LOCK` and reads the manifest in `layers_dir` (an absent one starts empty).
    ///
    /// # Errors
    /// The manifest exists but cannot be read or parsed.
    pub fn begin(layers_dir: &Path) -> Result<Self, String> {
        let guard = MANIFEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let manifest_path = layers_dir.join(MANIFEST_FILE);
        let manifest = read_manifest(&manifest_path)?.unwrap_or_else(LayersManifest::empty);
        Ok(Self {
            layers_dir: layers_dir.to_path_buf(),
            manifest_path,
            manifest,
            touched: false,
            cleanup: DeferredCleanup::default(),
            fallback_cache: HashMap::new(),
            _guard: guard,
        })
    }

    /// Whether a [`commit`](Self::commit) would write the manifest.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.touched
    }

    /// [`save_page_rasters`] within this transaction. `fallback_dir` (the committed layers dir, when
    /// this transaction edits a staging manifest) seeds a page staging has no record of, so an emptied
    /// page is recorded PRESENT-but-EMPTY and overrides committed; `None` never seeds.
    ///
    /// # Errors
    /// Seeding (committed manifest unreadable), a PNG or a directory write failed; the page is left
    /// as it was before the call.
    pub fn save_page_rasters(&mut self, page_idx: usize, layers: &[RasterLayerOut], groups: &[GroupMeta], removed_uids: &[String], fallback_dir: Option<&Path>) -> Result<(), String> {
        self.guarded(page_idx, |txn| apply_save_page_rasters(txn, page_idx, layers, groups, removed_uids, fallback_dir)).map(|_changed| ())
    }

    /// [`write_page_text_payload`] within this transaction; see `apply_write_page_text_payload` for
    /// `elide_if_unchanged`. Returns whether the manifest was modified by this call.
    ///
    /// # Errors
    /// The committed fallback manifest could not be read for seeding; the page is left as it was.
    pub fn write_page_text_payload(&mut self, fallback_dir: Option<&Path>, page_idx: usize, nodes: &[TextPayloadOut], elide_if_unchanged: bool) -> Result<bool, String> {
        self.guarded(page_idx, |txn| apply_write_page_text_payload(txn, fallback_dir, page_idx, nodes, elide_if_unchanged))
    }

    /// [`update_raster_effects`] within this transaction.
    ///
    /// # Errors
    /// Seeding, the `_fx` PNG write, or a directory creation failed; the page is left as it was.
    pub fn update_raster_effects(&mut self, page_idx: usize, uid: &str, effects: &[serde_json::Value], rendered: Option<&ColorImage>, fallback_dir: Option<&Path>) -> Result<(), String> {
        self.guarded(page_idx, |txn| apply_update_raster_effects(txn, page_idx, uid, effects, rendered, fallback_dir)).map(|_changed| ())
    }

    /// [`save_page_band_order`] within this transaction. `fallback_dir` seeds a committed-only page
    /// (see `apply_structural_page_edit`); `None` keeps the free function's "absent page ⇒ no-op".
    /// Returns whether the manifest was modified.
    ///
    /// # Errors
    /// The committed fallback manifest could not be read for seeding; the page is left as it was.
    pub fn save_page_band_order(&mut self, page_idx: usize, order: &[BandRef], fallback_dir: Option<&Path>) -> Result<bool, String> {
        let _span = ms_log::trace_scope!(cat::PERSIST, "save_page_band_order page={} bands={}", page_idx, order.len());
        self.guarded(page_idx, |txn| apply_structural_page_edit(txn, page_idx, fallback_dir, |page| apply_band_order(page, order)))
    }

    /// [`save_page_grouping`] within this transaction. `fallback_dir` seeds a committed-only page
    /// (see `apply_structural_page_edit`); `None` keeps the free function's "absent page ⇒ no-op".
    /// Returns whether the manifest was modified.
    ///
    /// # Errors
    /// The committed fallback manifest could not be read for seeding; the page is left as it was.
    pub fn save_page_grouping(&mut self, page_idx: usize, edit: &GroupingEdit, fallback_dir: Option<&Path>) -> Result<bool, String> {
        let _span = ms_log::trace_scope!(
            cat::PERSIST,
            "save_page_grouping page={} new_groups={} remove_groups={}",
            page_idx,
            edit.new_groups.len(),
            edit.remove_groups.len()
        );
        self.guarded(page_idx, |txn| apply_structural_page_edit(txn, page_idx, fallback_dir, |page| apply_grouping_edit(page, edit)))
    }

    /// [`save_page_surfaces`] within this transaction: replaces the page's transformation layers and
    /// sets the listed nodes' bindings. `fallback_dir` seeds a committed-only page; a page recorded
    /// nowhere is created unless the edit is blank (see `apply_surfaces_page_edit`). Returns whether
    /// the manifest was modified.
    ///
    /// # Errors
    /// Seeding failed or the directory for a new page could not be created; the page is left as it
    /// was.
    pub fn save_page_surfaces(&mut self, page_idx: usize, edit: &SurfacesEdit, fallback_dir: Option<&Path>) -> Result<bool, String> {
        let _span = ms_log::trace_scope!(cat::PERSIST, "save_page_surfaces page={} surfaces={} bindings={}", page_idx, edit.surfaces.len(), edit.bindings.len());
        self.guarded(page_idx, |txn| apply_surfaces_page_edit(txn, page_idx, fallback_dir, edit))
    }

    /// Records `page_idx`'s current state so a multi-operation unit (e.g. a page's whole effects
    /// list, or code that may panic) can be undone with [`rollback`](Self::rollback).
    #[must_use]
    pub(super) fn checkpoint(&self, page_idx: usize) -> PageCheckpoint {
        PageCheckpoint {
            page_idx,
            page: self.manifest.page(page_idx).cloned(),
            touched: self.touched,
            prune_len: self.cleanup.prune_pages.len(),
            remove_len: self.cleanup.remove_files.len(),
        }
    }

    /// Restores the page, the dirty flag and the deferred cleanups recorded by `checkpoint`.
    /// Operations only ever touch their own page, so restoring that one page undoes them fully.
    pub(super) fn rollback(&mut self, checkpoint: PageCheckpoint) {
        match checkpoint.page {
            Some(page) => self.manifest.upsert_page(page),
            None => {
                self.manifest.remove_page(checkpoint.page_idx);
            }
        }
        self.touched = checkpoint.touched;
        self.cleanup.prune_pages.truncate(checkpoint.prune_len);
        self.cleanup.remove_files.truncate(checkpoint.remove_len);
    }

    /// Runs one page operation atomically: `Ok(true)` marks the transaction dirty, `Err` rolls the
    /// page back.
    fn guarded(&mut self, page_idx: usize, op: impl FnOnce(&mut Self) -> Result<bool, String>) -> Result<bool, String> {
        let checkpoint = self.checkpoint(page_idx);
        match op(self) {
            Ok(changed) => {
                self.touched |= changed;
                Ok(changed)
            }
            Err(err) => {
                self.rollback(checkpoint);
                Err(err)
            }
        }
    }

    /// `page_idx` of the committed manifest in `fallback_dir`, read at most once per transaction.
    fn fallback_page(&mut self, fallback_dir: &Path, page_idx: usize) -> Result<Option<PageLayers>, String> {
        let entry = self
            .fallback_cache
            .entry(fallback_dir.to_path_buf())
            .or_insert_with(|| read_manifest(&fallback_dir.join(MANIFEST_FILE)));
        match entry {
            Ok(manifest) => Ok(manifest.as_ref().and_then(|m| m.page(page_idx)).cloned()),
            Err(err) => Err(err.clone()),
        }
    }

    /// [`ensure_page_staged`](structural::ensure_page_staged) against this transaction's manifest and cached fallback.
    fn ensure_page_staged(&mut self, page_idx: usize, fallback_dir: Option<&Path>) -> Result<(), String> {
        if self.manifest.page(page_idx).is_some() {
            return Ok(());
        }
        let Some(fb) = fallback_dir else {
            return Ok(());
        };
        if let Some(page) = self.fallback_page(fb, page_idx)? {
            self.manifest.upsert_page(page);
        }
        Ok(())
    }

    /// Writes the manifest ONCE if any operation modified it, then runs the deferred removals.
    /// Returns whether the manifest was written. Releases `MANIFEST_LOCK`.
    ///
    /// # Errors
    /// The manifest write failed. Nothing was deleted then, and every operation of this transaction
    /// must be treated as not persisted.
    pub fn commit(self) -> Result<bool, String> {
        if !self.touched {
            return Ok(false);
        }
        ms_log::trace_log!(
            cat::PERSIST,
            "manifest txn commit {} pages={}",
            self.manifest_path.display(),
            self.manifest.pages.len()
        );
        write_manifest(&self.manifest_path, &self.manifest)?;
        self.run_deferred_cleanup();
        Ok(true)
    }

    /// Deletes the scheduled files, skipping any the committed manifest still references (so a later
    /// operation of the same transaction that re-referenced a file always wins).
    fn run_deferred_cleanup(&self) {
        let referenced = |page_idx: usize| -> HashSet<&str> {
            self.manifest
                .page(page_idx)
                .map(|p| p.tree.iter().flat_map(|r| [r.base_file.as_deref(), r.rendered_file.as_deref()]).flatten().collect())
                .unwrap_or_default()
        };
        for (page_idx, name) in &self.cleanup.remove_files {
            if !referenced(*page_idx).contains(name.as_str()) {
                // Best-effort: a leftover unreferenced PNG is harmless and pruned by a later raster save.
                let _ = ms_storage::global::storage().remove_file(self.layers_dir.join(name).to_string_lossy().as_ref());
            }
        }
        let mut pruned: HashSet<usize> = HashSet::new();
        for page_idx in &self.cleanup.prune_pages {
            if pruned.insert(*page_idx) {
                let keep = referenced(*page_idx);
                prune_orphan_pngs(&self.layers_dir, *page_idx, &keep);
            }
        }
    }
}
