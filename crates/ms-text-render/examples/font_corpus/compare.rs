/*
File: crates/ms-text-render/examples/font_corpus/compare.rs

Purpose:
The `compare` subcommand: compares two runs of one corpus on DECODED pixels (never file
bytes, since an `image`/`png` update may re-encode identically-rendered pixels
differently) and writes `<corpus>/compare/<runA>__<runB>/`:
- `summary.md`: counts (identical / changed / metadata-only / failed / skipped / missing),
  per slot kind and per font, the most changed cases, failures;
- `cases.json`: per-case metrics;
- `changed/`: ONE review image per changed case, panels OLD (runA) | NEW (runB) | DIFF,
  named so the most changed sort first; unchanged cases are never copied there;
- `index.html`: a gallery of `changed/`.

Key items:
- `CaseCompare`: per-case metrics (dimensions, content origin, max channel delta, % pixels
  changed / over 32, mean alpha delta, ink bounding box, ink band count, fallback /
  warning / missing-glyph changes).
- `pixel_metrics`, `review_image`, `write_summary`, `write_index`.

Notes:
Two images of different size are compared top-left aligned on the larger canvas; pixels
outside one image count as transparent there.
*/

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use image::{Rgba, RgbaImage};
use ms_text_render::types::{
    AntiAliasingMode, HorizontalAlign, KerningMode, LinePlacementReference, RenderExtraInfoRequest, TextDrawnLinesLayoutParams,
    TextFormulaLayoutParams, TextLayoutMode, TextLineMode, TextRenderParams, TextShape, TextVectorLinesLayoutParams, TextWrapMode,
    VerticalLineDirection,
};
use ms_text_render::{FontContent, FontContentSet, font_content_id, render_text_to_image};
use serde::Serialize;

use crate::spec::{CaseResult, CaseStatus, Manifest};
use crate::{CorpusPaths, load_manifest, read_json, write_json};

/// Panel caption colours: OLD blue, NEW orange, DIFF dark grey.
const OLD_STRIP: [u8; 4] = [40, 90, 190, 255];
const NEW_STRIP: [u8; 4] = [210, 110, 20, 255];
const DIFF_STRIP: [u8; 4] = [60, 60, 60, 255];
/// Height of the caption strip above each panel, and the gap between panels.
const STRIP_HEIGHT: u32 = 30;
const GAP: u32 = 10;
/// Rows of the "most changed" table in `summary.md`.
const TOP_N: usize = 40;

/// Comparison verdict of one case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
enum Verdict {
    Identical,
    Changed,
    /// Pixels identical, but the fallback / warning / missing-glyph report differs.
    MetadataOnly,
    /// Either run returned an error for the case.
    Failed,
    Skipped,
    /// A run has no result for the case (child crashed or the run is incomplete).
    Missing,
}

impl Verdict {
    fn label(self) -> &'static str {
        match self {
            Verdict::Identical => "identical",
            Verdict::Changed => "changed",
            Verdict::MetadataOnly => "metadata_only",
            Verdict::Failed => "failed",
            Verdict::Skipped => "skipped",
            Verdict::Missing => "missing",
        }
    }

    const ALL: [Verdict; 6] = [Verdict::Identical, Verdict::Changed, Verdict::MetadataOnly, Verdict::Failed, Verdict::Skipped, Verdict::Missing];
}

/// Per-case metrics written to `cases.json`.
#[derive(Debug, Default, Serialize)]
struct PixelMetrics {
    max_channel_delta: u8,
    pct_pixels_changed: f64,
    pct_pixels_over_32: f64,
    mean_alpha_delta: f64,
}

#[derive(Debug, Serialize)]
struct CaseCompare {
    id: String,
    subject: String,
    slot: String,
    verdict: Verdict,
    status_a: Option<CaseStatus>,
    status_b: Option<CaseStatus>,
    message_a: Option<String>,
    message_b: Option<String>,
    size_a: [u32; 2],
    size_b: [u32; 2],
    origin_a: [u32; 2],
    origin_b: [u32; 2],
    pixels: Option<PixelMetrics>,
    ink_bbox_a: Option<[u32; 4]>,
    ink_bbox_b: Option<[u32; 4]>,
    ink_bands_a: usize,
    ink_bands_b: usize,
    fallback_changed: bool,
    missing_changed: bool,
    warnings_changed: bool,
    review_image: Option<String>,
}

