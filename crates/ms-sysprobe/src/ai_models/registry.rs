/*
File: crates/ms-sysprobe/src/ai_models/registry.rs

Purpose:
The compile-checked tree of every downloadable model: Type -> Model -> Part -> Variant leaf.
A leaf says WHAT is on disk (`Artifact`), which local runtimes read it, which other leaves it
logically needs, and when it is listed. The file tables of the unpinned main repository live
here (`MainRepoEntry` statics, read by `ensure_main_repo_entry` and the thin `ensure_*`
wrappers in `ai_models.rs`); pinned models stay in `external_catalog` / `easyocr` and are only
referenced.

Key items:
- `ModelEntry` / `PartEntry` / `LeafEntry`: the tree, `all_models()`, `all_leaves()`, `leaf(id)`.
- `Artifact`: pinned spec, main-repository entry, or one of the two stores of their own (Reline,
  waifu2x).
- `MainRepoEntry` + `FilePin`: one unit of the main repository. `requires` names entries whose
  files a run needs and an ensure fetches first (the shared Paddle detector, the LaMa config).
- `ModelRuntime`: which local runtime reads a leaf. `ms-local-ai` sits above this crate, so the
  mapping to `PlatformFeature` and to the `--no-ai` rule lives in `ms_local_ai::local_ai`.
- `PaddleLanguageSpec` / `PADDLE_LANGUAGES`: the Paddle language table of `ai_models.rs`.

Notes:
- A pinned leaf's id IS its spec id; a main-repository leaf's id IS its entry id.
- `name_key`, `model_deps`: catalog keys a GUI layer resolves (`dev-docs/i18n_exclusions.md` §F
  pattern). `ModelEntry::name` is a product name: never translated.
- Plain data: nothing here touches the filesystem, so a GUI thread may walk the tree.
- The watermark row is built on first use instead of living in `MODELS`: its code specs come
  from a JSON manifest parsed at runtime (`external_catalog::watermark`), and a `static` cannot
  name a spec that does not exist at compile time. `all_models()` is the one view of the tree.
*/

use std::sync::OnceLock;

use super::easyocr;
use super::external::ExternalModelSpec;
use super::external_catalog as catalog;
use super::{LAMA_MPE_SHA256, LAMA_MPE_SIZE};

/// Top level of the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelType {
    /// Recognizes text (OCR), and the detectors shipped with an OCR engine.
    TextRecognition,
    /// Removes or edits image content.
    Inpaint,
    /// Everything else (standalone text detection, upscalers).
    Other,
}

/// A local runtime that reads a leaf's files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelRuntime {
    /// The in-process native ONNX runtime.
    NativeOnnx,
    /// The Python backend.
    PythonBackend,
    /// The Stable-Diffusion.cpp worker runtime.
    SdCpp,
    /// The waifu2x-ncnn library the launcher loads. Not an AI route: `--no-ai` leaves it alone.
    Waifu2xNcnn,
}

/// What a leaf is on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Artifact {
    /// One pinned spec of the external catalog (root `side_models`).
    Pinned(&'static ExternalModelSpec),
    /// One entry of the unpinned main repository (root `ManhwaStudio_AI_Models`).
    MainRepo(&'static MainRepoEntry),
    /// The Reline models: a live catalog plus the files under `ms_config::reline_models_dir()`, not
    /// a fixed file list (`ai_models::reline`). Whatever is unpinned about them stays there.
    Reline,
    /// The waifu2x package of this platform under `<data_dir>/waifu2x`, outside the model roots
    /// (`ai_models::waifu2x`).
    Waifu2x,
}

/// Exact identity of a pinned main-repository file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FilePin {
    /// Exact size in bytes.
    pub size: u64,
    /// Lowercase hex sha256.
    pub sha256: &'static str,
}

/// One unit of the unpinned main repository.
///
/// Every repository path belongs to exactly one entry. A file several entries need (the Paddle
/// detector, the LaMa config) has its own entry, named by the others in `requires`.
#[derive(Debug, PartialEq, Eq)]
pub struct MainRepoEntry {
    /// Stable id: the id of its leaf, when it has one.
    pub id: &'static str,
    /// Repository paths relative to `ms_config::models_dir()`, in download order.
    pub files: &'static [&'static str],
    /// Pin of the entry's single file; `None` for an unpinned entry. A pinned entry has exactly
    /// one file and no `requires` (catalog test).
    pub pin: Option<FilePin>,
    /// Entries a run of this one also needs; an ensure fetches their files first.
    pub requires: &'static [&'static MainRepoEntry],
}

impl MainRepoEntry {
    /// Every path an ensure of this entry makes present: the `requires` files, then its own.
    #[must_use]
    pub fn files_with_requires(&self) -> Vec<&'static str> {
        self.requires.iter().flat_map(|entry| entry.files_with_requires()).chain(self.files.iter().copied()).collect()
    }
}

/// When a leaf is listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Show {
    /// Whenever one of its runtimes exists on this platform.
    Always,
    /// Only while it is on disk: nothing offers it any more, it can only be removed.
    WhenPresent,
}

/// A variant: the unit that is downloaded, verified and deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeafEntry {
    /// Stable id, unique over the whole tree.
    pub id: &'static str,
    /// What it is on disk.
    pub artifact: Artifact,
    /// The runtimes that read it; never empty.
    pub runtimes: &'static [ModelRuntime],
    /// Leaf ids this one logically needs: shown as a warning before one of them is deleted.
    pub depends_on: &'static [&'static str],
    /// When it is listed.
    pub show: Show,
}

/// A group of variants inside a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartEntry {
    /// Stable id, unique inside its model.
    pub id: &'static str,
    /// Catalog key of the group title; `None`: the leaves sit directly under the model.
    pub name_key: Option<&'static str>,
    /// The variants, in display order.
    pub leaves: &'static [LeafEntry],
}

