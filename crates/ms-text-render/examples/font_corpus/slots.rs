/*
File: crates/ms-text-render/examples/font_corpus/slots.rs

Purpose:
The seeded parameter generator and the eight slot kinds every font subject gets (three
variants each), so every font meets every kind in both languages: plain Russian and English (`s1`, `s2`), a text shape (`s3`),
vertical columns (`s4`), the formula layout over the typing panel's six shape templates
(`s5`), «Кастомный: векторные линии» (`s6`), inline tags + faux styles + tracking + user
kerning pairs (`s7`) and the fallback probe with effects, rotation or mesh warp (`s8`).

Key items:
- `Rng`: in-harness SplitMix64; every case gets its own stream (`seed` ^ FNV-1a of the
  case id), so a case's parameters never depend on how many cases precede it. Random
  floats sit on power-of-two grids, exact in `f32` and in the manifest JSON.
- `neutral` / `common`: the panel defaults and the randomization all slots share.
- `slot_cases`: the eight cases of one subject.

Notes:
Never opens `fonts/fonts_data.db`: the two user kerning tables in it are copied below as
literals (`DB_KERNING`).
*/

use serde_json::json;

use crate::spec::{
    AntiAliasingSpec, CaseSpec, FauxBoldSpec, FormulaSpec, KernPairSpec, KerningModeSpec, LayoutModeSpec, LineModeSpec,
    MeshSpec, ParamsSpec, PlacementReferenceSpec, ShapeSpec, SubjectSpec, VectorLineSpec, VectorLinesSpec,
    VerticalDirectionSpec, WrapModeSpec,
};
use crate::texts;

/// One user kerning pair: `(left, right, thousandths of an em)`.
type DbPair = (char, char, f32);

/// The user's custom kerning tables from `fonts/fonts_data.db` (read once, read-only, with the
/// sqlite3 CLI), keyed by PostScript name: `(left, right, thousandths of an em)`.
const DB_KERNING: &[(&str, &[DbPair])] = &[
    ("PastryChefCyrillic-Script", &[('?', '.', -92.0)]),
    ("kCCAskForMercy-Regular", &[('?', '.', -170.0), ('у', ',', -119.0), ('г', 'д', -129.0), ('т', '.', -195.0)]),
];

/// Russian text that contains every pair of `DB_KERNING` (`?.`, `у,`, `гд`, `т.`), appended
/// to the slot-7 text of a font that has a database table so the overrides really fire.
const DB_KERNING_TEXT: &str = "Как же так?. Ну, ну у, вот тут. Где-где?.";


/// SplitMix64: tiny, fully specified, identical on every platform.
pub(crate) struct Rng(u64);

impl Rng {
    /// The stream of one case: `seed` mixed with the FNV-1a hash of `case_id`.
    pub(crate) fn for_case(seed: u64, case_id: &str) -> Self {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in case_id.bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        Self(seed ^ hash)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform index in `0..len` (`len > 0`; modulo bias is irrelevant here).
    fn index(&mut self, len: usize) -> usize {
        let len_u64 = u64::try_from(len.max(1)).unwrap_or(u64::MAX);
        usize::try_from(self.next_u64() % len_u64).unwrap_or(0)
    }

    /// Integer in `lo..=hi`.
    pub(crate) fn int(&mut self, lo: u32, hi: u32) -> u32 {
        let span = u64::from(hi.saturating_sub(lo)) + 1;
        lo + u32::try_from(self.next_u64() % span).unwrap_or(0)
    }

    /// `true` with probability `percent` / 100.
    fn chance(&mut self, percent: u64) -> bool {
        self.next_u64() % 100 < percent
    }

    /// A value in `lo..=hi` on the grid `lo + k * step`. Steps are powers of two, so every
    /// value is exact in `f32` and round-trips through the manifest JSON unchanged.
    fn grid(&mut self, lo: f32, hi: f32, step: f32) -> f32 {
        let mut k: u16 = 0;
        let mut value = lo;
        let mut values = Vec::new();
        while value <= hi && k < u16::MAX {
            values.push(value);
            k += 1;
            value = lo + f32::from(k) * step;
        }
        values.get(self.index(values.len())).copied().unwrap_or(lo)
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.index(items.len())]
    }
}

