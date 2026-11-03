/*
File: cleaning/tools/ai_editor/engines/mask_inpaint/models/zits_pp.rs

Purpose:
The ZITS++ descriptor: the `inpaint.zits_pp` / `.unload` methods (protocol v30), the one
`inpaint_size` parameter (the backend's window 512..=2048, default 1024), the grid-of-8 frame, the
two files of the pinned Hugging Face spec `ZITS_PP` (the third-party safetensors conversion of the
512 model and its LSM-HAWP) under the backend's role names, and the texts that name the model,
including the note on the training data and the conversion.

Key items:
- `ZITS_PP`
*/

use super::*;
use ms_sysprobe::ai_models::external_catalog::{ZITS_PP as ZITS_PP_SPEC, ZITS_PP_LSM_HAWP_FILE, ZITS_PP_MODEL_FILE};

/// The two files a ZITS++ run reads, under the backend's roles (`inpaint/zits_pp/service.py`
/// `MODEL_ROLES`), both inside the one `ZITS_PP` spec.
static ZITS_PP_FILES: [CatalogFile; 2] = [
    CatalogFile { role: "model", spec: &ZITS_PP_SPEC, file: ZITS_PP_MODEL_FILE },
    CatalogFile { role: "lsm_hawp", spec: &ZITS_PP_SPEC, file: ZITS_PP_LSM_HAWP_FILE },
];

/// The ZITS++ engine: one picker entry, «Без промпта».
pub(in crate::tools::ai_editor::engines) static ZITS_PP: MaskInpaintDescriptor = MaskInpaintDescriptor {
    id: "zits_pp",
    salt_stem: "cleaning_zits_pp",
    log_label: "ZITS++",
    title: || t!("cleaning.tools.mask_inpaint.zits_pp_title"),
    run_method: backend_ipc::protocol::METHOD_INPAINT_ZITS_PP,
    unload_method: backend_ipc::protocol::METHOD_INPAINT_ZITS_PP_UNLOAD,
    // The ~0.8 GB checkpoint to load plus one pass on first use; the AOT value.
    call_timeout: Duration::from_secs(300),
    params: &[IntParam {
        key: "inpaint_size",
        label: || t!("cleaning.tools.mask_inpaint.inpaint_size_label"),
        hint: || t!("cleaning.tools.mask_inpaint.inpaint_size_hint"),
        // The backend REFUSES a value outside this window (`inpaint/zits_pp/config.py`
        // `INPAINT_SIZE_MIN` / `_MAX` / `_DEFAULT`), so the clamp here must be the same.
        min: 512,
        max: 2048,
        default: 1024,
    }],
    // The backend pads to its working square itself; the grid of 8 is the engine family's.
    frame: FrameConstraints { multiple: 8, min_side: 8, ..FrameConstraints::UNCONSTRAINED },
    mask_tint: ms_theme::canvas::MASK_TINT,
    settings_path: config::zits_pp_engine_settings_path,
    save_settings: |settings| save_mask_inpaint_settings(&ZITS_PP, settings),
    source: ModelSource::Catalog { files: &ZITS_PP_FILES },
    note: Some(|| t!("cleaning.tools.mask_inpaint.zits_pp_note")),
};

#[cfg(test)]
mod tests {
    use super::*;

    /// Methods, parameter window, frame, file, note, and one spec behind both roles.
    #[test]
    fn zits_pp_declares_the_backend_facts() {
        assert_eq!(ZITS_PP.run_method, "inpaint.zits_pp");
        assert_eq!(ZITS_PP.unload_method, "inpaint.zits_pp.unload");
        let [param] = ZITS_PP.params else {
            panic!("ZITS++ has exactly one parameter");
        };
        assert_eq!((param.key, param.min, param.max, param.default), ("inpaint_size", 512, 2048, 1024));
        assert_eq!((ZITS_PP.frame.multiple, ZITS_PP.frame.min_side), (8, 8));
        assert_eq!(ZITS_PP.salt("params"), "cleaning_zits_pp_params");
        assert_eq!((ZITS_PP.settings_path)().file_name().and_then(|name| name.to_str()), Some("zits_pp_engine_settings.json"));
        assert!(ZITS_PP.note.is_some(), "the training-data and conversion note is always visible");
        let bundle: Vec<&str> = ZITS_PP.source.catalog_bundle().iter().map(|spec| spec.id).collect();
        assert_eq!(bundle, [ZITS_PP_SPEC.id], "two roles, one spec, one download");
    }
}
