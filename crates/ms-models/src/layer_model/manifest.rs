/*
File: models/layer_model/manifest.rs

Purpose:
On-disk schema (serde) for the unified layer model shared by the PS editor and the typing tab. This
is the stable contract written to `{chapter}/layers/layers.json`: per-page trees of `LayerRec` nodes
ordered bottom-to-top by `z`, with `groups`, `deform`, `effects`, `payload_ref` into `text_images/`,
`group_uid` on raster and text nodes. Only this file decides the JSON shape.

Layout on disk:
    {chapter}/layers/
        layers.json                      // this manifest (all pages)
        ps_p{page:04}_{uid}.png          // per-layer base pixels (pre-effects)
        ps_p{page:04}_{uid}_fx.png       // post-effects render of an effected raster
        ps_p{page:04}_{uid}_text.png     // a TEXT node's rendered image

Versioning:
`schema_version` is explicit (unlike `text_info.json`, which infers format from field presence) so
groups / effects / typing-sync can evolve the shape with a real migration step. Schema v5 adds the
transformation-layer side table (`SurfaceRec`) and `LayerRec.surface_binding`; their tagged values
(`SurfaceMappingRec`: `homography` / `mesh` / `contour`, `SurfaceTransformKind`) keep an unknown kind verbatim
through a rewrite.
Field additions per version (all serde-default, so an older file reads cleanly; an older build
ignores newer fields and drops them on its next whole-file write):
- v2: `LayerRec.pinned_by_group`, `GroupRec.collapsed`.
- v3: the TEXT payload inline on a text `LayerRec` (`render_data`, the rendered PNG in
  `rendered_file`, `mask_clip`, `overlay_is_image`, the reused `transform` / `deform`), so the file
  is self-sufficient for text.
- v4: the typing tab's centering assist on a TEXT `LayerRec`: `text_centers` (`TextCentersRec
  { mean, median }`, renderer-measured centers in FINAL-IMAGE px of the node's `rendered_file`) and
  `centering_frame` (`CenteringFrameRec { cx, cy, half_w, half_h }`: center in PAGE px, half-extents
  in the frame's local rotated axes, no rotation stored — the frame's angle is always the overlay's
  total visual angle). An all-`None` measurement is normalized to an ABSENT `text_centers` at both
  the write and the read boundary ("measured nothing" == "never measured").
- v5: `surfaces` (`SurfaceRec`: uid, name, z, visible, outline, tagged mapping, transform kind) and
  `LayerRec.surface_binding` on a bound node, whose `transform` / `deform` hold the materialized warp.
Text geometry: a TEXT node reuses the canonical `transform` / `deform` (rotation in RADIANS, like a
raster), not the legacy degree encoding of `text_info.json`.
*/

use serde::{Deserialize, Serialize};

/// Current on-disk schema version for `layers.json`.
///
/// v2 adds `LayerRec.pinned_by_group` and `GroupRec.collapsed` — both additive with serde defaults,
/// so a v1 file still reads cleanly and a v2 file reads best-effort on an older binary.
///
/// v3 inlines the text payload onto a TEXT `LayerRec` (`render_data`, the rendered-PNG filename in
/// `rendered_file`, `mask_clip`, and the reused `transform`/`deform` geometry) so `layers.json`
/// becomes self-sufficient for text and `text_info.json` is read-only legacy. All v3 fields are
/// serde-default `Option`s, so a v2 file (text payload only in `text_info.json`) still reads cleanly
/// and the load layer folds the legacy payload on read (see `compat.rs` / `layer_doc::ensure_page_loaded`).
///
/// v4 persists the typing tab's centering-assist state on a TEXT `LayerRec`: `text_centers` (the
/// renderer-measured mean/median centers) and `centering_frame` (the guide rectangle). Both are
/// additive serde-default `Option`s, so a v3 file still reads cleanly (both default to `None`, which
/// is exactly the pre-v4 behaviour: no centers, no frame).
///
/// v5 adds transformation layers: a per-page side table `PageLayers.surfaces` (`SurfaceRec`, with its
/// flat `source` polygon) and
/// `LayerRec.surface_binding` (`SurfaceBindingRec`) on a bound raster / text node. Both are
/// serde-default, so a v4 file reads with no surfaces and no bindings; an older build ignores both
/// and drops them on its next whole-file write (the pre-existing property of every added field).
pub const LAYERS_SCHEMA_VERSION: u32 = 5;

