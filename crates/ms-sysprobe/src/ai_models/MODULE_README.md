# Module: crates/ms-sysprobe/src/ai_models

## Purpose
Submodules of `ai_models.rs`. Mostly EXTERNAL models: third-party models the application
downloads itself, pinned by commit (Hugging Face) or by exact size + sha256 (plain HTTPS), as
opposed to the unpinned app-managed `Vasyanator2/ManhwaStudio_AI_Models` tree that
`ai_models.rs` resolves. Today: Baberu OCR, the PaddleOCR-VL variants, EasyOCR (14 scripts,
GitHub release zips), Surya detection + recognition (the Surya model host), the SDXL
diffusers configs, the curated SDXL inpainting model and the FLUX.2 klein 4B and 9B packages
(BFL bf16 files + unsloth GGUF transformer and Qwen3 encoder quants; for 4B also fal's
object-removal LoRA; for 9B also the gated
uncensored encoder with its GGUF quants, and the stock encoder's configs as their own spec)
and the FLUX.3 klein package (gated BFL base + native DiTs + bf16 Qwen3-VL encoder, unsloth
GGUF DiT quants, official Qwen GGUF encoder quants), Fibo 2.0 Edit Turbo and Qwen Image 2.1 Turbo
(bf16 and GGUF DiT, Qwen3-VL encoder with its vision file), FLUX.1 Fill (GGUF quants + the diffusers
components of `ostris/Flex.1-alpha`), the three watermark-removal networks (checkpoints on Google
Drive, upstream code at pinned GitHub commits), ZITS (the authors' four checkpoints on Google
Drive) and ZITS++ (a third-party HF safetensors conversion) and MangaOCR PyTorch. The Python backend never
downloads these; it receives the resolved directory or file paths from Rust and loads offline. Plus
`hf_url.rs`, the URLs BOTH downloaders use (the HTTP stream they share is the `ms-download`
crate), `registry.rs`, the tree of every model of both families together with the main-repository
file tables, `store_revision.rs`, the signal that the files on disk changed, and the two stores
that are not file lists of a catalog: `reline.rs` (a third party's live model list) and `waifu2x.rs`
(a pinned native package under `<data_dir>/waifu2x`).

## Architecture
- `external_catalog.rs` is DATA: one `ExternalModelSpec` per model (`ExternalSource`:
  `HuggingFace { repo_id, revision, gated }`, `Url { base_url }` or `GoogleDrive { file_id }`
  (one file, tokenless, URL rule `external::google_drive_url`, the fetcher wrapped in
  `ms_download::RejectHtml` so Drive's HTML quota page fails permanently; the marker records the
  URL in its `url` field); file allowlist with exact size +
  sha256; target directory relative to `side_models`; `DirLayout`), the typed
  `PaddleVlVariant` selector, the Baberu layout helper `baberu_files`, the FLUX.2 klein
  lookups and `all_specs()`.
- FLUX.2 klein (`external_catalog/flux2_klein.rs`, re-exported by `external_catalog`; detail in
  `external_catalog/MODULE_README.md`): 13 `Shared` specs for 4B and 17 for 9B under
  `<side_models>/<Flux2Variant::dir_name()>/` (base, bf16 component(s), GGUF quants per
  `ms_config::Flux2WeightFormat`; 4B adds the optional object-removal LoRA, in no bundle; 9B adds the gated uncensored encoder source, an ADOPT-ONLY
  legacy diffusers transformer and the stock encoder's configs, bundled for the stock source
  only). The bf16 paths are the ones the backend's former download
  wrote, so existing installs are adopted. Lookups: `flux2_klein_spec(variant, axis, source,
  format)` (download target), `flux2_klein_package_specs` (bundle), `flux2_klein_weights_path`
  (backend path), `flux2_klein_transformer_layout` (the one bf16 layout rule),
  `flux2_klein_spec_role` (id -> typed role). The format and source lists are `ms_config`'s
  (`Flux2WeightFormat::offered_for`, `Flux2EncoderSource::offered_for`), never repeated here.
- FLUX.3 klein (`external_catalog/flux3_klein.rs`, re-exported likewise): 12 `Shared` specs
  under `<side_models>/FLUX.3-image-klein/` (= `ms_config::flux3_klein_dir`) at the repository
  paths the backend's former download wrote, so existing installs are adopted. Lookups:
  `flux3_klein_dit_spec` / `flux3_klein_encoder_spec` (download targets),
  `flux3_klein_package_specs` (base + root DiT config for bf16 / GGUF + DiT + encoder), `flux3_klein_dit_relative_path` /
  `flux3_klein_encoder_relative_path` (package-root-relative component paths, valid for a
  manual root too), `flux3_klein_spec_role`. The format lists are `ms_config`'s
  (`Flux3DitFormat`, `Flux3EncoderFormat`).
- Fibo 2.0 Edit Turbo, Qwen Image 2.1 Turbo (`external_catalog/fibo2_edit.rs`, `qwen_image21.rs`,
  re-exported likewise): 11 `Shared` specs each under `ms_config::fibo2_edit_dir` / `qwen_image21_dir`
  at the layout of the test install, so it is adopted by hash. Lookups: `*_dit_spec`,
  `*_encoder_spec`, `*_package_specs` (a GGUF encoder brings the vision file),
  `*_dit_relative_path`, `*_encoder_relative_path`, `*_VISION_PATH`, `*_spec_role`. The format list
  is `ms_config`'s (`EditDitFormat`, `EditEncoderFormat`).
- FLUX.1 Fill, watermark, MangaOCR PyTorch (`external_catalog/flux1_fill.rs`, `watermark.rs`,
  `manga_ocr.rs`, detail in `external_catalog/MODULE_README.md`): the first two keep the layouts
  the backend's former downloads wrote, so existing files are adopted by hash. The quant list is
  `ms_config::Flux1FillQuant`; the watermark code pins are `code_manifest.json`, shared with the
  backend.
- `easyocr.rs` is the ONE owner of EasyOCR decisions: `normalize_easyocr_langs` (raw setting
  -> canonical codes sent to the backend), `easyocr_script_for` (mirror of easyocr 1.7.2
  `Reader.__init__`), `EasyOcrScript`, `easyocr_spec`. Every script spec lives in the ONE
  `Shared` directory `EasyOCR/` (detector `craft_mlt_25k.pth` once + every recognizer, as
  easyocr reads both from one `model_storage_directory`); files are `ZipMember`s of the
  release zips. Its tests compare the tables with `crates/ms-sysprobe/fixtures/easyocr_scripts.json`
  (generated from the installed library, choice cases verified against the real `Reader`).
- `external.rs` is the PINNED downloader: the stat-only probes (`external_model_status`,
  `installed_dir`, `unmarked_files_present`), the adoption of files present without a marker
  (`adopt_external_model`) and the blocking downloader (`download_external_model`), whose core
  (`download_with`) takes an injected `RangeFetcher` and `RetryPolicy` (with an injected
  backoff sleep), so tests run without network and without real waiting. It owns the
  staging layout, markers and the zip-member flow; one file is fetched and published by
  `ms_download::fetch_verified`, a member extracted by `ms_download::unpack::zip_member_atomic`,
  the per-spec busy guard is `ms_download::busy::BusyGuard`.
- `hf_url.rs` (native-only): `hf_resolve_url` (endpoint from `HF_ENDPOINT`, default
  `https://huggingface.co`, every path segment percent-encoded; no `hf_hub` and no home
  directory, which Android app processes lack), `hf_auth_check_url`
  (`{endpoint}/api/models/{repo}/auth-check`) and `url_source_file_url` (same encoding under
  a `Url` source's base).
- `hf_access.rs`: the ONE owner of gated Hugging Face access. `HfAccess` (`Granted`,
  `NoToken`, `TokenRejected`, `TermsNotAccepted`, `RepoNotFound`, `Unreachable { detail }`),
  `HfAccess::refuses_download` (which answers stop a download up front: the four definite
  refusals, never `Unreachable`), `hf_repo_access(repo_id, cancel)` (the auth-check probe with
  the cached token and the caller's cancel flag, 2 short retries, one INFO log line; worker
  threads only; wasm -> `Unreachable`), its testable core
  `hf_repo_access_with` and `access_from_status` (200 granted; 401 -> no token / token
  rejected by whether a token was sent; 403 -> terms not accepted; 404 -> no repository),
  which the downloader also applies to a 401 / 403 met during a transfer.
- `registry.rs` is the model tree: `ModelEntry` (`ModelType`, product name) -> `PartEntry` ->
  `LeafEntry`, a leaf being the unit of download, verification and deletion. `Artifact` says
  what a leaf is: a pinned spec (its leaf id IS the spec id) or a `MainRepoEntry` (same rule).
  The file tables of the unpinned main repository live ONLY here; `ai_models.rs` reads them
  (`ensure_main_repo_entry`, wrapped by every `ensure_*`). `MainRepoEntry::requires` names the
  entries a run also needs: an ensure fetches them first, in one call, so the shared Paddle
  detector and the LaMa config are listed once. `lama_v2_config` is reachable only that way, it
  has no leaf. A model row may carry localized notes (Fibo and Qwen Image: their licence, Fibo also
  the files it shares with FLUX.3). `ModelRuntime` is the registry's own runtime enum: `ms-local-ai` sits above this
  crate and owns the mapping (`model_runtime_platform_feature`,
  `model_runtime_availability`). Pure data; the tree holds no filesystem or network access. Its
  one runtime-built row is `watermark_removal` (the code specs come from a parsed manifest, so a
  `static` cannot name them): read the tree through `all_models()`, never `MODELS`. That row's
  `name` is an English fallback; `ms_model_store::display::model_display_name` localizes it.
- `ai_models.rs` adds the stat-only main-repository view (worker threads only):
  `main_repo_status` (`Present` = own and required files present; `Partial` needs some of the
  entry's OWN bytes on disk, so a shared detector alone leaves every recognizer `Missing`) and
  `main_repo_on_disk_bytes` (own files + `.part` + `.verified.json`, never the `requires`).
  `main_repo_manifest_size` reads the generated listing `main_repo_manifest.json`
  (`path -> bytes`, embedded; an estimate, the repository is unpinned).
- `external_model_disk_facts` (`ExternalDiskFacts`) is the same measure split by file, with whether
  a download of this identity started; `ExternalModelSpec::shares_file_with` is the pure "a sibling
  of this `Shared` directory lists this path too". Together they let a view show a script that
  only sees a sibling's shared file as not downloaded, and count that file once.
- `external_model_on_disk_bytes`: published files at their exact `file.size` plus staged bytes;
  never `total_bytes()`, which is network bytes. A file shared by several specs counts for each.
- `store_revision.rs`: one process-wide `AtomicU64` (`current`, `bump`), bumped after every
  download, verify, adoption, main-repository publish, Reline or waifu2x install and delete.
- Delete: `delete_external_models` (`external.rs`) and `delete_main_repo_entry` (`ai_models.rs`);
  `set_before_delete_hook` registers the one function that releases loaded models first.
  `disk_usage.rs` measures the real roots and owns the stale Python leftovers.
- `reline.rs` (native only): `fetch_catalog` (one capped small fetch, `CatalogUnavailable` when it
  fails), `installed_models` / `find_installed` (stat-only, so a UI works offline), `download_model`
  (`Expected::Announced` into `.staging/<lowercase stem>/`, bound to its source; a `.tar.xz` / `.txz` is listed, its first
  checkpoint member staged and renamed to `<stem><suffix>`), `merge_rows` (catalog + installed as one
  list: launcher and Settings pane both read it), `find_catalog_entry`, `entry_from_url`,
  `model_runs_code_on_load` + `RelineRow::runs_code_on_load` (the one owner of "this file can run
  code when loaded"), `delete_model`. Rule of the Reline root:
  a model is a checkpoint file directly in it.
- `waifu2x.rs` + `waifu2x/install.rs`: the pin table, `probe` (every target), and on native builds
  `install` (fetch, unpack through `.staging/`, rename to `gen-<sha256 prefix>/`, atomic `active`
  switch, older generations last) and `delete`. Every `install` first removes the pre-generation
  leftovers of the root (`Lin.zip`, `Win.zip`, `temp_images`, exact names, never through a link),
  adopting this platform's archive into `.download/` when it hashes to the pin.
  `ms-launcher` keeps the controller and `libloading`.
- The external modules read no config: callers pass the root (`ms_config::side_models_dir()`, the
  Reline root, `<data_dir>/waifu2x`).
- Threading: none of it may run on the GUI thread; the OCR download controller in
  `ms-model-store` owns the worker and polls the progress it is given.

Download flow for one spec (`<side_models>/<spec.dir>`; marker and staging per `DirLayout`:
`Exclusive` = `.ms_model_complete.json` + `.download/`, `Shared` =
`.ms_model_complete.<id>.json` + `.download/<id>/`):
1. validate the spec; take the process-wide per-spec busy guard (`Busy` for a second call);
   for a `gated` Hugging Face spec (`ExternalModelSpec::gated_repo`) with any file neither at
   its exact size nor reusable (`seed::nothing_to_fetch`, stat only), run the access probe once with the download's cancel flag — a
   definite refusal (`HfAccess::refuses_download`) ends here with `AccessDenied`, nothing on
   disk touched; `Unreachable` proceeds (the transfer retries and maps a real 401 / 403);
2. move the completion marker into `<staging>/previous_marker.json` (no reader sees
   "installed" while files change; the old file list survives a cancel);
3. discard staged parts that belong to a different spec identity (its file paths are merged
   into `abandoned_files.json` first, because that interrupted download may already have
   published some files), write `in_progress.json`;
4. per `Direct` file: when it is absent at its target and a catalog twin is on disk, seed it
   (`seed.rs`: hard link, or a cancellable copy; a failure is logged and changes nothing);
   then `fetch_verified` with the pin — keep an existing file of exact size whose sha256 matches; otherwise resume `<staging>/<path>.part` (prefix rehashed, bound to
   the server's object identity), retrying transient failures; verify size, then sha256;
   fsync; replace-rename into place. Per `ZipMember` file, under the waiting busy id
   `external-member:<final path>` (specs sharing the file serialize): keep a published file
   that hashes to its pin; otherwise `fetch_verified` the archive (size + sha256 pin) into
   `<staging>/<archive>`, `zip_member_atomic` the member onto its path (size + sha256 pin),
   delete the archive;
5. `Exclusive` only: delete files the previous marker or the abandoned list names and this
   spec does not; write the completion marker (`ms_atomic_file`: hidden sibling temp + fsync +
   rename; the staging records use the same writer); remove the staging
   directory (and an empty shared `.download/`; a failure here is only a logged warning: the
   model is installed).

Transient-failure retry (`RetryPolicy::standard`, implemented once in `ms_download::resumable` and
used by both downloaders): connect / DNS / I/O transport errors
(timeouts, resets), any error while reading a body, a body that ends before the pinned size
(ureq reports both a short Content-Length body and a cut chunked body as an
`UnexpectedEof` read error; a clean early EOF is caught by the size check — all land here), and HTTP 408 / 429 / 5xx are retried up to 5 times in a row, waiting
2, 4, 8, 16, 30 s (a delta-seconds `Retry-After` is honoured up to 60 s). Each retry resumes
the `.part` with `Range` from its staged length; the counter resets whenever an attempt
staged new bytes. The wait sleeps in 100 ms slices, polls cancel between them and reports
`ExternalDownloadPhase::Retrying` once per second. Every retry is a `log_warn` with id, file,
offset, attempt, delay and error. Everything else is permanent and ends the download at once.

## Files and submodules
- `external.rs`: spec/source/layout/origin/status/progress/error types, probe, pinned
  downloader, the repair path `verify_external_model` (hash every file, delete
  mismatching ones plus the markers of every spec listing them), adoption
  (`unmarked_files_present` + `adopt_external_model`) and delete. Edit for staging layout,
  marker format, zip-member flow, verification, adoption, tombstone or the shared-file refcount.
- `easyocr.rs` + `easyocr/tests.rs`: EasyOCR language rule, scripts and specs; tests against
  the fixture.
- `hf_url.rs`: resolve / `Url`-source URLs and their tests (encoding, endpoint override).
  Edit for the URL shape or the `HF_ENDPOINT` rule.
- `hf_access.rs`: `HfAccess`, the auth-check probe and the status rule, with tests over
  `ms_download::test_support::ScriptedFetcher` (no network) including the token-redaction
  and token-destination checks.
- `main_repo_tests.rs`: tests of the main-repository downloader
  `ai_models::ensure_files_with` over `ms_download::test_support::ScriptedFetcher` (publish,
  resume, failure, progress thinning, cancel mid-transfer / mid-backoff / while waiting for
  another download of the same file, identity-bound resume, announced LFS sha256), of the
  pinned LaMa-MPE path `ensure_pinned_file_with` (repair, keep-by-hash, verified marker), the
  exact ordered URL list of every public `ensure_*` (through the fetcher seam
  `main_repo_fetcher`, whose test twin lives here) and `main_repo_status`.
- `registry.rs` + `registry/main_repo_coverage_tests.rs`: the tree and the main-repository
  file tables; the tests hold it against `all_specs()`, the FLUX bundle lookups and the embedded
  listing. Edit to add a leaf, change a main-repository file list or a leaf's runtimes.
- `main_repo_manifest.json`: generated listing of main-repository sizes
  (`tools/model_pins` `hf_tree_sizes`, command in its `MODULE_README.md`). Never edited by hand;
  regenerated whenever the main repository changes. A test keeps it equal to the registry's files.
- `reline.rs` + `reline/tests.rs`: catalog parse, file-name rules, download, tar.xz, scan, delete.
  Edit when the catalog's shape or the host changes. The tests hold inline tar.xz fixtures.
- `waifu2x.rs` + `waifu2x/install.rs` + `waifu2x/tests.rs`: the package. Edit `PLATFORM_PACKAGE` to
  move a pin; a new pin is a new generation folder. `legacy_install_present` tells the unversioned
  layout of older builds, which `probe` rightly calls unavailable, from an unfinished install.
- `disk_usage.rs`: `scan` over the roots (each physical file once, `PhysicalFileId`: device + inode
  on unix, volume serial + file index on Windows, so a hard link counts once there too; links
  followed to measure, after the real trees, so `linked_outside_bytes` is what lies outside every
  root; a linked file IS counted, once however many links, chains or linked directories reach it;
  directories dedupe the same way, which ends cycles), `LEGACY_LEFTOVER_GLOBS` (the one list of what the former Python downloader leaves),
  `remove_leftovers`. Edit when a leftover name changes. A leftover is never reported through a
  link, and no delete goes through one.
- `seed.rs` + `seed/tests.rs`: seed by pin, the stat-only `reusable_bytes` and `nothing_to_fetch`.
  Edit for what may stand in for a file. Its tests prove the twin's bytes and inode survive.
- `store_revision.rs`: the revision counter. Edit never for a new caller: call `bump` after a
  change of the files.
- `external/tests.rs`: downloader tests over an in-memory fetcher in a self-removing temp
  dir (including hand-built STORED zips for the member flow, shared directories and the
  legacy marker bytes), plus one opt-in `#[ignore]` real download (`MS_TEST_EXTERNAL_DOWNLOAD=1`).
- `external_catalog.rs`: the pinned specs, `PaddleVlVariant`, `all_specs()`. Edit to add a
  model or move a pin.
- `external_catalog/flux2_klein.rs`: the FLUX.2 klein 4B / 9B specs, lookups and their tests
  (see `external_catalog/MODULE_README.md`).
- `external_catalog/fibo2_edit.rs`, `qwen_image21.rs`, `edit_package_tests.rs`: Fibo and Qwen Image
  (same readme).
- `external_catalog/flux1_fill.rs`, `watermark.rs`, `zits.rs`, `manga_ocr.rs`: FLUX.1 Fill, the
  watermark networks, ZITS / ZITS++ and MangaOCR PyTorch (same document).
- `external_catalog/flux3_klein.rs`: the FLUX.3 klein specs, lookups and their tests (same
  readme).

## Contracts and invariants
- The registry references catalog specs and never copies them. Every `all_specs()` id is in
  exactly one leaf, every main-repository path in exactly one entry, every `depends_on` resolves
  (coverage tests). `depends_on` is logical: shown before a delete, never fetched; only
  `MainRepoEntry::requires` is fetched.
- Leaves that later packages add stay out until their model exists: no stubs, no unused
  `Artifact` or `ModelRuntime` variants. `Artifact::Reline` and `Artifact::Waifu2x` are one leaf
  each, named after the store: the model list of a store is not registry data.
- `paddle_language_spec` and `canonical_lama_checkpoint` never default: a key outside the table
  and its legacy aliases (names some earlier build stored) is refused at run start
  (`ensure_paddle_ocr_full` / `ensure_lama_model`: `Failed` naming the value, logged). A former
  key is kept as an explicit alias, never by a fallback.
- The catalog (with `easyocr.rs` for EasyOCR) is the ONLY owner of source, revision, file
  list and directory of these models; no other crate or the backend spells them.
  `baberu_files` uses the same `const` path strings as the `BABERU_OCR` file table.
- Marker compatibility: a Hugging Face spec of direct files serializes byte-identically to
  markers written before `Url` sources / zip members existed (newer fields are omitted when
  absent), so existing Baberu / PaddleOCR-VL installs keep reading `Installed` (test
  `hugging_face_markers_stay_byte_identical_and_old_installs_read_installed`).
- A `Shared` directory: each spec has its own marker and staging, so install status is per
  spec; a file listed by several specs must carry one identical pin (catalog test); stale
  files are never deleted there (another spec may own them).
- Repair: the status probe is stat-only, so a same-size corruption reads `Installed`;
  `verify_external_model` (worker thread, cancellable) is the only path that rehashes an
  installed model, and it hands repair back to a normal download by deleting the wrong
  files and the affected markers.
- Adoption (the one owner: `adopt_external_model`): for files on disk with NO completion
  marker at all (e.g. the FLUX.2 klein 4B / 9B and FLUX.3 klein folders the backend used to
  download). A marker of
  another identity is an older install: never adopted (`unmarked_files_present` reads `false`,
  the adoption refuses with `NotDownloaded`); its upgrade is the regular download, which
  retires that marker and cleans stale files of an Exclusive directory. Worker thread only,
  under the spec's busy guard, cancellable, progress phase `Adopting`; sizes are checked first
  (stat), then every file is hashed against its pin; all match -> the marker is written through
  `ms_atomic_file` exactly as a finished download writes it; any mismatch -> a typed error
  (`NotDownloaded` / `SizeMismatch` / `HashMismatch`) and NOTHING is deleted or rewritten, so a
  regular download then keeps the matching files (by hash) and fetches only the others. No
  network: it takes no fetcher. When to adopt (once per process) is the download controller's
  decision in `ms-model-store`.
- Delete contract (`delete_external_models`): worker thread, idempotent, re-runnable, over a whole
  bundle. Every refusal first, across all its specs: the busy guard of each spec and, in a `Shared`
  directory, the `external-member:<final path>` key of each of its zip-member files (one attempt
  each, a set, held to the end; `Busy` touches nothing); the link check; the before-delete hook, once
  for the bundle (`Unload` touches nothing). Then per spec: tombstone; in an Exclusive directory
  the files an older pin recorded that the current list does not name (completion marker of any
  pin, `previous_marker.json`, `abandoned_files.json`; never a path another spec lists; Shared:
  none, a sibling may own them); marker and staging (kept when such a file failed, so its record
  survives for `delete_leftovers` and a re-run); files in reverse catalog order; with no failure the Exclusive tombstone, then empty directories by
  `remove_dir` only. An I/O failure stops at that spec: the earlier ones stay deleted
  (`BundleDelete::report`), the later ones untouched, a re-run finishes. Never
  `remove_dir_all` of a model directory; only the spec's own staging goes that way. A failed file
  does not stop the loop; the first failure is returned, `InUse` for the Windows codes
  5 / 32 / 33 / 1224, `Io` otherwise, and `delete_leftovers` lists what remains. `InUse` means in
  use or not permitted: 5 is both a mapped file (loaded weights) and an ACL, so a retry may not
  converge and UI text says both.
- Links: a linked model folder is a normal case and a delete refuses it. Before anything changes,
  every directory from the supplied root (itself the caller's choice, not checked) to each target
  is inspected with `symlink_metadata`; a symbolic link or reparse point there is
  `DeleteError::Symlinked { path }`, nothing touched, the link's target never modified. A
  final-file link is removed as a link. `find_link_component` is the one walk.
- Tombstone (`.ms_model_deleted[.<id>].json`): its existence means the spec reads `Missing` and is
  not adoptable (`unmarked_files_present`, `adopt_external_model`), whatever pin wrote it and
  whatever files are left. Only a download ends it, right after its `in_progress.json`, and then
  keeps matching files by hash. A `Shared` tombstone stays after a complete delete.
- Shared-file refcount: a file stays only while a sibling with the same directory and path reads
  `Installed` or has its own `in_progress.json` of its exact identity, without a tombstone. The
  `Partial` of a never-installed sibling (no marker, a shared file at its size) holds nothing, or
  it would keep the shared file forever. That sibling still reads `Partial` while another one keeps
  the file, without owning a byte of it: a UI must not present that as a started download. An
  adoptable sibling (every file present, no marker) does not hold either.
- Main-repository delete (`delete_main_repo_entry`): no tombstone, `ensure_*` fetches a deleted
  file again on use. Busy keys of every file first, then the hook. After an entry, each entry in
  its `requires` that is not a registry leaf and that no other entry with bytes on disk requires
  goes too (`lama_v2_config`); a leaf in `requires` stays (the Paddle detector). Removes
  `.verified.json`, `.part` and the `.part`'s `.identity` sidecar with the file.
- Main-repository transaction lock (one private `RwLock` in `ai_models.rs`): every
  `ensure_main_repo_entry` holds the read side for its whole run, taken once there, so no delete
  falls between a `requires` file and the entry's own; a delete takes `try_write` and answers
  `Busy`, so any main-repository download refuses every main-repository delete. The before-delete
  hook runs between two claims, never under the lock: a load blocked in an ensure could be what
  it waits for. The per-file busy keys stay.
- Leftovers (`disk_usage`): never resumed, never removed without the explicit
  `remove_leftovers(roots, paths)`, which refuses a path outside the approved roots (component-wise,
  no `..`, no link on the way), outside `LEGACY_LEFTOVER_GLOBS`, or not a regular file at the last
  moment. No pattern reaches into a pinned model's `.download/`.
- The Rust Reline download stages in `Reline/` + `disk_usage::RELINE_STAGING_DIR`, never in
  `Reline/.download/`: that directory is Python's, and a file there is a leftover by name.
- Reline size ceiling: `MAX_MODEL_BYTES` (8 GiB) refuses an announced body and an archive member
  with `RelineError::TooLarge`; a ceiling, not a pin.
- Reline resume: no hash exists to catch a splice afterwards, so staged bytes are bound to their
  source up front. `source.url` in the staging directory holds the canonical URL: another URL under
  the same name, or no record, discards what is staged before any request, a complete archive
  included. Within one URL `ms_download` binds the `.part` to the strong entity tag
  (`<part>.identity`): a changed tag restarts from zero, and without a tag a `.part` of an earlier
  run restarts too. Only the retries of one run resume on a server that sends no tag.
- Reline trust: nothing is pinned, so a model is as trustworthy as the catalog's host. A size the
  server never announces is refused (`DownloadError::Http`, `.part` kept). Only `https` URLs are
  requested, nothing is ever authenticated, and the catalog's file names are hostile input
  (`safe_filename`: one component, no `..`, no `:`, no control character). What a checkpoint may do
  when loaded is decided by the loader (resselt: allow-listing unpickler for `.pth` / `.ckpt`,
  `torch.jit.load` first for `.pt`), so `model_runs_code_on_load` is true for `.pt` in any case, on
  the final file: an archive is judged by what it published. It only states the fact: the marks
  read it, and the launcher's Reline flow confirms such a file before the first run
  (`new_project/reline_code_gate.rs`, trust by sha256 in `user_config`; this module reads no config).
- Reline delete: only a checkpoint directly in the root (`InvalidSpec` otherwise), with its staging
  directory, under a busy key per model shared with the download. A stopped download of a model
  that was never installed goes by the same call, naming the file it would have become.
- waifu2x delete: the busy key shared with `install`, the link check (root included, down to the
  model folder, and `.download/`), the hook (only when something is installed), the `active`
  marker, then `gen-<pin>/`, last the package's download staging `.download/` (a stopped
  download's `.part`: every store's delete removes its staged bytes). Never the root, never
  another generation. `install` waits for that key, `delete` refuses it. The
  hook reaches the launcher's runtime through `ms-model-store`: a run refuses the delete, and an idle
  library is unloaded before the marker goes. A library that a run loaded after that, on Windows,
  comes back as `InUse`; the marker is already gone then, so the package reads missing and the same
  call finishes the job.
- Seed by pin (`seed.rs`; `ms-model-store`'s controller and the Models panel read `reusable_bytes`
  for the price they show): model directories stay separate; two models holding one pin are two
  names of one inode, or two copies across filesystems. A twin is any catalog file with the same
  `(size, sha256)` at its exact size, whatever its model's state, so a seed is only a candidate:
  keep-by-hash decides. A wrong twin costs one hash and a download that publishes by replace-rename,
  and nothing ever opens a twin for writing. The source is canonicalized before `hard_link`. Delete,
  tombstone and refcount see names only, so a delete leaves the other model `Installed`. Disk totals
  count the inode once (`PhysicalFileId`). A seed runs only on an explicit download, never on a
  status probe: adoption stays the one thing that happens without a click. A file that is present
  with the wrong size is the download's business, never replaced by a seed. A marker never follows
  an unsynced seeded name: a failed directory fsync takes the name back (never the source) and the
  file goes to the normal download, and a name that cannot be removed either ends the job as `Io`.
- Gated access: `gated` is catalog data (never part of the marker identity). The preflight
  runs only inside `download_external_model` / `download_with`; adoption and
  `verify_external_model` never touch the network, and a complete install of a gated spec
  downloads nothing (present files are kept by hash). A 401 / 403 during the transfer of a
  GATED spec is `AccessDenied` too; for an ungated Hugging Face spec (a CDN or region 403)
  and a `Url` source it stays `Http`. `ExternalModelSpec::gated_repo` is the one owner of
  "which gated repository does a spec use" (the downloader, the OCR download controller and
  the FLUX.2 klein panel ask it).
- `Url` sources never send the Hugging Face token; `total_bytes`, progress and `Partial`
  count network bytes (`ExternalFile::download_size`: the archive size for a zip member).
- No implicit download: `installed_dir` only reports; `NotDownloaded` is the answer for a
  missing or partial model.
- `Installed` = completion marker equals the spec identity AND every file has its exact
  size (stat-only; hashes are verified at download time). Any pin change therefore reads as
  `Missing` until re-downloaded. `Partial` is reported while `.download/in_progress.json`
  belongs to this exact spec, or when NO completion marker exists and some (not all) files
  are at their exact pinned size (`bytes_present` = those files; the download hashes them and
  fetches only the rest). Every file present without a marker stays `Missing`: the adoption
  candidate. A marker of another identity never makes `Partial`.
- A published file was always verified (size then sha256) before its rename. A `.part` is
  deleted ONLY on a sha256 mismatch or when the server sends more than the pinned size
  (`SizeMismatch`); a short body, exhausted retries (`Http`) and cancel keep it for resume,
  so the spec then reads `Partial`.
- Durability: a `.part` is fsynced once its stream completes, not periodically. An app crash
  loses nothing; after an OS crash / power loss its unsynced tail may be garbage on some
  filesystems, which the final sha256 check catches (that one file is downloaded again).
  A periodic fsync would not help without a durable "verified up to" checkpoint.
- The HF token goes only into the bearer header of a Hugging Face resolve or auth-check
  request (both built by `hf_url`), is never logged (`hf_access`'s log line and `HfAccess`
  carry no token; `AuthCheckTarget`'s `Debug` redacts it), and the fetcher keeps it only on
  a redirect to the same origin (Hugging Face's same-host resolve-cache hop), never on
  another host (CDN). Requests resolve through `hf_url::hf_resolve_url`, so `HF_ENDPOINT` is
  honoured; nothing here may call `hf_hub::ApiBuilder::from_env` (it panics without a home
  directory). The main-repository downloader sends no token (public repository).
- Size rule of the shared stream: a pinned size is authoritative; without one the size is
  the 200's `Content-Length` or the 206's `Content-Range` total, requested with
  `Accept-Encoding: identity` (ureq would otherwise negotiate gzip and drop the length). A
  file whose size the server never announced is refused (`.part` kept), never published
  unverified. Staged bytes are deleted only when proven wrong: overflow, a 206 total that
  differs from the one already learned (remote changed), or a 416 showing the `.part` is
  longer than the remote file (that one restarts from zero at once); a matching 416 total
  means the `.part` is already complete.
- `ExternalModelError`'s `Display` is English diagnostic text for logs; user-facing text is
  chosen by the UI layer from the variant (i18n keys live with the UI).
- wasm: specs, status and `installed_dir` compile; `download_external_model` returns
  `Unsupported`; the fetcher, busy guard and download core are native-only.
- Logging: start, completion, cancel and every failure go to `ms_log::runtime_log` with id,
  repo, revision and file.

## Editing map
- New external model: add a spec (and any layout helper) in `external_catalog.rs` and to
  `all_specs()`; the catalog tests check validation, unique ids/dirs and totals — add its
  total there. Pins come from `tools/model_pins/compute_pins.py`. Then add its leaf in
  `registry.rs`: the coverage test fails until it is there.
- New main-repository file or model: `registry.rs` (`MainRepoEntry` static + leaf), then a thin
  `ensure_*` in `ai_models.rs` if code needs its path; the URL characterization tests pin the
  order of every existing one.
- New EasyOCR version: regenerate the fixture from the installed library, re-pin the zips,
  update `easyocr.rs` until its tests pass.
- New FLUX.2 klein weight format or encoder source: extend `ms_config::Flux2WeightFormat` /
  `Flux2EncoderSource` and their `offered_for`, then add a spec per offering (variant, axis,
  source) in `external_catalog/flux2_klein.rs` (the exhaustive `flux2_klein_4b_weights_spec` /
  `flux2_klein_9b_weights_spec` matches force it) plus its row in
  `tools/model_pins/sources.json`; the catalog tests require every offered combination to
  resolve to exactly one spec.
- New FLUX.3 klein format: extend `ms_config::Flux3DitFormat` / `Flux3EncoderFormat`, then
  `external_catalog/flux3_klein.rs` (its exhaustive matches force a spec and a relative path)
  plus the row in `tools/model_pins/sources.json`.
- New Fibo or Qwen Image format: `ms_config::EditDitFormat` / `EditEncoderFormat`, then both
  catalog files (the exhaustive matches force it) plus the rows in `tools/model_pins/sources.json`.
- Moving a pin: change revision and the changed file rows together; installs of the old pin
  then read `Missing` and a re-download keeps unchanged files.
- Delete behaviour, tombstone, refcount: `external.rs` + `external/tests.rs`; main-repository
  delete: `ai_models.rs` + `main_repo_tests.rs`; Reline and waifu2x: their own modules, sharing
  `external::refuse_symlinked_store`, `delete_error` and `run_before_delete`.
- Pinned-download behaviour (verification, marker, staging, gated preflight): `external.rs` +
  `external/tests.rs`. Classification of Hugging Face access answers: `hf_access.rs`. Resume / retry / HTTP behaviour of both downloaders: the `ms-download` crate
  (`crates/ms-download/src/resumable.rs` + its tests; the pinned retry tests stay in
  `external/tests.rs`, the main-repository ones in `main_repo_tests.rs`).
