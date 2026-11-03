/*
File: cleaning/tools/ai_editor/engines/mask_inpaint/models/test_support.rs

Purpose:
A descriptor with TWO parameters that no product code reaches, so the model-agnostic tests of the
settings (clamp, default, foreign keys, the wire view) exercise more than AOT's single key. Its
backend methods and model ensure are never called; its settings path is a fictional temp-dir name
the test build's writer never creates.

Key functions:
- `test_descriptor()`
*/

use super::*;

/// The test descriptor's model ensure: refuses, because no test may download anything.
fn refuse_ensure(_models_root: &Path, _downloads: &mut EnsureCtx<'_>) -> Result<PathBuf, ModelEnsureError> {
    Err(ModelEnsureError::Failed("the test descriptor has no model".to_string()))
}

static TEST_DESCRIPTOR: MaskInpaintDescriptor = MaskInpaintDescriptor {
    id: "mask_inpaint_test",
    salt_stem: "cleaning_mask_inpaint_test",
    log_label: "mask-inpaint test",
    title: || "TEST",
    run_method: "test.mask_inpaint",
    unload_method: "test.mask_inpaint.unload",
    call_timeout: Duration::from_secs(1),
    params: &[
        IntParam { key: "size", label: || "size", hint: || "size", min: 256, max: 2048, default: 1024 },
        IntParam { key: "steps", label: || "steps", hint: || "steps", min: 1, max: 50, default: 8 },
    ],
    frame: FrameConstraints { multiple: 8, min_side: 8, ..FrameConstraints::UNCONSTRAINED },
    mask_tint: ms_theme::canvas::MASK_TINT,
    settings_path: || std::env::temp_dir().join("ms_mask_inpaint_test_descriptor_never_written.json"),
    save_settings: |settings| save_mask_inpaint_settings(&TEST_DESCRIPTOR, settings),
    source: ModelSource::MainRepoOnRun { ensure: refuse_ensure },
    note: None,
};

/// The two-parameter test descriptor (`size` 256..=2048 default 1024, `steps` 1..=50 default 8).
#[must_use]
pub(in crate::tools::ai_editor::engines::mask_inpaint) fn test_descriptor() -> &'static MaskInpaintDescriptor {
    &TEST_DESCRIPTOR
}