/// Root of `layers.json`: every page's layer tree in one file (mirrors `text_info.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayersManifest {
    pub schema_version: u32,
    #[serde(default)]
    pub pages: Vec<PageLayers>,
}

impl LayersManifest {
    /// An empty manifest at the current schema version.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            schema_version: LAYERS_SCHEMA_VERSION,
            pages: Vec::new(),
        }
    }

    /// The page entry for `img_idx`, if present.
    #[must_use]
    pub fn page(&self, img_idx: usize) -> Option<&PageLayers> {
        self.pages.iter().find(|p| p.img_idx == img_idx)
    }

    /// Inserts or replaces the entry for `page.img_idx`, keeping `pages` ordered by index.
    pub fn upsert_page(&mut self, page: PageLayers) {
        match self.pages.iter().position(|p| p.img_idx == page.img_idx) {
            Some(i) => self.pages[i] = page,
            None => {
                self.pages.push(page);
                self.pages.sort_by_key(|p| p.img_idx);
            }
        }
    }

    /// Removes the entry for `img_idx`. Returns `true` if one existed.
    pub fn remove_page(&mut self, img_idx: usize) -> bool {
        let before = self.pages.len();
        self.pages.retain(|p| p.img_idx != img_idx);
        self.pages.len() != before
    }
}

/// All layers for a single page.
///
/// The unified bottom-to-top Z is over *bands*: each raster node (`LayerRec` with a `z`), each text
/// group (`TextGroupRec` with a `z`), and each pinned text node (`LayerRec` with `pinned = true` and
/// a `z`) is one band. An unpinned text node carries no band of its own — it belongs to the text
/// group named by its `layer_idx`, and within that group's band the texts auto-order by their page-Y
/// (resolved by the tab from `text_info.json`). See `ordering::page_bands`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageLayers {
    pub img_idx: usize,
    /// PS raster-layer groups (organizational; collapse/visibility). Distinct from text groups.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<GroupRec>,
    /// Text-group bands keyed by `layer_idx`, each with its band `z`. One entry per distinct
    /// `layer_idx` present among the page's unpinned text nodes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub text_groups: Vec<TextGroupRec>,
    #[serde(default)]
    pub tree: Vec<LayerRec>,
    /// Schema v5: the page's transformation layers (surfaces), a side table rather than a node kind
    /// so an older build keeps reading the page. Each carries its own unified `z`. Empty ⇒ the key
    /// is omitted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub surfaces: Vec<SurfaceRec>,
}

/// A text-group band: all unpinned text nodes sharing `layer_idx` render together at band `z`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TextGroupRec {
    pub layer_idx: u32,
    /// Band position on the unified Z axis (shared with raster nodes and pinned texts).
    pub z: u32,
    pub name: String,
}

/// Distinguishes the layer kinds and carries the agreed capability rules.
///
/// The rules encode the design: a normal raster layer accepts every pixel operation; a text layer
/// is re-renderable but must be rasterized before any operation a later text render would discard
/// (paint / cut / merge); a group is a container. Effects (the second render type) apply to any
/// non-group layer, so they are *not* gated by kind here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayerKindRec {
    Raster,
    Text,
    Group,
}

// The per-kind capability rules (can_paint / can_text_render / …) were design scaffolding never wired
// into production — the tabs gate operations inline by `LayerKind` — so they were removed in Phase D
// to keep `manifest.rs` free of dead code. Reintroduce them next to this enum if a future phase needs
// a shared capability table.

