/*
File: crates/ms-sysprobe/src/ai_models/external_catalog/watermark.rs

Purpose:
The watermark-removal part of the pinned external catalog: for each of the three networks
(SLBR, WDNet, SplitNet) the checkpoint on Google Drive and the upstream network code on GitHub,
which is fetched as data and never vendored (none of the repositories carries a licence). The
parent `external_catalog.rs` re-exports every public item.

Key items:
- `WatermarkModel`: typed network selector with its persisted key.
- `WATERMARK_*_WEIGHTS`: the checkpoint statics.
- `watermark_weights_spec`, `watermark_code_spec`, `watermark_package_specs`: the lookups.
- `watermark_specs`: every spec, for `all_specs()`.
- `WatermarkSpecRole` + `watermark_spec_role`: reverse lookup spec id -> typed role.

Notes:
- `modules/ai_backend/watermark/code_manifest.json` is the ONE owner of the code pins (repository,
  commit, per-file size + sha256 + import name). The backend reads the same file at load time,
  because downloaded code is executed: hash mismatch is a hard refusal there. Rust embeds it with
  `include_str!`, so the pin the app downloads and the pin the backend verifies cannot differ.
- A malformed manifest is refused by a test here, never by a runtime panic: at runtime the code
  specs of an unparsable manifest are simply absent, logged once.
- `modules/ai_backend/watermark/checkpoint_sizes.json` is the ONE owner of the checkpoint sizes:
  a JSON array the backend parses that is also a Rust array expression, so `include!` gives this
  file constants and the statics stay statics (the manifest could not: it is parsed at runtime and
  may fail). The sha256 of a checkpoint stays here: the backend never hashes one.
- Layout: exactly what the backend's former download wrote, so an existing install is adopted by
  hash: `<side_models>/WatermarkRemoval/<id>/<checkpoint>` and `<id>/src/<upstream path>`. The
  upstream paths are the remote paths too, so the code spec's directory is `<id>/src`. Every spec
  is `DirLayout::Shared`, as the code folder sits inside the checkpoint's.
*/

use std::collections::BTreeMap;
use std::sync::OnceLock;

use serde::Deserialize;

use crate::ai_models::external::{DirLayout, ExternalFile, ExternalModelSpec, ExternalSource, is_lower_hex, is_safe_component};

/// The upstream code pins, shared with the backend's loader (see the file header).
const CODE_MANIFEST: &str = include_str!("../../../../../modules/ai_backend/watermark/code_manifest.json");
/// The exact size of each checkpoint in bytes, in [`WatermarkModel::ALL`] order, shared with the
/// backend's run gate (see the file header).
const CHECKPOINT_SIZES: [u64; WatermarkModel::ALL.len()] = include!("../../../../../modules/ai_backend/watermark/checkpoint_sizes.json");
/// The models' root, relative to `side_models` (`ms_config::watermark_removal_dir`; a catalog
/// test checks the agreement).
const WATERMARK_DIR: &str = "WatermarkRemoval";

/// One watermark-removal network.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum WatermarkModel {
    /// SLBR, the default.
    #[default]
    Slbr,
    /// WDNet.
    Wdnet,
    /// SplitNet.
    SplitNet,
}

impl WatermarkModel {
    /// Every network, in catalog order (the backend's `MODEL_IDS`).
    pub const ALL: [Self; 3] = [Self::Slbr, Self::Wdnet, Self::SplitNet];

    /// Stable persistence / protocol id, also the model's directory name. Never renamed.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Slbr => "slbr",
            Self::Wdnet => "wdnet",
            Self::SplitNet => "splitnet",
        }
    }

    /// The product name, shown as is in every language.
    #[must_use]
    pub const fn product_name(self) -> &'static str {
        match self {
            Self::Slbr => "SLBR",
            Self::Wdnet => "WDNet",
            Self::SplitNet => "SplitNet",
        }
    }

    /// Parses a persisted key; `None` for an unknown one, the caller decides the fallback.
    #[must_use]
    pub fn from_key(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|model| model.key() == raw)
    }
}

