/*
File: crates/ms-text-render/src/outline_warp.rs

Purpose:
The ONE owner of the vector outline warp of a render: what warps the glyph
outlines, in which frame, how the canvas grows for the warped ink and where the
warped image is anchored. Every warp-capable layout path (Normal
`pipeline/mod.rs`, rotated `pipeline/rotated.rs`, vertical `layout/vertical.rs`,
formula `formula/render/formula_layout.rs`, drawn / vector lines
`formula/render/drawn_lines_layout.rs`) builds one `OutlineWarp` per render and
hands it to the single rasterizer seam (`vector::rasterize_outline_into` through
`OutlinePaint::warp`).

Key structures:
- WarpFrame: the path-supplied normalization frame (pre-warp, pre-global-rotation
  layout box) plus the global rotation and its pivot that the placement pass has
  already baked into every glyph's world transform.
- OutlineWarp: the per-render warp chain the seam applies to every outline
  vertex: the text's own mesh (`raster_transform`), then, in a page pass, the
  outer page stage.
- MeshWarpContext (private): the own stage — peel the global rotation, bilinear
  mesh warp over the frame box, reapply the rotation.
- PageStage: the outer stage of a `pipeline::render_text_to_page` pass — layout
  point -> plain image px -> bilinear page mesh -> pseudo frame (page - shift);
  it also records a glyph drawn as an unwarped bitmap (refusal).

Key functions:
- OutlineWarp::is_requested: whether a path must capture its pre-rotation frame.
- OutlineWarp::for_params: build the chain, `None` = byte-identical fast path.
- OutlineWarp::warp_point / grow_bounds / anchor_in_canvas: the vertex warp, the
  canvas growth and the placement anchor every path uses.
- OutlineWarp::warp_polygon: the subdividing walk the rasterizer takes in a page
  pass; OutlineWarp::note_unwarped_bitmap: the bitmap-fallback report.
- draw_flatten_tolerance: the bezier flattening tolerance of the outlines a pass
  draws (default / the page stage's magnification), set on each path's
  `OutlineCache` and read by `glyph_blit::resolve_draw_outline_for_glyph`.

Notes:
- Paths keep their own frame capture (each path has its own glyph geometry and
  its own rotation pivot); only the construction, growth, warp and anchor live
  here, so a new stage is added in this file alone: a field of `OutlineWarp` built in
  `OutlineWarp::build` and composed in `warp_point` / `warp_polygon` / `grow_bounds` /
  `anchor_in_canvas`. The paths carry the pass's `page_stage` through `RunShaping`,
  `VerticalRasterRequest` and `FormulaRenderRequest`.
- Outlines reach the seam already flattened (`vector::DEFAULT_FLATTEN_TOLERANCE_PX`).
  Under the own stage only their vertices move (historical, bit-exact fixtures);
  under the page stage every edge is subdivided to <= 1 page px and <= half a
  mesh cell (`OutlineWarp::warp_polygon`). Subdividing under the own stage too
  would be a behaviour change of every own-warped text.

Own stage (`TextRenderParams.raster_transform`, MESH WARP contract in `MODULE_README.md`):
- Applied to glyph OUTLINES at the single rasterizer vertex seam, AFTER per-glyph
  placement (path / formula / cell + group / inline rotation, already baked into the
  `GlyphTransform`) but BEFORE global rotation and rasterization.
- Frame: the PRE-warp, PRE-global-rotation content AABB the path computes from its
  laid-out placements (the fixed canvas for custom vector lines without a global
  rotation). When the mesh carries stored source dims (`src_width_px`/`src_height_px`,
  the UN-WARPED output size the typing tab normalizes its handles over) the box takes
  that SIZE CENTRED on the content box, so it coincides with the un-warped image the user
  edits (centred on its effect-padded ink); only a one-sided effect (shadow) or the trim
  rounding leaves a residual offset.
- `VectorMeshWarp` is a `cols x rows` lattice; `points_norm[i*cols+j]` is the warped
  normalized position of the node whose identity position is `(j/(cols-1), i/(rows-1))`,
  bilinearly interpolated over the box (points outside `[0,1]` clamp to the edge cell).
  Order: peel the global rotation about centroid C, warp, reapply. Each path's frame
  centroid and angle are exactly the pivot and angle its own global-rotation pass uses
  (`apply_global_rotation` / `rotate_placements_about_centroid` / the vertical block
  rotation), so the peel/reapply is exact.
- `None`, an identity mesh, an invalid mesh or a degenerate box take the BYTE-IDENTICAL
  fast path: the pre-box capture is gated on `is_requested`, `for_params` returns `None`,
  no anchor means no padding.
- Canvas bounds grow to the warped+rotated lattice-node extent
  (`grow_bounds` -> `PixelBounds::include_point`), so a strong outward warp never clips;
  custom VECTOR lines drop their fixed output canvas under a non-identity warp (as under
  a global rotation).
- PLACEMENT: callers place a text image by its CENTRE, and the centre of an un-warped
  image is the warp-box centre. Each warp path stores the box centre in canvas px
  (`anchor_in_canvas` -> `RenderedTextImage::warp_anchor`, crate-private); trim and effects
  move it like the `extra` centres (the mirror effect mirrors it), and
  `render_text_to_image`'s single exit pads with transparent pixels so the anchor is the
  image centre within 0.25 px (`raster::center_on_warp_anchor`; never crops; refuses with
  a warning above 16384 px per side). A whole-mesh translation and asymmetric growth thus
  keep their place against the un-warped image.
- The color-glyph BITMAP fallback does not warp on any path; a bitmap-fallback draw site
  must call `note_unwarped_bitmap`, or a page render would silently draw that glyph
  unwarped. Production overlays reach this through the typing tab's on-canvas VECTOR
  transform mode (`crates/ms-tab-typing/src/tab/vector_transform.rs`).
*/

use crate::raster::PixelBounds;
use crate::types::{PageWarp, TextRenderParams, VectorMeshWarp};
use crate::vector::DEFAULT_FLATTEN_TOLERANCE_PX;
use std::sync::atomic::{AtomicBool, Ordering};

/// Normalization frame of a render's outline warp, supplied by its layout path.
///
/// `box_min` / `box_size` are the pre-warp, pre-global-rotation layout AABB in
/// layout px (the stage rejects a non-finite or non-positive box).
/// `global_rotation_rad` (positive = clockwise on the y-down canvas) and
/// `centroid` describe the global rotation `R` the path's placement pass has
/// already applied to each glyph's world transform; `0.0` means none.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WarpFrame {
    pub(crate) box_min: [f32; 2],
    pub(crate) box_size: [f32; 2],
    pub(crate) global_rotation_rad: f32,
    pub(crate) centroid: [f32; 2],
}

