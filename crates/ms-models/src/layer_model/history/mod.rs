/*
File: crates/ms-models/src/layer_model/history/mod.rs

Purpose:
The ONE undo/redo history of the layer document, shared by every tab that edits layers (the PS
editor and the typing tab). It is per CHAPTER: it lives inside `LayerDoc`, every op names its page,
and it survives page switches; only an evicted page's entries are pruned (`LayerDoc::evict_page`).

Main responsibilities:
- the reversible op vocabulary (`LayerEditOp`, including the transformation-layer ops built by
  `surface/`) and its values (`NodeGeometry` with the surface binding, `GroupMetaValue`, `ZSlot`,
  `LifecycleDir`), plus the stable kind ids tabs localize (`LayerEditKind`);
- the typed failure surface (`LayerEditError`);
- the doc-side driver: `LayerDoc::record_edit` (observer style, after the live mutation),
  `LayerDoc::undo` / `redo` (apply through `ms_actions::ActionHistory`, then persist the page through
  the doc's own saver funnels) and the read-only queries (`can_undo`, `peek_undo_kind`, ...);
- the page-persistence rule of an undo step (`PagePersist`).

Key structures: `LayerEditOp`, `NodeGeometry`, `LayerEditError`, `UndoOutcome`, `PagePersist`.

Notes:
- Ops mutate the DOC only. Tabs never apply an op to their runtime: they re-project the page when its
  `page_revision` moves, exactly as for any other doc edit.
- `ActionHistory` drops an op whose apply failed and exposes no peek of the op itself, so the driver
  (a) learns what a step did from the `AppliedStep` that `apply` leaves on the doc, (b) steps past
  an entry whose target left the page (`TargetGone`, the PS precedent) or whose transformation-layer
  step was refused by the current state of other nodes (`Surface`; the doc is unchanged), and (c)
  prunes the page's remaining entries on any other failure, because that page's stack no longer
  matches the doc.
- Labels are stable ids, not UI text: this crate has no i18n; tabs map `LayerEditKind` to a key.
  Each entry also carries its record stamp (`HistoryEntry::seq`, read via the engine's typed
  `peek_undo` / `peek_redo`): the history clock tabs order their own outside steps against
  (`history_clock`, `peek_undo_seq`).
- The op apply bodies live in `apply.rs`; tests in `tests.rs`.
*/

mod apply;
#[cfg(test)]
mod tests;

use std::path::Path;
use std::sync::Arc;

use ms_actions::{ActionHistory, ApplyDirection, RasterDiff, RasterDiffError, ReversibleAction};
use ms_memory::{MemoryBudget, MemoryProfile};

use super::layer_doc::{LayerDoc, LayerNode, NodeKind};
use super::manifest::{DeformRec, SurfaceBindingRec, TransformRec};
use super::persist::BandRef;
use super::surface::{BoundGeometry, SurfaceEditError, SurfaceParamsValue, SurfaceShape};
use ms_log::trace::cat;

/// Maximum number of retained undo steps of one chapter's layer history (both tabs together).
pub const LAYER_UNDO_LIMIT: usize = 128;

/// Builds the empty history a new `LayerDoc` starts with: [`LAYER_UNDO_LIMIT`] steps and the
/// default memory profile's undo byte budget (the budget the PS editor's per-page history used).
pub(super) fn new_layer_history() -> ActionHistory<HistoryEntry> {
    ActionHistory::with_weight_budget(
        LAYER_UNDO_LIMIT,
        MemoryBudget::for_profile(MemoryProfile::default()).ps_editor_undo_bytes_usize(),
    )
}

/// One entry of the doc history: a recorded op plus its sequence stamp, the history clock value
/// assigned when it was recorded ([`LayerDoc::history_clock`]). Read through
/// `ActionHistory::peek_undo` / `peek_redo`. An entry keeps its stamp across undo / redo (the engine
/// keeps the ORIGINAL on both stacks), so the stamp always means "when this edit was made".
#[derive(Debug, Clone)]
pub(in crate::layer_model) struct HistoryEntry {
    op: LayerEditOp,
    seq: u64,
}