/// One model row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelEntry {
    /// Stable id, unique over the whole tree.
    pub id: &'static str,
    /// Top-level group.
    pub kind: ModelType,
    /// Product name, shown as is in every language. A row without one holds its English name
    /// here and is localized by id (`ms_model_store::display::model_display_name`, the one reader
    /// a UI uses).
    pub name: &'static str,
    /// Its parts, in display order.
    pub parts: &'static [PartEntry],
    /// Catalog keys of the notes shown on the model row.
    pub model_deps: &'static [&'static str],
}

/// One PaddleOCR language of the main repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PaddleLanguageSpec {
    /// Language key the OCR settings store.
    pub(super) key: &'static str,
    /// Directory name under `ONNX/PaddleOCR/languages/`.
    pub(super) dir_name: &'static str,
    /// Repository path of the recognizer model.
    pub(super) rec: &'static str,
    /// Repository path of the character dictionary.
    pub(super) dict: &'static str,
    /// The recognizer's entry.
    pub(super) entry: &'static MainRepoEntry,
}

/// Repository path of the PaddleOCR detector model.
pub(super) const PADDLE_DET_ONNX: &str = "ONNX/PaddleOCR/detection/v5/det.onnx";
/// Repository path of the ComicTextDetector checkpoint.
pub(super) const COMIC_TEXT_DETECTOR_REMOTE: &str = "Torch/ComicTextDetector/comictextdetector.pt";
/// Repository path of the AOT checkpoint.
pub(super) const AOT_REMOTE: &str = "Torch/AOT/inpainting.ckpt";
/// Repository path of the LaMa-MPE checkpoint.
pub(super) const LAMA_MPE_REMOTE: &str = "Torch/LaMa_MPE/inpainting_lama_mpe.ckpt";
/// Repository path of the LaMa-v2 `best` checkpoint.
pub(super) const LAMA_BEST_REMOTE: &str = "Torch/LaMa/models/best.ckpt";
/// Repository path of the LaMa-v2 large checkpoint.
pub(super) const LAMA_LARGE_512PX_REMOTE: &str = "Torch/LaMa/models/lama_large_512px.ckpt";
/// Repository path of the LaMa-v2 anime checkpoint.
pub(super) const LAMA_ANIME_MANGA_BIG_REMOTE: &str = "Torch/LaMa/models/anime-manga-big-lama.pt";
/// Repository path of the LaMa-v2 checkpoint only an older selection can name.
pub(super) const LAMA_1ANIME_MANGA_BIG_REMOTE: &str = "Torch/LaMa/models/1anime-manga-big-lama.pt";

/// The PaddleOCR detector: shared by every recognizer and the Paddle text detector.
pub(super) static PADDLE_DETECTOR: MainRepoEntry = MainRepoEntry { id: "paddle_detector", files: &["ONNX/PaddleOCR/detection/v5/config.json", PADDLE_DET_ONNX], pin: None, requires: &[] };

/// A [`PaddleLanguageSpec`] with its recognizer entry; one spelling of each language's paths.
macro_rules! paddle_language {
    ($key:literal, $id:literal, $dir:literal) => {
        PaddleLanguageSpec {
            key: $key,
            dir_name: $dir,
            rec: concat!("ONNX/PaddleOCR/languages/", $dir, "/rec.onnx"),
            dict: concat!("ONNX/PaddleOCR/languages/", $dir, "/dict.txt"),
            entry: &MainRepoEntry {
                id: $id,
                files: &[concat!("ONNX/PaddleOCR/languages/", $dir, "/config.json"), concat!("ONNX/PaddleOCR/languages/", $dir, "/dict.txt"), concat!("ONNX/PaddleOCR/languages/", $dir, "/rec.onnx")],
                pin: None,
                requires: &[&PADDLE_DETECTOR],
            },
        }
    };
}

/// Every PaddleOCR language the main repository holds.
pub(super) static PADDLE_LANGUAGES: [PaddleLanguageSpec; 11] = [
    paddle_language!("english_v5", "paddle_rec_english", "english"),
    paddle_language!("latin_v5", "paddle_rec_latin", "latin"),
    paddle_language!("eslav_v5", "paddle_rec_eslav", "eslav"),
    paddle_language!("korean_v5", "paddle_rec_korean", "korean"),
    paddle_language!("chinese_v5", "paddle_rec_chinese", "chinese"),
    paddle_language!("thai_v5", "paddle_rec_thai", "thai"),
    paddle_language!("greek_v5", "paddle_rec_greek", "greek"),
    paddle_language!("arabic_v3", "paddle_rec_arabic", "arabic"),
    paddle_language!("hindi_v3", "paddle_rec_hindi", "hindi"),
    paddle_language!("telugu_v3", "paddle_rec_telugu", "telugu"),
    paddle_language!("tamil_v3", "paddle_rec_tamil", "tamil"),
];

/// The MangaOCR ONNX `base` export. Its tokenizer vocabulary is `2025/vocab.txt`
/// (`ms-native-runtime`), hence its leaf's dependency on the 2025 export.
pub(super) static MANGA_OCR_BASE_ONNX: MainRepoEntry = MainRepoEntry {
    id: "manga_base_onnx",
    files: &[
        "ONNX/MangaOCR/base/README.md",
        "ONNX/MangaOCR/base/config.json",
        "ONNX/MangaOCR/base/decoder_model.onnx",
        "ONNX/MangaOCR/base/encoder_model.onnx",
        "ONNX/MangaOCR/base/generation_config.json",
        "ONNX/MangaOCR/base/preprocessor_config.json",
    ],
    pin: None,
    requires: &[],
};

