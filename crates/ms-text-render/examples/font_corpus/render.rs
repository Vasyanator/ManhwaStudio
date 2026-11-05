/*
File: crates/ms-text-render/examples/font_corpus/render.rs

Purpose:
The `render` subcommand and its per-group child mode (`render-group`). The parent spawns
this executable once per case group (a font subject, or the extras) so every group renders
in a FRESH process; the child renders its cases in manifest order and writes
`<run>/cases/<case>.png` + `<case>.json`.

Why one process per group:
The renderer's pooled `FontSystem` keeps every face loaded earlier in the process, and a
real bold / italic request resolves against whatever siblings are registered at that
moment. A fresh process per group with a fixed case order makes every case see exactly the
same font history in every run, whatever the group order or parallelism.

Key items:
- `run`: refuses an existing run directory, runs the groups `jobs` at a time (in manifest
  order, or reversed with `--reverse`), then tallies the case results into `run.json`.
- `run_group`: the child; checks the bundled stack, verifies each subject's SHA-256
  (a mismatch marks its cases `skipped`), sets the typesetting language before every case.

Notes:
Session logs go to `<run>/logs/<group>/` (best effort: the log writer thread has no flush,
so the last lines of a child may be lost); the child's stdout/stderr go to
`<run>/logs/<group>.out`.
*/

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ms_text_render::{CustomKerningTable, FontBytes, FontContent, FontContentSet, font_content_id, render_text_to_image};
use ms_text_util::language::{TextLanguage, set_text_language};
use serde::Serialize;

use crate::spec::{CORPUS_FONT_NAME, CaseResult, CaseSpec, CaseStatus, FallbackSpec, Manifest, SubjectKind, SubjectSpec};
use crate::{CorpusPaths, load_manifest, read_json, sha256_hex, write_json};

/// Outcome of one child process.
#[derive(Debug, Serialize)]
struct GroupOutcome {
    group: String,
    exit_ok: bool,
    seconds: f64,
}

/// Summary of one run (`<run>/run.json`).
#[derive(Debug, Serialize)]
struct RunSummary {
    label: String,
    reverse_group_order: bool,
    jobs: usize,
    total_seconds: f64,
    cases: usize,
    ok: usize,
    error: usize,
    skipped: usize,
    no_result: usize,
    cases_with_fallback: usize,
    cases_with_missing_glyphs: usize,
    per_slot: BTreeMap<String, BTreeMap<String, usize>>,
    groups: Vec<GroupOutcome>,
}

/// Groups in manifest order (order of first appearance).
fn groups_in_order(manifest: &Manifest) -> Vec<String> {
    let mut groups: Vec<String> = Vec::new();
    for case in &manifest.cases {
        if !groups.contains(&case.group) {
            groups.push(case.group.clone());
        }
    }
    groups
}

/// Runs `render`.
///
/// # Errors
/// No manifest, an existing run directory, an unspawnable child, or a child that failed
/// (case errors are recorded per case and are NOT a failure).
pub fn run(paths: &CorpusPaths, label: &str, reverse: bool, jobs: usize) -> Result<(), String> {
    let manifest = load_manifest(paths)?;
    let run_dir = paths.run_dir(label);
    if run_dir.exists() {
        return Err(format!("{} already exists; pick a new --run label or delete it", run_dir.display()));
    }
    for sub in ["cases", "logs"] {
        std::fs::create_dir_all(run_dir.join(sub)).map_err(|err| format!("cannot create {}: {err}", run_dir.join(sub).display()))?;
    }
    let mut groups = groups_in_order(&manifest);
    if reverse {
        groups.reverse();
    }
    let exe = std::env::current_exe().map_err(|err| format!("cannot locate this executable: {err}"))?;
    let started = Instant::now();
    let next = AtomicUsize::new(0);
    let outcomes: Mutex<Vec<GroupOutcome>> = Mutex::new(Vec::new());
    let corpus_arg = paths.corpus.to_string_lossy().into_owned();
    std::thread::scope(|scope| {
        for _ in 0..jobs {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::SeqCst);
                    let Some(group) = groups.get(index) else { break };
                    let group_started = Instant::now();
                    let exit_ok = spawn_group(&exe, &corpus_arg, label, group, &run_dir);
                    let outcome = GroupOutcome { group: group.clone(), exit_ok, seconds: group_started.elapsed().as_secs_f64() };
                    println!("render: group {} {} in {:.1} s", group, if exit_ok { "done" } else { "FAILED" }, outcome.seconds);
                    match outcomes.lock() {
                        Ok(mut guard) => guard.push(outcome),
                        Err(poisoned) => poisoned.into_inner().push(outcome),
                    }
                }
            });
        }
    });
    let groups_outcome = outcomes.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
    let summary = summarize(&manifest, &run_dir, label, reverse, jobs, started.elapsed().as_secs_f64(), groups_outcome);
    write_json(&run_dir.join("run.json"), &summary)?;
    println!(
        "render: {} cases in {:.1} s: {} ok, {} error, {} skipped, {} without result; {} with fallback, {} with missing glyphs -> {}",
        summary.cases,
        summary.total_seconds,
        summary.ok,
        summary.error,
        summary.skipped,
        summary.no_result,
        summary.cases_with_fallback,
        summary.cases_with_missing_glyphs,
        run_dir.display()
    );
    let failed: Vec<&str> = summary.groups.iter().filter(|group| !group.exit_ok).map(|group| group.group.as_str()).collect();
    if failed.is_empty() { Ok(()) } else { Err(format!("child process failed for groups: {}", failed.join(", "))) }
}