impl HistoryEntry {
    /// The page the entry's op edits (the retain key of page pruning).
    pub(in crate::layer_model) fn page(&self) -> usize {
        self.op.page()
    }
}

impl ReversibleAction for HistoryEntry {
    type Ctx = LayerDoc;
    type Err = LayerEditError;

    fn apply(&mut self, doc: &mut LayerDoc) -> Result<(), LayerEditError> {
        self.op.apply(doc)
    }

    fn inverse(&self) -> Self {
        Self { op: self.op.inverse(), seq: self.seq }
    }

    fn label(&self) -> &str {
        self.op.label()
    }

    fn weight(&self) -> usize {
        self.op.weight()
    }
}

/// The placement of one layer node as ONE undoable value: its affine transform, optional deform
/// mesh and transformation-layer binding, always changed together by a single gesture. While the
/// binding is `Some`, `transform` / `deform` are its materialized result, so one value restores a
/// bind / unbind together with the geometry it produced.
///
/// `#[non_exhaustive]`: code outside this crate builds it only through [`NodeGeometry::new`] (+
/// [`NodeGeometry::with_surface_binding`]) or [`LayerDoc::node_geometry`], never with a struct
/// literal.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct NodeGeometry {
    pub transform: TransformRec,
    pub deform: Option<DeformRec>,
    /// The transformation layer the node is bound to (`None` = unbound).
    pub surface_binding: Option<SurfaceBindingRec>,
}

impl NodeGeometry {
    /// An UNBOUND placement from its parts. Written through `set_node_geometry`, it unbinds a bound
    /// node; place a layer that may be bound with `LayerDoc::set_layer_placement`.
    #[must_use]
    pub fn new(transform: TransformRec, deform: Option<DeformRec>) -> Self {
        Self { transform, deform, surface_binding: None }
    }

    /// This placement with `surface_binding` (its `transform` / `deform` must be that binding's
    /// materialized result).
    #[must_use]
    pub fn with_surface_binding(mut self, surface_binding: Option<SurfaceBindingRec>) -> Self {
        self.surface_binding = surface_binding;
        self
    }

    /// Approximate retained bytes (the deform mesh dominates; a transform is a few scalars).
    fn weight(&self) -> usize {
        self.deform
            .as_ref()
            .map_or(0, |mesh| mesh.points_px.len().saturating_mul(std::mem::size_of::<[f32; 2]>()))
    }
}

/// A PS unified group's composite meta (visible + opacity), the before/after value of
/// [`LayerEditOp::GroupMeta`]. The panel-only `collapsed` flag is view state, never an undo step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GroupMetaValue {
    pub visible: bool,
    pub opacity: f32,
}

/// One node's exact unified Z, an element of a [`LayerEditOp::ZOrder`] snapshot.
///
/// Exact values (not just an order) so that an undone reorder gives every node back the Z it had:
/// a later lifecycle re-add at its recorded Z then finds that slot free again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZSlot {
    pub uid: String,
    pub z: u32,
}

/// The direction a [`LayerEditOp::NodeLifecycle`] realizes. A recorded ADD carries `Added` (undo
/// removes the node, redo re-adds it); a recorded DELETE carries `Removed`. `inverse` flips it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleDir {
    Added,
    Removed,
}

impl LifecycleDir {
    /// The opposite direction.
    #[must_use]
    fn flipped(self) -> Self {
        match self {
            LifecycleDir::Added => LifecycleDir::Removed,
            LifecycleDir::Removed => LifecycleDir::Added,
        }
    }
}

