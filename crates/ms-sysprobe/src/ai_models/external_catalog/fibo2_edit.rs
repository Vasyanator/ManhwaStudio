/*
File: crates/ms-sysprobe/src/ai_models/external_catalog/fibo2_edit.rs

Purpose:
The Fibo 2.0 Edit Turbo part of the pinned external catalog: the Comfy-Org VAE and bf16 DiT, the
GGUF DiT quants, the official Qwen3-VL-4B encoder (base files, bf16 shards, GGUF quants) and the
unsloth vision file a GGUF encoder needs, plus the lookups that turn a typed selection into specs
and package-relative paths. The parent `external_catalog.rs` re-exports every public item.

Key items:
- `FIBO2_EDIT_*` (11 specs): the statics; `FIBO2_EDIT_VISION_PATH`: the vision file.
- `fibo2_edit_dit_spec` / `fibo2_edit_encoder_spec`: the download target of one format.
- `fibo2_edit_package_specs`: the bundle a selection needs.
- `fibo2_edit_dit_relative_path` / `fibo2_edit_encoder_relative_path`: where a component lives
  relative to the PACKAGE ROOT.
- `fibo2_edit_spec_role`: reverse lookup spec id -> `EditSpecRole`.

Notes:
- Every spec is `DirLayout::Shared` under `<side_models>/Fibo-2.0-Edit-Turbo`
  (`ms_config::fibo2_edit_dir`; a test checks the agreement), at the layout
  `dev-docs/fibo_qwen_image/download_test_files.sh` writes, so those files are adopted by hash. A
  local path is the remote path under `spec.dir`, hence the `turbo/` folder of a GGUF DiT.
- The VAE, the encoder base, the bf16 shards and the encoder GGUF files hold the same bytes as
  FLUX.3 klein's (a test pins the equality), so a download seeds them from an existing FLUX.3
  install (`ai_models::seed`). The directories stay separate. The GGUF files are the same
  repository and commit as FLUX.3's; the VAE and the shards come from public repositories, so
  Fibo never touches FLUX.3's gated one.
- The encoder configs and processor come from the official repository (transformers 4.57 form):
  Bria's and Turbo's own ones do not load on the pinned stack.
- Pins: `tools/model_pins` (the `fibo2-edit` rows and the FLUX.3 encoder GGUF row).
*/

use ms_config::{EditDitFormat, EditEncoderFormat};

use super::{EditPackage, EditSpecRole};
use crate::ai_models::external::{DirLayout, ExternalFile, ExternalModelSpec, ExternalSource};

/// The package root, relative to `side_models` (`ms_config::fibo2_edit_dir`; a catalog test checks the
/// agreement).
pub(super) const FIBO2_EDIT_DIR: &str = "Fibo-2.0-Edit-Turbo";
/// Folder of the encoder base files and bf16 shards, relative to `side_models`.
const FIBO2_EDIT_ENCODER_DIR: &str = "Fibo-2.0-Edit-Turbo/text_encoder";
/// Folder of the GGUF DiT files, relative to `side_models`.
const FIBO2_EDIT_DIT_GGUF_DIR: &str = "Fibo-2.0-Edit-Turbo/transformer_gguf";
/// Folder of the GGUF encoder files and the vision file, relative to `side_models`.
const FIBO2_EDIT_ENCODER_GGUF_DIR: &str = "Fibo-2.0-Edit-Turbo/text_encoder_gguf";
/// The vision file relative to the PACKAGE ROOT, sent to the backend beside a GGUF encoder.
pub const FIBO2_EDIT_VISION_PATH: &str = "text_encoder_gguf/mmproj-BF16.gguf";
/// The Comfy-Org repository of the VAE and the bf16 DiT.
const FIBO2_EDIT_COMFY_SOURCE: ExternalSource = ExternalSource::HuggingFace { repo_id: "Comfy-Org/Fibo-2.0", revision: "4742d4bec410034142c8e65559e5f00c6f29eccb", gated: false };
/// The GGUF quantizations of the Turbo DiT.
const FIBO2_EDIT_DIT_GGUF_SOURCE: ExternalSource = ExternalSource::HuggingFace { repo_id: "vantagewithai/Fibo-2.0-Dev-and-Edit-Turbo-ComfyUI-GGUF", revision: "ace2f69cbd88f8b8c5ee63443696649c3e28155f", gated: false };
/// The official encoder repository (transformers 4.57-form configs).
const FIBO2_EDIT_ENCODER_SOURCE: ExternalSource = ExternalSource::HuggingFace { repo_id: "Qwen/Qwen3-VL-4B-Instruct", revision: "ebb281ec70b05090aa6165b016eac8ec08e71b17", gated: false };
/// The official GGUF text-half quantizations of the encoder.
const FIBO2_EDIT_ENCODER_GGUF_SOURCE: ExternalSource = ExternalSource::HuggingFace { repo_id: "Qwen/Qwen3-VL-4B-Instruct-GGUF", revision: "1cd86afb9a95c410a6038ab3b40d8b578c892266", gated: false };
/// The unsloth repository of the vision file (`mmproj-BF16`: bit-identical rows, no new quantized layer).
const FIBO2_EDIT_VISION_SOURCE: ExternalSource = ExternalSource::HuggingFace { repo_id: "unsloth/Qwen3-VL-4B-Instruct-GGUF", revision: "00c00da0690c4b14b5539b02c4ea5d7c9102b35e", gated: false };
static FIBO2_EDIT_VAE_FILES: [ExternalFile; 1] = [ExternalFile::direct("vae/flux2-vae.safetensors", 336_211_292, "868fe7b343cc8f3a19dbcfcafbc3d5f888802be3f89bd81b65b3621a066ce8f3")];

