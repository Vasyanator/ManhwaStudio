/*
File: crates/ms-watermark/examples/detect_chapter.rs

Purpose:
Developer tool: runs the chapter-wide watermark detection of `ms-watermark` (`detect_page` per
page with the next page as context, then `drop_seam_duplicates`) on the golden chapters of the
prototype and compares the result with its reference list, printing timing. Not part of the
application; the golden data lives outside the repository, so this is an example, not a test.

Usage (from the repository root):
  cargo run --release -p ms-watermark --example detect_chapter -- \
      <detect-golden.json> [<chapter>...]

- `<detect-golden.json>`: `dev-docs/watermark_blend_inversion/detect/detect-golden.json`
  (`chapters.<name>`: `src` page folder, a leading `~/` is the home directory;
  `template_npy` with `{m,a}` for the two arrays, relative to the current directory;
  `copies[]`: `page`, `page_y`, `x`, `med`, `side`, `agree`, `n_info`). No chapter names =
  every chapter of the file.
- Templates are the prototype's saved f32 arrays (`tpl_m.npy`, `tpl_a.npy`, `<f4`,
  C order, shape `(h, w, 3)`), read by a minimal `.npy` reader below and turned into a
  `Template` with `Template::from_parts`.
- Pages are the `*.png` files of the folder in sorted name order.
- Per chapter: counts, copies missing from / extra to the golden list, the largest absolute
  differences of `med`, `side`, `agree`, n_info mismatches, the seam duplicates dropped, and
  the wall time per page and in total.
- Errors print the failing step and exit with status 1.
*/

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use image::RgbImage;
use ms_watermark::{DetectTemplate, Detection, Frame, Template, detect_page, drop_seam_duplicates};
use serde_json::Value;

/// A failure of the tool, printed with `{}`.
#[derive(Debug)]
struct ToolError(String);

impl fmt::Display for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Wraps any displayable error with a context line.
fn ctx<E: fmt::Display>(what: impl fmt::Display) -> impl FnOnce(E) -> ToolError {
    move |e| ToolError(format!("{what}: {e}"))
}

/// One golden copy's verdict numbers.
#[derive(Debug, Clone, Copy)]
struct GoldenCopy {
    med: f64,
    side: f64,
    agree: f64,
    n_info: u64,
}

/// A copy's identity: page file, page-local origin row, column.
type CopyKey = (String, u64, u64);

/// Reads a `.npy` file of `<f4` values in C order with shape `(h, w, 3)`; returns the frame
/// and the values.
fn read_npy(path: &Path) -> Result<(Frame, Vec<f32>), ToolError> {
    let bytes = std::fs::read(path).map_err(ctx(path.display()))?;
    let bad = |what: &str| ToolError(format!("{}: {what}", path.display()));
    if bytes.len() < 10 || &bytes[..6] != b"\x93NUMPY" {
        return Err(bad("not a .npy file"));
    }
    // Version 1 has a u16 header length at offset 8, versions 2 and 3 a u32.
    let (header_len, start) = match bytes[6] {
        1 => (usize::from(u16::from_le_bytes([bytes[8], bytes[9]])), 10),
        2 | 3 => {
            let raw = bytes.get(8..12).ok_or_else(|| bad("short header"))?;
            (usize::try_from(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]])).map_err(ctx("header length"))?, 12)
        }
        other => return Err(bad(&format!("unsupported .npy version {other}"))),
    };
    let header = std::str::from_utf8(bytes.get(start..start + header_len).ok_or_else(|| bad("short header"))?).map_err(ctx("npy header"))?;
    if !header.contains("'descr': '<f4'") || !header.contains("'fortran_order': False") {
        return Err(bad(&format!("expected little-endian f32 in C order, header {header}")));
    }
    let shape_text = header.split("'shape': (").nth(1).and_then(|rest| rest.split(')').next()).ok_or_else(|| bad("no shape"))?;
    let shape: Vec<u32> = shape_text.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::parse).collect::<Result<_, _>>().map_err(ctx("npy shape"))?;
    let [h, w, 3] = shape[..] else { return Err(bad(&format!("expected shape (h, w, 3), got {shape:?}"))) };
    let data = &bytes[start + header_len..];
    let frame = Frame { w, h };
    let count = frame.value_count().ok_or_else(|| bad("shape overflows"))?;
    if data.len() != count * 4 {
        return Err(bad(&format!("{} data bytes, expected {}", data.len(), count * 4)));
    }
    let values = data.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
    Ok((frame, values))
}