fn default_kind() -> LayerKindRec {
    LayerKindRec::Raster
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// One layer node in a page's tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayerRec {
    /// Stable identifier (UUID string) that survives sessions and enables cross-tab references.
    pub uid: String,
    pub name: String,
    #[serde(default = "default_kind")]
    pub kind: LayerKindRec,
    /// Band position on the unified Z axis. Meaningful for raster nodes and *pinned* text nodes;
    /// for an unpinned text node the effective Z comes from its text group instead.
    pub z: u32,
    /// Text node only: which text group (Группа текста N) it belongs to. `None` for rasters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer_idx: Option<u32>,
    /// Text node only: when true the text was given an explicit Z in the PS editor and no longer
    /// auto-orders by page-Y within a group — it is its own band at `z`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub pinned: bool,
    /// Text node only: the `pinned` flag was set *implicitly* because the text was put into a PS
    /// group (a grouped text must own its Z band to sit anywhere in the group's contiguous run).
    /// Distinguishes this from a user's explicit pin so ungrouping can restore page-Y auto-order
    /// without clobbering a real pin. See `tabs/ps_editor` unified layer tree.
    #[serde(default, skip_serializing_if = "is_false")]
    pub pinned_by_group: bool,
    /// Unified PS-tree group membership (the `group_uid` of the `GroupRec` this node belongs to).
    /// Set for both raster and text nodes — a PS group may mix the two. Orthogonal to a text node's
    /// `layer_idx` (which stays the typing tab's «Группа текста N» axis).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_uid: Option<String>,
    pub visible: bool,
    pub opacity: f32,
    /// Owned placement, for nodes that own their geometry (raster layers). Text nodes leave this
    /// `None`: their geometry lives in `text_info.json`, reached through `payload_ref`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transform: Option<TransformRec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deform: Option<DeformRec>,
    /// Pre-effects base pixels (relative filename in the layers dir). Absent for pure references.
    /// A TEXT node has no separate pre-effects base — its only image is the text render — so it
    /// leaves this `None` and stores the rendered PNG in `rendered_file` instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_file: Option<String>,
    /// For a RASTER node: the cached post-effects result, regenerable from `base_file` + `effects`.
    /// For a TEXT node (schema v3): the node's single rendered PNG — the text render that the tabs
    /// display. Reused (rather than a new `text_image_file`) because the two semantics never overlap:
    /// a text node has no raster effects chain and no `base_file`, so `rendered_file` unambiguously
    /// names "the layer's rendered image" for both kinds. The PNG lives in the same layers dir.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rendered_file: Option<String>,
    /// Intrinsic size of `base_file`, used to validate decoded pixels on load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_size: Option<[usize; 2]>,
    /// Post-effects chain (the second render type), opaque here. Future use.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<serde_json::Value>,
    /// Reference to a payload owned by another store (e.g. a text overlay in `text_images/`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_ref: Option<PayloadRef>,
    /// TEXT node only (schema v3): the opaque text render payload (font / glyph / styling params),
    /// formerly only in `text_info.json`'s `render_data`. `Some` marks a node as carrying its full
    /// inline payload — the load layer then builds the text node from `layers.json` alone and no longer
    /// needs `text_info.json` (a v2 node leaves this `None` and is folded from the legacy file on read).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render_data: Option<serde_json::Value>,
    /// TEXT node only: `Some(true)` marks an image overlay (a placed PNG with no re-renderable text
    /// params, so `render_data` is `None`). Absent for text and raster nodes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay_is_image: Option<bool>,
    /// TEXT and RASTER nodes (schema v3): persists the typing tab's mask-clip flag (whether the layer
    /// is clipped to the page mask). Previously in-memory only and lost across save/restart. `None` ⇒
    /// default (no clip; rasters default OFF, text defaults per the typing tab).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mask_clip: Option<bool>,
    /// TEXT node only (schema v4): the renderer-measured centering-assist centers of the pixels in
    /// `rendered_file` (the typing tab's «центр картинки без учёта пунктуации»). Coordinates are
    /// FINAL-IMAGE pixels of that PNG, so the record is only meaningful together with it. `None` ⇒
    /// never measured; a measurement that produced neither center is written as `None` too (the
    /// record is emitted only when at least one inner center is `Some`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_centers: Option<TextCentersRec>,
    /// TEXT node only (schema v4): the centering-assist guide rectangle the layer is bound to.
    /// `None` ⇒ no frame yet (the typing tab creates one lazily when the assist is enabled).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub centering_frame: Option<CenteringFrameRec>,
    /// RASTER and TEXT nodes (schema v5): the transformation layer this node is bound to and its
    /// placement on that surface. When present, `transform` / `deform` hold the MATERIALIZED result
    /// (the warped mesh), so a reader that knows nothing of surfaces still renders the node. A
    /// binding naming no usable surface of the page reads as unbound. `None` ⇒ not bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface_binding: Option<SurfaceBindingRec>,
}