/// Fibo 2.0 Edit Turbo VAE (`Comfy-Org/Fibo-2.0`).
pub static FIBO2_EDIT_VAE: ExternalModelSpec = ExternalModelSpec {
    id: "fibo2_edit_vae",
    source: FIBO2_EDIT_COMFY_SOURCE,
    dir: FIBO2_EDIT_DIR,
    layout: DirLayout::Shared,
    files: &FIBO2_EDIT_VAE_FILES,
};

static FIBO2_EDIT_ENCODER_BASE_FILES: [ExternalFile; 9] = [
    ExternalFile::direct("config.json", 1_505, "edac7703329133edfc53e46ac0081835144c99d7eebf28b71c732694d435224d"),
    ExternalFile::direct("generation_config.json", 269, "8469742d1fce0de951c8909b26a2c0c0d8490837ce476efb114da9e0cefc4d44"),
    ExternalFile::direct("chat_template.json", 5_502, "6f8a6a55027e3da5160105556cda5dd69f6423f1c32645f6730d32de7773d0c4"),
    ExternalFile::direct("merges.txt", 1_671_839, "599bab54075088774b1733fde865d5bd747cbcc7a547c5bc12610e874e26f5e3"),
    ExternalFile::direct("vocab.json", 2_776_833, "ca10d7e9fb3ed18575dd1e277a2579c16d108e32f27439684afa0e10b1440910"),
    ExternalFile::direct("tokenizer.json", 7_032_403, "a5d85b6dcc535e6b93115a9ef287e6132fdbf30270da6218194ba742261173c7"),
    ExternalFile::direct("tokenizer_config.json", 10_868, "c2da771801886ad9ae98181793ffd3dfb7f1af30f6f7c6a4e15d7dbba52e2399"),
    ExternalFile::direct("preprocessor_config.json", 390, "27225450ac9c6529872ee1924fcb0962ff5634834f817040f444118116f4e516"),
    ExternalFile::direct("video_preprocessor_config.json", 385, "7768af27c1fafa9cc9011c1dc20067e03f8915e03b63504550e11d5066986d13"),
];

/// Fibo 2.0 Edit Turbo encoder base: configs, tokenizer and processor files (`Qwen/Qwen3-VL-4B-Instruct`); every encoder format reads them from `text_encoder/`.
pub static FIBO2_EDIT_ENCODER_BASE: ExternalModelSpec = ExternalModelSpec {
    id: "fibo2_edit_encoder_base",
    source: FIBO2_EDIT_ENCODER_SOURCE,
    dir: FIBO2_EDIT_ENCODER_DIR,
    layout: DirLayout::Shared,
    files: &FIBO2_EDIT_ENCODER_BASE_FILES,
};

static FIBO2_EDIT_DIT_BF16_FILES: [ExternalFile; 1] = [ExternalFile::direct("diffusion_models/fibo2_edit_turbo_bf16.safetensors", 16_452_934_194, "028f6cf13af75840d7cc7346a5784fe55887c6b9299d173c8271161ba5ccf7d0")];

/// Fibo 2.0 Edit Turbo bf16 DiT, one file (`Comfy-Org/Fibo-2.0`).
pub static FIBO2_EDIT_DIT_BF16: ExternalModelSpec = ExternalModelSpec {
    id: "fibo2_edit_dit_bf16",
    source: FIBO2_EDIT_COMFY_SOURCE,
    dir: FIBO2_EDIT_DIR,
    layout: DirLayout::Shared,
    files: &FIBO2_EDIT_DIT_BF16_FILES,
};

