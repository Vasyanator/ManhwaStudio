/*
File: crates/ms-text-render/src/glyph_blit.rs

Purpose:
Shared outline-blit helpers for the vector-glyph render paths. The horizontal
renderer (`pipeline/`), the vertical path (`layout/vertical.rs`) and the on-path /
formula / custom-line composite pass (`formula/render/`) resolve a glyph's true
font outline and place it with the same pen-relative pivot, so a glyph rasterized from its
outline lands on exactly the pixels the old bitmap blit would have drawn.

Key structures:
- GlyphBox: a glyph's bitmap box + scale / subpixel / shear, the placement input
  of `glyph_outline_transform`.

Key functions:
- raster_physical: the ONE way the renderer turns a laid-out glyph into a
  `PhysicalGlyph` for swash; strips cosmic-text's synthetic `FAKE_ITALIC` skew.
- hash_font_id: stable `u64` identity for a `fontdb::ID` (slotmap key with no
  public numeric accessor) to key the `OutlineCache`.
- resolve_outline_for_glyph: per-render cached outline lookup for a laid-out
  glyph at its shaped em size, per faux-bold variant (`FauxOutlineParams`).
- resolve_draw_outline_for_glyph: the same lookup for an outline a path DRAWS,
  at the cache's draw flatten tolerance (finer only in a page pass).
- glyph_outline_has_counter: whether the glyph's PLAIN outline bounds a hole
  (drives the faux-bold counter compensation of advance and bounds padding).
- glyph_needs_bitmap_fallback: distinguishes "no outline at all" (blit the
  bitmap) from "faux thinning consumed the outline" (draw nothing).
- nominal_glyph_advance_px: font `hmtx` (un-kerned) advance of a glyph, the base
  step for `KerningMode::Fixed` (cosmic-text bakes pair kerning into
  `LayoutGlyph.w`, so the shaped advance cannot express "no pair kerning").
- glyph_outline_transform: local->world `GlyphTransform` reproducing the bitmap
  blit's scale+rotation about the bitmap center (the single source of truth for
  the outline->world pivot), plus the faux-italic baseline shear applied
  between scale and rotation.

Notes:
These helpers were lifted out of `formula/render/` so the horizontal path can
share them instead of duplicating the pivot math. The extraction em is the
glyph's shaped `font_size` (the exact ppem the bitmap path feeds to swash);
per-glyph scale is applied later as a transform, never baked into the outline.

FAKE-ITALIC SEAM: `raster_physical` is the only `.physical(` caller in the crate
(source-guarded). It clears `FAKE_ITALIC`, which cosmic-text sets on any upright
face under italic attrs (`shape.rs:616-626`), fallback glyphs of a real-italic run
included: the swash bitmap would be skewed 14 degrees and, since its box pins the
outline pivot, move the ink. The only slant is the renderer's faux italic; such
fallback glyphs render upright.
*/

use super::pipeline::GlyphScaleSettings;
use super::vector::{
    DEFAULT_FLATTEN_TOLERANCE_PX, FauxOutlineParams, GlyphTransform, Outline, OutlineCache, OutlineKey,
};
use cosmic_text::{CacheKey, CacheKeyFlags, FontSystem, LayoutGlyph, PhysicalGlyph};
use std::sync::Arc;

/// The physical placement of a laid-out glyph for every swash raster the renderer
/// takes (`SwashCache::get_image` bitmaps, bounds and the bitmap box that pins the
/// vector outline): `glyph.physical(offset, scale)` with
/// `CacheKeyFlags::FAKE_ITALIC` removed.
///
/// Contract: cosmic-text's synthetic 14° skew never reaches a renderer raster; the
/// only slant is the renderer's OWN faux italic, applied to the vector outline
/// (`GlyphBox::shear_x`). Since 0.17 cosmic-text marks every glyph whose
/// face is upright while the attrs ask for italic / oblique (`shape.rs:616-626`),
/// which now also reaches fallback glyphs inside an italic run. Left in place,
/// `get_image` would skew those bitmaps (`swash.rs:70-77`), and because the bitmap
/// box is also the placement reference of the outline, the vector ink would move
/// too. Every `.physical(` call of the crate goes through here
/// (`no_physical_call_bypasses_raster_physical` guards it).
#[must_use]
pub(crate) fn raster_physical(glyph: &LayoutGlyph, offset: (f32, f32), scale: f32) -> PhysicalGlyph {
    let mut physical = glyph.physical(offset, scale);
    physical.cache_key.flags.remove(CacheKeyFlags::FAKE_ITALIC);
    physical
}

