/*
File: crates/ms-sysprobe/src/ai_models/external_catalog/flux1_fill.rs

Purpose:
The FLUX.1 Fill part of the pinned external catalog: one spec per GGUF transformer quant
(`YarvixPA/FLUX.1-Fill-dev-GGUF`) and one spec for the diffusers components the pipeline loads
next to it (`ostris/Flex.1-alpha`: VAE, CLIP, T5, tokenizers, scheduler, no transformer). The
parent `external_catalog.rs` re-exports every public item.

Key items:
- `FLUX1_FILL_COMPONENTS`, `FLUX1_FILL_GGUF_*`: the statics.
- `flux1_fill_gguf_spec`: the download target of one `ms_config::Flux1FillQuant`.
- `flux1_fill_package_specs`: the bundle (components + quant) a run needs.
- `Flux1FillSpecRole` + `flux1_fill_spec_role`: reverse lookup spec id -> typed role.

Notes:
- Layout: exactly what the backend's former download wrote, so an existing install is adopted
  by hash, never refetched: the GGUF files in `<side_models>/FLUX.1-Fill-dev-GGUF/`
  (`ms_config::flux_fill_dir`), the components in its `components/` subfolder at their
  repository paths (`ms_config::flux_fill_components_dir`). Every spec is `DirLayout::Shared`:
  the quants share one directory.
- Both repositories are open. The transformer's config is vendored in the backend, so nothing
  here touches the gated `black-forest-labs/FLUX.1-Fill-dev` repository.
- Pins: `tools/model_pins/compute_pins.py` (`sha_from_tree`): LFS files from the tree listing at
  the commit, small files hashed after download.
*/

use ms_config::Flux1FillQuant;

use crate::ai_models::external::{DirLayout, ExternalFile, ExternalModelSpec, ExternalSource};

/// The GGUF quants' directory, relative to `side_models` (`ms_config::flux_fill_dir`; a catalog
/// test checks the agreement).
const FLUX1_FILL_DIR: &str = "FLUX.1-Fill-dev-GGUF";
/// The diffusers components' directory, relative to `side_models`
/// (`ms_config::flux_fill_components_dir`).
const FLUX1_FILL_COMPONENTS_DIR: &str = "FLUX.1-Fill-dev-GGUF/components";
/// The GGUF quantizations of FLUX.1-Fill-dev.
const FLUX1_FILL_GGUF_SOURCE: ExternalSource = ExternalSource::HuggingFace { repo_id: "YarvixPA/FLUX.1-Fill-dev-GGUF", revision: "78b83f1da140a4dcd6466580516544e1f6effe3e", gated: false };
/// The open repository the diffusers components come from.
const FLUX1_FILL_COMPONENTS_SOURCE: ExternalSource = ExternalSource::HuggingFace { repo_id: "ostris/Flex.1-alpha", revision: "5dd0b1bc2a9421b891abcf7c9218993f696dd550", gated: false };

