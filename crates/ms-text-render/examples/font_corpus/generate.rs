/*
File: crates/ms-text-render/examples/font_corpus/generate.rs

Purpose:
The `generate` subcommand: discovers the font subjects, compiles and FREEZES the hybrid
custom fonts, writes the raster-line layout inputs, draws every case's parameters from a
seeded generator and writes `<corpus>/manifest.json`. Runs once per corpus; every later
`render` reads only what this wrote.

Key items:
- `discover_subjects` / `compile_hybrids`: the subject list (repo fonts deduplicated by
  SHA-256, five `fonts/ui` faces, five hybrids, the ellipsis fixture).
- `write_raster_inputs` / `extra_cases`: the fixed extras (right-to-left, custom raster
  lines, the ellipsis-ligature fixture).
- The eight slot kinds of every font subject live in `slots.rs`.

Notes:
Writes only under the corpus directory.
*/

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::AtomicBool;

use ms_custom_fonts::{
    BlendAlgorithm, CompileScope, CustomFontKind, CustomFontRecipe, HybridParams, HybridSource, MissingGlyphPolicy,
    PropertyWeights, SourceFont, compile,
};

use crate::slots::{Lang, Rng, common, neutral, phrases, rng_frame, slot_cases};
use crate::spec::{CaseSpec, HARNESS_VERSION, LayoutModeSpec, Manifest, ParamsSpec, SubjectKind, SubjectSpec};
use crate::texts;
use crate::{CorpusPaths, sha256_hex, write_json};

/// Group name of the fixed extra cases.
const EXTRAS_GROUP: &str = "extras";

/// The `fonts/ui` faces used as subjects: `(id, repository-relative path, kind)`.
const UI_SUBJECTS: &[(&str, &str, SubjectKind)] = &[
    ("ui-notosans-resident", "fonts/ui/core/00-NotoSans-Regular.ttf", SubjectKind::UiResident),
    ("ui-notosans-bold", "fonts/ui/bold/00-NotoSans-Bold.ttf", SubjectKind::UiFile),
    ("ui-sourcehansansk", "fonts/ui/core/01-SourceHanSansK-Regular.otf", SubjectKind::UiFile),
    ("ui-hebrew", "fonts/ui/ext/30-NotoSansHebrew-Regular.ttf", SubjectKind::UiFile),
    ("ui-arabic", "fonts/ui/ext/30-NotoSansArabic-Regular.ttf", SubjectKind::UiFile),
];

/// The ellipsis-ligature fixture of this crate (the only font with a `...` -> `…` ligature).
const FIXTURE_ELLIPSIS: &str = "crates/ms-text-render/tests/fixtures/ellipsis_ligature.ttf";

/// One hybrid to compile: id, algorithm, `(source path, weight)` and optional
/// `(shape, spacing, kerning)` property weights per source.
struct HybridPlan {
    id: &'static str,
    algorithm: BlendAlgorithm,
    sources: &'static [(&'static str, f32)],
    property_weights: Option<&'static [(f32, f32, f32)]>,
}

/// The hybrids of the corpus: every blend algorithm once, from repository fonts.
const HYBRIDS: &[HybridPlan] = &[
    HybridPlan { id: "hybrid-1-auto", algorithm: BlendAlgorithm::Auto, sources: &[("fonts/простой V2.ttf", 50.0), ("fonts/основной.ttf", 50.0)], property_weights: None },
    HybridPlan { id: "hybrid-2-sdf", algorithm: BlendAlgorithm::Sdf, sources: &[("fonts/Техно.ttf", 60.0), ("fonts/простой.ttf", 40.0)], property_weights: None },
    HybridPlan { id: "hybrid-3-skeleton", algorithm: BlendAlgorithm::Skeleton, sources: &[("fonts/Narezka.ttf", 50.0), ("fonts/v_CCWildWordsRoman_v3.25.ttf", 50.0)], property_weights: None },
    HybridPlan {
        id: "hybrid-4-transfer",
        algorithm: BlendAlgorithm::Transfer { base_source: 0 },
        sources: &[("fonts/v_CCCutthroatInt.ttf", 50.0), ("fonts/HANZI.ttf", 50.0)],
        property_weights: Some(&[(70.0, 40.0, 50.0), (30.0, 60.0, 50.0)]),
    },
    HybridPlan {
        id: "hybrid-5-noblend",
        algorithm: BlendAlgorithm::NoBlend,
        sources: &[("fonts/ANTQUAB.ttf", 40.0), ("fonts/простой V2.ttf", 35.0), ("fonts/Техно.ttf", 25.0)],
        property_weights: None,
    },
];