/// Text language of a case.
#[derive(Clone, Copy)]
pub(crate) enum Lang {
    Ru,
    En,
}

impl Lang {
    pub(crate) fn tag(self) -> &'static str {
        match self {
            Lang::Ru => "ru",
            Lang::En => "en",
        }
    }

    fn phrases(self) -> &'static [&'static str] {
        match self {
            Lang::Ru => texts::RU_PHRASES,
            Lang::En => texts::EN_PHRASES,
        }
    }

    fn paragraphs(self) -> &'static [&'static str] {
        match self {
            Lang::Ru => texts::RU_PARAGRAPHS,
            Lang::En => texts::EN_PARAGRAPHS,
        }
    }

    pub(crate) fn coin(rng: &mut Rng) -> Self {
        if rng.chance(50) { Lang::Ru } else { Lang::En }
    }
}

/// `count` phrases of `lang` joined by `separator`.
pub(crate) fn phrases(rng: &mut Rng, lang: Lang, count: u32, separator: &str) -> String {
    (0..count).map(|_| *rng.pick(lang.phrases())).collect::<Vec<_>>().join(separator)
}

/// Bubble text: one to three phrases, or a paragraph.
fn bubble_text(rng: &mut Rng, lang: Lang) -> String {
    if rng.chance(45) {
        (*rng.pick(lang.paragraphs())).to_string()
    } else {
        let count = rng.int(1, 3);
        phrases(rng, lang, count, " ")
    }
}

/// A random opaque colour, mostly dark ink.
fn ink(rng: &mut Rng) -> [u8; 4] {
    let channel = |rng: &mut Rng, hi: u32| u8::try_from(rng.int(0, hi)).unwrap_or(0);
    if rng.chance(75) {
        [channel(rng, 70), channel(rng, 70), channel(rng, 70), 255]
    } else {
        [channel(rng, 255), channel(rng, 255), channel(rng, 255), 255]
    }
}

/// The neutral parameters every case starts from (the panel defaults).
pub(crate) fn neutral(text: String) -> ParamsSpec {
    ParamsSpec {
        text,
        text_color: [10, 10, 10, 255],
        font_size_px: 48.0,
        line_spacing_px: 0.0,
        line_spacing_percent: 20.0,
        kerning_mode: KerningModeSpec::Auto,
        kerning_px: 0.0,
        kerning_percent: 0.0,
        glyph_height_percent: 100.0,
        glyph_width_percent: 100.0,
        width_px: 500,
        align_bias: 0.0,
        align_justify: false,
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
        enable_inline_style_tags: false,
        text_wrap_mode: WrapModeSpec::WholeWords,
        text_shape: ShapeSpec::Free,
        shape_min_width_percent: 55.0,
        shape_variant: 5,
        allow_moderate_trees: false,
        text_line_mode: LineModeSpec::Horizontal,
        vertical_line_direction: VerticalDirectionSpec::RightToLeft,
        text_layout_mode: LayoutModeSpec::Normal,
        formula: None,
        raster_lines_image: None,
        vector_lines: None,
        effects_json: String::new(),
        anti_aliasing: AntiAliasingSpec::Strong,
        global_rotation_deg: 0.0,
        line_placement_percent: 0.0,
        line_placement_reference: PlacementReferenceSpec::GlyphHeight,
        mesh_warp: None,
        extra_mean_center: false,
        extra_median_center: false,
    }
}