impl WarpFrame {
    /// Frame over an integer layout AABB; `None` when `bounds` holds no ink yet
    /// (an uninitialized box gives the warp nothing to normalize over).
    #[must_use]
    pub(crate) fn from_bounds(
        bounds: &PixelBounds,
        global_rotation_rad: f32,
        centroid: [f32; 2],
    ) -> Option<Self> {
        if !bounds.initialized {
            return None;
        }
        Some(Self {
            box_min: [bounds.min_x as f32, bounds.min_y as f32],
            box_size: [
                (bounds.max_x - bounds.min_x) as f32,
                (bounds.max_y - bounds.min_y) as f32,
            ],
            global_rotation_rad,
            centroid,
        })
    }
}

/// The per-render outline warp chain applied at the rasterizer vertex seam.
///
/// Built ONCE per render by [`OutlineWarp::for_params`]; `None` means no stage
/// is active and every consumer takes the byte-identical un-warped path. The
/// chain maps a placed world point (glyph placement AND global rotation already
/// applied) through the text's own mesh (`own`, layout px) and then, for a page
/// render, through the outer page stage (`page`, into the page render's pseudo
/// frame, see [`PageStage`]). [`OutlineWarp::grow_bounds`] grows a canvas to
/// contain the warped image of the whole frame, and
/// [`OutlineWarp::anchor_in_canvas`] is where the un-warped image's centre lands.
#[derive(Debug)]
pub(crate) struct OutlineWarp<'a> {
    /// The text's own mesh warp (`TextRenderParams::raster_transform`).
    own: Option<MeshWarpContext>,
    /// The outer page-space stage of a `render_text_to_page` pass.
    page: Option<&'a PageStage>,
}

impl<'a> OutlineWarp<'a> {
    /// Whether this pass asks for any outline warp, i.e. whether a path must
    /// capture its pre-global-rotation frame before rotating its placements.
    /// A `true` answer does not guarantee an active warp (an identity or invalid
    /// mesh still builds `None`); `false` guarantees there is none.
    #[must_use]
    pub(crate) fn is_requested(params: &TextRenderParams, page: Option<&PageStage>) -> bool {
        params.raster_transform.is_some() || page.is_some()
    }

    /// Build the warp chain of one render over the path's `frame`.
    ///
    /// `page` is the outer stage of a page pass (`None` for every ordinary
    /// render). Returns `None` (the byte-identical fast path) when no stage is
    /// active: no page stage and the own mesh is absent, `frame` is `None`, or the
    /// own mesh is a no-op (identity / invalid / non-finite mesh, degenerate box;
    /// see [`MeshWarpContext::new`]). The page stage needs no frame.
    #[must_use]
    pub(crate) fn for_params(
        params: &TextRenderParams,
        page: Option<&'a PageStage>,
        frame: Option<WarpFrame>,
    ) -> Option<Self> {
        Self::build(params.raster_transform.as_ref(), page, frame)
    }

    /// [`Self::for_params`] over the individual stage inputs (the unit tests'
    /// door).
    #[must_use]
    fn build(
        own: Option<&VectorMeshWarp>,
        page: Option<&'a PageStage>,
        frame: Option<WarpFrame>,
    ) -> Option<Self> {
        let own = own.zip(frame).and_then(|(own, frame)| {
            MeshWarpContext::new(
                own,
                frame.box_min,
                frame.box_size,
                frame.global_rotation_rad,
                frame.centroid,
            )
        });
        if own.is_none() && page.is_none() {
            return None;
        }
        Some(Self { own, page })
    }

    /// The own stage only (layout px): the point the outer stage starts from.
    #[must_use]
    fn inner_point(&self, world: [f32; 2]) -> [f32; 2] {
        match &self.own {
            Some(own) => own.warp_world(world),
            None => world,
        }
    }

    /// Warp one placed world point (layout px, global rotation applied) through
    /// the whole chain. Used for every outline vertex of an ordinary render and
    /// every extra-info sample, so reported centres stay on the warped ink.
    /// Never panics.
    #[must_use]
    pub(crate) fn warp_point(&self, world: [f32; 2]) -> [f32; 2] {
        let inner = self.inner_point(world);
        match self.page {
            Some(page) => page.map(inner),
            None => inner,
        }
    }

    /// Whether outline segments must be subdivided before the warp, i.e. whether
    /// the rasterizer must go through [`Self::warp_polygon`] instead of moving
    /// vertices with [`Self::warp_point`]. True exactly for a page pass; the own
    /// stage keeps its historical vertex-only warp (bit-identical fixtures).
    #[must_use]
    pub(crate) fn subdivides(&self) -> bool {
        self.page.is_some()
    }

    /// Warp one CLOSED polygon (placed world points, layout px) through the chain,
    /// subdividing every edge, the closing one included, so a long straight
    /// segment bends with the outer stage. Calls `emit` with each output point in
    /// order (the closing point is not repeated). `inner` is a reusable buffer.
    /// Without a page stage this is the vertex-only [`Self::warp_point`] walk.
    pub(crate) fn warp_polygon(
        &self,
        points: impl Iterator<Item = [f32; 2]>,
        inner: &mut Vec<[f32; 2]>,
        mut emit: impl FnMut([f32; 2]),
    ) {
        inner.clear();
        inner.extend(points.map(|p| self.inner_point(p)));
        let Some(page) = self.page else {
            inner.iter().for_each(|&p| emit(p));
            return;
        };
        let count = inner.len();
        for index in 0..count {
            let a = inner[index];
            let b = inner[(index + 1) % count];
            page.emit_segment(a, b, &mut emit);
        }
    }

    /// Grow `bounds` to contain the warped image of the whole frame (hence of all
    /// glyph ink inside it), so a strong outward warp never clips the canvas.
    /// A page stage adds its whole mesh hull (pseudo-frame px); the own stage's
    /// layout-frame growth stays as it was and only costs canvas area there.
    pub(crate) fn grow_bounds(&self, bounds: &mut PixelBounds) {
        if let Some(own) = &self.own {
            own.for_each_warped_bound_point(|x, y| bounds.include_point(x, y));
        }
        if let Some(page) = self.page {
            page.for_each_node(|x, y| bounds.include_point(x, y));
        }
    }

    /// Placement anchor of the warped render in canvas px: the frame-box centre
    /// (through the global rotation) shifted by the path's integer
    /// content->canvas `offset`. Stored in `RenderedTextImage::warp_anchor`.
    /// `None` for a page pass (its image is placed by its page origin, never
    /// centred) and for a chain without an own stage.
    #[must_use]
    pub(crate) fn anchor_in_canvas(&self, offset: [i32; 2]) -> Option<[f32; 2]> {
        if self.page.is_some() {
            return None;
        }
        self.own.as_ref().map(|own| own.anchor_in_canvas(offset))
    }

