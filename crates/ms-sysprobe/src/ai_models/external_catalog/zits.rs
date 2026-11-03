/*
File: crates/ms-sysprobe/src/ai_models/external_catalog/zits.rs

Purpose:
The ZITS and ZITS++ part of the pinned external catalog. ZITS: the four checkpoints its authors
publish on Google Drive (DQiaole/ZITS_inpainting, Apache-2.0): the LSM-HAWP wireframe detector,
the structure transformer (TSR), the structure upsampler (SSU) and the high-resolution FTR
inpainter of `zits_places2_hr`. ZITS++: the third-party safetensors conversion of the official
512 model with its LSM-HAWP (`halffried/gyre_zitspp`, from stablecabal/gyre, Apache-2.0); the
official weights sit on OneDrive links that refuse clients without a browser session, so no
official pin exists. The parent `external_catalog.rs` re-exports every public item.

Key items:
- `ZITS_LSM_HAWP`, `ZITS_TSR`, `ZITS_SSU`, `ZITS_FTR_HR`, `ZITS_PP`: the statics.
- `ZitsSpecRole` + `zits_spec_role`: typed role of a ZITS spec, and the reverse lookup.
- `zits_bundle`: the four ZITS specs a run needs, in download order (the FTR last).
- `ZITS_PP_MODEL_FILE`, `ZITS_PP_LSM_HAWP_FILE`: the two file names inside `ZITS_PP`.

Notes:
- Layout: `<side_models>/ZITS/` (`ms_config::zits_dir`) holds the four Drive files flat; a Drive
  source carries exactly one direct file per spec, so the four specs share that directory
  (`DirLayout::Shared`). `<side_models>/ZITS_PP/` (`ms_config::zits_pp_dir`) is one
  `Exclusive` HF spec. A test checks both against `ms_config`.
- The 256 FTR of `zits_places2` is not pinned: the backend runs the HR model only.
- Pins: `tools/model_pins/compute_pins.py`, the four `zits/` rows (downloaded and hashed) and
  `zits-pp/halffried/gyre_zitspp` (`sha_from_tree`: size + LFS sha256 from the tree listing).
*/

use crate::ai_models::external::{DirLayout, ExternalFile, ExternalModelSpec, ExternalSource};

/// The ZITS directory, relative to `side_models` (`ms_config::zits_dir`; a test checks the agreement).
const ZITS_DIR: &str = "ZITS";
/// The ZITS++ directory, relative to `side_models` (`ms_config::zits_pp_dir`).
const ZITS_PP_DIR: &str = "ZITS_PP";

/// The ZITS++ generator (and training leftovers) of the 512 model, inside [`ZITS_PP`].
pub const ZITS_PP_MODEL_FILE: &str = "last.safetensors";
/// The LSM-HAWP wireframe detector ZITS++ ships with, inside [`ZITS_PP`].
pub const ZITS_PP_LSM_HAWP_FILE: &str = "best_lsm_hawp.safetensors";

static ZITS_LSM_HAWP_FILES: [ExternalFile; 1] = [ExternalFile::direct("best_lsm_hawp.pth", 165_799_619, "6f72a60ec895f11830763069a40cb548dfb0ba77aca5282ffeea8afc72dc1723")];
static ZITS_TSR_FILES: [ExternalFile; 1] = [ExternalFile::direct("best_transformer_places2.pth", 73_906_017, "4a6dee74c82eb7d8fcc20cbd38634159cffa75dc8ad53cdd57358424082799c6")];
static ZITS_SSU_FILES: [ExternalFile; 1] = [ExternalFile::direct("StructureUpsampling.pth", 315_894, "d728f4f0c34ffd44b5a5847f184e232944d0e72222aa7fec9a0540ca8e3dca81")];
static ZITS_FTR_HR_FILES: [ExternalFile; 1] = [ExternalFile::direct("InpaintingModel_best_gen.pth", 198_866_279, "527b26ecce28656dbbf30939a0f4db9fb89b61f22408562d63a6bb0ffdea3eb7")];

/// The ZITS LSM-HAWP wireframe detector (line prior), published by the authors on Google Drive.
pub static ZITS_LSM_HAWP: ExternalModelSpec = ExternalModelSpec {
    id: "zits_lsm_hawp",
    source: ExternalSource::GoogleDrive { file_id: "1p8vQVZvgswuCxI4aWkDVseOgsV_WWsr8" },
    dir: ZITS_DIR,
    layout: DirLayout::Shared,
    files: &ZITS_LSM_HAWP_FILES,
};

