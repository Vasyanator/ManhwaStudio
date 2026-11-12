# Module: crates/ms-installer/src/python_deps

## Purpose
The app's Python dependency set and every rule over it: the embedded package list, the status of
an environment against it, the program that installs into it (uv or pip), the steps that
install a dependency group, and the launcher's per-package report, its repair worker and the
process-wide environment-job slot. Shared by the installer, repair and update workers
(`utils.rs`), the Torch stage (`torch/stage.rs`), the `--check-venv` readiness check
(`venv_check.rs`) and, through the `pub` items, other crates (`ms_installer::python_deps::…`;
the launcher's "Python dependencies" settings tab).

## Architecture
```text
catalog   BASE_DEPENDENCIES / TORCH_DEPENDENCIES -> required_dependency_specs(install type)
status    freeze_installed_packages(runner, python) -> {normalized name -> version}
          evaluate_spec(spec, freeze) -> SpecStatus         THE per-spec verdict
          missing_specs_for_readiness(required, freeze)     THE "missing" filter: readiness and
                                                            every install into an existing env
          conflicting_module_distributions / remove_…       cv2 collision decision
runner    resolve_runtime_pip_runner -> PipInstallRunner::{Uv, PythonPip}
          run_pip_install_with_retry / run_pip_uninstall_with_retry (crate::command_runner)
install_steps
          install_missing_static_dependencies = cv2 cleanup -> missing -> group install
          install_static_python_dependencies  = pip/wheel/setuptools upgrade, one spec per command
          install_torch_python_dependencies   = torch extras after the Torch stage
report    classify_dependencies(install type, freeze) -> rows (SpecStatus + RepairAvailability)
          scan_python_dependencies(root, install type) = python + runner + freeze + rows + torch row
env_job   EnvJobSlot / try_begin_env_job -> PythonEnvJob (RAII; one env job per process);
          env_job_generation() moves on every job end (views rescan on a change)
repair    run_dependency_repair_worker(.., &PythonEnvJob, tx) = fresh scan -> repair_specs
          -> torch constraints -> install_missing_static_dependencies per group
```
`mod.rs` re-exports one flat surface; the submodules are private. Pure parts (`catalog`, the
decisions in `status`, `report`'s classification, `repair_specs`) do no I/O;
`freeze_installed_packages`, `runner`, `install_steps`, `scan_python_dependencies` and
`run_dependency_repair_worker` spawn processes and run on worker threads only; `env_job` is
non-blocking and GUI-safe. PyTorch itself is `torch/`'s, the spec grammar
`pip_spec.rs`'s, process execution `command_runner.rs`'s.

## Files and submodules
- `mod.rs`: the re-export surface (`pub` for other crates, `pub(crate)` for the workers).
- `catalog.rs`: the two lists, `required_dependency_specs`, the platform marker rule; tests for
  the install-type rule, spec parsing and the `requirements/*.txt` mirror.
- `status.rs`: freeze parsing and name normalization, `evaluate_spec` / `SpecStatus` and the
  the "missing" filter over it, the interchangeable-distribution families, the
  `cv2` collision decision; tests for all of them.
- `runner.rs`: `PipInstallRunner`, its resolution, `resolve_uv_executable` (also used by the uv
  provisioning in `utils.rs`), the pip install / uninstall commands.
- `install_steps.rs`: `DependencyInstallRequest` and the group install steps with installer
  progress, the pure choice of what an existing environment lacks (`select_missing_specs`, tested
  there), the real `cv2` uninstall, the post-Torch extras and the (disabled) Paddle CUDA step.
- `report.rs`: the launcher report — a `DependencyRow` per applicable spec with its group,
  status and `RepairAvailability`, the read-only `TorchRow`, the worker-only scan and its typed
  `DependencyScanError`; tests for the classification rules.
- `env_job.rs`: `EnvJobSlot`, `PythonEnvJob`, the end generation, the one production slot; tests for exclusivity
  and release on drop and on panic.
- `repair.rs`: `repair_specs` and the blocking `run_dependency_repair_worker` with typed
  `RepairOutcome` / `DependencyRepairError`; tests for the selection rule.

## Contracts and invariants
- The two lists are the ONE owner of the app's package set; PyTorch is in neither. The
  gitignored dev files `requirements/base.txt` / `requirements/torch.txt` mirror them spec for
  spec and in order (comments allowed); `catalog::tests::requirements_files_mirror_installer_lists`
  compares them when they exist. `requirements/torch.txt` names no torch / torchvision, so a dev
  install from it never replaces the PyTorch build the Torch stage chose.
- `required_dependency_specs`: base for `Base` and `None` (never a smaller requirement than
  reality), plus the torch extras for `Full`.
- A version specifier binds EXISTING environments too: `missing_specs_for_readiness` reports a spec
  whose package `pip freeze` does not list OR lists at a version the specifier rejects (PEP 440
  order, local `+…` tags ignored); installing that spec brings the package to the pin (upgrade or
  downgrade). An unparsable spec or installed version counts as missing (logged), never as
  satisfied. Every embedded spec must parse with `pip_spec::Requirement`
  (test `every_embedded_spec_parses`).
- One "missing" view serves readiness AND every install into an existing environment (repair,
  update continuation, launcher repair, all through `install_missing_static_dependencies`):
  `missing_specs_for_readiness`, the strict `SpecStatus::is_missing_strict` rule (one concrete
  distribution per spec) softened to accept any interchangeable distribution of the same Python
  module (`ONNXRUNTIME_DISTRIBUTIONS`, mirroring `ms_sysprobe::ai_install_probe` plus the
  WebGPU build; `OPENCV_DISTRIBUTIONS` for `cv2`) — only for a spec without a version
  specifier — because a working environment built on `onnxruntime-gpu`/`-webgpu`/`-migraphx`
  must not be offered a repair on every launch, and installing the named build beside it would
  put two builds of one module into it. Only a FRESH install (`install_static_python_dependencies`
  over the whole group) installs the platform's concrete distribution unconditionally.
- `evaluate_spec` is the ONE owner of "is this spec satisfied"; the "missing" view and the
  report's rows are filters over `SpecStatus` (`is_missing_for_readiness`, built on
  `is_missing_strict`). `Missing { provided_by: Some(_) }` is exactly the readiness softening;
  `Unverifiable` counts as missing in both rules.
- `RepairAvailability` is the ONE owner of "offered for install" in the launcher: `Offered`
  iff the status is readiness-missing and the group allows it. A row provided by an
  interchangeable distribution is never offered (installing `onnxruntime` beside
  `onnxruntime-gpu` would put two builds of one module into the environment). Torch extras of
  a non-`Full` install are `ManagedByTorchUpgrade` whatever their status; of a `Full` install
  without torch, `NeedsTorchFirst` (no constraints file exists then, so an extra could pull a
  PyPI torch).
- A repair installs only the offered specs of a FRESH scan, through the unchanged
  `install_missing_static_dependencies` (base group, then torch extras, each under the torch
  constraints file), and has no cancel. The caller must hold the environment-job slot (the
  `&PythonEnvJob` parameter) and, in the launcher, the backend maintenance lease as well (slot
  first, then lease; `ms-launcher/src/pages/env_maintenance.rs`). Errors are typed; no
  launcher text is built here.
- The environment-job slot admits one job at a time process-wide (dependency repair, Torch
  upgrade, a launcher Python console session for as long as its shell runs): `try_begin` never blocks, a refusal names the holder, and dropping the
  `PythonEnvJob` (also by unwinding) frees it and, in the same critical section, advances the
  end generation (`env_job_generation`), the one signal that the environment may have changed.
- `cv2` cleanup (`conflicting_module_distributions`, run by `install_missing_static_dependencies`
  before the "missing" filter, so for every install into an existing environment): when the
  required `opencv-python-headless` meets another `OPENCV_DISTRIBUTIONS` member, EVERY installed
  member is removed (shared files were overwritten), so the required one is missing again and
  the install pass reinstalls it. The onnxruntime family is
  never cleaned (a GPU build is a user choice).
- `dependency_marker_matches_current_platform` understands exactly the two
  `platform_system == / != "Windows"` markers used by the embedded lists and treats anything else
  as "applies here" (fail-open: an unnecessary install, never a false readiness). A dependency
  with a different marker requires extending that function.
- A group install passes the caller's `-c` constraints file (the installed torch,
  `torch::write_torch_constraints`) on the pip / wheel / setuptools upgrade and on every spec;
  a fresh install's base step, which runs before any torch, passes none. The disabled Paddle CUDA
  step (own index, `--no-deps`) takes no constraints.
