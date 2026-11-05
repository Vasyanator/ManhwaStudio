/*
File: crates/ms-text-render/examples/font_corpus/spec.rs

Purpose:
The corpus manifest format: the serde mirror of `TextRenderParams` (`ParamsSpec`) and of
the font subjects, plus the one conversion from the mirror to the renderer's real types.

Why a mirror:
The renderer's types derive no serde, and the manifest must survive a dependency upgrade
byte for byte. The mirror is owned by this harness, so a renderer-side change of the types
touches only `ParamsSpec::to_render_params`, never a recorded manifest.

Key items:
- `Manifest`, `SubjectSpec`, `SubjectKind`, `CaseSpec`, `KernPairSpec`.
- `ParamsSpec` + its sub-specs (`FormulaSpec`, `VectorLinesSpec`, `MeshSpec`, ...) and the
  enum mirrors with exhaustive `From` conversions.
- `CaseResult`: what a render run records per case next to its PNG (read back by compare).
*/

use std::path::Path;

use ms_text_render::types::{
    AntiAliasingMode, FauxBoldParams, HorizontalAlign, KerningMode, LinePlacementReference, RenderExtraInfoRequest,
    TEXT_FORMULA_USER_VAR_COUNT, TextDrawnLinesLayoutParams, TextFormulaLayoutParams, TextLayoutMode, TextLineMode,
    TextRenderParams, TextShape, TextVectorLine, TextVectorLineDistanceMode, TextVectorLineTextDirection,
    TextVectorLinesLayoutParams, TextVectorPoint, TextWrapMode, VectorMeshWarp, VerticalLineDirection,
};
use serde::{Deserialize, Serialize};

/// Version of the manifest layout and of the case grid. A run refuses a manifest of another
/// version instead of silently rendering something else.
pub const HARNESS_VERSION: u32 = 1;

/// Working name every case references its main font by; each case renders with a one-font
/// `FontContentSet` under this name.
pub const CORPUS_FONT_NAME: &str = "corpus-font";

/// The whole frozen corpus definition (`<corpus>/manifest.json`).
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Must equal [`HARNESS_VERSION`].
    pub harness_version: u32,
    /// Seed the case parameters were drawn from (informational once generated).
    pub seed: u64,
    /// Repository-relative directory of the bundled stack at generation time.
    pub ui_stack_root: String,
    /// Every font a case may draw with.
    pub subjects: Vec<SubjectSpec>,
    /// Every case, in render order within its group.
    pub cases: Vec<CaseSpec>,
}

/// Where a subject's bytes come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubjectKind {
    /// A file under the repository's `fonts/` (tracked or not), read with `std::fs::read`.
    RepoFile,
    /// A `fonts/ui` file served through `ms_fonts::bytes` (the resident `'static` path the
    /// renderer treats specially).
    UiResident,
    /// A `fonts/ui` file read with `std::fs::read`, i.e. as an ordinary caller font.
    UiFile,
    /// A hybrid custom font compiled once at `generate`; `path` is corpus-relative.
    Hybrid,
    /// A tracked test fixture of this crate (repository-relative path).
    Fixture,
}

/// One font of the corpus.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubjectSpec {
    /// Stable ASCII id; also the case-id prefix and, for slot subjects, the group name.
    pub id: String,
    /// Source of the bytes.
    pub kind: SubjectKind,
    /// Repository-relative path, or corpus-relative for [`SubjectKind::Hybrid`].
    pub path: String,
    /// SHA-256 of the bytes at generation; a run skips the subject's cases on a mismatch.
    pub sha256: String,
    /// Byte length at generation.
    pub size_bytes: u64,
    /// PostScript name read from the face (metadata only, never used to resolve).
    pub postscript_name: Option<String>,
    /// Family name read from the face (metadata only).
    pub family: Option<String>,
    /// Canonical recipe JSON of a hybrid (metadata; the frozen bytes are what renders).
    pub recipe: Option<serde_json::Value>,
    /// Repository-relative source paths of a hybrid, in recipe order.
    pub hybrid_sources: Vec<String>,
}

