# Module: crates/ms-model-store/src

## Purpose
The app-managed model download stack: everything between the blocking catalog in
`ms_sysprobe::ai_models` and a screen that shows or downloads a model. It sits below every tab
crate and below `ms-settings-ui`, so a surface with no tab edge reaches the same controller,
block, names and token row as the tabs. The crate holds no catalog facts, pins or download
engine: those stay in `ms-sysprobe`.

## Architecture
```
panel / engine (ms-tab-translation, ms-tab-cleaning)
  -> download_block  snapshot -> lines, access lines, progress, button; returns ModelDownloadAction
  -> controller      per-screen: status worker, status cache, adoption watch, access answers
       -> jobs       process-global: one job slot, finished list, last notice per key
            -> ms_sysprobe::ai_models::{external, external_catalog, easyocr, hf_access, registry}
                 -> unload (before-delete hook) -> ms-sdcpp, ms-native-runtime, backend IPC,
                                                   the launcher's waifu2x hook
  -> status_view     how a ModelDownloadEvent of a run's implicit download reads
  -> display         spec display names, PaddleOCR-VL variant label, format_bytes
  -> hf_token_row    HfTokenControl (secret-store worker) + draw_hf_token_row
       -> ms_sysprobe::hf_token
```
A caller owns one `OcrModelDownloadController`, calls `poll` and `probe_unknown` per frame, draws
`draw_ocr_model_download` from `panel_snapshot`, and hands the returned action back to the
controller. The job itself belongs to `JobService`: a controller's `start_*` / `cancel` /
`running_job` go there, its `poll` mirrors the running job and applies every finish by `seq`,
whoever started it, and dropping a controller leaves the job running. A screen with no bundle
(the Settings pane) uses the service directly: `start(kind, target)`, `cancel_job(seq)`,
`snapshot()`, `finished_since(seq)`.