/// The MangaOCR ONNX `2025` export.
pub(super) static MANGA_OCR_2025_ONNX: MainRepoEntry = MainRepoEntry {
    id: "manga_2025_onnx",
    files: &[
        "ONNX/MangaOCR/2025/README.md",
        "ONNX/MangaOCR/2025/config.json",
        "ONNX/MangaOCR/2025/decoder_model.onnx",
        "ONNX/MangaOCR/2025/encoder_model.onnx",
        "ONNX/MangaOCR/2025/generation_config.json",
        "ONNX/MangaOCR/2025/preprocessor_config.json",
        "ONNX/MangaOCR/2025/special_tokens_map.json",
        "ONNX/MangaOCR/2025/tokenizer.json",
        "ONNX/MangaOCR/2025/tokenizer_config.json",
        "ONNX/MangaOCR/2025/vocab.txt",
    ],
    pin: None,
    requires: &[],
};

/// The ComicTextDetector checkpoint.
pub(super) static COMIC_TEXT_DETECTOR: MainRepoEntry = MainRepoEntry { id: "ctd_torch", files: &[COMIC_TEXT_DETECTOR_REMOTE], pin: None, requires: &[] };

/// The AOT checkpoint.
pub(super) static AOT: MainRepoEntry = MainRepoEntry { id: "aot", files: &[AOT_REMOTE], pin: None, requires: &[] };

/// The config every LaMa-v2 checkpoint reads. No leaf of its own: nothing but a checkpoint uses
/// it, so it is not a choice a user makes.
pub(super) static LAMA_V2_CONFIG: MainRepoEntry = MainRepoEntry { id: "lama_v2_config", files: &["Torch/LaMa/config.yaml"], pin: None, requires: &[] };

/// LaMa-v2 `best` checkpoint.
pub(super) static LAMA_BEST: MainRepoEntry = MainRepoEntry { id: "lama_best", files: &[LAMA_BEST_REMOTE], pin: None, requires: &[&LAMA_V2_CONFIG] };

/// LaMa-v2 large checkpoint.
pub(super) static LAMA_LARGE_512PX: MainRepoEntry = MainRepoEntry { id: "lama_large_512px", files: &[LAMA_LARGE_512PX_REMOTE], pin: None, requires: &[&LAMA_V2_CONFIG] };

/// LaMa-v2 anime checkpoint.
pub(super) static LAMA_ANIME_MANGA_BIG: MainRepoEntry = MainRepoEntry { id: "lama_anime_manga_big", files: &[LAMA_ANIME_MANGA_BIG_REMOTE], pin: None, requires: &[&LAMA_V2_CONFIG] };

/// The LaMa-v2 checkpoint `ensure_lama_model` still accepts by name although the LaMa panel's
/// catalog does not list it.
pub(super) static LAMA_1ANIME_MANGA_BIG: MainRepoEntry = MainRepoEntry { id: "lama_1anime_manga_big", files: &[LAMA_1ANIME_MANGA_BIG_REMOTE], pin: None, requires: &[&LAMA_V2_CONFIG] };

/// The LaMa-MPE checkpoint, the one pinned main-repository file.
pub(super) static LAMA_MPE: MainRepoEntry = MainRepoEntry { id: "lama_mpe", files: &[LAMA_MPE_REMOTE], pin: Some(FilePin { size: LAMA_MPE_SIZE, sha256: LAMA_MPE_SHA256 }), requires: &[] };

use ModelRuntime::{NativeOnnx, PythonBackend, SdCpp, Waifu2xNcnn};

/// Read by the native runtime and by the backend.
const NATIVE_AND_BACKEND: &[ModelRuntime] = &[NativeOnnx, PythonBackend];
/// Read by the backend only.
const BACKEND: &[ModelRuntime] = &[PythonBackend];
/// Read by the sd.cpp worker only.
const SDCPP: &[ModelRuntime] = &[SdCpp];
/// Read by the library the launcher loads.
const WAIFU2X: &[ModelRuntime] = &[Waifu2xNcnn];
/// Read by the backend and by the sd.cpp worker.
const BACKEND_AND_SDCPP: &[ModelRuntime] = &[PythonBackend, SdCpp];

/// A recognizer needs the shared detector.
const NEEDS_PADDLE_DETECTOR: &[&str] = &["paddle_detector"];
/// Surya recognition needs Surya detection.
const NEEDS_SURYA_DETECTION: &[&str] = &["surya_detection_2025_05_07"];
/// Every FLUX.1 Fill quant needs the diffusers components.
const NEEDS_FLUX1_FILL_COMPONENTS: &[&str] = &["flux1_fill_components"];
/// The ZITS inpainter runs only on the structure priors of the other three networks.
const NEEDS_ZITS_PRIORS: &[&str] = &["zits_lsm_hawp", "zits_tsr", "zits_ssu"];
/// Every FLUX.2 klein 4B leaf needs the base part.
const NEEDS_4B_BASE: &[&str] = &["flux2_klein_4b_base"];
/// Every FLUX.2 klein 9B leaf needs the base part.
const NEEDS_9B_BASE: &[&str] = &["flux2_klein_9b_base"];
/// The stock 9B encoder also needs its configs.
const NEEDS_9B_STOCK_ENCODER: &[&str] = &["flux2_klein_9b_base", "flux2_klein_9b_text_encoder_config"];
/// Every FLUX.3 klein leaf needs the base part.
const NEEDS_FLUX3_BASE: &[&str] = &["flux3_klein_base"];
/// A DiT that reads the package-root config also needs it.
const NEEDS_FLUX3_DIT_CONFIG: &[&str] = &["flux3_klein_base", "flux3_klein_dit_config"];
/// A Fibo DiT needs the VAE.
const NEEDS_FIBO2_EDIT_VAE: &[&str] = &["fibo2_edit_vae"];
/// A Fibo bf16 encoder needs the base files.
const NEEDS_FIBO2_EDIT_BASE: &[&str] = &["fibo2_edit_encoder_base"];
/// A Fibo GGUF encoder is the text half: it needs the base files and the vision file too.
const NEEDS_FIBO2_EDIT_BASE_AND_VISION: &[&str] = &["fibo2_edit_encoder_base", "fibo2_edit_vision"];
/// A Qwen Image DiT needs the VAE.
const NEEDS_QWEN_IMAGE21_VAE: &[&str] = &["qwen_image21_vae"];
/// A Qwen Image bf16 encoder needs the base files.
const NEEDS_QWEN_IMAGE21_BASE: &[&str] = &["qwen_image21_encoder_base"];
/// A Qwen Image GGUF encoder is the text half: it needs the base files and the vision file too.
const NEEDS_QWEN_IMAGE21_BASE_AND_VISION: &[&str] = &["qwen_image21_encoder_base", "qwen_image21_vision"];