/// One user-authored kerning override `(left, right)` in thousandths of an em.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KernPairSpec {
    pub left: char,
    pub right: char,
    pub em: f32,
}

/// One render case.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaseSpec {
    /// Unique, filesystem-safe id (`<subject>__<slot>`); names the PNG and JSON of a run.
    pub id: String,
    /// Child-process group the case renders in (fixed case order inside a group).
    pub group: String,
    /// Slot kind (`s1_normal_ru`, ..., `x_rtl`), the compare report's grouping key.
    pub slot: String,
    /// Id of the subject the case draws with.
    pub subject: String,
    /// Typesetting-language tag (`ms_text_util::language::TextLanguage::from_tag`), set
    /// process-wide right before the case renders.
    pub language: String,
    /// Custom kerning table carried on the case's `FontContent` (empty = none).
    pub custom_kerning: Vec<KernPairSpec>,
    /// The render parameters.
    pub params: ParamsSpec,
}

/// Serde mirror of `KerningMode`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KerningModeSpec {
    Fixed,
    Auto,
    Optical,
}

impl From<KerningModeSpec> for KerningMode {
    fn from(value: KerningModeSpec) -> Self {
        match value {
            KerningModeSpec::Fixed => KerningMode::Fixed,
            KerningModeSpec::Auto => KerningMode::Auto,
            KerningModeSpec::Optical => KerningMode::Optical,
        }
    }
}

/// Serde mirror of `TextWrapMode`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WrapModeSpec {
    None,
    WholeWords,
    Minimal,
    Moderate,
    Aggressive,
}

impl From<WrapModeSpec> for TextWrapMode {
    fn from(value: WrapModeSpec) -> Self {
        match value {
            WrapModeSpec::None => TextWrapMode::None,
            WrapModeSpec::WholeWords => TextWrapMode::WholeWords,
            WrapModeSpec::Minimal => TextWrapMode::Minimal,
            WrapModeSpec::Moderate => TextWrapMode::Moderate,
            WrapModeSpec::Aggressive => TextWrapMode::Aggressive,
        }
    }
}

/// Serde mirror of `TextShape`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShapeSpec {
    Free,
    Rectangle,
    Oval,
    Hexagon,
    SoftPeak,
}

impl From<ShapeSpec> for TextShape {
    fn from(value: ShapeSpec) -> Self {
        match value {
            ShapeSpec::Free => TextShape::Free,
            ShapeSpec::Rectangle => TextShape::Rectangle,
            ShapeSpec::Oval => TextShape::Oval,
            ShapeSpec::Hexagon => TextShape::Hexagon,
            ShapeSpec::SoftPeak => TextShape::SoftPeak,
        }
    }
}

/// Serde mirror of `AntiAliasingMode`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AntiAliasingSpec {
    None,
    Sharp,
    Crisp,
    Strong,
    Smooth,
}

impl From<AntiAliasingSpec> for AntiAliasingMode {
    fn from(value: AntiAliasingSpec) -> Self {
        match value {
            AntiAliasingSpec::None => AntiAliasingMode::None,
            AntiAliasingSpec::Sharp => AntiAliasingMode::Sharp,
            AntiAliasingSpec::Crisp => AntiAliasingMode::Crisp,
            AntiAliasingSpec::Strong => AntiAliasingMode::Strong,
            AntiAliasingSpec::Smooth => AntiAliasingMode::Smooth,
        }
    }
}

/// Serde mirror of `TextLineMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineModeSpec {
    Horizontal,
    Vertical,
}

impl From<LineModeSpec> for TextLineMode {
    fn from(value: LineModeSpec) -> Self {
        match value {
            LineModeSpec::Horizontal => TextLineMode::Horizontal,
            LineModeSpec::Vertical => TextLineMode::Vertical,
        }
    }
}

/// Serde mirror of `VerticalLineDirection`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerticalDirectionSpec {
    LeftToRight,
    RightToLeft,
}