/// The checkpoint of SLBR.
static WATERMARK_SLBR_WEIGHTS_FILES: [ExternalFile; 1] = [ExternalFile::direct("model_best.pth.tar", CHECKPOINT_SIZES[0], "be5c0a89513803c8ce56b1768e0c6296900f6ef76df8cbda12900324f9b1caf9")];
/// The checkpoint of WDNet.
static WATERMARK_WDNET_WEIGHTS_FILES: [ExternalFile; 1] = [ExternalFile::direct("WDNet_G.pkl", CHECKPOINT_SIZES[1], "0156ef376692c911e4804d7226656c9fd395c84ff63ef99411e7b4d5b779686f")];
/// The checkpoint of SplitNet.
static WATERMARK_SPLITNET_WEIGHTS_FILES: [ExternalFile; 1] = [ExternalFile::direct("27kpng_model_best.pth.tar", CHECKPOINT_SIZES[2], "46de16a8a38e4be2c72ac0d8f9971de885fd83c8e8c498d78d0217c05c500719")];

/// The SLBR checkpoint, published by its authors on Google Drive.
pub static WATERMARK_SLBR_WEIGHTS: ExternalModelSpec = ExternalModelSpec {
    id: "watermark_slbr_weights",
    source: ExternalSource::GoogleDrive { file_id: "1uTCzubnWZtu3HIXaK8xsXX-7x302ss13" },
    dir: "WatermarkRemoval/slbr",
    layout: DirLayout::Shared,
    files: &WATERMARK_SLBR_WEIGHTS_FILES,
};

/// The WDNet checkpoint, published by its authors on Google Drive.
pub static WATERMARK_WDNET_WEIGHTS: ExternalModelSpec = ExternalModelSpec {
    id: "watermark_wdnet_weights",
    source: ExternalSource::GoogleDrive { file_id: "1Tv0iM3ZbM0j3akP9uI1myC18IUnyDNjL" },
    dir: "WatermarkRemoval/wdnet",
    layout: DirLayout::Shared,
    files: &WATERMARK_WDNET_WEIGHTS_FILES,
};

/// The SplitNet checkpoint, published by its authors on Google Drive.
pub static WATERMARK_SPLITNET_WEIGHTS: ExternalModelSpec = ExternalModelSpec {
    id: "watermark_splitnet_weights",
    source: ExternalSource::GoogleDrive { file_id: "1KpSJ6385CHN6WlAINqB3CYrJdleQTJBc" },
    dir: "WatermarkRemoval/splitnet",
    layout: DirLayout::Shared,
    files: &WATERMARK_SPLITNET_WEIGHTS_FILES,
};

/// One upstream repository of the code manifest.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestRepo {
    owner: String,
    repo: String,
    /// Full 40-hex commit: a branch name would change what the user executes.
    commit: String,
    /// In dependency order, the order the backend executes them.
    files: Vec<ManifestFile>,
}

/// One upstream source file of the code manifest.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestFile {
    /// Path relative to the repository root, reproduced under the code folder.
    path: String,
    size: u64,
    /// Lowercase hex sha256.
    sha256: String,
    /// The module name the backend executes the file as; only checked here.
    module: String,
}

/// Parses the code manifest and refuses anything that could not be a pin, with the reason: a
/// model set other than [`WatermarkModel::ALL`], a commit or digest of the wrong shape, an unsafe
/// owner or repository name, an empty file list or a nameless module. A path is checked by
/// `validate_spec`, with every other spec.
fn parse_code_manifest(text: &str) -> Result<BTreeMap<String, ManifestRepo>, String> {
    let manifest: BTreeMap<String, ManifestRepo> = serde_json::from_str(text).map_err(|error| error.to_string())?;
    if manifest.len() != WatermarkModel::ALL.len() || WatermarkModel::ALL.iter().any(|model| !manifest.contains_key(model.key())) {
        return Err(format!("the models are {:?}", manifest.keys().collect::<Vec<_>>()));
    }
    for (model, repo) in &manifest {
        if !is_lower_hex(&repo.commit, 40) {
            return Err(format!("{model}: commit '{}' is not 40 lowercase hex characters", repo.commit));
        }
        if !is_safe_component(&repo.owner) || !is_safe_component(&repo.repo) {
            return Err(format!("{model}: unsafe repository name '{}/{}'", repo.owner, repo.repo));
        }
        if repo.files.is_empty() {
            return Err(format!("{model}: no files"));
        }
        for file in &repo.files {
            if !is_lower_hex(&file.sha256, 64) || file.size == 0 || file.module.is_empty() {
                return Err(format!("{model}: malformed entry for '{}'", file.path));
            }
        }
    }
    Ok(manifest)
}

