/*
File: cleaning/tools/ai_editor/engines/mask_inpaint/wire.rs

Purpose:
The engine's contract with the Python AI backend, for every model alike: the request header
(`run_header`), what a run does about the weights first (`prepare_model`: the main-repository
ensure, or the catalog file resolution `catalog_paths_with`), the blocking run
(`run_mask_inpaint`) and the unload (`unload_mask_inpaint`). The blob packing, the plain call, the
strict answer decode and the `CallError` mapping are the shared `tools::backend_call`. Everything
except `run_header` runs on a WORKER thread.

Key functions:
- `run_header()`, `prepare_model()`, `catalog_paths_with()`, `run_mask_inpaint()`,
  `unload_mask_inpaint()`

Notes:
The wire belongs to the BACKEND: the methods, the `image_len` / `mask_len` header ints, the
`params` object, the `model_files` object of a catalog model (role -> absolute path, v30), the
`image_png ++ mask_png` request blob and the result PNG in the RESPONSE BLOB.
Changing any of it is a `PROTOCOL_VERSION` change agreed with the Python side. The mask travels as
an L8 PNG of the host's painted bytes; every backend here binarizes it (`> 0` is the hole) and
composites the answer inside it, so the answer is final pixels.
*/

use super::*;
use crate::tools::backend_call::{concat_image_mask, decode_region_answer_png, plain_backend_call, unload_backend_call};

/// Builds the request header of one run of `desc`: the two blob segment lengths, the
/// descriptor's parameters (exactly its keys, at their effective values) and, for a catalog
/// model, `model_files` (what [`prepare_model`] answered). A main-repository model has no
/// `model_files` key at all: its backend method resolves its own fixed file.
#[must_use]
pub(super) fn run_header(desc: &MaskInpaintDescriptor, settings: &MaskInpaintSettings, model_files: Option<Map<String, Value>>, image_len: usize, mask_len: usize) -> Value {
    let mut header = json!({
        "image_len": image_len,
        "mask_len": mask_len,
        "params": Value::Object(settings.normalized_params(desc)),
    });
    if let (Some(files), Value::Object(fields)) = (model_files, &mut header) {
        fields.insert(backend_ipc::protocol::HEADER_MODEL_FILES.to_string(), Value::Object(files));
    }
    header
}

/// Makes sure the weights of `desc` are on disk before a run, and answers the request's
/// `model_files` object when the source has one. Blocking, worker thread only.
///
/// A main-repository source is ensured (it may download; the download is reported through
/// `downloads` and stops when its cancel flag is raised) and answers `None`. A catalog source
/// downloads nothing: its files are probed stat-only and resolved ([`catalog_paths_with`]).
///
/// # Errors
/// The «processing cancelled» sentence for a cancelled download, the ensure's own message for a
/// failed one; for a catalog source, the refusals of [`catalog_paths_with`].
pub(super) fn prepare_model(desc: &MaskInpaintDescriptor, downloads: &mut EnsureCtx<'_>) -> Result<Option<Map<String, Value>>, String> {
    match desc.source {
        // The checkpoint path is not sent: a main-repo method (`inpaint.aot`) resolves its own,
        // fixed file under the same models root, so the ensure only has to put it there.
        ModelSource::MainRepoOnRun { ensure } => ensure(&config::models_dir(), downloads).map(|_checkpoint| None).map_err(|error| match error {
            ModelEnsureError::Cancelled => t!("cleaning.mask_editor.processing_cancelled_status").to_string(),
            ModelEnsureError::Failed(text) => text,
        }),
        ModelSource::Catalog { .. } => {
            let side_models_root = config::side_models_dir();
            catalog_paths_with(desc, &side_models_root, &|spec| external_model_status(&side_models_root, spec)).map(Some)
        }
    }
}