impl From<VerticalDirectionSpec> for VerticalLineDirection {
    fn from(value: VerticalDirectionSpec) -> Self {
        match value {
            VerticalDirectionSpec::LeftToRight => VerticalLineDirection::LeftToRight,
            VerticalDirectionSpec::RightToLeft => VerticalLineDirection::RightToLeft,
        }
    }
}

/// Serde mirror of `TextLayoutMode`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutModeSpec {
    Normal,
    Formula,
    Shape,
    CustomRasterLines,
    CustomVectorLines,
}

impl From<LayoutModeSpec> for TextLayoutMode {
    fn from(value: LayoutModeSpec) -> Self {
        match value {
            LayoutModeSpec::Normal => TextLayoutMode::Normal,
            LayoutModeSpec::Formula => TextLayoutMode::Formula,
            LayoutModeSpec::Shape => TextLayoutMode::Shape,
            LayoutModeSpec::CustomRasterLines => TextLayoutMode::CustomRasterLines,
            LayoutModeSpec::CustomVectorLines => TextLayoutMode::CustomVectorLines,
        }
    }
}

/// Serde mirror of `LinePlacementReference`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlacementReferenceSpec {
    GlyphHeight,
    LineBox,
}

impl From<PlacementReferenceSpec> for LinePlacementReference {
    fn from(value: PlacementReferenceSpec) -> Self {
        match value {
            PlacementReferenceSpec::GlyphHeight => LinePlacementReference::GlyphHeight,
            PlacementReferenceSpec::LineBox => LinePlacementReference::LineBox,
        }
    }
}

/// Serde mirror of `FauxBoldParams`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FauxBoldSpec {
    pub thicken_percent: f32,
    pub expand_percent: f32,
    pub sharp_corners: bool,
    pub outward_only: bool,
}

/// Serde mirror of `TextFormulaLayoutParams`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FormulaSpec {
    /// Name of the template the expressions came from (metadata).
    pub template: String,
    pub x_expr: String,
    pub y_expr: String,
    pub rotation_expr: String,
    pub use_tangent_rotation: bool,
    pub t_start: f32,
    pub t_end: f32,
    pub offset_x_px: f32,
    pub offset_y_px: f32,
    pub scale_x: f32,
    pub scale_y: f32,
    pub normal_offset_px: f32,
    pub letter_spacing_mul: f32,
    pub letter_spacing_px: f32,
    pub vars: [f32; TEXT_FORMULA_USER_VAR_COUNT],
}

/// Serde mirror of one `TextVectorLine`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VectorLineSpec {
    /// Polyline points `[x, y]` in frame pixels.
    pub points: Vec<[f32; 2]>,
    pub corner_smoothing_px: f32,
    /// `true` = right-to-left text direction along the line.
    pub right_to_left: bool,
    /// `true` = `MinimumPreviousDistance`, `false` = `ByLineLength`.
    pub minimum_previous_distance: bool,
    pub flip_text: bool,
}

/// Serde mirror of `TextVectorLinesLayoutParams`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VectorLinesSpec {
    pub width_px: u32,
    pub height_px: u32,
    pub use_tangent_rotation: bool,
    pub static_rotation_rad: f32,
    pub normal_offset_px: f32,
    pub letter_spacing_mul: f32,
    pub letter_spacing_px: f32,
    pub lines: Vec<VectorLineSpec>,
}

/// Serde mirror of `VectorMeshWarp`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeshSpec {
    pub cols: usize,
    pub rows: usize,
    pub src_width_px: f32,
    pub src_height_px: f32,
    pub points_norm: Vec<[f32; 2]>,
}