/// ASCII slug of a file stem (Cyrillic transliterated), for subject ids.
fn slug(raw: &str) -> String {
    const TRANSLIT: &[(char, &str)] = &[
        ('а', "a"), ('б', "b"), ('в', "v"), ('г', "g"), ('д', "d"), ('е', "e"), ('ё', "yo"), ('ж', "zh"), ('з', "z"),
        ('и', "i"), ('й', "y"), ('к', "k"), ('л', "l"), ('м', "m"), ('н', "n"), ('о', "o"), ('п', "p"), ('р', "r"),
        ('с', "s"), ('т', "t"), ('у', "u"), ('ф', "f"), ('х', "h"), ('ц', "ts"), ('ч', "ch"), ('ш', "sh"), ('щ', "sch"),
        ('ъ', ""), ('ы', "y"), ('ь', ""), ('э', "e"), ('ю', "yu"), ('я', "ya"),
    ];
    let mut out = String::new();
    for ch in raw.chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else if let Some((_, latin)) = TRANSLIT.iter().find(|(cyrillic, _)| *cyrillic == ch) {
            out.push_str(latin);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

/// PostScript and family names of face 0 (metadata only; `None` when unreadable).
fn face_names(bytes: &[u8]) -> (Option<String>, Option<String>) {
    let Ok(face) = ttf_parser::Face::parse(bytes, 0) else {
        return (None, None);
    };
    let find = |id: u16| {
        face.names()
            .into_iter()
            .filter(|name| name.name_id == id)
            .find_map(|name| name.to_string())
    };
    (find(ttf_parser::name_id::POST_SCRIPT_NAME), find(ttf_parser::name_id::FAMILY))
}

/// A subject over `bytes` with its hash and names filled in.
fn subject(id: String, kind: SubjectKind, path: String, bytes: &[u8]) -> Result<SubjectSpec, String> {
    let (postscript_name, family) = face_names(bytes);
    Ok(SubjectSpec {
        id,
        kind,
        path,
        sha256: sha256_hex(bytes),
        size_bytes: u64::try_from(bytes.len()).map_err(|err| format!("font size does not fit u64: {err}"))?,
        postscript_name,
        family,
        recipe: None,
        hybrid_sources: Vec::new(),
    })
}

/// Every font file under `fonts/` (recursively, except `fonts/ui` and the disposable
/// `fonts/custom_cache`), shallowest first then by path, as repository-relative paths.
fn repo_font_files(paths: &CorpusPaths) -> Result<Vec<String>, String> {
    fn walk(dir: &Path, repo: &Path, out: &mut Vec<String>) -> Result<(), String> {
        let entries = std::fs::read_dir(dir).map_err(|err| format!("cannot list {}: {err}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|err| format!("cannot list {}: {err}", dir.display()))?;
            let path = entry.path();
            let relative = path
                .strip_prefix(repo)
                .map_err(|err| format!("{} is outside the repository: {err}", path.display()))?
                .to_string_lossy()
                .replace('\\', "/");
            if path.is_dir() {
                if relative != "fonts/ui" && relative != "fonts/custom_cache" {
                    walk(&path, repo, out)?;
                }
            } else {
                let extension = path.extension().map(|ext| ext.to_string_lossy().to_ascii_lowercase());
                if matches!(extension.as_deref(), Some("ttf" | "otf" | "ttc")) {
                    out.push(relative);
                }
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    walk(&paths.repo.join("fonts"), &paths.repo, &mut files)?;
    // Top-level `fonts/` first, so a byte-identical copy in `fonts/groups/*` dedupes onto
    // the top-level file (the font the typing tab lists under its own name).
    files.sort_by(|left, right| (left.matches('/').count(), left).cmp(&(right.matches('/').count(), right)));
    Ok(files)
}

/// Id of a repository font: its stem, prefixed by its group directory for `fonts/groups/*`.
fn repo_subject_id(relative: &str) -> String {
    let path = Path::new(relative);
    let stem = path.file_stem().map(|stem| slug(&stem.to_string_lossy())).unwrap_or_default();
    let parent = path.parent().map(|parent| parent.to_string_lossy().into_owned()).unwrap_or_default();
    match parent.strip_prefix("fonts/groups/") {
        Some(group) => format!("g-{}-{stem}", slug(group)),
        None => stem,
    }
}

/// Repository fonts (deduplicated by SHA-256, first path wins), the `fonts/ui` faces and the
/// ellipsis fixture.
fn discover_subjects(paths: &CorpusPaths) -> Result<Vec<SubjectSpec>, String> {
    let mut subjects: Vec<SubjectSpec> = Vec::new();
    let mut seen_hashes = HashMap::new();
    for relative in repo_font_files(paths)? {
        let bytes = std::fs::read(paths.repo.join(&relative)).map_err(|err| format!("cannot read {relative}: {err}"))?;
        let mut id = repo_subject_id(&relative);
        while subjects.iter().any(|existing| existing.id == id) {
            id.push_str("-x");
        }
        let spec = subject(id, SubjectKind::RepoFile, relative.clone(), &bytes)?;
        if let Some(first) = seen_hashes.get(&spec.sha256) {
            println!("generate: {relative} duplicates {first}; skipped");
            continue;
        }
        seen_hashes.insert(spec.sha256.clone(), relative);
        subjects.push(spec);
    }
    for &(id, relative, kind) in UI_SUBJECTS {
        let bytes = std::fs::read(paths.repo.join(relative)).map_err(|err| format!("cannot read {relative}: {err}"))?;
        subjects.push(subject(id.to_string(), kind, relative.to_string(), &bytes)?);
    }
    let fixture = std::fs::read(paths.repo.join(FIXTURE_ELLIPSIS)).map_err(|err| format!("cannot read {FIXTURE_ELLIPSIS}: {err}"))?;
    subjects.push(subject("fixture-ellipsis".to_string(), SubjectKind::Fixture, FIXTURE_ELLIPSIS.to_string(), &fixture)?);
    Ok(subjects)
}

/// Compiles every `HYBRIDS` entry (full face) and freezes its bytes as
/// `<corpus>/fonts/<id>.ttf`; later runs render from those bytes and never recompile.
fn compile_hybrids(paths: &CorpusPaths) -> Result<Vec<SubjectSpec>, String> {
    let fonts_dir = paths.corpus.join("fonts");
    std::fs::create_dir_all(&fonts_dir).map_err(|err| format!("cannot create {}: {err}", fonts_dir.display()))?;
    let never = AtomicBool::new(false);
    let mut out = Vec::new();
    for plan in HYBRIDS {
        let datas = plan
            .sources
            .iter()
            .map(|(relative, _)| std::fs::read(paths.repo.join(relative)).map_err(|err| format!("cannot read {relative}: {err}")))
            .collect::<Result<Vec<_>, _>>()?;
        let identities = datas
            .iter()
            .zip(plan.sources)
            .map(|(data, (relative, _))| face_names(data).0.ok_or_else(|| format!("{relative}: no PostScript name")))
            .collect::<Result<Vec<_>, _>>()?;
        let recipe = CustomFontRecipe {
            kind: CustomFontKind::Hybrid(HybridParams {
                sources: identities
                    .iter()
                    .zip(plan.sources)
                    .map(|(identity, &(_, weight))| HybridSource { identity: identity.clone(), weight, missing_override: None })
                    .collect(),
                missing_default: MissingGlyphPolicy::NoInfluence,
                algorithm: plan.algorithm,
                property_weights: plan.property_weights.map(|weights| {
                    weights.iter().map(|&(shape, spacing, kerning)| PropertyWeights { shape, spacing, kerning }).collect()
                }),
            }),
        };
        let sources: Vec<SourceFont<'_>> = identities
            .iter()
            .zip(&datas)
            .map(|(identity, data)| SourceFont { identity, data, face_index: 0, user_kerning: &[] })
            .collect();
        let started = std::time::Instant::now();
        let compiled = compile(&recipe, &sources, CompileScope::Full, &|_, _| {}, &never)
            .map_err(|err| format!("{}: compile failed: {err}", plan.id))?;
        println!("generate: {} compiled in {:.1} s ({} bytes)", plan.id, started.elapsed().as_secs_f64(), compiled.bytes.len());
        let relative = format!("fonts/{}.ttf", plan.id);
        let target = paths.corpus.join(&relative);
        std::fs::write(&target, &compiled.bytes).map_err(|err| format!("cannot write {}: {err}", target.display()))?;
        let mut spec = subject(plan.id.to_string(), SubjectKind::Hybrid, relative, &compiled.bytes)?;
        spec.recipe = Some(recipe.to_json());
        spec.hybrid_sources = plan.sources.iter().map(|(relative, _)| (*relative).to_string()).collect();
        out.push(spec);
    }
    Ok(out)
}

/// Pixels of a one-pixel-per-column chain for the custom RASTER line source: exactly one
/// pixel per image column, 8-connected (see `render_gallery`'s `raster_line_pixels` for why).
fn raster_chain(first: u32, last: u32, y_of: impl Fn(f32) -> f32) -> Vec<(u32, u32)> {
    (first..=last)
        .filter_map(|x| {
            let y = y_of(rng_frame(x)).round();
            // The curves below stay inside the 900x420 canvas, so the value is a small
            // non-negative integer and the float-to-int conversion is exact.
            (y.is_finite() && (0.0..420.0).contains(&y)).then_some((x, y as u32))
        })
        .collect()
}

/// Writes the two raster-line layout images under `<corpus>/inputs/` (frozen inputs).
fn write_raster_inputs(paths: &CorpusPaths) -> Result<[String; 2], String> {
    let inputs = paths.corpus.join("inputs");
    std::fs::create_dir_all(&inputs).map_err(|err| format!("cannot create {}: {err}", inputs.display()))?;
    let arc = raster_chain(180, 720, |x| 640.0 - (520.0_f32 * 520.0 - (x - 450.0) * (x - 450.0)).sqrt());
    let wave = raster_chain(100, 800, |x| 200.0 + 60.0 * (std::f32::consts::TAU * (x - 100.0) / 700.0).sin());
    let mut names = [String::new(), String::new()];
    for (slot, (name, pixels)) in [("raster_arc.png", arc), ("raster_wave.png", wave)].into_iter().enumerate() {
        let mut image = image::RgbaImage::new(900, 420);
        for (index, (x, y)) in pixels.into_iter().enumerate() {
            let alpha = if index == 0 { 255 } else { 128 };
            image.put_pixel(x, y, image::Rgba([255, 0, 0, alpha]));
        }
        let target = inputs.join(name);
        image.save(&target).map_err(|err| format!("cannot write {}: {err}", target.display()))?;
        names[slot] = format!("inputs/{name}");
    }
    Ok(names)
}

/// The fixed extras: right-to-left Hebrew and Arabic, the two raster-line layouts and the
/// ellipsis-ligature fixture with and without `force_remove_ellipsis_glyph`.
fn extra_cases(seed: u64, raster_inputs: &[String; 2]) -> Vec<CaseSpec> {
    let mut cases = Vec::new();
    let mut push = |id: &str, slot: &str, subject: &str, build: &dyn Fn(&mut Rng) -> ParamsSpec| {
        let id = format!("extra__{id}");
        let mut rng = Rng::for_case(seed, &id);
        let params = build(&mut rng);
        cases.push(CaseSpec {
            id,
            group: EXTRAS_GROUP.to_string(),
            slot: slot.to_string(),
            subject: subject.to_string(),
            language: "en".to_string(),
            custom_kerning: Vec::new(),
            params,
        });
    };
    for (index, text) in texts::HEBREW_SAMPLES.iter().enumerate() {
        push(&format!("rtl_hebrew_{}", index + 1), "x_rtl", "ui-hebrew", &|rng| {
            let mut params = common(rng, (*text).to_string(), 64.0);
            params.align_bias = 1.0;
            params
        });
    }
    for (index, text) in texts::ARABIC_SAMPLES.iter().enumerate() {
        push(&format!("rtl_arabic_{}", index + 1), "x_rtl", "ui-arabic", &|rng| {
            let mut params = common(rng, (*text).to_string(), 64.0);
            params.align_bias = 1.0;
            params
        });
    }
    for (index, image) in raster_inputs.iter().enumerate() {
        push(&format!("raster_lines_{}", index + 1), "x_raster_lines", "prostoy-v2", &|rng| {
            let lang = Lang::coin(rng);
            let count = rng.int(1, 2);
            let text = phrases(rng, lang, count, " ");
            let mut params = common(rng, text, 48.0);
            params.text_layout_mode = LayoutModeSpec::CustomRasterLines;
            params.raster_lines_image = Some(image.clone());
            params
        });
    }
    for (name, remove) in [("ellipsis_kept", false), ("ellipsis_removed", true)] {
        push(name, "x_ellipsis", "fixture-ellipsis", &|_| {
            let mut params = neutral("Wait... what... ok...".to_string());
            params.replace_ellipsis_with_dots = true;
            params.force_remove_ellipsis_glyph = remove;
            params.width_px = 900;
            params
        });
    }
    cases
}

/// Runs `generate`: refuses an existing manifest, otherwise builds and writes the corpus.
///
/// # Errors
/// A font that cannot be read or compiled, an output that cannot be written, or an existing
/// manifest (a corpus is generated once; delete its directory to start over).
pub fn run(paths: &CorpusPaths, seed: u64) -> Result<(), String> {
    let manifest_path = paths.manifest();
    if manifest_path.exists() {
        return Err(format!("{} already exists; a corpus is generated once (delete the directory to start over)", manifest_path.display()));
    }
    std::fs::create_dir_all(&paths.corpus).map_err(|err| format!("cannot create {}: {err}", paths.corpus.display()))?;
    let stack = ms_fonts::stack().ok_or("the bundled fonts/ui stack was not found")?;
    let ui_stack_root = stack
        .root()
        .strip_prefix(&paths.repo)
        .map_err(|_| format!("bundled stack {} is outside the repository", stack.root().display()))?
        .to_string_lossy()
        .into_owned();

    let mut subjects = discover_subjects(paths)?;
    subjects.extend(compile_hybrids(paths)?);
    let raster_inputs = write_raster_inputs(paths)?;

    let mut cases: Vec<CaseSpec> = subjects
        .iter()
        .filter(|subject| subject.kind != SubjectKind::Fixture)
        .flat_map(|subject| slot_cases(seed, subject))
        .collect();
    cases.extend(extra_cases(seed, &raster_inputs));

    let known: BTreeSet<&str> = subjects.iter().map(|subject| subject.id.as_str()).collect();
    if let Some(orphan) = cases.iter().find(|case| !known.contains(case.subject.as_str())) {
        return Err(format!("case {} names unknown subject {}", orphan.id, orphan.subject));
    }
    let manifest = Manifest { harness_version: HARNESS_VERSION, seed, ui_stack_root, subjects, cases };
    write_json(&manifest_path, &manifest)?;
    println!(
        "generate: {} subjects, {} cases -> {}",
        manifest.subjects.len(),
        manifest.cases.len(),
        manifest_path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::slug;

    #[test]
    fn slug_transliterates_and_collapses() {
        assert_eq!(slug("простой V2"), "prostoy-v2");
        assert_eq!(slug("d_CCTimSaleBrush Italic"), "d-cctimsalebrush-italic");
        assert_eq!(slug("Дёрганный"), "dyorgannyy");
    }
}