/// Pixel of `image` at `(x, y)`, transparent outside it.
fn pixel_or_clear(image: &RgbaImage, x: u32, y: u32) -> [u8; 4] {
    if x < image.width() && y < image.height() { image.get_pixel(x, y).0 } else { [0, 0, 0, 0] }
}

/// `count / total` in percent (`0` for an empty canvas).
fn percent(count: u64, total: u64) -> f64 {
    if total == 0 {
        return 0.0;
    }
    // Pixel counts stay far below 2^52, so the conversions to f64 are exact.
    count as f64 / total as f64 * 100.0
}

/// Per-pixel delta (max over channels) on the common top-left aligned canvas, plus the
/// heat value of every canvas pixel (row-major, `width * height`).
fn pixel_metrics(a: &RgbaImage, b: &RgbaImage) -> (PixelMetrics, Vec<u8>, u32, u32) {
    let width = a.width().max(b.width());
    let height = a.height().max(b.height());
    let mut heat = Vec::with_capacity(usize::try_from(u64::from(width) * u64::from(height)).unwrap_or(0));
    let mut metrics = PixelMetrics::default();
    let (mut changed, mut over, mut alpha_sum) = (0_u64, 0_u64, 0_u64);
    for y in 0..height {
        for x in 0..width {
            let (pa, pb) = (pixel_or_clear(a, x, y), pixel_or_clear(b, x, y));
            let delta = pa.iter().zip(pb).map(|(left, right)| left.abs_diff(right)).max().unwrap_or(0);
            metrics.max_channel_delta = metrics.max_channel_delta.max(delta);
            changed += u64::from(delta > 0);
            over += u64::from(delta > 32);
            alpha_sum += u64::from(pa[3].abs_diff(pb[3]));
            heat.push(delta);
        }
    }
    let total = u64::from(width) * u64::from(height);
    metrics.pct_pixels_changed = percent(changed, total);
    metrics.pct_pixels_over_32 = percent(over, total);
    metrics.mean_alpha_delta = if total == 0 { 0.0 } else { alpha_sum as f64 / total as f64 };
    (metrics, heat, width, height)
}

/// Bounding box `[min_x, min_y, max_x, max_y]` of pixels with alpha > 0.
fn ink_bbox(image: &RgbaImage) -> Option<[u32; 4]> {
    let mut bbox: Option<[u32; 4]> = None;
    for (x, y, pixel) in image.enumerate_pixels() {
        if pixel.0[3] > 0 {
            bbox = Some(match bbox {
                None => [x, y, x, y],
                Some([x0, y0, x1, y1]) => [x0.min(x), y0.min(y), x1.max(x), y1.max(y)],
            });
        }
    }
    bbox
}

/// Number of ink bands: runs of rows (or columns for `vertical`) holding any ink — a line
/// structure proxy (a re-wrap changes it).
fn ink_bands(image: &RgbaImage, vertical: bool) -> usize {
    let (outer, inner) = if vertical { (image.width(), image.height()) } else { (image.height(), image.width()) };
    let mut bands = 0;
    let mut inside = false;
    for line in 0..outer {
        let inked = (0..inner).any(|step| {
            let (x, y) = if vertical { (line, step) } else { (step, line) };
            image.get_pixel(x, y).0[3] > 0
        });
        if inked && !inside {
            bands += 1;
        }
        inside = inked;
    }
    bands
}

/// Light checkerboard so white, black and transparent text are all visible.
fn checker(x: u32, y: u32) -> [u8; 3] {
    if (x / 8 + y / 8).is_multiple_of(2) { [232, 232, 232] } else { [200, 200, 200] }
}