    /// Report a glyph about to be drawn as an UNWARPED bitmap (`bitmap`: its
    /// swash data or RGBA). In a page pass a bitmap with any non-zero byte (ink;
    /// an empty space bitmap does not count) makes the page render refuse; an
    /// ordinary render ignores it without scanning (its bitmap fallback is
    /// documented as unwarped).
    pub(crate) fn note_unwarped_bitmap(&self, bitmap: &[u8]) {
        if let Some(page) = self.page
            && bitmap.iter().any(|&byte| byte != 0)
        {
            page.unwarped_ink.store(true, Ordering::Relaxed);
        }
    }
}

/// Longest outer-stage output segment, page px, the subdivision allows: a chord
/// of at most this length deviates from the bilinear image of its input segment
/// by far less than a pixel.
const MAX_PAGE_SEGMENT_PX: f32 = 1.0;

/// Upper bound of pieces one outline segment is cut into under the page stage
/// (a guard against a degenerate, enormous mesh; 4096 1-px pieces is a side
/// longer than any accepted page canvas).
const MAX_PAGE_SEGMENT_PIECES: u32 = 4096;

/// The outer page-space stage of one `render_text_to_page` pass (resolved by
/// `pipeline::page_render` from a validated `PageWarp` and the plain pass).
///
/// Input: a layout-frame point `q` (after the own warp and the global rotation).
/// It is first mapped to the plain render's image px, `q + domain_origin`, then
/// normalized over `domain_size` and interpolated BILINEARLY in the `cols x rows`
/// mesh (points outside the domain clamp to the edge cell, as the own stage
/// does; ink never lies outside the plain image). Output: page px minus the
/// pass's integer `shift` (the pseudo frame), already folded into `points`.
#[derive(Debug)]
pub(crate) struct PageStage {
    cols: usize,
    rows: usize,
    /// Row-major node positions in pseudo-frame px (page px minus `shift`).
    points: Vec<[f32; 2]>,
    /// Layout->plain-image offset (the plain pass's `layout_origin`).
    domain_origin: [f32; 2],
    /// Plain image size `[W, H]`, both `> 0`.
    domain_size: [f32; 2],
    /// One mesh cell in input px, `[W / (cols - 1), H / (rows - 1)]`.
    cell_size: [f32; 2],
    /// Largest length ratio output/input over every cell edge and diagonal: how
    /// much the stage magnifies a curve's chord error (see
    /// [`draw_flatten_tolerance`]).
    magnification: f32,
    /// Set when a glyph was drawn as an unwarped bitmap (see
    /// [`OutlineWarp::note_unwarped_ink`]).
    unwarped_ink: AtomicBool,
}

impl PageStage {
    /// Resolve a validated page mesh (`cols, rows >= 2`, `points.len() ==
    /// cols * rows`, finite nodes; checked by `PageWarp::new`) for one pass.
    ///
    /// `domain_origin` is the plain render's `layout_origin`, `domain_size` its
    /// `[width, height]` (both `>= 1`), `shift` the integer pseudo-frame offset
    /// subtracted from every page point.
    #[must_use]
    pub(crate) fn new(
        warp: &PageWarp,
        domain_origin: [i32; 2],
        domain_size: [u32; 2],
        shift: [i32; 2],
    ) -> Self {
        let (cols, rows) = (warp.cols(), warp.rows());
        // Image sizes and shifts are pixel magnitudes far below f32's 2^24
        // integer-exact range, so these conversions are exact.
        let shift = [shift[0] as f32, shift[1] as f32];
        let points: Vec<[f32; 2]> = warp
            .points_page()
            .iter()
            .map(|p| [p[0] - shift[0], p[1] - shift[1]])
            .collect();
        let domain_size = [domain_size[0].max(1) as f32, domain_size[1].max(1) as f32];
        let cell_size = [domain_size[0] / (cols - 1) as f32, domain_size[1] / (rows - 1) as f32];
        let magnification = mesh_magnification(&points, cols, rows, cell_size);
        Self {
            cols,
            rows,
            points,
            domain_origin: [domain_origin[0] as f32, domain_origin[1] as f32],
            domain_size,
            cell_size,
            magnification,
            unwarped_ink: AtomicBool::new(false),
        }
    }

    /// Map one layout-frame point to the pseudo frame (bilinear, clamped).
    #[must_use]
    fn map(&self, q: [f32; 2]) -> [f32; 2] {
        let nx = (q[0] + self.domain_origin[0]) / self.domain_size[0];
        let ny = (q[1] + self.domain_origin[1]) / self.domain_size[1];
        bilinear_node_lerp(&self.points, self.cols, self.rows, nx, ny)
    }

    /// Emit the warped start point of segment `a -> b` and every interior
    /// subdivision point (not `b`). The piece count makes every output piece at
    /// most [`MAX_PAGE_SEGMENT_PX`] long AND every input piece at most half a
    /// mesh cell, so no piece skips a cell's bend; capped by
    /// [`MAX_PAGE_SEGMENT_PIECES`].
    fn emit_segment(&self, a: [f32; 2], b: [f32; 2], emit: &mut impl FnMut([f32; 2])) {
        let wa = self.map(a);
        emit(wa);
        let wb = self.map(b);
        let out_len = (wb[0] - wa[0]).hypot(wb[1] - wa[1]);
        let cells = ((b[0] - a[0]).abs() / (self.cell_size[0] * 0.5))
            .max((b[1] - a[1]).abs() / (self.cell_size[1] * 0.5));
        let pieces = (out_len / MAX_PAGE_SEGMENT_PX).max(cells).ceil();
        // Non-finite (a NaN vertex) or < 2 pieces: the segment needs no interior
        // point. Otherwise the clamp keeps the conversion in u32 range.
        if !pieces.is_finite() || pieces < 2.0 {
            return;
        }
        let pieces = pieces.min(MAX_PAGE_SEGMENT_PIECES as f32) as u32;
        let inv = 1.0 / pieces as f32;
        for k in 1..pieces {
            let t = k as f32 * inv;
            emit(self.map([a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]));
        }
    }

    /// Invoke `f(x, y)` for every mesh node (pseudo-frame px). A bilinear cell
    /// stays inside the AABB of its four nodes, so these bound the stage's output.
    fn for_each_node(&self, mut f: impl FnMut(f32, f32)) {
        for node in &self.points {
            f(node[0], node[1]);
        }
    }

    /// Whether any glyph of the pass was drawn as an unwarped bitmap with ink.
    #[must_use]
    pub(crate) fn unwarped_ink_seen(&self) -> bool {
        self.unwarped_ink.load(Ordering::Relaxed)
    }
}