/// A pinned leaf that is always listed.
const fn pinned(spec: &'static ExternalModelSpec, runtimes: &'static [ModelRuntime], depends_on: &'static [&'static str]) -> LeafEntry {
    LeafEntry { id: spec.id, artifact: Artifact::Pinned(spec), runtimes, depends_on, show: Show::Always }
}

/// A main-repository leaf that is always listed.
const fn main_repo(entry: &'static MainRepoEntry, runtimes: &'static [ModelRuntime], depends_on: &'static [&'static str]) -> LeafEntry {
    LeafEntry { id: entry.id, artifact: Artifact::MainRepo(entry), runtimes, depends_on, show: Show::Always }
}

/// A leaf that is one store of its own, not a file list: its id names the store. Always listed.
const fn store(id: &'static str, artifact: Artifact, runtimes: &'static [ModelRuntime]) -> LeafEntry {
    LeafEntry { id, artifact, runtimes, depends_on: &[], show: Show::Always }
}

/// The same leaf, listed only while it is on disk.
const fn when_present(leaf: LeafEntry) -> LeafEntry {
    LeafEntry { show: Show::WhenPresent, ..leaf }
}

/// A part without a title: its leaves sit directly under the model.
const fn untitled(leaves: &'static [LeafEntry]) -> PartEntry {
    PartEntry { id: "all", name_key: None, leaves }
}

/// A part with a title.
const fn titled(id: &'static str, name_key: &'static str, leaves: &'static [LeafEntry]) -> PartEntry {
    PartEntry { id, name_key: Some(name_key), leaves }
}

/// A model row without notes.
const fn model(id: &'static str, kind: ModelType, name: &'static str, parts: &'static [PartEntry]) -> ModelEntry {
    ModelEntry { id, kind, name, parts, model_deps: &[] }
}

