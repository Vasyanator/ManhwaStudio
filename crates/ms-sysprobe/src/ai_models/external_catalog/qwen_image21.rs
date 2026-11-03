/*
File: crates/ms-sysprobe/src/ai_models/external_catalog/qwen_image21.rs

Purpose:
The Qwen Image 2.1 Turbo part of the pinned external catalog: the official VAE, the Comfy-Org bf16
DiT, the unsloth GGUF DiT quants, the official Qwen3-VL-8B encoder (base files, bf16 shards, GGUF
quants) and the unsloth vision file a GGUF encoder needs, plus the lookups that turn a typed
selection into specs and package-relative paths. The parent `external_catalog.rs` re-exports every
public item.

Key items:
- `QWEN_IMAGE21_*` (11 specs): the statics; `QWEN_IMAGE21_VISION_PATH`: the vision file.
- `qwen_image21_dit_spec` / `qwen_image21_encoder_spec`: the download target of one format.
- `qwen_image21_package_specs`: the bundle a selection needs.
- `qwen_image21_dit_relative_path` / `qwen_image21_encoder_relative_path`: where a component lives
  relative to the PACKAGE ROOT.
- `qwen_image21_spec_role`: reverse lookup spec id -> `EditSpecRole`.

Notes:
- Every spec is `DirLayout::Shared` under `<side_models>/Qwen-Image-2.1-Turbo`
  (`ms_config::qwen_image21_dir`; a test checks the agreement), at the layout
  `dev-docs/fibo_qwen_image/download_test_files.sh` writes, so those files are adopted by hash.
- The encoder comes from the official repository, not Turbo's single 17.5 GB file: 4.57-form
  config, a processor that loads on the pinned stack. Qwen3-VL-8B shares no weights with FLUX.2
  klein 9B's Qwen3-8B (equal names and shapes, different bytes).
- Only the Turbo DiT is pinned; the base model's files stay out.
- Pins: `tools/model_pins` (the `qwen-image21` rows).
*/

use ms_config::{EditDitFormat, EditEncoderFormat};

use super::{EditPackage, EditSpecRole};
use crate::ai_models::external::{DirLayout, ExternalFile, ExternalModelSpec, ExternalSource};

