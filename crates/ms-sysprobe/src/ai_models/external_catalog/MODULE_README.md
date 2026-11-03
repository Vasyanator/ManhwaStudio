# Module: crates/ms-sysprobe/src/ai_models/external_catalog

## Purpose
Submodules of `external_catalog.rs` (the pinned external-model catalog), one per large model
family: FLUX.2 klein 4B / 9B, FLUX.3 klein, Fibo 2.0 Edit Turbo, Qwen Image 2.1 Turbo, FLUX.1 Fill,
the watermark networks, ZITS / ZITS++ and MangaOCR PyTorch. The parent re-exports every public item, so
callers name `ms_sysprobe::ai_models::external_catalog::<item>`.

## Files and submodules
- `flux2_klein.rs`: the FLUX.2 klein statics (13 specs for 4B, 17 for 9B), the lookups from a
  typed engine selection (`ms_config::Flux2Variant` + `Flux2WeightAxis` + `Flux2EncoderSource` +
  `Flux2WeightFormat`) to specs and backend paths, the per-runtime bundle and sd.cpp file map,
  the bf16 transformer layout rule, the spec role reverse lookup, and their tests (validation, totals, path tables, a sparse-file temp
  root for the layout rule). `FLUX2_KLEIN_SPECS` is appended by the parent's `all_specs()`.
- `flux3_klein.rs`: the FLUX.3 klein statics (12 specs), the lookups from a typed selection
  (`ms_config::Flux3DitFormat` + `Flux3EncoderFormat`) to specs and package-relative paths, the
  per-runtime bundle and sd.cpp file map,
  the spec role reverse lookup, and their tests (validation, totals, gated flags, path
  agreement with `ms_config::flux3_klein_dir`, a sparse-file temp root for the adoption
  contract). `FLUX3_KLEIN_SPECS` is appended by the parent's `all_specs()`.

- `fibo2_edit.rs`, `qwen_image21.rs`: the 11 statics of each model, the lookups from
  `ms_config::EditDitFormat` + `EditEncoderFormat` to specs and package-relative paths. The bundle
  and role rule they share is `EditPackage` in the parent, with `EditSpecRole`. Their tests are one
  table in `edit_package_tests.rs`, plus the seed proof of Fibo's files.
- `flux1_fill.rs`: the FLUX.1 Fill statics (components + 9 GGUF quants), the lookups from
  `ms_config::Flux1FillQuant` to specs, the bundle, the role reverse lookup and their tests.
