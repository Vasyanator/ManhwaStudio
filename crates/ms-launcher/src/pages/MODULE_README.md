# Module: crates/ms-launcher/src/pages

## Purpose
Fullscreen page workflows used inside the Rust launcher shell before a project is opened. These
pages cover opening existing chapters, importing/exporting `.mschapter` archives, and editing
launcher-wide settings.

## Architecture
`LauncherApp` owns page instances, routing, transitions, detached window lifecycle, and final
launcher outcomes. Page modules render focused workflows and return `PageNavAction` values through
`base.rs`; they do not start the editor, updater, or installer directly.

Each state type follows the same pattern: store input/status fields, start a worker by keeping an
`mpsc::Receiver`, poll that receiver from `show`, and return a typed navigation action when the
root launcher needs to react. Filesystem scans, archive work, project validation, Python probes,
installer preflights, shell I/O, and system probes run on workers and request repaint when new
state arrives.

## Files and submodules
- `mod.rs`: module declarations for the launcher page stack.
- `base.rs`: shared slide/fade transition runtime, clipped page layer creation, common page shell,
  back button, and `PageNavAction`.
- `open_page.rs`: projects-root title/chapter scanning, `_unsaved` chapter detection, project
  validation through `ProjectValidationState`, open selection creation, last opened title
  persistence, and per-title last opened chapter persistence in `user_config.json`. Also the
  chapter storage-format banner: the validation worker adds
  `project_scan::chapter_storage_report` (committed + `_unsaved` owned documents), and a
  chapter not in `default_format()` gets a Convert offer run on the `launcher-chapter-convert`
  worker (`project_scan::convert_chapter_storage`). The same worker parses the title's
  unsaved session (`project_scan::damaged_unsaved_documents`); a damaged session disables
  Restore, names the damaged files, and offers only the discard path ("Discard session and
  open" = plain Open, which deletes `{chapter}_unsaved`). Committed-tree damage stays a
  non-discardable warning. Nothing is deleted without that explicit click.
  Intended contract: a title keeps at most ONE unsaved session. The banner names the chapter it
  belongs to (`project_scan::find_unsaved_chapter`), and a plain Open of ANY chapter of that
  title discards that session first, whichever chapter is selected — opening something else
  is the user's choice to drop it. Do not narrow the discard to the selected chapter.
- `import_page.rs`: `.mschapter` metadata read, editable target title/chapter form, archive
  extraction into the projects root, safe path validation, and optional open-after-import action.
- `export_page.rs`: title/chapter selection, project refresh, compression preset selection, and
  `tar + zstd` archive creation for `.mschapter` export.
- `settings_page.rs`: launcher settings tabs, AI package probes, `General.ai_install_type` reconciliation, PyTorch/full-dependency upgrade
  flow (an environment job `EnvJobKind::TorchUpgrade` through `env_maintenance`; the choice is disabled while another
  environment job runs; its choice step draws the installer's shared `ms_installer::torch::draw_torch_choice`), and the Python environment console view
  (its session is `python_console.rs`; the tab never starts it by itself: Start / Stop buttons and a notice that the AI backend is stopped meanwhile). The tab set, ordering, tab labels, and
  the shared General/AiBackend/Tutorials sections come from the shared section registry
  (`crate::settings_shared`): `active_tab` is a `SettingsSectionId`, the vertical tab sidebar (`show_sidebar`, left of the
  section content, below the title; tabs in their own `ScrollArea`, "Save log" pinned under it)
  iterates `sections_for(SettingsSurface::Launcher)`, and the three shared "double-interface"
  panels are owned as one `SharedSettingsPanels`. The dynamic TorchUpgrade hide/relabel logic is
  applied inline in the sidebar. Overlong tab labels scroll as `ms_widgets` marquees. The launcher-exclusive sections (AiComputations/TorchUpgrade/PythonEnvironment)
  keep their local renderers here; SystemInfo is `system_info/` and PythonDependencies `python_deps/` (states owned by the page). Section content scrolls in one content-column `ScrollArea`,
  except the PythonEnvironment console: it fills the column itself (command row + hint pinned
  bottom-up, output frame with its own stick-to-bottom scroll taking the rest) and drops back
  into the column scroll as a fixed-height block only when the column is shorter than
  `CONSOLE_MIN_HEIGHT + CONSOLE_BOTTOM_BLOCK_RESERVE`. The `ProjectsRootChanged` invariant is unchanged — a saved
  projects root is still emitted as `PageNavAction::ProjectsRootChanged` (mapped from the shared
  General section's outcome). The page also OWNS the launcher's `SettingsWarnings` (started on
  the entry's first frame by `LauncherApp::poll_workers`): it passes the set to the shared
  panes (item badges), paints each tab's worst level as a corner badge in
  `show_tab_button_impl` (`highlighted` there is the unrelated amber upgrade-tab look), and
  rechecks the units named by every `SettingChange` the panes report.
- `env_maintenance.rs` (native only): the ONE place a launcher job that modifies the program's
  Python environment starts. `start_env_job(kind, backend, thread_name, ctx, work)` takes the
  process-wide env-job slot on the GUI thread (busy -> `EnvJobStartError::Busy`, nothing runs),
  spawns the job thread, takes the backend maintenance lease there (holder from `holder_for(kind)`),
  runs `work(&PythonEnvJob)`, releases lease then slot, sends the result and wakes the GUI.
  `EnvJobHandle::poll` answers `Running` / `Finished(Result<T, EnvJobError>)`; a refused lease is
  `EnvJobError::Maintenance`, a thread that died without a result `EnvJobError::WorkerLost`.
- `python_console.rs` (native only): one Python environment console session as ONE environment
  job (`EnvJobKind::PythonConsole`) for the whole time its shell runs, because any command may
  change the environment. `ConsoleSession::start` takes the slot on the GUI thread (busy ->
  refused, naming the running job); the job thread takes the backend lease, then spawns the shell
  (`ConsoleShell`, implemented by `settings_page.rs`), forwards commands, and on Stop, a dropped
  `ConsoleSession` (page close, launcher exit, app exit) or the shell's own exit ends the shell's
  process tree; `env_maintenance` then releases the lease, then the slot. Dropping the session
  also kills the tree at once from the GUI thread (`TreeKiller`, non-blocking), because the
  process may exit before the job thread runs again.
- `shell_tree.rs` (native only): `ShellTree`, the console shell as the root of its own process
  tree (unix: own process group; Windows: a kill-on-close job object). `end` signals the tree
  (unix SIGTERM, bounded wait, SIGKILL, bounded wait; Windows `TerminateJobObject`, bounded wait
  for zero active processes) and reaps the shell; its `Drop` does the same when `end` was not
  called (panic unwind), so the lease is never released over a running tree. Limits: a process
  that leaves the group (`setsid`) escapes; one owned by another user (`sudo`) cannot be
  signalled (EPERM) and survives, logged after the bounded waits; on Windows a process the
  shell starts before its job assignment escapes. The Windows job code mirrors
  `ms_sysprobe::python_manager`'s, whose job cannot be terminated or queried from outside.
- `install_console.rs` (native only): `InstallProgressView`, the shared stage / overall progress
  bars and installer console fed by `InstallEvent`s (`apply` hands non-progress events back);
  drawn by the Torch upgrade and by every other tab that runs an installer worker.
- `python_deps/` (native only): the Python dependencies tab (`PythonDepsState`, owned by the
  settings page) — per-package status of the program's Python environment from
  `ms_installer::python_deps::scan_python_dependencies` (worker `launcher-python-deps-scan`) and
  per-row / "all" install-repair as an `EnvJobKind::DependencyRepair` environment job; see
  `python_deps/MODULE_README.md`. A repair that may have changed the environment is reported as
  `PythonDepsOutcome::EnvironmentChanged`, on which the page resets its AI computations probe.
- `system_info/` (native only): the System info tab — hardware facts, graphics adapters and
  the AI acceleration this machine gets, plus a "Copy report" plain-text export. One
  `launcher-system-info-probe` worker per (re)fresh; see `system_info/MODULE_README.md`.
- `system_registration.rs` (Windows and Linux only): the System registration tab
  (`SystemRegistrationState`, owned by the settings page). Lists the OS records of this copy as
  `ms_os_integration::report::probe` judged them (worker `system-registration-probe`, on first
  show, after every action and on refresh) and runs the actions
  `ms_os_integration::actions::allowed_actions` offers (worker `system-registration-action`:
  in-process `actions::apply`, plus on Windows `windows::elevation::apply_elevated` for
  all-users records of an unelevated process; a mixed batch is split). Row badges reuse the
  warning set (`settings_warnings::registration_key`), record names
  `settings_warnings::registration_record`, error texts the crate's `user_message`s.

## Contracts and invariants
- Page UI must stay responsive. Do not perform project scans, archive traversal, compression,
  Python probing, command execution, or installer work inside frame drawing.
- Page actions are routed by `LauncherApp`; pages must not launch the editor, updater, installer,
  or detached new-project window directly.
- Project root changes must be returned as `PageNavAction::ProjectsRootChanged` so `LauncherApp`
  can refresh every page and detached window that caches the root.
- A storage-mode switch started from the settings page is reported, once its conversion job
  finished, as `PageNavAction::StorageModeChanged` (mapped from the shared General outcome);
  `LauncherApp::apply_storage_mode` is the refresh hook for format-dependent page state.
  It calls `OpenPageState::revalidate_selection` so the chapter-format banner is re-probed.
- Chapter storage format: a chapter keeps its format across a mode switch and stays openable
  when it mismatches; converting it is only an explicit user action. Open/Restore are disabled
  while the chapter conversion runs, Convert is disabled while the process-wide
  `storage_mode_job` runs (that job moves `default_format()`, the conversion target), and an
  unreadable document replaces the Convert offer with a warning. The chapter worker holds a
  `storage_mode_job::ChapterConversionLease` (taken before the target is read, released before
  the result is sent), so the global switch is refused and its radio disabled meanwhile.
- Settings warnings: every write of a checked setting must reach
  `SettingsPageState::recheck_warnings` (the shared panes report theirs through
  `changed_settings` / `take_landed_changes`; a launcher-side writer calls it directly). The
  checks themselves run only on the `settings-warnings` worker, never in `show`.
- The settings page delivers every action a frame produced (e.g. a saved projects root AND a
  finished storage switch): extras are queued and returned one per frame, in order.
- System registration: the tab only PRESENTS `ms_os_integration` rules (broken = `badge_worthy`,
  actions = `allowed_actions`, confirmation = `needs_confirmation`, elevation =
  `requires_elevation`); it never decides one itself. One worker at a time, every button
  disabled meanwhile; a failed probe drops the old report so no action runs on stale data;
  under `--ignore-installed` (`LauncherHost::ignore_installed`) it is read-only. EVERY end of an
  action batch (success, failure, declined UAC prompt, lost worker) and every refresh returns
  `true` from `show`, and the settings page rechecks `SettingChange::SystemRegistration`.
- Settings sidebar: the section content keeps exactly one vertical `ScrollArea` of its own
  (sections nest theirs inside it as before); the sidebar's scroll clip carries a content margin
  (`SIDEBAR_CLIP_INSET`) so tab hover expansion and corner warning badges are never cut off.
- Environment jobs: any launcher code that changes the program's Python environment runs through
  `env_maintenance::start_env_job` — slot first (non-blocking, GUI thread), lease second (job
  thread), the lease released before the slot; never take either by hand. Installer workers that
  modify the environment take `&PythonEnvJob` as proof. Every end of a job (result, refused lease,
  lost thread, failed spawn) reaches the tab as an error or result: no tab stays Running.
- Notice banners (one text + at most one action) use `theme::notice_banner` with a stable
  `id_salt`; do not hand-roll another `Frame`.
- `PageNavAction::OpenProject` must carry an `OpenProjectSelection` that has passed launcher-side
  validation.
- Import must reject unsafe archive paths and preserve explicit user-facing errors plus diagnostic
  log messages.
- Settings probes and consoles must use shared runtime helpers such as `python_manager`,
  `ms_sysprobe::system_facts` and the installer / native-runtime owners; do not duplicate
  Python, hardware or GPU discovery in page UI code.

## Editing map
- To add a launcher-level navigation action, edit `base.rs`, update affected page states, and handle
  the action in `crates/ms-launcher/src/app.rs`.
- To change project opening, edit `open_page.rs`.
- To change archive import/export, edit `import_page.rs` or `export_page.rs`.
- To change global launcher settings, environment probes, AI install-type reconciliation, Torch
  upgrade UI, or the Python console, edit `settings_page.rs`.
- To change how an environment job is admitted, stops the backend or reports its end, edit
  `env_maintenance.rs`; the progress bars and console of installer runs, `install_console.rs`.
- To change what the System info tab shows or how it words it, edit `system_info/report.rs`;
  a new hardware fact belongs in `ms_sysprobe::system_facts`, never in the page.
- To change the Python dependencies tab's wording or layout, edit `python_deps/row_view.rs` /
  `python_deps/view.rs`; what counts as missing, offered or installed belongs to
  `crates/ms-installer/src/python_deps/`.
- To change the System registration tab's layout, texts or worker flow, edit
  `system_registration.rs`; what is broken, which actions exist and how they run belong to
  `crates/ms-os-integration` (`report.rs`, `actions.rs`).
