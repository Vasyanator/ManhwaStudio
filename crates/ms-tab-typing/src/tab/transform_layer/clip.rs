/*
File: tab/transform_layer/clip.rs

Purpose:
The outline clip of layers bound to a transformation layer: a bound, warp-enabled layer shows (and
exports) only the part of it inside its transformation layer's outline. The coverage of an outline
comes from `ms_models::layer_model::surface::clip::outline_coverage` (anti-aliased, page px); this
file samples it through the layer's page mesh and multiplies the layer's alpha by it — the same seam
as the page-mask clip, and composed with it.

Main items:
- `CoverageCache`: the canvas coverage per (page, transformation layer), recomputed only when the
  outline or the page size changed (never per frame);
- `ExportSurfaceClip`: one outline per transformation layer of an export job, its coverage computed
  once, lazily, on the export worker;
- `apply_coverage_to_rgba` (straight RGBA: overlay textures, export) and
  `apply_coverage_to_color_image` (premultiplied `ColorImage`: raster textures);
- `TypingTextOverlayLayer::{surface_coverage_for, export_surface_clip_for}`.

Notes:
A layer with no pixel left inside the outline is drawn and exported EMPTY (never unclipped).
*/

use super::*;
use ms_models::layer_model::geometry::MeshGrid;
use ms_models::layer_model::surface::clip::{OutlineCoverage, outline_coverage};
use std::sync::{Arc, OnceLock};

/// Supersampling of the canvas coverage (2×2 samples per page pixel: smooth enough on screen, cheap
/// enough to recompute on the GUI thread when an outline changes).
const CANVAS_SUPERSAMPLE: u8 = 2;
/// Supersampling of the export coverage (4×4: the exported edge is final output).
const EXPORT_SUPERSAMPLE: u8 = 4;

/// One cached canvas coverage: the outline and page size it was computed for, and the result.
#[derive(Debug)]
struct CachedCoverage {
    outline: Vec<[f32; 2]>,
    page_size: [usize; 2],
    coverage: Arc<OutlineCoverage>,
}

/// Canvas outline coverage per `(page, transformation-layer uid)`.
#[derive(Debug, Default)]
pub(in crate::tab) struct CoverageCache {
    entries: HashMap<(usize, String), CachedCoverage>,
}

impl CoverageCache {
    /// Forgets every coverage of `page_idx`.
    pub(super) fn forget_page(&mut self, page_idx: usize) {
        self.entries.retain(|(page, _), _| *page != page_idx);
    }

    /// The coverage of `outline` (transformation layer `uid` of `page_idx`), from the cache when the
    /// outline and page size are unchanged. `None` (logged) when it cannot be computed.
    fn get_or_compute(&mut self, page_idx: usize, uid: &str, outline: &[[f32; 2]], page_size: [usize; 2]) -> Option<Arc<OutlineCoverage>> {
        let key = (page_idx, uid.to_owned());
        if let Some(cached) = self.entries.get(&key)
            && cached.outline == outline
            && cached.page_size == page_size
        {
            return Some(Arc::clone(&cached.coverage));
        }
        match outline_coverage(outline, page_size, CANVAS_SUPERSAMPLE) {
            Ok(coverage) => {
                let coverage = Arc::new(coverage);
                self.entries.insert(key, CachedCoverage { outline: outline.to_vec(), page_size, coverage: Arc::clone(&coverage) });
                Some(coverage)
            }
            Err(err) => {
                ms_log::runtime_log::log_warn(format!("[typing] transformation layer {uid} on page {page_idx}: outline clip not computed: {err}"));
                None
            }
        }
    }
}

/// The outline of one transformation layer as an export job carries it; the coverage is computed
/// once, on first use, on the export worker and shared by every layer bound to it.
#[derive(Debug)]
pub(crate) struct ExportSurfaceClip {
    outline: Vec<[f32; 2]>,
    coverage: OnceLock<Option<OutlineCoverage>>,
}

impl ExportSurfaceClip {
    /// A clip by `outline` (page px).
    #[must_use]
    pub(crate) fn new(outline: Vec<[f32; 2]>) -> Self {
        Self { outline, coverage: OnceLock::new() }
    }

    /// The coverage of the outline on a page of `page_size` (computed on the first call; a page
    /// has one size, so later calls reuse it). `None` (logged) when it cannot be computed.
    #[must_use]
    pub(crate) fn coverage(&self, page_size: [usize; 2]) -> Option<&OutlineCoverage> {
        self.coverage
            .get_or_init(|| match outline_coverage(&self.outline, page_size, EXPORT_SUPERSAMPLE) {
                Ok(coverage) => Some(coverage),
                Err(err) => {
                    ms_log::runtime_log::log_warn(format!("[typing] export: transformation-layer outline clip not computed: {err}; the bound layers export unclipped"));
                    None
                }
            })
            .as_ref()
    }
}

/// The coverage (0..=255) at page point `point`; 0 outside the page and for a non-finite point.
fn coverage_at(coverage: &OutlineCoverage, point: [f32; 2]) -> u8 {
    let [x, y] = point;
    if !(x.is_finite() && y.is_finite() && x >= 0.0 && y >= 0.0) {
        return 0;
    }
    // Non-negative and finite: the saturating float -> int cast floors; a huge value saturates and
    // `OutlineCoverage::at` answers 0 outside its box.
    coverage.at(x.floor() as usize, y.floor() as usize)
}