## Files and submodules
- `lib.rs`: the crate root, the crate-wide `t!` mount, the test-only locale helpers.
- `jobs.rs`: `JobService` (`global()`), `JobKind`, `JobTarget`, `JobProgress`, `JobInfo`,
  `RunningJob`, `JobSnapshot`, `FinishedJob`, `StartError`, `delete_error_message`,
  `revision_moved`, `disk_scan_roots` (what a disk scan walks and leftover removal accepts), and
  `JobService::wait_for` (a worker's blocking wait: a Reline run downloads its model first).
  Tests in `jobs/tests.rs`.
- `unload.rs`: the before-delete hook, `set_waifu2x_release_hook` and `BACKEND_OWNERS`, which backend
  methods release which registry model. Its header records what each owner does while a run is
  active.
- `controller.rs`: `OcrModelDownloadController`, bundles (`bundle_key`, `aggregate_bundle`),
  `OcrModelDownloadState`, `DownloadNotice`, `OcrModelPanelSnapshot`, automatic adoption, gated
  repository access, `offered_download_label` / `download_label_for_statuses` (the one owner of
  which button caption an error names), `external_error_message`, `access_status_key`, the
  blocking bundle bodies the service runs (`run_bundle_*`). `fakes` and `with_jobs` are the
  injected worker bodies for tests; `with_jobs` gives the controller a job service of its own.
- `status_view.rs`: `ModelDownloadStatus`, `model_download_status_view`,
  `draw_model_download_status`, `job_progress_view` (the same for a `JobProgress`).
- `download_block.rs`: `ModelDownloadAction`, `draw_ocr_model_download`, `load_blocked_reason`,
  the pure `download_block_view`.
- `display.rs`: `external_model_display_name`, `bundle_display_name`, `main_repo_display_name`,
  `external_model_short_name` / `main_repo_short_name` (the name under a model's and part's rows),
  `model_display_name` (a registry row's name: every UI reads it instead of `ModelEntry::name`),
  `paddle_vl_variant_label`, `format_bytes`, `reline_error_message`,
  `waifu2x_install_error_message` (the two stores' failure texts, shared with the launcher).
- `hf_token_row.rs`: `HfTokenControl`, `HfTokenAction`, `HfTokenView`, `draw_hf_token_row`,
  `token_save_button_label`, `gated_button`.

## Contracts and invariants
- The GUI thread never stats a file or touches the network here: `poll` drains a channel and
  reads a mutex slot; status probes, jobs and access checks run on worker threads.
- A panel prices what travels: `remaining_bytes` subtracts what a status answer says is on disk and
  what `ms_sysprobe::ai_models::seed::reusable_bytes` says a catalog twin provides; the status
  worker reads that figure beside each probe. A spec with nothing left to transfer has no access
  line and no access check, in the panel or in the job: a repository cannot refuse what does not
  travel. `download_label_for_statuses` gets no such figure: its caption names the same button with
  the size before reuse.
- One job at a time per process, no queue; a second bundle's block shows it as `OtherDownload`
  (also a delete of the shown bundle, which has no state of its own), and a second `start` gets
  `StartError::Busy` naming what runs. A start refused for a job the view had not seen yet leaves
  that text as the bundle's notice.
- `running_job()` is the process's one job; `running_job_on(bundle)` is that job only when it
  touches `bundle`. A control an engine closes over its own job reads the latter: a job of
  another model must not close it.
- `JobTarget::Leftovers` is delete only; a scan's list is removable because scan and removal
  share `disk_scan_roots`. `JobTarget::Reline` and `Waifu2x` take Download and Delete: nothing pins
  a Reline model, and the waifu2x archive is verified by its install.
- A job survives every controller, tab, launcher and studio teardown. A panicking body frees the
  slot through `FinishGuard` and finishes as failed. A delete is not cancellable.
- `JobService` resolves no root: the job bodies do, on the job thread (`ms_config::data_dir()` is
  uncached). Its mutex covers field copies only; progress has its own slot.
- Automatic adoption is an ordinary job. One that finds the slot taken stays watched and is not
  recorded as attempted; a user's start during one is refused with text naming it. Adoption is
  cancellable and happens at most once per spec per process, so it cannot starve a user's job.
- `store_revision`: a controller re-probes every known spec when it moves, keeping the old state
  until each answer, so a screen that never calls `probe_unknown` still follows the disk. An
  engine that derives more from the disk uses `revision_moved` with its own `seen` value.
- The finished list is capped (`FINISHED_CAP`): a view that slept through more loses notices, not
  truth, because the revision makes it probe again. A new controller inherits the last notices.
- Before a delete, `unload` refuses a model in use and touches nothing then; every registry model
  the backend reads has a `BACKEND_OWNERS` row (test). A new backend model adds its row. One delete
  is one hook call, a whole bundle included (`delete_external_models`), so every refusal comes
  before the first file changes and each model is released once.
- The waifu2x library is the launcher's, above this crate: the launcher registers its owner with
  `set_waifu2x_release_hook`. The hook refuses while a run holds the library and otherwise unloads
  it, first thing, so a refusal leaves the package and its marker alone.
- A controller never waits for its status worker: dropping it sets the stop flag, the worker skips
  what is queued and ends after the probe it is in. Nothing else may join it (GUI thread).
- `--no-ai` is not checked here: it gates starting a download in the UI, never a delete.
- The worker bodies are plain function pointers (`Jobs`, `Adoption`, `AccessCheck`, `JobBodies`)
  and each test controller owns its `JobService`, so the state machine is tested with fakes, no
  filesystem or network, and nothing shared with a parallel test. `Jobs` keeps exactly three
  fields: tests in other crates build it literally.
- The token is never persisted, logged or formatted; the controller keeps a fingerprint only.
- i18n keys keep their `translation.ocr_model.*`, `translation.model_download.*`,
  `translation.ocr_panel.paddle_vl_model_*` and `cleaning.tools.hf_download.*` ids, quoted in the
  `.rs` files (`crates/ms-i18n/tests/key_validation.rs`). Product names and technical tokens in
  `display.rs` are i18n exclusions.
- `test-support` is enabled only from a `[dev-dependencies]` entry.

## Relationships
Depends on `ms-sysprobe`, `ms-widgets`, `ms-config`, `ms-platform`, `ms-theme`, `ms-i18n`,
`ms-log`, `ms-thread`, native-only `ms-download` (the error texts of `display`) and, native-only
for `unload`, `ms-local-ai`, `ms-native-runtime`, `ms-sdcpp`, `ms-backend-ipc`. Never depends on a tab crate. `ms-tab-translation` keeps compatibility
paths (`ocr_model_download`, `model_download_status`, `panels::ocr_model_download`, the last also
re-exporting `external_model_display_name`) that it and `ms-tab-cleaning` import; the cleaning
`engines/shared` module re-exports `hf_token_row`.

## Editing map
- How a model is probed, downloaded, verified or adopted, or how a bundle aggregates:
  `controller.rs`.
- What runs, the slot, finishes, a new job kind or target: `jobs.rs`. A blocking worker that needs
  a model first starts its job and calls `JobService::wait_for` (the launcher's Reline run).
- How a model is released before a delete: `unload.rs`.
- How the block looks or which lines and button it offers: `download_block.rs`.
- How a run's implicit download reads: `status_view.rs`.
- A new catalog spec's name: `display.rs`, and the `translation.ocr_model.*` keys.
- The token row or its worker: `hf_token_row.rs`.
- Tests sit at the end of each file, the service's in `jobs/tests.rs`.