static FLUX1_FILL_COMPONENTS_FILES: [ExternalFile; 18] = [
    ExternalFile::direct("model_index.json", 578, "d9ea91866fcfab9391dbe584a3e05d75d771bb296663aefad096f6e43daea941"),
    ExternalFile::direct("scheduler/scheduler_config.json", 274, "674c178e7acaf66f348429bf1179a06528d714d0171e11948b4a122906be5f24"),
    ExternalFile::direct("text_encoder/config.json", 616, "102ca3dc04d69b99cdd6104744cc640ca89527d1154945846dc2b37412363751"),
    ExternalFile::direct("text_encoder/model.safetensors", 246_144_352, "893d67a23f4693ed42cdab4cbad7fe3e727cf59609c40da28a46b5470f9ed082"),
    ExternalFile::direct("text_encoder_2/config.json", 798, "40786c6c54c64f22975fed7dc94086144e9e601c723cfc43439590b6d3bf9c64"),
    ExternalFile::direct("text_encoder_2/model-00001-of-00002.safetensors", 4_994_582_224, "ec87bffd1923e8b2774a6d240c922a41f6143081d52cf83b8fe39e9d838c893e"),
    ExternalFile::direct("text_encoder_2/model-00002-of-00002.safetensors", 4_530_066_360, "a5640855b301fcdbceddfa90ae8066cd9414aff020552a201a255ecf2059da00"),
    ExternalFile::direct("text_encoder_2/model.safetensors.index.json", 19_885, "3bacec0f0cf392399d4a385908f67dd73df99c9e9cfee669f148858ba9fbdb0a"),
    ExternalFile::direct("tokenizer/merges.txt", 524_619, "9fd691f7c8039210e0fced15865466c65820d09b63988b0174bfe25de299051a"),
    ExternalFile::direct("tokenizer/special_tokens_map.json", 588, "2cdb3b8331a60c92fc1e55a13e9fd61fd2293c5a51275fdcccd62b780052530e"),
    ExternalFile::direct("tokenizer/tokenizer_config.json", 705, "6bdcee9ccce2a16ca2b4c0c5ed00b42c50ea225f4472a8c4c1e963a2902c2881"),
    ExternalFile::direct("tokenizer/vocab.json", 1_059_962, "e089ad92ba36837a0d31433e555c8f45fe601ab5c221d4f607ded32d9f7a4349"),
    ExternalFile::direct("tokenizer_2/special_tokens_map.json", 2_543, "7a1985a994c41886db38c719d2a3d2f40606663cc19d7c5d6a85d349320e06d2"),
    ExternalFile::direct("tokenizer_2/spiece.model", 791_656, "d60acb128cf7b7f2536e8f38a5b18a05535c9e14c7a355904270e15b0945ea86"),
    ExternalFile::direct("tokenizer_2/tokenizer.json", 2_424_235, "f5dfec163765e18e270537fe896c49f5fad74db1525641d9b255a3008b999596"),
    ExternalFile::direct("tokenizer_2/tokenizer_config.json", 20_817, "1a3d2db64215ed77854dd4208aac5f8361c1b5471cabd19c0ef1472d1a895eb0"),
    ExternalFile::direct("vae/config.json", 820, "8b49021626b5cfd218458dd1f179961acf28ee093260fedf7cc7e31c8ebb90e3"),
    ExternalFile::direct("vae/diffusion_pytorch_model.safetensors", 167_666_902, "f5b59a26851551b67ae1fe58d32e76486e1e812def4696a4bea97f16604d40a3"),
];

/// The diffusers components of a FLUX.1 Fill pipeline (`ostris/Flex.1-alpha`, about 10 GB):
/// everything but the transformer, which is one of the GGUF specs.
pub static FLUX1_FILL_COMPONENTS: ExternalModelSpec = ExternalModelSpec {
    id: "flux1_fill_components",
    source: FLUX1_FILL_COMPONENTS_SOURCE,
    dir: FLUX1_FILL_COMPONENTS_DIR,
    layout: DirLayout::Shared,
    files: &FLUX1_FILL_COMPONENTS_FILES,
};