/// One reversible layer-document edit on one page.
///
/// Direction convention (the `ms-actions` Koharu contract): `apply` always drives the doc to the
/// op's RECORDED end state (`after`, or the lifecycle's `dir`). A recorded op is the forward edit
/// that already happened live (`LayerDoc::record_edit`); undo applies `inverse()` (before/after
/// swapped, direction flipped), redo re-applies the original. Every apply bumps the page revision.
#[derive(Debug, Clone)]
pub enum LayerEditOp {
    /// One placement gesture (move, rotate, scale, deform, reset) of a raster or text node.
    Geometry { page: usize, uid: String, before: NodeGeometry, after: NodeGeometry },
    /// A node's eye.
    Visibility { page: usize, uid: String, before: bool, after: bool },
    /// One whole opacity drag of a node.
    Opacity { page: usize, uid: String, before: f32, after: f32 },
    /// A node's mask-clip flag (raster: `NodeBody::Raster::mask_clip`, text: `NodeBody::Text::mask_clip`).
    MaskClip { page: usize, uid: String, before: Option<bool>, after: Option<bool> },
    /// A PS unified group's eye or one whole opacity drag.
    GroupMeta { page: usize, group_uid: String, before: GroupMetaValue, after: GroupMetaValue },
    /// A unified Z reorder of the page: the exact Z of every node before and after.
    ZOrder { page: usize, before: Vec<ZSlot>, after: Vec<ZSlot> },
    /// A node (raster or text) added or deleted. `node` is the full node as it was when recorded
    /// (shared, so `inverse()` copies no pixels); `z` restores its exact stack position on re-add.
    NodeLifecycle { page: usize, node: Arc<LayerNode>, z: u32, dir: LifecycleDir },
    /// A pixel edit of a raster node's BASE image, as a reversible tiled delta over its premultiplied
    /// RGBA bytes (`ColorImage::as_raw`). `dir` is `Forward` for a recorded edit.
    RasterPixels { page: usize, uid: String, diff: Arc<RasterDiff>, dir: ApplyDirection },
    /// A transformation layer added or deleted (built by `LayerDoc::add_surface` /
    /// `remove_surface`). `bound` are the placements of the layers the surface had bound when it was
    /// removed (empty for an add): a re-add rebinds them exactly, a removal unbinds them again.
    SurfaceLifecycle { page: usize, node: Arc<LayerNode>, z: u32, bound: Arc<[BoundGeometry]>, dir: LifecycleDir },
    /// One edit of a transformation layer's grid (quad or mesh lattice, mode, lattice size, interior
    /// flag: the whole mapping but `uv_size`), source polygon or source display position (built by
    /// `LayerDoc::set_surface_grid` and its wrappers, `set_surface_source`,
    /// `set_surface_source_display`).
    /// `bound_before` / `bound_after` are the placements (binding + geometry) of the layers bound to
    /// the surface on each side (empty for a display move); applying a side restores the shape and
    /// those bindings, re-materialized for the layers' current size, in the same step.
    SurfaceGeometry {
        page: usize,
        uid: String,
        before: SurfaceShape,
        after: SurfaceShape,
        bound_before: Arc<[BoundGeometry]>,
        bound_after: Arc<[BoundGeometry]>,
    },
    /// A transformation layer's name / visibility / transform kind (built by
    /// `LayerDoc::set_surface_params`).
    SurfaceParams { page: usize, uid: String, before: SurfaceParamsValue, after: SurfaceParamsValue },
}

impl LayerEditOp {
    /// A lifecycle op for `node` on `page`, re-adding at the node's own current `z`. Record an ADD
    /// with a snapshot taken right after the node entered the doc ([`LayerDoc::node_snapshot`]), a
    /// DELETE with one taken right before it left.
    #[must_use]
    pub fn node_lifecycle(page: usize, node: LayerNode, dir: LifecycleDir) -> Self {
        let z = node.z;
        LayerEditOp::NodeLifecycle { page, node: Arc::new(node), z, dir }
    }