/// Largest magnification a page stage applies anywhere: the maximum, over every
/// cell, of output length / input length of its two edges from the top-left
/// node and both diagonals (`cell_size` = one cell in input px). A bilinear
/// cell's Jacobian columns interpolate its opposite edges, so this bounds its
/// stretch up to the cell's own non-uniformity. `1.0` for a degenerate input.
#[must_use]
fn mesh_magnification(points: &[[f32; 2]], cols: usize, rows: usize, cell_size: [f32; 2]) -> f32 {
    let len = |a: [f32; 2], b: [f32; 2]| (b[0] - a[0]).hypot(b[1] - a[1]);
    let diagonal = cell_size[0].hypot(cell_size[1]);
    let mut worst = 1.0f32;
    for i in 0..rows - 1 {
        for j in 0..cols - 1 {
            let p00 = points[i * cols + j];
            let p10 = points[i * cols + j + 1];
            let p01 = points[(i + 1) * cols + j];
            let p11 = points[(i + 1) * cols + j + 1];
            for ratio in [
                len(p00, p10) / cell_size[0],
                len(p01, p11) / cell_size[0],
                len(p00, p01) / cell_size[1],
                len(p10, p11) / cell_size[1],
                len(p00, p11) / diagonal,
                len(p10, p01) / diagonal,
            ] {
                if ratio.is_finite() {
                    worst = worst.max(ratio);
                }
            }
        }
    }
    worst
}

/// Largest magnification [`draw_flatten_tolerance`] compensates; beyond it the
/// tolerance stays at `DEFAULT / MAX_FLATTEN_MAGNIFICATION` (0.003 glyph px), so a
/// pathological mesh cannot explode the flattened vertex count.
const MAX_FLATTEN_MAGNIFICATION: f32 = 64.0;

/// Flattening tolerance, glyph-local px, of the outlines a pass DRAWS: the
/// default (`vector::DEFAULT_FLATTEN_TOLERANCE_PX`, bit-identical ordinary
/// renders) without a page stage, otherwise the default divided by the stage's
/// magnification (clamped to `1..=MAX_FLATTEN_MAGNIFICATION`), so a curve's chord
/// error stays about the default in PAGE px. Glyph-scale and own-warp
/// magnification are not compensated (the plain render has them too).
#[must_use]
pub(crate) fn draw_flatten_tolerance(page: Option<&PageStage>) -> f32 {
    match page {
        Some(page) if page.magnification > 1.0 => {
            DEFAULT_FLATTEN_TOLERANCE_PX / page.magnification.min(MAX_FLATTEN_MAGNIFICATION)
        }
        Some(_) | None => DEFAULT_FLATTEN_TOLERANCE_PX,
    }
}

/// Bilinear interpolation of a row-major `cols x rows` node lattice at the
/// normalized position `(nx, ny)`; lattice coordinates clamp into the grid, so
/// points outside `[0, 1]` take the edge cell. Requires `cols, rows >= 2` and
/// `nodes.len() == cols * rows`. Shared by both stages so their cell math is one.
#[must_use]
fn bilinear_node_lerp(nodes: &[[f32; 2]], cols: usize, rows: usize, nx: f32, ny: f32) -> [f32; 2] {
    // Lattice coords, clamped so a point outside maps to the edge cell; the cell
    // base index is clamped to the last full cell so the +1 neighbour exists.
    let gx = (nx * (cols - 1) as f32).clamp(0.0, (cols - 1) as f32);
    let gy = (ny * (rows - 1) as f32).clamp(0.0, (rows - 1) as f32);
    let j0 = (gx.floor() as usize).min(cols - 2);
    let i0 = (gy.floor() as usize).min(rows - 2);
    let fx = (gx - j0 as f32).clamp(0.0, 1.0);
    let fy = (gy - i0 as f32).clamp(0.0, 1.0);
    let p00 = nodes[i0 * cols + j0];
    let p10 = nodes[i0 * cols + j0 + 1];
    let p01 = nodes[(i0 + 1) * cols + j0];
    let p11 = nodes[(i0 + 1) * cols + j0 + 1];
    [
        lerp(lerp(p00[0], p10[0], fx), lerp(p01[0], p11[0], fx), fy),
        lerp(lerp(p00[1], p10[1], fx), lerp(p01[1], p11[1], fx), fy),
    ]
}

/// Absolute epsilon under which a mesh node is considered coincident with its
/// identity position. A mesh whose every node is within this of identity is
/// treated as a no-op so it renders byte-identically to `None`.
const MESH_IDENTITY_EPS: f32 = 1e-6;

/// The own-mesh stage of [`OutlineWarp`]: a prepared per-render context for
/// applying a [`VectorMeshWarp`] at the rasterizer vertex seam.
///
/// Owns a copy of the mesh nodes plus the normalization box (pre-warp,
/// pre-global-rotation layout AABB) and the global rotation to peel/reapply.
/// Build it ONCE per render via [`MeshWarpContext::new`]; it is `None` (so the
/// caller uses the byte-identical fast path) for an invalid mesh, a degenerate
/// box, or an identity mesh.
///
/// Order at the seam: the incoming `world` point already carries per-glyph
/// placement AND the global rotation. `warp_world` PEELS the global rotation
/// (`R^-1` about the centroid) to reach pre-global-rotation layout space, warps
/// there over `box`, then RE-APPLIES the rotation (`R` about the centroid). When
/// there is no global rotation the peel/reapply are skipped entirely.
#[derive(Debug)]
struct MeshWarpContext {
    cols: usize,
    rows: usize,
    /// Warped normalized node positions, row-major, `len == cols * rows`.
    points_norm: Vec<[f32; 2]>,
    /// Minimum corner of the normalization box in layout space.
    box_min: [f32; 2],
    /// Size of the normalization box `[w, h]`; both strictly positive.
    box_size: [f32; 2],
    /// Global-rotation pivot (centroid) in layout space.
    centroid: [f32; 2],
    /// `cos`/`sin` of the POSITIVE global rotation angle (peel negates `sin`).
    cos: f32,
    sin: f32,
    /// Whether a non-zero global rotation must be peeled/reapplied.
    has_rotation: bool,
}

