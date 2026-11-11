# Module: crates/ms-launcher/src/pages/python_deps

## Purpose
The launcher settings page's "Python dependencies" tab: every package of the app's dependency
lists against the program's Python environment (required version, installed version, status)
with per-row "Install" / "Repair" and an "Install / repair all" action, plus a read-only
PyTorch row. Native only (`cfg(not(target_arch = "wasm32"))` in `pages/mod.rs`; the section's
`SECTIONS` row in `ms_settings_ui::settings_shared` carries the same gate). Where
`PlatformFeature::PythonBackend` is unavailable (Android) the body is that notice only.

## Architecture
```text
SettingsPageState.python_deps: PythonDepsState          (mod.rs, GUI thread)
  show(ui, backend, install_type):
    install type changed -> drop report, request scan
    poll_job():  EnvJobHandle::poll FIRST, then drain InstallEvents into the console;
                 end -> JobNotice, EnvironmentChanged if env_may_have_changed
    poll_scan(): try_recv; Disconnected -> scan_lost_error, report dropped
    another env job running (running_env_job) -> no scan, repaint 1 s
    (scan requested || env_job_generation() != scanned generation) && nothing runs
      -> record the generation, worker `launcher-python-deps-scan`:
        ms_installer::python_deps::scan_python_dependencies(program_dir, install type)
    view::draw(ViewInput) -> ViewAction::{Refresh, Repair(RepairSelection)}
      Repair -> env_maintenance::start_env_job(DependencyRepair, "launcher-python-deps-repair",
                run_dependency_repair_worker(program_dir, report.install_type, selection, job, tx))
  -> Some(EnvironmentChanged): the settings page resets its AI computations probe
```

## Files and submodules
- `mod.rs`: `PythonDepsState` (scan worker, repair job, polling, install-type change),
  `PythonDepsOutcome`, the pure end-of-job mapping (`env_may_have_changed`, `job_notice`) and
  its tests.
- `row_view.rs`: GUI-free presentation — `DependencyRow` -> `RowView` (`StatusView`, `Tone`,
  `ActionView`), `TorchRow` -> `TorchRowView`, the localized status / cell / scan-error texts;
  tests for every `SpecStatus` x `RepairAvailability` case.
- `view.rs`: egui drawing — header (busy reason + spinner, Refresh), outcome, install console
  (`install_console::InstallProgressView`), interpreter line, "Install / repair all (N)", and
  the `egui::Grid` (`launcher.settings.python_deps.grid`) with Base / PyTorch-dependent /
  PyTorch groups.

## Contracts and invariants
- No decision is made here: what is required, satisfied, offered and how it is installed come
  from `ms_installer::python_deps` (`SpecStatus`, `RepairAvailability`, `repair_specs`). A
  button exists only for `RepairAvailability::Offered`; "Install" when nothing is installed,
  "Repair" otherwise. A row provided by an interchangeable distribution is OK and never offered.
  `ManagedByTorchUpgrade` rows are greyed with a note naming the PyTorch tab by its live label
  (`settings_page::torch_upgrade_tab_label`, the one owner of that relabel).
- A repair is always an environment job through `env_maintenance::start_env_job` (slot, then
  the backend maintenance lease); it repairs for the install type of the report the user
  clicked on. Every end (result, refused lease, lost thread, refused start) becomes a notice;
  the tab never stays "repairing" or "scanning".
- Staleness has one signal, `ms_installer::python_deps::env_job_generation` (moved by every
  environment-job end, in the slot's own critical section): the tab records it when a scan
  starts and scans again whenever it differs — after its own repair and after a Torch upgrade
  that ran while the tab was not drawn alike. No scan runs while any environment job holds the
  environment. While a scan or any job runs every action button is disabled, the
  reason shown as the header status and as the disabled buttons' hover text.
- A lost scan worker drops the old report, so no action is offered on stale data. A changed
  install type drops the report too (it was classified for the old type).
- Workers wake the GUI themselves on exit (`RepaintOnDrop`, panic included); while this tab's
  repair runs the frame repaints every `PROGRESS_REPAINT` (the installer sends progress without
  waking the GUI). Nothing polls while the tab is not drawn; a job keeps running and its end is
  applied on the next show.
- `--ignore-installed` does not make this tab read-only: like the PyTorch upgrade it acts on
  `ms_config::program_dir()`'s environment.

## Editing map
- Wording, colours or which button / note a row gets: `row_view.rs`.
- Layout of the tab or the table: `view.rs`.
- Worker flow, rescan triggers, what counts as "the environment changed": `mod.rs`.
- What is offered, required or installed: `crates/ms-installer/src/python_deps/` (`report.rs`,
  `repair.rs`), never here.