/// Source-over of `pixel` onto the opaque `base`.
fn over(base: [u8; 3], pixel: [u8; 4]) -> Rgba<u8> {
    let alpha = u16::from(pixel[3]);
    let mix = |src: u8, dst: u8| u8::try_from((u16::from(src) * alpha + u16::from(dst) * (255 - alpha)) / 255).unwrap_or(u8::MAX);
    Rgba([mix(pixel[0], base[0]), mix(pixel[1], base[1]), mix(pixel[2], base[2]), 255])
}

/// Captions drawn with the bundled Noto Sans through the renderer itself.
struct Captioner {
    fonts: Option<FontContentSet>,
}

impl Captioner {
    fn new(paths: &CorpusPaths) -> Self {
        let path = paths.repo.join("fonts/ui/core/00-NotoSans-Regular.ttf");
        let fonts = match std::fs::read(&path) {
            Ok(bytes) => Some(FontContentSet::new(vec![FontContent {
                name: "caption".to_string(),
                original_name: "caption".to_string(),
                content_id: font_content_id(&bytes),
                data: Arc::new(bytes),
                face_index: 0,
                custom_kerning: None,
            }])),
            Err(err) => {
                eprintln!("compare: captions disabled, cannot read {}: {err}", path.display());
                None
            }
        };
        Self { fonts }
    }

    /// Draws `text` in white into `canvas` at `(x, y)` (best effort; strips stay without
    /// text when the caption cannot render).
    fn draw(&self, canvas: &mut RgbaImage, text: &str, x: u32, y: u32) {
        let Some(fonts) = &self.fonts else { return };
        let params = TextRenderParams {
            text: text.to_string(),
            text_color: [255, 255, 255, 255],
            font_name: "caption".to_string(),
            font_size_px: 17.0,
            line_spacing_px: 0.0,
            line_spacing_percent: 0.0,
            kerning_mode: KerningMode::Auto,
            kerning_px: 0.0,
            kerning_percent: 0.0,
            glyph_height_percent: 100.0,
            glyph_width_percent: 100.0,
            width_px: 4000,
            align: HorizontalAlign::LEFT,
            selected_face_index: 0,
            force_bold: false,
            force_italic: false,
            faux_bold: None,
            faux_italic_slant_deg: None,
            uppercase_text: false,
            trim_extra_spaces: false,
            replace_ellipsis_with_dots: false,
            force_remove_ellipsis_glyph: false,
            hanging_punctuation: 0.0,
            new_line_after_sentence: false,
            enable_inline_style_tags: false,
            text_wrap_mode: TextWrapMode::None,
            text_shape: TextShape::Free,
            shape_min_width_percent: 55.0,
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
            line_placement_reference: LinePlacementReference::GlyphHeight,
            raster_transform: None,
            extra_info: RenderExtraInfoRequest::default(),
        };
        let Ok(label) = render_text_to_image(&params, fonts, None) else { return };
        for (index, pixel) in label.rgba.as_chunks::<4>().0.iter().enumerate() {
            let Ok(index) = u32::try_from(index) else { break };
            let (px, py) = (x + index % label.width.max(1), y + index / label.width.max(1));
            if px < canvas.width() && py < canvas.height() && pixel[3] > 0 {
                let base = canvas.get_pixel(px, py).0;
                canvas.put_pixel(px, py, over([base[0], base[1], base[2]], *pixel));
            }
        }
    }
}