/// The package root, relative to `side_models` (`ms_config::qwen_image21_dir`; a catalog test checks the
/// agreement).
pub(super) const QWEN_IMAGE21_DIR: &str = "Qwen-Image-2.1-Turbo";
/// Folder of the encoder base files and bf16 shards, relative to `side_models`.
const QWEN_IMAGE21_ENCODER_DIR: &str = "Qwen-Image-2.1-Turbo/text_encoder";
/// Folder of the GGUF DiT files, relative to `side_models`.
const QWEN_IMAGE21_DIT_GGUF_DIR: &str = "Qwen-Image-2.1-Turbo/transformer_gguf";
/// Folder of the GGUF encoder files and the vision file, relative to `side_models`.
const QWEN_IMAGE21_ENCODER_GGUF_DIR: &str = "Qwen-Image-2.1-Turbo/text_encoder_gguf";
/// The vision file relative to the PACKAGE ROOT, sent to the backend beside a GGUF encoder.
pub const QWEN_IMAGE21_VISION_PATH: &str = "text_encoder_gguf/mmproj-BF16.gguf";
/// The official repository of the VAE.
const QWEN_IMAGE21_VAE_SOURCE: ExternalSource = ExternalSource::HuggingFace { repo_id: "Qwen/Qwen-Image-2.1-Turbo", revision: "fc13ba1986fcb905854dc8de2f52eee395f49b5b", gated: false };
/// The Comfy-Org repository of the bf16 DiT.
const QWEN_IMAGE21_DIT_BF16_SOURCE: ExternalSource = ExternalSource::HuggingFace { repo_id: "Comfy-Org/Qwen-Image-2.1", revision: "aacf31a6d48e707f352ecba714cee0680da3479b", gated: false };
/// The GGUF quantizations of the Turbo DiT.
const QWEN_IMAGE21_DIT_GGUF_SOURCE: ExternalSource = ExternalSource::HuggingFace { repo_id: "unsloth/Qwen-Image-2.1-Turbo-GGUF", revision: "5d1f9f759ea877ae556cda88dbec958b62ad3809", gated: false };
/// The official encoder repository (transformers 4.57-form configs).
const QWEN_IMAGE21_ENCODER_SOURCE: ExternalSource = ExternalSource::HuggingFace { repo_id: "Qwen/Qwen3-VL-8B-Instruct", revision: "0c351dd01ed87e9c1b53cbc748cba10e6187ff3b", gated: false };
/// The official GGUF text-half quantizations of the encoder.
const QWEN_IMAGE21_ENCODER_GGUF_SOURCE: ExternalSource = ExternalSource::HuggingFace { repo_id: "Qwen/Qwen3-VL-8B-Instruct-GGUF", revision: "f982a07559d4a2f6c8744d840bf6fccab30eea96", gated: false };
/// The unsloth repository of the vision file (`mmproj-BF16`: bit-identical rows, no new quantized layer).
const QWEN_IMAGE21_VISION_SOURCE: ExternalSource = ExternalSource::HuggingFace { repo_id: "unsloth/Qwen3-VL-8B-Instruct-GGUF", revision: "b93a7ee713758252c555be4210c00540df954dc2", gated: false };
static QWEN_IMAGE21_VAE_FILES: [ExternalFile; 2] = [
    ExternalFile::direct("vae/diffusion_pytorch_model.safetensors", 675_508_656, "71879ffd5321e6d10c3c87513e2b474b1252efa7f3dec2969214a9bf06a6dd5c"),
    ExternalFile::direct("vae/config.json", 2_172, "42bfdec412459bbb7bc38a0617ab70edcfc873f84ec47e0c7d01c53ba09885a5"),
];

/// Qwen Image 2.1 Turbo VAE (`Qwen/Qwen-Image-2.1-Turbo`).
pub static QWEN_IMAGE21_VAE: ExternalModelSpec = ExternalModelSpec {
    id: "qwen_image21_vae",
    source: QWEN_IMAGE21_VAE_SOURCE,
    dir: QWEN_IMAGE21_DIR,
    layout: DirLayout::Shared,
    files: &QWEN_IMAGE21_VAE_FILES,
};

static QWEN_IMAGE21_ENCODER_BASE_FILES: [ExternalFile; 9] = [
    ExternalFile::direct("config.json", 1_474, "5cd452860dc1e9c29dd71cc3cef7f39b338b7a40793f7a260655c2d3568f3661"),
    ExternalFile::direct("generation_config.json", 269, "8469742d1fce0de951c8909b26a2c0c0d8490837ce476efb114da9e0cefc4d44"),
    ExternalFile::direct("chat_template.json", 5_499, "5c72a170d2a4a1a3bc5adad2e689ae28138a9700e5b8c96c0266331e86c0acce"),
    ExternalFile::direct("merges.txt", 1_671_839, "599bab54075088774b1733fde865d5bd747cbcc7a547c5bc12610e874e26f5e3"),
    ExternalFile::direct("vocab.json", 2_776_833, "ca10d7e9fb3ed18575dd1e277a2579c16d108e32f27439684afa0e10b1440910"),
    ExternalFile::direct("tokenizer.json", 7_032_403, "a5d85b6dcc535e6b93115a9ef287e6132fdbf30270da6218194ba742261173c7"),
    ExternalFile::direct("tokenizer_config.json", 10_868, "c2da771801886ad9ae98181793ffd3dfb7f1af30f6f7c6a4e15d7dbba52e2399"),
    ExternalFile::direct("preprocessor_config.json", 390, "27225450ac9c6529872ee1924fcb0962ff5634834f817040f444118116f4e516"),
    ExternalFile::direct("video_preprocessor_config.json", 385, "7768af27c1fafa9cc9011c1dc20067e03f8915e03b63504550e11d5066986d13"),
];

