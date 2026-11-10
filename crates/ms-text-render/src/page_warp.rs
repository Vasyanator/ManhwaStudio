/*
File: crates/ms-text-render/src/page_warp.rs

Purpose:
Public contract of the PAGE render (`pipeline::render_text_to_page`): the outer
page-space warp a caller hands in as data, its validation error, and the typed
outcome (a page-px image with its page origin, or a refusal that tells the
caller to fall back to the plain raster render). Re-exported from `types`.

Key structures:
- PageWarp: validated `cols x rows` mesh of PAGE points over the plain render's
  image rectangle, the size of that rectangle, and the effect scale.
- PageWarpError: why a mesh was rejected at construction.
- PageRenderOutcome / PageRenderedText / PageRenderRefusal: the render's result.

Notes:
- The renderer never depends on the caller's geometry model (ms-models depends
  on this crate); the warp arrives as sampled points only.
- `PageWarp` equality and hashing are BITWISE over its floats, so it can be part
  of a cache key; two meshes that differ only by `-0.0` vs `0.0` are different.
*/

use crate::types::RenderedTextImage;
use std::fmt;
use std::hash::{Hash, Hasher};

/// Largest mesh side (nodes per axis) a [`PageWarp`] accepts; a denser sampling
/// buys nothing at page resolution and only costs memory.
pub const PAGE_WARP_MAX_NODES_PER_AXIS: usize = 1025;

/// Outer page-space warp of a page render (`pipeline::render_text_to_page`).
///
/// Node `(i, j)` (row-major, `points_page[i * cols + j]`) is the PAGE position, in
/// page px, of the plain render's image point
/// `(j / (cols - 1) * W, i / (rows - 1) * H)`, where `[W, H] = domain_size` is the
/// size of the image `render_text_to_image` returns for the same params (the image
/// the caller places on the page with its affine transform). Between nodes the
/// renderer interpolates bilinearly, so the caller samples densely enough for its
/// own accuracy (a cell's chord error is the caller's sampling error).
/// `effect_scale` is page px per text px of the layer's placement: effect widths,
/// offsets and radii authored in text px are multiplied by it, because effects are
/// drawn AFTER the warp, in page px.
#[derive(Debug, Clone)]
pub struct PageWarp {
    cols: usize,
    rows: usize,
    points_page: Vec<[f32; 2]>,
    domain_size: [u32; 2],
    effect_scale: f32,
}

impl PageWarp {
    /// Validate and build a page warp.
    ///
    /// # Errors
    /// [`PageWarpError::GridTooSmall`] / [`PageWarpError::GridTooLarge`] for a side
    /// outside `2..=PAGE_WARP_MAX_NODES_PER_AXIS`, [`PageWarpError::PointCount`] when
    /// `points_page.len() != cols * rows`, [`PageWarpError::NonFiniteNode`] for a
    /// NaN/infinite node, [`PageWarpError::EmptyDomain`] for a zero domain side and
    /// [`PageWarpError::InvalidEffectScale`] for a non-finite or non-positive scale.
    pub fn new(
        cols: usize,
        rows: usize,
        points_page: Vec<[f32; 2]>,
        domain_size: [u32; 2],
        effect_scale: f32,
    ) -> Result<Self, PageWarpError> {
        if cols < 2 || rows < 2 {
            return Err(PageWarpError::GridTooSmall { cols, rows });
        }
        if cols > PAGE_WARP_MAX_NODES_PER_AXIS || rows > PAGE_WARP_MAX_NODES_PER_AXIS {
            return Err(PageWarpError::GridTooLarge { cols, rows });
        }
        // Both sides are <= PAGE_WARP_MAX_NODES_PER_AXIS, so the product fits usize.
        let expected = cols * rows;
        if points_page.len() != expected {
            return Err(PageWarpError::PointCount { expected, actual: points_page.len() });
        }
        if let Some(index) = points_page
            .iter()
            .position(|p| !p[0].is_finite() || !p[1].is_finite())
        {
            return Err(PageWarpError::NonFiniteNode { index });
        }
        if domain_size[0] == 0 || domain_size[1] == 0 {
            return Err(PageWarpError::EmptyDomain { width: domain_size[0], height: domain_size[1] });
        }
        if !effect_scale.is_finite() || effect_scale <= 0.0 {
            return Err(PageWarpError::InvalidEffectScale { value: effect_scale });
        }
        Ok(Self { cols, rows, points_page, domain_size, effect_scale })
    }

    /// Nodes per row (`>= 2`).
    #[must_use]
    pub fn cols(&self) -> usize {
        self.cols
    }

    /// Nodes per column (`>= 2`).
    #[must_use]
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Row-major page positions of the nodes, `len == cols * rows`, all finite.
    #[must_use]
    pub fn points_page(&self) -> &[[f32; 2]] {
        &self.points_page
    }