static FIBO2_EDIT_DIT_GGUF_Q8_0_FILES: [ExternalFile; 1] = [ExternalFile::direct("turbo/fibo2_edit_turbo-Q8_0.gguf", 9_354_461_696, "84ce1f2bbe5904d171f7d1a2acbcf2d005d2308cb868afcce54e99827b1ef41d")];

/// Fibo 2.0 Edit Turbo DiT, GGUF `Q8_0` (`vantagewithai/Fibo-2.0-Dev-and-Edit-Turbo-ComfyUI-GGUF`).
pub static FIBO2_EDIT_DIT_GGUF_Q8_0: ExternalModelSpec = ExternalModelSpec {
    id: "fibo2_edit_dit_gguf_q8_0",
    source: FIBO2_EDIT_DIT_GGUF_SOURCE,
    dir: FIBO2_EDIT_DIT_GGUF_DIR,
    layout: DirLayout::Shared,
    files: &FIBO2_EDIT_DIT_GGUF_Q8_0_FILES,
};

static FIBO2_EDIT_DIT_GGUF_Q6_K_FILES: [ExternalFile; 1] = [ExternalFile::direct("turbo/fibo2_edit_turbo-Q6_K.gguf", 7_519_023_616, "0aba4e23162b77636e5beb9ea998ac6407d1837118d291eb585bdcd073854d50")];

/// Fibo 2.0 Edit Turbo DiT, GGUF `Q6_K` (`vantagewithai/Fibo-2.0-Dev-and-Edit-Turbo-ComfyUI-GGUF`).
pub static FIBO2_EDIT_DIT_GGUF_Q6_K: ExternalModelSpec = ExternalModelSpec {
    id: "fibo2_edit_dit_gguf_q6_k",
    source: FIBO2_EDIT_DIT_GGUF_SOURCE,
    dir: FIBO2_EDIT_DIT_GGUF_DIR,
    layout: DirLayout::Shared,
    files: &FIBO2_EDIT_DIT_GGUF_Q6_K_FILES,
};

static FIBO2_EDIT_DIT_GGUF_Q5_K_M_FILES: [ExternalFile; 1] = [ExternalFile::direct("turbo/fibo2_edit_turbo-Q5_K_M.gguf", 7_026_725_376, "63328d71a1938a3a9e5abce7ae29709f64db83afeb4bc8b71aca731f9a65f6f8")];

/// Fibo 2.0 Edit Turbo DiT, GGUF `Q5_K_M` (`vantagewithai/Fibo-2.0-Dev-and-Edit-Turbo-ComfyUI-GGUF`).
pub static FIBO2_EDIT_DIT_GGUF_Q5_K_M: ExternalModelSpec = ExternalModelSpec {
    id: "fibo2_edit_dit_gguf_q5_k_m",
    source: FIBO2_EDIT_DIT_GGUF_SOURCE,
    dir: FIBO2_EDIT_DIT_GGUF_DIR,
    layout: DirLayout::Shared,
    files: &FIBO2_EDIT_DIT_GGUF_Q5_K_M_FILES,
};

static FIBO2_EDIT_DIT_GGUF_Q4_K_M_FILES: [ExternalFile; 1] = [ExternalFile::direct("turbo/fibo2_edit_turbo-Q4_K_M.gguf", 6_234_374_656, "6a283e4b9750109facb2a51559ae27b51e47b523ea685f436673c7be970f993c")];

/// Fibo 2.0 Edit Turbo DiT, GGUF `Q4_K_M` (`vantagewithai/Fibo-2.0-Dev-and-Edit-Turbo-ComfyUI-GGUF`).
pub static FIBO2_EDIT_DIT_GGUF_Q4_K_M: ExternalModelSpec = ExternalModelSpec {
    id: "fibo2_edit_dit_gguf_q4_k_m",
    source: FIBO2_EDIT_DIT_GGUF_SOURCE,
    dir: FIBO2_EDIT_DIT_GGUF_DIR,
    layout: DirLayout::Shared,
    files: &FIBO2_EDIT_DIT_GGUF_Q4_K_M_FILES,
};

static FIBO2_EDIT_ENCODER_BF16_FILES: [ExternalFile; 3] = [
    ExternalFile::direct("model-00001-of-00002.safetensors", 4_967_229_296, "30a01a0556622645a3cce87b655bbbbbc1f170c196099f1b666c93202c3339a9"),
    ExternalFile::direct("model-00002-of-00002.safetensors", 3_908_490_048, "046296a2a387efb43b0c997d5833c789604d168834f6e0d3064bf7bb13d002a6"),
    ExternalFile::direct("model.safetensors.index.json", 64_742, "58a7841d7bff2548dd91577d216274a83cf1b500bc6a534b809d6c1b1707cf2b"),
];