/// The ZITS structure transformer (edges and lines inside the hole, Places2), on Google Drive.
pub static ZITS_TSR: ExternalModelSpec = ExternalModelSpec {
    id: "zits_tsr",
    source: ExternalSource::GoogleDrive { file_id: "1akr9072pizIRJ6-HaZao9rpE3Ncf3lTN" },
    dir: ZITS_DIR,
    layout: DirLayout::Shared,
    files: &ZITS_TSR_FILES,
};

/// The ZITS structure upsampler (SSU), on Google Drive.
pub static ZITS_SSU: ExternalModelSpec = ExternalModelSpec {
    id: "zits_ssu",
    source: ExternalSource::GoogleDrive { file_id: "1bU-igrtPsAmLAozVL9px5l8qnNeh8hcI" },
    dir: ZITS_DIR,
    layout: DirLayout::Shared,
    files: &ZITS_SSU_FILES,
};

/// The ZITS high-resolution FTR inpainter (`ckpt/zits_places2_hr`, paired upstream with
/// `config_ZITS_HR_places2.yml`), on Google Drive.
pub static ZITS_FTR_HR: ExternalModelSpec = ExternalModelSpec {
    id: "zits_ftr_hr",
    source: ExternalSource::GoogleDrive { file_id: "1Jw5NWK_Svw4XjgWJZHtNot7onN42MB4D" },
    dir: ZITS_DIR,
    layout: DirLayout::Shared,
    files: &ZITS_FTR_HR_FILES,
};

static ZITS_PP_FILES: [ExternalFile; 2] = [
    ExternalFile::direct(ZITS_PP_MODEL_FILE, 785_269_879, "bd42c1d27c29114d8bb231b8af275e1eaae4d2eacdd755fecfdf39d42dd16b4b"),
    ExternalFile::direct(ZITS_PP_LSM_HAWP_FILE, 41_525_248, "68d8f0020eb979a4951678a4336f351d9ec6f73d6560e8245e886fa69fcef169"),
];

/// ZITS++ (512 model), a third-party safetensors conversion (`halffried/gyre_zitspp`), with its
/// LSM-HAWP detector. No YAML is pinned: the backend freezes the architecture as code.
pub static ZITS_PP: ExternalModelSpec = ExternalModelSpec {
    id: "zits_pp",
    source: ExternalSource::HuggingFace { repo_id: "halffried/gyre_zitspp", revision: "e2a179c90ee0405a27038aa40038b74e5a4901fe", gated: false },
    dir: ZITS_PP_DIR,
    layout: DirLayout::Exclusive,
    files: &ZITS_PP_FILES,
};

/// Every ZITS and ZITS++ spec, the ZITS bundle first; the parent's `all_specs()` appends it.
pub(super) static ZITS_SPECS: [&ExternalModelSpec; 5] = [&ZITS_LSM_HAWP, &ZITS_TSR, &ZITS_SSU, &ZITS_FTR_HR, &ZITS_PP];

/// What a ZITS catalog spec is: one of the four networks a ZITS run loads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ZitsSpecRole {
    /// The LSM-HAWP wireframe detector ([`ZITS_LSM_HAWP`]).
    LsmHawp,
    /// The structure transformer ([`ZITS_TSR`]).
    Tsr,
    /// The structure upsampler ([`ZITS_SSU`]).
    StructureUpsampler,
    /// The high-resolution FTR inpainter ([`ZITS_FTR_HR`]).
    FtrHr,
}

impl ZitsSpecRole {
    /// Every role, in download order: the priors first, the FTR last.
    pub const ALL: [Self; 4] = [Self::LsmHawp, Self::Tsr, Self::StructureUpsampler, Self::FtrHr];

    /// The pinned spec of this role.
    #[must_use]
    pub const fn spec(self) -> &'static ExternalModelSpec {
        match self {
            Self::LsmHawp => &ZITS_LSM_HAWP,
            Self::Tsr => &ZITS_TSR,
            Self::StructureUpsampler => &ZITS_SSU,
            Self::FtrHr => &ZITS_FTR_HR,
        }
    }
}

/// The role of the ZITS spec with this `id`; `None` for any other id (ZITS++ included). Searches
/// [`ZitsSpecRole::spec`], so it can never disagree with it.
#[must_use]
pub fn zits_spec_role(id: &str) -> Option<ZitsSpecRole> {
    ZitsSpecRole::ALL.into_iter().find(|role| role.spec().id == id)
}

