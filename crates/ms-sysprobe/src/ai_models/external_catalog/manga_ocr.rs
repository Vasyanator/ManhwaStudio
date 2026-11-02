/*
File: crates/ms-sysprobe/src/ai_models/external_catalog/manga_ocr.rs

Purpose:
The MangaOCR PyTorch part of the pinned external catalog: `kha-white/manga-ocr-base`, the model
behind the `base_torch` OCR choice. The parent `external_catalog.rs` re-exports its public item.
The two ONNX exports are main-repository entries (`registry::MANGA_OCR_*_ONNX`), not pinned here.

Key items:
- `MANGA_OCR_BASE_TORCH`: the spec.

Notes:
- The allowlist is exactly what `modules/ai_backend/ocr/manga.py` needs from a local directory:
  `ViTImageProcessor.from_pretrained` reads `preprocessor_config.json`, `AutoTokenizer` the
  tokenizer config, special tokens map and `vocab.txt` (`BertJapaneseTokenizer`), and
  `MangaOcrModel.from_pretrained` `config.json` + `pytorch_model.bin` (the repository has no
  safetensors). Measured against transformers 4.57.1 with `local_files_only=True` over a directory
  of exactly these files: no `generation_config.json` is needed.
- Pins: `tools/model_pins/compute_pins.py` (`sha_from_tree`).
*/

use crate::ai_models::external::{DirLayout, ExternalFile, ExternalModelSpec, ExternalSource};

static MANGA_OCR_BASE_TORCH_FILES: [ExternalFile; 6] = [
    ExternalFile::direct("config.json", 77_546, "8c0e395de8fa699daaac21aee33a4ba9bd1309cfbff03147813d2a025f39f349"),
    ExternalFile::direct("preprocessor_config.json", 228, "af4eb4d79cf61b47010fc0bc9352ee967579c417423b4917188d809b7e048948"),
    ExternalFile::direct("pytorch_model.bin", 444_135_475, "c63e0bb5b3ff798c5991de18a8e0956c7ee6d1563aca6729029815eda6f5c2eb"),
    ExternalFile::direct("special_tokens_map.json", 112, "303df45a03609e4ead04bc3dc1536d0ab19b5358db685b6f3da123d05ec200e3"),
    ExternalFile::direct("tokenizer_config.json", 486, "d775ad1deac162dc56b84e9b8638f95ed8a1f263d0f56f4f40834e26e205e266"),
    ExternalFile::direct("vocab.txt", 24_072, "344fbb6b8bf18c57839e924e2c9365434697e0227fac00b88bb4899b78aa594d"),
];

/// The MangaOCR PyTorch weights and tokenizer (`kha-white/manga-ocr-base`, about 444 MB) in
/// `<side_models>/MangaOCR-torch/base` (`ms_config::manga_ocr_torch_dir`).
pub static MANGA_OCR_BASE_TORCH: ExternalModelSpec = ExternalModelSpec {
    id: "manga_base_torch",
    source: ExternalSource::HuggingFace { repo_id: "kha-white/manga-ocr-base", revision: "aa6573bd10b0d446cbf622e29c3e084914df9741", gated: false },
    dir: "MangaOCR-torch/base",
    layout: DirLayout::Exclusive,
    files: &MANGA_OCR_BASE_TORCH_FILES,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_models::external::validate_spec;

    #[test]
    fn the_spec_validates_with_its_pinned_total() {
        assert!(validate_spec(&MANGA_OCR_BASE_TORCH).is_ok());
        assert_eq!(MANGA_OCR_BASE_TORCH.total_bytes(), 444_237_919);
        assert_eq!(MANGA_OCR_BASE_TORCH.gated_repo(), None);
    }

    #[test]
    fn the_directory_agrees_with_ms_config() {
        assert_eq!(MANGA_OCR_BASE_TORCH.local_dir(&ms_config::side_models_dir()), ms_config::manga_ocr_torch_dir());
    }

    #[test]
    fn the_allowlist_is_the_loader_set() {
        let mut paths = MANGA_OCR_BASE_TORCH.files.iter().map(|file| file.path).collect::<Vec<_>>();
        paths.sort_unstable();
        assert_eq!(paths, ["config.json", "preprocessor_config.json", "pytorch_model.bin", "special_tokens_map.json", "tokenizer_config.json", "vocab.txt"]);
    }
}