/// Gives a string built once at startup the lifetime the catalog's plain-data types ask for.
fn leak(text: String) -> &'static str {
    Box::leak(text.into_boxed_str())
}

/// The code spec of one manifest row.
///
/// `ExternalModelSpec` is `'static` data everywhere else (const tables), and every consumer holds
/// `&'static` to it; the manifest is parsed at runtime, so its strings are leaked. [`code_specs`]
/// calls this once per process, so the leak is bounded by the size of the manifest.
fn build_code_spec(model: WatermarkModel, repo: &ManifestRepo) -> &'static ExternalModelSpec {
    let files = repo.files.iter().map(|file| ExternalFile::direct(leak(file.path.clone()), file.size, leak(file.sha256.clone()))).collect::<Vec<_>>();
    Box::leak(Box::new(ExternalModelSpec {
        id: leak(format!("watermark_{}_code", model.key())),
        source: ExternalSource::Url { base_url: leak(format!("https://raw.githubusercontent.com/{}/{}/{}", repo.owner, repo.repo, repo.commit)) },
        dir: leak(format!("{WATERMARK_DIR}/{}/src", model.key())),
        layout: DirLayout::Shared,
        files: Box::leak(files.into_boxed_slice()),
    }))
}

/// The code spec of every network, built from the manifest on first use. Empty when the embedded
/// manifest is malformed (a test refuses that; here it costs the download, not the process).
fn code_specs() -> &'static [(WatermarkModel, &'static ExternalModelSpec)] {
    static SPECS: OnceLock<Vec<(WatermarkModel, &'static ExternalModelSpec)>> = OnceLock::new();
    SPECS.get_or_init(|| match parse_code_manifest(CODE_MANIFEST) {
        Ok(manifest) => WatermarkModel::ALL.into_iter().filter_map(|model| manifest.get(model.key()).map(|repo| (model, build_code_spec(model, repo)))).collect(),
        Err(error) => {
            ms_log::runtime_log::log_error(format!("[ai-models] the embedded watermark code_manifest.json is invalid, the network code cannot be downloaded: {error}"));
            Vec::new()
        }
    })
}

/// The pinned checkpoint spec of `model`.
#[must_use]
pub fn watermark_weights_spec(model: WatermarkModel) -> &'static ExternalModelSpec {
    match model {
        WatermarkModel::Slbr => &WATERMARK_SLBR_WEIGHTS,
        WatermarkModel::Wdnet => &WATERMARK_WDNET_WEIGHTS,
        WatermarkModel::SplitNet => &WATERMARK_SPLITNET_WEIGHTS,
    }
}

/// The pinned upstream-code spec of `model`; `None` only for a malformed embedded manifest (a
/// catalog test keeps it `Some`).
#[must_use]
pub fn watermark_code_spec(model: WatermarkModel) -> Option<&'static ExternalModelSpec> {
    code_specs().iter().find(|(candidate, _)| *candidate == model).map(|(_, spec)| *spec)
}

/// The bundle a run of `model` needs installed: the checkpoint, then the code.
#[must_use]
pub fn watermark_package_specs(model: WatermarkModel) -> Vec<&'static ExternalModelSpec> {
    std::iter::once(watermark_weights_spec(model)).chain(watermark_code_spec(model)).collect()
}

/// Every watermark spec, per network the checkpoint then the code; `all_specs()` appends it.
#[must_use]
pub(super) fn watermark_specs() -> Vec<&'static ExternalModelSpec> {
    WatermarkModel::ALL.into_iter().flat_map(watermark_package_specs).collect()
}

/// What a watermark catalog spec is, for display: the reverse of the lookups above.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatermarkSpecRole {
    /// The checkpoint of one network.
    Weights(WatermarkModel),
    /// The upstream code of one network.
    Code(WatermarkModel),
}