/// The page files of `dir` in sorted name order.
fn page_files(dir: &Path) -> Result<Vec<PathBuf>, ToolError> {
    let mut pages: Vec<PathBuf> = std::fs::read_dir(dir).map_err(ctx(dir.display()))?.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "png")).collect();
    pages.sort();
    Ok(pages)
}

fn load_page(path: &Path) -> Result<RgbImage, ToolError> {
    Ok(image::open(path).map_err(ctx(path.display()))?.into_rgb8())
}

/// `~/` at the start of a path is the home directory.
fn expand_home(path: &str) -> Result<PathBuf, ToolError> {
    match path.strip_prefix("~/") {
        Some(rest) => Ok(PathBuf::from(std::env::var_os("HOME").ok_or_else(|| ToolError("HOME is not set".to_owned()))?).join(rest)),
        None => Ok(PathBuf::from(path)),
    }
}

/// A string field of a JSON object.
fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str, ToolError> {
    value.get(key).and_then(Value::as_str).ok_or_else(|| ToolError(format!("golden json: no string `{key}`")))
}

/// A number field of a JSON object.
fn number(value: &Value, key: &str) -> Result<f64, ToolError> {
    value.get(key).and_then(Value::as_f64).ok_or_else(|| ToolError(format!("golden json: no number `{key}`")))
}

/// A non-negative integer field of a JSON object.
fn integer(value: &Value, key: &str) -> Result<u64, ToolError> {
    value.get(key).and_then(Value::as_u64).ok_or_else(|| ToolError(format!("golden json: no integer `{key}`")))
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => {
            eprintln!("MISMATCH: at least one chapter differs from the golden list");
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!("ERROR {error}");
            ExitCode::FAILURE
        }
    }
}

/// Runs every requested chapter; `Ok(false)` when a copy set differs.
fn run() -> Result<bool, ToolError> {
    let mut args = std::env::args().skip(1);
    let golden_path = args.next().ok_or_else(|| ToolError("usage: detect_chapter <detect-golden.json> [<chapter>...]".to_owned()))?;
    let golden: Value = serde_json::from_str(&std::fs::read_to_string(&golden_path).map_err(ctx(&golden_path))?).map_err(ctx("golden json"))?;
    let chapters = golden.get("chapters").and_then(Value::as_object).ok_or_else(|| ToolError("golden json: no `chapters`".to_owned()))?;
    let mut wanted: Vec<String> = args.collect();
    if wanted.is_empty() {
        wanted = chapters.keys().cloned().collect();
    }
    let mut all_equal = true;
    let started = Instant::now();
    for name in &wanted {
        let chapter = chapters.get(name).ok_or_else(|| ToolError(format!("chapter {name} is not in the golden file")))?;
        all_equal &= run_chapter(name, chapter)?;
    }
    println!("total {:.2}s", started.elapsed().as_secs_f64());
    Ok(all_equal)
}