    /// The page this op edits.
    #[must_use]
    pub fn page(&self) -> usize {
        match self {
            LayerEditOp::Geometry { page, .. }
            | LayerEditOp::Visibility { page, .. }
            | LayerEditOp::Opacity { page, .. }
            | LayerEditOp::MaskClip { page, .. }
            | LayerEditOp::GroupMeta { page, .. }
            | LayerEditOp::ZOrder { page, .. }
            | LayerEditOp::NodeLifecycle { page, .. }
            | LayerEditOp::RasterPixels { page, .. }
            | LayerEditOp::SurfaceLifecycle { page, .. }
            | LayerEditOp::SurfaceGeometry { page, .. }
            | LayerEditOp::SurfaceParams { page, .. } => *page,
        }
    }

    /// What this op does, for UI text and outcome reporting.
    #[must_use]
    pub fn kind(&self) -> LayerEditKind {
        match self {
            LayerEditOp::Geometry { .. } => LayerEditKind::Geometry,
            LayerEditOp::Visibility { .. } => LayerEditKind::Visibility,
            LayerEditOp::Opacity { .. } => LayerEditKind::Opacity,
            LayerEditOp::MaskClip { .. } => LayerEditKind::MaskClip,
            // One record is either an eye toggle or one opacity drag (never both), so a visibility
            // difference names the eye.
            LayerEditOp::GroupMeta { before, after, .. } => {
                if before.visible == after.visible {
                    LayerEditKind::GroupOpacity
                } else {
                    LayerEditKind::GroupVisibility
                }
            }
            LayerEditOp::ZOrder { .. } => LayerEditKind::ZOrder,
            LayerEditOp::NodeLifecycle { dir: LifecycleDir::Added, .. } => LayerEditKind::AddLayer,
            LayerEditOp::NodeLifecycle { dir: LifecycleDir::Removed, .. } => LayerEditKind::DeleteLayer,
            LayerEditOp::RasterPixels { .. } => LayerEditKind::RasterPixels,
            // A transformation layer is a layer of the hierarchy: its add / delete / shape edit read
            // as the layer kinds; only its parameters have a kind of their own.
            LayerEditOp::SurfaceLifecycle { dir: LifecycleDir::Added, .. } => LayerEditKind::AddLayer,
            LayerEditOp::SurfaceLifecycle { dir: LifecycleDir::Removed, .. } => LayerEditKind::DeleteLayer,
            LayerEditOp::SurfaceGeometry { .. } => LayerEditKind::Geometry,
            LayerEditOp::SurfaceParams { before, after, .. } => {
                if before.visible == after.visible {
                    LayerEditKind::SurfaceParams
                } else {
                    LayerEditKind::Visibility
                }
            }
        }
    }
}

/// What an undo step does, as a stable id (`label_id`) the `ActionHistory` carries as the op label.
/// Tabs map it to their own localized text; it is never shown verbatim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerEditKind {
    Geometry,
    Visibility,
    Opacity,
    MaskClip,
    GroupVisibility,
    GroupOpacity,
    ZOrder,
    AddLayer,
    DeleteLayer,
    RasterPixels,
    /// A transformation layer's name or transform kind.
    SurfaceParams,
}

impl LayerEditKind {
    /// Every kind, for the id round-trip.
    const ALL: [LayerEditKind; 11] = [
        LayerEditKind::Geometry,
        LayerEditKind::Visibility,
        LayerEditKind::Opacity,
        LayerEditKind::MaskClip,
        LayerEditKind::GroupVisibility,
        LayerEditKind::GroupOpacity,
        LayerEditKind::ZOrder,
        LayerEditKind::AddLayer,
        LayerEditKind::DeleteLayer,
        LayerEditKind::RasterPixels,
        LayerEditKind::SurfaceParams,
    ];