/// The review image: OLD | NEW | DIFF, each panel the common canvas size (same scale),
/// under a coloured caption strip.
fn review_image(a: &RgbaImage, b: &RgbaImage, heat: &[u8], width: u32, height: u32, captions: [&str; 3], captioner: &Captioner) -> RgbaImage {
    let panel_w = width.max(160);
    let total_w = GAP + 3 * (panel_w + GAP);
    let total_h = GAP + STRIP_HEIGHT + height + GAP;
    let mut canvas = RgbaImage::from_pixel(total_w, total_h, Rgba([255, 255, 255, 255]));
    for (panel, strip) in [OLD_STRIP, NEW_STRIP, DIFF_STRIP].into_iter().enumerate() {
        let left = GAP + u32::try_from(panel).unwrap_or(0) * (panel_w + GAP);
        for y in GAP..GAP + STRIP_HEIGHT {
            for x in left..left + panel_w {
                canvas.put_pixel(x, y, Rgba(strip));
            }
        }
        captioner.draw(&mut canvas, captions[panel], left + 6, GAP + 4);
        for y in 0..height {
            for x in 0..width {
                let base = checker(x, y);
                let pixel = match panel {
                    0 => over(base, pixel_or_clear(a, x, y)),
                    1 => over(base, pixel_or_clear(b, x, y)),
                    _ => {
                        let delta = heat[usize::try_from(u64::from(y) * u64::from(width) + u64::from(x)).unwrap_or(0)];
                        if delta == 0 { Rgba([45, 45, 45, 255]) } else { Rgba([255, delta, 0, 255]) }
                    }
                };
                canvas.put_pixel(left + x, GAP + STRIP_HEIGHT + y, pixel);
            }
        }
    }
    canvas
}

/// Decodes a run's PNG of `id`.
fn load_png(run_dir: &Path, id: &str) -> Result<RgbaImage, String> {
    let path = run_dir.join("cases").join(format!("{id}.png"));
    image::open(&path).map(|image| image.to_rgba8()).map_err(|err| format!("cannot decode {}: {err}", path.display()))
}