- `install_missing_static_dependencies` skips a request with nothing missing entirely,
  including the pip / wheel / setuptools upgrade.
- Commands retry through `crate::command_runner::run_command_with_retry` with the per-call-site
  attempt budget in `RetryRun` (every command of `install_steps.rs`, the pip / wheel / setuptools
  upgrade included, uses its one `PIP_COMMAND_ATTEMPTS`); cancel is honoured before attempts and in the backoff, never
  inside a running pip / uv.

## Editing map
- Add, remove or pin a package: `catalog.rs` (`BASE_DEPENDENCIES` / `TORCH_DEPENDENCIES`), then
  mirror `requirements/*.txt`; a new marker form also needs
  `dependency_marker_matches_current_platform`.
- Change what counts as installed or missing, or a family of interchangeable distributions:
  `status.rs` (`evaluate_spec`).
- Change which rows the launcher offers for repair, or the row data: `report.rs`
  (`repair_availability`); which specs a repair installs and how: `repair.rs`.
- Add another job that modifies the Python environment: an `EnvJobKind` variant in
  `env_job.rs`, taken by its caller before the job starts.
- Change how uv / pip is found or invoked: `runner.rs`.
- Change the order, progress or constraints of a group install: `install_steps.rs`.
- Change which group a worker installs when: the worker in `utils.rs` or `torch/stage.rs`.