/// A model row with notes.
const fn model_with_notes(id: &'static str, kind: ModelType, name: &'static str, parts: &'static [PartEntry], model_deps: &'static [&'static str]) -> ModelEntry {
    ModelEntry { id, kind, name, parts, model_deps }
}

/// The whole tree, in display order.
static MODELS: [ModelEntry; 20] = [
    model("manga_ocr", ModelType::TextRecognition, "MangaOCR", &[untitled(&[main_repo(&MANGA_OCR_BASE_ONNX, NATIVE_AND_BACKEND, &["manga_2025_onnx"]), main_repo(&MANGA_OCR_2025_ONNX, NATIVE_AND_BACKEND, &[]), pinned(&catalog::MANGA_OCR_BASE_TORCH, BACKEND, &[])])]),
    model(
        "paddle_ocr",
        ModelType::TextRecognition,
        "PaddleOCR",
        &[
            titled("detector", "settings.models.part.detector", &[main_repo(&PADDLE_DETECTOR, NATIVE_AND_BACKEND, &[])]),
            titled(
                "recognizers",
                "settings.models.part.recognizers",
                &[
                    main_repo(PADDLE_LANGUAGES[0].entry, NATIVE_AND_BACKEND, NEEDS_PADDLE_DETECTOR),
                    main_repo(PADDLE_LANGUAGES[1].entry, NATIVE_AND_BACKEND, NEEDS_PADDLE_DETECTOR),
                    main_repo(PADDLE_LANGUAGES[2].entry, NATIVE_AND_BACKEND, NEEDS_PADDLE_DETECTOR),
                    main_repo(PADDLE_LANGUAGES[3].entry, NATIVE_AND_BACKEND, NEEDS_PADDLE_DETECTOR),
                    main_repo(PADDLE_LANGUAGES[4].entry, NATIVE_AND_BACKEND, NEEDS_PADDLE_DETECTOR),
                    main_repo(PADDLE_LANGUAGES[5].entry, NATIVE_AND_BACKEND, NEEDS_PADDLE_DETECTOR),
                    main_repo(PADDLE_LANGUAGES[6].entry, NATIVE_AND_BACKEND, NEEDS_PADDLE_DETECTOR),
                    main_repo(PADDLE_LANGUAGES[7].entry, NATIVE_AND_BACKEND, NEEDS_PADDLE_DETECTOR),
                    main_repo(PADDLE_LANGUAGES[8].entry, NATIVE_AND_BACKEND, NEEDS_PADDLE_DETECTOR),
                    main_repo(PADDLE_LANGUAGES[9].entry, NATIVE_AND_BACKEND, NEEDS_PADDLE_DETECTOR),
                    main_repo(PADDLE_LANGUAGES[10].entry, NATIVE_AND_BACKEND, NEEDS_PADDLE_DETECTOR),
                ],
            ),
        ],
    ),
    model(
        "paddle_ocr_vl",
        ModelType::TextRecognition,
        "PaddleOCR-VL",
        &[untitled(&[pinned(&catalog::PADDLE_VL_OFFICIAL_1_6, BACKEND, &[]), pinned(&catalog::PADDLE_VL_OFFICIAL_1_5, BACKEND, &[]), pinned(&catalog::PADDLE_VL_MANGA_JA, BACKEND, &[])])],
    ),
    // The backend route is the native route's fallback, so both read these files.
    model("baberu_ocr", ModelType::TextRecognition, "Baberu OCR", &[untitled(&[pinned(&catalog::BABERU_OCR, NATIVE_AND_BACKEND, &[])])]),
    model_with_notes(
        "easyocr",
        ModelType::TextRecognition,
        "EasyOCR",
        &[untitled(&[
            pinned(&easyocr::ENGLISH, BACKEND, &[]),
            pinned(&easyocr::THAI, BACKEND, &[]),
            pinned(&easyocr::CHINESE_TRA, BACKEND, &[]),
            pinned(&easyocr::CHINESE_SIM, BACKEND, &[]),
            pinned(&easyocr::JAPANESE, BACKEND, &[]),
            pinned(&easyocr::KOREAN, BACKEND, &[]),
            pinned(&easyocr::TAMIL, BACKEND, &[]),
            pinned(&easyocr::TELUGU, BACKEND, &[]),
            pinned(&easyocr::KANNADA, BACKEND, &[]),
            pinned(&easyocr::BENGALI_SPEC, BACKEND, &[]),
            pinned(&easyocr::ARABIC_SPEC, BACKEND, &[]),
            pinned(&easyocr::DEVANAGARI_SPEC, BACKEND, &[]),
            pinned(&easyocr::CYRILLIC_SPEC, BACKEND, &[]),
            pinned(&easyocr::LATIN_SPEC, BACKEND, &[]),
        ])],
        &["settings.models.note.easyocr_shared_detector"],
    ),
    model(
        "surya",
        ModelType::TextRecognition,
        "Surya",
        &[
            titled("detection", "settings.models.part.detection", &[pinned(&catalog::SURYA_DETECTION_2025_05_07, BACKEND, &[])]),
            titled("recognition", "settings.models.part.recognition", &[pinned(&catalog::SURYA_RECOGNITION_2025_09_23, BACKEND, NEEDS_SURYA_DETECTION)]),
        ],
    ),
    model("aot", ModelType::Inpaint, "AOT", &[untitled(&[main_repo(&AOT, BACKEND, &[])])]),
    model(
        "lama",
        ModelType::Inpaint,
        "LaMa",
        &[untitled(&[
            main_repo(&LAMA_BEST, BACKEND, &[]),
            main_repo(&LAMA_LARGE_512PX, BACKEND, &[]),
            main_repo(&LAMA_ANIME_MANGA_BIG, BACKEND, &[]),
            when_present(main_repo(&LAMA_1ANIME_MANGA_BIG, BACKEND, &[])),
            main_repo(&LAMA_MPE, BACKEND, &[]),
        ])],
    ),
    model(
        "zits",
        ModelType::Inpaint,
        "ZITS",
        &[untitled(&[
            pinned(&catalog::ZITS_LSM_HAWP, BACKEND, &[]),
            pinned(&catalog::ZITS_TSR, BACKEND, &[]),
            pinned(&catalog::ZITS_SSU, BACKEND, &[]),
            pinned(&catalog::ZITS_FTR_HR, BACKEND, NEEDS_ZITS_PRIORS),
        ])],
    ),
    model("zits_pp", ModelType::Inpaint, "ZITS++", &[untitled(&[pinned(&catalog::ZITS_PP, BACKEND, &[])])]),
    model_with_notes(
        "sdxl",
        ModelType::Inpaint,
        "SDXL",
        &[
            titled("configs", "settings.models.part.configs", &[pinned(&catalog::SDXL_CONFIG_BASE, BACKEND, &[]), pinned(&catalog::SDXL_CONFIG_INPAINT, BACKEND, &[])]),
            titled("model", "settings.models.part.model", &[pinned(&catalog::SDXL_INPAINT_FP16, BACKEND, &[])]),
        ],
        &["settings.models.note.sdxl_needs_lama"],
    ),
    model(
        "flux1_fill",
        ModelType::Inpaint,
        "FLUX.1 Fill",
        &[
            titled("components", "settings.models.part.components", &[pinned(&catalog::FLUX1_FILL_COMPONENTS, BACKEND, &[])]),
            titled(
                "transformer",
                "settings.models.part.transformer",
                &[
                    pinned(&catalog::FLUX1_FILL_GGUF_Q8_0, BACKEND, NEEDS_FLUX1_FILL_COMPONENTS),
                    pinned(&catalog::FLUX1_FILL_GGUF_Q6_K, BACKEND, NEEDS_FLUX1_FILL_COMPONENTS),
                    pinned(&catalog::FLUX1_FILL_GGUF_Q5_1, BACKEND, NEEDS_FLUX1_FILL_COMPONENTS),
                    pinned(&catalog::FLUX1_FILL_GGUF_Q5_0, BACKEND, NEEDS_FLUX1_FILL_COMPONENTS),
                    pinned(&catalog::FLUX1_FILL_GGUF_Q5_K_S, BACKEND, NEEDS_FLUX1_FILL_COMPONENTS),
                    pinned(&catalog::FLUX1_FILL_GGUF_Q4_1, BACKEND, NEEDS_FLUX1_FILL_COMPONENTS),
                    pinned(&catalog::FLUX1_FILL_GGUF_Q4_0, BACKEND, NEEDS_FLUX1_FILL_COMPONENTS),
                    pinned(&catalog::FLUX1_FILL_GGUF_Q4_K_S, BACKEND, NEEDS_FLUX1_FILL_COMPONENTS),
                    pinned(&catalog::FLUX1_FILL_GGUF_Q3_K_S, BACKEND, NEEDS_FLUX1_FILL_COMPONENTS),
                ],
            ),
        ],
    ),
    model(
        "flux2_klein_4b",
        ModelType::Inpaint,
        "FLUX.2 klein 4B",
        &[
            titled("base", "settings.models.part.base", &[pinned(&catalog::FLUX2_KLEIN_4B_BASE, BACKEND_AND_SDCPP, &[])]),
            titled(
                "transformer",
                "settings.models.part.transformer",
                &[
                    pinned(&catalog::FLUX2_KLEIN_4B_TRANSFORMER_BF16, BACKEND, NEEDS_4B_BASE),
                    pinned(&catalog::FLUX2_KLEIN_4B_TRANSFORMER_BF16_SINGLE, SDCPP, NEEDS_4B_BASE),
                    pinned(&catalog::FLUX2_KLEIN_4B_TRANSFORMER_GGUF_Q8_0, BACKEND_AND_SDCPP, NEEDS_4B_BASE),
                    pinned(&catalog::FLUX2_KLEIN_4B_TRANSFORMER_GGUF_Q6_K, BACKEND_AND_SDCPP, NEEDS_4B_BASE),
                    pinned(&catalog::FLUX2_KLEIN_4B_TRANSFORMER_GGUF_Q5_K_M, BACKEND_AND_SDCPP, NEEDS_4B_BASE),
                    pinned(&catalog::FLUX2_KLEIN_4B_TRANSFORMER_GGUF_Q4_K_M, BACKEND_AND_SDCPP, NEEDS_4B_BASE),
                ],
            ),
            titled(
                "text_encoder",
                "settings.models.part.text_encoder",
                &[
                    pinned(&catalog::FLUX2_KLEIN_4B_TEXT_ENCODER_BF16, BACKEND_AND_SDCPP, NEEDS_4B_BASE),
                    pinned(&catalog::FLUX2_KLEIN_4B_TEXT_ENCODER_GGUF_Q8_0, BACKEND_AND_SDCPP, NEEDS_4B_BASE),
                    pinned(&catalog::FLUX2_KLEIN_4B_TEXT_ENCODER_GGUF_Q6_K, BACKEND_AND_SDCPP, NEEDS_4B_BASE),
                    pinned(&catalog::FLUX2_KLEIN_4B_TEXT_ENCODER_GGUF_Q5_K_M, BACKEND_AND_SDCPP, NEEDS_4B_BASE),
                    pinned(&catalog::FLUX2_KLEIN_4B_TEXT_ENCODER_GGUF_Q4_K_M, BACKEND_AND_SDCPP, NEEDS_4B_BASE),
                ],
            ),
            // An optional add-on, downloaded as its own one-spec bundle, never with the package.
            titled("object_remove_lora", "settings.models.part.object_remove_lora", &[pinned(&catalog::FLUX2_KLEIN_4B_OBJECT_REMOVE_LORA, BACKEND_AND_SDCPP, NEEDS_4B_BASE)]),
        ],
    ),
    model(
        "flux2_klein_9b",
        ModelType::Inpaint,
        "FLUX.2 klein 9B",
        &[
            titled("base", "settings.models.part.base", &[pinned(&catalog::FLUX2_KLEIN_9B_BASE, BACKEND_AND_SDCPP, &[])]),
            titled("text_encoder_config", "settings.models.part.text_encoder_config", &[pinned(&catalog::FLUX2_KLEIN_9B_TEXT_ENCODER_CONFIG, BACKEND, NEEDS_9B_BASE)]),
            titled(
                "transformer",
                "settings.models.part.transformer",
                &[
                    pinned(&catalog::FLUX2_KLEIN_9B_TRANSFORMER_BF16, BACKEND_AND_SDCPP, NEEDS_9B_BASE),
                    // Adopt-only: no download offers the legacy layout, an install of it is only kept.
                    when_present(pinned(&catalog::FLUX2_KLEIN_9B_TRANSFORMER_BF16_DIFFUSERS, BACKEND, NEEDS_9B_BASE)),
                    pinned(&catalog::FLUX2_KLEIN_9B_TRANSFORMER_GGUF_Q8_0, BACKEND_AND_SDCPP, NEEDS_9B_BASE),
                    pinned(&catalog::FLUX2_KLEIN_9B_TRANSFORMER_GGUF_Q6_K, BACKEND_AND_SDCPP, NEEDS_9B_BASE),
                    pinned(&catalog::FLUX2_KLEIN_9B_TRANSFORMER_GGUF_Q5_K_M, BACKEND_AND_SDCPP, NEEDS_9B_BASE),
                    pinned(&catalog::FLUX2_KLEIN_9B_TRANSFORMER_GGUF_Q4_K_M, BACKEND_AND_SDCPP, NEEDS_9B_BASE),
                ],
            ),
            titled(
                "text_encoder",
                "settings.models.part.text_encoder",
                &[
                    pinned(&catalog::FLUX2_KLEIN_9B_TEXT_ENCODER_BF16, BACKEND_AND_SDCPP, NEEDS_9B_STOCK_ENCODER),
                    pinned(&catalog::FLUX2_KLEIN_9B_TEXT_ENCODER_GGUF_Q8_0, BACKEND_AND_SDCPP, NEEDS_9B_STOCK_ENCODER),
                    pinned(&catalog::FLUX2_KLEIN_9B_TEXT_ENCODER_GGUF_Q6_K, BACKEND_AND_SDCPP, NEEDS_9B_STOCK_ENCODER),
                    pinned(&catalog::FLUX2_KLEIN_9B_TEXT_ENCODER_GGUF_Q5_K_M, BACKEND_AND_SDCPP, NEEDS_9B_STOCK_ENCODER),
                    pinned(&catalog::FLUX2_KLEIN_9B_TEXT_ENCODER_GGUF_Q4_K_M, BACKEND_AND_SDCPP, NEEDS_9B_STOCK_ENCODER),
                ],
            ),
            titled(
                "text_encoder_uncensored",
                "settings.models.part.text_encoder_uncensored",
                &[
                    pinned(&catalog::FLUX2_KLEIN_9B_TEXT_ENCODER_UNCENSORED_BF16, BACKEND_AND_SDCPP, NEEDS_9B_BASE),
                    pinned(&catalog::FLUX2_KLEIN_9B_TEXT_ENCODER_UNCENSORED_GGUF_Q8_0, BACKEND_AND_SDCPP, NEEDS_9B_BASE),
                    pinned(&catalog::FLUX2_KLEIN_9B_TEXT_ENCODER_UNCENSORED_GGUF_Q6_K, BACKEND_AND_SDCPP, NEEDS_9B_BASE),
                    pinned(&catalog::FLUX2_KLEIN_9B_TEXT_ENCODER_UNCENSORED_GGUF_Q4_K_M, BACKEND_AND_SDCPP, NEEDS_9B_BASE),
                ],
            ),
        ],
    ),
    model(
        "flux3_klein",
        ModelType::Inpaint,
        "FLUX.3 klein",
        &[
            titled("base", "settings.models.part.base", &[pinned(&catalog::FLUX3_KLEIN_BASE, BACKEND_AND_SDCPP, &[])]),
            titled("dit_config", "settings.models.part.dit_config", &[pinned(&catalog::FLUX3_KLEIN_DIT_CONFIG, BACKEND, NEEDS_FLUX3_BASE)]),
            titled(
                "dit",
                "settings.models.part.dit",
                &[
                    pinned(&catalog::FLUX3_KLEIN_DIT_BF16, BACKEND_AND_SDCPP, NEEDS_FLUX3_DIT_CONFIG),
                    pinned(&catalog::FLUX3_KLEIN_DIT_FP8R, BACKEND, NEEDS_FLUX3_BASE),
                    pinned(&catalog::FLUX3_KLEIN_DIT_NVFP4, BACKEND, NEEDS_FLUX3_BASE),
                    pinned(&catalog::FLUX3_KLEIN_DIT_GGUF_Q8_0, BACKEND_AND_SDCPP, NEEDS_FLUX3_DIT_CONFIG),
                    pinned(&catalog::FLUX3_KLEIN_DIT_GGUF_Q6_K, BACKEND_AND_SDCPP, NEEDS_FLUX3_DIT_CONFIG),
                    pinned(&catalog::FLUX3_KLEIN_DIT_GGUF_Q5_K_M, BACKEND_AND_SDCPP, NEEDS_FLUX3_DIT_CONFIG),
                    pinned(&catalog::FLUX3_KLEIN_DIT_GGUF_Q4_K_M, BACKEND_AND_SDCPP, NEEDS_FLUX3_DIT_CONFIG),
                ],
            ),
            titled(
                "text_encoder",
                "settings.models.part.text_encoder",
                &[
                    pinned(&catalog::FLUX3_KLEIN_TEXT_ENCODER_BF16, BACKEND_AND_SDCPP, NEEDS_FLUX3_BASE),
                    pinned(&catalog::FLUX3_KLEIN_TEXT_ENCODER_GGUF_Q8_0, BACKEND_AND_SDCPP, NEEDS_FLUX3_BASE),
                    pinned(&catalog::FLUX3_KLEIN_TEXT_ENCODER_GGUF_Q4_K_M, BACKEND_AND_SDCPP, NEEDS_FLUX3_BASE),
                ],
            ),
        ],
    ),
    model_with_notes(
        "fibo2_edit",
        ModelType::Inpaint,
        "Fibo 2.0 Edit Turbo",
        &[
            titled("base", "settings.models.part.base", &[pinned(&catalog::FIBO2_EDIT_VAE, BACKEND, &[]), pinned(&catalog::FIBO2_EDIT_ENCODER_BASE, BACKEND, &[])]),
            titled(
                "dit",
                "settings.models.part.dit",
                &[
                    pinned(&catalog::FIBO2_EDIT_DIT_BF16, BACKEND, NEEDS_FIBO2_EDIT_VAE),
                    pinned(&catalog::FIBO2_EDIT_DIT_GGUF_Q8_0, BACKEND, NEEDS_FIBO2_EDIT_VAE),
                    pinned(&catalog::FIBO2_EDIT_DIT_GGUF_Q6_K, BACKEND, NEEDS_FIBO2_EDIT_VAE),
                    pinned(&catalog::FIBO2_EDIT_DIT_GGUF_Q5_K_M, BACKEND, NEEDS_FIBO2_EDIT_VAE),
                    pinned(&catalog::FIBO2_EDIT_DIT_GGUF_Q4_K_M, BACKEND, NEEDS_FIBO2_EDIT_VAE),
                ],
            ),
            titled(
                "text_encoder",
                "settings.models.part.text_encoder",
                &[
                    pinned(&catalog::FIBO2_EDIT_ENCODER_BF16, BACKEND, NEEDS_FIBO2_EDIT_BASE),
                    pinned(&catalog::FIBO2_EDIT_ENCODER_GGUF_Q8_0, BACKEND, NEEDS_FIBO2_EDIT_BASE_AND_VISION),
                    pinned(&catalog::FIBO2_EDIT_ENCODER_GGUF_Q4_K_M, BACKEND, NEEDS_FIBO2_EDIT_BASE_AND_VISION),
                    pinned(&catalog::FIBO2_EDIT_VISION, BACKEND, &[]),
                ],
            ),
        ],
        &["settings.models.note.fibo_licence", "settings.models.note.fibo_shares_files"],
    ),
    model_with_notes(
        "qwen_image21",
        ModelType::Inpaint,
        "Qwen Image 2.1 Turbo",
        &[
            titled("base", "settings.models.part.base", &[pinned(&catalog::QWEN_IMAGE21_VAE, BACKEND, &[]), pinned(&catalog::QWEN_IMAGE21_ENCODER_BASE, BACKEND, &[])]),
            titled(
                "dit",
                "settings.models.part.dit",
                &[
                    pinned(&catalog::QWEN_IMAGE21_DIT_BF16, BACKEND, NEEDS_QWEN_IMAGE21_VAE),
                    pinned(&catalog::QWEN_IMAGE21_DIT_GGUF_Q8_0, BACKEND, NEEDS_QWEN_IMAGE21_VAE),
                    pinned(&catalog::QWEN_IMAGE21_DIT_GGUF_Q6_K, BACKEND, NEEDS_QWEN_IMAGE21_VAE),
                    pinned(&catalog::QWEN_IMAGE21_DIT_GGUF_Q5_K_M, BACKEND, NEEDS_QWEN_IMAGE21_VAE),
                    pinned(&catalog::QWEN_IMAGE21_DIT_GGUF_Q4_K_M, BACKEND, NEEDS_QWEN_IMAGE21_VAE),
                ],
            ),
            titled(
                "text_encoder",
                "settings.models.part.text_encoder",
                &[
                    pinned(&catalog::QWEN_IMAGE21_ENCODER_BF16, BACKEND, NEEDS_QWEN_IMAGE21_BASE),
                    pinned(&catalog::QWEN_IMAGE21_ENCODER_GGUF_Q8_0, BACKEND, NEEDS_QWEN_IMAGE21_BASE_AND_VISION),
                    pinned(&catalog::QWEN_IMAGE21_ENCODER_GGUF_Q4_K_M, BACKEND, NEEDS_QWEN_IMAGE21_BASE_AND_VISION),
                    pinned(&catalog::QWEN_IMAGE21_VISION, BACKEND, &[]),
                ],
            ),
        ],
        &["settings.models.note.qwen_licence"],
    ),
    model("comic_text_detector", ModelType::Other, "ComicTextDetector", &[untitled(&[main_repo(&COMIC_TEXT_DETECTOR, BACKEND, &[])])]),
    model("reline", ModelType::Other, "Reline", &[untitled(&[store("reline", Artifact::Reline, BACKEND)])]),
    model("waifu2x", ModelType::Other, "waifu2x", &[untitled(&[store("waifu2x", Artifact::Waifu2x, WAIFU2X)])]),
];

/// The watermark-removal row: per network the checkpoint and the upstream code it needs.
///
/// Built at runtime because the code specs are (see the file header); [`all_models`] calls this
/// once per process, so the leaked slices are bounded. A network without a code spec keeps its
/// checkpoint leaf: `watermark_code_spec` is `None` only for a malformed embedded manifest, which
/// a catalog test refuses.
fn watermark_model() -> ModelEntry {
    let mut leaves = Vec::new();
    for model in catalog::WatermarkModel::ALL {
        let code = catalog::watermark_code_spec(model);
        let depends_on: &'static [&'static str] = Box::leak(code.iter().map(|spec| spec.id).collect::<Vec<_>>().into_boxed_slice());
        leaves.push(pinned(catalog::watermark_weights_spec(model), BACKEND, depends_on));
        leaves.extend(code.map(|spec| pinned(spec, BACKEND, &[])));
    }
    let parts: &'static [PartEntry] = Box::leak(Box::new([untitled(Box::leak(leaves.into_boxed_slice()))]));
    // Not a product name: `model_display_name` localizes this row by its id.
    model("watermark_removal", ModelType::Other, "Watermark removal", parts)
}