/// Runs `compare`.
///
/// # Errors
/// Missing manifest or run directories, or an output that cannot be written.
pub fn run(paths: &CorpusPaths, run_a: &str, run_b: &str) -> Result<(), String> {
    let manifest = load_manifest(paths)?;
    let (dir_a, dir_b) = (paths.run_dir(run_a), paths.run_dir(run_b));
    for dir in [&dir_a, &dir_b] {
        if !dir.is_dir() {
            return Err(format!("run directory {} does not exist", dir.display()));
        }
    }
    let out = paths.corpus.join("compare").join(format!("{run_a}__{run_b}"));
    if out.exists() {
        // Our own previous report of the same pair: replaced as a whole so no stale review
        // image survives.
        std::fs::remove_dir_all(&out).map_err(|err| format!("cannot replace {}: {err}", out.display()))?;
    }
    let changed_dir = out.join("changed");
    std::fs::create_dir_all(&changed_dir).map_err(|err| format!("cannot create {}: {err}", changed_dir.display()))?;
    let captioner = Captioner::new(paths);

    let mut compares = Vec::with_capacity(manifest.cases.len());
    let mut pending_reviews: Vec<(usize, RgbaImage)> = Vec::new();
    for case in &manifest.cases {
        let result_a: Option<CaseResult> = read_json(&dir_a.join("cases").join(format!("{}.json", case.id))).ok();
        let result_b: Option<CaseResult> = read_json(&dir_b.join("cases").join(format!("{}.json", case.id))).ok();
        let mut compare = CaseCompare {
            id: case.id.clone(),
            subject: case.subject.clone(),
            slot: case.slot.clone(),
            verdict: Verdict::Missing,
            status_a: result_a.as_ref().map(|result| result.status),
            status_b: result_b.as_ref().map(|result| result.status),
            message_a: result_a.as_ref().and_then(|result| result.message.clone()),
            message_b: result_b.as_ref().and_then(|result| result.message.clone()),
            size_a: result_a.as_ref().map_or([0, 0], |result| [result.width, result.height]),
            size_b: result_b.as_ref().map_or([0, 0], |result| [result.width, result.height]),
            origin_a: result_a.as_ref().map_or([0, 0], |result| result.content_origin),
            origin_b: result_b.as_ref().map_or([0, 0], |result| result.content_origin),
            pixels: None,
            ink_bbox_a: None,
            ink_bbox_b: None,
            ink_bands_a: 0,
            ink_bands_b: 0,
            fallback_changed: false,
            missing_changed: false,
            warnings_changed: false,
            review_image: None,
        };
        if let (Some(a), Some(b)) = (&result_a, &result_b) {
            compare.fallback_changed = a.fallbacks != b.fallbacks;
            compare.missing_changed = a.missing != b.missing;
            compare.warnings_changed = a.warnings != b.warnings;
            compare.verdict = match (a.status, b.status) {
                (CaseStatus::Skipped, _) | (_, CaseStatus::Skipped) => Verdict::Skipped,
                (CaseStatus::Error, _) | (_, CaseStatus::Error) => Verdict::Failed,
                (CaseStatus::Ok, CaseStatus::Ok) => match (load_png(&dir_a, &case.id), load_png(&dir_b, &case.id)) {
                    (Ok(image_a), Ok(image_b)) => {
                        let (metrics, heat, width, height) = pixel_metrics(&image_a, &image_b);
                        let vertical = case.params.text_line_mode == crate::spec::LineModeSpec::Vertical;
                        compare.ink_bbox_a = ink_bbox(&image_a);
                        compare.ink_bbox_b = ink_bbox(&image_b);
                        compare.ink_bands_a = ink_bands(&image_a, vertical);
                        compare.ink_bands_b = ink_bands(&image_b, vertical);
                        let pixels_equal = image_a.dimensions() == image_b.dimensions() && image_a.as_raw() == image_b.as_raw() && a.content_origin == b.content_origin;
                        let verdict = if !pixels_equal {
                            let captions = [format!("OLD  {run_a}"), format!("NEW  {run_b}"), "DIFF".to_string()];
                            let review = review_image(&image_a, &image_b, &heat, width, height, [&captions[0], &captions[1], &captions[2]], &captioner);
                            pending_reviews.push((compares.len(), review));
                            Verdict::Changed
                        } else if compare.fallback_changed || compare.missing_changed || compare.warnings_changed {
                            Verdict::MetadataOnly
                        } else {
                            Verdict::Identical
                        };
                        compare.pixels = Some(metrics);
                        verdict
                    }
                    (Err(err), _) | (_, Err(err)) => {
                        compare.message_b = Some(err);
                        Verdict::Failed
                    }
                },
            };
        }
        compares.push(compare);
    }

    // Name the review images by descending change so the most changed sort first.
    let pct = |compare: &CaseCompare| compare.pixels.as_ref().map_or(0.0, |pixels| pixels.pct_pixels_changed);
    pending_reviews.sort_by(|(left, _), (right, _)| pct(&compares[*right]).total_cmp(&pct(&compares[*left])).then_with(|| compares[*left].id.cmp(&compares[*right].id)));
    for (rank, (index, review)) in pending_reviews.into_iter().enumerate() {
        let compare = &mut compares[index];
        let name = format!("r{:04}_p{:08.4}__{}__{}__{}.png", rank + 1, pct(compare), compare.subject, compare.slot, compare.id);
        let target = changed_dir.join(&name);
        review.save(&target).map_err(|err| format!("cannot write {}: {err}", target.display()))?;
        compare.review_image = Some(format!("changed/{name}"));
    }

    write_json(&out.join("cases.json"), &compares)?;
    write_summary(&out.join("summary.md"), &manifest, &compares, run_a, run_b)?;
    write_index(&out.join("index.html"), &compares, run_a, run_b)?;
    let count = |verdict: Verdict| compares.iter().filter(|compare| compare.verdict == verdict).count();
    println!(
        "compare {run_a} vs {run_b}: {} identical, {} changed, {} metadata-only, {} failed, {} skipped, {} missing -> {}",
        count(Verdict::Identical),
        count(Verdict::Changed),
        count(Verdict::MetadataOnly),
        count(Verdict::Failed),
        count(Verdict::Skipped),
        count(Verdict::Missing),
        out.display()
    );
    Ok(())
}