/// Detects one chapter and prints its comparison; `Ok(true)` when the copy sets are equal.
fn run_chapter(name: &str, chapter: &Value) -> Result<bool, ToolError> {
    let started = Instant::now();
    let npy = text(chapter, "template_npy")?;
    let (frame, m) = read_npy(Path::new(&npy.replace("{m,a}", "m")))?;
    let (frame_a, a) = read_npy(Path::new(&npy.replace("{m,a}", "a")))?;
    if frame != frame_a {
        return Err(ToolError(format!("{name}: m is {frame}, a is {frame_a}")));
    }
    let template = Template::from_parts(frame, m, a).map_err(ctx(format!("{name}: template")))?;
    let detect = DetectTemplate::new(&template).map_err(ctx(format!("{name}: detect template")))?;
    let golden_cells = integer(chapter, "n_cells")?;
    println!("== {name}: frame {}x{} (w x h), {} of {} cells kept (golden {golden_cells})", frame.w, frame.h, detect.kept_cell_count(), detect.cell_grid().len());

    let mut golden: BTreeMap<CopyKey, GoldenCopy> = BTreeMap::new();
    for copy in chapter.get("copies").and_then(Value::as_array).ok_or_else(|| ToolError("golden json: no `copies`".to_owned()))? {
        let key = (text(copy, "page")?.to_owned(), integer(copy, "page_y")?, integer(copy, "x")?);
        golden.insert(key, GoldenCopy { med: number(copy, "med")?, side: number(copy, "side")?, agree: number(copy, "agree")?, n_info: integer(copy, "n_info")? });
    }

    let pages = page_files(&expand_home(text(chapter, "src")?)?)?;
    let cancel = AtomicBool::new(false);
    let mut found: BTreeMap<CopyKey, Detection> = BTreeMap::new();
    let mut previous: Option<(Vec<Detection>, u32)> = None;
    let mut candidates = 0usize;
    let mut seam_dropped = 0usize;
    let mut next = match pages.first() {
        Some(path) => Some(load_page(path)?),
        None => None,
    };
    for (index, path) in pages.iter().enumerate() {
        let Some(page) = next.take() else { break };
        next = match pages.get(index + 1) {
            Some(path) => Some(load_page(path)?),
            None => None,
        };
        let page_started = Instant::now();
        let mut result = detect_page(&detect, &page, next.as_ref(), &cancel).map_err(ctx(format!("{name}: {}", path.display())))?;
        if let Some((prev, prev_h)) = &previous {
            seam_dropped += drop_seam_duplicates(frame, prev, *prev_h, &mut result.detections);
        }
        candidates += result.candidates;
        let file = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        println!("  {file} {}x{}: {} copies, {} candidates, context {} rows, {:.2}s", page.width(), page.height(), result.detections.len(), result.candidates, result.context_rows, page_started.elapsed().as_secs_f64());
        for d in &result.detections {
            found.insert((file.clone(), u64::from(d.y), u64::from(d.x)), d.clone());
        }
        previous = Some((result.detections, page.height()));
    }

    let golden_keys: BTreeSet<&CopyKey> = golden.keys().collect();
    let found_keys: BTreeSet<&CopyKey> = found.keys().collect();
    let missing: Vec<&&CopyKey> = golden_keys.difference(&found_keys).collect();
    let extra: Vec<&&CopyKey> = found_keys.difference(&golden_keys).collect();
    let (mut d_med, mut d_side, mut d_agree, mut info_mismatch) = (0.0f64, 0.0f64, 0.0f64, 0usize);
    for (key, d) in &found {
        if let Some(g) = golden.get(key) {
            d_med = d_med.max((f64::from(d.median) - g.med).abs());
            d_side = d_side.max((f64::from(d.side) - g.side).abs());
            d_agree = d_agree.max((f64::from(d.agree) - g.agree).abs());
            info_mismatch += usize::from(u64::from(d.informative) != g.n_info);
        }
    }
    let seconds_python = number(chapter, "seconds_python").unwrap_or(f64::NAN);
    println!(
        "  found {} golden {} candidates {candidates} (golden strip {}) seam-dropped {seam_dropped}; missing {missing:?} extra {extra:?}",
        found.len(),
        golden.len(),
        integer(chapter, "candidates_strip").unwrap_or(0)
    );
    println!("  max |d med| {d_med:.3e}, |d side| {d_side:.3e}, |d agree| {d_agree:.3e}, n_info mismatches {info_mismatch}");
    println!("  {name}: {:.2}s (python {seconds_python:.1}s)", started.elapsed().as_secs_f64());
    Ok(missing.is_empty() && extra.is_empty())
}
