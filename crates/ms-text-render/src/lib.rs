/*
File: crates/ms-text-render/src/lib.rs

Purpose:
Crate root of the typing tab's text renderer (crate `ms-text-render`, GUI-free).
`ms-tab-typing` re-exports it as `render_next`
(`pub use ms_text_render as render_next;` in `crates/ms-tab-typing/src/lib.rs`).

Main responsibilities:
- публиковать совместимый внешний контракт через `types.rs`;
- собирать внутренние подсистемы pipeline/font registry/raster/effects/wrap/layout/formula.

Public surface:
- публичны подмодули `types` и `pipeline`;
- совместимый контракт лежит в `render_next::types::*`;
- re-export точки входа лежит в `render_next::render_text_to_image`;
- временный smoke path лежит в `render_next::pipeline::smoke_render_text_to_image`;
- `inline_styles`, `font_registry`, `raster`, `effects`, `wrap`, `layout`, `formula`
  остаются внутренними деталями нового рендера.
*/

#![warn(clippy::all)]

// Test-only: the recorded pen / seed characterization matrices (fixtures under `tests/fixtures/`).
#[cfg(test)]
mod characterization;
#[cfg(test)]
mod test_fixtures;
pub mod drawn_lines;
mod effects;
mod extra_info;
mod fallback_diag;
mod font_base;
mod font_ligature_patch;
mod font_provider;
mod font_registry;
mod font_system_pool;
mod formula;
mod glyph_blit;
mod glyph_contour;
mod inline_styles;
mod layout;
mod optical;
mod outline_warp;
mod page_warp;
mod pair_advance;
mod pair_gap;
pub mod pipeline;
mod raster;
pub mod types;
mod vector;
mod wrap;

// Общая логика дискретных форм текста живёт в подсистеме wrap и используется
// как панелью typing, так и рендером (см. `wrap::forms`). `pub` — часть публичного
// контракта крейта (панель typing в приложении).
pub use wrap::forms;

// `load_font_content` is cache-gated and requires a `FontFaceCache` (owned by the
// pooled `FontSystem`); a caller with a one-shot `FontSystem` of its own passes a
// one-shot `FontFaceCache::new()`.
pub use font_registry::{
    CustomKerningMap, face_serves_real_style, family_has_face_of_requested_weight,
    family_has_matching_face, load_font_content,
};
pub use font_system_pool::FontFaceCache;

// Caller-supplied font source: fonts reach the render path by working name
// through a `FontProvider`; the renderer never touches the filesystem itself,
// and no path-keyed loader exists any more.
pub use font_provider::{
    CustomKerningTable, FontBytes, FontContent, FontContentSet, FontProvider, font_content_id,
};

// Прогрев пула `FontSystem` из фонового потока: приложение вызывает
// `ms_text_render::prewarm_font_system_pool()`, чтобы первый пользовательский
// рендер не платил за сборку бандловой базы шрифтов (`font_base.rs`: резолв
// `fonts/ui` + чтение резидентных уровней). Системные шрифты ОС не сканируются.
pub use font_system_pool::prewarm_font_system_pool;

// Конструктор `FontSystem` над бандловой базой (`font_base.rs`). Публичен только
// ради внешних render-харнессов (пример `examples/text_render_test.rs`), чтобы они шейпили
// на той же детерминированной базе, что и продакшен, а не на шрифтах ОС.
// Продакшен-рендер обязан брать систему из пула (`FontSystemPool::with_leased`).
pub use font_base::new_render_font_system;

type RenderNextCancel<'a> = Option<(&'a std::sync::Arc<std::sync::atomic::AtomicU64>, u64)>;

