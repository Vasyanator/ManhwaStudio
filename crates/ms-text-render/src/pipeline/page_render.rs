/*
File: crates/ms-text-render/src/pipeline/page_render.rs

Purpose:
The PAGE render: a text drawn as vectors through an outer page-space warp (a
transformation layer's «Векторный» mode), with its effects drawn after the warp
in page px. Entry `render_text_to_page`; contract types in `page_warp.rs`.

Flow (one call, two layout passes of the same params):
1. Parse the effects once; the mirror is refused (it is not placement-preserving).
2. Plain pass (`render_text_to_image`): the image the caller places today. Its
   size must equal the warp's domain (else `DomainMismatch`), and its
   `layout_origin` says where layout `(0, 0)` lands in it — the domain placement.
3. Page pass (`render_text_pass` with a `PageStage`): every layout path draws its
   outlines through own warp -> global rotation -> page mesh (subdivided), into a
   pseudo frame `page - shift`, without effects. A bitmap glyph -> `ColorGlyphs`.
4. Effects, scaled to page px (`EffectSpec::scaled`), then the alpha trim. The
   page origin is `shift - layout_origin`.

Notes:
- The pseudo-frame shift aligns the mesh hull with the plain image's layout
  position, so the layout paths' own canvas math (which still unions their
  layout-frame bounds) wastes little area; the trim removes it.
- The plain pass is a full render (effects included) and costs as much as the
  page pass; callers render page products on settle, never per frame.

Contract details (PAGE RENDER in `../MODULE_README.md` is the summary):
- Mesh: node `(i, j)` of `PageWarp` is the PAGE position of the plain render's image point
  `(j/(cols-1)*W, i/(rows-1)*H)`, `[W, H] = domain_size` (the size `render_text_to_image`
  returns for the same params), bilinear; `effect_scale` is page px per text px.
- Flattening: the DRAWN outlines' bezier tolerance is divided by the mesh's largest
  stretch (`outline_warp::draw_flatten_tolerance`, a tolerance-keyed `OutlineKey`,
  `glyph_blit::resolve_draw_outline_for_glyph`), so curves keep a ~0.2 px chord error in
  PAGE px; every MEASUREMENT keeps the default tolerance, so the page pass lays out
  exactly like the plain pass; faux-bold round joins keep their default chord.
- Effects after the warp, in page px: every length scaled by `effect_scale`
  (`EffectSpec::scaled`; a stroke keeps a uniform page width, shadow offsets / gradient
  and motion directions are PAGE directions). The image is first padded by
  `ceil(effect_scale * (font_size + 2))`, because the paths trim before effects and the
  stroke does not grow its canvas.
- Output: a trimmed straight-alpha page-px image and its top-left page pixel
  (`PageRenderedText::origin_page_px`); no rotation, no scale, not centred.
  `RenderedTextImage::layout_origin` (crate-private) is moved by trim / effects / exit pad
  and cleared by the mirror. Every layout route supports the page pass (Normal, rotated,
  vertical, formula, shape, vector lines, raster lines).
- Refusals (`PageRenderRefusal`, never silent; the caller draws the plain render through
  its raster mesh instead): `ColorGlyphs` (a glyph drawn from a bitmap with ink: colour /
  emoji / embedded bitmap), `DomainMismatch` (stale mesh), `OutputTooLarge` (hull or
  padded canvas over 16384 px a side or 64 Mpx), `UnsupportedEffect { "reflect" }`,
  `LayoutNotTrackable` (defensive). A malformed mesh is rejected earlier by
  `PageWarp::new` (`PageWarpError`).
*/

use super::{render_text_pass, render_text_to_image};
use crate::effects::{EffectSpec, apply_parsed_effects, parse_effects_json};
use crate::font_provider::FontProvider;
use crate::outline_warp::PageStage;
use crate::raster::trim_rendered_image_to_alpha_bounds;
use crate::types::{
    PageRenderOutcome, PageRenderRefusal, PageRenderedText, PageWarp, RenderedTextImage,
    TextRenderParams,
};
use ms_log::trace::cat;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

/// Largest page canvas side, px, a page render may produce (before effects).
const MAX_PAGE_SIDE_PX: u64 = 16_384;

