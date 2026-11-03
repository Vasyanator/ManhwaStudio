/*
File: crates/ms-model-store/src/display.rs

Purpose:
The user-facing names and sizes of app-managed models, shared by every surface that lists or
downloads them: the display name of every catalog spec, the localized PaddleOCR-VL variant
label and the byte-size formatter. Pure (reads only the active i18n catalog); product names and
technical tokens (quant ids, dtypes) are i18n exclusions.

Key items:
- `external_model_display_name()`: the user-facing name of every catalog spec (FLUX.2 klein,
  FLUX.3 klein, Fibo 2.0 Edit Turbo and Qwen Image 2.1 Turbo parts through the catalog's reverse
  lookups `flux2_klein_spec_role`, `flux3_klein_spec_role`, `fibo2_edit_spec_role`,
  `qwen_image21_spec_role`; the ZITS networks through `zits_spec_role`).
- `paddle_vl_variant_label()`: the localized label of a PaddleOCR-VL weight variant.
- `bundle_display_name()`: a bundle's specs' names joined.
- `main_repo_display_name()`: the name of a main-repository entry.
- `model_display_name()`: the name of a registry model row: its product name, or the localized
  name of a row that has none (the one reader of `ModelEntry::name` a UI uses).
- `external_model_short_name()`, `main_repo_short_name()`: the same names for a list that already
  shows the model and the part above them.
- `format_bytes()`: integer-only, localized byte-size formatter.
- `reline_error_message()`, `waifu2x_install_error_message()`: what a failure of those two stores
  says; a job's notice and a launcher run read the same text.
*/

use ms_config::{Flux2EncoderSource, Flux2WeightAxis};
use ms_sysprobe::ai_models::easyocr::{EasyOcrScript, easyocr_spec};
#[cfg(not(target_arch = "wasm32"))]
use ms_download::DownloadError;
use ms_sysprobe::ai_models::external::ExternalModelSpec;
#[cfg(not(target_arch = "wasm32"))]
use ms_sysprobe::ai_models::reline::RelineError;
#[cfg(not(target_arch = "wasm32"))]
use ms_sysprobe::ai_models::waifu2x::Waifu2xInstallError;
use ms_sysprobe::ai_models::registry::{Artifact, MainRepoEntry, ModelEntry, all_models};
use ms_sysprobe::ai_models::external_catalog::{
    BABERU_OCR, EditSpecRole, FLUX2_KLEIN_4B_OBJECT_REMOVE_LORA, Flux1FillSpecRole, Flux2SpecRole, Flux3SpecRole, MANGA_OCR_BASE_TORCH, PaddleVlVariant, SDXL_CONFIG_BASE, SDXL_CONFIG_INPAINT, SDXL_INPAINT_FP16,
    SURYA_DETECTION_2025_05_07, SURYA_RECOGNITION_2025_09_23, WatermarkSpecRole, ZITS_PP, ZitsSpecRole, fibo2_edit_spec_role, flux1_fill_spec_role, flux2_klein_spec_role, flux3_klein_spec_role,
    qwen_image21_spec_role, watermark_spec_role, zits_spec_role,
};

/// Localized user-facing text of a failed Reline catalog read or model download. English
/// diagnostic detail stays in the log. `Cancelled` has its own notice in a job; this text exists for
/// a caller without one.
#[cfg(not(target_arch = "wasm32"))]
#[must_use]
pub fn reline_error_message(err: &RelineError) -> String {
    match err {
        RelineError::Cancelled => t!("translation.ocr_model.cancelled_status").to_string(),
        RelineError::CatalogUnavailable(_) => t!("settings.models.reline_catalog_unavailable_error").to_string(),
        RelineError::CatalogMalformed { .. } => t!("settings.models.reline_catalog_malformed_error").to_string(),
        RelineError::NoDirectDownload { name, source_page } => match source_page {
            Some(page) => tf!("settings.models.reline_manual_download_error", name = name, page = page),
            None => tf!("settings.models.reline_no_download_error", name = name),
        },
        RelineError::InsecureUrl { .. } => t!("settings.models.reline_insecure_url_error").to_string(),
        RelineError::UnsupportedFilename { filename } => tf!("settings.models.reline_unsupported_file_error", file = filename),
        RelineError::Busy { name } => tf!("settings.models.reline_busy_error", name = name),
        RelineError::Download(DownloadError::Cancelled) => t!("translation.ocr_model.cancelled_status").to_string(),
        RelineError::Download(DownloadError::Io { path, .. }) | RelineError::Io { path, .. } => tf!("settings.models.reline_write_error", path = path.display()),
        RelineError::Download(DownloadError::Http { .. } | DownloadError::Busy { .. } | DownloadError::InvalidRequest { .. } | DownloadError::SizeMismatch { .. } | DownloadError::HashMismatch { .. } | DownloadError::Archive { .. }) => {
            t!("settings.models.reline_download_error").to_string()
        }
        RelineError::ArchiveCorrupt { .. } => t!("settings.models.reline_archive_corrupt_error").to_string(),
        RelineError::NoCheckpoint { .. } => t!("settings.models.reline_no_checkpoint_error").to_string(),
        RelineError::Unpack(_) => t!("settings.models.reline_unpack_error").to_string(),
        RelineError::TooLarge { name, bytes, limit } => tf!("settings.models.reline_too_large_error", name = name, size = format_bytes(*bytes), limit = format_bytes(*limit)),
    }
}

