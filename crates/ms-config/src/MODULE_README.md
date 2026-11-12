# Module: crates/ms-config/src

## Purpose
The project's global configuration and runtime-path layer. It answers two questions for the whole application:

- **Where does anything live?** — `program_dir()` / `data_dir()` and every path helper
  derived from them (bundled resources, the Python env and backend, `user_config.json`,
  `ManhwaStudio_AI_Models`, `spell_check`, `last.log`, per-engine model trees).
- **What is a setting worth when nobody set it?** — `user_config_defaults()` /
  `project_config_defaults()`, and the `JsonConfig` load/merge/set wrapper that backfills
  a missing key without rewriting an already-complete document.

It is the hub every upper layer reads, so it depends on nothing above it: no egui, no
`tabs`, no `studio`. GUI-free and cross-target.

## Architecture
```text
ms-log ─┐
ms-memory ─┤
ms-docstore ─┤
ms-text-util ─┼─> ms-config ──(re-exported as `crate::config`)──> manhwastudio_rs
ms-i18n ─┤
ms-thread ─┘
```

The binary re-exports this crate and several of its modules under root-package-local (`pub(crate)`) names in
`src/lib.rs` (other crates name `ms_config::` directly):

| shim | reaches |
|---|---|
| `pub use ms_config as config;` | `crate::config::…` |
| `pub use ms_config::app_tab;` | `crate::app_tab::…`, and `crate::tabs::AppTab` on top of it |
| `pub(crate) use ms_config::{locale_store, version_format};` | `crate::locale_store::…` etc. (`locale_store` native-only) |

`rotation_ctrl_wheel` and `config_saver` have no root shim: callers name `ms_config::` directly (`ms-tab-typing` re-exports `rotation_ctrl_wheel` for `crate::tabs::typing::rotation_ctrl_wheel::…`).