/// Largest page canvas area, px, a page render may produce (before effects).
const MAX_PAGE_AREA_PX: u64 = 64 * 1024 * 1024;

/// Pad, page px, added around the mesh hull when it is checked against the
/// budget (the paths' own canvas pads).
const HULL_BUDGET_PAD_PX: u64 = 4;

/// Render `params` as vectors through the outer page warp `warp`.
///
/// Order: the text's own `raster_transform` warp -> global rotation -> `warp`
/// (bilinear in its mesh, outline segments subdivided to <= 1 page px) -> the
/// effects, their lengths scaled by `warp.effect_scale()`, in page px (a stroke
/// keeps a uniform page width; shadow / gradient directions are page directions).
/// Returns the trimmed page-px image and its top-left page pixel, or a typed
/// refusal (the caller then draws the plain render through its raster mesh).
/// Deterministic for equal inputs.
///
/// # Errors
/// The same message strings as [`render_text_to_image`] (font, layout, invalid
/// effects JSON, cancellation); a refusal is NOT an error.
pub fn render_text_to_page(
    params: &TextRenderParams,
    warp: &PageWarp,
    fonts: &dyn FontProvider,
    cancel: Option<(&Arc<AtomicU64>, u64)>,
) -> Result<PageRenderOutcome, String> {
    let _span = ms_log::trace_scope!(
        cat::RENDER,
        "render_text_to_page grid={}x{} domain={:?} effect_scale={}",
        warp.cols(),
        warp.rows(),
        warp.domain_size(),
        warp.effect_scale()
    );
    let effects = parse_effects_json(params.effects_json.as_str())?;
    if effects.iter().any(|effect| matches!(effect, EffectSpec::Reflect(_))) {
        return Ok(refused(PageRenderRefusal::UnsupportedEffect { effect: "reflect" }));
    }

    let plain = render_text_to_image(params, fonts, cancel)?;
    let plain_size = [plain.width, plain.height];
    if plain_size != warp.domain_size() {
        return Ok(refused(PageRenderRefusal::DomainMismatch {
            expected: plain_size,
            actual: warp.domain_size(),
        }));
    }
    let Some(domain_origin) = plain.layout_origin else {
        // No layout path drew this image: an ink-less render (empty text) has
        // nothing to warp; anything else cannot be placed.
        return Ok(if has_ink(&plain) {
            refused(PageRenderRefusal::LayoutNotTrackable)
        } else {
            empty_render(warp)
        });
    };

    let Some((hull_min, hull_size)) = hull_of(warp) else {
        return Ok(refused(PageRenderRefusal::OutputTooLarge { width: u64::MAX, height: u64::MAX }));
    };
    if !fits_budget(hull_size) {
        return Ok(refused(PageRenderRefusal::OutputTooLarge {
            width: hull_size[0],
            height: hull_size[1],
        }));
    }
    // Pseudo frame = page - shift; the shift puts the hull's top-left where the
    // plain image's top-left sits in layout coordinates (`-domain_origin`).
    let Some(shift) = add_i64(hull_min, domain_origin) else {
        return Ok(refused(PageRenderRefusal::OutputTooLarge {
            width: hull_size[0],
            height: hull_size[1],
        }));
    };
    let stage = PageStage::new(warp, domain_origin, plain_size, shift);
    let mut image = render_text_pass(params, fonts, cancel, Some(&stage))?;
    if stage.unwarped_ink_seen() {
        return Ok(refused(PageRenderRefusal::ColorGlyphs));
    }
    let scale = warp.effect_scale();
    if !effects.is_empty() {
        // The paths trimmed their canvas to the ink (their pre-effect pads were
        // skipped with the effects), and not every effect grows the canvas (the
        // stroke does not): give the effects the largest pad a layout path gives
        // them in the plain render, scaled to page px.
        let margin = effect_margin_px(params.font_size_px, scale);
        let padded = [
            u64::from(image.width).saturating_add(2 * u64::from(margin)),
            u64::from(image.height).saturating_add(2 * u64::from(margin)),
        ];
        if !fits_budget([padded[0], padded[1]]) {
            return Ok(refused(PageRenderRefusal::OutputTooLarge { width: padded[0], height: padded[1] }));
        }
        image = pad_image(image, margin);
    }
    apply_parsed_effects(
        &mut image,
        effects.into_iter().map(|effect| effect.scaled(scale)).collect(),
        cancel,
    );
    let image = trim_rendered_image_to_alpha_bounds(image, 1);
    if !has_ink(&image) {
        return Ok(empty_render(warp));
    }
    let Some(origin) = image.layout_origin else {
        return Ok(refused(PageRenderRefusal::LayoutNotTrackable));
    };
    let Some(origin_page_px) = i32::try_from(i64::from(shift[0]) - i64::from(origin[0]))
        .ok()
        .zip(i32::try_from(i64::from(shift[1]) - i64::from(origin[1])).ok())
        .map(|(x, y)| [x, y])
    else {
        return Ok(refused(PageRenderRefusal::OutputTooLarge {
            width: u64::from(image.width),
            height: u64::from(image.height),
        }));
    };
    Ok(PageRenderOutcome::Rendered(PageRenderedText { image, origin_page_px }))
}

