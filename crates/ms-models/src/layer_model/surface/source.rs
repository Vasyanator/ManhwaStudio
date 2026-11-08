/*
File: crates/ms-models/src/layer_model/surface/source.rs

Purpose:
The SOURCE («исходник») of a transformation layer: a flat polygon in real units whose bounding box
maps onto the grid quad. This file owns the pure rules around it: normalization (bbox min at
`(0, 0)`), its size (which IS the mapping's `uv_size`), the presets (rectangle / triangle /
ellipse of a given flat size), the derived page outline (the page image of the polygon), the
relative re-placement of a binding when the source box changes size, and building a surface body
or a mapping from a grid + source.

Notes:
A homography maps straight segments onto straight segments, so the page outline is exactly the
forward image of the source's vertices (no sampling); a curved source (the ellipse preset) is a
polygon already. Pure: no I/O, no logging.
*/

use super::SurfaceBody;
use super::geometry::{OutlineError, polygon_bounds, validate_outline};
use super::mapping::{Homography, MappingError};
use crate::layer_model::manifest::{HomographyRec, SurfaceBindingRec, SurfaceMappingRec, SurfaceSourceRec, SurfaceTransformKind};

/// Vertex count of the ellipse preset (a multiple of 4, so the box touches the axes exactly).
pub const ELLIPSE_SEGMENTS: usize = 64;

/// Page-px gap between the grid's box and the default source display position.
const DEFAULT_DISPLAY_GAP_PX: f32 = 24.0;

/// Why a source or a grid + source cannot make a usable surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SourceError {
    /// The polygon is not a usable simple polygon.
    #[error("source polygon: {0}")]
    Outline(OutlineError),
    /// The grid quad (with the source's size as `uv_size`) is not a usable homography.
    #[error("grid: {0}")]
    Mapping(MappingError),
}

/// A normalized source: the points (box at `(0, 0)`), the box's former top-left and its size.
pub type Normalized = (Vec<[f32; 2]>, [f32; 2], [f32; 2]);

/// A source box size change `(old size, new size)`, flat units.
pub type BoxResize = ([f32; 2], [f32; 2]);

/// A source polygon with its bounding box moved to `(0, 0)`: returns the normalized points, the
/// box's former top-left (`min`, so a caller can keep the drawn polygon in place) and its size.
///
/// # Errors
/// [`SourceError::Outline`] when the polygon is not a valid simple polygon (fewer than three points,
/// non-finite, no area, self-intersecting).
pub fn normalize(points: &[[f32; 2]]) -> Result<Normalized, SourceError> {
    validate_outline(points).map_err(SourceError::Outline)?;
    let (min, max) = polygon_bounds(points).ok_or(SourceError::Outline(OutlineError::TooFewPoints))?;
    let normalized = points.iter().map(|p| [p[0] - min[0], p[1] - min[1]]).collect();
    Ok((normalized, min, [max[0] - min[0], max[1] - min[1]]))
}

/// The bounding-box size of a (normalized) source polygon: the mapping's `uv_size`. `[0, 0]` for an
/// empty polygon.
#[must_use]
pub fn source_size(points: &[[f32; 2]]) -> [f32; 2] {
    polygon_bounds(points).map_or([0.0, 0.0], |(min, max)| [max[0] - min[0], max[1] - min[1]])
}

/// The rectangle preset of flat size `width × height` (clockwise from the top-left).
#[must_use]
pub fn rectangle(width: f32, height: f32) -> Vec<[f32; 2]> {
    vec![[0.0, 0.0], [width, 0.0], [width, height], [0.0, height]]
}

/// The triangle preset of flat size `width × height`: apex at the top centre, base along the bottom.
#[must_use]
pub fn triangle(width: f32, height: f32) -> Vec<[f32; 2]> {
    vec![[width * 0.5, 0.0], [width, height], [0.0, height]]
}

/// The ellipse preset of flat size `width × height`: an inscribed polygon of [`ELLIPSE_SEGMENTS`]
/// vertices whose box is exactly `[0, width] × [0, height]`.
#[must_use]
pub fn ellipse(width: f32, height: f32) -> Vec<[f32; 2]> {
    let (rx, ry) = (width * 0.5, height * 0.5);
    let quarter = ELLIPSE_SEGMENTS / 4;
    (0..ELLIPSE_SEGMENTS)
        .map(|i| {
            // The four axis vertices are written exactly, so float rounding cannot shrink the box.
            match (i % quarter, i / quarter) {
                (0, 0) => [width, ry],
                (0, 1) => [rx, height],
                (0, 2) => [0.0, ry],
                (0, _) => [rx, 0.0],
                _ => {
                    // Segment counts are tiny; `usize as f32` is exact.
                    let angle = i as f32 / ELLIPSE_SEGMENTS as f32 * std::f32::consts::TAU;
                    [rx + rx * angle.cos(), ry + ry * angle.sin()]
                }
            }
        })
        .collect()
}

/// The page outline of a source on a grid: the forward image of each vertex (exact: a homography
/// keeps straight edges straight). `None` when a vertex has no image (cannot happen for a source
/// inside its own box on a convex grid, kept for safety).
#[must_use]
pub fn derived_outline(homography: &Homography, points: &[[f32; 2]]) -> Option<Vec<[f32; 2]>> {
    points.iter().map(|p| homography.forward(*p)).collect()
}

/// The mapping of a grid `quad_px` over a source of box size `source_size`.
#[must_use]
pub fn mapping_of(quad_px: [[f32; 2]; 4], source_size: [f32; 2]) -> SurfaceMappingRec {
    SurfaceMappingRec::Homography(HomographyRec { quad_px, uv_size: source_size })
}