/// The randomization every slot shares: colour, size, spacing, kerning, glyph scale, box,
/// alignment, text preparation and anti-aliasing.
pub(crate) fn common(rng: &mut Rng, text: String, max_size: f32) -> ParamsSpec {
    let mut params = neutral(text);
    params.text_color = ink(rng);
    params.font_size_px = rng.grid(20.0, max_size, 0.5);
    if rng.chance(50) {
        params.line_spacing_px = rng.grid(-10.0, 30.0, 0.5);
        params.line_spacing_percent = 0.0;
    } else {
        params.line_spacing_px = 0.0;
        params.line_spacing_percent = rng.grid(-20.0, 80.0, 0.5);
    }
    params.kerning_mode = *rng.pick(&[KerningModeSpec::Auto, KerningModeSpec::Auto, KerningModeSpec::Fixed, KerningModeSpec::Optical]);
    if rng.chance(40) {
        if rng.chance(50) {
            params.kerning_px = rng.grid(-4.0, 10.0, 0.25);
        } else {
            params.kerning_percent = rng.grid(-10.0, 20.0, 0.5);
        }
    }
    if rng.chance(30) {
        params.glyph_height_percent = rng.grid(70.0, 140.0, 0.5);
        params.glyph_width_percent = rng.grid(70.0, 140.0, 0.5);
    }
    params.width_px = rng.int(160, 900);
    params.align_bias = rng.grid(-1.0, 1.0, 0.25);
    params.align_justify = rng.chance(20);
    params.uppercase_text = rng.chance(15);
    params.trim_extra_spaces = rng.chance(85);
    params.replace_ellipsis_with_dots = rng.chance(50);
    params.force_remove_ellipsis_glyph = params.replace_ellipsis_with_dots && rng.chance(30);
    params.hanging_punctuation = *rng.pick(&[0.0, 0.0, 0.25, 0.5, 1.0]);
    params.new_line_after_sentence = rng.chance(20);
    params.anti_aliasing = *rng.pick(&[
        AntiAliasingSpec::None,
        AntiAliasingSpec::Sharp,
        AntiAliasingSpec::Crisp,
        AntiAliasingSpec::Strong,
        AntiAliasingSpec::Strong,
        AntiAliasingSpec::Smooth,
    ]);
    params
}

/// Any wrap mode; `None` only with short text (one unwrapped paragraph would be enormous).
fn wrap_mode(rng: &mut Rng, short_text: bool) -> WrapModeSpec {
    let modes: &[WrapModeSpec] = if short_text {
        &[WrapModeSpec::None, WrapModeSpec::WholeWords, WrapModeSpec::Minimal, WrapModeSpec::Moderate, WrapModeSpec::Aggressive]
    } else {
        &[WrapModeSpec::WholeWords, WrapModeSpec::Minimal, WrapModeSpec::Moderate, WrapModeSpec::Aggressive]
    };
    *rng.pick(modes)
}

/// Slots 1 and 2: plain horizontal layout of `lang` text.
fn slot_normal(rng: &mut Rng, lang: Lang) -> ParamsSpec {
    let short = rng.chance(35);
    let text = if short {
        let count = rng.int(1, 3);
        phrases(rng, lang, count, " ")
    } else {
        (*rng.pick(lang.paragraphs())).to_string()
    };
    let mut params = common(rng, text, 64.0);
    params.text_wrap_mode = wrap_mode(rng, short);
    params
}

/// Slot 3: a text shape other than `Free`, justified or biased.
fn slot_shape(rng: &mut Rng, lang: Lang) -> ParamsSpec {
    let text = (*rng.pick(lang.paragraphs())).to_string();
    let mut params = common(rng, text, 56.0);
    params.text_shape = *rng.pick(&[ShapeSpec::Rectangle, ShapeSpec::Oval, ShapeSpec::Hexagon, ShapeSpec::SoftPeak]);
    params.shape_variant = u8::try_from(rng.int(1, 9)).unwrap_or(5);
    params.shape_min_width_percent = rng.grid(30.0, 90.0, 1.0);
    params.allow_moderate_trees = rng.chance(50);
    params.text_wrap_mode = wrap_mode(rng, false);
    params.align_justify = rng.chance(50);
    params.width_px = rng.int(320, 900);
    params
}

/// Slot 4: vertical Russian columns.
fn slot_vertical(rng: &mut Rng) -> ParamsSpec {
    let count = rng.int(1, 2);
    let text = phrases(rng, Lang::Ru, count, "\n");
    let mut params = common(rng, text, 72.0);
    params.text_line_mode = LineModeSpec::Vertical;
    params.vertical_line_direction = if rng.chance(50) { VerticalDirectionSpec::RightToLeft } else { VerticalDirectionSpec::LeftToRight };
    params.uppercase_text = rng.chance(60);
    params.width_px = rng.int(200, 700);
    params
}