/// Fibo 2.0 Edit Turbo bf16 encoder: shards + index in `text_encoder/` (`Qwen/Qwen3-VL-4B-Instruct`).
pub static FIBO2_EDIT_ENCODER_BF16: ExternalModelSpec = ExternalModelSpec {
    id: "fibo2_edit_encoder_bf16",
    source: FIBO2_EDIT_ENCODER_SOURCE,
    dir: FIBO2_EDIT_ENCODER_DIR,
    layout: DirLayout::Shared,
    files: &FIBO2_EDIT_ENCODER_BF16_FILES,
};

static FIBO2_EDIT_ENCODER_GGUF_Q8_0_FILES: [ExternalFile; 1] = [ExternalFile::direct("Qwen3VL-4B-Instruct-Q8_0.gguf", 4_280_406_144, "054721f478bc5fa6beffb7f38eae575d45298f88cbb8d2f83ef675a727863eb1")];

/// Fibo 2.0 Edit Turbo encoder text half, GGUF `Q8_0` (`Qwen/Qwen3-VL-4B-Instruct-GGUF`); needs [`FIBO2_EDIT_VISION`].
pub static FIBO2_EDIT_ENCODER_GGUF_Q8_0: ExternalModelSpec = ExternalModelSpec {
    id: "fibo2_edit_encoder_gguf_q8_0",
    source: FIBO2_EDIT_ENCODER_GGUF_SOURCE,
    dir: FIBO2_EDIT_ENCODER_GGUF_DIR,
    layout: DirLayout::Shared,
    files: &FIBO2_EDIT_ENCODER_GGUF_Q8_0_FILES,
};

static FIBO2_EDIT_ENCODER_GGUF_Q4_K_M_FILES: [ExternalFile; 1] = [ExternalFile::direct("Qwen3VL-4B-Instruct-Q4_K_M.gguf", 2_497_281_664, "66358cb18bb6b3b1b6675aa412c7a88ef01d228f481184d13668e5201c730a0a")];

/// Fibo 2.0 Edit Turbo encoder text half, GGUF `Q4_K_M` (`Qwen/Qwen3-VL-4B-Instruct-GGUF`); needs [`FIBO2_EDIT_VISION`].
pub static FIBO2_EDIT_ENCODER_GGUF_Q4_K_M: ExternalModelSpec = ExternalModelSpec {
    id: "fibo2_edit_encoder_gguf_q4_k_m",
    source: FIBO2_EDIT_ENCODER_GGUF_SOURCE,
    dir: FIBO2_EDIT_ENCODER_GGUF_DIR,
    layout: DirLayout::Shared,
    files: &FIBO2_EDIT_ENCODER_GGUF_Q4_K_M_FILES,
};

static FIBO2_EDIT_VISION_FILES: [ExternalFile; 1] = [ExternalFile::direct("mmproj-BF16.gguf", 839_326_368, "364ef9a7502b7e9a834b9c013b953670f6ba2550b4a26fc043c317fa484eb53e")];

/// Fibo 2.0 Edit Turbo vision weights of a GGUF encoder (`unsloth/Qwen3-VL-4B-Instruct-GGUF`): both models take every reference through the vision tower, so a text half cannot run an edit alone.
pub static FIBO2_EDIT_VISION: ExternalModelSpec = ExternalModelSpec {
    id: "fibo2_edit_vision",
    source: FIBO2_EDIT_VISION_SOURCE,
    dir: FIBO2_EDIT_ENCODER_GGUF_DIR,
    layout: DirLayout::Shared,
    files: &FIBO2_EDIT_VISION_FILES,
};

/// Every Fibo 2.0 Edit Turbo spec, in catalog order; the parent's `all_specs()` appends it.
pub(super) static FIBO2_EDIT_SPECS: [&ExternalModelSpec; 11] = [
    &FIBO2_EDIT_VAE,
    &FIBO2_EDIT_ENCODER_BASE,
    &FIBO2_EDIT_DIT_BF16,
    &FIBO2_EDIT_DIT_GGUF_Q8_0,
    &FIBO2_EDIT_DIT_GGUF_Q6_K,
    &FIBO2_EDIT_DIT_GGUF_Q5_K_M,
    &FIBO2_EDIT_DIT_GGUF_Q4_K_M,
    &FIBO2_EDIT_ENCODER_BF16,
    &FIBO2_EDIT_ENCODER_GGUF_Q8_0,
    &FIBO2_EDIT_ENCODER_GGUF_Q4_K_M,
    &FIBO2_EDIT_VISION,
];