static FLUX1_FILL_GGUF_Q3_K_S_FILES: [ExternalFile; 1] = [ExternalFile::direct("flux1-fill-dev-Q3_K_S.gguf", 5_238_187_296, "acc2a48ebfd3f7b983ff044f7be8cc7e3cfdd3013bf4187828ddda94315f3998")];
static FLUX1_FILL_GGUF_Q4_0_FILES: [ExternalFile; 1] = [ExternalFile::direct("flux1-fill-dev-Q4_0.gguf", 6_809_920_800, "fc9c8398f7ba88d1fe670b5011330c1b08c70838828a0d8f876fe5402653321b")];
static FLUX1_FILL_GGUF_Q4_1_FILES: [ExternalFile; 1] = [ExternalFile::direct("flux1-fill-dev-Q4_1.gguf", 7_549_560_096, "2f94a1f8343895ce53b49f5f5eecb6f432673ad4eaf449504f38e217d5a1990d")];
static FLUX1_FILL_GGUF_Q4_K_S_FILES: [ExternalFile; 1] = [ExternalFile::direct("flux1-fill-dev-Q4_K_S.gguf", 6_809_920_800, "3782c22eda0622d50eb8683d2aa664e8534a8c1e29ce9e91df491cc400944dc8")];
static FLUX1_FILL_GGUF_Q5_0_FILES: [ExternalFile; 1] = [ExternalFile::direct("flux1-fill-dev-Q5_0.gguf", 8_289_199_392, "1172081e79ff5b8f8dcfe5f145c9e62df20c9527589af17fe9e7bfefc44cffc4")];
static FLUX1_FILL_GGUF_Q5_1_FILES: [ExternalFile; 1] = [ExternalFile::direct("flux1-fill-dev-Q5_1.gguf", 9_028_838_688, "51d1869c1d7c316a25a6d6cf8371d933ca6e09dfe330da40554e20aab1c53516")];
static FLUX1_FILL_GGUF_Q5_K_S_FILES: [ExternalFile; 1] = [ExternalFile::direct("flux1-fill-dev-Q5_K_S.gguf", 8_289_199_392, "555e1cc1d84d5d27b394cdcb6e8f3be9bea9111649fd0c466e77b3747e708115")];
static FLUX1_FILL_GGUF_Q6_K_FILES: [ExternalFile; 1] = [ExternalFile::direct("flux1-fill-dev-Q6_K.gguf", 9_860_932_896, "d538635d81ed5eca59fa2f5a7b68709f0b5584d936570a8695e4d1ae4d518a72")];
static FLUX1_FILL_GGUF_Q8_0_FILES: [ExternalFile; 1] = [ExternalFile::direct("flux1-fill-dev-Q8_0.gguf", 12_727_035_168, "345ffd7acf39148e391133ae2a2fa7cc3f85e8dd0dbdb4636e760c3e7fe7952d")];

/// FLUX.1 Fill transformer, GGUF `Q3_K_S` (`YarvixPA/FLUX.1-Fill-dev-GGUF`).
pub static FLUX1_FILL_GGUF_Q3_K_S: ExternalModelSpec = ExternalModelSpec {
    id: "flux1_fill_gguf_q3_k_s",
    source: FLUX1_FILL_GGUF_SOURCE,
    dir: FLUX1_FILL_DIR,
    layout: DirLayout::Shared,
    files: &FLUX1_FILL_GGUF_Q3_K_S_FILES,
};

/// FLUX.1 Fill transformer, GGUF `Q4_0` (`YarvixPA/FLUX.1-Fill-dev-GGUF`).
pub static FLUX1_FILL_GGUF_Q4_0: ExternalModelSpec = ExternalModelSpec {
    id: "flux1_fill_gguf_q4_0",
    source: FLUX1_FILL_GGUF_SOURCE,
    dir: FLUX1_FILL_DIR,
    layout: DirLayout::Shared,
    files: &FLUX1_FILL_GGUF_Q4_0_FILES,
};

/// FLUX.1 Fill transformer, GGUF `Q4_1` (`YarvixPA/FLUX.1-Fill-dev-GGUF`).
pub static FLUX1_FILL_GGUF_Q4_1: ExternalModelSpec = ExternalModelSpec {
    id: "flux1_fill_gguf_q4_1",
    source: FLUX1_FILL_GGUF_SOURCE,
    dir: FLUX1_FILL_DIR,
    layout: DirLayout::Shared,
    files: &FLUX1_FILL_GGUF_Q4_1_FILES,
};

/// FLUX.1 Fill transformer, GGUF `Q4_K_S` (`YarvixPA/FLUX.1-Fill-dev-GGUF`).
pub static FLUX1_FILL_GGUF_Q4_K_S: ExternalModelSpec = ExternalModelSpec {
    id: "flux1_fill_gguf_q4_k_s",
    source: FLUX1_FILL_GGUF_SOURCE,
    dir: FLUX1_FILL_DIR,
    layout: DirLayout::Shared,
    files: &FLUX1_FILL_GGUF_Q4_K_S_FILES,
};