/// Slot 5: the formula layout over one of the six shape templates of the typing panel.
fn slot_formula(rng: &mut Rng, lang: Lang) -> ParamsSpec {
    let count = rng.int(1, 2);
    let text = phrases(rng, lang, count, " ");
    let mut params = common(rng, text, 56.0);
    params.text_layout_mode = LayoutModeSpec::Formula;
    params.width_px = rng.int(400, 900);
    let mut vars = [0.0_f32; ms_text_render::types::TEXT_FORMULA_USER_VAR_COUNT];
    let (template, x_expr, y_expr) = match rng.index(6) {
        0 => {
            vars[0] = rng.grid(300.0, 900.0, 1.0);
            vars[1] = rng.grid(-200.0, 200.0, 1.0);
            vars[2] = rng.grid(0.5, 2.0, 0.125);
            ("arc", "a * (t - 0.5)", "b * sin(pi * c * t)")
        }
        1 => {
            vars[0] = rng.grid(120.0, 350.0, 1.0);
            vars[1] = rng.grid(120.0, 350.0, 1.0);
            ("circle", "a * cos(tau * t)", "b * sin(tau * t)")
        }
        2 => {
            vars[0] = rng.grid(150.0, 350.0, 1.0);
            vars[1] = rng.grid(150.0, 350.0, 1.0);
            vars[2] = rng.grid(1.0, 3.0, 0.25);
            vars[3] = rng.grid(0.25, 0.75, 0.0625);
            ("spiral", "(a * (d + (1 - d) * t)) * cos(tau * c * t)", "(b * (d + (1 - d) * t)) * sin(tau * c * t)")
        }
        3 => {
            vars[0] = rng.grid(150.0, 350.0, 1.0);
            vars[1] = rng.grid(150.0, 350.0, 1.0);
            vars[2] = rng.grid(3.0, 8.0, 1.0);
            (
                "polygon",
                "a * cos(tau * t) * cos(pi / c) / cos(atan2(sin(c * tau * t), cos(c * tau * t)) / c)",
                "b * sin(tau * t) * cos(pi / c) / cos(atan2(sin(c * tau * t), cos(c * tau * t)) / c)",
            )
        }
        4 => {
            vars[0] = rng.grid(300.0, 900.0, 1.0);
            vars[1] = rng.grid(-150.0, 150.0, 1.0);
            vars[2] = rng.grid(1.0, 6.0, 0.5);
            ("zigzag", "a * (t - 0.5)", "b * (2 / pi) * asin(sin(pi * c * t))")
        }
        _ => {
            vars[0] = rng.grid(300.0, 900.0, 1.0);
            vars[1] = rng.grid(-150.0, 150.0, 1.0);
            vars[2] = rng.grid(0.5, 3.0, 0.25);
            ("s_curve", "a * (t - 0.5)", "b * sin(pi * c * (t - 0.5))")
        }
    };
    // Rough path length per template (lower bounds), so the text fits the path instead of
    // piling up: the case should exercise the layout, not its overflow.
    let path_len = match template {
        "circle" | "polygon" => std::f32::consts::PI * (vars[0] + vars[1]) * 0.9,
        "spiral" => std::f32::consts::PI * (vars[0] + vars[1]) * vars[2] * (1.0 + vars[3]) * 0.5,
        _ => vars[0],
    };
    params.font_size_px = fitted_size(path_len, &params.text);
    params.new_line_after_sentence = false;
    params.formula = Some(FormulaSpec {
        template: template.to_string(),
        x_expr: x_expr.to_string(),
        y_expr: y_expr.to_string(),
        rotation_expr: "0".to_string(),
        use_tangent_rotation: rng.chance(80),
        t_start: 0.0,
        t_end: 1.0,
        offset_x_px: 0.0,
        offset_y_px: 0.0,
        scale_x: 1.0,
        scale_y: 1.0,
        normal_offset_px: rng.grid(-10.0, 10.0, 0.5),
        letter_spacing_mul: rng.grid(0.75, 1.5, 0.125),
        letter_spacing_px: rng.grid(-2.0, 6.0, 0.5),
        vars,
    });
    params.line_placement_percent = rng.grid(-100.0, 100.0, 5.0);
    params.line_placement_reference = if rng.chance(50) { PlacementReferenceSpec::GlyphHeight } else { PlacementReferenceSpec::LineBox };
    params
}