/// Qwen Image 2.1 Turbo encoder base: configs, tokenizer and processor files (`Qwen/Qwen3-VL-8B-Instruct`); every encoder format reads them from `text_encoder/`.
pub static QWEN_IMAGE21_ENCODER_BASE: ExternalModelSpec = ExternalModelSpec {
    id: "qwen_image21_encoder_base",
    source: QWEN_IMAGE21_ENCODER_SOURCE,
    dir: QWEN_IMAGE21_ENCODER_DIR,
    layout: DirLayout::Shared,
    files: &QWEN_IMAGE21_ENCODER_BASE_FILES,
};

static QWEN_IMAGE21_DIT_BF16_FILES: [ExternalFile; 1] = [ExternalFile::direct("diffusion_models/qwen_image_2.1_turbo_bf16.safetensors", 14_230_280_616, "8b74237a7f505773e2c66726fa696444b4c704585c93a347cff9044937f7914a")];

/// Qwen Image 2.1 Turbo bf16 DiT, one file (`Comfy-Org/Qwen-Image-2.1`).
pub static QWEN_IMAGE21_DIT_BF16: ExternalModelSpec = ExternalModelSpec {
    id: "qwen_image21_dit_bf16",
    source: QWEN_IMAGE21_DIT_BF16_SOURCE,
    dir: QWEN_IMAGE21_DIR,
    layout: DirLayout::Shared,
    files: &QWEN_IMAGE21_DIT_BF16_FILES,
};

static QWEN_IMAGE21_DIT_GGUF_Q8_0_FILES: [ExternalFile; 1] = [ExternalFile::direct("qwen-image-2.1-turbo-Q8_0.gguf", 7_640_860_480, "399d2ddc3636f36456e2f5bfa57187da4e38721bc046430317f42a9eab5b1712")];

/// Qwen Image 2.1 Turbo DiT, GGUF `Q8_0` (`unsloth/Qwen-Image-2.1-Turbo-GGUF`).
pub static QWEN_IMAGE21_DIT_GGUF_Q8_0: ExternalModelSpec = ExternalModelSpec {
    id: "qwen_image21_dit_gguf_q8_0",
    source: QWEN_IMAGE21_DIT_GGUF_SOURCE,
    dir: QWEN_IMAGE21_DIT_GGUF_DIR,
    layout: DirLayout::Shared,
    files: &QWEN_IMAGE21_DIT_GGUF_Q8_0_FILES,
};

static QWEN_IMAGE21_DIT_GGUF_Q6_K_FILES: [ExternalFile; 1] = [ExternalFile::direct("qwen-image-2.1-turbo-Q6_K.gguf", 6_271_551_296, "f4560fb47ad863ffed7e32737d3c42988c44bd0c459606777d7ffe2e895d0a70")];

/// Qwen Image 2.1 Turbo DiT, GGUF `Q6_K` (`unsloth/Qwen-Image-2.1-Turbo-GGUF`).
pub static QWEN_IMAGE21_DIT_GGUF_Q6_K: ExternalModelSpec = ExternalModelSpec {
    id: "qwen_image21_dit_gguf_q6_k",
    source: QWEN_IMAGE21_DIT_GGUF_SOURCE,
    dir: QWEN_IMAGE21_DIT_GGUF_DIR,
    layout: DirLayout::Shared,
    files: &QWEN_IMAGE21_DIT_GGUF_Q6_K_FILES,
};

static QWEN_IMAGE21_DIT_GGUF_Q5_K_M_FILES: [ExternalFile; 1] = [ExternalFile::direct("qwen-image-2.1-turbo-Q5_K_M.gguf", 5_390_223_168, "37c51ff446f4db2e131a9d12c003f0c0e824c8b8ba4dcd8c6cd5753f13457f5f")];