impl MeshWarpContext {
    /// Build a warp context, or `None` when the warp must be a no-op.
    ///
    /// `box_min`/`box_size` are the pre-warp, pre-global-rotation layout AABB
    /// (`box_size` components must be finite and `> 0`). When the mesh carries
    /// valid `src_width_px`/`src_height_px`, the normalization box takes that size
    /// and is CENTRED on the passed box (see the Design B comment in the body), so
    /// the passed box contributes only its centre. `global_rotation_rad`
    /// and `centroid` describe the global rotation `R` that the placement pass
    /// has already baked into each glyph's world transform, so the seam can peel
    /// it, warp in layout space, and reapply it. Returns `None` for an invalid
    /// mesh (`cols < 2`, `rows < 2`, or `points_norm.len() != cols*rows`), a
    /// degenerate/non-finite box, a mesh with any non-finite node, or a mesh that
    /// equals identity within [`MESH_IDENTITY_EPS`] (all render byte-identically
    /// to `None`).
    #[must_use]
    fn new(
        warp: &VectorMeshWarp,
        box_min: [f32; 2],
        box_size: [f32; 2],
        global_rotation_rad: f32,
        centroid: [f32; 2],
    ) -> Option<Self> {
        let (cols, rows) = (warp.cols, warp.rows);
        if cols < 2 || rows < 2 || warp.points_norm.len() != cols.checked_mul(rows)? {
            return None;
        }
        // Design B: honor stored source dims as the normalization-box SIZE when both are valid
        // (finite and > 0), CENTRED on the passed pre-warp content box. The authoring UI normalizes
        // handle positions over a footprint of the stored src dims centred on the overlay centre,
        // and the src dims are the UN-WARPED output image size: the content box grown by the effect
        // pads and the trim margin (or the vector-lines canvas grown by the effect pads), which the
        // un-warped image is centred on (within the trim rounding and the asymmetry of a one-sided
        // effect such as a shadow). Centring the src-dims box on the content-box centre therefore
        // makes the renderer's box coincide with the box the user edits; keeping the content-box
        // ORIGIN instead would shift it by the effect pad + trim margin. Absent/0 -> keep the live
        // pre-warp `box_min`/`box_size` unchanged.
        let (box_min, box_size) = if warp.src_width_px.is_finite()
            && warp.src_height_px.is_finite()
            && warp.src_width_px > 0.0
            && warp.src_height_px > 0.0
        {
            let center = [box_min[0] + box_size[0] * 0.5, box_min[1] + box_size[1] * 0.5];
            (
                [center[0] - warp.src_width_px * 0.5, center[1] - warp.src_height_px * 0.5],
                [warp.src_width_px, warp.src_height_px],
            )
        } else {
            (box_min, box_size)
        };
        if !box_size[0].is_finite()
            || !box_size[1].is_finite()
            || box_size[0] <= 0.0
            || box_size[1] <= 0.0
            || !box_min[0].is_finite()
            || !box_min[1].is_finite()
        {
            return None;
        }
        // A non-finite (NaN/inf) node would denormalize into a garbage coverage sample for its cell at
        // the rasterizer seam, so reject the whole warp and fall back to the byte-identical no-warp path.
        if warp
            .points_norm
            .iter()
            .any(|p| !p[0].is_finite() || !p[1].is_finite())
        {
            return None;
        }
        if mesh_is_identity(warp) {
            return None;
        }
        let (sin, cos) = global_rotation_rad.sin_cos();
        Some(Self {
            cols,
            rows,
            points_norm: warp.points_norm.clone(),
            box_min,
            box_size,
            centroid,
            cos,
            sin,
            has_rotation: global_rotation_rad != 0.0,
        })
    }

    /// Warp one layout-space `world` point: peel global rotation, warp over the
    /// box, reapply global rotation. Never panics (indices are clamped).
    #[must_use]
    fn warp_world(&self, world: [f32; 2]) -> [f32; 2] {
        // Peel R^-1 (rotate by -angle about the centroid) to pre-rotation space.
        let pre = if self.has_rotation {
            rotate_about(world, self.centroid, self.cos, -self.sin)
        } else {
            world
        };
        let warped = self.warp_in_box(pre);
        // Reapply R (rotate by +angle about the centroid).
        if self.has_rotation {
            rotate_about(warped, self.centroid, self.cos, self.sin)
        } else {
            warped
        }
    }

    /// Bilinearly warp a point already in pre-global-rotation layout space.
    ///
    /// Normalizes over the box, clamps lattice coordinates into the grid (points
    /// outside `[0, 1]` clamp to the edge cell), and denormalizes the
    /// interpolated normalized node value back to layout space.
    #[must_use]
    fn warp_in_box(&self, p: [f32; 2]) -> [f32; 2] {
        let nx = (p[0] - self.box_min[0]) / self.box_size[0];
        let ny = (p[1] - self.box_min[1]) / self.box_size[1];
        let [wu, wv] = bilinear_node_lerp(&self.points_norm, self.cols, self.rows, nx, ny);
        [
            self.box_min[0] + wu * self.box_size[0],
            self.box_min[1] + wv * self.box_size[1],
        ]
    }

    /// Placement anchor of the warped render: the CENTRE of the normalization box in
    /// world (layout) space, carried through the global rotation (rotated about the
    /// centroid like every other world point), so it is where the un-warped image's
    /// centre sits.
    ///
    /// [`Self::anchor_in_canvas`] adds the path's content->canvas offset; the result
    /// is stored in `RenderedTextImage::warp_anchor` and `render_text_to_image` then
    /// pads the finished image so this point is the image centre
    /// (`raster::center_on_warp_anchor`).
    #[must_use]
    fn anchor_world(&self) -> [f32; 2] {
        let center = [
            self.box_min[0] + self.box_size[0] * 0.5,
            self.box_min[1] + self.box_size[1] * 0.5,
        ];
        if self.has_rotation {
            rotate_about(center, self.centroid, self.cos, self.sin)
        } else {
            center
        }
    }

    /// [`Self::anchor_world`] mapped to canvas pixels by the path's integer
    /// content->canvas `offset` (the same `[x_offset, y_offset]` its draw pass and
    /// extra-info `finish` use).
    #[must_use]
    fn anchor_in_canvas(&self, offset: [i32; 2]) -> [f32; 2] {
        let anchor = self.anchor_world();
        // Canvas offsets are image-pixel magnitudes, far below f32's 2^24
        // integer-exact range, so the i32->f32 conversion is lossless.
        [anchor[0] + offset[0] as f32, anchor[1] + offset[1] as f32]
    }

    /// Invoke `f(x, y)` for the warped+rotated world position of every lattice
    /// node. Because bilinear interpolation of a cell stays within the AABB of
    /// its four warped node values (each output coordinate is a convex
    /// combination of the corner values), the AABB of all these points bounds
    /// the warped image of the whole box — hence of all glyph ink inside it. The
    /// caller unions them to grow the canvas so a strong outward warp never
    /// clips.
    fn for_each_warped_bound_point(&self, mut f: impl FnMut(f32, f32)) {
        for node in &self.points_norm {
            let pre = [
                self.box_min[0] + node[0] * self.box_size[0],
                self.box_min[1] + node[1] * self.box_size[1],
            ];
            let world = if self.has_rotation {
                rotate_about(pre, self.centroid, self.cos, self.sin)
            } else {
                pre
            };
            f(world[0], world[1]);
        }
    }
}