/// Serde mirror of `TextRenderParams` (minus `font_name`, which is always
/// [`CORPUS_FONT_NAME`], `selected_face_index` = 0 and `compare_shape_with` = `None`, as the
/// typing codec always sends).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParamsSpec {
    pub text: String,
    pub text_color: [u8; 4],
    pub font_size_px: f32,
    pub line_spacing_px: f32,
    pub line_spacing_percent: f32,
    pub kerning_mode: KerningModeSpec,
    pub kerning_px: f32,
    pub kerning_percent: f32,
    pub glyph_height_percent: f32,
    pub glyph_width_percent: f32,
    pub width_px: u32,
    pub align_bias: f32,
    pub align_justify: bool,
    pub force_bold: bool,
    pub force_italic: bool,
    pub faux_bold: Option<FauxBoldSpec>,
    pub faux_italic_slant_deg: Option<f32>,
    pub uppercase_text: bool,
    pub trim_extra_spaces: bool,
    pub replace_ellipsis_with_dots: bool,
    pub force_remove_ellipsis_glyph: bool,
    pub hanging_punctuation: f32,
    pub new_line_after_sentence: bool,
    pub enable_inline_style_tags: bool,
    pub text_wrap_mode: WrapModeSpec,
    pub text_shape: ShapeSpec,
    pub shape_min_width_percent: f32,
    pub shape_variant: u8,
    pub allow_moderate_trees: bool,
    pub text_line_mode: LineModeSpec,
    pub vertical_line_direction: VerticalDirectionSpec,
    pub text_layout_mode: LayoutModeSpec,
    pub formula: Option<FormulaSpec>,
    /// Corpus-relative layout image of `CustomRasterLines` (written once by `generate`).
    pub raster_lines_image: Option<String>,
    pub vector_lines: Option<VectorLinesSpec>,
    pub effects_json: String,
    pub anti_aliasing: AntiAliasingSpec,
    pub global_rotation_deg: f32,
    pub line_placement_percent: f32,
    pub line_placement_reference: PlacementReferenceSpec,
    pub mesh_warp: Option<MeshSpec>,
    pub extra_mean_center: bool,
    pub extra_median_center: bool,
}