/// The pinned DOWNLOAD spec holding the DiT in `format` (every format has one).
#[must_use]
pub fn fibo2_edit_dit_spec(format: EditDitFormat) -> &'static ExternalModelSpec {
    match format {
        EditDitFormat::Bf16 => &FIBO2_EDIT_DIT_BF16,
        EditDitFormat::Q80 => &FIBO2_EDIT_DIT_GGUF_Q8_0,
        EditDitFormat::Q6K => &FIBO2_EDIT_DIT_GGUF_Q6_K,
        EditDitFormat::Q5KM => &FIBO2_EDIT_DIT_GGUF_Q5_K_M,
        EditDitFormat::Q4KM => &FIBO2_EDIT_DIT_GGUF_Q4_K_M,
    }
}

/// The pinned DOWNLOAD spec holding the encoder weights in `format` (every format has one; its
/// configs and tokenizer are in [`FIBO2_EDIT_ENCODER_BASE`], the vision file of a GGUF format in
/// [`FIBO2_EDIT_VISION`]).
#[must_use]
pub fn fibo2_edit_encoder_spec(format: EditEncoderFormat) -> &'static ExternalModelSpec {
    match format {
        EditEncoderFormat::Bf16 => &FIBO2_EDIT_ENCODER_BF16,
        EditEncoderFormat::Q80 => &FIBO2_EDIT_ENCODER_GGUF_Q8_0,
        EditEncoderFormat::Q4KM => &FIBO2_EDIT_ENCODER_GGUF_Q4_K_M,
    }
}

/// This model as the parent's shared bundle and role rules see it.
const PACKAGE: EditPackage = EditPackage { vae: &FIBO2_EDIT_VAE, encoder_base: &FIBO2_EDIT_ENCODER_BASE, vision: &FIBO2_EDIT_VISION, dit: fibo2_edit_dit_spec, encoder: fibo2_edit_encoder_spec };

/// The bundle of specs a selection needs installed, in this order: VAE, encoder base, DiT, encoder,
/// and the vision file for a GGUF encoder. Four or five specs.
#[must_use]
pub fn fibo2_edit_package_specs(dit: EditDitFormat, encoder: EditEncoderFormat) -> Vec<&'static ExternalModelSpec> {
    PACKAGE.bundle(dit, encoder)
}

/// Where the DiT weights of `format` live relative to the PACKAGE ROOT, as a `/`-separated path:
/// the weights FILE for every format. A catalog test pins each path to the file of
/// [`fibo2_edit_dit_spec`].
#[must_use]
pub fn fibo2_edit_dit_relative_path(format: EditDitFormat) -> &'static str {
    match format {
        EditDitFormat::Bf16 => "diffusion_models/fibo2_edit_turbo_bf16.safetensors",
        EditDitFormat::Q80 => "transformer_gguf/turbo/fibo2_edit_turbo-Q8_0.gguf",
        EditDitFormat::Q6K => "transformer_gguf/turbo/fibo2_edit_turbo-Q6_K.gguf",
        EditDitFormat::Q5KM => "transformer_gguf/turbo/fibo2_edit_turbo-Q5_K_M.gguf",
        EditDitFormat::Q4KM => "transformer_gguf/turbo/fibo2_edit_turbo-Q4_K_M.gguf",
    }
}

/// Where the encoder of `format` lives relative to the PACKAGE ROOT, as a `/`-separated path: the
/// `text_encoder` FOLDER for bf16 (shards + index), the `.gguf` FILE for a GGUF format.
#[must_use]
pub fn fibo2_edit_encoder_relative_path(format: EditEncoderFormat) -> &'static str {
    match format {
        EditEncoderFormat::Bf16 => "text_encoder",
        EditEncoderFormat::Q80 => "text_encoder_gguf/Qwen3VL-4B-Instruct-Q8_0.gguf",
        EditEncoderFormat::Q4KM => "text_encoder_gguf/Qwen3VL-4B-Instruct-Q4_K_M.gguf",
    }
}

/// The role of the Fibo 2.0 Edit Turbo spec with this `id`; `None` for any other id (another model, or
/// unknown). Searches the typed lookups, so it can never disagree with them.
#[must_use]
pub fn fibo2_edit_spec_role(id: &str) -> Option<EditSpecRole> {
    PACKAGE.role(id)
}