/// One `| key | total | <verdicts...> |` table grouped by `key_of` (`writeln!` into a
/// `String` is infallible, so its results are discarded).
fn grouped_table(out: &mut String, title: &str, compares: &[CaseCompare], key_of: &dyn Fn(&CaseCompare) -> String) {
    let mut groups: BTreeMap<String, BTreeMap<Verdict, usize>> = BTreeMap::new();
    for compare in compares {
        *groups.entry(key_of(compare)).or_default().entry(compare.verdict).or_default() += 1;
    }
    let _ = writeln!(out, "\n## {title}\n");
    let _ = writeln!(out, "| {title} | total | {} |", Verdict::ALL.map(Verdict::label).join(" | "));
    let _ = writeln!(out, "|---|---|{}", "---|".repeat(Verdict::ALL.len()));
    for (key, counts) in groups {
        let total: usize = counts.values().sum();
        let cells: Vec<String> = Verdict::ALL.iter().map(|verdict| counts.get(verdict).copied().unwrap_or(0).to_string()).collect();
        let _ = writeln!(out, "| {key} | {total} | {} |", cells.join(" | "));
    }
}

/// Writes `summary.md`. `writeln!` into a `String` is infallible (`fmt::Write for String`
/// never errors), which is why its results are discarded here and in the two table writers.
fn write_summary(path: &Path, manifest: &Manifest, compares: &[CaseCompare], run_a: &str, run_b: &str) -> Result<(), String> {
    let mut out = String::new();
    let _ = writeln!(out, "# Corpus compare: `{run_a}` (OLD) vs `{run_b}` (NEW)\n");
    let _ = writeln!(out, "Seed {}, {} subjects, {} cases. Pixels are compared decoded (RGBA), never as file bytes.\n", manifest.seed, manifest.subjects.len(), compares.len());
    let _ = writeln!(out, "| verdict | cases |\n|---|---|");
    for verdict in Verdict::ALL {
        let _ = writeln!(out, "| {} | {} |", verdict.label(), compares.iter().filter(|compare| compare.verdict == verdict).count());
    }
    let _ = writeln!(
        out,
        "\n`changed/` holds one review image per changed case. Panel order is FIXED: left = OLD (`{run_a}`, blue caption), \
         middle = NEW (`{run_b}`, orange caption), right = DIFF heatmap (dark grey = equal, red -> yellow = per-pixel max channel \
         delta 1 -> 255). All panels share one scale and the common top-left aligned canvas, over a light checkerboard. \
         File names: `r<rank>_p<percent of pixels changed>__<font>__<slot>__<case id>.png`, most changed first."
    );
    grouped_table(&mut out, "slot", compares, &|compare| compare.slot.clone());
    grouped_table(&mut out, "font", compares, &|compare| compare.subject.clone());

    let mut changed: Vec<&CaseCompare> = compares.iter().filter(|compare| compare.verdict == Verdict::Changed).collect();
    let pct = |compare: &CaseCompare| compare.pixels.as_ref().map_or(0.0, |pixels| pixels.pct_pixels_changed);
    changed.sort_by(|left, right| pct(right).total_cmp(&pct(left)));
    let _ = writeln!(out, "\n## Most changed (top {TOP_N})\n");
    let _ = writeln!(out, "| case | % px changed | % px > 32 | max delta | size OLD -> NEW | bands OLD -> NEW | fallback/missing changed |\n|---|---|---|---|---|---|---|");
    for compare in changed.iter().take(TOP_N) {
        let pixels = compare.pixels.as_ref();
        let _ = writeln!(
            out,
            "| {} | {:.4} | {:.4} | {} | {}x{} -> {}x{} | {} -> {} | {}/{} |",
            compare.id,
            pct(compare),
            pixels.map_or(0.0, |pixels| pixels.pct_pixels_over_32),
            pixels.map_or(0, |pixels| pixels.max_channel_delta),
            compare.size_a[0],
            compare.size_a[1],
            compare.size_b[0],
            compare.size_b[1],
            compare.ink_bands_a,
            compare.ink_bands_b,
            compare.fallback_changed,
            compare.missing_changed
        );
    }
    let failures: Vec<&CaseCompare> = compares.iter().filter(|compare| matches!(compare.verdict, Verdict::Failed | Verdict::Skipped | Verdict::Missing)).collect();
    if !failures.is_empty() {
        let _ = writeln!(out, "\n## Failed, skipped or missing\n");
        for compare in failures {
            let _ = writeln!(
                out,
                "- `{}` ({}): OLD {:?} {}; NEW {:?} {}",
                compare.id,
                compare.verdict.label(),
                compare.status_a,
                compare.message_a.as_deref().unwrap_or(""),
                compare.status_b,
                compare.message_b.as_deref().unwrap_or("")
            );
        }
    }
    std::fs::write(path, out).map_err(|err| format!("cannot write {}: {err}", path.display()))
}