impl ParamsSpec {
    /// Builds the renderer's parameters. `corpus` resolves `raster_lines_image`.
    #[must_use]
    pub fn to_render_params(&self, corpus: &Path) -> TextRenderParams {
        let formula_layout = self.formula.as_ref().map_or_else(TextFormulaLayoutParams::default, |formula| {
            TextFormulaLayoutParams {
                x_expr: formula.x_expr.clone(),
                y_expr: formula.y_expr.clone(),
                rotation_expr: formula.rotation_expr.clone(),
                use_tangent_rotation: formula.use_tangent_rotation,
                t_start: formula.t_start,
                t_end: formula.t_end,
                offset_x_px: formula.offset_x_px,
                offset_y_px: formula.offset_y_px,
                scale_x: formula.scale_x,
                scale_y: formula.scale_y,
                normal_offset_px: formula.normal_offset_px,
                letter_spacing_mul: formula.letter_spacing_mul,
                letter_spacing_px: formula.letter_spacing_px,
                vars: formula.vars,
            }
        });
        let drawn_lines_layout = TextDrawnLinesLayoutParams {
            image_path: self.raster_lines_image.as_ref().map(|relative| corpus.join(relative)),
            ..TextDrawnLinesLayoutParams::default()
        };
        let vector_lines_layout = self.vector_lines.as_ref().map_or_else(TextVectorLinesLayoutParams::default, |layout| {
            TextVectorLinesLayoutParams {
                width_px: layout.width_px,
                height_px: layout.height_px,
                use_tangent_rotation: layout.use_tangent_rotation,
                static_rotation_rad: layout.static_rotation_rad,
                normal_offset_px: layout.normal_offset_px,
                letter_spacing_mul: layout.letter_spacing_mul,
                letter_spacing_px: layout.letter_spacing_px,
                lines: layout
                    .lines
                    .iter()
                    .map(|line| TextVectorLine {
                        points: line.points.iter().map(|&[x, y]| TextVectorPoint { x, y }).collect(),
                        corner_smoothing_px: line.corner_smoothing_px,
                        text_direction: if line.right_to_left {
                            TextVectorLineTextDirection::RightToLeft
                        } else {
                            TextVectorLineTextDirection::LeftToRight
                        },
                        distance_mode: if line.minimum_previous_distance {
                            TextVectorLineDistanceMode::MinimumPreviousDistance
                        } else {
                            TextVectorLineDistanceMode::ByLineLength
                        },
                        flip_text: line.flip_text,
                    })
                    .collect(),
            }
        });
        TextRenderParams {
            text: self.text.clone(),
            text_color: self.text_color,
            font_name: CORPUS_FONT_NAME.to_string(),
            font_size_px: self.font_size_px,
            line_spacing_px: self.line_spacing_px,
            line_spacing_percent: self.line_spacing_percent,
            kerning_mode: self.kerning_mode.into(),
            kerning_px: self.kerning_px,
            kerning_percent: self.kerning_percent,
            glyph_height_percent: self.glyph_height_percent,
            glyph_width_percent: self.glyph_width_percent,
            width_px: self.width_px,
            align: HorizontalAlign { bias: self.align_bias, justify: self.align_justify },
            selected_face_index: 0,
            force_bold: self.force_bold,
            force_italic: self.force_italic,
            faux_bold: self.faux_bold.map(|faux| FauxBoldParams {
                thicken_percent: faux.thicken_percent,
                expand_percent: faux.expand_percent,
                sharp_corners: faux.sharp_corners,
                outward_only: faux.outward_only,
            }),
            faux_italic_slant_deg: self.faux_italic_slant_deg,
            uppercase_text: self.uppercase_text,
            trim_extra_spaces: self.trim_extra_spaces,
            replace_ellipsis_with_dots: self.replace_ellipsis_with_dots,
            force_remove_ellipsis_glyph: self.force_remove_ellipsis_glyph,
            hanging_punctuation: self.hanging_punctuation,
            new_line_after_sentence: self.new_line_after_sentence,
            enable_inline_style_tags: self.enable_inline_style_tags,
            text_wrap_mode: self.text_wrap_mode.into(),
            text_shape: self.text_shape.into(),
            shape_min_width_percent: self.shape_min_width_percent,
            shape_variant: self.shape_variant,
            compare_shape_with: None,
            allow_moderate_trees: self.allow_moderate_trees,
            text_line_mode: self.text_line_mode.into(),
            vertical_line_direction: self.vertical_line_direction.into(),
            text_layout_mode: self.text_layout_mode.into(),
            formula_layout,
            drawn_lines_layout,
            vector_lines_layout,
            effects_json: self.effects_json.clone(),
            anti_aliasing: self.anti_aliasing.into(),
            global_rotation_deg: self.global_rotation_deg,
            line_placement_percent: self.line_placement_percent,
            line_placement_reference: self.line_placement_reference.into(),
            raster_transform: self.mesh_warp.as_ref().map(|mesh| VectorMeshWarp {
                cols: mesh.cols,
                rows: mesh.rows,
                src_width_px: mesh.src_width_px,
                src_height_px: mesh.src_height_px,
                points_norm: mesh.points_norm.clone(),
            }),
            extra_info: RenderExtraInfoRequest { mean_center: self.extra_mean_center, median_center: self.extra_median_center },
        }
    }
}

/// Outcome of one case in one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseStatus {
    /// Rendered; the PNG exists.
    Ok,
    /// The renderer (or the PNG write) returned an error; no PNG.
    Error,
    /// Not rendered: the subject's bytes differ from the manifest (or cannot be read).
    Skipped,
}

/// One fallback fact of a render (`FontFallbackUse`), chars as one string.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FallbackSpec {
    pub family: String,
    pub chars: String,
}

/// What a run records per case (`<run>/cases/<id>.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaseResult {
    pub id: String,
    pub status: CaseStatus,
    /// Error or skip reason.
    pub message: Option<String>,
    pub width: u32,
    pub height: u32,
    pub content_origin: [u32; 2],
    pub warnings: Vec<String>,
    pub fallbacks: Vec<FallbackSpec>,
    /// Characters nothing could draw (tofu).
    pub missing: String,
    pub mean_center: Option<[f32; 2]>,
    pub median_center: Option<[f32; 2]>,
    /// Wall time of the render call (informational; never compared).
    pub render_ms: f64,
}