/// Font size (on the 0.5 px grid, 16..=64) at which `text` roughly fills `path_len` px,
/// assuming an average advance of 0.6 em.
fn fitted_size(path_len: f32, text: &str) -> f32 {
    let chars = rng_frame(u32::try_from(text.chars().count()).unwrap_or(u32::MAX)).max(1.0);
    ((path_len / (chars * 0.6)).clamp(16.0, 64.0) * 2.0).floor() / 2.0
}

/// Length of a polyline in px.
fn polyline_length(points: &[[f32; 2]]) -> f32 {
    points.windows(2).map(|pair| (pair[1][0] - pair[0][0]).hypot(pair[1][1] - pair[0][1])).sum()
}

/// Slot 6: «Кастомный: векторные линии» — one to three polylines in a random frame, as the
/// layout editor would produce them (editor defaults for the layout-level fields).
fn slot_vector_lines(rng: &mut Rng, lang: Lang) -> ParamsSpec {
    let line_count = rng.int(1, 3);
    let text = phrases(rng, lang, line_count, "\n");
    let mut params = common(rng, text, 56.0);
    params.text_layout_mode = LayoutModeSpec::CustomVectorLines;
    let width = rng.int(300, 1000);
    let height = rng.int(200, 700);
    let width_f = rng_frame(width);
    let height_f = rng_frame(height);
    let lines: Vec<VectorLineSpec> = (0..line_count)
        .map(|_| {
            let point_count = rng.int(2, 8);
            let monotone = rng.chance(75);
            let points = (0..point_count)
                .map(|index| {
                    let x = if monotone {
                        // Evenly spread columns with jitter: a readable left-to-right path.
                        let column = width_f / rng_frame(point_count);
                        (rng_frame(index) * column + rng.grid(0.0, 1.0, 0.0625) * column).min(width_f)
                    } else {
                        rng.grid(0.0, 1.0, 0.0625) * width_f
                    };
                    let y = rng.grid(0.0, 1.0, 0.0625) * height_f;
                    [x, y]
                })
                .collect();
            VectorLineSpec {
                points,
                corner_smoothing_px: rng.grid(0.0, 64.0, 1.0),
                right_to_left: rng.chance(25),
                minimum_previous_distance: rng.chance(50),
                flip_text: rng.chance(20),
            }
        })
        .collect();
    // Fit the size to the shortest line for its share of the text (one phrase per line).
    params.font_size_px = lines
        .iter()
        .zip(params.text.split('\n'))
        .map(|(line, text)| fitted_size(polyline_length(&line.points), text))
        .fold(64.0_f32, f32::min);
    params.new_line_after_sentence = false;
    params.vector_lines = Some(VectorLinesSpec {
        width_px: width,
        height_px: height,
        use_tangent_rotation: true,
        static_rotation_rad: 0.0,
        normal_offset_px: 0.0,
        letter_spacing_mul: 1.0,
        letter_spacing_px: 0.0,
        lines,
    });
    // The layout editor sets the render width to the frame width.
    params.width_px = width;
    params.line_placement_percent = rng.grid(-100.0, 100.0, 5.0);
    params.line_placement_reference = if rng.chance(50) { PlacementReferenceSpec::GlyphHeight } else { PlacementReferenceSpec::LineBox };
    params
}

/// A frame dimension as `f32`: frame sizes and point counts are below 2^16, so the `u16`
/// route is exact (`saturating` keeps a malformed value finite instead of panicking).
pub(crate) fn rng_frame(value: u32) -> f32 {
    f32::from(u16::try_from(value).unwrap_or(u16::MAX))
}