/// Renderer-measured centering-assist centers of a TEXT node's rendered image (schema v4).
///
/// Both members are FINAL-IMAGE pixel coordinates inside the node's `rendered_file` PNG, i.e. they
/// describe THOSE pixels and become meaningless if the render changes without them. Each is
/// independently optional because the renderer computes them only on request. This mirrors
/// `ms_text_render::RenderedTextExtraInfo`, which deliberately carries no serde derives — the
/// conversion lives at the persist boundary in `layer_model`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TextCentersRec {
    /// Mean of the glyph coverage, in final-image px. `None` ⇒ not measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean: Option<[f32; 2]>,
    /// Per-line median of the glyph coverage, in final-image px. `None` ⇒ not measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub median: Option<[f32; 2]>,
}

impl TextCentersRec {
    /// True when neither center was measured — such a record must NOT be written (the field stays
    /// `None` so the JSON key is omitted, per the `skip_serializing_if` contract).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.mean.is_none() && self.median.is_none()
    }
}

/// The centering-assist guide rectangle of a TEXT node (schema v4).
///
/// `cx`/`cy` are PAGE pixels (center-anchored, same space as `TransformRec`). `half_w`/`half_h` are
/// half-extents along the frame's LOCAL (rotated) axes. NO rotation is stored: the frame's visual
/// angle is always the overlay's total angle (`transform.rotation` plus the typing tab's vector
/// `global_rotation_deg`), so duplicating it here could only ever go stale.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CenteringFrameRec {
    pub cx: f32,
    pub cy: f32,
    pub half_w: f32,
    pub half_h: f32,
}

/// Affine placement of a layer image in page-pixel space (center-anchored, matches the typing tab).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct TransformRec {
    pub cx: f32,
    pub cy: f32,
    pub rotation: f32,
    pub scale: f32,
}

/// Mesh deformation grid in page pixels (same shape the typing tab already stores).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeformRec {
    pub cols: usize,
    pub rows: usize,
    pub points_px: Vec<[f32; 2]>,
}

/// A layer group (folder) in the unified PS tree. May contain both raster and text nodes (members
/// carry this group's `uid` in their `group_uid`). `parent_uid` is reserved for future nesting.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupRec {
    pub uid: String,
    pub name: String,
    pub visible: bool,
    pub opacity: f32,
    /// Panel-only: the group is collapsed (children hidden in the PS layers panel). Does not affect
    /// compositing or the typing tab.
    #[serde(default, skip_serializing_if = "is_false")]
    pub collapsed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_uid: Option<String>,
}

/// Pointer from a layer node to a payload stored elsewhere (e.g. typing's `text_info.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PayloadRef {
    /// Logical store name, e.g. `"text_images"`.
    pub store: String,
    /// Stable id of the referenced item within that store.
    pub uid: String,
}

/// A layer's placement on a transformation layer (schema v5, `LayerRec.surface_binding`).
///
/// `(u, v)` is the CENTRE of the layer in the surface's flat coordinates (the range of the mapping's
/// `uv_size`); `rotation` (radians, y-down) and `scale` are applied in that flat space exactly as a
/// `TransformRec` applies them in page space. `warp_disabled` («Отключить искривление»): the layer
/// keeps the binding but ignores the surface entirely (no warp, no outline clip); it is then placed
/// flat at the surface point of `(u, v)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SurfaceBindingRec {
    pub surface_uid: String,
    pub u: f32,
    pub v: f32,
    pub rotation: f32,
    pub scale: f32,
    #[serde(default)]
    pub warp_disabled: bool,
}