Every access to a config DOCUMENT goes through `ms-docstore`: `JsonConfig` (user config
and a title's `settings.json`), `load_user_config`, `load_raw_user_settings_for_startup`,
`update_user_config_file`, the section writers, `read_user_config_root` and the ORT
load-guard markers. The store reads through `ms_storage::global::storage()` on every
target (so the web build serves `user_config.json` from its in-memory/IndexedDB store),
writes natively by atomic temp+rename, and serializes every write per document.
`user_config_doc()` / `project_settings_doc(title_dir)` name the two documents for other
crates. Only non-document I/O (`ensure_model_dirs`, the locale folder) uses `std::fs`.

Two things that look like they belong further up live here anyway, and both for the same
reason: the default trees NAME them, and an inherent `impl` may only be written in the crate
that defines the type.

- `app_tab` — `General.enabled_tabs` is built from `AppTab::key()`.
- `bubble_status` — `Canvas.bubble_status_rules` embeds `default_bubble_status_rules_value()`.

## Files and submodules
- `lib.rs`: the crate root and the bulk of the layer — path roots and every derived path
  helper, `JsonConfig`, `update_user_config_file` (the serialized read-modify-write boundary
  for `user_config.json`), the two default trees, and the persisted enums that key paths:
  `AiInstallType`, `AiRuntime`, `Flux2Variant`, `MemoryProfile` re-reads, the `OrtLoadGuard`
  SIGILL decision model, and the interface-scale helpers. It also holds the TARGETED section
  writers of the settings surfaces (`save_advanced_form_search_params`, `save_text_language`,
  `save_hanging_punctuation`, `save_ai_runtime`, `save_onnx_provider_device`, `save_onnx_build`,
  `save_max_loaded_models`): each is ONE `update_user_config_root` transaction
  (`ms_docstore::update`) that edits ONE section, so every unrelated key survives and a
  malformed document is reported, never overwritten. They live here
  and not in the studio settings tab because their callers — `ms-settings-ui`'s panes and
  `ms-tab-typing` — may not depend on that tab. All of them do blocking I/O: never on the GUI
  thread.
- `runtime_root.rs`: the pure runtime-root rules behind `program_dir()` / `data_dir()`:
  `resolve_runtime_root_with` (precedence over a marker oracle) and `repo_build_root` (the
  repository-build rule, re-exported at the crate root; `ms-os-integration`'s `copy_identity`
  uses it for the working directory of every OS record it writes — never copy the rule there).
  `lib.rs::resolve_runtime_root` does the I/O (cwd, `current_exe`, `dir_has_program_markers`)
  and handles the macOS `.app` bundle data root before it. `program_dir()` / `data_dir()` cache its answer
  for the whole process (`RUNTIME_ROOT`, filled by the first call): a `set_current_dir` that
  must change the root has to run before that first call (Android enters `ms_root` before
  `native_main`). Also the source-checkout rule
  `is_source_checkout_with` (`Cargo.toml` AND `.git` in a directory; a release package has
  neither), probed for real by `lib.rs::is_source_checkout`; the launch counter's gate asks it
  about `program_dir()` (a run-dev copy published into the checkout root is no `target/` build).
- `version_format.rs`: pure, std-only parsing (`parse_commit_count`: the strict
  `git rev-list --count HEAD` parse behind `MS_APP_VERSION`), stripping (`version_core`, for
  OTHER copies' `--version` output of the pre-commit-count form `3.6.0+<hash>-<n>`) and ordering
  (`compare_release_versions` / `is_remote_newer`, the ONE release-version comparator of the
  workspace; its tests pin the commit-count outcomes: `330 > 3.6.0`, `330.0.0` vs tag `330` is
  no update) of the application version string; its header states the version contract. The ROOT `build.rs` pulls this exact file
  in with `include!("crates/ms-config/src/version_format.rs")`, so the code the build script
  runs is the code `cargo test` covers — which is why it must stay std-only: no `t!`, no
  logging, no reference to any other item of this crate.
- `flux2_weight_format.rs`: `Flux2WeightFormat` (bf16 + GGUF `Q8_0` / `Q6_K` / `Q5_K_M` /
  `Q4_K_M`; frozen wire ids `bf16` / `q8_0` / …, the llama.cpp `quant_token`, `is_gguf`) and
  `Flux2WeightAxis` (transformer / text encoder) and `Flux2EncoderSource` (stock / uncensored;
  frozen wire ids, `offered_for(variant)`: 9B both, 4B stock only; `unquantized_token`
  `bf16` / `f16`): the ONE list of FLUX.2 klein weight formats for both axes, with
  `offered_for(variant, axis, source)` (transformer and stock encoder: all five for both
  variants; 9B uncensored encoder: no `Q5_K_M`; 4B uncensored: empty) and `closest_offered`
  (keep, else the next smaller offered quant, else bf16) for a source switch. It also owns the
  prompt cache's precision order (`flux2_prompt_cache_precision_order`: the format ids best
  first, `fp8` after `q8_0`, `gguf` last; `_rank` puts an unknown id last), which the engine
  sends as `params.prompt_cache_precision_order` and the backend treats as opaque ids.
  The files of each offered format are pinned in `ms_sysprobe::ai_models::external_catalog`;
  the Python backend lists no quants (the ids are opaque to it).
- `flux1_fill.rs`: `Flux1FillQuant`, the ONE list of FLUX.1 Fill GGUF quants (frozen tokens,
  default `Q8_0`, an unknown token is refused); the file of each is pinned in
  `ms_sysprobe::ai_models::external_catalog`.
- `flux3_weight_format.rs`: `Flux3DitFormat` (native `bf16` / `fp8r` / `nvfp4` + GGUF `q8_0` /
  `q6_k` / `q5_k_m` / `q4_k_m`; default `fp8r`; `all()` in quality order bf16 > fp8r > q8_0 >
  q6_k > q5_k_m > nvfp4 > q4_k_m; `is_native` = the BFL formats the backend locates itself) and
  `Flux3EncoderFormat` (`bf16` shards + GGUF `q8_0` / `q4_k_m`; default `bf16`): the ONE list of
  FLUX.3 klein weight formats, with frozen wire ids and llama.cpp `quant_token`s. It also owns
  the frozen prompt-library id `FLUX3_PROMPT_LIBRARY_ID` (`flux3_klein`, one library for every
  encoder format) and the prompt cache's precision order
  (`flux3_prompt_cache_precision_order`: the encoder format ids, best first; `_rank` places an id
  in it, unknown last). `offered_on(ImageEditRuntime)` is the DiT list per runtime (PyTorch: all;
  Stable-Diffusion.cpp: bf16 + GGUF, no BFL fp8r / nvfp4); the encoder list is runtime-independent
  and `Flux2WeightFormat` needs no runtime split (same set). The files of each
  format are pinned in `ms_sysprobe::ai_models::external_catalog` (`flux3_klein.rs`).
- `edit_weight_format.rs`: `EditDitFormat` (`bf16` + GGUF `q8_0` / `q6_k` / `q5_k_m` / `q4_k_m`) and
  `EditEncoderFormat` (`bf16` shards + GGUF `q8_0` / `q4_k_m`): the ONE list of Fibo 2.0 Edit Turbo
  and Qwen Image 2.1 Turbo weight formats, with frozen wire ids. No `Default` (an engine descriptor
  chooses). The files are pinned in `external_catalog` (`fibo2_edit.rs`, `qwen_image21.rs`).
- `sdcpp_choice.rs`: the Stable-Diffusion.cpp runtime choice in `General` — `sdcpp_build`
  (opaque build slug, NOT in the default tree: absent = the `ms-sdcpp` catalog default),
  `sdcpp_device` (`"auto"` or `{name, description}`), `sdcpp_threads` (`0` = auto) — read by
  `sdcpp_choice_from_user_settings` (absent -> default silently, malformed -> default with a
  warning, per field) and written by `save_sdcpp_build` / `_device` / `_threads` (one
  `ms_docstore::update` each, blocking: never on the GUI thread). Also `ImageEditRuntime`
  (`pytorch` / `sdcpp`, frozen wire ids, default PyTorch), the vocabulary engine settings files
  persist. The Python backend never reads these keys.
- `app_tab.rs`: `AppTab` — the editor tab set. `ALL` + `key()` (the persistence contract) and
  the localized `title()` (display only). Edit when a tab is added or removed.
- `bubble_status.rs`: the GUI-free half of the bubble status rule model — kinds, fields,
  conditions, rules, the default preset, JSON conversion, normalization and evaluation.
  Border PAINTING is NOT here: it needs `egui::Painter` and lives in
  `crates/ms-widgets/src/bubble_status.rs`, which re-exports this module wholesale.
- `rotation_ctrl_wheel.rs`: the process-global Ctrl+wheel rotation mode of the typing tab
  (`Vector`/`Raster`) and its `DEFAULT_ROTATION_CTRL_WHEEL_MODE`, which the `TextTab` default
  tree reads. The module itself reads no config; the app seeds it at startup.
- `autosave_policy.rs`: the process-global autosave policy (`AutosavePolicy`: interval since the
  FIRST pending action + action threshold), with clamping setters and the startup seed. Same shape
  as `rotation_ctrl_wheel.rs`: it reads no config itself; `lib.rs` owns the `General` keys, bounds,
  defaults and the pure reader `autosave_policy_from_user_settings`. `ms_models::autosave_gate`
  reads it on every call, so a settings change applies live with no channel to the writers.
- `config_saver.rs`: the ONE debouncing, retrying writer thread every self-owned section of
  `user_config.json` is written through (`ms-widgets`' `PanelLayout` section and
  `ms-window-geometry`'s `Window` section). It sits in this crate because its write step IS `lib.rs`'s
  `update_user_config_file`; the feeders stay above. Owns the durability policy — 700 ms
  coalescing, a failed write HELD and retried with a capped backoff, a final attempt on
  shutdown, a definitive loss logged with cause/path/context.
- `preset_store.rs`: what every named-preset store shares — `OrderedWriter<Job, Outcome>` (ONE
  lazily started thread per store running jobs in arrival order, answering each on an outcome
  channel the owner drains per frame; a dead thread hands the job back as `SubmitError` and is
  replaced on the next submit; dropping joins it, so owners drop on a worker) and
  `free_default_name` (lowest free numbered default name, bounded). Consumers: typing formula
  presets, translation composition presets, Settings layout presets; each keeps its own job type,
  write step and failed-entry bookkeeping.
- `settings_deep_link.rs`: `SettingsDeepLink` — the reveal targets one part of the app can ask the
  settings surface to open. It sits here because its REQUESTER (crate `ms-tab-typing`) and its
  CONSUMER (the binary's settings tab) may not depend on each other; `ms-settings-ui`'s
  `settings_shared.rs` re-exports it (`crate::settings_shared::SettingsDeepLink` in the binary).
- `ort_load_guard.rs`: the crash-safe `General.ort_load_state` markers written around every
  onnxruntime dylib load (`mark_ort_load_attempted` / `mark_ort_load_succeeded` /
  `reset_ort_load_guard`), plus the shared `read_user_config_root` the section writers in
  surfaces read for display. It sits here because its WRITER is crate `ms-native-runtime` and its READER
  (`read_ort_load_guard` / `ort_load_decision`) is `lib.rs`; the only surface offering the
  retry control is `ms-settings-ui`'s AI-backend pane, which calls `reset_ort_load_guard` here
  directly. Its writes use `Durability::ContentsAndDirectory` — an uncatchable SIGILL can
  arrive the instant the write returns.
- `storage_mode.rs`: the Dev/Prod document storage mode — `StorageMode` (frozen
  `"prod"`/`"dev"` under `General.storage_mode`, default Prod), `probe_storage_mode` (pure
  probe of a user-config document) and `init_storage_mode_at_startup`, which seeds
  `ms_docstore::set_default_format` as the process's FIRST document access (`lib.rs`). Also
  the fonts-directory document locations (`app_fonts_dir`, `fonts_data_doc`,
  `fonts_presets_doc`); `app_fonts_dir` is the ONLY fonts-directory resolver
  (the typing tab owns those documents' contents but resolves the directory here). The conversion
  driver itself lives in `ms-project` (`storage_mode::convert_globals`).
- `secondary_windows.rs`: where secondary windows open, one setting for every platform —
  `SecondaryWindows` (frozen `"auto"`/`"separate"`/`"embedded"` under
  `General.secondary_windows`, default Auto), the resolved `WindowMode`, the host class
  `WindowHost` (its `current()` is the ONLY `cfg` site of the decision; there is deliberately
  no `PlatformFeature`) and the pure table `resolve_for` (web: always embedded; Android:
  embedded unless `Separate`; desktop: separate unless `Embedded`). The live value is a
  process-global atomic (`current` / `set` / `seed_from_user_settings`, `requested_mode`), edited
  by the shared General pane. `migrate_android_native_windows` rewrites the Android-only
  predecessor `General.android_native_windows` (`native` -> `separate`, `embedded`, else
  `auto`; the old key is always removed, an existing new key wins) and runs in
  `load_user_config` BEFORE the defaults backfill; the reader maps an unmigrated legacy key the
  same way. Applied to the forked winit by `ms_window_geometry` (Android only).
- `touch_gestures.rs`: the touchscreen-gestures switch `General.touch_gestures` (frozen key, a
  JSON boolean): whether canvas finger gestures (`ms_input::touch`) run. Default per host
  (`default_for(WindowHost)`: on for Android, off for desktop and web; `DEFAULT` goes into the
  `General` tree), pure reader `touch_gestures_from_user_settings` (absent or non-boolean ->
  `DEFAULT`), process-global live value (`current` / `set` / `seed_from_user_settings`, seeded
  at startup by `src/startup/services.rs`, edited by the shared General pane) and `effective(available, setting)` /
  `enabled_with(available)`. The platform capability stays `ms_platform::PlatformFeature::
  CanvasTouchGestures` (this crate does not depend on `ms-platform`): the caller passes it in.
- `telemetry.rs`: the persisted side of the anonymous launch counter, section `Telemetry`
  (frozen keys): the user's switch `enabled` (default on, the only key in the defaults tree;
  pure reader, process-global live value seeded at startup by `src/startup/services.rs` and
  flipped by the shared General pane) and the counted-event record `install_sent` /
  `last_daily` ("YYYY-MM-DD", UTC) / `last_monthly` ("YYYY-MM", UTC), absent until the first
  count: `TelemetryState` (`state_from_user_settings`, `read_state(path)`) and `SentMark`
  (`apply_sent_mark`, `persist_sent_mark(path)`: one `update_user_config_file` per counted event).
  Date grammar, schedule and HTTP belong to `ms-telemetry`; readers never fail (a wrong type reads
  as "not counted" with a warning).
- `mt_transport.rs`: the per-service machine-translation transport — `MtTransport` (`Builtin` /
  `Browser`, frozen tokens `"builtin"` / `"browser"`), stored at
  `TranslarionTab.MachineTranslation.transport.<service key>` (the section's misspelling is the
  persisted key; `<service key>` is `MtService::key()`, passed as a string because this crate
  does not know the services). NOT in `user_config_defaults()`: absent or an unknown token reads
  as `Builtin`. Pure reader `transport_from_user_settings(&Value, service_key)`, blocking writer
  `save_mt_transport(user_settings_file, service_key, transport)` (one docstore update, worker
  thread only). Rust-only, outside `PROTOCOL_VERSION`. Also selects the MT limiter's lane in
  `ms-tab-translation`.
- `torch_choice.rs`: the shared torch-build vocabulary — `TorchFlavour` (frozen tokens
  `"cpu"`/`"cuda"`/`"rocm"`, plus the mapping from a torch local version tag `+cpu` / `+cu…` /
  `+rocm…`), `GfxArch` (a validated AMD processor name `gfxNNNN`: `parse` rejects `gfx000` and
  generic/family names; `from_kfd_target_version` decodes the KFD topology integer;
  `extra_name()` is the AMD wheel extra `device-gfxNNNN`) and `TorchChoiceRecord`, the
  installer's recorded choice under `General.torch_flavour` / `General.torch_rocm_gfx`
  (`from_user_settings` pure; `write_into_general` edits a `General` map inside the caller's
  docstore transaction). The keys are NOT in `user_config_defaults()`: absent means
  `Unrecorded`, the legacy path every reader must keep. The AMD device-id -> gfx table is NOT
  here (`ms_sysprobe::amd_adapters`), nor are torch pins (`ms_installer::torch::catalog`).
- `single_image.rs`: the image-set (single-image) editing mode's shared names — `INPUT_FILE_TYPES`
  (the ONE readable-input table: extensions + MIME; consumed by the launcher picker, the Linux
  desktop entry, the Windows "Open with" registration and the CLI error text), the soft size
  limits `IMAGE_SET_CONFIRM_COUNT` (200 files) / `IMAGE_SET_CONFIRM_DECODED_BYTES` (2 GiB of
  RGBA8) above which an open asks first, `scratch_base()`
  (native-only, per-user: `std::env::temp_dir()/manhwastudio-single-image-<user>` on Unix, where
  `/tmp` is shared; unsuffixed on Windows, whose temp dir is per-user) with the per-session
  `SCRATCH_MARKER_FILE` / `SCRATCH_LOCK_FILE` names, and the `SingleImage.jpeg_quality` setting
  (default 95, clamped `1..=100`; pure reader `jpeg_quality_from`, targeted writer
  `save_jpeg_quality` — one `ms_docstore::update`, blocking). The key is Rust-only, so it is
  outside the `PROTOCOL_VERSION` contract.
- `locale_store.rs`: native-only (`#[cfg(not(target_arch = "wasm32"))]`) on-disk layer for the
  UI localization catalog. Unpacks the catalogs `ms-i18n` embeds into an editable
  `data_dir()/locale` folder, reconciles each file on every launch (never overwriting or
  deleting user values), and installs the active locale named by `General.ui_language`
  (`probe_disk_catalog[_in]` answers, without installing, whether that disk load would
  succeed or fall back to the embedded catalog — the same rule, for settings checks). It
  belongs to this layer because that tag comes out of `user_config.json`; on wasm there is no
  folder next to an executable and `web_entry.rs` installs the embedded catalog directly.
  Catalog files are replaced through `ms_atomic_file::write_atomic` (contents fsynced).

Two items in those files are TEST-ONLY and are gated `#[cfg(any(test, feature = "test-support"))]`
rather than `#[cfg(test)]`: `config_saver::test_harness` and `locale_store::GLOBAL_LOCALE_LOCK`.
A `#[cfg(test)]` item is invisible to a dependent crate, and both are used by the tests of crates
above this one (`ms-widgets`' panel-dock, `ms-window-geometry`, and every test in the
binary that installs a UI locale). Those crates enable `test-support` from their
`[dev-dependencies]`, so no production build carries either item.

## Contracts and invariants
- **No dependency may point upwards.** Nothing here may name `egui`, `tabs`, `studio`, or any
  other item of the binary. A new need for one of those means the caller passes a value in,
  or the type moves down — not that this crate grows a dependency.
- **`user_config.json` transactions are serialized** by the `ms-docstore` document lock.
  Every mutation of that document is ONE `ms_docstore::update` — through
  `update_user_config_file` (or a section writer here); do not read-modify-write it
  anywhere else, and never write back a value read earlier outside the lock.
- **The document lock is the only lock of `user_config.json`, and it is NON-reentrant.**
  Inside an `update_user_config_file` mutator, or inside `ms_docstore::with_lock`/`update`
  of a user-config document, never call another user-config writer.
- **One boolean key under one section has one read/write rule**: `section_bool` /
  `set_section_bool` (pure; the write runs inside a caller's `update_user_config_file` and
  replaces a non-object root or section rather than dropping the value). Section names come
  from `CANVAS_SECTION` / `TEXT_TAB_SECTION`.
- **Default backfill has one rule, `merge_missing`** (insert absent keys, never replace
  values). Writers outside `JsonConfig` that must produce the same document shape (the
  installer's install-target config) call it instead of copying it.
- **A malformed document is never overwritten** by any writer here (`Malformed` →
  error, file untouched). A non-object root is still treated as `{}`.
- **`JsonConfig` backfills, it does not rewrite.** A semantically complete document is left
  byte-identical on disk; only genuinely missing keys are materialized.
  `set`/`set_path` re-read the document under the lock and edit only the named path.
  Its `DocKind` is inferred from the file name (`settings.json` → `ProjectSettings`, else
  `UserConfig`) unless `JsonConfig::with_kind` names it.
- **Persisted spellings are frozen.** `AppTab::key()`, `Flux2Variant::wire()` /
  `dir_name()` / `settings_file_name()` / `prompt_library_id()` (a backend directory name), `Flux2WeightFormat::wire()`,
  `Flux2EncoderSource::wire()`, `Flux3DitFormat::wire()`, `Flux3EncoderFormat::wire()`,
  `FLUX3_PROMPT_LIBRARY_ID`, `MemoryProfile::as_config_str()`,
  `StorageMode::as_config_str()` (A11), `TorchFlavour::as_token()`, the `GfxArch` spelling and the
  `bubble_status` field names are on disk in users' documents. They are byte-stable across
  releases AND across UI languages, and are never localized
  (`dev-docs/i18n_exclusions.md` A3/A5/B1). Localized labels (`title()`, `label()`,
  `summary()`) are display-only and must never reach a file or the wire.
- **The storage mode is seeded before any document access.** The startup probe reads the mode
  from whichever file user_config is stored in; a missing key means Prod; a user_config in
  the other format than its recorded mode means a conversion is pending (the driver converts
  user_config LAST, so it is the sentinel). A malformed user_config selects the mode of its
  existing file and schedules nothing.
- **Config document I/O goes through `ms-docstore`.** A direct `std::fs` (or storage-seam)
  read or write of `user_config.json` / `settings.json` here would bypass the document
  lock and the atomic write, and break the web build.
- **Standalone clippy on BOTH targets is part of verification.** A workspace-wide run unifies
  features and can mask a missing one; run
  `cargo clippy -p ms-config --target x86_64-unknown-linux-gnu -- -D warnings` and the same
  for `x86_64-pc-windows-gnu` (the rule that caught `ms-sysprobe`'s missing
  `windows-sys/Win32_Security`).

- **Runtime root precedence** (`program_dir()` = `data_dir()`, recomputed on every call):
  macOS `.app` bundle -> `~/Library/Application Support/ManhwaStudio`; else the working
  directory if it holds program markers; else the executable directory if it does; else, for a
  repository build (`<repo>/target/<any profile>/<exe>`, `target` ASCII case-insensitive on
  Windows only), `<repo>` if it does; else the working directory (then the executable
  directory, then `.`). The working directory stays first so a launch from any copy's root
  (OS records, run-dev scripts) uses that root; the repository step rescues a build output
  started with an unrelated working directory (Windows "Open with", double-click).

## Editing map
- The runtime-root precedence or the repository-build rule: `runtime_root.rs` (and its
  precedence table test); `ms-os-integration`'s `copy_identity::program_root_for` must keep
  making a launch from a record land on its copy under the new order.
- A new path root, model directory or config file name: `lib.rs`, next to its neighbours.
- A torch flavour, the gfx name rule or the recorded-choice keys: `torch_choice.rs` (never add
  the keys to the defaults tree; absent must stay `Unrecorded`).
- A new user or project setting's default: the corresponding tree in `lib.rs`. Remember that
  `merge_missing` adds but never removes — a renamed key leaves the old one on disk.
- Autosave interval/threshold bounds or defaults: the `AUTOSAVE_*` consts in `lib.rs`; the
  runtime global in `autosave_policy.rs`; the flush decision itself in `ms_models::autosave_gate`.
- A new readable input image type for the single-image mode: `INPUT_FILE_TYPES` in
  `single_image.rs` only — every consumer derives its list from it.
- A new editor tab: `app_tab.rs` (`ALL`, `key()`, `title()`), then the `enabled_tabs` default
  in `lib.rs` and the tab's own module in `src/tabs/`.
- A new bubble status condition or border kind: `bubble_status.rs` for the model, and
  `crates/ms-widgets/src/bubble_status.rs` if it also needs to be drawn.
- A new FLUX.2 variant fact: the single `impl Flux2Variant` in `lib.rs` if it keys a PATH, a
  persisted document or an id — one block, so a new difference cannot drift across two mapping
  tables; what a variant OFFERS (encoder sources, weight formats) is `flux2_weight_format.rs`,
  and which repositories are gated is catalog data (`ExternalSource::HuggingFace::gated`). If
  it is PRESENTATION (a caption), it belongs to
  the `Flux2VariantPresentation` extension trait in
  `crates/ms-tab-cleaning/src/tools/ai_editor/engines/flux2_klein/variant_presentation.rs`
  instead: this crate is below the UI and the engine is the only consumer. Both variants'
  files come from the pinned catalog; `dir_name()` is mirrored by the backend's
  `inpaint/flux2_klein/components.py` (guarded by a test in `lib.rs`).
- A new FLUX.2 klein weight format or a change of which variant offers it:
  `flux2_weight_format.rs`, then its pinned spec in `ms_sysprobe::ai_models::external_catalog`.
- A new FLUX.1 Fill quant: `flux1_fill.rs`, then its pinned spec in
  `ms_sysprobe::ai_models::external_catalog` (`flux1_fill.rs`; its exhaustive match forces it).
- A new FLUX.3 klein DiT or encoder format: `flux3_weight_format.rs`, then its pinned spec in
  `ms_sysprobe::ai_models::external_catalog` (`flux3_klein.rs`; its exhaustive matches force it).
  Which runtime may run it: `Flux3DitFormat::offered_on`.
- A new Fibo or Qwen Image weight format: `edit_weight_format.rs`, then a pinned spec per model in
  `ms_sysprobe::ai_models::external_catalog` (their exhaustive matches force it).
- A new Stable-Diffusion.cpp setting or image-edit runtime: `sdcpp_choice.rs` (and the
  `General` default tree in `lib.rs` when the key has a default).