/// One random inline tag pair around a word.
fn inline_tag(rng: &mut Rng) -> (String, &'static str) {
    match rng.index(10) {
        0 => ("<b>".to_string(), "</b>"),
        1 => ("<i>".to_string(), "</i>"),
        2 => {
            let thicken = rng.grid(-3.0, 15.0, 0.5);
            let corners = if rng.chance(50) { "sharp" } else { "round" };
            let counters = if rng.chance(50) { "out" } else { "both" };
            let expand = rng.grid(0.0, 20.0, 0.5);
            (format!("<b={thicken},{corners},{counters},{expand}>"), "</b>")
        }
        3 => (format!("<i={}>", rng.grid(-20.0, 30.0, 0.5)), "</i>"),
        4 => {
            let [r, g, b, _] = ink(rng);
            (format!("<color=#{r:02X}{g:02X}{b:02X}>"), "</color>")
        }
        5 => (format!("<size={}>", rng.grid(14.0, 110.0, 0.5)), "</size>"),
        6 => (format!("<kerning={}>", rng.grid(-4.0, 12.0, 0.25)), "</kerning>"),
        7 => (format!("<stretching={}%,{}%>", rng.grid(60.0, 160.0, 1.0), rng.grid(60.0, 160.0, 1.0)), "</stretching>"),
        8 => (format!("<offset={},{}>", rng.grid(-8.0, 8.0, 0.5), rng.grid(-12.0, 12.0, 0.5)), "</offset>"),
        _ => ("<nobr>".to_string(), "</nobr>"),
    }
}

/// Slot 7: inline style tags, faux bold / italic, tracking, a kerning mode and user kerning
/// pairs (the database tables for the two fonts that have one, pairs of adjacent characters
/// of the text otherwise).
fn slot_inline(rng: &mut Rng, lang: Lang, postscript_name: Option<&str>) -> (ParamsSpec, Vec<KernPairSpec>, Lang) {
    let db_pairs = DB_KERNING.iter().find(|(name, _)| Some(*name) == postscript_name).map(|(_, pairs)| *pairs);
    // A font with a database table is tested in Russian, where its pairs occur.
    let lang = if db_pairs.is_some() { Lang::Ru } else { lang };
    let mut plain = bubble_text(rng, lang);
    if db_pairs.is_some() {
        plain = format!("{plain} {DB_KERNING_TEXT}");
    }
    let mut tagged = String::new();
    for (index, word) in plain.split(' ').enumerate() {
        if index > 0 {
            tagged.push(if rng.chance(8) { '\n' } else { ' ' });
        }
        if rng.chance(30) {
            let (open, close) = inline_tag(rng);
            tagged.push_str(&open);
            tagged.push_str(word);
            tagged.push_str(close);
        } else {
            tagged.push_str(word);
        }
        if rng.chance(4) {
            tagged.push_str("<br>");
        }
    }
    if rng.chance(20) {
        let align = *rng.pick(&["left", "center", "right", "justify"]);
        tagged = format!("<align={align}>{tagged}</align>");
    }
    let mut params = common(rng, tagged, 60.0);
    params.enable_inline_style_tags = true;
    params.text_wrap_mode = wrap_mode(rng, false);
    if rng.chance(55) {
        params.force_bold = true;
        // 1 in 4 bold cases asks for the REAL bold face (`faux_bold: None`).
        if rng.chance(75) {
            params.faux_bold = Some(FauxBoldSpec {
                thicken_percent: rng.grid(-5.0, 25.0, 0.5),
                expand_percent: rng.grid(0.0, 50.0, 0.5),
                sharp_corners: rng.chance(50),
                outward_only: rng.chance(50),
            });
        }
    }
    if rng.chance(45) {
        params.force_italic = true;
        if rng.chance(75) {
            params.faux_italic_slant_deg = Some(rng.grid(-45.0, 45.0, 0.5));
        }
    }
    if params.kerning_px == 0.0 && params.kerning_percent == 0.0 {
        params.kerning_px = rng.grid(-3.0, 8.0, 0.25);
    }
    let pairs = match db_pairs {
        Some(pairs) => pairs.iter().map(|&(left, right, em)| KernPairSpec { left, right, em }).collect(),
        None => {
            let chars: Vec<char> = plain.chars().collect();
            let candidates: Vec<(char, char)> = chars
                .windows(2)
                .filter_map(|pair| match pair {
                    [left, right] if !left.is_whitespace() && !right.is_whitespace() => Some((*left, *right)),
                    _ => None,
                })
                .collect();
            let mut picked: Vec<KernPairSpec> = Vec::new();
            for _ in 0..rng.int(3, 6) {
                if candidates.is_empty() {
                    break;
                }
                let (left, right) = *rng.pick(&candidates);
                if picked.iter().all(|pair| (pair.left, pair.right) != (left, right)) {
                    picked.push(KernPairSpec { left, right, em: rng.grid(-150.0, 80.0, 1.0) });
                }
            }
            picked
        }
    };
    (params, pairs, lang)
}