/// FLUX.1 Fill transformer, GGUF `Q5_0` (`YarvixPA/FLUX.1-Fill-dev-GGUF`).
pub static FLUX1_FILL_GGUF_Q5_0: ExternalModelSpec = ExternalModelSpec {
    id: "flux1_fill_gguf_q5_0",
    source: FLUX1_FILL_GGUF_SOURCE,
    dir: FLUX1_FILL_DIR,
    layout: DirLayout::Shared,
    files: &FLUX1_FILL_GGUF_Q5_0_FILES,
};

/// FLUX.1 Fill transformer, GGUF `Q5_1` (`YarvixPA/FLUX.1-Fill-dev-GGUF`).
pub static FLUX1_FILL_GGUF_Q5_1: ExternalModelSpec = ExternalModelSpec {
    id: "flux1_fill_gguf_q5_1",
    source: FLUX1_FILL_GGUF_SOURCE,
    dir: FLUX1_FILL_DIR,
    layout: DirLayout::Shared,
    files: &FLUX1_FILL_GGUF_Q5_1_FILES,
};

/// FLUX.1 Fill transformer, GGUF `Q5_K_S` (`YarvixPA/FLUX.1-Fill-dev-GGUF`).
pub static FLUX1_FILL_GGUF_Q5_K_S: ExternalModelSpec = ExternalModelSpec {
    id: "flux1_fill_gguf_q5_k_s",
    source: FLUX1_FILL_GGUF_SOURCE,
    dir: FLUX1_FILL_DIR,
    layout: DirLayout::Shared,
    files: &FLUX1_FILL_GGUF_Q5_K_S_FILES,
};

/// FLUX.1 Fill transformer, GGUF `Q6_K` (`YarvixPA/FLUX.1-Fill-dev-GGUF`).
pub static FLUX1_FILL_GGUF_Q6_K: ExternalModelSpec = ExternalModelSpec {
    id: "flux1_fill_gguf_q6_k",
    source: FLUX1_FILL_GGUF_SOURCE,
    dir: FLUX1_FILL_DIR,
    layout: DirLayout::Shared,
    files: &FLUX1_FILL_GGUF_Q6_K_FILES,
};

/// FLUX.1 Fill transformer, GGUF `Q8_0` (`YarvixPA/FLUX.1-Fill-dev-GGUF`).
pub static FLUX1_FILL_GGUF_Q8_0: ExternalModelSpec = ExternalModelSpec {
    id: "flux1_fill_gguf_q8_0",
    source: FLUX1_FILL_GGUF_SOURCE,
    dir: FLUX1_FILL_DIR,
    layout: DirLayout::Shared,
    files: &FLUX1_FILL_GGUF_Q8_0_FILES,
};

/// Every FLUX.1 Fill spec, components first; the parent's `all_specs()` appends it.
pub(super) static FLUX1_FILL_SPECS: [&ExternalModelSpec; 10] = [
    &FLUX1_FILL_COMPONENTS,
    &FLUX1_FILL_GGUF_Q3_K_S,
    &FLUX1_FILL_GGUF_Q4_0,
    &FLUX1_FILL_GGUF_Q4_1,
    &FLUX1_FILL_GGUF_Q4_K_S,
    &FLUX1_FILL_GGUF_Q5_0,
    &FLUX1_FILL_GGUF_Q5_1,
    &FLUX1_FILL_GGUF_Q5_K_S,
    &FLUX1_FILL_GGUF_Q6_K,
    &FLUX1_FILL_GGUF_Q8_0,
];

/// The pinned spec of the GGUF transformer in `quant` (every quant has one).
#[must_use]
pub fn flux1_fill_gguf_spec(quant: Flux1FillQuant) -> &'static ExternalModelSpec {
    match quant {
        Flux1FillQuant::Q3KS => &FLUX1_FILL_GGUF_Q3_K_S,
        Flux1FillQuant::Q40 => &FLUX1_FILL_GGUF_Q4_0,
        Flux1FillQuant::Q41 => &FLUX1_FILL_GGUF_Q4_1,
        Flux1FillQuant::Q4KS => &FLUX1_FILL_GGUF_Q4_K_S,
        Flux1FillQuant::Q50 => &FLUX1_FILL_GGUF_Q5_0,
        Flux1FillQuant::Q51 => &FLUX1_FILL_GGUF_Q5_1,
        Flux1FillQuant::Q5KS => &FLUX1_FILL_GGUF_Q5_K_S,
        Flux1FillQuant::Q6K => &FLUX1_FILL_GGUF_Q6_K,
        Flux1FillQuant::Q80 => &FLUX1_FILL_GGUF_Q8_0,
    }
}