// Compile-time smoke anchor for the staged API: keeps the extracted contract wired
// together in non-test builds without touching the current production renderer.
const _: usize = std::mem::size_of::<types::TextRenderParams>()
    + std::mem::size_of::<types::RenderedTextImage>()
    + std::mem::size_of::<types::HorizontalAlign>()
    + std::mem::size_of::<types::KerningMode>()
    + std::mem::size_of::<types::TextShape>()
    + std::mem::size_of::<types::TextWrapMode>()
    + std::mem::size_of::<types::TextLineMode>()
    + std::mem::size_of::<types::VerticalLineDirection>()
    + std::mem::size_of::<types::TextLayoutMode>()
    + std::mem::size_of::<types::TextFormulaLayoutParams>()
    + std::mem::size_of::<types::TextDrawnLinesLayoutParams>()
    + std::mem::size_of::<types::TextVectorLinesLayoutParams>()
    + std::mem::size_of::<types::TextVectorLine>()
    + std::mem::size_of::<types::TextVectorPoint>()
    + std::mem::size_of::<types::AntiAliasingMode>()
    + std::mem::size_of::<types::FauxBoldParams>()
    + std::mem::size_of::<types::RenderExtraInfoRequest>()
    + std::mem::size_of::<types::RenderedTextExtraInfo>()
    + std::mem::size_of::<types::FontFallbackReport>()
    + std::mem::size_of::<types::FontFallbackUse>()
    + types::TEXT_FORMULA_USER_VAR_COUNT;

const _: fn(&types::TextRenderParams) -> Result<types::RenderedTextImage, String> =
    pipeline::smoke_render_text_to_image;

const _: for<'a, 'b, 'c> fn(
    &'a types::TextRenderParams,
    &'b dyn font_provider::FontProvider,
    RenderNextCancel<'c>,
) -> Result<types::RenderedTextImage, String> = pipeline::render_text_to_image;

const _: fn(u32, u32) -> types::RenderedTextImage = types::RenderedTextImage::transparent;
pub use pipeline::render_text_to_image;

// Anchor: переиспользование post-effects pipeline на сторонних RGBA-картинках (image-оверлеи).
#[allow(clippy::type_complexity)]
const _: for<'a> fn(
    Vec<u8>,
    u32,
    u32,
    &str,
    RenderNextCancel<'a>,
) -> Result<types::RenderedTextImage, String> = pipeline::apply_effects_to_image;
pub use pipeline::apply_effects_to_image;

// Anchor: рендер-подсистема владеет общим выбором формы и предикатами форм
// поверх scored-wrap (см. `wrap::forms`).
const _: fn(&str, forms::TextFormPreset, usize) -> Option<Vec<String>> = forms::choose_form;
const _: fn(&[u32], forms::TextFormPreset, u32) -> bool = forms::sequence_matches;
const _: fn(&[u32], u32) -> bool = forms::is_christmas_tree;

// Anchor: glyph ink-boundary geometry used by the on-path minimum-distance
// spacing engine. The contour itself now comes from `vector::glyph_contour_from_outline`;
// these entries keep the placement/distance contract compiled.
const _: fn(&glyph_contour::GlyphContour, f32, f32, f32, f32, f32, f32) -> glyph_contour::PlacedContour =
    glyph_contour::GlyphContour::placed;
const _: fn(&glyph_contour::GlyphContour) -> bool = glyph_contour::GlyphContour::is_empty;
const _: fn(&glyph_contour::PlacedContour, &glyph_contour::PlacedContour) -> f32 =
    glyph_contour::min_placed_distance;

// Anchor: foundational vector-glyph layer (outline extraction, cache, single
// zeno rasterizer, and Outline->GlyphContour). Now the active monochrome draw
// path for all three modes (horizontal/vertical/on-path/formula); these entries
// keep the full vector API surface compiled even where only a subset is reached
// at runtime. See `vector.rs` and `VECTOR_ENGINE_REFACTOR.md`.
const _: fn(&mut swash::scale::ScaleContext, &swash::FontRef, u16, f32, f32) -> Option<vector::Outline> =
    vector::extract_glyph_outline;
const _: fn(
    &mut vector::RasterScratch,
    &mut raster::RgbaCanvasView<'_>,
    [f32; 2],
    &vector::Outline,
    &vector::GlyphTransform,
    vector::OutlinePaint<'_>,
) = vector::rasterize_outline_into;
const _: fn() -> vector::RasterScratch = vector::RasterScratch::new;
const _: fn(types::AntiAliasingMode) -> [u8; 256] = vector::build_aa_lut;
const _: fn(&vector::Outline, f32) -> glyph_contour::GlyphContour =
    vector::glyph_contour_from_outline;