/// Qwen Image 2.1 Turbo DiT, GGUF `Q5_K_M` (`unsloth/Qwen-Image-2.1-Turbo-GGUF`).
pub static QWEN_IMAGE21_DIT_GGUF_Q5_K_M: ExternalModelSpec = ExternalModelSpec {
    id: "qwen_image21_dit_gguf_q5_k_m",
    source: QWEN_IMAGE21_DIT_GGUF_SOURCE,
    dir: QWEN_IMAGE21_DIT_GGUF_DIR,
    layout: DirLayout::Shared,
    files: &QWEN_IMAGE21_DIT_GGUF_Q5_K_M_FILES,
};

static QWEN_IMAGE21_DIT_GGUF_Q4_K_M_FILES: [ExternalFile; 1] = [ExternalFile::direct("qwen-image-2.1-turbo-Q4_K_M.gguf", 4_199_565_120, "8940e8b522af886e0c0f5afddf720e82dd223cb9a43580b5f61c4d740452ac20")];

/// Qwen Image 2.1 Turbo DiT, GGUF `Q4_K_M` (`unsloth/Qwen-Image-2.1-Turbo-GGUF`).
pub static QWEN_IMAGE21_DIT_GGUF_Q4_K_M: ExternalModelSpec = ExternalModelSpec {
    id: "qwen_image21_dit_gguf_q4_k_m",
    source: QWEN_IMAGE21_DIT_GGUF_SOURCE,
    dir: QWEN_IMAGE21_DIT_GGUF_DIR,
    layout: DirLayout::Shared,
    files: &QWEN_IMAGE21_DIT_GGUF_Q4_K_M_FILES,
};

static QWEN_IMAGE21_ENCODER_BF16_FILES: [ExternalFile; 5] = [
    ExternalFile::direct("model-00001-of-00004.safetensors", 4_902_275_944, "d5d0aef0eb170fc7453a296c43c0849a56f510555d3588e4fd662bb35490aefa"),
    ExternalFile::direct("model-00002-of-00004.safetensors", 4_915_962_496, "8be88fb5501e4d5719a6d4cc212e6a13480330e74f3e8c77daa1a68f199106b5"),
    ExternalFile::direct("model-00003-of-00004.safetensors", 4_999_831_048, "83de00eafe6e0d57ccd009dbcf71c9974d74df2f016c27afb7e95aafd16b2192"),
    ExternalFile::direct("model-00004-of-00004.safetensors", 2_716_270_024, "0a88b98e9f96270973f567e6a2c103ede6ccdf915ca3075e21c755604d0377a5"),
    ExternalFile::direct("model.safetensors.index.json", 67_759, "520b2e05079402e9468a8701d03d1154d14b2599593afb6effa7fb60c1bff070"),
];

/// Qwen Image 2.1 Turbo bf16 encoder: shards + index in `text_encoder/` (`Qwen/Qwen3-VL-8B-Instruct`).
pub static QWEN_IMAGE21_ENCODER_BF16: ExternalModelSpec = ExternalModelSpec {
    id: "qwen_image21_encoder_bf16",
    source: QWEN_IMAGE21_ENCODER_SOURCE,
    dir: QWEN_IMAGE21_ENCODER_DIR,
    layout: DirLayout::Shared,
    files: &QWEN_IMAGE21_ENCODER_BF16_FILES,
};

static QWEN_IMAGE21_ENCODER_GGUF_Q8_0_FILES: [ExternalFile; 1] = [ExternalFile::direct("Qwen3VL-8B-Instruct-Q8_0.gguf", 8_709_519_456, "0d264b3941185d00a74f75c4245521dae088ff1efc90ab8d1754e83f5844adb0")];