/// Linear interpolation `a + (b - a) * t`.
#[must_use]
fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Rotate `pt` about `center` by the angle whose cosine/sine are `cos`/`sin`.
///
/// Standard screen (y-down) matrix `[cos -sin; sin cos]`. Pass a negated `sin`
/// to rotate by the opposite angle (used to peel the global rotation).
#[must_use]
fn rotate_about(pt: [f32; 2], center: [f32; 2], cos: f32, sin: f32) -> [f32; 2] {
    let dx = pt[0] - center[0];
    let dy = pt[1] - center[1];
    [
        center[0] + dx * cos - dy * sin,
        center[1] + dx * sin + dy * cos,
    ]
}

/// Whether every mesh node coincides with its identity normalized position
/// within [`MESH_IDENTITY_EPS`], making the warp a no-op.
///
/// Node `(i, j)` has identity position `(j/(cols-1), i/(rows-1))`. Assumes
/// `cols >= 2`, `rows >= 2`, and `points_norm.len() == cols*rows` (checked by
/// [`MeshWarpContext::new`] before this is called).
#[must_use]
fn mesh_is_identity(warp: &VectorMeshWarp) -> bool {
    let inv_cols = 1.0 / (warp.cols - 1) as f32;
    let inv_rows = 1.0 / (warp.rows - 1) as f32;
    for i in 0..warp.rows {
        for j in 0..warp.cols {
            let node = warp.points_norm[i * warp.cols + j];
            let id_x = j as f32 * inv_cols;
            let id_y = i as f32 * inv_rows;
            if (node[0] - id_x).abs() > MESH_IDENTITY_EPS
                || (node[1] - id_y).abs() > MESH_IDENTITY_EPS
            {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a `cols x rows` identity mesh (every node at its identity position).
    ///
    /// `src_*` are left at `0.0` so these helpers exercise the LIVE pre-warp-bounds
    /// normalization path (the passed `box_size`); the explicit-src-dims Design B
    /// path is covered separately by `mesh_context_honors_explicit_src_dims`.
    fn identity_mesh(cols: usize, rows: usize) -> VectorMeshWarp {
        let mut points_norm = Vec::with_capacity(cols * rows);
        for i in 0..rows {
            for j in 0..cols {
                points_norm.push([j as f32 / (cols - 1) as f32, i as f32 / (rows - 1) as f32]);
            }
        }
        VectorMeshWarp {
            cols,
            rows,
            src_width_px: 0.0,
            src_height_px: 0.0,
            points_norm,
        }
    }

    /// Build a mesh whose every node is shifted from identity by a constant
    /// normalized offset `dn` (a pure translation-equivalent mesh).
    fn translation_mesh(cols: usize, rows: usize, dn: [f32; 2]) -> VectorMeshWarp {
        let mut warp = identity_mesh(cols, rows);
        for node in &mut warp.points_norm {
            node[0] += dn[0];
            node[1] += dn[1];
        }
        warp
    }

    #[test]
    fn mesh_context_is_none_for_identity_and_invalid() {
        // Identity mesh -> no-op (None) so it renders byte-identically to no warp.
        let identity = identity_mesh(13, 13);
        assert!(
            MeshWarpContext::new(&identity, [0.0, 0.0], [100.0, 80.0], 0.0, [0.0, 0.0]).is_none(),
            "identity mesh must produce a None (no-op) context"
        );
        // Degenerate box -> None.
        let shifted = translation_mesh(13, 13, [0.1, 0.0]);
        assert!(
            MeshWarpContext::new(&shifted, [0.0, 0.0], [0.0, 80.0], 0.0, [0.0, 0.0]).is_none(),
            "zero-width box must produce None"
        );
        // Wrong point count / too few columns -> None.
        let bad_len = VectorMeshWarp {
            cols: 3,
            rows: 3,
            src_width_px: 10.0,
            src_height_px: 10.0,
            points_norm: vec![[0.0, 0.0]; 8],
        };
        assert!(MeshWarpContext::new(&bad_len, [0.0, 0.0], [10.0, 10.0], 0.0, [0.0, 0.0]).is_none());
    }

    #[test]
    fn mesh_context_is_none_for_non_finite_node() {
        // A NaN node would inject garbage coverage into its cell -> reject the whole warp.
        let mut nan_node = translation_mesh(13, 13, [0.1, 0.0]);
        nan_node.points_norm[42][0] = f32::NAN;
        assert!(
            MeshWarpContext::new(&nan_node, [0.0, 0.0], [100.0, 80.0], 0.0, [0.0, 0.0]).is_none(),
            "a NaN node must produce a None (no-op) context"
        );
        // An infinite node in the other axis is rejected the same way.
        let mut inf_node = translation_mesh(13, 13, [0.0, 0.1]);
        inf_node.points_norm[7][1] = f32::INFINITY;
        assert!(
            MeshWarpContext::new(&inf_node, [0.0, 0.0], [100.0, 80.0], 0.0, [0.0, 0.0]).is_none(),
            "an infinite node must produce a None (no-op) context"
        );
    }

    #[test]
    fn warp_translation_mesh_shifts_points_uniformly() {
        // A pure translation mesh must map every interior point by a constant
        // world offset `dn * box_size` (bilinear reproduces the linear coordinate
        // plus the constant node offset), leaving relative geometry unchanged.
        let dn = [0.1, -0.2];
        let warp = translation_mesh(5, 5, dn);
        let box_min = [5.0, 7.0];
        let box_size = [40.0, 20.0];
        let ctx = MeshWarpContext::new(&warp, box_min, box_size, 0.0, [0.0, 0.0])
            .expect("translation mesh is active (non-identity)");
        let expected = [dn[0] * box_size[0], dn[1] * box_size[1]];
        for p in [[15.0, 12.0], [40.0, 20.0], [6.0, 26.0]] {
            let w = ctx.warp_world(p);
            assert!(
                (w[0] - (p[0] + expected[0])).abs() < 1e-3,
                "x shift mismatch at {p:?}: got {w:?}"
            );
            assert!(
                (w[1] - (p[1] + expected[1])).abs() < 1e-3,
                "y shift mismatch at {p:?}: got {w:?}"
            );
        }
    }

    #[test]
    fn warp_clamps_points_outside_the_box_to_the_edge() {
        // Points far outside the box clamp to the edge cell (no extrapolation), so
        // two different far-left points map to the same warped x.
        let warp = translation_mesh(4, 4, [0.15, 0.05]);
        let box_min = [0.0, 0.0];
        let box_size = [100.0, 100.0];
        let ctx = MeshWarpContext::new(&warp, box_min, box_size, 0.0, [0.0, 0.0]).expect("active");
        let a = ctx.warp_world([-500.0, 50.0]);
        let b = ctx.warp_world([-50.0, 50.0]);
        assert!(
            (a[0] - b[0]).abs() < 1e-3,
            "far-left points must clamp to the same edge x: {a:?} vs {b:?}"
        );
    }

    #[test]
    fn mesh_context_honors_explicit_src_dims() {
        // Design B: a mesh carrying valid src_width/height_px normalizes over THOSE dims (as the box
        // SIZE), centred on the passed content box — regardless of the live `box_size` passed by the
        // caller. A pure translation mesh then shifts every point by `dn * src_dims`.
        let dn = [0.1, -0.2];
        let mut warp = translation_mesh(5, 5, dn);
        warp.src_width_px = 100.0;
        warp.src_height_px = 80.0;
        let box_min = [5.0, 7.0];
        // Deliberately different from the src dims: the override must win.
        let live_box = [40.0, 20.0];
        let ctx = MeshWarpContext::new(&warp, box_min, live_box, 0.0, [0.0, 0.0])
            .expect("translation mesh is active (non-identity)");
        assert_eq!(
            ctx.box_size,
            [100.0, 80.0],
            "explicit src dims must override the live box size"
        );
        // Content box centre (25, 17) -> src-dims box min (25 - 50, 17 - 40).
        assert_eq!(
            ctx.box_min,
            [-25.0, -23.0],
            "the src-dims box must be centred on the passed content box"
        );
        assert_eq!(ctx.anchor_world(), [25.0, 17.0], "anchor is the content-box centre");
        assert_eq!(ctx.anchor_in_canvas([3, -2]), [28.0, 15.0], "canvas anchor adds the offset");
        let expected = [dn[0] * 100.0, dn[1] * 80.0];
        let p = [20.0, 15.0];
        let w = ctx.warp_world(p);
        assert!(
            (w[0] - (p[0] + expected[0])).abs() < 1e-3,
            "x shift must use src dims: got {w:?}"
        );
        assert!(
            (w[1] - (p[1] + expected[1])).abs() < 1e-3,
            "y shift must use src dims: got {w:?}"
        );
    }

    #[test]
    fn warp_bound_points_grow_with_outward_corner() {
        // Pushing the bottom-right node outward must move at least one warped
        // bound point beyond the box's far corner, so the canvas-growth pass sees
        // a larger extent than the identity box.
        let mut warp = identity_mesh(3, 3);
        let last = warp.points_norm.len() - 1;
        warp.points_norm[last] = [1.4, 1.4];
        let box_min = [0.0, 0.0];
        let box_size = [50.0, 50.0];
        let ctx = MeshWarpContext::new(&warp, box_min, box_size, 0.0, [0.0, 0.0]).expect("active");
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        ctx.for_each_warped_bound_point(|x, y| {
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        });
        assert!(max_x > 50.0, "warped extent must exceed the box width, got {max_x}");
        assert!(max_y > 50.0, "warped extent must exceed the box height, got {max_y}");
    }

    /// The 3x3 mesh of `warp_bound_points_grow_with_outward_corner`: identity
    /// except the bottom-right node, pushed out to `(1.4, 1.4)`.
    fn corner_pushed_mesh() -> VectorMeshWarp {
        let mut warp = identity_mesh(3, 3);
        let last = warp.points_norm.len() - 1;
        warp.points_norm[last] = [1.4, 1.4];
        warp
    }

    /// The `[0, 0, 50, 50]` content box both the frame and the canvas start from.
    fn box_50() -> PixelBounds {
        let mut bounds = PixelBounds::empty();
        bounds.include_rect(0, 0, 50, 50);
        bounds
    }

    #[test]
    fn identity_warp_builds_no_chain_and_leaves_bounds_alone() {
        // An identity mesh is the byte-identical fast path: no chain is built, so no
        // path can grow its canvas or move a vertex.
        let identity = identity_mesh(13, 13);
        let frame = WarpFrame::from_bounds(&box_50(), 0.0, [0.0, 0.0]);
        assert!(frame.is_some(), "an initialized box yields a frame");
        assert!(OutlineWarp::build(Some(&identity), None, frame).is_none());
        assert!(OutlineWarp::build(None, None, frame).is_none(), "no warp requested");
        let shifted = translation_mesh(13, 13, [0.1, 0.0]);
        assert!(
            OutlineWarp::build(Some(&shifted), None, None).is_none(),
            "no frame, no chain"
        );
    }

    #[test]
    fn frame_from_uninitialized_bounds_is_none() {
        assert!(WarpFrame::from_bounds(&PixelBounds::empty(), 0.0, [0.0, 0.0]).is_none());
    }

    #[test]
    fn frame_from_bounds_converts_the_integer_box() {
        let mut bounds = PixelBounds::empty();
        bounds.include_rect(-3, 4, 10, 6);
        let frame = WarpFrame::from_bounds(&bounds, 0.25, [1.0, 2.0]).expect("initialized");
        assert_eq!(frame.box_min, [-3.0, 4.0]);
        assert_eq!(frame.box_size, [10.0, 6.0]);
        assert_eq!(frame.global_rotation_rad, 0.25);
        assert_eq!(frame.centroid, [1.0, 2.0]);
    }

    #[test]
    fn known_mesh_grows_bounds_like_the_lattice_extent() {
        // The pushed node lands at (70, 70) in layout px; `include_point` encloses it
        // in its one-pixel cell, so the canvas grows from 50x50 to 71x71 exactly as
        // the per-path `for_each_warped_bound_point` + `include_point` loop did.
        let warp = corner_pushed_mesh();
        let frame = WarpFrame::from_bounds(&box_50(), 0.0, [0.0, 0.0]);
        let chain = OutlineWarp::build(Some(&warp), None, frame).expect("active");
        let mut bounds = box_50();
        chain.grow_bounds(&mut bounds);
        assert_eq!(
            (bounds.min_x, bounds.min_y, bounds.max_x, bounds.max_y),
            (0, 0, 71, 71)
        );
        // The chain's growth equals the stage's raw lattice growth.
        let mut by_stage = box_50();
        chain
            .own
            .as_ref()
            .expect("own stage active")
            .for_each_warped_bound_point(|x, y| by_stage.include_point(x, y));
        assert_eq!(
            (by_stage.min_x, by_stage.min_y, by_stage.max_x, by_stage.max_y),
            (bounds.min_x, bounds.min_y, bounds.max_x, bounds.max_y)
        );
        // The anchor is the frame-box centre shifted by the canvas offset.
        assert_eq!(chain.anchor_in_canvas([2, 3]), Some([27.0, 28.0]));
    }

    #[test]
    fn chain_point_warp_peels_and_reapplies_the_global_rotation() {
        // A translation mesh moves a pre-rotation point by `dn * box`; under a
        // global rotation the move must happen in the un-rotated frame, i.e. the
        // world displacement is that offset rotated by the same angle.
        let dn = [0.1, 0.0];
        let warp = translation_mesh(5, 5, dn);
        let angle = std::f32::consts::FRAC_PI_2;
        let centroid = [25.0, 25.0];
        let frame = WarpFrame::from_bounds(&box_50(), angle, centroid);
        let chain = OutlineWarp::build(Some(&warp), None, frame).expect("active");
        // World point = the pre-rotation point (20, 25) rotated +90 deg about the
        // centroid -> (25, 20).
        let world = [25.0, 20.0];
        let warped = chain.warp_point(world);
        // Pre-rotation shift (+5, 0) rotated +90 deg (y-down) is (0, +5).
        assert!((warped[0] - 25.0).abs() < 1e-3, "x: {warped:?}");
        assert!((warped[1] - 25.0).abs() < 1e-3, "y: {warped:?}");
    }

    /// A page stage over a `w x h` plain image (layout origin `[0, 0]`, no
    /// shift) whose node at image point `(x, y)` is `f(x, y)`.
    fn page_stage(cols: usize, rows: usize, w: u32, h: u32, f: impl Fn(f32, f32) -> [f32; 2]) -> PageStage {
        let mut points = Vec::with_capacity(cols * rows);
        for i in 0..rows {
            for j in 0..cols {
                points.push(f(j as f32 / (cols - 1) as f32 * w as f32, i as f32 / (rows - 1) as f32 * h as f32));
            }
        }
        let warp = PageWarp::new(cols, rows, points, [w, h], 1.0).expect("valid page warp");
        PageStage::new(&warp, [0, 0], [w, h], [0, 0])
    }

    #[test]
    fn page_polygon_edges_are_subdivided_to_one_page_px() {
        // A 2x stretch with a sine bend: a 40 px square's edges (closing one
        // included) come out as pieces of at most ~1 page px, and the output
        // follows the bend (it passes within a piece of the mapped edge midpoint).
        let stage = page_stage(9, 9, 100, 100, |x, y| [2.0 * x, y + 10.0 * (x / 100.0 * std::f32::consts::PI).sin()]);
        let chain = OutlineWarp::build(None, Some(&stage), None).expect("page stage active");
        assert!(chain.subdivides());
        let square = [[10.0, 10.0], [50.0, 10.0], [50.0, 50.0], [10.0, 50.0]];
        let mut inner = Vec::new();
        let mut out = Vec::new();
        chain.warp_polygon(square.into_iter(), &mut inner, |p| out.push(p));
        assert!(out.len() > 200, "edges must be subdivided, got {} points", out.len());
        for pair in out.windows(2).chain(std::iter::once([out[out.len() - 1], out[0]].as_slice())) {
            let len = (pair[1][0] - pair[0][0]).hypot(pair[1][1] - pair[0][1]);
            assert!(len <= 1.05, "piece of {len} px");
        }
        let mid = chain.warp_point([30.0, 10.0]);
        let nearest = out.iter().map(|p| (p[0] - mid[0]).hypot(p[1] - mid[1])).fold(f32::INFINITY, f32::min);
        assert!(nearest <= 1.0, "the bent edge passes {nearest} px from its mapped midpoint");
        assert_eq!(chain.anchor_in_canvas([0, 0]), None, "a page pass is never centred");
    }

    #[test]
    fn page_stage_maps_through_the_domain_origin_and_shift() {
        // Layout q lands at plain image q + origin; the node values are page px
        // minus the shift.
        let points = vec![[100.0, 200.0], [120.0, 200.0], [100.0, 210.0], [120.0, 210.0]];
        let warp = PageWarp::new(2, 2, points, [20, 10], 1.0).expect("valid page warp");
        let stage = PageStage::new(&warp, [5, 3], [20, 10], [90, 190]);
        // Layout (5, 2) -> image (10, 5) -> page (110, 205) -> pseudo (20, 15).
        let mapped = stage.map([5.0, 2.0]);
        assert!((mapped[0] - 20.0).abs() < 1e-4 && (mapped[1] - 15.0).abs() < 1e-4, "{mapped:?}");
    }

    #[test]
    fn unwarped_bitmaps_are_reported_only_in_a_page_pass_and_only_with_ink() {
        let stage = page_stage(2, 2, 10, 10, |x, y| [x, y]);
        let chain = OutlineWarp::build(None, Some(&stage), None).expect("page stage active");
        chain.note_unwarped_bitmap(&[0, 0, 0, 0]);
        assert!(!stage.unwarped_ink_seen(), "an empty (space) bitmap is not ink");
        chain.note_unwarped_bitmap(&[0, 0, 0, 7]);
        assert!(stage.unwarped_ink_seen());
        // An ordinary render's chain has no page stage: nothing to record.
        let warp = corner_pushed_mesh();
        let own_only = OutlineWarp::build(Some(&warp), None, WarpFrame::from_bounds(&box_50(), 0.0, [0.0, 0.0]))
            .expect("own stage active");
        assert!(!own_only.subdivides());
        own_only.note_unwarped_bitmap(&[255; 4]);
    }

    #[test]
    fn page_stage_magnification_sets_the_draw_flatten_tolerance() {
        // No page stage, or one that does not magnify: the default tolerance, bit
        // for bit (ordinary renders keep their cached outlines).
        assert_eq!(draw_flatten_tolerance(None).to_bits(), DEFAULT_FLATTEN_TOLERANCE_PX.to_bits());
        let shrink = page_stage(3, 3, 100, 100, |x, y| [0.5 * x, 0.5 * y]);
        assert_eq!(draw_flatten_tolerance(Some(&shrink)).to_bits(), DEFAULT_FLATTEN_TOLERANCE_PX.to_bits());
        // A 4x stretch along x only: magnification 4 -> default / 4.
        let stretch = page_stage(5, 3, 100, 50, |x, y| [4.0 * x, y]);
        assert!((stretch.magnification - 4.0).abs() < 1e-4, "{}", stretch.magnification);
        let tolerance = draw_flatten_tolerance(Some(&stretch));
        assert!((tolerance - DEFAULT_FLATTEN_TOLERANCE_PX / 4.0).abs() < 1e-6);
        // A pathological stretch is clamped.
        let extreme = page_stage(2, 2, 10, 10, |x, y| [1000.0 * x, y]);
        let floor = DEFAULT_FLATTEN_TOLERANCE_PX / MAX_FLATTEN_MAGNIFICATION;
        assert!((draw_flatten_tolerance(Some(&extreme)) - floor).abs() < 1e-7);
    }
}