const _: fn() -> vector::OutlineCache = vector::OutlineCache::new;
const _: fn(
    &mut vector::OutlineCache,
    vector::OutlineKey,
    &swash::FontRef,
    u16,
    f32,
) -> Option<std::sync::Arc<vector::Outline>> = vector::OutlineCache::get_or_extract;
const _: fn(&vector::OutlineCache) -> usize = vector::OutlineCache::len;
const _: fn(u64, u16, f32) -> vector::OutlineKey = vector::OutlineKey::new;
const _: fn() -> vector::GlyphTransform = vector::GlyphTransform::identity;
const _: fn(&vector::GlyphTransform, &glyph_contour::GlyphContour) -> glyph_contour::PlacedContour =
    vector::GlyphTransform::place_contour;
const _: fn(&vector::Outline) -> ([f32; 2], [f32; 2]) = vector::Outline::local_bbox;
const _: fn(&vector::Outline) -> &[Vec<[f32; 2]>] = vector::Outline::subpaths;
const _: fn(&vector::Outline) -> vector::FillRule = vector::Outline::winding;
const _: [vector::FillRule; 2] = [vector::FillRule::NonZero, vector::FillRule::EvenOdd];

pub fn touch_runtime_smoke_contract() {
    formula::touch_formula_smoke_contract();

    let formula_layout = types::TextFormulaLayoutParams::default();
    let params = types::TextRenderParams {
        text: "render-next smoke".to_string(),
        text_color: [255, 255, 255, 255],
        font_name: "render-next-smoke".to_string(),
        font_size_px: 24.0,
        line_spacing_px: 28.0,
        line_spacing_percent: 100.0,
        kerning_mode: types::KerningMode::Auto,
        kerning_px: 0.0,
        kerning_percent: 0.0,
        glyph_height_percent: 100.0,
        glyph_width_percent: 100.0,
        width_px: 128,
        align: types::HorizontalAlign::CENTER,
        selected_face_index: 0,
        force_bold: false,
        force_italic: false,
        faux_bold: None,
        faux_italic_slant_deg: None,
        uppercase_text: false,
        trim_extra_spaces: true,
        replace_ellipsis_with_dots: true,
        force_remove_ellipsis_glyph: false,
        hanging_punctuation: 0.0,
        new_line_after_sentence: false,
        enable_inline_style_tags: true,
        text_wrap_mode: types::TextWrapMode::WholeWords,
        text_shape: types::TextShape::Free,
        shape_min_width_percent: 100.0,
        shape_variant: 5,
        compare_shape_with: None,
        allow_moderate_trees: false,
        text_line_mode: types::TextLineMode::Horizontal,
        vertical_line_direction: types::VerticalLineDirection::RightToLeft,
        text_layout_mode: types::TextLayoutMode::Normal,
        formula_layout: formula_layout.clone(),
        drawn_lines_layout: types::TextDrawnLinesLayoutParams::default(),
        vector_lines_layout: types::TextVectorLinesLayoutParams::default(),
        effects_json: String::new(),
        anti_aliasing: types::AntiAliasingMode::Strong,
        global_rotation_deg: 0.0,
        line_placement_percent: 0.0,
        line_placement_reference: types::LinePlacementReference::GlyphHeight,
        raster_transform: None,
        extra_info: types::RenderExtraInfoRequest::default(),
    };

    let image = match pipeline::smoke_render_text_to_image(&params) {
        Ok(image) => image,
        Err(error) => {
            panic!("render_next smoke contract failed to build placeholder image: {error}")
        }
    };

    std::hint::black_box((
        &params.text,
        params.text_color,
        &params.font_name,
        params.font_size_px,
        params.line_spacing_px,
        params.line_spacing_percent,
        params.kerning_mode,
        params.kerning_px,
        params.kerning_percent,
        params.glyph_height_percent,
        params.glyph_width_percent,
        params.width_px,
        params.align,
        params.selected_face_index,
        params.force_bold,
        params.force_italic,
        &params.faux_bold,
        params.faux_italic_slant_deg,
        params.uppercase_text,
        params.trim_extra_spaces,
        params.replace_ellipsis_with_dots,
        params.force_remove_ellipsis_glyph,
        params.hanging_punctuation,
        params.new_line_after_sentence,
        params.enable_inline_style_tags,
        params.text_wrap_mode,
        params.text_shape,
        params.shape_min_width_percent,
        &params.compare_shape_with,
        params.allow_moderate_trees,
        params.text_line_mode,
        params.vertical_line_direction,
        params.text_layout_mode,
        &params.formula_layout,
        &params.drawn_lines_layout,
        &params.vector_lines_layout,
        &params.effects_json,
        params.anti_aliasing,
        params.global_rotation_deg,
        params.line_placement_percent,
        params.extra_info,
    ));
    std::hint::black_box((image.width, image.height, &image.rgba, &image.warnings));
    std::hint::black_box((image.extra.mean_center, image.extra.median_center));
    std::hint::black_box((
        image.font_fallbacks.is_empty(),
        image.font_fallbacks.fallbacks.len(),
        image.font_fallbacks.missing.len(),
    ));
    std::hint::black_box([
        types::RenderExtraInfoRequest::default(),
        types::RenderExtraInfoRequest {
            mean_center: true,
            median_center: true,
        },
    ]);
    std::hint::black_box((
        &formula_layout.x_expr,
        &formula_layout.y_expr,
        &formula_layout.rotation_expr,
        formula_layout.use_tangent_rotation,
        formula_layout.t_start,
        formula_layout.t_end,
        formula_layout.offset_x_px,
        formula_layout.offset_y_px,
        formula_layout.scale_x,
        formula_layout.scale_y,
        formula_layout.normal_offset_px,
        formula_layout.letter_spacing_mul,
        formula_layout.letter_spacing_px,
        formula_layout.vars,
        types::TEXT_FORMULA_USER_VAR_COUNT,
    ));
    std::hint::black_box([
        types::HorizontalAlign::LEFT,
        types::HorizontalAlign::CENTER,
        types::HorizontalAlign::RIGHT,
        types::HorizontalAlign::JUSTIFY,
    ]);
    std::hint::black_box([
        types::KerningMode::Fixed,
        types::KerningMode::Auto,
        types::KerningMode::Optical,
    ]);
    std::hint::black_box([
        types::TextShape::Free,
        types::TextShape::Rectangle,
        types::TextShape::Oval,
        types::TextShape::Hexagon,
        types::TextShape::SoftPeak,
    ]);
    std::hint::black_box([
        types::TextWrapMode::None,
        types::TextWrapMode::WholeWords,
        types::TextWrapMode::Minimal,
        types::TextWrapMode::Moderate,
        types::TextWrapMode::Aggressive,
    ]);
    std::hint::black_box([
        types::TextLineMode::Horizontal,
        types::TextLineMode::Vertical,
    ]);
    std::hint::black_box([
        types::VerticalLineDirection::LeftToRight,
        types::VerticalLineDirection::RightToLeft,
    ]);
    std::hint::black_box([
        types::TextLayoutMode::Normal,
        types::TextLayoutMode::Formula,
        types::TextLayoutMode::Shape,
        types::TextLayoutMode::CustomRasterLines,
        types::TextLayoutMode::CustomVectorLines,
    ]);
    std::hint::black_box([
        types::AntiAliasingMode::None,
        types::AntiAliasingMode::Sharp,
        types::AntiAliasingMode::Crisp,
        types::AntiAliasingMode::Strong,
        types::AntiAliasingMode::Smooth,
    ]);
    std::hint::black_box((
        &params.drawn_lines_layout.image_path,
        params.drawn_lines_layout.use_tangent_rotation,
        params.drawn_lines_layout.static_rotation_rad,
        params.drawn_lines_layout.normal_offset_px,
        params.drawn_lines_layout.letter_spacing_mul,
        params.drawn_lines_layout.letter_spacing_px,
        params.drawn_lines_layout.color_tolerance,
        params.drawn_lines_layout.continuation_alpha,
        params.drawn_lines_layout.start_alpha,
    ));
    std::hint::black_box((
        params.vector_lines_layout.width_px,
        params.vector_lines_layout.height_px,
        params.vector_lines_layout.use_tangent_rotation,
        params.vector_lines_layout.static_rotation_rad,
        params.vector_lines_layout.normal_offset_px,
        params.vector_lines_layout.letter_spacing_mul,
        params.vector_lines_layout.letter_spacing_px,
        &params.vector_lines_layout.lines,
    ));
}