/// Qwen Image 2.1 Turbo encoder text half, GGUF `Q8_0` (`Qwen/Qwen3-VL-8B-Instruct-GGUF`); needs [`QWEN_IMAGE21_VISION`].
pub static QWEN_IMAGE21_ENCODER_GGUF_Q8_0: ExternalModelSpec = ExternalModelSpec {
    id: "qwen_image21_encoder_gguf_q8_0",
    source: QWEN_IMAGE21_ENCODER_GGUF_SOURCE,
    dir: QWEN_IMAGE21_ENCODER_GGUF_DIR,
    layout: DirLayout::Shared,
    files: &QWEN_IMAGE21_ENCODER_GGUF_Q8_0_FILES,
};

static QWEN_IMAGE21_ENCODER_GGUF_Q4_K_M_FILES: [ExternalFile; 1] = [ExternalFile::direct("Qwen3VL-8B-Instruct-Q4_K_M.gguf", 5_027_784_800, "67d1659bfe71b89d50b45a4ad1a9e5b997e5bb16ce5da66a6a6167abd569e9e2")];

/// Qwen Image 2.1 Turbo encoder text half, GGUF `Q4_K_M` (`Qwen/Qwen3-VL-8B-Instruct-GGUF`); needs [`QWEN_IMAGE21_VISION`].
pub static QWEN_IMAGE21_ENCODER_GGUF_Q4_K_M: ExternalModelSpec = ExternalModelSpec {
    id: "qwen_image21_encoder_gguf_q4_k_m",
    source: QWEN_IMAGE21_ENCODER_GGUF_SOURCE,
    dir: QWEN_IMAGE21_ENCODER_GGUF_DIR,
    layout: DirLayout::Shared,
    files: &QWEN_IMAGE21_ENCODER_GGUF_Q4_K_M_FILES,
};

static QWEN_IMAGE21_VISION_FILES: [ExternalFile; 1] = [ExternalFile::direct("mmproj-BF16.gguf", 1_162_569_280, "6516bb64bae1503a0fcd7ec9fa39655f8c481580be0a0a066397941d9761c9f4")];

/// Qwen Image 2.1 Turbo vision weights of a GGUF encoder (`unsloth/Qwen3-VL-8B-Instruct-GGUF`): both models take every reference through the vision tower, so a text half cannot run an edit alone.
pub static QWEN_IMAGE21_VISION: ExternalModelSpec = ExternalModelSpec {
    id: "qwen_image21_vision",
    source: QWEN_IMAGE21_VISION_SOURCE,
    dir: QWEN_IMAGE21_ENCODER_GGUF_DIR,
    layout: DirLayout::Shared,
    files: &QWEN_IMAGE21_VISION_FILES,
};

/// Every Qwen Image 2.1 Turbo spec, in catalog order; the parent's `all_specs()` appends it.
pub(super) static QWEN_IMAGE21_SPECS: [&ExternalModelSpec; 11] = [
    &QWEN_IMAGE21_VAE,
    &QWEN_IMAGE21_ENCODER_BASE,
    &QWEN_IMAGE21_DIT_BF16,
    &QWEN_IMAGE21_DIT_GGUF_Q8_0,
    &QWEN_IMAGE21_DIT_GGUF_Q6_K,
    &QWEN_IMAGE21_DIT_GGUF_Q5_K_M,
    &QWEN_IMAGE21_DIT_GGUF_Q4_K_M,
    &QWEN_IMAGE21_ENCODER_BF16,
    &QWEN_IMAGE21_ENCODER_GGUF_Q8_0,
    &QWEN_IMAGE21_ENCODER_GGUF_Q4_K_M,
    &QWEN_IMAGE21_VISION,
];

/// The pinned DOWNLOAD spec holding the DiT in `format` (every format has one).
#[must_use]
pub fn qwen_image21_dit_spec(format: EditDitFormat) -> &'static ExternalModelSpec {
    match format {
        EditDitFormat::Bf16 => &QWEN_IMAGE21_DIT_BF16,
        EditDitFormat::Q80 => &QWEN_IMAGE21_DIT_GGUF_Q8_0,
        EditDitFormat::Q6K => &QWEN_IMAGE21_DIT_GGUF_Q6_K,
        EditDitFormat::Q5KM => &QWEN_IMAGE21_DIT_GGUF_Q5_K_M,
        EditDitFormat::Q4KM => &QWEN_IMAGE21_DIT_GGUF_Q4_K_M,
    }
}