    /// The stable machine id of this kind (the op's `ReversibleAction::label`).
    #[must_use]
    pub fn label_id(self) -> &'static str {
        match self {
            LayerEditKind::Geometry => "layer.geometry",
            LayerEditKind::Visibility => "layer.visibility",
            LayerEditKind::Opacity => "layer.opacity",
            LayerEditKind::MaskClip => "layer.mask_clip",
            LayerEditKind::GroupVisibility => "group.visibility",
            LayerEditKind::GroupOpacity => "group.opacity",
            LayerEditKind::ZOrder => "layer.z_order",
            LayerEditKind::AddLayer => "layer.add",
            LayerEditKind::DeleteLayer => "layer.delete",
            LayerEditKind::RasterPixels => "layer.pixels",
            LayerEditKind::SurfaceParams => "surface.params",
        }
    }

    /// The kind whose [`Self::label_id`] is `id`, or `None` for an unknown id.
    #[must_use]
    pub fn from_label_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.label_id() == id)
    }
}

/// Why an op could not be applied. On any of these the doc is unchanged, except
/// [`LayerEditError::Raster`] with a corrupt payload (see its doc).
#[derive(Debug, thiserror::Error)]
pub enum LayerEditError {
    /// The op's page is not resident in the doc.
    #[error("layer history: page {page} is not resident")]
    NotResident { page: usize },
    /// The page is resident but the op's node / group has left it since the op was recorded.
    /// Undo / redo step past such an entry.
    #[error("layer history: target {uid} on page {page} is gone")]
    TargetGone { page: usize, uid: String },
    /// The target exists but is of a kind the op cannot edit (a pixel delta on a text node).
    #[error("layer history: target {uid} on page {page} has the wrong kind")]
    KindMismatch { page: usize, uid: String },
    /// A re-add would collide with a node already on the page (same uid), or re-ranking the nodes
    /// above its recorded Z would overflow.
    #[error("layer history: re-adding {uid} on page {page} collides with an existing node")]
    Conflict { page: usize, uid: String },
    /// The pixel delta could not be applied. A size or length mismatch is detected before any byte
    /// changes; a corrupt payload (`Decode`, `TileOutOfBounds`, `DimensionOverflow`) may leave the
    /// tiles before it applied, so the node is then still marked dirty and its page revision bumped.
    #[error("layer history: pixel delta of {uid} on page {page} failed: {source}")]
    Raster {
        page: usize,
        uid: String,
        #[source]
        source: RasterDiffError,
    },
    /// A transformation-layer step was refused by the doc (an unusable shape, or a bound layer that
    /// would reach beyond the horizon). Nothing changed.
    #[error("layer history: transformation layer step on page {page} failed: {source}")]
    Surface {
        page: usize,
        #[source]
        source: SurfaceEditError,
    },
}

impl LayerEditError {
    /// The page the failed op targeted.
    #[must_use]
    pub fn page(&self) -> usize {
        match self {
            LayerEditError::NotResident { page }
            | LayerEditError::TargetGone { page, .. }
            | LayerEditError::KindMismatch { page, .. }
            | LayerEditError::Conflict { page, .. }
            | LayerEditError::Raster { page, .. }
            | LayerEditError::Surface { page, .. } => *page,
        }
    }
}

/// How the doc persisted the page after an undo / redo step (the same funnels the live edits use).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PagePersist {
    /// Text-only page save (`enqueue_page_text_save`): a text node's placement / eye / opacity /
    /// mask clip, or a text deletion (the text writer is authoritative over a resident page's texts).
    Text,
    /// Whole-page save (`enqueue_page_save`): raster fields, raster pixels, group meta.
    WholePage,
    /// Whole-page save dropping one raster from the manifest (`enqueue_page_save_dropping_raster`):
    /// a raster deletion, so its record and PNG do not resurrect.
    WholePageDroppingRaster(String),
    /// Whole-page save, then the page's unified band order from the doc (`enqueue_page_band_order`),
    /// with the doc's text pin flags mirrored: a Z reorder or a re-add. A page save alone keeps an
    /// existing raster's on-disk Z and puts a new raster on top.
    WholePageThenBandOrder,
}

/// What one successful `apply` did, left on the doc for the undo / redo driver (the history engine
/// exposes no peek of the op it just ran).
#[derive(Debug)]
pub(in crate::layer_model) struct AppliedStep {
    pub(in crate::layer_model) page: usize,
    pub(in crate::layer_model) kind: LayerEditKind,
    pub(in crate::layer_model) uids: Vec<String>,
    pub(in crate::layer_model) persist: PagePersist,
}