#[cfg(test)]
mod tests {
    use super::{
        pipeline::smoke_render_text_to_image,
        touch_runtime_smoke_contract,
        types::{
            AntiAliasingMode, HorizontalAlign, KerningMode, TextDrawnLinesLayoutParams,
            TextFormulaLayoutParams, TextLayoutMode, TextLineMode, TextRenderParams, TextShape,
            TextVectorLinesLayoutParams, TextWrapMode, VerticalLineDirection,
        },
    };

    #[test]
    fn smoke_pipeline_returns_transparent_placeholder_image() {
        touch_runtime_smoke_contract();

        let params = TextRenderParams {
            text: "Smoke".to_string(),
            text_color: [255, 255, 255, 255],
            font_name: "test-font".to_string(),
            font_size_px: 42.0,
            line_spacing_px: 0.0,
            line_spacing_percent: 100.0,
            kerning_mode: KerningMode::Auto,
            kerning_px: 0.0,
            kerning_percent: 0.0,
            glyph_height_percent: 100.0,
            glyph_width_percent: 100.0,
            width_px: 320,
            align: HorizontalAlign::CENTER,
            selected_face_index: 0,
            force_bold: false,
            force_italic: false,
            faux_bold: None,
            faux_italic_slant_deg: None,
            uppercase_text: false,
            trim_extra_spaces: true,
            replace_ellipsis_with_dots: true,
            force_remove_ellipsis_glyph: false,
            hanging_punctuation: 0.0,
            new_line_after_sentence: false,
            enable_inline_style_tags: true,
            text_wrap_mode: TextWrapMode::WholeWords,
            text_shape: TextShape::Free,
            shape_min_width_percent: 100.0,
            shape_variant: 5,
            compare_shape_with: None,
            allow_moderate_trees: false,
            text_line_mode: TextLineMode::Horizontal,
            vertical_line_direction: VerticalLineDirection::RightToLeft,
            text_layout_mode: TextLayoutMode::Normal,
            formula_layout: TextFormulaLayoutParams::default(),
            drawn_lines_layout: TextDrawnLinesLayoutParams::default(),
            vector_lines_layout: TextVectorLinesLayoutParams::default(),
            effects_json: String::new(),
            anti_aliasing: AntiAliasingMode::Strong,
            global_rotation_deg: 0.0,
            line_placement_percent: 0.0,
            line_placement_reference: crate::types::LinePlacementReference::GlyphHeight,
            raster_transform: None,
            extra_info: crate::types::RenderExtraInfoRequest::default(),
        };

        let image = match smoke_render_text_to_image(&params) {
            Ok(image) => image,
            Err(error) => {
                panic!("smoke placeholder pipeline should produce an image, got error: {error}")
            }
        };

        assert_eq!(image.width, 320);
        assert!(image.height >= 1);
        let expected_rgba_len = usize::try_from(image.width).ok().and_then(|width_usize| {
            usize::try_from(image.height)
                .ok()
                .map(|height_usize| width_usize.saturating_mul(height_usize).saturating_mul(4))
        });
        assert_eq!(image.rgba.len(), expected_rgba_len.unwrap_or(0));
        assert!(
            image
                .warnings
                .iter()
                .any(|warning| warning.contains("placeholder")),
            "smoke pipeline should mark the output as placeholder"
        );
    }
}
