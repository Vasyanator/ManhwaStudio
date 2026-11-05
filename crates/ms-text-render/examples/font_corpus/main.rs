/*
File: crates/ms-text-render/examples/font_corpus/main.rs

Purpose:
Visual-regression corpus of the production text renderer across a dependency upgrade
(cosmic-text / swash / skrifa). Renders every font of `fonts/` (plus `fonts/ui` faces and
frozen hybrid custom fonts) through `ms_text_render::render_text_to_image` with seeded,
RECORDED parameters, so a later run with an upgraded dependency renders exactly the same
inputs and can be compared pixel by pixel. The harness needs no edit between runs.

Usage (from the repository root; the corpus directory must be outside the repository):
  cargo run --release -p ms-text-render --example font_corpus -- generate <corpus> [--seed N]
  cargo run --release -p ms-text-render --example font_corpus -- render <corpus> --run <label> [--reverse] [--jobs N]
  cargo run --release -p ms-text-render --example font_corpus -- compare <corpus> <runA> <runB>

Key items:
- `CorpusPaths`: repository root + corpus directory, and the layout under the corpus.
- `main` / `run`: argument parsing and dispatch; `render-group` is the internal child mode.
- `sha256_hex`, `write_json`, `read_json`: shared helpers of the submodules.
- Submodules: `spec` (manifest format), `texts` (text pools), `slots` (seeded case
  parameters), `generate`, `render`, `compare`.

Notes:
Refuses to run unless the current directory is the repository root (the bundled
`fonts/ui` stack and the font paths resolve from there) and refuses a corpus inside the
repository. Never opens a user `.db`; writes only under the corpus directory.
*/

mod compare;
mod generate;
mod render;
mod slots;
mod spec;
mod texts;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use sha2::{Digest, Sha256};

/// Seed used when `generate` gets no `--seed`.
const DEFAULT_SEED: u64 = 20_261_105;

/// The repository root and the corpus directory, both canonical.
#[derive(Debug, Clone)]
pub struct CorpusPaths {
    pub repo: PathBuf,
    pub corpus: PathBuf,
}

impl CorpusPaths {
    /// Validates the working directory and the corpus location.
    ///
    /// # Errors
    /// The current directory is not this repository's root, or the corpus lies inside it.
    fn new(corpus: &str) -> Result<Self, String> {
        let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .map_err(|err| format!("cannot resolve the repository root: {err}"))?;
        let cwd = std::env::current_dir()
            .and_then(|dir| dir.canonicalize())
            .map_err(|err| format!("cannot resolve the current directory: {err}"))?;
        if cwd != repo {
            return Err(format!("run from the repository root {} (current directory: {})", repo.display(), cwd.display()));
        }
        std::fs::create_dir_all(corpus).map_err(|err| format!("cannot create corpus directory {corpus}: {err}"))?;
        let corpus = Path::new(corpus)
            .canonicalize()
            .map_err(|err| format!("cannot resolve corpus directory {corpus}: {err}"))?;
        if corpus.starts_with(&repo) {
            return Err(format!("the corpus {} must be outside the repository", corpus.display()));
        }
        Ok(Self { repo, corpus })
    }

    /// `<corpus>/manifest.json`.
    #[must_use]
    pub fn manifest(&self) -> PathBuf {
        self.corpus.join("manifest.json")
    }

    /// `<corpus>/runs/<label>`.
    #[must_use]
    pub fn run_dir(&self, label: &str) -> PathBuf {
        self.corpus.join("runs").join(label)
    }
}

/// Lower-case hex SHA-256 of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Writes `value` as pretty JSON to `path`.
///
/// # Errors
/// Serialization or the write failed.
pub fn write_json<T: serde::Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|err| format!("cannot serialize {}: {err}", path.display()))?;
    std::fs::write(path, text).map_err(|err| format!("cannot write {}: {err}", path.display()))
}

/// Reads JSON of type `T` from `path`.
///
/// # Errors
/// The file cannot be read or does not parse as `T`.
pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, String> {
    let text = std::fs::read_to_string(path).map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    serde_json::from_str(&text).map_err(|err| format!("cannot parse {}: {err}", path.display()))
}

/// Reads and version-checks the manifest of `paths`.
///
/// # Errors
/// Missing or unreadable manifest, or one written by another harness version.
pub fn load_manifest(paths: &CorpusPaths) -> Result<spec::Manifest, String> {
    let manifest: spec::Manifest = read_json(&paths.manifest())?;
    if manifest.harness_version != spec::HARNESS_VERSION {
        return Err(format!(
            "manifest harness_version {} differs from this harness ({}); use the matching harness",
            manifest.harness_version,
            spec::HARNESS_VERSION
        ));
    }
    Ok(manifest)
}

const USAGE: &str = "usage: font_corpus generate <corpus> [--seed N]\n       font_corpus render <corpus> --run <label> [--reverse] [--jobs N]\n       font_corpus compare <corpus> <runA> <runB>";

/// Value of `--name <value>` in `args`, if present.
fn flag_value<'a>(args: &'a [String], name: &str) -> Result<Option<&'a str>, String> {
    match args.iter().position(|arg| arg == name) {
        Some(index) => args.get(index + 1).map(String::as_str).map(Some).ok_or_else(|| format!("{name} needs a value")),
        None => Ok(None),
    }
}

fn run(args: &[String]) -> Result<(), String> {
    let (Some(command), Some(corpus)) = (args.first(), args.get(1)) else {
        return Err(USAGE.to_string());
    };
    let paths = CorpusPaths::new(corpus)?;
    let rest = &args[2..];
    match command.as_str() {
        "generate" => {
            let seed = flag_value(rest, "--seed")?
                .map(|raw| raw.parse::<u64>().map_err(|err| format!("bad --seed {raw}: {err}")))
                .transpose()?
                .unwrap_or(DEFAULT_SEED);
            generate::run(&paths, seed)
        }
        "render" => {
            let label = flag_value(rest, "--run")?.ok_or("render needs --run <label>")?;
            let jobs = flag_value(rest, "--jobs")?
                .map(|raw| raw.parse::<usize>().map_err(|err| format!("bad --jobs {raw}: {err}")))
                .transpose()?
                .unwrap_or(4)
                .max(1);
            render::run(&paths, label, rest.iter().any(|arg| arg == "--reverse"), jobs)
        }
        "render-group" => {
            let label = flag_value(rest, "--run")?.ok_or("render-group needs --run <label>")?;
            let group = flag_value(rest, "--group")?.ok_or("render-group needs --group <id>")?;
            render::run_group(&paths, label, group)
        }
        "compare" => {
            let (Some(run_a), Some(run_b)) = (rest.first(), rest.get(1)) else {
                return Err(USAGE.to_string());
            };
            compare::run(&paths, run_a, run_b)
        }
        other => Err(format!("unknown command {other}\n{USAGE}")),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("font_corpus: {err}");
            ExitCode::FAILURE
        }
    }
}