/// The result of a successful [`LayerDoc::undo`] / [`LayerDoc::redo`], for the caller's UI refresh.
/// The doc has already been changed and its page save enqueued; tabs re-project from the page
/// revision as for any doc edit.
#[derive(Debug)]
pub struct UndoOutcome {
    /// The page the step changed.
    pub page: usize,
    /// The kind of the op actually APPLIED: on undo the inverse of the recorded edit (undoing an
    /// `AddLayer` applies a `DeleteLayer`).
    pub applied: LayerEditKind,
    /// The node uids the step touched (empty for a group meta step).
    pub uids: Vec<String>,
    /// How the page was persisted.
    pub persist: PagePersist,
    /// The synchronous-fallback save error, if the doc has no background saver and the write
    /// failed (already logged). The doc change itself stands.
    pub persist_error: Option<String>,
    /// Entries skipped before this one because their target had left the page (each is gone).
    pub skipped: usize,
}

/// Which way the driver walks the history.
#[derive(Debug, Clone, Copy)]
enum StepDir {
    Undo,
    Redo,
}

impl StepDir {
    fn name(self) -> &'static str {
        match self {
            StepDir::Undo => "undo",
            StepDir::Redo => "redo",
        }
    }
}

impl LayerDoc {
    /// Records an edit that has ALREADY been applied to the doc (observer style: the tab mutated the
    /// doc live, then records the op with its populated `before` / `after`). Clears the redo branch
    /// and evicts the oldest entries over the count / byte budget. An op for a page that is not
    /// resident is dropped with a warning: eviction prunes a page's entries, so it must never hold
    /// one for a page the doc no longer has.
    pub fn record_edit(&mut self, op: LayerEditOp) {
        let page = op.page();
        if self.page(page).is_none() {
            ms_log::runtime_log::log_warn(format!(
                "[layer_model] record_edit: page {page} is not resident; {} not recorded",
                op.kind().label_id()
            ));
            return;
        }
        self.history_seq = self.history_seq.saturating_add(1);
        let seq = self.history_seq;
        ms_log::trace_log!(cat::LAYER_MODEL, "record_edit page={} kind={} seq={}", page, op.kind().label_id(), seq);
        self.history.record(HistoryEntry { op, seq });
    }

    /// The history clock: the stamp of the most recently recorded entry (0 before the first). It only
    /// increases, so a tab that keeps steps of its own outside this history (the PS editor's `Клин`
    /// strokes) orders them against this history by the clock value at the time it made them: an
    /// entry with a stamp ABOVE that value is newer, one at or below it is older.
    #[must_use]
    pub fn history_clock(&self) -> u64 {
        self.history_seq
    }

    /// The stamp of the entry [`Self::undo`] would reverse, if any.
    #[must_use]
    pub fn peek_undo_seq(&self) -> Option<u64> {
        self.history.peek_undo().map(|entry| entry.seq)
    }

    /// Drops the whole redo branch. For a tab whose new edit landed OUTSIDE this history (the PS
    /// editor's `Клин` stroke) but ends this history's redo future as well, as a recorded edit would.
    pub fn clear_redo(&mut self) {
        self.history.truncate_redo(0);
    }

    /// The stamp of the entry [`Self::redo`] would re-apply, if any.
    #[must_use]
    pub fn peek_redo_seq(&self) -> Option<u64> {
        self.history.peek_redo().map(|entry| entry.seq)
    }

    /// Undoes the most recent edit of any page and persists that page through the doc's saver
    /// (`layers_dir` / `fallback_dir`: the staging and committed layers directories every doc save
    /// takes). `Ok(None)`: nothing (applicable) to undo. Entries whose target left the page are
    /// skipped and counted in [`UndoOutcome::skipped`].
    ///
    /// The caller must not hold a runtime edit of the page in flight (an undo gate is the tab's).
    ///
    /// # Errors
    /// Any [`LayerEditError`] other than `TargetGone`. The failed entry is gone (the engine drops
    /// it) and every other entry of its page is pruned, since that page's stack no longer matches
    /// the doc.
    pub fn undo(&mut self, layers_dir: &Path, fallback_dir: Option<&Path>) -> Result<Option<UndoOutcome>, LayerEditError> {
        self.history_step_walk(StepDir::Undo, layers_dir, fallback_dir)
    }