/// Localized user-facing text of a failed waifu2x install.
#[cfg(not(target_arch = "wasm32"))]
#[must_use]
pub fn waifu2x_install_error_message(err: &Waifu2xInstallError) -> String {
    match err {
        Waifu2xInstallError::Unavailable(unavailable) => unavailable.user_message(),
        Waifu2xInstallError::Download { source, .. } => waifu2x_download_message(source).to_owned(),
        Waifu2xInstallError::Cancelled => t!("launcher.new_project.waifu2x.stopped_on_close").to_string(),
        Waifu2xInstallError::OpenArchive { .. } => t!("launcher.new_project.waifu2x.open_archive_error").to_string(),
        Waifu2xInstallError::ReadArchive { .. } => t!("launcher.new_project.waifu2x.read_archive_error").to_string(),
        Waifu2xInstallError::ReadEntry { .. } => t!("launcher.new_project.waifu2x.extract_archive_error").to_string(),
        Waifu2xInstallError::UnsafeEntry { .. } => t!("launcher.new_project.waifu2x.unsafe_path_error").to_string(),
        Waifu2xInstallError::PrepareFolder { .. } | Waifu2xInstallError::Publish { .. } => t!("launcher.new_project.waifu2x.prepare_folder_error").to_string(),
        Waifu2xInstallError::CreateDir { .. } => t!("launcher.new_project.waifu2x.create_dir_from_archive_error").to_string(),
        Waifu2xInstallError::WriteFile { .. } => t!("launcher.new_project.waifu2x.write_file_from_archive_error").to_string(),
        Waifu2xInstallError::ExtractFile { .. } => t!("launcher.new_project.waifu2x.extract_file_error").to_string(),
    }
}

/// The user text of a failed waifu2x package download.
#[cfg(not(target_arch = "wasm32"))]
fn waifu2x_download_message(err: &DownloadError) -> &'static str {
    match err {
        DownloadError::Cancelled => t!("launcher.new_project.waifu2x.stopped_on_close"),
        DownloadError::Http { .. } => t!("launcher.new_project.waifu2x.download_error_check_internet"),
        DownloadError::Io { .. } => t!("launcher.new_project.waifu2x.write_archive_error"),
        DownloadError::Busy { .. } | DownloadError::InvalidRequest { .. } | DownloadError::SizeMismatch { .. } | DownloadError::HashMismatch { .. } | DownloadError::Archive { .. } => {
            t!("launcher.new_project.waifu2x.download_error")
        }
    }
}