/// Pre-effect pad, page px: `ceil(scale * (font_size_px + 2))`, the largest pad a
/// layout path leaves around its ink before the effects in the plain render (the
/// formula / custom-line paths pad by the font size; the horizontal ones by half
/// of it plus 2), so an effect is clipped in the page render no sooner than in the
/// plain one scaled. Saturates at `u32::MAX / 4`.
fn effect_margin_px(font_size_px: f32, scale: f32) -> u32 {
    let margin = (f64::from(scale) * (f64::from(font_size_px.max(1.0)) + 2.0)).ceil();
    let cap = f64::from(u32::MAX / 4);
    // Clamped into [0, cap] first, so the conversion is exact.
    if margin.is_finite() { margin.clamp(0.0, cap) as u32 } else { u32::MAX / 4 }
}

/// `image` with `margin` transparent px added on every side; `extra`, the layout
/// origin and the content origin move with the content. The caller checked the
/// padded size against the page budget, so every index fits `usize`.
fn pad_image(image: RenderedTextImage, margin: u32) -> RenderedTextImage {
    if margin == 0 {
        return image;
    }
    let pad = margin as usize;
    let (src_w, src_h) = (image.width as usize, image.height as usize);
    let (dst_w, dst_h) = (src_w + 2 * pad, src_h + 2 * pad);
    let mut rgba = vec![0u8; dst_w * dst_h * 4];
    for y in 0..src_h {
        let src = y * src_w * 4;
        let dst = ((y + pad) * dst_w + pad) * 4;
        rgba[dst..dst + src_w * 4].copy_from_slice(&image.rgba[src..src + src_w * 4]);
    }
    let mut out = RenderedTextImage {
        width: image.width + 2 * margin,
        height: image.height + 2 * margin,
        rgba,
        content_origin_x: image.content_origin_x.saturating_add(margin),
        content_origin_y: image.content_origin_y.saturating_add(margin),
        ..image
    };
    // A margin within the page budget is far below f32's 2^24 exact range.
    out.extra.shift(margin as f32, margin as f32);
    out.shift_layout_origin(i64::from(margin), i64::from(margin));
    out
}

/// Log and wrap a refusal (one line: the caller falls back to raster).
fn refused(reason: PageRenderRefusal) -> PageRenderOutcome {
    ms_log::trace_log!(cat::RENDER, "render_text_to_page refused: {:?}", reason);
    PageRenderOutcome::Refused(reason)
}

/// The ink-less result: a 1x1 transparent image at the first node's page pixel.
fn empty_render(warp: &PageWarp) -> PageRenderOutcome {
    let first = warp.points_page().first().copied().unwrap_or([0.0, 0.0]);
    let origin = [floor_i32(first[0]).unwrap_or(0), floor_i32(first[1]).unwrap_or(0)];
    PageRenderOutcome::Rendered(PageRenderedText {
        image: RenderedTextImage::transparent(1, 1),
        origin_page_px: origin,
    })
}