/// One random post-effect (or the `text_shake` preprocess) as a JSON object.
fn effect(rng: &mut Rng) -> serde_json::Value {
    let color = |rng: &mut Rng| {
        let [r, g, b, _] = ink(rng);
        json!([r, g, b, rng.int(120, 255)])
    };
    match rng.index(11) {
        0 => json!({"effect": "stroke", "width": rng.grid(1.0, 8.0, 0.5), "color": color(rng)}),
        1 => json!({"effect": "shadow", "offset_x": rng.int(0, 24), "offset_y": rng.int(0, 24), "blur": rng.int(0, 10), "color": color(rng), "opacity": rng.int(30, 100)}),
        2 => json!({"effect": "glow_v2", "radius": rng.grid(2.0, 24.0, 0.5), "color": color(rng)}),
        3 => json!({"effect": "gradient2", "color1": color(rng), "color2": color(rng), "angle_deg": rng.grid(-180.0, 180.0, 1.0)}),
        4 => json!({"effect": "blur", "radius": rng.grid(0.5, 3.0, 0.25)}),
        5 => json!({"effect": "soft_glow", "radius": rng.int(2, 20), "color": color(rng)}),
        6 => json!({"effect": "motion_blur", "angle_deg": rng.grid(-90.0, 90.0, 1.0), "distance": rng.grid(2.0, 20.0, 0.5)}),
        7 => json!({"effect": "dry_media", "strength": rng.grid(0.25, 1.0, 0.0625), "seed": rng.int(1, 100_000)}),
        8 => json!({"effect": "interference", "seed": rng.int(1, 100_000), "amount": rng.grid(0.125, 1.0, 0.0625)}),
        9 => json!({"effect": "shake", "steps": rng.int(2, 12), "angle_deg": rng.grid(-90.0, 90.0, 1.0), "up": rng.grid(0.0, 12.0, 0.5), "down": rng.grid(0.0, 12.0, 0.5)}),
        _ => json!({"effect": "text_shake", "stage": "preprocess", "spread_x": rng.grid(0.0, 6.0, 0.5), "spread_y": rng.grid(0.0, 6.0, 0.5), "seed": rng.int(1, 100_000)}),
    }
}

/// Slot 8: the fallback probe text plus zero to three effects, a rotation or a mesh warp,
/// and the extra-info request.
fn slot_fallback_effects(rng: &mut Rng, lang: Lang) -> ParamsSpec {
    let count = rng.int(1, 2);
    let text = format!("{}\n{}", texts::FALLBACK_PROBE, phrases(rng, lang, count, " "));
    let mut params = common(rng, text, 64.0);
    params.text_wrap_mode = wrap_mode(rng, false);
    let effects: Vec<serde_json::Value> = (0..rng.int(0, 3)).map(|_| effect(rng)).collect();
    if !effects.is_empty() {
        params.effects_json = serde_json::Value::Array(effects).to_string();
    }
    if rng.chance(40) {
        params.global_rotation_deg = rng.grid(-30.0, 30.0, 0.5);
    }
    if rng.chance(35) {
        let cols = usize::try_from(rng.int(3, 5)).unwrap_or(3);
        let rows = usize::try_from(rng.int(3, 5)).unwrap_or(3);
        let mut points_norm = Vec::with_capacity(cols * rows);
        for row in 0..rows {
            for col in 0..cols {
                let identity = |index: usize, count: usize| rng_frame(u32::try_from(index).unwrap_or(0)) / rng_frame(u32::try_from(count - 1).unwrap_or(1));
                points_norm.push([
                    identity(col, cols) + rng.grid(-0.0625, 0.0625, 0.015_625),
                    identity(row, rows) + rng.grid(-0.0625, 0.0625, 0.015_625),
                ]);
            }
        }
        params.mesh_warp = Some(MeshSpec { cols, rows, src_width_px: 0.0, src_height_px: 0.0, points_norm });
    }
    params.extra_mean_center = rng.chance(30);
    params.extra_median_center = rng.chance(30);
    params
}