/// Display name of a bundle: its specs' names joined with " + ".
#[must_use]
pub fn bundle_display_name(specs: &[&'static ExternalModelSpec]) -> String {
    specs.iter().map(|spec| external_model_display_name(spec)).collect::<Vec<_>>().join(" + ")
}

/// Display name of a main-repository entry: its own variant name where a model lists several
/// (product names and technical tokens stay literal; a PaddleOCR language is translated), else
/// the product name of the model that lists it, the entry id for one no model lists (the id is
/// the diagnostic itself).
#[must_use]
pub fn main_repo_display_name(entry: &MainRepoEntry) -> String {
    let variant = match entry.id {
        "manga_base_onnx" => "MangaOCR base",
        "manga_2025_onnx" => "MangaOCR 2025",
        "lama_best" => "LaMa best",
        "lama_large_512px" => "LaMa large 512px",
        "lama_anime_manga_big" => "LaMa anime-manga-big",
        "lama_1anime_manga_big" => "LaMa 1anime-manga-big",
        "lama_mpe" => "LaMa-MPE",
        _ => "",
    };
    if !variant.is_empty() {
        return variant.to_owned();
    }
    if let Some(name) = paddle_entry_name(entry.id) {
        return name.to_owned();
    }
    all_models()
        .iter()
        .find(|model| {
            model.parts.iter().flat_map(|part| part.leaves).any(|leaf| matches!(leaf.artifact, Artifact::MainRepo(listed) if listed.id == entry.id))
        })
        .map_or_else(|| entry.id.to_owned(), model_display_name)
}

/// Display name of a registry model row: the product name it carries (an i18n exclusion), or
/// the localized name of the one row that is a task, not a product.
#[must_use]
pub fn model_display_name(model: &ModelEntry) -> String {
    match model.id {
        "watermark_removal" => t!("translation.ocr_model.watermark_removal_model_name").to_owned(),
        _ => model.name.to_owned(),
    }
}

/// A main-repository entry's name under its model's row, where the model's name would only repeat.
/// The entry's full name for one without a shorter form. Version tokens and checkpoint names stay
/// literal (i18n exclusions), a PaddleOCR language is translated.
#[must_use]
pub fn main_repo_short_name(entry: &MainRepoEntry) -> String {
    let short = match entry.id {
        "manga_base_onnx" => "base",
        "manga_2025_onnx" => "2025",
        "lama_best" => "best",
        "lama_large_512px" => "large 512px",
        "lama_anime_manga_big" => "anime-manga-big",
        "lama_1anime_manga_big" => "1anime-manga-big",
        "lama_mpe" => "MPE",
        "paddle_detector" => t!("settings.models.short.paddle_detector"),
        "paddle_rec_english" => t!("settings.models.short.paddle_english"),
        "paddle_rec_latin" => t!("settings.models.short.paddle_latin"),
        "paddle_rec_eslav" => t!("settings.models.short.paddle_eslav"),
        "paddle_rec_korean" => t!("settings.models.short.paddle_korean"),
        "paddle_rec_chinese" => t!("settings.models.short.paddle_chinese"),
        "paddle_rec_thai" => t!("settings.models.short.paddle_thai"),
        "paddle_rec_greek" => t!("settings.models.short.paddle_greek"),
        "paddle_rec_arabic" => t!("settings.models.short.paddle_arabic"),
        "paddle_rec_hindi" => t!("settings.models.short.paddle_hindi"),
        "paddle_rec_telugu" => t!("settings.models.short.paddle_telugu"),
        "paddle_rec_tamil" => t!("settings.models.short.paddle_tamil"),
        _ => return main_repo_display_name(entry),
    };
    short.to_owned()
}

/// A catalog spec's name under its model's and part's rows: "GGUF Q8_0", not the whole
/// [`external_model_display_name`], which stays the name of tooltips and job texts. A spec without
/// a shorter form keeps its full name: the watermark networks, whose product name is all they have.
#[must_use]
pub fn external_model_short_name(spec: &ExternalModelSpec) -> String {
    if let Some(name) = flux2_klein_short_name(spec).or_else(|| flux3_klein_short_name(spec)).or_else(|| edit_model_short_name(spec)) {
        return name;
    }
    if let Some(role) = flux1_fill_spec_role(spec.id) {
        return match role {
            Flux1FillSpecRole::Components => t!("settings.models.short.components").to_owned(),
            Flux1FillSpecRole::Gguf(quant) => gguf_short_name(quant.wire()),
        };
    }
    if let Some(role) = zits_spec_role(spec.id) {
        return zits_short_name(role).to_owned();
    }
    if let Some(variant) = PaddleVlVariant::ALL.into_iter().find(|variant| variant.spec().id == spec.id) {
        return paddle_vl_short_name(variant).to_owned();
    }
    if let Some(script) = EasyOcrScript::ALL.into_iter().find(|script| easyocr_spec(*script).id == spec.id) {
        return easyocr_script_name(script).to_owned();
    }
    let short = match spec.id {
        id if id == SURYA_DETECTION_2025_05_07.id => t!("settings.models.short.surya_detection"),
        id if id == SURYA_RECOGNITION_2025_09_23.id => t!("settings.models.short.surya_recognition"),
        // Product and technical tokens, i18n exclusions.
        id if id == SDXL_CONFIG_BASE.id => "base",
        id if id == SDXL_CONFIG_INPAINT.id => "inpainting",
        id if id == SDXL_INPAINT_FP16.id => "inpainting, fp16",
        id if id == MANGA_OCR_BASE_TORCH.id => "base (PyTorch)",
        // The LoRA is the only leaf of its part: the part's own title is all that is left to say.
        id if id == FLUX2_KLEIN_4B_OBJECT_REMOVE_LORA.id => t!("settings.models.part.object_remove_lora"),
        _ => return external_model_display_name(spec),
    };
    short.to_owned()
}

/// The short name of a GGUF file: format and quant, technical literals (i18n exclusions).
fn gguf_short_name(quant: &str) -> String {
    format!("GGUF {quant}")
}

/// [`external_model_short_name`] of a FLUX.2 klein spec, `None` for any other spec. The dtype and
/// quant tokens are literals, as in [`flux2_klein_display_name`].
fn flux2_klein_short_name(spec: &ExternalModelSpec) -> Option<String> {
    let name = match flux2_klein_spec_role(spec.id)? {
        Flux2SpecRole::Base { .. } => t!("settings.models.short.base_files").to_owned(),
        Flux2SpecRole::TextEncoderConfig { .. } => t!("settings.models.short.config_files").to_owned(),
        Flux2SpecRole::SingleFileTransformer { .. } => t!("settings.models.short.single_file_sdcpp").to_owned(),
        Flux2SpecRole::LegacyTransformer { .. } => t!("settings.models.short.diffusers_format").to_owned(),
        Flux2SpecRole::Weights { axis, source, format, .. } => match (axis, format.quant_token()) {
            (_, Some(quant)) => gguf_short_name(quant),
            (Flux2WeightAxis::Transformer, None) => "bf16".to_owned(),
            (Flux2WeightAxis::TextEncoder, None) => source.unquantized_token().to_owned(),
        },
    };
    Some(name)
}

/// [`external_model_short_name`] of a FLUX.3 klein spec, `None` for any other spec.
fn flux3_klein_short_name(spec: &ExternalModelSpec) -> Option<String> {
    let name = match flux3_klein_spec_role(spec.id)? {
        Flux3SpecRole::Base => t!("settings.models.short.base_files").to_owned(),
        Flux3SpecRole::DitConfig => t!("settings.models.short.config_files").to_owned(),
        Flux3SpecRole::Dit(format) => format.quant_token().map_or_else(|| format.wire().to_owned(), gguf_short_name),
        Flux3SpecRole::TextEncoder(format) => format.quant_token().map_or_else(|| format.wire().to_owned(), gguf_short_name),
    };
    Some(name)
}

/// [`external_model_short_name`] of a Fibo 2.0 Edit Turbo or Qwen Image 2.1 Turbo spec, `None` for
/// any other spec and for the vision file, which has no shorter form than its full name.
fn edit_model_short_name(spec: &ExternalModelSpec) -> Option<String> {
    let name = match fibo2_edit_spec_role(spec.id).or_else(|| qwen_image21_spec_role(spec.id))? {
        // A technical token, an i18n exclusion.
        EditSpecRole::Vae => "VAE".to_owned(),
        EditSpecRole::EncoderBase => t!("settings.models.short.config_files").to_owned(),
        EditSpecRole::Dit(format) => format.quant_token().map_or_else(|| format.wire().to_owned(), gguf_short_name),
        EditSpecRole::Encoder(format) => format.quant_token().map_or_else(|| format.wire().to_owned(), gguf_short_name),
        EditSpecRole::Vision => return None,
    };
    Some(name)
}

/// The short name of a ZITS network under the ZITS row.
fn zits_short_name(role: ZitsSpecRole) -> &'static str {
    match role {
        ZitsSpecRole::LsmHawp => t!("settings.models.short.zits_lsm_hawp"),
        ZitsSpecRole::Tsr => t!("settings.models.short.zits_tsr"),
        ZitsSpecRole::StructureUpsampler => t!("settings.models.short.zits_ssu"),
        ZitsSpecRole::FtrHr => t!("settings.models.short.zits_ftr"),
    }
}