/// The `model_files` object of a catalog descriptor: every role mapped to the absolute path of
/// its file under `side_models_root`, given the stat-only probe answers `status`. An empty map
/// for a main-repository source (which never sends one).
///
/// # Errors
/// While any spec of the bundle is not `Installed`: «not downloaded», naming `desc`'s title and
/// the exact caption the panel's download block offers for these answers. A path that is not
/// UTF-8: the shared «model path is not UTF-8» refusal (never a lossy path on the wire).
pub(super) fn catalog_paths_with(desc: &MaskInpaintDescriptor, side_models_root: &Path, status: &dyn Fn(&ExternalModelSpec) -> ExternalModelStatus) -> Result<Map<String, Value>, String> {
    let files = match desc.source {
        ModelSource::Catalog { files } => files,
        // Nothing to resolve: a main-repository model sends no `model_files`.
        ModelSource::MainRepoOnRun { .. } => return Ok(Map::new()),
    };
    let statuses: Vec<(&ExternalModelSpec, ExternalModelStatus)> = desc.source.catalog_bundle().into_iter().map(|spec| (spec, status(spec))).collect();
    if let Some((spec, answer)) = statuses.iter().find(|(_, answer)| *answer != ExternalModelStatus::Installed) {
        ms_log::runtime_log::log_info(format!("[cleaning] {} run refused, '{}' is not installed ({answer:?})", desc.log_label, spec.id));
        return Err(tf!("cleaning.tools.mask_inpaint.model_not_downloaded_error", model = (desc.title)(), button = download_label_for_statuses(&statuses)));
    }
    let mut paths = Map::new();
    for file in files {
        let path = file.spec.local_dir(side_models_root).join(file.file);
        let wire = path.to_str().map(str::to_owned).ok_or_else(|| tf!("translation.ocr.model_path_not_utf8_error", path = path.display()))?;
        paths.insert(file.role.to_string(), Value::String(wire));
    }
    Ok(paths)
}

/// Runs one pass of `desc` and returns the result image, exactly the size of `region`.
///
/// Blocking, worker thread only: it first makes sure of the weights (which may download, see
/// [`prepare_model`]), then sends the region PNG and the L8 mask PNG (`mask` is the host's painted
/// layer, exactly `width * height` bytes, put on the wire verbatim).
///
/// # Errors
/// A localized message when the mask does not match the region, when the model cannot be
/// fetched, when the backend refuses the call, or when the answer is not a PNG of the region's
/// size.
pub(super) fn run_mask_inpaint(
    desc: &MaskInpaintDescriptor,
    region: &egui::ColorImage,
    mask: &[u8],
    settings: &MaskInpaintSettings,
    downloads: &mut EnsureCtx<'_>,
) -> Result<egui::ColorImage, String> {
    let (width, height) = (region.size[0], region.size[1]);
    if mask.len() != width.saturating_mul(height) {
        return Err(t!("cleaning.inpaint.size_mismatch_error").to_string());
    }
    let model_files = prepare_model(desc, downloads)?;

    let image_png = encode_color_image_png_rgba(region)?;
    let mask_png = encode_mask_png_l8(mask, width, height)?;
    let header = run_header(desc, settings, model_files, image_png.len(), mask_png.len());
    ms_log::runtime_log::log_info(format!("[cleaning] {} run: {width}x{height} region, params {}", desc.log_label, header["params"]));
    let blob = concat_image_mask(&image_png, &mask_png);
    let started = Instant::now();
    let answer = plain_backend_call(desc.run_method, header, &blob, desc.call_timeout).and_then(|(_response_header, out_bytes)| decode_region_answer_png(&out_bytes, width, height));
    match &answer {
        Ok(_) => ms_log::runtime_log::log_info(format!("[cleaning] {} run finished in {} ms", desc.log_label, started.elapsed().as_millis())),
        Err(err) => ms_log::runtime_log::log_warn(format!("[cleaning] {} run failed after {} ms: {err}", desc.log_label, started.elapsed().as_millis())),
    }
    answer
}