/// The pinned DOWNLOAD spec holding the encoder weights in `format` (every format has one; its
/// configs and tokenizer are in [`QWEN_IMAGE21_ENCODER_BASE`], the vision file of a GGUF format in
/// [`QWEN_IMAGE21_VISION`]).
#[must_use]
pub fn qwen_image21_encoder_spec(format: EditEncoderFormat) -> &'static ExternalModelSpec {
    match format {
        EditEncoderFormat::Bf16 => &QWEN_IMAGE21_ENCODER_BF16,
        EditEncoderFormat::Q80 => &QWEN_IMAGE21_ENCODER_GGUF_Q8_0,
        EditEncoderFormat::Q4KM => &QWEN_IMAGE21_ENCODER_GGUF_Q4_K_M,
    }
}

/// This model as the parent's shared bundle and role rules see it.
const PACKAGE: EditPackage = EditPackage { vae: &QWEN_IMAGE21_VAE, encoder_base: &QWEN_IMAGE21_ENCODER_BASE, vision: &QWEN_IMAGE21_VISION, dit: qwen_image21_dit_spec, encoder: qwen_image21_encoder_spec };

/// The bundle of specs a selection needs installed, in this order: VAE, encoder base, DiT, encoder,
/// and the vision file for a GGUF encoder. Four or five specs.
#[must_use]
pub fn qwen_image21_package_specs(dit: EditDitFormat, encoder: EditEncoderFormat) -> Vec<&'static ExternalModelSpec> {
    PACKAGE.bundle(dit, encoder)
}

/// Where the DiT weights of `format` live relative to the PACKAGE ROOT, as a `/`-separated path:
/// the weights FILE for every format. A catalog test pins each path to the file of
/// [`qwen_image21_dit_spec`].
#[must_use]
pub fn qwen_image21_dit_relative_path(format: EditDitFormat) -> &'static str {
    match format {
        EditDitFormat::Bf16 => "diffusion_models/qwen_image_2.1_turbo_bf16.safetensors",
        EditDitFormat::Q80 => "transformer_gguf/qwen-image-2.1-turbo-Q8_0.gguf",
        EditDitFormat::Q6K => "transformer_gguf/qwen-image-2.1-turbo-Q6_K.gguf",
        EditDitFormat::Q5KM => "transformer_gguf/qwen-image-2.1-turbo-Q5_K_M.gguf",
        EditDitFormat::Q4KM => "transformer_gguf/qwen-image-2.1-turbo-Q4_K_M.gguf",
    }
}

/// Where the encoder of `format` lives relative to the PACKAGE ROOT, as a `/`-separated path: the
/// `text_encoder` FOLDER for bf16 (shards + index), the `.gguf` FILE for a GGUF format.
#[must_use]
pub fn qwen_image21_encoder_relative_path(format: EditEncoderFormat) -> &'static str {
    match format {
        EditEncoderFormat::Bf16 => "text_encoder",
        EditEncoderFormat::Q80 => "text_encoder_gguf/Qwen3VL-8B-Instruct-Q8_0.gguf",
        EditEncoderFormat::Q4KM => "text_encoder_gguf/Qwen3VL-8B-Instruct-Q4_K_M.gguf",
    }
}

/// The role of the Qwen Image 2.1 Turbo spec with this `id`; `None` for any other id (another model, or
/// unknown). Searches the typed lookups, so it can never disagree with them.
#[must_use]
pub fn qwen_image21_spec_role(id: &str) -> Option<EditSpecRole> {
    PACKAGE.role(id)
}