/// The full name of a ZITS network: the product name with the network's role.
fn zits_display_name(role: ZitsSpecRole) -> &'static str {
    match role {
        ZitsSpecRole::LsmHawp => t!("translation.ocr_model.zits_lsm_hawp_name"),
        ZitsSpecRole::Tsr => t!("translation.ocr_model.zits_tsr_name"),
        ZitsSpecRole::StructureUpsampler => t!("translation.ocr_model.zits_ssu_name"),
        ZitsSpecRole::FtrHr => t!("translation.ocr_model.zits_ftr_name"),
    }
}

/// The short label of a PaddleOCR-VL weight variant.
fn paddle_vl_short_name(variant: PaddleVlVariant) -> &'static str {
    match variant {
        PaddleVlVariant::Official16 => t!("settings.models.short.paddle_vl_1_6"),
        PaddleVlVariant::Official15 => t!("settings.models.short.paddle_vl_1_5"),
        PaddleVlVariant::MangaJa => t!("settings.models.short.paddle_vl_manga_ja"),
    }
}

/// The localized name of an EasyOCR script.
fn easyocr_script_name(script: EasyOcrScript) -> &'static str {
    match script {
        EasyOcrScript::English => t!("settings.models.short.easyocr_english"),
        EasyOcrScript::Thai => t!("settings.models.short.easyocr_thai"),
        EasyOcrScript::ChineseTra => t!("settings.models.short.easyocr_chinese_tra"),
        EasyOcrScript::ChineseSim => t!("settings.models.short.easyocr_chinese_sim"),
        EasyOcrScript::Japanese => t!("settings.models.short.easyocr_japanese"),
        EasyOcrScript::Korean => t!("settings.models.short.easyocr_korean"),
        EasyOcrScript::Tamil => t!("settings.models.short.easyocr_tamil"),
        EasyOcrScript::Telugu => t!("settings.models.short.easyocr_telugu"),
        EasyOcrScript::Kannada => t!("settings.models.short.easyocr_kannada"),
        EasyOcrScript::Bengali => t!("settings.models.short.easyocr_bengali"),
        EasyOcrScript::Arabic => t!("settings.models.short.easyocr_arabic"),
        EasyOcrScript::Devanagari => t!("settings.models.short.easyocr_devanagari"),
        EasyOcrScript::Cyrillic => t!("settings.models.short.easyocr_cyrillic"),
        EasyOcrScript::Latin => t!("settings.models.short.easyocr_latin"),
    }
}

/// The localized name of a PaddleOCR main-repository entry; `None` for any other id.
fn paddle_entry_name(id: &str) -> Option<&'static str> {
    Some(match id {
        "paddle_detector" => t!("settings.models.variant.paddle_detector"),
        "paddle_rec_english" => t!("settings.models.variant.paddle_rec_english"),
        "paddle_rec_latin" => t!("settings.models.variant.paddle_rec_latin"),
        "paddle_rec_eslav" => t!("settings.models.variant.paddle_rec_eslav"),
        "paddle_rec_korean" => t!("settings.models.variant.paddle_rec_korean"),
        "paddle_rec_chinese" => t!("settings.models.variant.paddle_rec_chinese"),
        "paddle_rec_thai" => t!("settings.models.variant.paddle_rec_thai"),
        "paddle_rec_greek" => t!("settings.models.variant.paddle_rec_greek"),
        "paddle_rec_arabic" => t!("settings.models.variant.paddle_rec_arabic"),
        "paddle_rec_hindi" => t!("settings.models.variant.paddle_rec_hindi"),
        "paddle_rec_telugu" => t!("settings.models.variant.paddle_rec_telugu"),
        "paddle_rec_tamil" => t!("settings.models.variant.paddle_rec_tamil"),
        _ => return None,
    })
}

/// Display name of an external model spec for user-facing text: the engine's product name
/// for Baberu OCR, the localized variant label for a PaddleOCR-VL variant, "EasyOCR" with the
/// recognizer file of its script, localized names for the Surya checkpoints, the SDXL
/// downloads, the FLUX.2 klein package parts (each names its variant; a GGUF part its quant
/// token, an unquantized encoder its dtype, the uncensored encoder says so; the 4B
/// object-removal LoRA, which has no package role, by its constant) and the FLUX.3
/// klein package parts (base, the DiT and the text encoder, each with its format); the
/// spec id for a spec this table does not know (logged once per call site would be noise: the
/// id is the diagnostic itself). FLUX.1 Fill, the watermark networks and the four ZITS networks
/// follow the same scheme; ZITS++ is its product name.
#[must_use]
pub fn external_model_display_name(spec: &ExternalModelSpec) -> String {
    if let Some(name) = flux2_klein_display_name(spec) {
        return name;
    }
    if let Some(name) = flux3_klein_display_name(spec).or_else(|| fibo2_edit_display_name(spec)).or_else(|| qwen_image21_display_name(spec)) {
        return name;
    }
    if let Some(role) = flux1_fill_spec_role(spec.id) {
        return match role {
            Flux1FillSpecRole::Components => t!("translation.ocr_model.flux1_fill_components_name").to_owned(),
            // Product name and quant token, both i18n exclusions.
            Flux1FillSpecRole::Gguf(quant) => format!("FLUX.1 Fill {}", quant.wire()),
        };
    }
    if let Some(role) = watermark_spec_role(spec.id) {
        return match role {
            WatermarkSpecRole::Weights(model) => tf!("translation.ocr_model.watermark_weights_name", model = model.product_name()),
            WatermarkSpecRole::Code(model) => tf!("translation.ocr_model.watermark_code_name", model = model.product_name()),
        };
    }
    if let Some(role) = zits_spec_role(spec.id) {
        return zits_display_name(role).to_owned();
    }
    if spec.id == ZITS_PP.id {
        // Product name, not translated: the model and its detector are one download.
        return "ZITS++".to_owned();
    }
    if spec.id == BABERU_OCR.id {
        // Product name, not translated (the engine selector shows the same literal).
        return "Baberu OCR".to_owned();
    }
    if let Some(variant) = PaddleVlVariant::ALL.into_iter().find(|variant| variant.spec().id == spec.id) {
        return paddle_vl_variant_label(variant).to_owned();
    }
    if let Some(script) = EasyOcrScript::ALL.into_iter().find(|script| easyocr_spec(*script).id == spec.id) {
        return tf!("translation.ocr_model.easyocr_model_name", file = script.recognizer_file());
    }
    let key = match spec.id {
        id if id == SURYA_DETECTION_2025_05_07.id => "translation.ocr_model.surya_detection_name",
        id if id == SURYA_RECOGNITION_2025_09_23.id => "translation.ocr_model.surya_recognition_name",
        id if id == SDXL_CONFIG_BASE.id => "translation.ocr_model.sdxl_config_base_name",
        id if id == SDXL_CONFIG_INPAINT.id => "translation.ocr_model.sdxl_config_inpaint_name",
        id if id == SDXL_INPAINT_FP16.id => "translation.ocr_model.sdxl_inpaint_fp16_name",
        id if id == MANGA_OCR_BASE_TORCH.id => "translation.ocr_model.manga_ocr_torch_name",
        id if id == FLUX2_KLEIN_4B_OBJECT_REMOVE_LORA.id => "translation.ocr_model.flux2_klein_4b_object_remove_lora_name",
        other => return other.to_owned(),
    };
    // The key is chosen at runtime from the table above, so `resolve_key` replaces `t!`.
    ms_i18n::resolve_key(key).to_string()
}

