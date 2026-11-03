/*
File: cleaning/tools/ai_editor/engines/mask_inpaint/models/mod.rs

Purpose:
The descriptors of the mask-inpaint engine, one file per model: everything a model is, expressed
as a `MaskInpaintDescriptor` static over its backend methods, config path, catalog seam and
locale keys. The engine reads nothing else about a model.

Submodules:
- `aot.rs`: AOT (main-repository checkpoint, `inpaint.aot`).
- `zits.rs`: ZITS (four pinned Google Drive checkpoints, `inpaint.zits`).
- `zits_pp.rs`: ZITS++ (one pinned Hugging Face spec with two files, `inpaint.zits_pp`).
- `test_support.rs` (`cfg(test)`): a two-parameter descriptor no product code reaches, for the
  model-agnostic tests of the settings and the engine.

Notes:
`ALL_DESCRIPTORS` (`cfg(test)`) is every product descriptor; the invariants every descriptor must
hold are tested over it here, so a new model joins it in the same change as its `push`.
*/

use super::*;

mod aot;
pub(in crate::tools::ai_editor::engines) use aot::AOT;
mod zits;
pub(in crate::tools::ai_editor::engines) use zits::ZITS;
mod zits_pp;
pub(in crate::tools::ai_editor::engines) use zits_pp::ZITS_PP;

#[cfg(test)]
pub(super) mod test_support;

/// Every product descriptor, in picker order.
#[cfg(test)]
const ALL_DESCRIPTORS: &[&MaskInpaintDescriptor] = &[&AOT, &ZITS, &ZITS_PP];

#[cfg(test)]
mod tests {
    use super::*;

    /// Ids are widget-id stems and log tokens, salts derive from `cleaning_<id>`, and every
    /// parameter is a distinct key with a default inside a non-empty range.
    #[test]
    fn every_descriptor_is_well_formed() {
        let mut ids: Vec<&str> = ALL_DESCRIPTORS.iter().map(|desc| desc.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), ALL_DESCRIPTORS.len(), "two descriptors share an id");
        for desc in ALL_DESCRIPTORS {
            assert_eq!(desc.salt_stem, format!("cleaning_{}", desc.id));
            assert!(!desc.params.is_empty(), "{}: a model with no parameter needs no panel section", desc.id);
            let mut keys: Vec<&str> = desc.params.iter().map(|param| param.key).collect();
            keys.sort_unstable();
            keys.dedup();
            assert_eq!(keys.len(), desc.params.len(), "{}: two parameters share a wire key", desc.id);
            for param in desc.params {
                assert!(param.min <= param.default && param.default <= param.max, "{}: {} default outside its range", desc.id, param.key);
            }
            assert_ne!(desc.run_method, desc.unload_method);
        }
    }

    /// The `model_files` roles of every descriptor are exactly the backend's for that method
    /// (`inpaint/zits/service.py` and `inpaint/zits_pp/service.py` `MODEL_ROLES`, which refuse a
    /// missing or an extra role), each named once; a main-repository model sends none.
    #[test]
    fn every_descriptor_sends_exactly_the_backends_roles() {
        for desc in ALL_DESCRIPTORS {
            let expected: &[&str] = match desc.run_method {
                backend_ipc::protocol::METHOD_INPAINT_AOT => &[],
                backend_ipc::protocol::METHOD_INPAINT_ZITS => &["ftr", "lsm_hawp", "structure_upsample", "tsr"],
                backend_ipc::protocol::METHOD_INPAINT_ZITS_PP => &["lsm_hawp", "model"],
                other => panic!("{}: no role set pinned for the method `{other}`", desc.id),
            };
            let mut roles: Vec<&str> = match desc.source {
                ModelSource::MainRepoOnRun { .. } => Vec::new(),
                ModelSource::Catalog { files } => files.iter().map(|file| file.role).collect(),
            };
            roles.sort_unstable();
            assert_eq!(roles, expected, "{}", desc.id);
        }
    }

    /// Every catalog file is one of its spec's pinned files, so the path a run sends is a file
    /// the download writes.
    #[test]
    fn every_catalog_file_is_a_file_of_its_spec() {
        for desc in ALL_DESCRIPTORS {
            let files = match desc.source {
                ModelSource::Catalog { files } => files,
                ModelSource::MainRepoOnRun { .. } => continue,
            };
            assert!(!files.is_empty(), "{}: a catalog source with no file", desc.id);
            for file in files {
                assert!(file.spec.files.iter().any(|pinned| pinned.path == file.file), "{}: `{}` is not a file of the spec `{}`", desc.id, file.file, file.spec.id);
            }
        }
    }
}