- `watermark.rs`: `WatermarkModel`, the three checkpoint statics (Google Drive; their sizes come
  from `modules/ai_backend/watermark/checkpoint_sizes.json`, shared with the backend's run gate),
  the code specs built from `modules/ai_backend/watermark/code_manifest.json`, the lookups and their
  tests.
- `zits.rs`: the four ZITS checkpoint statics (Google Drive), the ZITS++ spec (a third-party HF
  conversion), `ZitsSpecRole` + `zits_spec_role`, `zits_bundle` (download order, the FTR last), the
  ZITS++ file names, and their tests (validation, totals, `ms_config` agreement, adoption).
- `manga_ocr.rs`: `MANGA_OCR_BASE_TORCH`, the model of the `base_torch` OCR choice.

## Contracts and invariants
- FLUX.1 Fill layout: every spec is `DirLayout::Shared`; the quants in
  `<side_models>/FLUX.1-Fill-dev-GGUF/` (`ms_config::flux_fill_dir`), the components in its
  `components/` (`ms_config::flux_fill_components_dir`) at their repository paths, exactly what
  the backend's former download wrote. A bundle is components + one quant.
- Watermark: `code_manifest.json` is the ONE owner of the code pins and is read by both sides
  (`include_str!` here, the loader's load-time hash check there), because that code is executed. A
  `static` cannot hold what is parsed at runtime, so the code specs are `OnceLock` + leaked
  strings, built once, and `registry::all_models` builds the watermark row the same way. A
  malformed manifest fails a test; at runtime it logs an error and `watermark_code_spec` is `None`,
  never a panic. Layout: `WatermarkRemoval/<id>/<checkpoint>` and, for the code,
  `WatermarkRemoval/<id>/src/<upstream path>` (spec dir `<id>/src`, since a remote path equals the
  catalog path; hence SLBR's doubled `src/src/`).
- ZITS: four single-file Drive specs share `<side_models>/ZITS/` (`DirLayout::Shared`, since a
  Drive spec carries one file); ZITS++ is one `Exclusive` HF spec in `<side_models>/ZITS_PP/`
  (`last.safetensors` + `best_lsm_hawp.safetensors`). The backend gets the absolute file paths;
  nothing here names a YAML or a 256 model.
- A Drive checkpoint is one direct file (`validate_spec`); it fetches no token and goes through
  `ms_download::RejectHtml` (`external.rs`).
- Layout: every spec is `DirLayout::Shared` under `<side_models>/<Flux2Variant::dir_name()>`:
  the package root holds the base part and the bf16 files at exactly the paths the backend's
  former download wrote (`transformer/`, `text_encoder/`, for 9B also
  `flux-2-klein-9b.safetensors`); GGUF quants sit in `transformer_gguf/`, `text_encoder_gguf/`
  and (9B) `text_encoder_uncensored_gguf/`, one file per spec; the 9B uncensored F16 encoder
  sits in `text_encoder_uncensored/` (weights + two configs, no tokenizer: the base's official
  `tokenizer/` is used). Unmarked files there are adopted by hash.
- Offers come from `ms_config` (`Flux2WeightFormat::offered_for(variant, axis, source)`,
  `Flux2EncoderSource::offered_for(variant)`); `flux2_klein_spec` returns `Some` exactly for an
  offered combination (catalog test), and the transformer ignores `source`.
- 9B bf16 transformer: the download target is the BFL single file
  (`flux2_klein_9b_transformer_bf16`). `flux2_klein_9b_transformer_bf16_diffusers` (the legacy
  `transformer/` shards) is ADOPT-ONLY: `flux2_klein_spec` never returns it; it enters a bundle
  / path only through `Flux2TransformerLayout::LegacyDiffusers`, which only
  `flux2_klein_transformer_layout` decides (stat-only, worker thread): `Primary` if the single
  file reads `Installed`; else `LegacyDiffusers` if the legacy spec reads `Installed` or is
  present unmarked; else `Primary`. 4B has no legacy spec and is always `Primary`.
- Bundles (`flux2_klein_package_specs`): base, then — 9B with the STOCK encoder source only —
  `flux2_klein_9b_text_encoder_config` (`text_encoder/config.json` + `generation_config.json`,
  needed by the stock bf16 and GGUF encoder alike), then transformer, then encoder. The 9B base
  holds no encoder configs, so an uncensored-only 9B install (release 325 wrote no stock
  configs) adopts its base without a gated download. The 4B base keeps its encoder configs
  (an ungated repository, no uncensored source, and existing 4B markers stay valid: a changed
  file list would read as a marker of another identity, which is never adopted).
- A marker identity includes the spec's file list: changing a spec's files turns its existing
  marker into "another identity" (`Missing`, not adoptable); the next Download keeps every
  matching file by hash and transfers nothing for them.
- Gated: the BFL 9B and the uncensored-encoder repositories (`gated: true`); every other FLUX.2
  source is public. The access preflight itself is `ai_models::hf_access` + `external.rs`.
- The 4B and 9B bases pin byte-identical tokenizer, scheduler, VAE and `model_index.json`
  (test); the backend's package fallback relies on it.
- `flux2_klein_spec_role` searches the typed lookups (never a second table), so it cannot
  disagree with them; a transformer role always carries `source: Stock`.
- 4B object-removal LoRA (`FLUX2_KLEIN_4B_OBJECT_REMOVE_LORA`, `fal/flux-2-klein-4B-object-remove-lora`):
  an optional add-on, not a package component: one `Shared` file in
  `FLUX.2-klein-4B/object_remove_lora/` at its upstream name, in no `flux2_klein_package_specs*`
  bundle (downloaded as its own one-spec bundle), no `Flux2SpecRole` (`flux2_klein_spec_role` is
  `None`; callers name the constant). Both runtimes are sent
  `flux2_klein_4b_object_remove_lora_path`. 4B only; the repository's
  `flux-object-remove-lora.safetensors` is truncated upstream and never pinned.

- FLUX.3 layout: every spec is `DirLayout::Shared` under `<side_models>/FLUX.3-image-klein`
  (= `ms_config::flux3_klein_dir`), at exactly the repository paths the backend's former
  download wrote, so an existing install is adopted by hash. `flux3_klein_base` holds
  `ae.safetensors` and the `text_encoder/` licence, configs, tokenizer and preprocessor files (no
  README): exactly what the released downloader fetched for EVERY format. The root
  `config.json` is its own spec, `flux3_klein_dit_config` (read by the bf16 AND the GGUF DiT;
  one owner per file, test), because that downloader fetched it only for bf16 — in the base it
  would keep an old fp8r / nvfp4 install from adopting (regression test). DiT: `flux3_klein_dit_bf16` (root `model.safetensors` + `manifest.json`),
  `flux3_klein_dit_{fp8r,nvfp4}` (`variants/<format>/`), `flux3_klein_dit_gguf_<quant>` in
  `transformer_gguf/` (unsloth). Encoder: `flux3_klein_text_encoder_bf16` (shards + index in
  `text_encoder/`), `flux3_klein_text_encoder_gguf_{q8_0,q4_k_m}` in `text_encoder_gguf/`
  (official `Qwen/Qwen3-VL-4B-Instruct-GGUF`, text-only).
- FLUX.3 bundles (`flux3_klein_package_specs`): base, the root DiT config when the DiT reads
  it (`flux3_klein_dit_reads_root_config`: bf16 and GGUF), DiT, encoder. Paths
  (`flux3_klein_dit_relative_path`, `flux3_klein_encoder_relative_path`) are relative to the
  PACKAGE ROOT, so manual mode joins them onto the user's root; a test pins
  `flux3_klein_dir().join(rel)` to the spec's file (or, for the bf16 encoder, the folder
  holding every file of the spec).
- FLUX.3 gated: only the BFL repository (base, native DiTs, bf16 encoder); both GGUF
  repositories are public.

- Fibo and Qwen layout: every spec is `DirLayout::Shared`, ungated, a local path equals the remote
  path under `spec.dir`, and the tree is exactly what `dev-docs/fibo_qwen_image/download_test_files.sh`
  writes under `<side_models>/{Fibo-2.0-Edit-Turbo,Qwen-Image-2.1-Turbo}` (`ms_config::fibo2_edit_dir`,
  `qwen_image21_dir`), so that test install is adopted by hash: root: `vae/`, `diffusion_models/`;
  `text_encoder/`: the base and the bf16 shards + index; `transformer_gguf/` (Fibo keeps the
  repository's `turbo/` there); `text_encoder_gguf/`: the encoder quants and `mmproj-BF16.gguf`.
- Fibo and Qwen bundles (`*_package_specs`): VAE, encoder base, DiT, encoder, plus the vision file
  for a GGUF encoder: both models take every reference through the vision tower, so a text half
  cannot run an edit alone and a missing vision file is never a text-only encode.
- Fibo's VAE, encoder base, shards and encoder quants are FLUX.3's bytes (test
  `fibo_shares_its_vae_and_encoder_with_flux3`), taken from public repositories, so `ai_models::seed`
  links them from a FLUX.3 install and no Hugging Face token is needed. Directories, markers and
  leaves stay separate. No `int8_convrot` file anywhere: the backend cannot read that format.
- Qwen Image's encoder is the official Qwen3-VL-8B (4.57-form config, a processor that loads on the
  pinned stack), not Turbo's single file. It shares no weights with FLUX.2 klein 9B's Qwen3-8B: equal
  names and shapes, different bytes. Nothing of it seeds, and only the Turbo DiT is pinned.

- Runtimes (`ms_config::ImageEditRuntime`, FLUX only): `*_package_specs_for(PyTorch, ..)` is exactly the
  PyTorch bundle above. `*_package_specs_for(SdCpp, ..)` is base (it holds the VAE) + DiT +
  encoder, never a JSON-config-only spec (sd.cpp reads tensors only). `*_sdcpp_paths` returns
  `SdCppComponentPaths { diffusion, vae, llm }`, each a FILE pinned by that bundle (test), or
  `None` for a format not offered (FLUX.2: `offered_for`; FLUX.3: `offered_on(SdCpp)`, no
  fp8r / nvfp4). FLUX.2 joins onto `side_models`, FLUX.3 onto the package root (manual mode).
- sd.cpp file rule (measured on release `master-1017-be48649`): the diffusers `transformer/`
  does NOT load there, so a bf16 FLUX.2 transformer is always the BFL single file:
  `flux2_klein_4b_transformer_bf16_single` (`flux-2-klein-4b.safetensors`, sd.cpp-only, never
  a `flux2_klein_spec` answer, role `SingleFileTransformer`; same weights as the diffusers file,
  so a user with both runtimes stores them twice) and, for 9B, the primary
  `flux-2-klein-9b.safetensors` (whatever the layout). VAE: `vae/diffusion_pytorch_model.safetensors`
  / FLUX.3 `ae.safetensors`; encoder: the bf16 shard index `model.safetensors.index.json`, the
  uncensored `model.safetensors`, or the GGUF file. Pairing DiT <-> encoder width is not checked
  here (the sd.cpp layer's job: a mismatch aborts the sd.cpp process).

## Editing map
- New Fibo or Qwen format: `ms_config::edit_weight_format` first, then the statics, the exhaustive
  `*_dit_spec` / `*_encoder_spec` / `*_relative_path` matches, `*_SPECS` in both files, the totals in
  `edit_package_tests.rs` and `tools/model_pins/sources.json`.
- New weight format / encoder source / variant: `ms_config::flux2_weight_format` first, then
  the statics and the exhaustive `flux2_klein_4b_weights_spec` / `flux2_klein_9b_weights_spec`
  matches, `FLUX2_KLEIN_SPECS`, the per-spec totals test and `tools/model_pins/sources.json`.
- Where a component is sent to the backend: `flux2_klein_weights_path` +
  `unquantized_component_path`; to sd.cpp: `flux2_klein_sdcpp_paths` /
  `flux3_klein_sdcpp_paths` (and the `*_package_specs_for` `SdCpp` arm when the file set changes).
- Which bf16 transformer layout an install uses: `flux2_klein_transformer_layout`.
- New FLUX.3 klein DiT or encoder format: `ms_config::flux3_weight_format` first, then the
  static, the exhaustive `flux3_klein_dit_spec` / `flux3_klein_encoder_spec` and
  `*_relative_path` / `flux3_klein_dit_reads_root_config` matches, `FLUX3_KLEIN_SPECS`, the totals test and
  `tools/model_pins/sources.json`.