/// Runs one child; its output goes to `<run>/logs/<group>.out`. Returns whether it exited 0.
fn spawn_group(exe: &Path, corpus: &str, label: &str, group: &str, run_dir: &Path) -> bool {
    let log_path = run_dir.join("logs").join(format!("{group}.out"));
    let (stdout, stderr) = match std::fs::File::create(&log_path).and_then(|file| Ok((file.try_clone()?, file))) {
        Ok(files) => files,
        Err(err) => {
            eprintln!("render: cannot create {}: {err}", log_path.display());
            return false;
        }
    };
    match Command::new(exe)
        .args(["render-group", corpus, "--run", label, "--group", group])
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .status()
    {
        Ok(status) => status.success(),
        Err(err) => {
            eprintln!("render: cannot spawn the child for {group}: {err}");
            false
        }
    }
}

/// Tallies the per-case results of a finished run.
fn summarize(manifest: &Manifest, run_dir: &Path, label: &str, reverse: bool, jobs: usize, seconds: f64, groups: Vec<GroupOutcome>) -> RunSummary {
    let mut summary = RunSummary {
        label: label.to_string(),
        reverse_group_order: reverse,
        jobs,
        total_seconds: seconds,
        cases: manifest.cases.len(),
        ok: 0,
        error: 0,
        skipped: 0,
        no_result: 0,
        cases_with_fallback: 0,
        cases_with_missing_glyphs: 0,
        per_slot: BTreeMap::new(),
        groups,
    };
    for case in &manifest.cases {
        let result: Result<CaseResult, String> = read_json(&run_dir.join("cases").join(format!("{}.json", case.id)));
        let status = match result {
            Ok(result) => {
                summary.cases_with_fallback += usize::from(!result.fallbacks.is_empty());
                summary.cases_with_missing_glyphs += usize::from(!result.missing.is_empty());
                match result.status {
                    CaseStatus::Ok => {
                        summary.ok += 1;
                        "ok"
                    }
                    CaseStatus::Error => {
                        summary.error += 1;
                        "error"
                    }
                    CaseStatus::Skipped => {
                        summary.skipped += 1;
                        "skipped"
                    }
                }
            }
            Err(_) => {
                summary.no_result += 1;
                "no_result"
            }
        };
        *summary.per_slot.entry(case.slot.clone()).or_default().entry(status.to_string()).or_default() += 1;
    }
    summary
}

/// Loads a subject's bytes and checks them against the manifest hash.
fn load_subject(paths: &CorpusPaths, subject: &SubjectSpec) -> Result<FontBytes, String> {
    let bytes: FontBytes = match subject.kind {
        SubjectKind::RepoFile | SubjectKind::UiFile | SubjectKind::Fixture => {
            let path = paths.repo.join(&subject.path);
            Arc::new(std::fs::read(&path).map_err(|err| format!("cannot read {}: {err}", path.display()))?)
        }
        SubjectKind::Hybrid => {
            let path = paths.corpus.join(&subject.path);
            Arc::new(std::fs::read(&path).map_err(|err| format!("cannot read frozen hybrid {}: {err}", path.display()))?)
        }
        SubjectKind::UiResident => {
            let wanted = paths.repo.join(&subject.path);
            let stack = ms_fonts::stack().ok_or("the bundled fonts/ui stack was not found")?;
            let font = [stack.core(), stack.bold(), stack.ext()]
                .into_iter()
                .flatten()
                .find(|font| font.path.canonicalize().is_ok_and(|path| wanted.canonicalize().is_ok_and(|wanted| path == wanted)))
                .ok_or_else(|| format!("{} is not part of the bundled stack", subject.path))?;
            let resident = ms_fonts::bytes(font).ok_or_else(|| format!("ms_fonts::bytes could not read {}", subject.path))?;
            Arc::new(resident)
        }
    };
    let actual = sha256_hex((*bytes).as_ref());
    if actual == subject.sha256 {
        Ok(bytes)
    } else {
        Err(format!("font changed: {} has sha256 {actual}, manifest {}", subject.path, subject.sha256))
    }
}

