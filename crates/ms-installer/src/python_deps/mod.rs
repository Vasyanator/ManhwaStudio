/*
File: crates/ms-installer/src/python_deps/mod.rs

Purpose:
The app's Python dependency set and everything that reads or installs it: the embedded
package list, the status of an environment against it, the pip / uv runner, the
dependency-group install steps, and the launcher's per-package report, repair worker and
environment-job slot.

Main responsibilities:
- re-export the module's API as one flat surface (`crate::python_deps::…`); the submodules
  are private so that their split stays an internal detail.

Notes:
`pub` items are reachable from other crates (`ms_installer::python_deps::…`); the
`pub(crate)` ones serve the installer, repair and update workers (`utils.rs`), the Torch stage
(`torch/stage.rs`) and the `--check-venv` readiness check (`venv_check.rs`); the launcher's
"Python dependencies" tab uses the report, repair and env-job items. PyTorch itself is
owned by `torch/`, the spec grammar by `pip_spec.rs`, process execution by `command_runner.rs`.
*/

mod catalog;
mod env_job;
mod install_steps;
mod repair;
mod report;
mod runner;
mod status;

pub use catalog::required_dependency_specs;
pub use env_job::{EnvJobBusy, EnvJobKind, EnvJobSlot, PythonEnvJob, env_job_generation, running_env_job, try_begin_env_job};
pub(crate) use catalog::{BASE_DEPENDENCIES, TORCH_DEPENDENCIES};
pub(crate) use install_steps::{
    DependencyInstallRequest, ENABLE_PADDLE_CUDA_EXTRA_PACKAGES_INSTALL, PostTorchInstallTarget, constraint_args,
    install_missing_static_dependencies, install_static_python_dependencies, install_torch_python_dependencies,
    uninstall_conflicting_module_distributions,
};
pub use repair::{DependencyRepairError, RepairOutcome, RepairSelection, repair_specs, run_dependency_repair_worker};
pub use report::{
    DependencyGroup, DependencyReport, DependencyRow, DependencyScanError, RepairAvailability, TorchRow, classify_dependencies,
    scan_python_dependencies, torch_row,
};
pub use runner::{PipInstallRunner, resolve_runtime_pip_runner};
pub(crate) use runner::{resolve_uv_executable, run_pip_install_with_retry, run_pip_uninstall_with_retry};
pub use status::{ProvidedBy, SpecStatus, UnverifiableReason, freeze_installed_packages, missing_specs_for_readiness};
pub(crate) use status::missing_dependency_specs;
