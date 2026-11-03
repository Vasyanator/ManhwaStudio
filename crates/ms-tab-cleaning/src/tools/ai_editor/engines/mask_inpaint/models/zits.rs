/*
File: cleaning/tools/ai_editor/engines/mask_inpaint/models/zits.rs

Purpose:
The ZITS descriptor: the `inpaint.zits` / `.unload` methods (protocol v30), the one `inpaint_size`
parameter (the backend's window 256..=2048, default 1024), the grid-of-8 frame, the four pinned
Google Drive checkpoints of the catalog (`ZitsSpecRole`: LSM-HAWP, TSR, SSU, high-resolution FTR)
under the backend's role names, and the texts that name the model, including the note that it was
trained on photographs.

Key items:
- `ZITS`
*/

use super::*;
use ms_sysprobe::ai_models::external_catalog::{ZITS_FTR_HR, ZITS_LSM_HAWP, ZITS_SSU, ZITS_TSR};

/// The four files a ZITS run reads, under the backend's roles (`inpaint/zits/service.py`
/// `MODEL_ROLES`). Each Drive spec holds exactly one file, named here from the catalog itself.
static ZITS_FILES: [CatalogFile; 4] = [
    CatalogFile { role: "lsm_hawp", spec: &ZITS_LSM_HAWP, file: ZITS_LSM_HAWP.files[0].path },
    CatalogFile { role: "tsr", spec: &ZITS_TSR, file: ZITS_TSR.files[0].path },
    CatalogFile { role: "structure_upsample", spec: &ZITS_SSU, file: ZITS_SSU.files[0].path },
    CatalogFile { role: "ftr", spec: &ZITS_FTR_HR, file: ZITS_FTR_HR.files[0].path },
];

/// The ZITS engine: one picker entry, «Без промпта».
pub(in crate::tools::ai_editor::engines) static ZITS: MaskInpaintDescriptor = MaskInpaintDescriptor {
    id: "zits",
    salt_stem: "cleaning_zits",
    log_label: "ZITS",
    title: || t!("cleaning.tools.mask_inpaint.zits_title"),
    run_method: backend_ipc::protocol::METHOD_INPAINT_ZITS,
    unload_method: backend_ipc::protocol::METHOD_INPAINT_ZITS_UNLOAD,
    // Four checkpoints to load plus one pass on first use; the AOT value.
    call_timeout: Duration::from_secs(300),
    params: &[IntParam {
        key: "inpaint_size",
        label: || t!("cleaning.tools.mask_inpaint.inpaint_size_label"),
        hint: || t!("cleaning.tools.mask_inpaint.inpaint_size_hint"),
        // The backend REFUSES a value outside this window (`inpaint/zits/config.py`
        // `INPAINT_SIZE_MIN` / `_MAX` / `_DEFAULT`), so the clamp here must be the same.
        min: 256,
        max: 2048,
        default: 1024,
    }],
    // The backend pads to its working square itself; the grid of 8 is the engine family's.
    frame: FrameConstraints { multiple: 8, min_side: 8, ..FrameConstraints::UNCONSTRAINED },
    mask_tint: ms_theme::canvas::MASK_TINT,
    settings_path: config::zits_engine_settings_path,
    save_settings: |settings| save_mask_inpaint_settings(&ZITS, settings),
    source: ModelSource::Catalog { files: &ZITS_FILES },
    note: Some(|| t!("cleaning.tools.mask_inpaint.zits_note")),
};

#[cfg(test)]
mod tests {
    use super::*;
    use ms_sysprobe::ai_models::external_catalog::zits_bundle;

    /// Methods, timeout, parameter window, frame, file and note.
    #[test]
    fn zits_declares_the_backend_facts() {
        assert_eq!(ZITS.run_method, "inpaint.zits");
        assert_eq!(ZITS.unload_method, "inpaint.zits.unload");
        let [param] = ZITS.params else {
            panic!("ZITS has exactly one parameter");
        };
        assert_eq!((param.key, param.min, param.max, param.default), ("inpaint_size", 256, 2048, 1024));
        assert_eq!((ZITS.frame.multiple, ZITS.frame.min_side), (8, 8));
        assert_eq!(ZITS.salt("params"), "cleaning_zits_params");
        assert_eq!((ZITS.settings_path)().file_name().and_then(|name| name.to_str()), Some("zits_engine_settings.json"));
        assert!(ZITS.note.is_some(), "the photo-training note is always visible");
    }

    /// The download block manages exactly the catalog's ZITS bundle, in its download order.
    #[test]
    fn the_zits_bundle_is_the_catalogs() {
        let bundle: Vec<&str> = ZITS.source.catalog_bundle().iter().map(|spec| spec.id).collect();
        let catalog: Vec<&str> = zits_bundle().iter().map(|spec| spec.id).collect();
        assert_eq!(bundle, catalog);
    }
}