/// Minimal HTML escaping for text nodes and attribute values.
fn escape(raw: &str) -> String {
    raw.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Writes `index.html`, a gallery of the review images, most changed first (`writeln!` into
/// a `String` is infallible, so its results are discarded).
fn write_index(path: &Path, compares: &[CaseCompare], run_a: &str, run_b: &str) -> Result<(), String> {
    let mut reviews: Vec<&CaseCompare> = compares.iter().filter(|compare| compare.review_image.is_some()).collect();
    reviews.sort_by(|left, right| left.review_image.cmp(&right.review_image));
    let mut out = String::new();
    let _ = writeln!(
        out,
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Corpus diff</title><style>body{{font-family:sans-serif;background:#f4f4f4;margin:16px}}figure{{background:#fff;margin:0 0 20px;padding:10px;border:1px solid #ccc}}img{{max-width:100%}}figcaption{{font-size:14px;margin-bottom:6px}}</style></head><body>"
    );
    let _ = writeln!(out, "<h1>{} (OLD) vs {} (NEW): {} changed</h1><p>Panels: OLD | NEW | DIFF.</p>", escape(run_a), escape(run_b), reviews.len());
    for compare in reviews {
        let pixels = compare.pixels.as_ref();
        let _ = writeln!(
            out,
            "<figure><figcaption><b>{}</b> — {:.4}% px changed, {:.4}% &gt; 32, max delta {}</figcaption><img loading=\"lazy\" src=\"{}\"></figure>",
            escape(&compare.id),
            pixels.map_or(0.0, |pixels| pixels.pct_pixels_changed),
            pixels.map_or(0.0, |pixels| pixels.pct_pixels_over_32),
            pixels.map_or(0, |pixels| pixels.max_channel_delta),
            escape(compare.review_image.as_deref().unwrap_or(""))
        );
    }
    out.push_str("</body></html>\n");
    std::fs::write(path, out).map_err(|err| format!("cannot write {}: {err}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::{ink_bands, pixel_metrics};
    use image::{Rgba, RgbaImage};

    #[test]
    fn identical_images_have_zero_metrics() {
        let image = RgbaImage::from_pixel(3, 2, Rgba([1, 2, 3, 255]));
        let (metrics, heat, width, height) = pixel_metrics(&image, &image);
        assert_eq!((metrics.max_channel_delta, width, height), (0, 3, 2));
        assert_eq!(metrics.pct_pixels_changed, 0.0);
        assert!(heat.iter().all(|&delta| delta == 0));
    }

    #[test]
    fn size_mismatch_counts_the_uncovered_area_as_changed() {
        let small = RgbaImage::from_pixel(1, 1, Rgba([0, 0, 0, 255]));
        let large = RgbaImage::from_pixel(2, 1, Rgba([0, 0, 0, 255]));
        let (metrics, _, width, _) = pixel_metrics(&small, &large);
        assert_eq!(width, 2);
        assert_eq!(metrics.pct_pixels_changed, 50.0);
        assert_eq!(metrics.max_channel_delta, 255);
    }

    #[test]
    fn bands_count_separate_ink_rows() {
        // Rows 0 and 3..=4 hold ink (two row bands); columns 0 and 2 do (two column bands).
        let mut image = RgbaImage::new(3, 5);
        image.put_pixel(0, 0, Rgba([0, 0, 0, 255]));
        image.put_pixel(2, 3, Rgba([0, 0, 0, 255]));
        image.put_pixel(2, 4, Rgba([0, 0, 0, 255]));
        assert_eq!(ink_bands(&image, false), 2);
        assert_eq!(ink_bands(&image, true), 2);
    }
}
