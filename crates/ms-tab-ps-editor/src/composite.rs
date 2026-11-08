/*
File: crates/ms-tab-ps-editor/src/composite.rs

Purpose:
Composite order and pixel compositing of the PS canvas: the draw plan above the base layers and the
page-rectangle composite used by selection copy and the patch tool.

Key functions:
- `composite_steps()`: thin adapter over `ordering::composite_plan` (tests:
  `composite_plan_tests.rs`).
- `stack_group_uids()`, `stack_group_folds()`: group fold source.
- `visible_layers_bottom_to_top()`, `composite_rect()`, `composite_to_page()`: the one
  page-rectangle composite.
- `WarpedLayer`, `PageSampler`: a layer as page pixels, through its deform mesh when it has one
  (the triangles `TiledTexture::draw_deform` draws, `layer_render::DeformPatch`), else through its
  affine transform (`sample_layer_world`). Used by `composite_to_page` (merge-down).
- `over()`, `scale_premultiplied()`: premultiplied blend helpers.

Notes:
`PsStep`, `PsRasterView`, `PsTextView`, `CompositeLayer`, `CompositeBound` are defined in `lib.rs`.
A child of the crate root (`lib.rs`); reaches the root's types, constants and imports through
`use super::*`.
*/

use super::*;

use crate::layer_render::DeformPatch;
use ms_models::layer_model::geometry::MeshGrid;

/// The stack's unified group uids as strings, in `stack.groups()` order. The stack keys groups by
/// `Uuid`; the composite owner matches `&str` uids, so callers stringify once and borrow the result
/// through [`stack_group_folds`].
pub(crate) fn stack_group_uids(stack: &LayerStack) -> Vec<String> {
    stack.groups().iter().map(|g| g.uid.to_string()).collect()
}

/// The stack's unified groups as owner fold views; `uids` must be [`stack_group_uids`] of the same
/// stack (zipped by position).
pub(crate) fn stack_group_folds<'a>(stack: &LayerStack, uids: &'a [String]) -> Vec<GroupFold<'a>> {
    stack
        .groups()
        .iter()
        .zip(uids)
        .map(|(g, uid)| GroupFold {
            uid,
            visible: g.visible,
            opacity: g.opacity,
        })
        .collect()
}