    /// `[W, H]` of the plain render image the mesh was sampled over (both `>= 1`).
    #[must_use]
    pub fn domain_size(&self) -> [u32; 2] {
        self.domain_size
    }

    /// Page px per text px of effect geometry (finite, `> 0`).
    #[must_use]
    pub fn effect_scale(&self) -> f32 {
        self.effect_scale
    }
}

impl PartialEq for PageWarp {
    fn eq(&self, other: &Self) -> bool {
        self.cols == other.cols
            && self.rows == other.rows
            && self.domain_size == other.domain_size
            && self.effect_scale.to_bits() == other.effect_scale.to_bits()
            && self.points_page.len() == other.points_page.len()
            && self
                .points_page
                .iter()
                .zip(&other.points_page)
                .all(|(a, b)| a[0].to_bits() == b[0].to_bits() && a[1].to_bits() == b[1].to_bits())
    }
}

impl Eq for PageWarp {}

impl Hash for PageWarp {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.cols.hash(state);
        self.rows.hash(state);
        self.domain_size.hash(state);
        self.effect_scale.to_bits().hash(state);
        for p in &self.points_page {
            p[0].to_bits().hash(state);
            p[1].to_bits().hash(state);
        }
    }
}

/// Why [`PageWarp::new`] rejected a mesh.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PageWarpError {
    /// A side has fewer than two nodes.
    GridTooSmall { cols: usize, rows: usize },
    /// A side has more than [`PAGE_WARP_MAX_NODES_PER_AXIS`] nodes.
    GridTooLarge { cols: usize, rows: usize },
    /// `points_page.len()` is not `cols * rows`.
    PointCount { expected: usize, actual: usize },
    /// The node at this row-major index is NaN or infinite.
    NonFiniteNode { index: usize },
    /// A side of the plain image domain is zero.
    EmptyDomain { width: u32, height: u32 },
    /// The effect scale is non-finite or not positive.
    InvalidEffectScale { value: f32 },
}

impl fmt::Display for PageWarpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GridTooSmall { cols, rows } => {
                write!(f, "page warp grid {cols}x{rows} needs at least 2 nodes per side")
            }
            Self::GridTooLarge { cols, rows } => write!(
                f,
                "page warp grid {cols}x{rows} exceeds {PAGE_WARP_MAX_NODES_PER_AXIS} nodes per side"
            ),
            Self::PointCount { expected, actual } => {
                write!(f, "page warp has {actual} nodes, its grid needs {expected}")
            }
            Self::NonFiniteNode { index } => write!(f, "page warp node {index} is not finite"),
            Self::EmptyDomain { width, height } => {
                write!(f, "page warp domain {width}x{height} has an empty side")
            }
            Self::InvalidEffectScale { value } => {
                write!(f, "page warp effect scale {value} is not a finite positive number")
            }
        }
    }
}

impl std::error::Error for PageWarpError {}

/// Result of `pipeline::render_text_to_page`.
#[derive(Debug)]
pub enum PageRenderOutcome {
    /// The warped text, effects included, in page px.
    Rendered(PageRenderedText),
    /// The text cannot be rendered as page vectors; draw the plain render instead.
    Refused(PageRenderRefusal),
}

/// A page render: straight-alpha RGBA in PAGE px, placed with its top-left
/// pixel at `origin_page_px` (page pixel grid, no rotation, no scale). It is
/// trimmed to its ink (1 px kept). Text without ink yields a 1x1 transparent image.
#[derive(Debug)]
pub struct PageRenderedText {
    pub image: RenderedTextImage,
    pub origin_page_px: [i32; 2],
}

/// Why a page render was refused. Every variant means "use the raster path".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageRenderRefusal {
    /// A glyph has no outline and was drawn from its bitmap (colour / emoji /
    /// embedded-bitmap glyph): a bitmap cannot follow the warp.
    ColorGlyphs,
    /// The warp was sampled over a plain image of another size than the one these
    /// params render to (`expected` = this render's plain size, `actual` = the
    /// warp's `domain_size`): the caller's mesh is stale.
    DomainMismatch { expected: [u32; 2], actual: [u32; 2] },
    /// The warped output would exceed the page canvas budget (side or area).
    OutputTooLarge { width: u64, height: u64 },
    /// An effect that cannot be drawn after the warp (the mirror: it is not a
    /// placement-preserving image effect). `effect` is its JSON name.
    UnsupportedEffect { effect: &'static str },
    /// The layout->image map of this text is not a translation, so the mesh
    /// domain cannot be placed (defensive; not reached by the shipped paths).
    LayoutNotTrackable,
}