/// Whether any pixel of `image` has non-zero alpha.
fn has_ink(image: &RenderedTextImage) -> bool {
    image.rgba.as_chunks::<4>().0.iter().any(|px| px[3] != 0)
}

/// Integer page AABB of the mesh: `(floor(min), ceil(max) - floor(min))`, or
/// `None` when a corner does not fit `i32`. A bilinear mesh stays inside the AABB
/// of its nodes, so this bounds every warped outline.
fn hull_of(warp: &PageWarp) -> Option<([i32; 2], [u64; 2])> {
    let (mut min, mut max) = ([f32::INFINITY; 2], [f32::NEG_INFINITY; 2]);
    for p in warp.points_page() {
        for axis in 0..2 {
            min[axis] = min[axis].min(p[axis]);
            max[axis] = max[axis].max(p[axis]);
        }
    }
    let lo = [floor_i32(min[0])?, floor_i32(min[1])?];
    let hi = [ceil_i64(max[0])?, ceil_i64(max[1])?];
    let size = [
        u64::try_from(hi[0] - i64::from(lo[0])).ok()?,
        u64::try_from(hi[1] - i64::from(lo[1])).ok()?,
    ];
    Some((lo, size))
}

/// Whether a `size` hull (plus the paths' pads) fits the page canvas budget.
fn fits_budget(size: [u64; 2]) -> bool {
    let w = size[0].saturating_add(2 * HULL_BUDGET_PAD_PX);
    let h = size[1].saturating_add(2 * HULL_BUDGET_PAD_PX);
    w <= MAX_PAGE_SIDE_PX && h <= MAX_PAGE_SIDE_PX && w.saturating_mul(h) <= MAX_PAGE_AREA_PX
}

/// `floor(value)` as `i32`, `None` when non-finite or out of range.
fn floor_i32(value: f32) -> Option<i32> {
    let floored = f64::from(value).floor();
    // Range-checked first, integral after `floor`, so the conversion is exact (the eager cast
    // on a rejected value saturates and is discarded).
    (floored.is_finite() && floored >= f64::from(i32::MIN) && floored <= f64::from(i32::MAX))
        .then_some(floored as i32)
}

/// `ceil(value)` as `i64` within the `i32` range, `None` otherwise.
fn ceil_i64(value: f32) -> Option<i64> {
    let ceiled = f64::from(value).ceil();
    // Range-checked first, integral after `ceil`, so the conversion is exact (the eager cast
    // on a rejected value saturates and is discarded).
    (ceiled.is_finite() && ceiled >= f64::from(i32::MIN) && ceiled <= f64::from(i32::MAX))
        .then_some(ceiled as i64)
}