/// The per-glyph subpixel fraction (`[x_bin, y_bin]` in device px) that the
/// swash bitmap coverage was baked with, for a physical glyph placement.
///
/// cosmic-text quantizes each glyph's fractional pen position into a 4-way
/// `SubpixelBin` (`{0, 0.25, 0.5, 0.75}` px) and renders the bitmap pre-shifted
/// by it (`Render::offset`), while `physical.x/y` keep only the integer pen. The
/// outline draw sites feed this to [`glyph_outline_transform`] so the vector ink
/// lands on the same pixels as the pre-shifted bitmap coverage. The color-glyph
/// bitmap fallback must NOT use it (the fraction is already in that coverage).
#[must_use]
pub(crate) fn glyph_subpixel_offset(cache_key: CacheKey) -> [f32; 2] {
    [cache_key.x_bin.as_float(), cache_key.y_bin.as_float()]
}

/// Stable `u64` identity for a font id, used to key the [`OutlineCache`].
///
/// The concrete `fontdb::ID` is a slotmap key with no public numeric accessor,
/// so it is hashed to a `u64`. The value is stable within a process run, which
/// is all the per-render cache needs; distinct fonts collide only with
/// negligible probability and would also need the same glyph id and em to alias.
#[must_use]
pub(crate) fn hash_font_id(font_id: impl std::hash::Hash) -> u64 {
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    font_id.hash(&mut hasher);
    hasher.finish()
}

/// Resolve a laid-out glyph's true font outline through the per-render cache.
///
/// The extraction em is `glyph.font_size` (the exact ppem the bitmap path feeds
/// to `physical`/`get_image`); the per-glyph scale is applied later as a
/// transform, never baked into the outline. `faux` selects the faux-bold offset
/// variant of the outline (`None` = the plain extracted geometry, byte-identical
/// to the pre-faux behavior); variants are cached separately per quantized
/// parameters. Returns `None` when the font is missing or the glyph has no
/// fillable monochrome outline (space or COLR/bitmap color glyph); callers then
/// fall back to the bitmap blit (faux bold never applies there) — but ONLY
/// after [`glyph_needs_bitmap_fallback`] confirms that is the reason, because a
/// faux THINNING offset can also consume every contour of a glyph that does
/// have an outline, and that glyph must draw nothing. Never panics.
#[must_use]
pub(crate) fn resolve_outline_for_glyph(
    font_system: &mut FontSystem,
    outline_cache: &mut OutlineCache,
    glyph: &LayoutGlyph,
    faux: Option<FauxOutlineParams>,
) -> Option<Arc<Outline>> {
    resolve_outline_at(font_system, outline_cache, glyph, faux, DEFAULT_FLATTEN_TOLERANCE_PX)
}

/// [`resolve_outline_for_glyph`] for an outline a layout path DRAWS: flattened at
/// the cache's draw tolerance (`OutlineCache::draw_flatten_tolerance`), which is
/// the default — the very same cached outline — except in a page pass, where the
/// outer warp magnifies curves and they are flattened finer. Never use it for a
/// measurement (advances, ink profiles, clearances): those must stay identical
/// between the plain and the page pass.
#[must_use]
pub(crate) fn resolve_draw_outline_for_glyph(
    font_system: &mut FontSystem,
    outline_cache: &mut OutlineCache,
    glyph: &LayoutGlyph,
    faux: Option<FauxOutlineParams>,
) -> Option<Arc<Outline>> {
    let tolerance_px = outline_cache.draw_flatten_tolerance();
    resolve_outline_at(font_system, outline_cache, glyph, faux, tolerance_px)
}