/// One transformation layer of a page (schema v5, `PageLayers.surfaces`). Renders nothing itself.
///
/// The layer is defined by its grid (`mapping`: the perspective quad, the mesh lattice or the contour handles, page px) and its SOURCE (`source`, a flat
/// polygon or smooth closed curve whose bounding box maps onto the grid; `mapping.uv_size` is that
/// box's size).
/// `outline_px` is DERIVED and written for readers that know no source (page ops, older builds): the
/// page image of the source polygon, bounding where bound content shows. `transform_kind` says how
/// bound layers are warped (`raster` warps the finished layer image; `vector` is stored but inert in
/// phase 1). `z` is the node's position on the page's unified Z axis. A record without `source` (an
/// earlier writer) gets one derived on read (`layer_doc` decode).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SurfaceRec {
    pub uid: String,
    pub name: String,
    pub z: u32,
    pub visible: bool,
    pub outline_px: Vec<[f32; 2]>,
    pub mapping: SurfaceMappingRec,
    pub transform_kind: SurfaceTransformKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SurfaceSourceRec>,
}

/// The SOURCE («исходник») of a transformation layer: a flat shape in real (un-perspective) units,
/// normalized so the bounding box of its shape polygon starts at `(0, 0)` (at least three points),
/// and the page-px position where that box's top-left is drawn (`display_px`, cosmetic: it never
/// affects the warp). `smooth == false`: `points` ARE the polygon's vertices. `smooth == true`:
/// `points` are the CONTROL points of a closed smooth curve whose flattened polygon is the shape
/// (`surface::source::shape_polygon`, the one owner of that rule). `smooth` is omitted when false, so
/// a polygon source serializes as before (an older build reads a smooth source as its control
/// polygon).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SurfaceSourceRec {
    pub points: Vec<[f32; 2]>,
    pub display_px: [f32; 2],
    #[serde(default, skip_serializing_if = "is_false")]
    pub smooth: bool,
}

/// The exact 4-point homography of a transformation layer (`mapping.kind == "homography"`).
///
/// `quad_px` is the page-px image of the flat rectangle `[0, uv_size[0]] x [0, uv_size[1]]`, CLOCKWISE
/// TL, TR, BR, BL: `u` runs along TL -> TR, `v` along TL -> BL. With `uv_size` equal to the quad's own
/// pixel extent, a layer keeps its page-px size on an un-foreshortened surface.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HomographyRec {
    pub quad_px: [[f32; 2]; 4],
    pub uv_size: [f32; 2],
}

/// The grid (mesh) warp of a transformation layer (`mapping.kind == "mesh"`).
///
/// A lattice of `cols × rows` page-px handles (`points_px`, ROW-major: `points_px[row * cols + col]`;
/// `[0]` is the image of flat `(0, 0)`, `u` runs along a row, `v` down a column) through which the
/// flat rectangle `[0, uv_size[0]] x [0, uv_size[1]]` is interpolated smoothly
/// (`surface::mesh`, tensor-product Catmull-Rom). `cols` / `rows` are the handles per horizontal /
/// vertical side, each in `2..=surface::mesh::MESH_MAX_SIDE`. `interior == false`: the interior
/// handles are DERIVED from the boundary ones (discrete Coons patch, recomputed by the model on
/// every write), so the stored lattice is always complete and consistent; `true`: they are free.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeshRec {
    pub cols: usize,
    pub rows: usize,
    pub points_px: Vec<[f32; 2]>,
    pub uv_size: [f32; 2],
    #[serde(default)]
    pub interior: bool,
}

/// The contour-grid warp of a transformation layer (`mapping.kind == "contour"`, «Сетка по
/// контуру»): handles ON the source contour (and optionally on inner rings) through which the flat
/// plane is interpolated smoothly (`surface::contour`).
///
/// Self-contained (the mapping is built from this record alone): `flat_uv` are the BOUNDARY handles'
/// flat positions, normalized to the source box (`[0, 1]²`, `u / uv_size[0]`, `v / uv_size[1]`), in
/// contour order; `centre_uv` the normalized flat centre the inner rings shrink toward. Exactly one of
/// `per_side` (a polygon source: every `per_side + 1`-th boundary handle is a vertex that starts a
/// side, `0..=8` extra handles per side) and `count` (a smooth source: one closed periodic side of
/// `count` handles) is present. `rings` (`0..=3`) inner rings, ring `r` the boundary handles scaled
/// toward the centre by `1 - r / (rings + 1)`, plus one centre handle when `rings >= 1`.
/// `points_px` (page px) lists ring 0 (the boundary, `flat_uv.len()` handles), then each inner ring
/// in the same order, then the centre. The flat positions never change under page operations; only
/// `points_px` (and `uv_size` under a scaling placement) do.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContourRec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_side: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    pub rings: usize,
    pub flat_uv: Vec<[f32; 2]>,
    pub centre_uv: [f32; 2],
    pub points_px: Vec<[f32; 2]>,
    pub uv_size: [f32; 2],
}