/// A default display position for a source drawn next to grid `quad_px`: right of the grid's box,
/// level with its top.
#[must_use]
pub fn default_display_px(quad_px: &[[f32; 2]; 4]) -> [f32; 2] {
    polygon_bounds(quad_px).map_or([0.0, 0.0], |(min, max)| [max[0] + DEFAULT_DISPLAY_GAP_PX, min[1]])
}

/// A binding re-placed for a source box that changed from `old_size` to `new_size`: `(u, v)` keep
/// their RELATIVE position in the box (`u' = u / old_w * new_w`, same for `v`); rotation, scale and
/// `warp_disabled` are unchanged (so a bigger source shows the layer smaller). A zero old side keeps
/// that coordinate.
#[must_use]
pub fn rescale_binding(binding: &SurfaceBindingRec, old_size: [f32; 2], new_size: [f32; 2]) -> SurfaceBindingRec {
    let scale = |value: f32, old: f32, new: f32| if old > 0.0 { value / old * new } else { value };
    SurfaceBindingRec { u: scale(binding.u, old_size[0], new_size[0]), v: scale(binding.v, old_size[1], new_size[1]), ..binding.clone() }
}

/// An ACTIVE surface body from a grid and a NORMALIZED source: the mapping (`uv_size` = the source's
/// box size) and the derived outline, together with its homography.
///
/// # Errors
/// [`SourceError::Outline`] for an unusable source polygon or derived outline;
/// [`SourceError::Mapping`] for an unusable grid.
pub fn active_body(quad_px: [[f32; 2]; 4], source: SurfaceSourceRec, transform_kind: SurfaceTransformKind) -> Result<(SurfaceBody, Homography), SourceError> {
    validate_outline(&source.points).map_err(SourceError::Outline)?;
    let size = source_size(&source.points);
    let mapping = mapping_of(quad_px, size);
    let homography = Homography::from_rec(&mapping).map_err(SourceError::Mapping)?;
    let outline_px = derived_outline(&homography, &source.points).ok_or(SourceError::Mapping(MappingError::NotConvex))?;
    validate_outline(&outline_px).map_err(SourceError::Outline)?;
    Ok((SurfaceBody { outline_px, mapping, source: Some(source), transform_kind }, homography))
}

/// A surface body read from its on-disk parts, with what the reader must still do.
#[derive(Debug, Clone)]
pub struct ReadBody {
    pub body: SurfaceBody,
    /// `(stored uv_size, new uv_size)` when the record's `uv_size` was not its source's box size (a
    /// record without `source`, or an unnormalized one): the bindings to this surface must be
    /// re-placed with [`rescale_binding`] and re-materialized.
    pub uv_rescale: Option<BoxResize>,
    /// Why the surface is inert (kept verbatim), `None` for an active one.
    pub inert: Option<String>,
}

/// Builds the body of a stored surface record. An active record is normalized into the model's
/// invariants (normalized source, `uv_size` = its box size, outline derived). A record WITHOUT a
/// source gets one: a rectangle of `uv_size` when the stored outline is the grid quad, else the
/// inverse-mapped outline (normalized; a rectangle of `uv_size` when that fails), drawn at
/// [`default_display_px`]. An unusable record (unknown mapping kind, bad grid or polygon) is kept
/// verbatim and inert.
#[must_use]
pub fn body_from_record(outline_px: Vec<[f32; 2]>, mapping: SurfaceMappingRec, source: Option<SurfaceSourceRec>, transform_kind: SurfaceTransformKind) -> ReadBody {
    let inert = |outline_px, mapping, source, transform_kind, reason: String| ReadBody {
        body: SurfaceBody { outline_px, mapping, source, transform_kind },
        uv_rescale: None,
        inert: Some(reason),
    };
    let SurfaceMappingRec::Homography(rec) = &mapping else {
        return inert(outline_px, mapping, source, transform_kind, MappingError::UnknownKind.to_string());
    };
    let rec = *rec;
    let homography = match Homography::from_quad(rec.quad_px, rec.uv_size) {
        Ok(homography) => homography,
        Err(err) => return inert(outline_px, mapping, source, transform_kind, err.to_string()),
    };
    let normalized = match &source {
        Some(stored) => normalize(&stored.points).map(|(points, min, _)| SurfaceSourceRec {
            points,
            display_px: [stored.display_px[0] + min[0], stored.display_px[1] + min[1]],
        }),
        None => {
            let is_quad = outline_px.len() == 4 && outline_px.iter().zip(rec.quad_px.iter()).all(|(a, b)| (a[0] - b[0]).abs() <= 0.01 && (a[1] - b[1]).abs() <= 0.01);
            let points = if is_quad {
                rectangle(rec.uv_size[0], rec.uv_size[1])
            } else {
                outline_px
                    .iter()
                    .map(|p| homography.inverse(*p))
                    .collect::<Option<Vec<_>>>()
                    .and_then(|inverse| normalize(&inverse).ok().map(|(points, _, _)| points))
                    .unwrap_or_else(|| rectangle(rec.uv_size[0], rec.uv_size[1]))
            };
            Ok(SurfaceSourceRec { points, display_px: default_display_px(&rec.quad_px) })
        }
    };
    let normalized = match normalized {
        Ok(normalized) => normalized,
        Err(err) => return inert(outline_px, mapping, source, transform_kind, err.to_string()),
    };
    let new_size = source_size(&normalized.points);
    match active_body(rec.quad_px, normalized, transform_kind.clone()) {
        Ok((body, _)) => ReadBody { body, uv_rescale: (new_size != rec.uv_size).then_some((rec.uv_size, new_size)), inert: None },
        Err(err) => inert(outline_px, mapping, source, transform_kind, err.to_string()),
    }
}