/// The display name of a FLUX.2 klein package spec (any variant), `None` for any other spec.
/// The role comes from the catalog's own reverse lookup (`flux2_klein_spec_role`), so a new
/// variant, source or format is named without touching this function. The variant size
/// (`4B` / `9B`), the quant token (`Q8_0`, …) and the dtype (`bf16` / `f16`) are technical
/// literals substituted as is (i18n exclusions).
fn flux2_klein_display_name(spec: &ExternalModelSpec) -> Option<String> {
    let name = match flux2_klein_spec_role(spec.id)? {
        Flux2SpecRole::Base { variant } => tf!("translation.ocr_model.flux2_klein_base_name", variant = variant.size_token()),
        Flux2SpecRole::TextEncoderConfig { variant } => {
            tf!("translation.ocr_model.flux2_klein_text_encoder_config_name", variant = variant.size_token())
        }
        Flux2SpecRole::SingleFileTransformer { variant } => tf!("translation.ocr_model.flux2_klein_transformer_single_name", variant = variant.size_token()),
        Flux2SpecRole::LegacyTransformer { variant } => {
            tf!("translation.ocr_model.flux2_klein_transformer_legacy_name", variant = variant.size_token())
        }
        Flux2SpecRole::Weights { variant, axis, source, format } => {
            let variant = variant.size_token();
            let dtype = source.unquantized_token();
            match (axis, source, format.quant_token()) {
                // The transformer does not depend on the encoder source.
                (Flux2WeightAxis::Transformer, _, None) => tf!("translation.ocr_model.flux2_klein_transformer_bf16_name", variant = variant),
                (Flux2WeightAxis::Transformer, _, Some(quant)) => {
                    tf!("translation.ocr_model.flux2_klein_transformer_gguf_name", variant = variant, quant = quant)
                }
                (Flux2WeightAxis::TextEncoder, Flux2EncoderSource::Stock, None) => {
                    tf!("translation.ocr_model.flux2_klein_text_encoder_bf16_name", variant = variant, dtype = dtype)
                }
                (Flux2WeightAxis::TextEncoder, Flux2EncoderSource::Stock, Some(quant)) => {
                    tf!("translation.ocr_model.flux2_klein_text_encoder_gguf_name", variant = variant, quant = quant)
                }
                (Flux2WeightAxis::TextEncoder, Flux2EncoderSource::Uncensored, None) => {
                    tf!("translation.ocr_model.flux2_klein_text_encoder_uncensored_bf16_name", variant = variant, dtype = dtype)
                }
                (Flux2WeightAxis::TextEncoder, Flux2EncoderSource::Uncensored, Some(quant)) => {
                    tf!("translation.ocr_model.flux2_klein_text_encoder_uncensored_gguf_name", variant = variant, quant = quant)
                }
            }
        }
    };
    Some(name)
}

/// The display name of a FLUX.3 klein package spec, `None` for any other spec. The role comes
/// from the catalog's own reverse lookup (`flux3_klein_spec_role`), so a new format is named
/// without touching this function. The format is a technical literal substituted as is (i18n
/// exclusions): the BFL dtype of a native DiT (`bf16`, `fp8r`, `nvfp4`), the quant token
/// (`Q8_0`, …) of a GGUF file, `bf16` for the encoder shards.
fn flux3_klein_display_name(spec: &ExternalModelSpec) -> Option<String> {
    let name = match flux3_klein_spec_role(spec.id)? {
        Flux3SpecRole::Base => t!("translation.ocr_model.flux3_klein_base_name").to_string(),
        Flux3SpecRole::DitConfig => t!("translation.ocr_model.flux3_klein_dit_config_name").to_string(),
        Flux3SpecRole::Dit(format) => match format.quant_token() {
            Some(quant) => tf!("translation.ocr_model.flux3_klein_dit_gguf_name", quant = quant),
            None => tf!("translation.ocr_model.flux3_klein_dit_name", format = format.wire()),
        },
        Flux3SpecRole::TextEncoder(format) => match format.quant_token() {
            Some(quant) => tf!("translation.ocr_model.flux3_klein_text_encoder_gguf_name", quant = quant),
            None => tf!("translation.ocr_model.flux3_klein_text_encoder_name", dtype = format.wire()),
        },
    };
    Some(name)
}