/// Variants of every slot per subject. Variant 1 of a slot with a free language is Russian,
/// variant 2 English, variant 3 a coin flip, so every subject meets every kind in both.
const VARIANTS: u32 = 3;

/// The slot cases of one subject: eight kinds x [`VARIANTS`], ids `<subject>__<slot>__v<n>`.
pub(crate) fn slot_cases(seed: u64, subject: &SubjectSpec) -> Vec<CaseSpec> {
    const SLOTS: [&str; 8] = [
        "s1_normal_ru",
        "s2_normal_en",
        "s3_shape",
        "s4_vertical",
        "s5_formula",
        "s6_vector_lines",
        "s7_inline_kerning",
        "s8_fallback_effects",
    ];
    let mut cases = Vec::with_capacity(SLOTS.len() * 3);
    for slot in SLOTS {
        for variant in 1..=VARIANTS {
            let id = format!("{}__{slot}__v{variant}", subject.id);
            let mut rng = Rng::for_case(seed, &id);
            let coin = Lang::coin(&mut rng);
            let free = match variant {
                1 => Lang::Ru,
                2 => Lang::En,
                _ => coin,
            };
            let (params, custom_kerning, lang) = match slot {
                "s1_normal_ru" => (slot_normal(&mut rng, Lang::Ru), Vec::new(), Lang::Ru),
                "s2_normal_en" => (slot_normal(&mut rng, Lang::En), Vec::new(), Lang::En),
                "s3_shape" => (slot_shape(&mut rng, free), Vec::new(), free),
                "s4_vertical" => (slot_vertical(&mut rng), Vec::new(), Lang::Ru),
                "s5_formula" => (slot_formula(&mut rng, free), Vec::new(), free),
                "s6_vector_lines" => (slot_vector_lines(&mut rng, free), Vec::new(), free),
                "s7_inline_kerning" => slot_inline(&mut rng, free, subject.postscript_name.as_deref()),
                _ => (slot_fallback_effects(&mut rng, free), Vec::new(), free),
            };
            cases.push(CaseSpec {
                id,
                group: subject.id.clone(),
                slot: slot.to_string(),
                subject: subject.id.clone(),
                language: lang.tag().to_string(),
                custom_kerning,
                params,
            });
        }
    }
    cases
}

#[cfg(test)]
mod tests {
    use super::Rng;

    #[test]
    fn case_streams_are_reproducible_and_distinct() {
        let mut first = Rng::for_case(7, "a__s1");
        let mut again = Rng::for_case(7, "a__s1");
        let mut other = Rng::for_case(7, "a__s2");
        let a: Vec<u64> = (0..4).map(|_| first.next_u64()).collect();
        let b: Vec<u64> = (0..4).map(|_| again.next_u64()).collect();
        let c: Vec<u64> = (0..4).map(|_| other.next_u64()).collect();
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn grid_values_stay_on_the_grid_and_in_range() {
        let mut rng = Rng::for_case(1, "grid");
        for _ in 0..200 {
            let value = rng.grid(-10.0, 20.0, 0.25);
            assert!((-10.0..=20.0).contains(&value));
            assert_eq!((value * 4.0).fract(), 0.0);
        }
    }
}