/// Renders one case; never fails the group (an error becomes the case's result).
fn render_case(paths: &CorpusPaths, case: &CaseSpec, font: &Result<FontBytes, String>, cases_dir: &Path) -> CaseResult {
    let mut result = CaseResult {
        id: case.id.clone(),
        status: CaseStatus::Ok,
        message: None,
        width: 0,
        height: 0,
        content_origin: [0, 0],
        warnings: Vec::new(),
        fallbacks: Vec::new(),
        missing: String::new(),
        mean_center: None,
        median_center: None,
        render_ms: 0.0,
    };
    let bytes = match font {
        Ok(bytes) => bytes.clone(),
        Err(reason) => {
            result.status = CaseStatus::Skipped;
            result.message = Some(reason.clone());
            return result;
        }
    };
    let Some(language) = TextLanguage::from_tag(&case.language) else {
        result.status = CaseStatus::Error;
        result.message = Some(format!("unknown language tag {}", case.language));
        return result;
    };
    // The typesetting language is process-global: set it before EVERY case.
    set_text_language(language);
    let custom_kerning = (!case.custom_kerning.is_empty())
        .then(|| Arc::new(CustomKerningTable::from_pairs(case.custom_kerning.iter().map(|pair| (pair.left, pair.right, pair.em)))));
    let content_id = font_content_id((*bytes).as_ref());
    let set = FontContentSet::new(vec![FontContent {
        name: CORPUS_FONT_NAME.to_string(),
        original_name: case.subject.clone(),
        data: bytes,
        face_index: 0,
        content_id,
        custom_kerning,
    }]);
    let params = case.params.to_render_params(&paths.corpus);
    let started = Instant::now();
    let rendered = render_text_to_image(&params, &set, None);
    result.render_ms = started.elapsed().as_secs_f64() * 1000.0;
    let image = match rendered {
        Ok(image) => image,
        Err(err) => {
            result.status = CaseStatus::Error;
            result.message = Some(err);
            return result;
        }
    };
    result.width = image.width;
    result.height = image.height;
    result.content_origin = [image.content_origin_x, image.content_origin_y];
    result.warnings.clone_from(&image.warnings);
    result.fallbacks = image
        .font_fallbacks
        .fallbacks
        .iter()
        .map(|used| FallbackSpec { family: used.family.clone(), chars: used.chars.iter().collect() })
        .collect();
    result.missing = image.font_fallbacks.missing.iter().collect();
    result.mean_center = image.extra.mean_center;
    result.median_center = image.extra.median_center;
    let png_path = cases_dir.join(format!("{}.png", case.id));
    let written = image::RgbaImage::from_raw(image.width, image.height, image.rgba)
        .ok_or_else(|| format!("buffer does not match {}x{}", image.width, image.height))
        .and_then(|buffer| buffer.save(&png_path).map_err(|err| format!("cannot write {}: {err}", png_path.display())));
    if let Err(err) = written {
        result.status = CaseStatus::Error;
        result.message = Some(err);
    }
    result
}

/// The child: renders every case of `group` in manifest order.
///
/// # Errors
/// Infrastructure only: no manifest, unknown group, the bundled stack not where the manifest
/// recorded it, or a result that cannot be written.
pub fn run_group(paths: &CorpusPaths, label: &str, group: &str) -> Result<(), String> {
    let manifest = load_manifest(paths)?;
    let run_dir = paths.run_dir(label);
    if let Err(err) = ms_log::runtime_log::init_session_logs(&run_dir.join("logs").join(group)) {
        eprintln!("render-group: session log unavailable: {err}");
    }
    let stack = ms_fonts::stack().ok_or("the bundled fonts/ui stack was not found")?;
    let expected_root = paths.repo.join(&manifest.ui_stack_root);
    let same_root = stack.root().canonicalize().is_ok_and(|root| expected_root.canonicalize().is_ok_and(|expected| root == expected));
    if !same_root {
        return Err(format!("bundled stack resolved to {}, manifest expects {}", stack.root().display(), expected_root.display()));
    }
    let cases: Vec<&CaseSpec> = manifest.cases.iter().filter(|case| case.group == group).collect();
    if cases.is_empty() {
        return Err(format!("no cases in group {group}"));
    }
    let subjects: HashMap<&str, &SubjectSpec> = manifest.subjects.iter().map(|subject| (subject.id.as_str(), subject)).collect();
    let mut fonts: HashMap<&str, Result<FontBytes, String>> = HashMap::new();
    let cases_dir = run_dir.join("cases");
    for case in cases {
        let font = fonts.entry(case.subject.as_str()).or_insert_with(|| {
            subjects
                .get(case.subject.as_str())
                .ok_or_else(|| format!("unknown subject {}", case.subject))
                .and_then(|subject| load_subject(paths, subject))
        });
        let result = render_case(paths, case, font, &cases_dir);
        println!("{}: {:?} {}x{} {:.0} ms{}", result.id, result.status, result.width, result.height, result.render_ms, result.message.as_deref().map(|m| format!(" ({m})")).unwrap_or_default());
        write_json(&cases_dir.join(format!("{}.json", case.id)), &result)?;
    }
    Ok(())
}