/// Component-wise `a + b`, `None` when a sum leaves `i32`.
fn add_i64(a: [i32; 2], b: [i32; 2]) -> Option<[i32; 2]> {
    Some([a[0].checked_add(b[0])?, a[1].checked_add(b[1])?])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::tests::{base_params, font_provider};
    use crate::types::{PAGE_WARP_MAX_NODES_PER_AXIS, PageWarpError};

    /// Plain render of `params` through the fixture font.
    fn plain(params: &TextRenderParams) -> RenderedTextImage {
        render_text_to_image(params, &font_provider(params), None).expect("plain render")
    }

    /// Page render of `params` through the fixture font, expecting an image.
    fn page(params: &TextRenderParams, warp: &PageWarp) -> PageRenderedText {
        match render_text_to_page(params, warp, &font_provider(params), None).expect("page render") {
            PageRenderOutcome::Rendered(rendered) => rendered,
            PageRenderOutcome::Refused(reason) => panic!("unexpected refusal {reason:?}"),
        }
    }

    /// A `cols x rows` mesh over a `w x h` plain image whose node at image point
    /// `(x, y)` is `f(x, y)` in page px.
    fn mesh(cols: usize, rows: usize, w: u32, h: u32, f: impl Fn(f32, f32) -> [f32; 2]) -> Vec<[f32; 2]> {
        let mut points = Vec::with_capacity(cols * rows);
        for i in 0..rows {
            for j in 0..cols {
                let x = j as f32 / (cols - 1) as f32 * w as f32;
                let y = i as f32 / (rows - 1) as f32 * h as f32;
                points.push(f(x, y));
            }
        }
        points
    }

    /// Straight-alpha RGBA of `image` at `(x, y)`, transparent outside it.
    fn pixel(image: &RenderedTextImage, x: i64, y: i64) -> [u8; 4] {
        let (Ok(x), Ok(y)) = (u32::try_from(x), u32::try_from(y)) else {
            return [0; 4];
        };
        if x >= image.width || y >= image.height {
            return [0; 4];
        }
        let idx = ((y * image.width + x) * 4) as usize;
        [image.rgba[idx], image.rgba[idx + 1], image.rgba[idx + 2], image.rgba[idx + 3]]
    }

    /// `px` with its colour multiplied by its alpha: the colour of a nearly
    /// transparent straight-alpha pixel is noise, not a visible difference.
    fn premultiplied(px: [u8; 4]) -> [u8; 4] {
        let mul = |c: u8| u8::try_from(u16::from(c) * u16::from(px[3]) / 255).unwrap_or(u8::MAX);
        [mul(px[0]), mul(px[1]), mul(px[2]), px[3]]
    }

    /// Largest PREMULTIPLIED per-channel difference between `rendered` (placed at its page
    /// origin) and `reference` placed with its top-left at page `reference_origin`,
    /// over the union of both images.
    fn max_diff(rendered: &PageRenderedText, reference: &RenderedTextImage, reference_origin: [i64; 2]) -> u8 {
        let [ox, oy] = [i64::from(rendered.origin_page_px[0]), i64::from(rendered.origin_page_px[1])];
        let min_x = ox.min(reference_origin[0]);
        let min_y = oy.min(reference_origin[1]);
        let max_x = (ox + i64::from(rendered.image.width)).max(reference_origin[0] + i64::from(reference.width));
        let max_y = (oy + i64::from(rendered.image.height)).max(reference_origin[1] + i64::from(reference.height));
        let mut worst = 0u8;
        for y in min_y..max_y {
            for x in min_x..max_x {
                let a = premultiplied(pixel(&rendered.image, x - ox, y - oy));
                let b = premultiplied(pixel(reference, x - reference_origin[0], y - reference_origin[1]));
                for c in 0..4 {
                    worst = worst.max(a[c].abs_diff(b[c]));
                }
            }
        }
        worst
    }

    /// Stroke effect JSON used by the effect tests (red, `width` px).
    fn red_stroke(width: u32) -> String {
        format!(r#"[{{"effect":"stroke","width_px":{width},"color":[255,0,0,255]}}]"#)
    }

    #[test]
    fn identity_page_warp_reproduces_the_plain_render() {
        // The identity mesh (page = plain image px + an integer offset) must give the
        // plain render back at that offset. Tolerance: the page pass subdivides every
        // outline segment (collinear extra vertices), which may move a coverage byte
        // by rounding only — at most 2 levels per channel; effects run on the same
        // ink, on a canvas padded at least as much, so the stroked variant obeys
        // the same bound. Compared premultiplied.
        for effects in [String::new(), red_stroke(3)] {
            let mut params = base_params();
            params.effects_json = effects;
            let reference = plain(&params);
            let (w, h) = (reference.width, reference.height);
            let warp = PageWarp::new(9, 5, mesh(9, 5, w, h, |x, y| [x + 100.0, y + 50.0]), [w, h], 1.0)
                .expect("valid warp");
            let rendered = page(&params, &warp);
            let diff = max_diff(&rendered, &reference, [100, 50]);
            assert!(diff <= 2, "identity page render differs from plain by {diff} (effects {:?})", params.effects_json);
        }
    }

    /// `base_params()` switched to one of the layout routes the page pass covers.
    fn params_for(route: &str, layout_path: &std::path::Path) -> TextRenderParams {
        use crate::types::{
            TextDrawnLinesLayoutParams, TextLayoutMode, TextLineMode, TextVectorLine,
            TextVectorLineDistanceMode, TextVectorLineTextDirection, TextVectorLinesLayoutParams,
            TextVectorPoint,
        };
        let mut p = base_params();
        p.text = "Warp me".to_string();
        p.width_px = 260;
        match route {
            "rotated" => p.global_rotation_deg = 17.0,
            "vertical" => p.text_line_mode = TextLineMode::Vertical,
            "formula" => p.text_layout_mode = TextLayoutMode::Formula,
            "shape" => p.text_layout_mode = TextLayoutMode::Shape,
            "vector_lines" => {
                p.text_layout_mode = TextLayoutMode::CustomVectorLines;
                p.vector_lines_layout = TextVectorLinesLayoutParams {
                    width_px: 260,
                    height_px: 100,
                    lines: vec![TextVectorLine {
                        points: vec![
                            TextVectorPoint { x: 8.0, y: 50.0 },
                            TextVectorPoint { x: 130.0, y: 20.0 },
                            TextVectorPoint { x: 252.0, y: 50.0 },
                        ],
                        corner_smoothing_px: 16.0,
                        text_direction: TextVectorLineTextDirection::LeftToRight,
                        distance_mode: TextVectorLineDistanceMode::ByLineLength,
                        flip_text: false,
                    }],
                    ..TextVectorLinesLayoutParams::default()
                };
            }
            "raster_lines" => {
                p.text_layout_mode = TextLayoutMode::CustomRasterLines;
                p.drawn_lines_layout = TextDrawnLinesLayoutParams {
                    image_path: Some(layout_path.to_path_buf()),
                    ..TextDrawnLinesLayoutParams::default()
                };
            }
            _ => {}
        }
        p
    }

    #[test]
    fn every_layout_route_supports_the_page_warp() {
        // Identity page warp on every route the outline-warp chain covers (Normal,
        // rotated, vertical, formula, shape, vector lines, raster lines), with and
        // without the text's own mesh warp: the page render reproduces the plain one
        // within the subdivision rounding (<= 2 levels, premultiplied).
        let mut layout_image = image::RgbaImage::new(260, 80);
        for x in 8..240 {
            layout_image.put_pixel(x, 40, image::Rgba([255, 0, 0, 255]));
        }
        let layout_path = std::env::temp_dir().join(format!("ms_page_render_lines_{}.png", std::process::id()));
        layout_image.save(&layout_path).expect("write the raster-lines layout");
        let mut own = crate::types::VectorMeshWarp {
            cols: 3,
            rows: 3,
            src_width_px: 0.0,
            src_height_px: 0.0,
            points_norm: (0..9).map(|k| [(k % 3) as f32 * 0.5, (k / 3) as f32 * 0.5]).collect(),
        };
        own.points_norm[8] = [1.3, 1.2];
        let mut failures = Vec::new();
        for route in ["normal", "rotated", "vertical", "formula", "shape", "vector_lines", "raster_lines"] {
            for with_own in [false, true] {
                let mut params = params_for(route, &layout_path);
                if with_own {
                    params.raster_transform = Some(own.clone());
                }
                let reference = plain(&params);
                let (w, h) = (reference.width, reference.height);
                let warp = PageWarp::new(5, 5, mesh(5, 5, w, h, |x, y| [x + 40.0, y + 30.0]), [w, h], 1.0)
                    .expect("valid warp");
                let diff = max_diff(&page(&params, &warp), &reference, [40, 30]);
                if diff > 2 {
                    failures.push(format!("{route} own={with_own}: diff {diff}"));
                }
            }
        }
        let removed = std::fs::remove_file(&layout_path);
        assert!(removed.is_ok(), "remove {}: {removed:?}", layout_path.display());
        assert!(failures.is_empty(), "{failures:?}");
    }

    #[test]
    fn translation_warp_equals_a_shifted_render() {
        // An integer translation of the whole mesh moves the page origin by exactly
        // that translation and changes no pixel.
        let params = base_params();
        let reference = plain(&params);
        let (w, h) = (reference.width, reference.height);
        let at = |dx: f32, dy: f32| {
            PageWarp::new(5, 5, mesh(5, 5, w, h, |x, y| [x + dx, y + dy]), [w, h], 1.0).expect("valid warp")
        };
        let a = page(&params, &at(100.0, 50.0));
        let b = page(&params, &at(37.0, -11.0));
        assert_eq!((a.image.width, a.image.height), (b.image.width, b.image.height));
        assert_eq!(a.image.rgba, b.image.rgba, "a translation must not change pixels");
        assert_eq!(
            [a.origin_page_px[0] - b.origin_page_px[0], a.origin_page_px[1] - b.origin_page_px[1]],
            [63, 61]
        );
    }

    #[test]
    fn bent_mesh_moves_glyph_ink_to_the_mapped_page_points() {
        // A non-affine mesh: x doubled, y bent by a sine of the horizontal position.
        // Every deep-interior ink pixel of the plain render must land on page ink at
        // its mapped position (the mapping is evaluated with the same bilinear mesh).
        let params = base_params();
        let reference = plain(&params);
        let (w, h) = (reference.width, reference.height);
        let (cols, rows) = (33, 9);
        let map = |x: f32, y: f32| {
            [10.0 + 2.0 * x, 20.0 + y + 15.0 * (std::f32::consts::PI * x / w as f32).sin()]
        };
        let warp = PageWarp::new(cols, rows, mesh(cols, rows, w, h, map), [w, h], 1.0).expect("valid warp");
        let rendered = page(&params, &warp);
        let mut checked = 0;
        for y in 1..i64::from(h) - 1 {
            for x in 1..i64::from(w) - 1 {
                let solid = (-1..=1).all(|dy| (-1..=1).all(|dx| pixel(&reference, x + dx, y + dy)[3] == 255));
                if !solid {
                    continue;
                }
                let target = map(x as f32 + 0.5, y as f32 + 0.5);
                let px = target[0].floor() as i64 - i64::from(rendered.origin_page_px[0]);
                let py = target[1].floor() as i64 - i64::from(rendered.origin_page_px[1]);
                assert!(
                    pixel(&rendered.image, px, py)[3] >= 128,
                    "plain ink ({x},{y}) not found at page {target:?}"
                );
                checked += 1;
            }
        }
        assert!(checked > 20, "too few interior samples ({checked})");
        // The bend is real: the page image is taller than the plain one by the sine.
        assert!(rendered.image.height > h + 8, "bent output height {}", rendered.image.height);
    }

    /// `(stroke run, text run)` widths on the middle row of a white text with a red
    /// stroke: the first alpha>127 pixel to the first white pixel, then the white run.
    fn stroke_and_stem(image: &RenderedTextImage) -> (i64, i64) {
        let y = i64::from(image.height / 2);
        let row: Vec<[u8; 4]> = (0..i64::from(image.width)).map(|x| pixel(image, x, y)).collect();
        let outer = row.iter().position(|p| p[3] > 127).expect("ink on the middle row");
        let white = row.iter().position(|p| p[3] > 127 && p[1] > 127).expect("text on the middle row");
        let white_end = row[white..].iter().position(|p| p[1] <= 127).map_or(row.len(), |n| white + n);
        (
            i64::try_from(white - outer).expect("small"),
            i64::try_from(white_end - white).expect("small"),
        )
    }

    #[test]
    fn stroke_keeps_its_page_width_under_a_non_uniform_scale() {
        // Effects are drawn after the warp in page px: under a 3x horizontal stretch
        // the glyph stem widens ~3x but a 3 px stroke stays ~3 px (a raster warp of
        // the plain image would stretch it to ~9 px).
        let mut params = base_params();
        params.text = "l".to_string();
        params.effects_json = red_stroke(3);
        let reference = plain(&params);
        let (w, h) = (reference.width, reference.height);
        let warp = PageWarp::new(5, 5, mesh(5, 5, w, h, |x, y| [3.0 * x, y]), [w, h], 1.0).expect("valid warp");
        let rendered = page(&params, &warp);
        let (plain_stroke, plain_stem) = stroke_and_stem(&reference);
        let (page_stroke, page_stem) = stroke_and_stem(&rendered.image);
        assert!((page_stroke - plain_stroke).abs() <= 1, "stroke {plain_stroke} -> {page_stroke}");
        assert!((page_stem - 3 * plain_stem).abs() <= 3, "stem {plain_stem} -> {page_stem}");
        // `effect_scale` scales the stroke itself: 2 -> about twice as wide.
        let doubled = PageWarp::new(5, 5, mesh(5, 5, w, h, |x, y| [3.0 * x, y]), [w, h], 2.0).expect("valid warp");
        let (doubled_stroke, _) = stroke_and_stem(&page(&params, &doubled).image);
        assert!((doubled_stroke - 2 * plain_stroke).abs() <= 1, "scaled stroke {doubled_stroke}");
    }

    #[test]
    fn malformed_meshes_are_rejected_with_a_typed_error() {
        let ok = vec![[0.0, 0.0]; 4];
        assert_eq!(
            PageWarp::new(1, 4, ok.clone(), [10, 10], 1.0).err(),
            Some(PageWarpError::GridTooSmall { cols: 1, rows: 4 })
        );
        assert_eq!(
            PageWarp::new(2, 3, ok.clone(), [10, 10], 1.0).err(),
            Some(PageWarpError::PointCount { expected: 6, actual: 4 })
        );
        let mut nan = ok.clone();
        nan[2][1] = f32::NAN;
        assert_eq!(PageWarp::new(2, 2, nan, [10, 10], 1.0).err(), Some(PageWarpError::NonFiniteNode { index: 2 }));
        assert_eq!(
            PageWarp::new(2, 2, ok.clone(), [0, 10], 1.0).err(),
            Some(PageWarpError::EmptyDomain { width: 0, height: 10 })
        );
        assert!(matches!(
            PageWarp::new(2, 2, ok.clone(), [10, 10], 0.0),
            Err(PageWarpError::InvalidEffectScale { .. })
        ));
        assert!(matches!(
            PageWarp::new(PAGE_WARP_MAX_NODES_PER_AXIS + 1, 2, ok, [10, 10], 1.0),
            Err(PageWarpError::GridTooLarge { .. })
        ));
    }

    /// The refusal of a page render of `params` through `warp`.
    fn refusal(params: &TextRenderParams, warp: &PageWarp) -> PageRenderRefusal {
        match render_text_to_page(params, warp, &font_provider(params), None).expect("page render") {
            PageRenderOutcome::Refused(reason) => reason,
            PageRenderOutcome::Rendered(_) => panic!("expected a refusal"),
        }
    }

    #[test]
    fn stale_domain_mirror_and_oversized_output_are_refused() {
        let params = base_params();
        let reference = plain(&params);
        let (w, h) = (reference.width, reference.height);
        let stale = PageWarp::new(2, 2, mesh(2, 2, w + 1, h, |x, y| [x, y]), [w + 1, h], 1.0).expect("valid");
        assert_eq!(
            refusal(&params, &stale),
            PageRenderRefusal::DomainMismatch { expected: [w, h], actual: [w + 1, h] }
        );
        let mut mirrored = base_params();
        mirrored.effects_json = r#"[{"effect":"reflect","axis":"y"}]"#.to_string();
        let identity = PageWarp::new(2, 2, mesh(2, 2, w, h, |x, y| [x, y]), [w, h], 1.0).expect("valid");
        assert_eq!(refusal(&mirrored, &identity), PageRenderRefusal::UnsupportedEffect { effect: "reflect" });
        let huge = PageWarp::new(2, 2, mesh(2, 2, w, h, |x, y| [x * 1000.0, y * 1000.0]), [w, h], 1.0)
            .expect("valid");
        assert!(matches!(refusal(&params, &huge), PageRenderRefusal::OutputTooLarge { .. }));
    }

    #[test]
    fn page_warp_equality_and_hash_are_bitwise() {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let hash = |warp: &PageWarp| {
            let mut hasher = DefaultHasher::new();
            warp.hash(&mut hasher);
            hasher.finish()
        };
        let a = PageWarp::new(2, 2, vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0], [1.0, 1.0]], [4, 4], 1.0).expect("valid");
        let b = a.clone();
        assert_eq!(a, b);
        assert_eq!(hash(&a), hash(&b));
        let c = PageWarp::new(2, 2, vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0], [1.0, 1.5]], [4, 4], 1.0).expect("valid");
        assert_ne!(a, c);
    }
}