/// Asks the backend to drop the model of `desc`. Blocking, worker thread only.
///
/// # Errors
/// A localized message when the call fails.
pub(super) fn unload_mask_inpaint(desc: &MaskInpaintDescriptor) -> Result<(), String> {
    // `false` means "nothing was resident", which is not a failure: the caller's confirmation
    // says the same either way.
    unload_backend_call(desc.unload_method, desc.call_timeout).map(|_unloaded| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The AOT header is byte-for-byte the legacy tool's literal, for every stored value.
    #[test]
    fn the_aot_header_equals_the_legacy_literal() {
        for inpaint_size in [256u32, 2048, 4096] {
            let settings: MaskInpaintSettings = serde_json::from_value(json!({ "inpaint_size": inpaint_size })).expect("settings");
            let legacy = json!({
                "image_len": 11usize,
                "mask_len": 3usize,
                "params": {
                    "inpaint_size": inpaint_size,
                }
            });
            let header = run_header(&AOT, &settings, None, 11, 3);
            assert_eq!(
                serde_json::to_string(&header).expect("serialize"),
                serde_json::to_string(&legacy).expect("serialize"),
                "inpaint_size {inpaint_size}"
            );
        }
        let fresh = run_header(&AOT, &MaskInpaintSettings::default(), None, 1, 1);
        assert_eq!(fresh["params"], json!({ "inpaint_size": 2048 }), "a fresh file sends the legacy default");
    }

    /// A stored key the descriptor does not declare never reaches the wire.
    #[test]
    fn the_header_carries_only_declared_params() {
        let settings: MaskInpaintSettings = serde_json::from_value(json!({ "inpaint_size": 1, "foreign": 5 })).expect("settings");
        let header = run_header(&AOT, &settings, None, 1, 1);
        assert_eq!(header["params"], json!({ "inpaint_size": 256 }), "clamped, and nothing foreign");
    }

    /// Holds the process-wide locale lock with English installed, so two `tf!` calls of one
    /// assertion read the same catalog while another test switches locales.
    fn locale_guard() -> std::sync::MutexGuard<'static, ()> {
        let guard = config::locale_store::GLOBAL_LOCALE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let tag = ms_i18n::LocaleTag::parse("en").expect("the `en` tag parses");
        ms_i18n::set_locale(&tag).expect("the embedded English catalog installs");
        guard
    }

    /// With every spec installed, each role maps to its file's absolute path under the root.
    #[test]
    fn installed_catalog_files_resolve_to_their_role_paths() {
        let root = Path::new("/models/side_models");
        let zits = catalog_paths_with(&ZITS, root, &|_spec| ExternalModelStatus::Installed).expect("installed");
        let expected = json!({
            "lsm_hawp": "/models/side_models/ZITS/best_lsm_hawp.pth",
            "tsr": "/models/side_models/ZITS/best_transformer_places2.pth",
            "structure_upsample": "/models/side_models/ZITS/StructureUpsampling.pth",
            "ftr": "/models/side_models/ZITS/InpaintingModel_best_gen.pth",
        });
        assert_eq!(Value::Object(zits), expected);
        let zits_pp = catalog_paths_with(&ZITS_PP, root, &|_spec| ExternalModelStatus::Installed).expect("installed");
        let expected = json!({
            "model": "/models/side_models/ZITS_PP/last.safetensors",
            "lsm_hawp": "/models/side_models/ZITS_PP/best_lsm_hawp.safetensors",
        });
        assert_eq!(Value::Object(zits_pp), expected);
        assert!(catalog_paths_with(&AOT, root, &|_spec| ExternalModelStatus::Missing).expect("no catalog").is_empty(), "a main-repo model resolves nothing");
    }

    /// A missing or half-downloaded bundle is refused naming the model and the exact caption the
    /// download block offers for the same answers (Download, or Resume for a partial one).
    #[test]
    fn a_run_without_its_files_is_refused_with_the_buttons_label() {
        let _locale = locale_guard();
        let root = Path::new("/models/side_models");
        for desc in [&ZITS, &ZITS_PP] {
            let bundle = desc.source.catalog_bundle();
            let refused = catalog_paths_with(desc, root, &|_spec| ExternalModelStatus::Missing).expect_err("nothing is installed");
            let statuses: Vec<(&ExternalModelSpec, ExternalModelStatus)> = bundle.iter().map(|spec| (*spec, ExternalModelStatus::Missing)).collect();
            assert_eq!(refused, tf!("cleaning.tools.mask_inpaint.model_not_downloaded_error", model = (desc.title)(), button = download_label_for_statuses(&statuses)), "{}", desc.id);

            let first = bundle[0].id;
            let partial = |spec: &ExternalModelSpec| if spec.id == first { ExternalModelStatus::Partial { bytes_present: 1 } } else { ExternalModelStatus::Installed };
            let refused = catalog_paths_with(desc, root, &partial).expect_err("one spec is unfinished");
            let statuses: Vec<(&ExternalModelSpec, ExternalModelStatus)> = bundle.iter().map(|spec| (*spec, partial(spec))).collect();
            let button = download_label_for_statuses(&statuses);
            assert_eq!(refused, tf!("cleaning.tools.mask_inpaint.model_not_downloaded_error", model = (desc.title)(), button = button.as_str()), "{}", desc.id);
        }
    }

    /// `model_files` is in the header exactly for a catalog model, and nowhere else.
    #[test]
    fn the_header_carries_model_files_only_for_a_catalog_model() {
        let settings = MaskInpaintSettings::default();
        let root = Path::new("/models/side_models");
        let aot = run_header(&AOT, &settings, None, 1, 1);
        assert!(aot.get(backend_ipc::protocol::HEADER_MODEL_FILES).is_none(), "{aot}");
        for desc in [&ZITS, &ZITS_PP] {
            let files = catalog_paths_with(desc, root, &|_spec| ExternalModelStatus::Installed).expect("installed");
            let header = run_header(desc, &settings, Some(files.clone()), 3, 4);
            assert_eq!(header[backend_ipc::protocol::HEADER_MODEL_FILES], Value::Object(files), "{}", desc.id);
            assert_eq!(header["params"], json!({ "inpaint_size": 1024 }), "{}: the fresh default", desc.id);
            assert_eq!((header["image_len"].as_u64(), header["mask_len"].as_u64()), (Some(3), Some(4)));
        }
    }

    /// A stored working size below ZITS++'s floor is clamped to it, never sent (the backend
    /// refuses a value outside its window).
    #[test]
    fn a_stored_size_outside_the_window_is_clamped_to_the_backends() {
        let settings: MaskInpaintSettings = serde_json::from_value(json!({ "inpaint_size": 256 })).expect("settings");
        assert_eq!(run_header(&ZITS_PP, &settings, None, 1, 1)["params"], json!({ "inpaint_size": 512 }));
        assert_eq!(run_header(&ZITS, &settings, None, 1, 1)["params"], json!({ "inpaint_size": 256 }));
    }

    /// A mask of the wrong length is refused before anything else happens (no ensure, no call).
    #[test]
    fn a_mask_of_the_wrong_length_is_refused_first() {
        let region = egui::ColorImage::new([2, 2], vec![Color32::BLACK; 4]);
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let mut progress = |_event: &ms_sysprobe::ai_models::ModelDownloadEvent| panic!("no download may start");
        let mut downloads = EnsureCtx { cancel: &cancel, progress: &mut progress };
        assert_eq!(
            run_mask_inpaint(&AOT, &region, &[0u8; 3], &MaskInpaintSettings::default(), &mut downloads),
            Err(t!("cleaning.inpaint.size_mismatch_error").to_string())
        );
    }
}