/// The PS canvas draw plan above the base layers: `(band_z, step)` bottom-to-top (draw in
/// returned order).
///
/// Pure adaptation onto the ONE owner `ordering::composite_plan` (visibility, group fold, band-Z
/// lookup, order): rasters enter in stack order, then texts in `text_layers` order (creation order,
/// newest last = on top), so equal-rank ties resolve by that input order and a raster sits below a
/// text at equal band Z. Items the owner omits (invisible, hidden group, opacity `<= 0` or NaN)
/// produce no step. Characterized by `composite_plan_tests`.
pub(crate) fn composite_steps(
    rasters: &[PsRasterView],
    texts: &[PsTextView<'_>],
    bands: &[Band],
    groups: &[GroupFold<'_>],
) -> Vec<(u32, PsStep)> {
    let raster_items = rasters.iter().map(|raster| CompositeItem {
        key: CompositeKey::Raster { uid: &raster.uid },
        group_uid: raster.group_uid.as_deref(),
        visible: raster.visible,
        opacity: raster.opacity,
    });
    let text_items = texts.iter().map(|text| CompositeItem {
        key: CompositeKey::Text {
            uid: text.uid,
            layer_idx: text.layer_idx,
        },
        group_uid: text.group_uid,
        visible: text.visible,
        opacity: 1.0,
    });
    let items: Vec<CompositeItem<'_>> = raster_items.chain(text_items).collect();

    // `step.item` indexes `items`: `[0, rasters.len())` are rasters, the rest are texts in order.
    ordering::composite_plan(bands, groups, &items)
        .into_iter()
        .filter_map(|step| {
            let ps_step = match rasters.get(step.item) {
                Some(raster) => PsStep::Raster {
                    id: raster.id,
                    opacity: step.opacity,
                },
                None => PsStep::Text {
                    index: texts.get(step.item.checked_sub(rasters.len())?)?.index,
                    opacity: step.opacity,
                },
            };
            Some((step.z, ps_step))
        })
        .collect()
}

/// Source-over composite of premultiplied-alpha colors (`src` painted over `dst`).
///
/// egui's `Color32` stores premultiplied sRGB, so straight additive over-compositing is correct:
/// `out = src + dst * (1 - src_a)`.
pub(crate) fn over(src: Color32, dst: Color32) -> Color32 {
    let sa = src.a() as u32;
    if sa == 255 {
        return src;
    }
    if sa == 0 {
        return dst;
    }
    let inv = 255 - sa;
    let blend = |s: u8, d: u8| -> u8 { (s as u32 + (d as u32 * inv) / 255).min(255) as u8 };
    Color32::from_rgba_premultiplied(
        blend(src.r(), dst.r()),
        blend(src.g(), dst.g()),
        blend(src.b(), dst.b()),
        blend(src.a(), dst.a()),
    )
}

/// Scales a premultiplied colour by a layer opacity in `0.0..=1.0`.
///
/// All four channels scale together, which is exactly what premultiplied alpha means and what
/// `TiledTexture::draw` does at composite time; doing it before [`over`] reproduces the visible
/// composite for the eyedropper.
pub(crate) fn scale_premultiplied(color: Color32, opacity: f32) -> Color32 {
    let k = opacity.clamp(0.0, 1.0);
    if k >= 1.0 {
        return color;
    }
    // `k` is clamped to `0.0..=1.0` and the product is clamped to `0.0..=255.0` before the
    // conversion, so neither cast can truncate or saturate (§17's proven-safe exception).
    let s = |c: u8| (f32::from(c) * k).round().clamp(0.0, 255.0) as u8;
    Color32::from_rgba_premultiplied(s(color.r()), s(color.g()), s(color.b()), s(color.a()))
}

/// The layers of `stack` in COMPOSITE order (bottom to top), with the opacity each contributes at.
///
/// `bound` selects the part of the stack the composite covers; see [`CompositeBound`] for why the
/// inclusive and the exclusive form are named types.
///
/// Hidden layers and layers at zero opacity are skipped, exactly as
/// [`PsEditorTabState::sample_visible_composite`] skips them. TEXT overlays are absent by
/// construction: they are not `LayerStack` layers at all.
///
/// **Why the plain stack order is the composite order.** `sample_visible_composite` sorts the user
/// rasters by their unified band Z because it holds the tab's `bands`. It does not have to: the tab
/// projects the shared `LayerDoc`'s node list — which the doc keeps sorted by `z` — onto the stack
/// through `LayerStack::reorder_rasters`, which preserves that order and keeps the two base layers
/// first. A bottom-to-top walk of `stack.layers()` therefore yields the same sequence the band-Z
/// sort produces, and it is available to code that holds only a `LayerStack` (a tool's
/// `PsToolContext`), where `bands` is not.
pub(crate) fn visible_layers_bottom_to_top(
    stack: &LayerStack,
    bound: CompositeBound,
) -> Vec<CompositeLayer<'_>> {
    stack
        .layers()
        .iter()
        .enumerate()
        .take_while(|(idx, _)| bound.includes(*idx))
        .filter(|(_, layer)| stack.layer_visible(layer))
        .map(|(_, layer)| (layer, stack.layer_opacity(layer)))
        .filter(|(_, opacity)| *opacity > 0.0)
        .collect()
}

/// Composites `layers` (bottom-to-top, src-over) over `rect` of the page into a `rect`-sized image.
///
/// The ROI counterpart of [`composite_to_page`], and the one place the project composites a page
/// RECTANGLE: a whole-page composite is unusable on a ribbon page (~800x19000 px), and sampling a
/// per-pixel helper instead re-resolves the layer order for every pixel. The order and the
/// opacities are resolved ONCE by the caller (`visible_layers_bottom_to_top`), so this function is
/// a pure buffer walk.
///
/// Each layer is sampled through its transform ([`sample_layer_world`]), so rotated, scaled and
/// "incomplete" layers contribute correctly, and its `opacity` is applied before the src-over —
/// which is what `TiledTexture::draw` does at composite time.
///
/// `mask` restricts the composite to the page pixels the selection contains; masked-out pixels stay
/// transparent. `None` composites the whole rectangle.
///
/// Pixels are PREMULTIPLIED, the `Layer::image` convention. A rectangle reaching past the page or
/// past a layer simply samples transparent there, so no clamping is performed or needed.
pub(crate) fn composite_rect(
    layers: &[CompositeLayer<'_>],
    rect: OverlayRectPx,
    mask: Option<&Selection>,
) -> ColorImage {
    let mut out = ColorImage::filled([rect.w, rect.h], Color32::TRANSPARENT);
    for row in 0..rect.h {
        let y = rect.y + row;
        for col in 0..rect.w {
            let x = rect.x + col;
            if mask.is_some_and(|mask| !mask.contains(x, y)) {
                continue;
            }
            let mut px = Color32::TRANSPARENT;
            for (layer, opacity) in layers {
                px = over(scale_premultiplied(sample_layer_world(layer, x, y), *opacity), px);
            }
            out.pixels[row * rect.w + col] = px;
        }
    }
    out
}

/// A deformed layer rasterized into page pixels, cropped to the page part of its mesh's bounds:
/// the CPU twin of `TiledTexture::draw_deform`. It fills the SAME triangles (`DeformPatch` over the
/// whole image, i.e. the single-tile subdivision) with the image UV interpolated linearly inside
/// each one — what the GPU does — and takes the nearest image pixel, the `sample_layer_world` rule.
/// A layer larger than one GPU tile is drawn per tile with a per-tile subdivision, so on a curved
/// mesh the two may differ by the sub-pixel chord between those triangulations.
pub(crate) struct WarpedLayer {
    /// Page pixel of `pixels[0]`.
    origin: [usize; 2],
    /// `[width, height]` of the cropped buffer.
    size: [usize; 2],
    /// Row-major, premultiplied; transparent where no triangle covers the pixel centre.
    pixels: Vec<Color32>,
}

impl WarpedLayer {
    /// Rasterizes `layer` through its deform mesh onto a `page_size` page. `None` when the layer has
    /// no mesh or an invalid one (it is then drawn — and sampled — affinely), when its image is
    /// empty, or when the mesh misses the page.
    pub(crate) fn of(layer: &Layer, page_size: [usize; 2]) -> Option<Self> {
        let deform = layer.deform.as_ref()?;
        let grid = MeshGrid::of(deform)?;
        let [iw, ih] = layer.image.size;
        if iw == 0 || ih == 0 {
            return None;
        }
        let patch = DeformPatch::new(&grid, [deform.cols, deform.rows], [0.0, 1.0], [0.0, 1.0]);
        let (min, max) = patch.vertices.iter().fold(
            ([f32::INFINITY; 2], [f32::NEG_INFINITY; 2]),
            |(min, max), (p, _)| ([min[0].min(p[0]), min[1].min(p[1])], [max[0].max(p[0]), max[1].max(p[1])]),
        );
        let x0 = page_pixel_floor(min[0], page_size[0])?;
        let y0 = page_pixel_floor(min[1], page_size[1])?;
        let x1 = page_pixel_ceil(max[0], page_size[0])?;
        let y1 = page_pixel_ceil(max[1], page_size[1])?;
        if x0 >= x1 || y0 >= y1 {
            return None;
        }
        let size = [x1 - x0, y1 - y0];
        let mut pixels = vec![Color32::TRANSPARENT; size[0] * size[1]];
        for [a, b, c] in patch.triangles() {
            let (Some(&(pa, ua)), Some(&(pb, ub)), Some(&(pc, uc))) = (patch.vertices.get(a), patch.vertices.get(b), patch.vertices.get(c)) else {
                continue;
            };
            let area = edge(pa, pb, pc);
            if !area.is_finite() || area.abs() <= f32::EPSILON {
                continue; // a degenerate triangle covers no pixel centre
            }
            let tx0 = page_pixel_floor(pa[0].min(pb[0]).min(pc[0]), page_size[0])?.max(x0);
            let ty0 = page_pixel_floor(pa[1].min(pb[1]).min(pc[1]), page_size[1])?.max(y0);
            let tx1 = page_pixel_ceil(pa[0].max(pb[0]).max(pc[0]), page_size[0])?.min(x1);
            let ty1 = page_pixel_ceil(pa[1].max(pb[1]).max(pc[1]), page_size[1])?.min(y1);
            for y in ty0..ty1 {
                for x in tx0..tx1 {
                    let p = [x as f32 + 0.5, y as f32 + 0.5];
                    // Barycentric weights, sign-normalized by the triangle's orientation.
                    let w0 = edge(pb, pc, p) / area;
                    let w1 = edge(pc, pa, p) / area;
                    let w2 = edge(pa, pb, p) / area;
                    const INSIDE: f32 = -1e-5;
                    if w0 < INSIDE || w1 < INSIDE || w2 < INSIDE {
                        continue;
                    }
                    let u = w0 * ua[0] + w1 * ub[0] + w2 * uc[0];
                    let v = w0 * ua[1] + w1 * ub[1] + w2 * uc[1];
                    let (Some(lx), Some(ly)) = (image_index(u, iw), image_index(v, ih)) else {
                        continue;
                    };
                    if let (Some(dst), Some(src)) = (pixels.get_mut((y - y0) * size[0] + (x - x0)), layer.image.pixels.get(ly * iw + lx)) {
                        *dst = *src;
                    }
                }
            }
        }
        Some(Self { origin: [x0, y0], size, pixels })
    }

    /// The pixel at page `(x, y)`; transparent outside the buffer.
    fn at(&self, x: usize, y: usize) -> Color32 {
        let (Some(lx), Some(ly)) = (x.checked_sub(self.origin[0]), y.checked_sub(self.origin[1])) else {
            return Color32::TRANSPARENT;
        };
        if lx >= self.size[0] || ly >= self.size[1] {
            return Color32::TRANSPARENT;
        }
        self.pixels.get(ly * self.size[0] + lx).copied().unwrap_or(Color32::TRANSPARENT)
    }
}

/// Twice the signed area of triangle `(a, b, p)` (the edge function of `a -> b` at `p`).
fn edge(a: [f32; 2], b: [f32; 2], p: [f32; 2]) -> f32 {
    (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0])
}

/// The page pixel index at or below `coord`, clamped into `0..=extent`; `None` when non-finite.
fn page_pixel_floor(coord: f32, extent: usize) -> Option<usize> {
    // Clamped into [0, extent] in float space first, so the cast cannot truncate or lose a sign.
    coord.is_finite().then(|| coord.floor().clamp(0.0, extent as f32) as usize)
}

/// The page pixel index at or above `coord`, clamped into `0..=extent`; `None` when non-finite.
fn page_pixel_ceil(coord: f32, extent: usize) -> Option<usize> {
    // Same bound as `page_pixel_floor`.
    coord.is_finite().then(|| coord.ceil().clamp(0.0, extent as f32) as usize)
}

/// The image pixel holding normalized coordinate `t` of an `extent`-pixel axis (nearest-pixel rule:
/// `floor(t * extent)`, the last pixel for `t == 1`); `None` outside `[0, 1]` or non-finite.
fn image_index(t: f32, extent: usize) -> Option<usize> {
    const EDGE_SLACK: f32 = 1e-4;
    if !t.is_finite() || !(-EDGE_SLACK..=1.0 + EDGE_SLACK).contains(&t) {
        return None;
    }
    // Clamped into [0, extent - 1] in float space, so the cast is exact.
    Some((t * extent as f32).floor().clamp(0.0, extent.saturating_sub(1) as f32) as usize)
}

/// One layer as page pixels: through its deform mesh when it has a valid one (as drawn), else
/// through its affine transform.
pub(crate) enum PageSampler<'a> {
    Affine(&'a Layer),
    Warped(WarpedLayer),
}

impl<'a> PageSampler<'a> {
    /// The sampler of `layer` on a `page_size` page. A mesh that misses the page samples nothing.
    pub(crate) fn of(layer: &'a Layer, page_size: [usize; 2]) -> Self {
        match WarpedLayer::of(layer, page_size) {
            Some(warped) => PageSampler::Warped(warped),
            None if layer.deform.as_ref().is_some_and(|d| MeshGrid::of(d).is_some()) => {
                // A valid mesh entirely off the page: nothing of it is visible.
                PageSampler::Warped(WarpedLayer { origin: [0, 0], size: [0, 0], pixels: Vec::new() })
            }
            None => PageSampler::Affine(layer),
        }
    }

    /// The layer's premultiplied pixel at page `(x, y)`.
    pub(crate) fn at(&self, x: usize, y: usize) -> Color32 {
        match self {
            PageSampler::Affine(layer) => sample_layer_world(layer, x, y),
            PageSampler::Warped(warped) => warped.at(x, y),
        }
    }
}

/// Composites `layers` (bottom-to-top, src-over) into a fresh page-sized image, each sampled as the
/// canvas draws it ([`PageSampler`]): through its deform mesh — its own, or the materialized warp of
/// a transformation layer — when it has one, else through its transform.
pub(crate) fn composite_to_page(layers: &[&Layer], size: [usize; 2]) -> ColorImage {
    let [w, h] = size;
    let samplers: Vec<PageSampler<'_>> = layers.iter().map(|layer| PageSampler::of(layer, size)).collect();
    let mut out = ColorImage::filled(size, Color32::TRANSPARENT);
    for y in 0..h {
        for x in 0..w {
            let mut px = Color32::TRANSPARENT;
            for sampler in &samplers {
                px = over(sampler.at(x, y), px);
            }
            out.pixels[y * w + x] = px;
        }
    }
    out
}