/// The bundle a FLUX.1 Fill run in `quant` needs installed: the components, then the transformer.
#[must_use]
pub fn flux1_fill_package_specs(quant: Flux1FillQuant) -> [&'static ExternalModelSpec; 2] {
    [&FLUX1_FILL_COMPONENTS, flux1_fill_gguf_spec(quant)]
}

/// What a FLUX.1 Fill catalog spec is, for display: the reverse of the lookups above.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flux1FillSpecRole {
    /// The diffusers components ([`FLUX1_FILL_COMPONENTS`]).
    Components,
    /// The GGUF transformer of one quant ([`flux1_fill_gguf_spec`]).
    Gguf(Flux1FillQuant),
}

/// The role of the FLUX.1 Fill spec with this `id`; `None` for any other id. Searches the typed
/// lookups, so it can never disagree with them.
#[must_use]
pub fn flux1_fill_spec_role(id: &str) -> Option<Flux1FillSpecRole> {
    if FLUX1_FILL_COMPONENTS.id == id {
        return Some(Flux1FillSpecRole::Components);
    }
    Flux1FillQuant::all().iter().find(|quant| flux1_fill_gguf_spec(**quant).id == id).map(|&quant| Flux1FillSpecRole::Gguf(quant))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;

    use super::*;
    use crate::ai_models::external::{unmarked_files_present, validate_spec};
    use crate::ai_models::external_catalog::{all_specs, join_relative};

    #[test]
    fn every_spec_validates_and_is_in_all_specs() {
        let all = all_specs();
        for spec in FLUX1_FILL_SPECS {
            assert!(validate_spec(spec).is_ok(), "{}", spec.id);
            assert_eq!(spec.layout, DirLayout::Shared, "{}", spec.id);
            assert_eq!(spec.gated_repo(), None, "{}", spec.id);
            assert!(all.iter().any(|listed| std::ptr::eq(*listed, spec)), "{}", spec.id);
        }
    }

    /// Every quant resolves to exactly one spec, and every GGUF spec is some quant's.
    #[test]
    fn every_quant_resolves_to_exactly_one_spec() {
        let resolved = Flux1FillQuant::all().iter().map(|quant| flux1_fill_gguf_spec(*quant).id).collect::<BTreeSet<_>>();
        assert_eq!(resolved.len(), Flux1FillQuant::all().len());
        let listed = FLUX1_FILL_SPECS.iter().map(|spec| spec.id).filter(|id| *id != FLUX1_FILL_COMPONENTS.id).collect::<BTreeSet<_>>();
        assert_eq!(resolved, listed);
        for &quant in Flux1FillQuant::all() {
            let spec = flux1_fill_gguf_spec(quant);
            assert_eq!(spec.id, format!("flux1_fill_gguf_{}", quant.wire().to_ascii_lowercase()));
            assert_eq!(spec.dir, FLUX1_FILL_DIR);
            // The file name the backend's `gguf_filename` builds.
            assert_eq!(spec.files.iter().map(|file| file.path).collect::<Vec<_>>(), [format!("flux1-fill-dev-{}.gguf", quant.wire())]);
        }
    }

    #[test]
    fn roles_round_trip_and_bundles_are_components_then_quant() {
        for spec in FLUX1_FILL_SPECS {
            let back = match flux1_fill_spec_role(spec.id) {
                Some(Flux1FillSpecRole::Components) => Some(&FLUX1_FILL_COMPONENTS),
                Some(Flux1FillSpecRole::Gguf(quant)) => Some(flux1_fill_gguf_spec(quant)),
                None => None,
            };
            assert_eq!(back.map(|back| back.id), Some(spec.id));
        }
        assert_eq!(flux1_fill_spec_role("flux3_klein_base"), None);
        let [components, transformer] = flux1_fill_package_specs(Flux1FillQuant::Q80);
        assert_eq!((components.id, transformer.id), ("flux1_fill_components", "flux1_fill_gguf_q8_0"));
    }

    #[test]
    fn totals_match_the_pinned_tables() {
        let expected: [(&ExternalModelSpec, u64); 10] = [
            (&FLUX1_FILL_COMPONENTS, 9_943_307_934),
            (&FLUX1_FILL_GGUF_Q3_K_S, 5_238_187_296),
            (&FLUX1_FILL_GGUF_Q4_0, 6_809_920_800),
            (&FLUX1_FILL_GGUF_Q4_1, 7_549_560_096),
            (&FLUX1_FILL_GGUF_Q4_K_S, 6_809_920_800),
            (&FLUX1_FILL_GGUF_Q5_0, 8_289_199_392),
            (&FLUX1_FILL_GGUF_Q5_1, 9_028_838_688),
            (&FLUX1_FILL_GGUF_Q5_K_S, 8_289_199_392),
            (&FLUX1_FILL_GGUF_Q6_K, 9_860_932_896),
            (&FLUX1_FILL_GGUF_Q8_0, 12_727_035_168),
        ];
        for (spec, total) in expected {
            assert_eq!(spec.total_bytes(), total, "{}", spec.id);
        }
    }

    #[test]
    fn directories_agree_with_ms_config() {
        let side = ms_config::side_models_dir();
        assert_eq!(FLUX1_FILL_COMPONENTS.local_dir(&side), ms_config::flux_fill_components_dir());
        for &quant in Flux1FillQuant::all() {
            assert_eq!(flux1_fill_gguf_spec(quant).local_dir(&side), ms_config::flux_fill_dir());
        }
    }

    /// The components hold what the backend's `_components_present` requires and no transformer.
    #[test]
    fn components_are_the_pipeline_minus_its_transformer() {
        for required in ["model_index.json", "vae/diffusion_pytorch_model.safetensors", "text_encoder/model.safetensors", "text_encoder_2/model-00001-of-00002.safetensors", "tokenizer_2/spiece.model"] {
            assert!(FLUX1_FILL_COMPONENTS.files.iter().any(|file| file.path == required), "{required}");
        }
        assert!(FLUX1_FILL_COMPONENTS.files.iter().all(|file| !file.path.starts_with("transformer/")));
    }

    /// Adoption contract: sparse files of the pinned sizes at the backend's former paths, plus
    /// its plan-cache leftover, read as present-unmarked for exactly the specs on disk.
    #[test]
    fn an_unmarked_install_is_adoptable() {
        let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("temp dir: {error}"));
        let root = temp.path();
        let q8 = flux1_fill_gguf_spec(Flux1FillQuant::Q80);
        for spec in [&FLUX1_FILL_COMPONENTS, q8] {
            create_sparse_files(root, spec);
        }
        create_sparse(&q8.local_dir(root).join("flux1-fill-dev-Q8_0.listing.json"), 100);
        assert!(unmarked_files_present(root, &FLUX1_FILL_COMPONENTS));
        assert!(unmarked_files_present(root, q8));
        assert!(!unmarked_files_present(root, flux1_fill_gguf_spec(Flux1FillQuant::Q4KS)));
    }

    /// Creates every file of `spec` under `root` sparse, at its exact pinned size.
    fn create_sparse_files(root: &Path, spec: &ExternalModelSpec) {
        let dir = spec.local_dir(root);
        for file in spec.files {
            create_sparse(&join_relative(&dir, file.path), file.size);
        }
    }

    /// Creates `path` as a sparse file of `size` bytes, with its parents.
    fn create_sparse(path: &Path, size: u64) {
        let parent = path.parent().map(Path::to_path_buf).unwrap_or_default();
        std::fs::create_dir_all(&parent).unwrap_or_else(|error| panic!("create {}: {error}", parent.display()));
        let handle = std::fs::File::create(path).unwrap_or_else(|error| panic!("create {}: {error}", path.display()));
        handle.set_len(size).unwrap_or_else(|error| panic!("set_len {}: {error}", path.display()));
    }
}