/// The model tree, in display order.
#[must_use]
pub fn all_models() -> &'static [ModelEntry] {
    static TREE: OnceLock<Vec<ModelEntry>> = OnceLock::new();
    TREE.get_or_init(|| {
        let mut tree = MODELS.to_vec();
        let after_detectors = tree.iter().position(|entry| entry.id == "comic_text_detector").map_or(tree.len(), |index| index + 1);
        tree.insert(after_detectors, watermark_model());
        tree
    })
}

/// Every leaf of the tree, in display order.
pub fn all_leaves() -> impl Iterator<Item = &'static LeafEntry> {
    all_models().iter().flat_map(|model| model.parts).flat_map(|part| part.leaves)
}

/// The leaf with this id; `None` for an unknown id. Walks the tree (about a hundred leaves).
#[must_use]
pub fn leaf(id: &str) -> Option<&'static LeafEntry> {
    all_leaves().find(|leaf| leaf.id == id)
}

/// Every main-repository entry: those of the leaves and those reachable only through `requires`.
pub(super) fn all_main_repo_entries() -> Vec<&'static MainRepoEntry> {
    fn add(entry: &'static MainRepoEntry, entries: &mut Vec<&'static MainRepoEntry>) {
        if !entries.iter().any(|known| known.id == entry.id) {
            entries.push(entry);
            entry.requires.iter().for_each(|required| add(required, entries));
        }
    }
    let mut entries = Vec::new();
    for leaf in all_leaves() {
        if let Artifact::MainRepo(entry) = leaf.artifact {
            add(entry, &mut entries);
        }
    }
    entries
}

#[cfg(test)]
mod main_repo_coverage_tests;