    /// Redoes the most recently undone edit; the mirror of [`Self::undo`].
    ///
    /// # Errors
    /// As [`Self::undo`].
    pub fn redo(&mut self, layers_dir: &Path, fallback_dir: Option<&Path>) -> Result<Option<UndoOutcome>, LayerEditError> {
        self.history_step_walk(StepDir::Redo, layers_dir, fallback_dir)
    }

    /// Whether an undo step is available.
    #[must_use]
    pub fn can_undo(&self) -> bool {
        self.history.can_undo()
    }

    /// Whether a redo step is available.
    #[must_use]
    pub fn can_redo(&self) -> bool {
        self.history.can_redo()
    }

    /// The kind of the edit [`Self::undo`] would reverse, if any.
    #[must_use]
    pub fn peek_undo_kind(&self) -> Option<LayerEditKind> {
        self.history.peek_undo().map(|entry| entry.op.kind())
    }

    /// The kind of the edit [`Self::redo`] would re-apply, if any.
    #[must_use]
    pub fn peek_redo_kind(&self) -> Option<LayerEditKind> {
        self.history.peek_redo().map(|entry| entry.op.kind())
    }

    /// The shared undo / redo driver: one step (skipping orphaned entries), then the page save.
    fn history_step_walk(
        &mut self,
        dir: StepDir,
        layers_dir: &Path,
        fallback_dir: Option<&Path>,
    ) -> Result<Option<UndoOutcome>, LayerEditError> {
        let mut skipped = 0_usize;
        let step = loop {
            self.history_step = None;
            // Take-and-restore: the op `Ctx` is the doc itself and `history` is one of its fields. The
            // history is put back on EVERY path below before anything can return.
            let mut history = std::mem::replace(&mut self.history, ActionHistory::new(0));
            let result = match dir {
                StepDir::Undo => history.undo(self),
                StepDir::Redo => history.redo(self),
            };
            match result {
                Ok(true) => {
                    self.history = history;
                    match self.history_step.take() {
                        Some(step) => break step,
                        None => {
                            // Every successful `apply` leaves its step (apply.rs); reaching this is a
                            // bug in an apply body, and nothing can be persisted for an unknown page.
                            ms_log::runtime_log::log_error(format!(
                                "[layer_model] {}: an op applied without reporting its step; page not persisted",
                                dir.name()
                            ));
                            return Ok(None);
                        }
                    }
                }
                Ok(false) => {
                    self.history = history;
                    if skipped > 0 {
                        ms_log::runtime_log::log_warn(format!(
                            "[layer_model] {}: {skipped} entries skipped (targets gone), nothing left to apply",
                            dir.name()
                        ));
                    }
                    return Ok(None);
                }
                Err(LayerEditError::TargetGone { page, uid }) => {
                    self.history = history;
                    skipped += 1;
                    ms_log::trace_log!(cat::LAYER_MODEL, "{}: skipped an entry whose target {} left page {}", dir.name(), uid, page);
                }
                // A transformation-layer step refused because of the CURRENT state of other nodes
                // (a bound layer grew, unrecorded, past the horizon of the shape being restored): the
                // doc is unchanged and the rest of the page's history still matches it, so only this
                // entry is dropped (like a gone target), never the page's stack.
                Err(LayerEditError::Surface { page, source }) => {
                    self.history = history;
                    skipped += 1;
                    ms_log::runtime_log::log_warn(format!(
                        "[layer_model] {}: a transformation-layer step on page {page} was refused ({source}); entry skipped, the rest of the history kept",
                        dir.name()
                    ));
                }
                Err(err) => {
                    let page = err.page();
                    history.retain(|op| op.page() != page);
                    self.history = history;
                    ms_log::runtime_log::log_error(format!(
                        "[layer_model] {}: {err}; the history of page {page} was dropped",
                        dir.name()
                    ));
                    return Err(err);
                }
            }
        };
        ms_log::trace_log!(
            cat::LAYER_MODEL,
            "{} applied page={} kind={} persist={:?}",
            dir.name(),
            step.page,
            step.kind.label_id(),
            step.persist
        );
        let persist_error = self.persist_history_step(step.page, &step.persist, layers_dir, fallback_dir).err();
        if let Some(err) = &persist_error {
            ms_log::runtime_log::log_error(format!(
                "[layer_model] {}: saving page {} failed: {err} (layers_dir={})",
                dir.name(),
                step.page,
                layers_dir.display()
            ));
        }
        Ok(Some(UndoOutcome {
            page: step.page,
            applied: step.kind,
            uids: step.uids,
            persist: step.persist,
            persist_error,
            skipped,
        }))
    }