/// The bundle a ZITS run needs installed, in download order: the three priors, then the FTR.
#[must_use]
pub fn zits_bundle() -> [&'static ExternalModelSpec; 4] {
    ZitsSpecRole::ALL.map(ZitsSpecRole::spec)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::ai_models::external::{unmarked_files_present, validate_spec};
    use crate::ai_models::external_catalog::{all_specs, join_relative};

    #[test]
    fn every_spec_validates_and_is_in_all_specs() {
        let all = all_specs();
        for spec in ZITS_SPECS {
            assert!(validate_spec(spec).is_ok(), "{}: {:?}", spec.id, validate_spec(spec));
            assert_eq!(spec.gated_repo(), None, "{}", spec.id);
            assert!(all.iter().any(|listed| std::ptr::eq(*listed, spec)), "{}", spec.id);
        }
    }

    /// Drive allows one direct file per spec, so the ZITS files share one directory; ZITS++ is
    /// one HF spec of its own.
    #[test]
    fn zits_comes_from_drive_in_one_shared_dir_and_zits_pp_from_the_pinned_commit() {
        for spec in zits_bundle() {
            assert!(matches!(spec.source, ExternalSource::GoogleDrive { .. }), "{}", spec.id);
            assert_eq!((spec.dir, spec.layout, spec.files.len()), (ZITS_DIR, DirLayout::Shared, 1), "{}", spec.id);
        }
        assert!(matches!(ZITS_PP.source, ExternalSource::HuggingFace { repo_id: "halffried/gyre_zitspp", revision, gated: false } if revision.len() == 40));
        assert_eq!((ZITS_PP.dir, ZITS_PP.layout), (ZITS_PP_DIR, DirLayout::Exclusive));
        assert_eq!(ZITS_PP.files.iter().map(|file| file.path).collect::<Vec<_>>(), [ZITS_PP_MODEL_FILE, ZITS_PP_LSM_HAWP_FILE]);
    }

    #[test]
    fn roles_round_trip_and_the_bundle_ends_with_the_ftr() {
        for role in ZitsSpecRole::ALL {
            assert_eq!(zits_spec_role(role.spec().id), Some(role));
        }
        assert_eq!(zits_spec_role(ZITS_PP.id), None);
        assert_eq!(zits_spec_role("flux1_fill_components"), None);
        let ids = zits_bundle().map(|spec| spec.id);
        assert_eq!(ids, ["zits_lsm_hawp", "zits_tsr", "zits_ssu", "zits_ftr_hr"]);
        let files = zits_bundle().map(|spec| spec.files[0].path);
        assert_eq!(files, ["best_lsm_hawp.pth", "best_transformer_places2.pth", "StructureUpsampling.pth", "InpaintingModel_best_gen.pth"]);
    }

    #[test]
    fn totals_match_the_pinned_tables() {
        let expected: [(&ExternalModelSpec, u64); 5] = [(&ZITS_LSM_HAWP, 165_799_619), (&ZITS_TSR, 73_906_017), (&ZITS_SSU, 315_894), (&ZITS_FTR_HR, 198_866_279), (&ZITS_PP, 826_795_127)];
        for (spec, total) in expected {
            assert_eq!(spec.total_bytes(), total, "{}", spec.id);
        }
    }

    #[test]
    fn directories_agree_with_ms_config() {
        let side = ms_config::side_models_dir();
        for spec in zits_bundle() {
            assert_eq!(spec.local_dir(&side), ms_config::zits_dir(), "{}", spec.id);
        }
        assert_eq!(ZITS_PP.local_dir(&side), ms_config::zits_pp_dir());
    }

    /// Adoption contract: files of the pinned sizes read as present-unmarked for exactly the
    /// specs on disk, although the four ZITS specs share one directory.
    #[test]
    fn an_unmarked_install_is_adoptable_per_spec() {
        let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("temp dir: {error}"));
        let root = temp.path();
        for spec in [&ZITS_LSM_HAWP, &ZITS_PP] {
            create_sparse_files(root, spec);
        }
        assert!(unmarked_files_present(root, &ZITS_LSM_HAWP));
        assert!(unmarked_files_present(root, &ZITS_PP));
        for spec in [&ZITS_TSR, &ZITS_SSU, &ZITS_FTR_HR] {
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