/// The display name of a Fibo 2.0 Edit Turbo spec, `None` for any other spec. The role comes from
/// the catalog's reverse lookup; the format is a technical literal substituted as is.
fn fibo2_edit_display_name(spec: &ExternalModelSpec) -> Option<String> {
    let name = match fibo2_edit_spec_role(spec.id)? {
        EditSpecRole::Vae => t!("translation.ocr_model.fibo2_edit_vae_name").to_string(),
        EditSpecRole::EncoderBase => t!("translation.ocr_model.fibo2_edit_encoder_base_name").to_string(),
        EditSpecRole::Vision => t!("translation.ocr_model.fibo2_edit_vision_name").to_string(),
        EditSpecRole::Dit(format) => match format.quant_token() {
            Some(quant) => tf!("translation.ocr_model.fibo2_edit_dit_gguf_name", quant = quant),
            None => tf!("translation.ocr_model.fibo2_edit_dit_name", format = format.wire()),
        },
        EditSpecRole::Encoder(format) => match format.quant_token() {
            Some(quant) => tf!("translation.ocr_model.fibo2_edit_encoder_gguf_name", quant = quant),
            None => tf!("translation.ocr_model.fibo2_edit_encoder_name", dtype = format.wire()),
        },
    };
    Some(name)
}

/// The display name of a Qwen Image 2.1 Turbo spec, `None` for any other spec. The role comes from
/// the catalog's reverse lookup; the format is a technical literal substituted as is.
fn qwen_image21_display_name(spec: &ExternalModelSpec) -> Option<String> {
    let name = match qwen_image21_spec_role(spec.id)? {
        EditSpecRole::Vae => t!("translation.ocr_model.qwen_image21_vae_name").to_string(),
        EditSpecRole::EncoderBase => t!("translation.ocr_model.qwen_image21_encoder_base_name").to_string(),
        EditSpecRole::Vision => t!("translation.ocr_model.qwen_image21_vision_name").to_string(),
        EditSpecRole::Dit(format) => match format.quant_token() {
            Some(quant) => tf!("translation.ocr_model.qwen_image21_dit_gguf_name", quant = quant),
            None => tf!("translation.ocr_model.qwen_image21_dit_name", format = format.wire()),
        },
        EditSpecRole::Encoder(format) => match format.quant_token() {
            Some(quant) => tf!("translation.ocr_model.qwen_image21_encoder_gguf_name", quant = quant),
            None => tf!("translation.ocr_model.qwen_image21_encoder_name", dtype = format.wire()),
        },
    };
    Some(name)
}

/// Localized label of a PaddleOCR-VL weight variant (the persisted identity is
/// `PaddleVlVariant::key`, never this text).
pub fn paddle_vl_variant_label(variant: PaddleVlVariant) -> &'static str {
    match variant {
        PaddleVlVariant::Official16 => t!("translation.ocr_panel.paddle_vl_model_official_1_6"),
        PaddleVlVariant::Official15 => t!("translation.ocr_panel.paddle_vl_model_official_1_5"),
        PaddleVlVariant::MangaJa => t!("translation.ocr_panel.paddle_vl_model_manga_ja"),
    }
}

/// Binary byte-size unit chosen by [`split_bytes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ByteUnit {
    Bytes,
    Kib,
    Mib,
    Gib,
}

/// Splits `bytes` into a decimal number string and a 1024-based unit: GiB with 2
/// decimals, MiB with 1, KiB and bytes as integers, rounded half up. The unit is re-picked
/// after rounding, so a value never prints as "1024 KB" or "1024.0 MB" (it becomes
/// "1.0 MB" / "1.00 GB"). Integer math only, so no lossy float cast is involved.
fn split_bytes(bytes: u64) -> (String, ByteUnit) {
    const KIB: u128 = 1024;
    // (unit, divisor, decimals), smallest first.
    const UNITS: [(ByteUnit, u128, u32); 4] =
        [(ByteUnit::Bytes, 1, 0), (ByteUnit::Kib, KIB, 0), (ByteUnit::Mib, KIB * KIB, 1), (ByteUnit::Gib, KIB * KIB * KIB, 2)];
    let value = u128::from(bytes);
    // Largest unit whose divisor fits the raw value (`Bytes` always does).
    let mut index = UNITS.iter().rposition(|&(_, divisor, _)| value >= divisor).unwrap_or(0);
    loop {
        let (unit, divisor, decimals) = UNITS[index];
        let scale = 10_u128.pow(decimals);
        let scaled = (value * scale + divisor / 2) / divisor;
        let whole = scaled / scale;
        // Rounding reached the next unit (e.g. 1 048 575 B -> "1024 KB"): print it there.
        if whole >= KIB && index + 1 < UNITS.len() {
            index += 1;
            continue;
        }
        let number = if decimals == 0 {
            whole.to_string()
        } else {
            // `decimals` is 1 or 2, so the width conversion cannot fail.
            let width = usize::try_from(decimals).unwrap_or(2);
            format!("{whole}.{:0width$}", scaled % scale)
        };
        return (number, unit);
    }
}