/// `value * cover / 255`, rounded.
fn scale_by_coverage(value: u8, cover: u8) -> u8 {
    let scaled = (u16::from(value) * u16::from(cover) + 127) / 255;
    // At most 255 * 255 / 255 = 255: the conversion cannot fail.
    u8::try_from(scaled).unwrap_or(u8::MAX)
}

/// Multiplies the alpha of straight `rgba` (`size` = `[width, height]`) by the outline coverage at
/// each pixel's page point, sampled through the layer's page mesh (`cols × rows` points, page px).
/// Returns whether the shapes matched (false: nothing changed).
pub(crate) fn apply_coverage_to_rgba(rgba: &mut [u8], size: [usize; 2], cols: usize, rows: usize, points_px: &[[f32; 2]], coverage: &OutlineCoverage) -> bool {
    let [width, height] = size;
    let Some(len) = width.checked_mul(height).and_then(|n| n.checked_mul(4)) else {
        return false;
    };
    if width == 0 || height == 0 || rgba.len() != len {
        return false;
    }
    let Some(grid) = MeshGrid::new(cols, rows, points_px) else {
        return false;
    };
    for y in 0..height {
        // Image sides are far below 2^24: the conversions are exact.
        let tv = (y as f32 + 0.5) / height as f32;
        for x in 0..width {
            let alpha_idx = (y * width + x) * 4 + 3;
            if rgba[alpha_idx] == 0 {
                continue;
            }
            let tu = (x as f32 + 0.5) / width as f32;
            rgba[alpha_idx] = scale_by_coverage(rgba[alpha_idx], coverage_at(coverage, grid.sample(tu, tv)));
        }
    }
    true
}

/// [`apply_coverage_to_rgba`] for a PREMULTIPLIED `ColorImage`: every channel scales with the alpha.
pub(in crate::tab) fn apply_coverage_to_color_image(image: &mut ColorImage, cols: usize, rows: usize, points_px: &[[f32; 2]], coverage: &OutlineCoverage) -> bool {
    let [width, height] = image.size;
    if width == 0 || height == 0 || image.pixels.len() != width * height {
        return false;
    }
    let Some(grid) = MeshGrid::new(cols, rows, points_px) else {
        return false;
    };
    for y in 0..height {
        let tv = (y as f32 + 0.5) / height as f32;
        for x in 0..width {
            let idx = y * width + x;
            let pixel = image.pixels[idx];
            if pixel.a() == 0 {
                continue;
            }
            let tu = (x as f32 + 0.5) / width as f32;
            let cover = coverage_at(coverage, grid.sample(tu, tv));
            if cover == u8::MAX {
                continue;
            }
            let [r, g, b, a] = pixel.to_array();
            image.pixels[idx] = Color32::from_rgba_premultiplied(
                scale_by_coverage(r, cover),
                scale_by_coverage(g, cover),
                scale_by_coverage(b, cover),
                scale_by_coverage(a, cover),
            );
        }
    }
    true
}

impl TypingTextOverlayLayer {
    /// The canvas outline coverage that clips a layer of `page_idx` with `binding`: `Some` only for
    /// a warp-enabled binding to an ACTIVE transformation layer.
    pub(in crate::tab) fn surface_coverage_for(&mut self, page_idx: usize, binding: Option<&SurfaceBindingRec>) -> Option<Arc<OutlineCoverage>> {
        let binding = binding.filter(|binding| !binding.warp_disabled)?;
        let outline = self
            .transform_layers
            .surface(page_idx, &binding.surface_uid)
            .filter(|surface| surface.active_mapping.is_some())
            .map(|surface| surface.outline_px.clone())?;
        let page_size = self.page_size_px(page_idx);
        self.transform_layers.coverage.get_or_compute(page_idx, &binding.surface_uid, &outline, page_size)
    }

    /// The export clips of `page_idx`: one shared `ExportSurfaceClip` per ACTIVE transformation
    /// layer, keyed by uid.
    #[must_use]
    pub(in crate::tab) fn export_surface_clips(&self, page_idx: usize) -> HashMap<String, Arc<ExportSurfaceClip>> {
        self.transform_layers
            .page_surfaces(page_idx)
            .iter()
            .filter(|surface| surface.active_mapping.is_some())
            .map(|surface| (surface.uid.clone(), Arc::new(ExportSurfaceClip::new(surface.outline_px.clone()))))
            .collect()
    }
}

/// The export clip of a layer with `binding` among a page's `clips`: `Some` for a warp-enabled
/// binding to an active transformation layer.
#[must_use]
pub(in crate::tab) fn export_surface_clip_for(binding: Option<&SurfaceBindingRec>, clips: &HashMap<String, Arc<ExportSurfaceClip>>) -> Option<Arc<ExportSurfaceClip>> {
    binding.filter(|binding| !binding.warp_disabled).and_then(|binding| clips.get(&binding.surface_uid)).map(Arc::clone)
}