    /// Persists `page` after an undo step through the same funnels the live edits use (see
    /// [`PagePersist`]). Only the synchronous fallback (no background saver) can fail.
    fn persist_history_step(
        &mut self,
        page: usize,
        persist: &PagePersist,
        layers_dir: &Path,
        fallback_dir: Option<&Path>,
    ) -> Result<(), String> {
        match persist {
            PagePersist::Text => self.enqueue_page_text_save(page, layers_dir, fallback_dir),
            PagePersist::WholePage => self.enqueue_page_save(page, layers_dir, fallback_dir),
            PagePersist::WholePageDroppingRaster(uid) => {
                self.enqueue_page_save_dropping_raster(page, layers_dir, fallback_dir, uid)
            }
            PagePersist::WholePageThenBandOrder => {
                // The page save first: the band order skips a node the manifest has no record of yet,
                // and the saver applies the structural edit after the page's content parts.
                self.enqueue_page_save(page, layers_dir, fallback_dir)?;
                let Some(DocBandOrder { order, unpinned_texts }) = self.page_band_order_from_doc(page) else {
                    return Ok(());
                };
                self.enqueue_page_band_order(page, layers_dir, fallback_dir, order)?;
                // `apply_band_order` pins every listed text on disk; mirror that into the doc's PS pin
                // meta (the group-owned flag is untouched), as the live reorder paths do.
                for (uid, pinned_by_group) in unpinned_texts {
                    self.set_text_pin_meta(page, &uid, true, pinned_by_group);
                }
                Ok(())
            }
        }
    }

    /// The page's unified band order as the doc holds it. `None` if the page is not resident.
    fn page_band_order_from_doc(&self, page: usize) -> Option<DocBandOrder> {
        let doc_page = self.page(page)?;
        let mut nodes: Vec<&LayerNode> = doc_page.nodes.iter().collect();
        nodes.sort_by_key(|node| node.z);
        let mut unpinned = Vec::new();
        let order = nodes
            .into_iter()
            .map(|node| match node.kind {
                NodeKind::Raster => BandRef::Raster(node.uid.clone()),
                NodeKind::Text => {
                    if !node.text_pinned {
                        unpinned.push((node.uid.clone(), node.text_pinned_by_group));
                    }
                    BandRef::PinnedText(node.uid.clone())
                }
                NodeKind::Surface => BandRef::Surface(node.uid.clone()),
            })
            .collect();
        Some(DocBandOrder { order, unpinned_texts: unpinned })
    }
}

/// A resident page's band order built from its doc nodes, for the band-order save of a step.
struct DocBandOrder {
    /// One band per node, bottom-to-top by `z` (`Raster` / `PinnedText` / `Surface`).
    order: Vec<BandRef>,
    /// Text nodes whose doc pin flag is still unset: (uid, group-owned flag).
    unpinned_texts: Vec<(String, bool)>,
}
