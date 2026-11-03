/*
File: cleaning/tools/ai_editor/engines/mask_inpaint/models/aot.rs

Purpose:
The AOT descriptor: the `inpaint.aot` / `.unload` methods, the one `inpaint_size` parameter (the
backend's clamp 256..=4096, default 2048), the grid-of-8 frame, the main-repository checkpoint
ensured on the run's worker (`ai_models::ensure_aot`) and the texts that name the model. These are
the facts of the legacy «AI удаление (AOT)» tool, unchanged.

Key items:
- `AOT`
*/

use super::*;
use ms_sysprobe::ai_models;

/// The AOT engine: one picker entry, «Без промпта».
pub(in crate::tools::ai_editor::engines) static AOT: MaskInpaintDescriptor = MaskInpaintDescriptor {
    id: "aot",
    salt_stem: "cleaning_aot",
    log_label: "AOT",
    title: || t!("cleaning.tools.mask_inpaint.aot_title"),
    run_method: backend_ipc::protocol::METHOD_INPAINT_AOT,
    unload_method: backend_ipc::protocol::METHOD_INPAINT_AOT_UNLOAD,
    // Model warmup plus one pass on first use; the legacy tool's value.
    call_timeout: Duration::from_secs(300),
    params: &[IntParam {
        key: "inpaint_size",
        label: || t!("cleaning.tools.mask_inpaint.inpaint_size_label"),
        hint: || t!("cleaning.tools.mask_inpaint.inpaint_size_hint"),
        // The backend clamps to the same window (`inpaint/aot.py` `_normalize_params`).
        min: 256,
        max: 4096,
        default: 2048,
    }],
    frame: FrameConstraints { multiple: 8, min_side: 8, ..FrameConstraints::UNCONSTRAINED },
    // The studio's removal-mask tint, the same yellow as Lama and the mask-inpaint editor.
    mask_tint: ms_theme::canvas::MASK_TINT,
    settings_path: config::aot_engine_settings_path,
    save_settings: |settings| save_mask_inpaint_settings(&AOT, settings),
    source: ModelSource::MainRepoOnRun { ensure: ai_models::ensure_aot },
    note: None,
};

#[cfg(test)]
mod tests {
    use super::*;

    /// The legacy tool's facts: methods, timeout, parameter window and default, frame, file.
    #[test]
    fn aot_keeps_the_legacy_tool_facts() {
        assert_eq!(AOT.run_method, "inpaint.aot");
        assert_eq!(AOT.unload_method, "inpaint.aot.unload");
        assert_eq!(AOT.call_timeout, Duration::from_secs(300));
        let [param] = AOT.params else {
            panic!("AOT has exactly one parameter");
        };
        assert_eq!((param.key, param.min, param.max, param.default), ("inpaint_size", 256, 4096, 2048));
        assert_eq!((AOT.frame.multiple, AOT.frame.min_side), (8, 8));
        assert_eq!(AOT.salt("params"), "cleaning_aot_params");
        assert_eq!((AOT.settings_path)().file_name().and_then(|name| name.to_str()), Some("aot_engine_settings.json"));
        assert!(AOT.note.is_none());
        assert!(matches!(AOT.source, ModelSource::MainRepoOnRun { .. }));
    }
}