/// The one cached-outline lookup behind both resolvers, flattened at
/// `tolerance_px` (the default tolerance maps to the default cache key).
fn resolve_outline_at(
    font_system: &mut FontSystem,
    outline_cache: &mut OutlineCache,
    glyph: &LayoutGlyph,
    faux: Option<FauxOutlineParams>,
    tolerance_px: f32,
) -> Option<Arc<Outline>> {
    let font_id = glyph.font_id;
    let glyph_id = glyph.glyph_id;
    let em_px = glyph.font_size;
    let font = font_system.get_font(font_id, glyph.font_weight)?;
    let key = OutlineKey::new(hash_font_id(font_id), glyph_id, em_px).with_flatten_tolerance(tolerance_px);
    outline_cache.get_or_extract_with_faux(key, &font.as_swash(), glyph_id, em_px, faux)
}

/// Whether the glyph's PLAIN outline contains a counter (hole), through the
/// per-render outline cache.
///
/// Faux bold's counter-preserving mode compensates a counter-bearing glyph by
/// doubling the outer offset (`FauxOutlineParams::outer_delta_px`), so the pen
/// advance and the bounds padding — neither of which can see the outline — must
/// know this flag to stay consistent with the drawn ink. `false` for a glyph
/// with no fillable outline (space / color glyph), which never takes the faux
/// geometry path anyway. Costs one winding classification per distinct
/// glyph/em and nothing on a repeat lookup. Never panics.
#[must_use]
pub(crate) fn glyph_outline_has_counter(
    font_system: &mut FontSystem,
    outline_cache: &mut OutlineCache,
    glyph: &LayoutGlyph,
) -> bool {
    let Some(font) = font_system.get_font(glyph.font_id, glyph.font_weight) else {
        return false;
    };
    let key = OutlineKey::new(hash_font_id(glyph.font_id), glyph.glyph_id, glyph.font_size);
    outline_cache.glyph_has_counter(key, &font.as_swash(), glyph.glyph_id, glyph.font_size)
}

/// Whether a `None` from [`resolve_outline_for_glyph`] means "blit the swash
/// BITMAP instead" rather than "draw nothing".
///
/// `None` has two distinct causes and they need opposite handling:
/// - the glyph has no fillable monochrome outline at all (space, COLR/CBDT
///   color glyph, embedded bitmap) — the caller must fall back to the bitmap;
/// - a faux THINNING offset consumed every contour of a glyph that does have an
///   outline — the caller must draw nothing, because blitting the bitmap would
///   render that glyph at FULL weight in the middle of thinned text.
///
/// Returns `true` only in the first case. Resolving the plain outline is a
/// cache hit whenever the faux variant was already attempted. Never panics.
#[must_use]
pub(crate) fn glyph_needs_bitmap_fallback(
    font_system: &mut FontSystem,
    outline_cache: &mut OutlineCache,
    glyph: &LayoutGlyph,
    faux: Option<FauxOutlineParams>,
) -> bool {
    if faux.is_none() {
        return true;
    }
    resolve_outline_for_glyph(font_system, outline_cache, glyph, None).is_none()
}

/// Nominal (un-kerned) horizontal advance of a laid-out glyph in layout px.
///
/// Reads the font's `hmtx` advance for `glyph.glyph_id` scaled to
/// `glyph.font_size`, WITHOUT any GPOS/`kern` pair adjustment. This is the lever
/// `KerningMode::Fixed` needs: cosmic-text bakes pair kerning into
/// `LayoutGlyph.w` (`w == next.x - this.x` by construction), so the shaped
/// advance cannot express "no pair kerning" and the raw metrics table must be
/// consulted instead. Returns `None` when the font is unavailable or the metric
/// is not finite, letting the caller fall back to the shaped advance. Never
/// panics.
#[must_use]
pub(crate) fn nominal_glyph_advance_px(
    font_system: &mut FontSystem,
    glyph: &LayoutGlyph,
) -> Option<f32> {
    let font = font_system.get_font(glyph.font_id, glyph.font_weight)?;
    let advance = font
        .as_swash()
        .glyph_metrics(&[])
        .scale(glyph.font_size)
        .advance_width(glyph.glyph_id);
    advance.is_finite().then_some(advance)
}