/// The role of the watermark spec with this `id`; `None` for any other id.
#[must_use]
pub fn watermark_spec_role(id: &str) -> Option<WatermarkSpecRole> {
    WatermarkModel::ALL.into_iter().find_map(|model| {
        if watermark_weights_spec(model).id == id {
            Some(WatermarkSpecRole::Weights(model))
        } else if watermark_code_spec(model).is_some_and(|spec| spec.id == id) {
            Some(WatermarkSpecRole::Code(model))
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::ai_models::external::{unmarked_files_present, validate_spec};
    use crate::ai_models::external_catalog::{all_specs, join_relative};

    /// A manifest with one row shaped by the arguments and the other two networks correct.
    fn manifest_with(slbr_row: &str) -> String {
        let fine = r#"{"owner":"o","repo":"r","commit":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","files":[{"path":"a.py","size":1,"sha256":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","module":"a"}]}"#;
        format!(r#"{{"slbr":{slbr_row},"wdnet":{fine},"splitnet":{fine}}}"#)
    }

    /// A row with the given commit, sha256 and module.
    fn row(commit: &str, sha256: &str, module: &str) -> String {
        format!(r#"{{"owner":"o","repo":"r","commit":"{commit}","files":[{{"path":"a.py","size":1,"sha256":"{sha256}","module":"{module}"}}]}}"#)
    }

    #[test]
    fn the_shipped_manifest_parses_and_every_spec_validates() {
        let manifest = parse_code_manifest(CODE_MANIFEST).expect("code_manifest.json is well formed");
        let files = manifest.values().map(|repo| repo.files.len()).sum::<usize>();
        assert_eq!(files, 10, "the ten files of the three closures");
        assert_eq!(watermark_specs().len(), 6);
        for spec in watermark_specs() {
            assert!(validate_spec(spec).is_ok(), "{}: {:?}", spec.id, validate_spec(spec));
            assert_eq!(spec.layout, DirLayout::Shared, "{}", spec.id);
            assert_eq!(spec.gated_repo(), None, "{}", spec.id);
            assert!(all_specs().iter().any(|listed| std::ptr::eq(*listed, spec)), "{}", spec.id);
        }
        for model in WatermarkModel::ALL {
            assert!(watermark_code_spec(model).is_some(), "{model:?}");
        }
    }

    #[test]
    fn malformed_manifests_are_refused() {
        let commit = "a".repeat(40);
        let sha = "b".repeat(64);
        assert!(parse_code_manifest(&manifest_with(&row(&commit, &sha, "m"))).is_ok());
        for bad in [
            row("main", &sha, "m"),
            row(&"A".repeat(40), &sha, "m"),
            row(&commit, "abc", "m"),
            row(&commit, &"B".repeat(64), "m"),
            row(&commit, &sha, ""),
            r#"{"owner":"o","repo":"r","commit":"x","files":[]}"#.to_owned(),
            r#"{"owner":"..","repo":"r","commit":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","files":[]}"#.to_owned(),
            r#"{"owner":"o","repo":"r","commit":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","files":[],"extra":1}"#.to_owned(),
        ] {
            assert!(parse_code_manifest(&manifest_with(&bad)).is_err(), "{bad}");
        }
        assert!(parse_code_manifest("{}").is_err(), "no models");
        assert!(parse_code_manifest("not json").is_err());
        let extra = manifest_with(&row(&commit, &sha, "m")).replacen('{', &format!("{{\"other\":{},", row(&commit, &sha, "m")), 1);
        assert!(parse_code_manifest(&extra).is_err(), "a fourth model");
    }

    #[test]
    fn keys_round_trip() {
        assert_eq!(WatermarkModel::default().key(), "slbr");
        for model in WatermarkModel::ALL {
            assert_eq!(WatermarkModel::from_key(model.key()), Some(model));
        }
        assert_eq!(WatermarkModel::from_key("unknown"), None);
    }

    /// A size read in the wrong order would refuse every download of that checkpoint.
    #[test]
    fn each_checkpoint_takes_its_own_size() {
        let sizes = WatermarkModel::ALL.map(|model| watermark_weights_spec(model).files[0].size);
        assert_eq!(sizes, [85_707_015, 84_295_087, 130_581_464]);
    }

    #[test]
    fn roles_round_trip() {
        for model in WatermarkModel::ALL {
            assert_eq!(watermark_spec_role(watermark_weights_spec(model).id), Some(WatermarkSpecRole::Weights(model)));
            let code = watermark_code_spec(model).expect("the manifest parses");
            assert_eq!(watermark_spec_role(code.id), Some(WatermarkSpecRole::Code(model)));
        }
        assert_eq!(watermark_spec_role("flux1_fill_components"), None);
    }

    #[test]
    fn weights_come_from_drive_and_code_from_the_pinned_commit() {
        for model in WatermarkModel::ALL {
            assert!(matches!(watermark_weights_spec(model).source, ExternalSource::GoogleDrive { .. }), "{model:?}");
            let code = watermark_code_spec(model).expect("the manifest parses");
            let ExternalSource::Url { base_url } = code.source else { panic!("{} is not a URL source", code.id) };
            assert!(base_url.starts_with("https://raw.githubusercontent.com/"), "{base_url}");
            assert!(is_lower_hex(base_url.rsplit('/').next().unwrap_or_default(), 40), "{base_url}");
        }
        let bundle = watermark_package_specs(WatermarkModel::SplitNet).iter().map(|spec| spec.id).collect::<Vec<_>>();
        assert_eq!(bundle, ["watermark_splitnet_weights", "watermark_splitnet_code"]);
    }

    /// The directories are the backend's `model_dir` and `code_root`.
    #[test]
    fn directories_agree_with_ms_config() {
        let side = ms_config::side_models_dir();
        for model in WatermarkModel::ALL {
            let model_dir = ms_config::watermark_removal_dir().join(model.key());
            assert_eq!(watermark_weights_spec(model).local_dir(&side), model_dir);
            assert_eq!(watermark_code_spec(model).map(|spec| spec.local_dir(&side)), Some(model_dir.join("src")));
        }
    }

    #[test]
    fn totals_match_the_pinned_tables() {
        assert_eq!(WATERMARK_SLBR_WEIGHTS.total_bytes(), 85_707_015);
        assert_eq!(WATERMARK_WDNET_WEIGHTS.total_bytes(), 84_295_087);
        assert_eq!(WATERMARK_SPLITNET_WEIGHTS.total_bytes(), 130_581_464);
        let code = |model| watermark_code_spec(model).map(ExternalModelSpec::total_bytes);
        assert_eq!(code(WatermarkModel::Slbr), Some(31_019));
        assert_eq!(code(WatermarkModel::Wdnet), Some(14_871));
        assert_eq!(code(WatermarkModel::SplitNet), Some(46_983));
    }

    /// Adoption contract: a tree shaped like the backend's former download reads as
    /// present-unmarked for both specs of the network on disk, and for no other.
    #[test]
    fn an_unmarked_install_is_adoptable() {
        let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("temp dir: {error}"));
        let root = temp.path();
        for spec in watermark_package_specs(WatermarkModel::Slbr) {
            create_sparse_files(root, spec);
            assert!(unmarked_files_present(root, spec), "{}", spec.id);
        }
        assert!(root.join("WatermarkRemoval/slbr/src/src/networks/resunet.py").is_file(), "the doubled src of the backend's layout");
        for spec in watermark_package_specs(WatermarkModel::Wdnet) {
            assert!(!unmarked_files_present(root, spec), "{}", spec.id);
        }
    }

    /// Creates every file of `spec` under `root` sparse, at its exact pinned size.
    fn create_sparse_files(root: &Path, spec: &ExternalModelSpec) {
        let dir = spec.local_dir(root);
        for file in spec.files {
            let path = join_relative(&dir, file.path);
            let parent = path.parent().map(Path::to_path_buf).unwrap_or_default();
            std::fs::create_dir_all(&parent).unwrap_or_else(|error| panic!("create {}: {error}", parent.display()));
            let handle = std::fs::File::create(&path).unwrap_or_else(|error| panic!("create {}: {error}", path.display()));
            handle.set_len(file.size).unwrap_or_else(|error| panic!("set_len {}: {error}", path.display()));
        }
    }
}
