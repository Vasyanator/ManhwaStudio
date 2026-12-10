/*
File: crates/ms-watermark/examples/build_template.rs

Purpose:
Developer tool: runs the whole template build of `ms-watermark` on one chapter folder and
prints the numbers the prototype's golden runs record, so the engine can be compared with
`dev-docs/watermark_blend_inversion/` by hand. Not part of the application.

Usage:
  cargo run --release -p ms-watermark --example build_template -- \
      <chapter_src_dir> <picks.json> <out_dir> [--lib <template_dir>]

- Pages are the `*.png` files of `<chapter_src_dir>` in sorted name order; a page's index is
  its position. The chapter key is the folder name (its parent's when it is called `src`).
- `<picks.json>` is the prototype format `{"<id>": {"page": "003.png", "x", "y", "w", "h"}}`,
  read in DOCUMENT order (a visitor keeps the order; `serde_json`'s `preserve_order` is banned
  in this workspace). With `--lib` the picks are not used (pass `-`): the stored template at
  `<template_dir>` (`<root>/<id>/`) is extended the way the application extends one: the
  folder is copied into the store root `<out_dir>` (same id; the input is never modified),
  loaded from there, grown from this chapter and saved back with `save_library`.
- Flow: `build_initial` (or load) -> `scan_page` per page -> `grow` -> `template`. Without
  `--lib` the result is saved as a new template (`create`) into the store root `<out_dir>`.
  Either way the raw `m.f32le` and `a.f32le` arrays (`h·w·3` little-endian f32, row-major
  y, x, c) are written into `<out_dir>`.
- Errors print the typed error and exit with status 1.
*/

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use image::RgbImage;
use ms_watermark::{FoundVerdict, Library, LibraryConstants, OfferOutcome, PageKey, PickInput, PxRect, SearchTemplate, TemplateId, TemplateStore, build_initial, grow, pick_context_rect, scan_page};
use serde::Deserialize;
use serde::de::{Deserializer, MapAccess, Visitor};

/// One pick of the prototype's json (extra fields such as `file` are ignored).
#[derive(Debug, Deserialize)]
struct PickJson {
    page: String,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

/// The picks in document order.
struct OrderedPicks(Vec<(String, PickJson)>);

impl<'de> Deserialize<'de> for OrderedPicks {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OrderVisitor;
        impl<'de> Visitor<'de> for OrderVisitor {
            type Value = OrderedPicks;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object of picks")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<OrderedPicks, A::Error> {
                let mut picks = Vec::new();
                while let Some(entry) = map.next_entry::<String, PickJson>()? {
                    picks.push(entry);
                }
                Ok(OrderedPicks(picks))
            }
        }
        deserializer.deserialize_map(OrderVisitor)
    }
}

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

struct Args {
    src: PathBuf,
    picks: PathBuf,
    out: PathBuf,
    lib: Option<PathBuf>,
}

fn parse_args() -> Result<Args, ToolError> {
    let usage = || ToolError("usage: build_template <chapter_src_dir> <picks.json> <out_dir> [--lib <template_dir>]".to_owned());
    let mut positional = Vec::new();
    let mut lib = None;
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--lib" {
            lib = Some(PathBuf::from(args.next().ok_or_else(usage)?));
        } else {
            positional.push(PathBuf::from(arg));
        }
    }
    let [src, picks, out]: [PathBuf; 3] = positional.try_into().map_err(|_| usage())?;
    Ok(Args { src, picks, out, lib })
}

/// Copies a template folder (files and the `refs/` folder) to `to`, which must not exist.
fn copy_template_folder(from: &Path, to: &Path) -> Result<(), ToolError> {
    if to.exists() {
        return Err(ToolError(format!("{} already exists; use an empty output folder", to.display())));
    }
    std::fs::create_dir_all(to).map_err(ctx(to.display()))?;
    for entry in std::fs::read_dir(from).map_err(ctx(from.display()))? {
        let path = entry.map_err(ctx(from.display()))?.path();
        let target = to.join(path.file_name().ok_or_else(|| ToolError(format!("{} has no name", path.display())))?);
        if path.is_dir() {
            copy_template_folder(&path, &target)?;
        } else {
            std::fs::copy(&path, &target).map_err(ctx(path.display()))?;
        }
    }
    Ok(())
}

fn load_page(path: &Path) -> Result<RgbImage, ToolError> {
    Ok(image::open(path).map_err(ctx(path.display()))?.into_rgb8())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ERROR {error}");
            ExitCode::FAILURE
        }
    }
}