/// A glyph's swash bitmap box in the outline's pen-relative frame, with the
/// per-glyph scale, subpixel fraction and faux-italic shear the outline is placed
/// with. The one input of [`glyph_outline_transform`] besides the world centre
/// and rotation; small and `Copy`, passed by value on the per-glyph hot path.
#[derive(Debug, Clone, Copy)]
pub(crate) struct GlyphBox {
    /// Bitmap placement left (`placement.left`) in px.
    pub(crate) placement_left: f32,
    /// Bitmap placement top (`placement.top`, y-up from the pen) in px.
    pub(crate) placement_top: f32,
    /// Bitmap width in px.
    pub(crate) glyph_w: f32,
    /// Bitmap height in px.
    pub(crate) glyph_h: f32,
    /// Per-axis glyph scale.
    pub(crate) scale: GlyphScaleSettings,
    /// Subpixel fraction baked into the bitmap coverage (`[0.0, 0.0]` for the
    /// colour-glyph fallback, see [`glyph_outline_transform`]).
    pub(crate) subpixel: [f32; 2],
    /// Faux-italic baseline shear (`tan(slant)`); `0.0` = none.
    pub(crate) shear_x: f32,
}

/// Build the local->world [`GlyphTransform`] that places a glyph outline on
/// exactly the pixels the bitmap blit drew.
///
/// The blit maps a world pixel to the glyph bitmap by inverse scale+rotation
/// around the bitmap center, which sits at world `dst_center`. In the outline's
/// pen-relative frame (`O = content - pen`, y-down px) that bitmap center is at
/// `O_center = (placement_left + glyph_w/2, glyph_h/2 - placement_top)`, so the
/// transform that sends `O_center` to `dst_center` under `scale` then `rotation`
/// has `pos = dst_center + Rot(rotation) * (-scale * O_center)`. This is the
/// single source of truth shared by the outline rasterizer and the ink contour
/// placement, guaranteeing zero positional shift versus the old bitmap blit.
///
/// `subpixel` is the per-glyph subpixel fraction (`[x_bin, y_bin]` in device px,
/// each in `{0, 0.25, 0.5, 0.75}`) that cosmic-text bakes into the swash BITMAP
/// coverage via `Render::offset` while `physical.x/y` carry only the integer pen.
/// Because the outline is placed from that integer pen, the baked-in shift is
/// re-added here as a box-local translation — scaled with the glyph, then rotated
/// with it — so the rasterized outline lands on exactly the pixels the pre-shifted
/// bitmap coverage occupies. The color-glyph bitmap fallback must pass
/// `subpixel = [0.0, 0.0]`: `get_image` already baked the fraction into that
/// coverage, so re-adding it would double-apply.
///
/// `shear_x` is the faux-italic baseline shear (`tan(slant)`, positive = top
/// leans right; `0.0` = none, bit-exact to the pre-shear transform). It is
/// forwarded into `GlyphTransform.shear_x` and applies between the scale and
/// the rotation, in the SCALED glyph-local frame whose `y = 0` line is the
/// glyph baseline. The pivot/`pos` math below is deliberately NOT sheared: the
/// pen sits on the baseline, so the baseline (and the pen anchor) stays fixed
/// while the ink leans — the contract of a baseline shear.
///
/// `glyph_box` carries the bitmap placement/size, scale, `subpixel` and
/// `shear_x` described above; `dst_center` is the world bitmap centre and
/// `rotation_rad` the glyph's world rotation.
#[must_use]
pub(crate) fn glyph_outline_transform(
    glyph_box: GlyphBox,
    dst_center: [f32; 2],
    rotation_rad: f32,
) -> GlyphTransform {
    let GlyphBox {
        placement_left,
        placement_top,
        glyph_w,
        glyph_h,
        scale: GlyphScaleSettings {
            width_mul,
            height_mul,
        },
        subpixel,
        shear_x,
    } = glyph_box;
    let [dst_center_x, dst_center_y] = dst_center;
    let (sin_a, cos_a) = rotation_rad.sin_cos();
    // pivot = -scale * O_center (bitmap center in the outline's pen-relative frame).
    let pivot_x = -(placement_left + glyph_w * 0.5) * width_mul;
    let pivot_y = (placement_top - glyph_h * 0.5) * height_mul;
    // Subpixel fraction lives in the same box-local frame as the (scaled) outline
    // points, so scale it with the glyph before it is rotated into world space.
    let offset_x = pivot_x + subpixel[0] * width_mul;
    let offset_y = pivot_y + subpixel[1] * height_mul;
    GlyphTransform {
        pos: [
            dst_center_x + offset_x * cos_a - offset_y * sin_a,
            dst_center_y + offset_x * sin_a + offset_y * cos_a,
        ],
        rot: rotation_rad,
        scale: [width_mul, height_mul],
        shear_x,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test box: `[placement_left, placement_top, glyph_w, glyph_h]`, `[width_mul, height_mul]`.
    fn glyph_box(placement: [f32; 4], scale: [f32; 2], subpixel: [f32; 2], shear_x: f32) -> GlyphBox {
        let [placement_left, placement_top, glyph_w, glyph_h] = placement;
        GlyphBox {
            placement_left,
            placement_top,
            glyph_w,
            glyph_h,
            scale: GlyphScaleSettings {
                width_mul: scale[0],
                height_mul: scale[1],
            },
            subpixel,
            shear_x,
        }
    }

    /// A zero subpixel offset must reproduce the exact pen pivot (no shift versus
    /// the pre-fix placement), and a non-zero offset at identity rotation/scale
    /// must translate `pos` by exactly that offset.
    #[test]
    fn subpixel_translates_pos_at_identity() {
        let base = glyph_outline_transform(glyph_box([2.0, 3.0, 10.0, 12.0], [1.0, 1.0], [0.0, 0.0], 0.0), [100.0, 50.0], 0.0);
        let shifted = glyph_outline_transform(glyph_box([2.0, 3.0, 10.0, 12.0], [1.0, 1.0], [0.5, 0.75], 0.0), [100.0, 50.0], 0.0);
        assert!((shifted.pos[0] - base.pos[0] - 0.5).abs() < 1e-5);
        assert!((shifted.pos[1] - base.pos[1] - 0.75).abs() < 1e-5);
    }

    /// Under non-unit scale the subpixel fraction scales with the glyph (matching
    /// the bitmap path, which scales the whole pre-shifted bitmap).
    #[test]
    fn subpixel_scales_with_glyph() {
        let base = glyph_outline_transform(glyph_box([0.0, 0.0, 8.0, 8.0], [2.0, 3.0], [0.0, 0.0], 0.0), [0.0, 0.0], 0.0);
        let shifted = glyph_outline_transform(glyph_box([0.0, 0.0, 8.0, 8.0], [2.0, 3.0], [0.5, 0.5], 0.0), [0.0, 0.0], 0.0);
        assert!((shifted.pos[0] - base.pos[0] - 0.5 * 2.0).abs() < 1e-5);
        assert!((shifted.pos[1] - base.pos[1] - 0.5 * 3.0).abs() < 1e-5);
    }

    /// Under rotation the subpixel translation is rotated with the glyph, so a
    /// pure x fraction at 90 degrees moves `pos` along +y.
    #[test]
    fn subpixel_rotates_with_glyph() {
        let rot = std::f32::consts::FRAC_PI_2;
        let base = glyph_outline_transform(glyph_box([0.0, 0.0, 8.0, 8.0], [1.0, 1.0], [0.0, 0.0], 0.0), [0.0, 0.0], rot);
        let shifted = glyph_outline_transform(glyph_box([0.0, 0.0, 8.0, 8.0], [1.0, 1.0], [1.0, 0.0], 0.0), [0.0, 0.0], rot);
        assert!((shifted.pos[0] - base.pos[0]).abs() < 1e-5, "x ~ unchanged at 90deg");
        assert!((shifted.pos[1] - base.pos[1] - 1.0).abs() < 1e-5, "x fraction maps to +y");
    }

    /// The faux-italic shear must leave `pos` (the pen-derived anchor) untouched
    /// and only flow into `GlyphTransform.shear_x` — the baseline stays fixed.
    #[test]
    fn shear_flows_into_transform_without_moving_pos() {
        let base = glyph_outline_transform(glyph_box([2.0, 3.0, 10.0, 12.0], [1.5, 0.8], [0.25, 0.5], 0.0), [100.0, 50.0], 0.3);
        let sheared = glyph_outline_transform(glyph_box([2.0, 3.0, 10.0, 12.0], [1.5, 0.8], [0.25, 0.5], 0.4), [100.0, 50.0], 0.3);
        assert_eq!(base.pos, sheared.pos, "shear must not move the pen anchor");
        assert_eq!(sheared.shear_x, 0.4);
        assert_eq!(base.shear_x, 0.0);
    }

    /// Shapes `text` in the tracked upright Latin fixture with `style` and returns the glyphs.
    fn shaped_in_upright_fixture(
        loaded: &mut crate::characterization::LoadedFont,
        text: &str,
        style: cosmic_text::Style,
    ) -> Vec<LayoutGlyph> {
        use cosmic_text::{Attrs, Buffer, Family, Metrics, Shaping};
        let attrs = Attrs::new().family(Family::Name(&loaded.family)).style(style);
        let mut buffer = Buffer::new(&mut loaded.font_system, Metrics::new(48.0, 48.0));
        buffer.set_size(None, None);
        buffer.set_text(text, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut loaded.font_system, false);
        buffer.layout_runs().flat_map(|run| run.glyphs.iter().cloned()).collect()
    }

    /// Why [`raster_physical`] exists: cosmic-text (since 0.17) keeps an upright face
    /// for an italic request and marks its glyphs `FAKE_ITALIC` instead of refusing it.
    /// The fixture database holds ONLY the upright face, so the glyphs must come from
    /// it (not tofu) and carry the flag.
    #[test]
    fn fake_italic_is_set_upstream_for_an_upright_face_under_italic_attrs() {
        let mut loaded = crate::characterization::TrackedFont::Latin.load();
        let glyphs = shaped_in_upright_fixture(&mut loaded, "Hi", cosmic_text::Style::Italic);
        assert_eq!(glyphs.len(), 2, "two glyphs for `Hi`");
        for glyph in &glyphs {
            assert_eq!(glyph.font_id, loaded.face_id, "the upright fixture face draws the run");
            assert_ne!(glyph.glyph_id, 0, "the fixture covers `Hi`, no tofu");
            assert!(
                glyph.cache_key_flags.contains(CacheKeyFlags::FAKE_ITALIC),
                "cosmic-text marks an upright face under italic attrs"
            );
        }
    }

    #[test]
    fn raster_physical_strips_fake_italic() {
        let mut loaded = crate::characterization::TrackedFont::Latin.load();
        let glyphs = shaped_in_upright_fixture(&mut loaded, "H", cosmic_text::Style::Italic);
        let glyph = glyphs.first().expect("one glyph for `H`");
        let raw = glyph.physical((3.25, 40.0), 1.0);
        let stripped = raster_physical(glyph, (3.25, 40.0), 1.0);
        assert!(raw.cache_key.flags.contains(CacheKeyFlags::FAKE_ITALIC));
        assert!(!stripped.cache_key.flags.contains(CacheKeyFlags::FAKE_ITALIC));
        // Everything but the flag is cosmic-text's own placement.
        let mut expected_key = raw.cache_key;
        expected_key.flags.remove(CacheKeyFlags::FAKE_ITALIC);
        assert_eq!(stripped.cache_key, expected_key);
        assert_eq!((stripped.x, stripped.y), (raw.x, raw.y));
    }

    /// The seam's bitmap of an upright glyph under italic attrs is pixel-identical to
    /// the same glyph shaped upright, while the raw (flagged) bitmap is the skewed one.
    #[test]
    fn the_seam_bitmap_of_a_fake_italic_glyph_equals_the_upright_bitmap() {
        let mut loaded = crate::characterization::TrackedFont::Latin.load();
        let italic = shaped_in_upright_fixture(&mut loaded, "H", cosmic_text::Style::Italic);
        let upright = shaped_in_upright_fixture(&mut loaded, "H", cosmic_text::Style::Normal);
        let (italic, upright) = (
            italic.first().expect("one italic glyph"),
            upright.first().expect("one upright glyph"),
        );
        let mut cache = cosmic_text::SwashCache::new();
        let mut image_of = |physical: cosmic_text::PhysicalGlyph| {
            cache
                .get_image_uncached(&mut loaded.font_system, physical.cache_key)
                .map(|image| {
                    let placement = image.placement;
                    ((placement.left, placement.top, placement.width, placement.height), image.data)
                })
                .expect("the fixture `H` rasterizes")
        };
        let seam = image_of(raster_physical(italic, (0.0, 40.0), 1.0));
        let plain = image_of(raster_physical(upright, (0.0, 40.0), 1.0));
        let skewed = image_of(italic.physical((0.0, 40.0), 1.0));
        assert_eq!(seam, plain, "the seam must render the upright bitmap");
        assert_ne!(skewed, plain, "precondition: cosmic-text's flag really skews the bitmap");
    }

    /// Every `.physical(` call in the crate's sources goes through [`raster_physical`];
    /// a direct call would let cosmic-text's synthetic skew back into a raster.
    #[test]
    fn no_physical_call_bypasses_raster_physical() {
        /// Walks `dir`, collecting `.physical(` call sites into `offenders` and every
        /// unreadable directory, entry or file into `io_errors` (reported, never skipped).
        fn visit(dir: &std::path::Path, offenders: &mut Vec<String>, io_errors: &mut Vec<String>) {
            let entries = match std::fs::read_dir(dir) {
                Ok(entries) => entries,
                Err(err) => {
                    io_errors.push(format!("read_dir {}: {err}", dir.display()));
                    return;
                }
            };
            for entry in entries {
                let path = match entry {
                    Ok(entry) => entry.path(),
                    Err(err) => {
                        io_errors.push(format!("entry of {}: {err}", dir.display()));
                        continue;
                    }
                };
                if path.is_dir() {
                    visit(&path, offenders, io_errors);
                } else if path.extension().is_some_and(|ext| ext == "rs")
                    && path.file_name().is_none_or(|name| name != "glyph_blit.rs")
                {
                    match std::fs::read_to_string(&path) {
                        Ok(source) => {
                            for (line_idx, line) in source.lines().enumerate() {
                                if line.contains(".physical(") {
                                    offenders.push(format!("{}:{}", path.display(), line_idx + 1));
                                }
                            }
                        }
                        Err(err) => io_errors.push(format!("read {}: {err}", path.display())),
                    }
                }
            }
        }
        let mut offenders = Vec::new();
        let mut io_errors = Vec::new();
        visit(
            &std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut offenders,
            &mut io_errors,
        );
        assert!(io_errors.is_empty(), "the source guard could not read the crate sources: {io_errors:?}");
        assert!(offenders.is_empty(), "use `glyph_blit::raster_physical`: {offenders:?}");
    }
}