/// Localized human-readable byte size. The units are 1024-based but carry the common UI
/// labels KB / MB / GB (КБ / МБ / ГБ), so a size can read lower than a decimal
/// (Hugging Face) figure for the same file.
pub fn format_bytes(bytes: u64) -> String {
    let (value, unit) = split_bytes(bytes);
    match unit {
        ByteUnit::Bytes => tf!("translation.ocr_model.size_bytes", value = value),
        ByteUnit::Kib => tf!("translation.ocr_model.size_kb", value = value),
        ByteUnit::Mib => tf!("translation.ocr_model.size_mb", value = value),
        ByteUnit::Gib => tf!("translation.ocr_model.size_gb", value = value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every catalog spec a panel can show has its own name, never the raw id.
    #[test]
    fn display_names_cover_every_external_spec() {
        let _locale = crate::hold_locale_for_test();
        assert_eq!(external_model_display_name(&BABERU_OCR), "Baberu OCR");
        for variant in PaddleVlVariant::ALL {
            assert_eq!(external_model_display_name(variant.spec()), paddle_vl_variant_label(variant));
        }
        for script in EasyOcrScript::ALL {
            let spec = easyocr_spec(script);
            assert_eq!(external_model_display_name(spec), tf!("translation.ocr_model.easyocr_model_name", file = script.recognizer_file()));
        }
        for spec in ms_sysprobe::ai_models::external_catalog::all_specs() {
            assert_ne!(external_model_display_name(spec), spec.id, "{}", spec.id);
        }
    }

    /// Every listed main-repository leaf has a name of its own: the job texts and the Settings
    /// rows would otherwise read the same for every language of one engine.
    #[test]
    fn main_repo_leaves_have_distinct_names() {
        let _locale = crate::english_locale_for_test();
        let mut seen = std::collections::HashSet::new();
        for leaf in ms_sysprobe::ai_models::registry::all_leaves() {
            if let Artifact::MainRepo(entry) = leaf.artifact {
                let name = main_repo_display_name(entry);
                assert_ne!(name, entry.id, "{}", entry.id);
                assert!(seen.insert(name.clone()), "{name} is used twice");
            }
        }
    }

    /// Every FLUX.2 klein catalog spec (both variants, both encoder sources, the adopt-only
    /// legacy transformer) has its own name, naming its variant, and its quant token or dtype.
    #[test]
    fn flux2_klein_parts_have_distinct_names_with_their_variant_and_quant() {
        // The names are checked for literal tokens: pin the English catalog, so the test does
        // not depend on another test having installed a locale first.
        let _locale = crate::english_locale_for_test();
        let mut names = Vec::new();
        for spec in ms_sysprobe::ai_models::external_catalog::all_specs() {
            let Some(role) = flux2_klein_spec_role(spec.id) else { continue };
            let name = external_model_display_name(spec);
            let variant = match role {
                Flux2SpecRole::Base { variant } | Flux2SpecRole::TextEncoderConfig { variant } | Flux2SpecRole::LegacyTransformer { variant } | Flux2SpecRole::SingleFileTransformer { variant } => variant,
                Flux2SpecRole::Weights { variant, axis, source, format } => {
                    match (axis, format.quant_token()) {
                        (_, Some(quant)) => assert!(name.contains(quant), "{name}"),
                        (Flux2WeightAxis::TextEncoder, None) => assert!(name.contains(source.unquantized_token()), "{name}"),
                        (Flux2WeightAxis::Transformer, None) => {}
                    }
                    variant
                }
            };
            assert!(name.contains(variant.size_token()), "{name}");
            names.push(name);
        }
        assert_eq!(names.len(), 29, "every FLUX.2 klein catalog spec is named");
        let count = names.len();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), count, "names must be distinct: {names:?}");
    }

    /// Every FLUX.3 klein catalog spec has its own name, naming its format (the GGUF quant
    /// token, the native DiT id, the encoder dtype).
    #[test]
    fn flux3_klein_parts_have_distinct_names_with_their_format() {
        let _locale = crate::english_locale_for_test();
        let mut names = Vec::new();
        for spec in ms_sysprobe::ai_models::external_catalog::all_specs() {
            let Some(role) = flux3_klein_spec_role(spec.id) else { continue };
            let name = external_model_display_name(spec);
            assert!(name.contains("FLUX.3 klein"), "{name}");
            match role {
                Flux3SpecRole::Base | Flux3SpecRole::DitConfig => {}
                Flux3SpecRole::Dit(format) => assert!(name.contains(format.quant_token().unwrap_or(format.wire())), "{name}"),
                Flux3SpecRole::TextEncoder(format) => assert!(name.contains(format.quant_token().unwrap_or(format.wire())), "{name}"),
            }
            names.push(name);
        }
        assert_eq!(names.len(), 12, "every FLUX.3 klein catalog spec is named");
        let count = names.len();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), count, "names must be distinct: {names:?}");
    }

    /// Every Fibo and Qwen Image catalog spec has its own name, naming its model and format, in
    /// English and in Russian (a Qwen name must not read as a Fibo one, or as a FLUX one).
    #[test]
    fn edit_model_parts_have_distinct_names_with_their_format() {
        let _locale = crate::english_locale_for_test();
        let specs = ms_sysprobe::ai_models::external_catalog::all_specs();
        let mut names = Vec::new();
        for (product, role_of) in [("Fibo 2.0 Edit Turbo", fibo2_edit_spec_role as fn(&str) -> Option<EditSpecRole>), ("Qwen Image 2.1 Turbo", qwen_image21_spec_role)] {
            for spec in &specs {
                let Some(role) = role_of(spec.id) else { continue };
                let name = external_model_display_name(spec);
                assert!(name.contains(product), "{name}");
                match role {
                    EditSpecRole::Vae | EditSpecRole::EncoderBase | EditSpecRole::Vision => {}
                    EditSpecRole::Dit(format) => assert!(name.contains(format.quant_token().unwrap_or(format.wire())), "{name}"),
                    EditSpecRole::Encoder(format) => assert!(name.contains(format.quant_token().unwrap_or(format.wire())), "{name}"),
                }
                names.push(name);
            }
        }
        assert_eq!(names.len(), 22, "every Fibo and Qwen Image catalog spec is named");
        let count = names.len();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), count, "names must be distinct: {names:?}");
    }

    #[test]
    fn edit_model_short_names_drop_the_model_and_the_part() {
        use ms_sysprobe::ai_models::external_catalog::{FIBO2_EDIT_DIT_BF16, FIBO2_EDIT_ENCODER_BASE, FIBO2_EDIT_VAE, FIBO2_EDIT_VISION, QWEN_IMAGE21_DIT_GGUF_Q6_K, QWEN_IMAGE21_ENCODER_GGUF_Q4_K_M};
        let _locale = crate::english_locale_for_test();
        assert_eq!(external_model_short_name(&FIBO2_EDIT_VAE), "VAE");
        assert_eq!(external_model_short_name(&FIBO2_EDIT_DIT_BF16), "bf16");
        assert_eq!(external_model_short_name(&FIBO2_EDIT_ENCODER_BASE), t!("settings.models.short.config_files"));
        assert_eq!(external_model_short_name(&QWEN_IMAGE21_DIT_GGUF_Q6_K), "GGUF Q6_K");
        assert_eq!(external_model_short_name(&QWEN_IMAGE21_ENCODER_GGUF_Q4_K_M), "GGUF Q4_K_M");
        assert_eq!(external_model_short_name(&FIBO2_EDIT_VISION), external_model_display_name(&FIBO2_EDIT_VISION), "no shorter form");
    }

    /// A short name never repeats what the rows above it say, and the tooltip keeps the full one.
    #[test]
    fn short_names_drop_the_model_and_the_part() {
        use ms_sysprobe::ai_models::external_catalog::{FLUX1_FILL_GGUF_Q8_0, FLUX2_KLEIN_4B_TRANSFORMER_BF16, FLUX2_KLEIN_4B_TRANSFORMER_BF16_SINGLE, FLUX2_KLEIN_4B_TRANSFORMER_GGUF_Q8_0};
        let _locale = crate::english_locale_for_test();
        assert_eq!(external_model_short_name(&FLUX2_KLEIN_4B_TRANSFORMER_GGUF_Q8_0), "GGUF Q8_0");
        assert_eq!(external_model_short_name(&FLUX2_KLEIN_4B_TRANSFORMER_BF16), "bf16");
        assert_eq!(external_model_short_name(&FLUX2_KLEIN_4B_TRANSFORMER_BF16_SINGLE), t!("settings.models.short.single_file_sdcpp"));
        assert_eq!(external_model_short_name(&FLUX1_FILL_GGUF_Q8_0), "GGUF Q8_0");
        assert_eq!(external_model_short_name(easyocr_spec(EasyOcrScript::Korean)), t!("settings.models.short.easyocr_korean"));
        assert!(external_model_display_name(&FLUX2_KLEIN_4B_TRANSFORMER_GGUF_Q8_0).contains("FLUX.2 klein 4B"), "the full name is untouched");
    }

    /// The four ZITS networks have distinct names, full and short, each naming ZITS in full;
    /// ZITS++ is its product name.
    #[test]
    fn zits_parts_have_distinct_names() {
        use ms_sysprobe::ai_models::external_catalog::zits_bundle;
        let _locale = crate::english_locale_for_test();
        let full = zits_bundle().map(external_model_display_name);
        let short = zits_bundle().map(external_model_short_name);
        for (name, short_name) in full.iter().zip(&short) {
            assert!(name.contains("ZITS"), "{name}");
            assert_ne!(name, short_name, "the short name drops the model");
        }
        for names in [full.to_vec(), short.to_vec()] {
            let mut distinct = names.clone();
            distinct.sort();
            distinct.dedup();
            assert_eq!(distinct.len(), names.len(), "names must be distinct: {names:?}");
        }
        assert_eq!(external_model_display_name(&ZITS_PP), "ZITS++");
        assert_eq!(external_model_short_name(&ZITS_PP), "ZITS++", "no shorter form");
        let row = |id: &str| all_models().iter().find(|model| model.id == id).expect("a registry row");
        assert_eq!((model_display_name(row("zits")), model_display_name(row("zits_pp"))), ("ZITS".to_owned(), "ZITS++".to_owned()));
    }

    #[test]
    fn a_row_without_a_product_name_is_localized_by_id() {
        let _locale = crate::english_locale_for_test();
        let row = |id: &str| all_models().iter().find(|model| model.id == id).expect("a registry row");
        assert_eq!(model_display_name(row("aot")), "AOT");
        assert_ne!(model_display_name(row("watermark_removal")), row("watermark_removal").id);
    }

    #[test]
    fn byte_sizes_split_into_number_and_unit() {
        assert_eq!(split_bytes(0), ("0".to_owned(), ByteUnit::Bytes));
        assert_eq!(split_bytes(1023), ("1023".to_owned(), ByteUnit::Bytes));
        assert_eq!(split_bytes(1024), ("1".to_owned(), ByteUnit::Kib));
        assert_eq!(split_bytes(1536), ("2".to_owned(), ByteUnit::Kib));
        assert_eq!(split_bytes(1024 * 1024), ("1.0".to_owned(), ByteUnit::Mib));
        assert_eq!(split_bytes(242_908_475), ("231.7".to_owned(), ByteUnit::Mib));
        assert_eq!(split_bytes(1024 * 1024 * 1024), ("1.00".to_owned(), ByteUnit::Gib));
        assert_eq!(split_bytes(1_986_000_000), ("1.85".to_owned(), ByteUnit::Gib));
        assert_eq!(split_bytes(u64::MAX), ("17179869184.00".to_owned(), ByteUnit::Gib));
    }

    /// Rounding up to 1024 of a unit moves the value to the next unit.
    #[test]
    fn byte_sizes_never_print_1024_of_a_unit() {
        assert_eq!(split_bytes(1_048_575), ("1.0".to_owned(), ByteUnit::Mib));
        assert_eq!(split_bytes(1_048_063), ("1023".to_owned(), ByteUnit::Kib));
        assert_eq!(split_bytes(1_073_741_823), ("1.00".to_owned(), ByteUnit::Gib));
        assert_eq!(split_bytes(1_073_689_395), ("1023.9".to_owned(), ByteUnit::Mib));
    }
}