/// The mapping of a transformation layer, tagged by `kind` on disk.
///
/// A kind this build does not know (a later phase's cylinder), or a known-kind record that does not
/// parse, is kept VERBATIM as `Unknown` and written back unchanged, so a newer build's data survives
/// an older build's rewrite. The surface is then inert: it binds nothing and every binding to it
/// reads as unbound.
#[derive(Debug, Clone, PartialEq)]
pub enum SurfaceMappingRec {
    Homography(HomographyRec),
    Mesh(MeshRec),
    Contour(ContourRec),
    Unknown(serde_json::Value),
}

/// Wire tags of the known mapping kinds (`mapping.kind`).
const MAPPING_KIND_HOMOGRAPHY: &str = "homography";
const MAPPING_KIND_MESH: &str = "mesh";
const MAPPING_KIND_CONTOUR: &str = "contour";

impl Serialize for SurfaceMappingRec {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        /// `{"kind": .., <record fields>}` — the frozen key order (`kind` first).
        #[derive(Serialize)]
        struct Tagged<'a, T: Serialize> {
            kind: &'static str,
            #[serde(flatten)]
            record: &'a T,
        }
        match self {
            SurfaceMappingRec::Homography(record) => Tagged { kind: MAPPING_KIND_HOMOGRAPHY, record }.serialize(serializer),
            SurfaceMappingRec::Mesh(record) => Tagged { kind: MAPPING_KIND_MESH, record }.serialize(serializer),
            SurfaceMappingRec::Contour(record) => Tagged { kind: MAPPING_KIND_CONTOUR, record }.serialize(serializer),
            SurfaceMappingRec::Unknown(value) => value.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for SurfaceMappingRec {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let known = match value.get("kind").and_then(serde_json::Value::as_str) {
            Some(MAPPING_KIND_HOMOGRAPHY) => HomographyRec::deserialize(&value).ok().map(SurfaceMappingRec::Homography),
            Some(MAPPING_KIND_MESH) => MeshRec::deserialize(&value).ok().map(SurfaceMappingRec::Mesh),
            Some(MAPPING_KIND_CONTOUR) => ContourRec::deserialize(&value).ok().map(SurfaceMappingRec::Contour),
            Some(_) | None => None,
        };
        Ok(known.unwrap_or(SurfaceMappingRec::Unknown(value)))
    }
}

/// How bound layers are warped by a transformation layer (`transform_kind` on disk).
///
/// `Raster` warps the finished layer image through the materialized mesh (phase 1). `Vector` is
/// stored but inert in phase 1 (bound layers are warped as raster). Any other value is kept verbatim
/// as `Unknown` (treated as `Raster` for warping) and written back unchanged.
#[derive(Debug, Clone, PartialEq)]
pub enum SurfaceTransformKind {
    Raster,
    Vector,
    Unknown(serde_json::Value),
}

/// Wire values of the known transform kinds.
const TRANSFORM_KIND_RASTER: &str = "raster";
const TRANSFORM_KIND_VECTOR: &str = "vector";

impl Serialize for SurfaceTransformKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            SurfaceTransformKind::Raster => serializer.serialize_str(TRANSFORM_KIND_RASTER),
            SurfaceTransformKind::Vector => serializer.serialize_str(TRANSFORM_KIND_VECTOR),
            SurfaceTransformKind::Unknown(value) => value.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for SurfaceTransformKind {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        Ok(match value.as_str() {
            Some(TRANSFORM_KIND_RASTER) => SurfaceTransformKind::Raster,
            Some(TRANSFORM_KIND_VECTOR) => SurfaceTransformKind::Vector,
            _ => SurfaceTransformKind::Unknown(value),
        })
    }
}