#[expect(clippy::too_many_lines, reason = "a linear developer script: load, build, scan, grow, print, save")]
fn run() -> Result<(), ToolError> {
    let args = parse_args()?;
    let started = Instant::now();
    let mut pages: Vec<PathBuf> = std::fs::read_dir(&args.src).map_err(ctx(args.src.display()))?.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "png")).collect();
    pages.sort();
    let names: Vec<String> = pages.iter().map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()).collect();
    let dir_name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let chapter = if dir_name(&args.src) == "src" { args.src.parent().map(dir_name).unwrap_or_default() } else { dir_name(&args.src) };
    println!("chapter {chapter:?}, {} pages", pages.len());
    let page_index = |name: &str| -> Result<u32, ToolError> {
        let index = names.iter().position(|n| n == name).ok_or_else(|| ToolError(format!("pick page {name} is not in the chapter")))?;
        u32::try_from(index).map_err(ctx("page index"))
    };

    let t_initial = Instant::now();
    let store = TemplateStore::new(args.out.clone());
    // `Some((id, revision))` when extending a copied template.
    let mut extending: Option<(TemplateId, u64)> = None;
    let mut library: Library = if let Some(dir) = &args.lib {
        let id = TemplateId::parse(&dir_name(dir)).ok_or_else(|| ToolError(format!("{} is not a template folder", dir.display())))?;
        copy_template_folder(dir, &args.out.join(id.as_str()))?;
        let stored = store.load(&id).map_err(ctx("load template"))?;
        println!("loaded template {:?} rev {}: {} copies, frame {}x{} (picks file not used)", stored.summary.name, stored.summary.revision, stored.library.refs().len(), stored.library.frame().h, stored.library.frame().w);
        extending = Some((id, stored.summary.revision));
        stored.library
    } else {
        let text = std::fs::read_to_string(&args.picks).map_err(ctx(args.picks.display()))?;
        let picks = serde_json::from_str::<OrderedPicks>(&text).map_err(ctx("picks json"))?.0;
        let mut decoded: BTreeMap<u32, RgbImage> = BTreeMap::new();
        for (_, pick) in &picks {
            let index = page_index(&pick.page)?;
            if let std::collections::btree_map::Entry::Vacant(slot) = decoded.entry(index) {
                slot.insert(load_page(&pages[usize::try_from(index).map_err(ctx("page index"))?])?);
            }
        }
        let rects: Vec<PxRect> = picks.iter().map(|(_, p)| PxRect { x: p.x, y: p.y, w: p.w, h: p.h }).collect();
        let mut inputs = Vec::new();
        for (index, (id, pick)) in picks.iter().enumerate() {
            let page_no = page_index(&pick.page)?;
            let page = decoded.get(&page_no).ok_or_else(|| ToolError("page not decoded".to_owned()))?;
            let context = pick_context_rect(&rects, index, page.width(), page.height()).map_err(ctx(format!("pick {id}")))?;
            let cut = image::imageops::crop_imm(page, context.x, context.y, context.w, context.h).to_image();
            inputs.push(PickInput { key: PageKey { chapter: chapter.clone(), page: page_no }, page_w: page.width(), page_h: page.height(), rect: rects[index], context: cut, context_origin: [context.x, context.y] });
        }
        drop(decoded);
        let build = build_initial(&inputs, LibraryConstants::default()).map_err(ctx("build_initial"))?;
        let frame = build.library.frame();
        println!("frame HxW {}x{}", frame.h, frame.w);
        for (index, ((id, pick), origin)) in picks.iter().zip(&build.pick_origins).enumerate() {
            let al = &build.pick_alignments[index];
            let score = al.score.map_or_else(|| "reference".to_owned(), |s| format!("ncc {s:.3}"));
            println!("  pick {id} {} origin y{} x{}  offset dy{},dx{} {score} realign dy{},dx{} fit rms {:.2}", pick.page, origin[1], origin[0], al.offset[1], al.offset[0], al.realign[1], al.realign[0], al.fit_rms);
        }
        println!("  pick offers: {:?}", build.pick_offers);
        for warning in &build.warnings {
            println!("  warning: {warning:?}");
        }
        build.library
    };
    let initial_secs = t_initial.elapsed().as_secs_f64();

    let t_scan = Instant::now();
    let template = library.template().map_err(ctx("template"))?;
    let search = SearchTemplate::new(&template).map_err(ctx("search template"))?;
    let cancel = AtomicBool::new(false);
    let (mut survivors, mut found) = (0usize, Vec::new());
    let mut decode_secs = 0.0;
    for (index, path) in pages.iter().enumerate() {
        let t_decode = Instant::now();
        let page = load_page(path)?;
        decode_secs += t_decode.elapsed().as_secs_f64();
        let key = PageKey { chapter: chapter.clone(), page: u32::try_from(index).map_err(ctx("page index"))? };
        let scan = scan_page(&search, &key, &page, &cancel).map_err(ctx(format!("scan {}", names[index])))?;
        println!("  page {}: {} survivors, {} candidates", names[index], scan.survivors, scan.found.len());
        survivors += scan.survivors;
        found.extend(scan.found);
    }
    let scan_secs = t_scan.elapsed().as_secs_f64();
    let pool = found.iter().filter(|c| c.verdict == FoundVerdict::Pool).count();
    println!("survivors {survivors}, candidates (after NMS) {}, pool {pool}, not flat {}", found.len(), found.len() - pool);

    let report = grow(&mut library, found).map_err(ctx("grow"))?;
    let (mut new, mut merged, mut full, mut dup) = (0, 0, 0, 0);
    for (copy, outcome) in &report.offers {
        match outcome {
            OfferOutcome::NewGroup { .. } => new += 1,
            OfferOutcome::Merged { .. } => merged += 1,
            // Refused like `Full`.
            OfferOutcome::Full { .. } | OfferOutcome::GroupLimit => full += 1,
            OfferOutcome::Duplicate { .. } => dup += 1,
        }
        println!("  pool {} y{} x{} rms {:.2} sig {:.1} flat_std {:.2} flat_max {:.1} bg {:?} -> {outcome:?}", names[usize::try_from(copy.key.page).unwrap_or(0)], copy.y, copy.x, copy.rms, copy.sig, copy.flat_std, copy.flat_max, copy.bg);
    }
    for copy in &report.not_flat {
        println!("  not flat {} y{} x{} rms {:.2} sig {:.1} flat_std {:.2} flat_max {:.1}", names[usize::try_from(copy.key.page).unwrap_or(0)], copy.y, copy.x, copy.rms, copy.sig, copy.flat_std, copy.flat_max);
    }
    println!("offers: duplicate {dup}, merged {merged}, full {full}, new group {new}");

    let template = library.template().map_err(ctx("final template"))?;
    let groups = library.groups();
    for group in groups {
        println!("group bg {:?} n={}", group.bg().map(f64::round), group.n());
    }
    let n: f64 = groups.iter().map(|g| f64::from(g.n())).sum();
    let std: Vec<f64> = (0..3)
        .map(|c| {
            let sx: f64 = groups.iter().map(|g| g.sx()[c]).sum();
            let sxx: f64 = groups.iter().map(|g| g.sxx()[c]).sum();
            ((sxx - sx * sx / n) / n).sqrt()
        })
        .collect();
    println!("bg std over refs {std:.2?}");
    let alpha_max = template.alpha_max();
    let m_max = template.m().iter().copied().fold(0.0f32, f32::max);
    let sum_m: f64 = template.m().iter().map(|&v| f64::from(v)).sum();
    let sum_a: f64 = template.a().iter().map(|&v| f64::from(v)).sum();
    println!("a max (R,G,B) {:.4} {:.4} {:.4}, m max {m_max}, sum m {sum_m:.1}, sum a {sum_a:.3}", alpha_max[0], alpha_max[1], alpha_max[2]);
    for warning in library.warnings() {
        println!("warning: {warning:?}");
    }

    std::fs::create_dir_all(&args.out).map_err(ctx(args.out.display()))?;
    let summary = match &extending {
        Some((id, revision)) => store.save_library(id, *revision, &library).map_err(ctx("save template"))?,
        None => store.create(&format!("build_template {chapter}"), &library).map_err(ctx("save template"))?,
    };
    println!("saved template {} rev {} ({} copies) into {}", summary.id, summary.revision, summary.copies, args.out.display());
    for (name, values) in [("m.f32le", template.m()), ("a.f32le", template.a())] {
        let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        let path = args.out.join(name);
        std::fs::write(&path, bytes).map_err(ctx(path.display()))?;
    }
    println!(
        "timing: total {:.2} s (initial {initial_secs:.2}, scan {scan_secs:.2} of which decode {decode_secs:.2}, rest {:.2})",
        started.elapsed().as_secs_f64(),
        started.elapsed().as_secs_f64() - initial_secs - scan_secs
    );
    Ok(())
}
