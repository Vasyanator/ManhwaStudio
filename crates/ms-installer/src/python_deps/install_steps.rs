/*
File: crates/ms-installer/src/python_deps/install_steps.rs

Purpose:
Installs groups of embedded Python dependencies into an environment, reporting progress on
the installer event channel.

Main responsibilities:
- install a dependency group one spec per command, after upgrading pip / wheel / setuptools,
  every command under the optional `-c` torch constraints file
  (`install_static_python_dependencies`);
- install only what an existing environment lacks (`install_missing_static_dependencies`:
  colliding `cv2` distributions removed first, then the strict missing set);
- the real uninstall of colliding `cv2` distributions
  (`uninstall_conflicting_module_distributions`, also used by the update continuation);
- the torch-dependent extras after the Torch stage, plus the (disabled) Paddle CUDA packages
  (`install_torch_python_dependencies`).

Notes:
Worker-thread only. The workers in `utils.rs` and `torch/stage.rs` sequence these steps and
own the overall progress ranges; the decisions (which specs, which are missing, which
distributions collide) come from `catalog.rs` and `status.rs`.
*/

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;

use super::catalog::TORCH_DEPENDENCIES;
use super::runner::{PipInstallRunner, run_pip_install_with_retry, run_pip_uninstall_with_retry};
use super::status::{missing_dependency_specs, remove_conflicting_module_distributions};
use crate::command_runner::RetryRun;
use crate::install::InstallEvent;
use crate::utils::{lerp, send_console_line, send_progress};

/// Paddle's CUDA 12.6 wheel index, read only by `install_cuda_paddle_packages`.
const PADDLE_CU126_INDEX_URL: &str = "https://www.paddlepaddle.org.cn/packages/stable/cu126/";
/// Gate of the Paddle CUDA packages after a CUDA Torch stage (`install_cuda_paddle_packages`);
/// currently off, so no install path runs them.
pub(crate) const ENABLE_PADDLE_CUDA_EXTRA_PACKAGES_INSTALL: bool = false;

/// Installs only the dependencies of `request` that `installed` does not provide, or provides
/// at a version outside the spec's pin (see [`missing_dependency_specs`]), after uninstalling
/// distributions that collide with one of them on a module
/// ([`super::status::conflicting_module_distributions`]; the required one is then reinstalled).
///
/// `installed` is a `pip freeze` snapshot (see [`super::freeze_installed_packages`]). When
/// nothing is missing the request is skipped entirely — including the pip/wheel
/// upgrade [`install_static_python_dependencies`] performs — and the stage is
/// reported as complete.
pub(crate) fn install_missing_static_dependencies(
    request: DependencyInstallRequest<'_>,
    installed: &HashMap<String, String>,
) -> Result<(), String> {
    let installed = uninstall_conflicting_module_distributions(
        request.pip_runner,
        request.python_exe,
        request.root_dir,
        request.dependencies,
        installed,
        request.tx,
        request.cancel,
    )?;
    let missing = missing_dependency_specs(request.dependencies, &installed);
    if missing.is_empty() {
        send_progress(
            request.tx,
            1.0,
            t!("installer.utils.python_deps_current_status"),
            request.overall_end,
            t!("installer.utils.deps_current_status"),
        );
        return Ok(());
    }
    install_static_python_dependencies(DependencyInstallRequest {
        dependencies: &missing,
        ..request
    })
}

/// Runs [`remove_conflicting_module_distributions`] with the real pip / uv uninstall,
/// reporting the step on `tx`.
///
/// # Errors
/// The localized cancel text or the last output of the failed uninstall command.
pub(crate) fn uninstall_conflicting_module_distributions(
    pip_runner: &PipInstallRunner,
    python_exe: &Path,
    root_dir: &Path,
    required: &[&str],
    installed: &HashMap<String, String>,
    tx: &mpsc::Sender<InstallEvent>,
    cancel: &AtomicBool,
) -> Result<HashMap<String, String>, String> {
    remove_conflicting_module_distributions(required, installed, |names| {
        send_console_line(tx, format!("[Deps] removing colliding cv2 distributions: {}", names.join(", ")));
        if tx.send(InstallEvent::Step(t!("installer.utils.removing_conflicting_opencv_status").to_string())).is_err() {
            ms_log::runtime_log::log_warn("[Deps] installer window gone; removing colliding cv2 distributions without a status line");
        }
        run_pip_uninstall_with_retry(
            pip_runner,
            python_exe,
            root_dir,
            names,
            RetryRun { action_name: t!("installer.utils.remove_conflicting_opencv_action"), attempts: 3, tx: Some(tx), cancel },
        )
    })
}

/// One dependency-group install: the target environment, the event sink, the specs to install,
/// their constraints and the slice of the overall progress bar (`overall_start..overall_end`).
pub(crate) struct DependencyInstallRequest<'a> {
    pub(crate) root_dir: &'a Path,
    pub(crate) pip_runner: &'a PipInstallRunner,
    pub(crate) python_exe: &'a Path,
    pub(crate) tx: &'a mpsc::Sender<InstallEvent>,
    /// Checked before every pip command and during its retry backoff.
    pub(crate) cancel: &'a AtomicBool,
    pub(crate) label: &'a str,
    pub(crate) dependencies: &'a [&'a str],
    /// `-c` constraints file passed to every install of the request (the installed torch
    /// pins, `torch::write_torch_constraints`); `None` when no torch is installed.
    pub(crate) constraints: Option<&'a Path>,
    pub(crate) overall_start: f32,
    pub(crate) overall_end: f32,
}

/// The environment a post-torch dependency install targets
/// ([`install_torch_python_dependencies`]).
pub(crate) struct PostTorchInstallTarget<'a> {
    pub(crate) root_dir: &'a Path,
    pub(crate) pip_runner: &'a PipInstallRunner,
    pub(crate) python_exe: &'a Path,
    pub(crate) tx: &'a mpsc::Sender<InstallEvent>,
    /// Checked before every pip command and during its retry backoff.
    pub(crate) cancel: &'a AtomicBool,
    /// `-c` constraints file pinning the installed torch (`torch::write_torch_constraints`).
    pub(crate) constraints: Option<&'a Path>,
}

/// The `-c <file>` arguments for `constraints` (empty for `None`).
pub(crate) fn constraint_args(constraints: Option<&Path>) -> Vec<String> {
    constraints
        .map(|path| vec!["-c".to_string(), path.to_string_lossy().into_owned()])
        .unwrap_or_default()
}

/// Upgrades pip / wheel / setuptools, then installs `request.dependencies` one spec per
/// command, every command under `request.constraints`; progress maps onto the request range.
///
/// # Errors
/// The localized cancel text or the last output of the failed install command.
pub(crate) fn install_static_python_dependencies(request: DependencyInstallRequest<'_>) -> Result<(), String> {
    let DependencyInstallRequest {
        root_dir,
        pip_runner,
        python_exe,
        tx,
        cancel,
        label,
        dependencies,
        constraints,
        overall_start,
        overall_end,
    } = request;
    let constraint_args = constraint_args(constraints);
    let with_constraints = |args: &[&str]| -> Vec<String> {
        args.iter().map(|arg| (*arg).to_string()).chain(constraint_args.iter().cloned()).collect()
    };
    let total_units = (dependencies.len() + 1).max(1) as f32;

    let _ = tx.send(InstallEvent::Step(
        t!("installer.utils.updating_pip_status").to_string(),
    ));
    send_progress(
        tx,
        0.0,
        t!("installer.utils.updating_pip_stage"),
        overall_start,
        tf!("installer.utils.stage_installing_label", label = label),
    );
    let upgrade_args = with_constraints(&["--upgrade", "pip", "wheel", "setuptools"]);
    run_pip_install_with_retry(
        pip_runner,
        python_exe,
        root_dir,
        &upgrade_args.iter().map(String::as_str).collect::<Vec<_>>(),
        RetryRun { action_name: t!("installer.utils.update_pip_action"), attempts: 1, tx: Some(tx), cancel },
    )?;

    let mut completed_units = 1.0;
    send_progress(
        tx,
        completed_units / total_units,
        t!("installer.utils.update_pip_done_status"),
        lerp(overall_start, overall_end, completed_units / total_units),
        tf!("installer.utils.stage_installing_label", label = label),
    );

    for dep in dependencies {
        let stage_start = completed_units / total_units;
        let _ = tx.send(InstallEvent::Step(tf!("installer.utils.installing_dep_status", dep = dep)));
        send_progress(
            tx,
            stage_start,
            tf!("installer.utils.install_short_dep_status", dep = dep),
            lerp(overall_start, overall_end, stage_start),
            tf!("installer.utils.stage_installing_label", label = label),
        );

        let dep_args = with_constraints(&[*dep]);
        run_pip_install_with_retry(
            pip_runner,
            python_exe,
            root_dir,
            &dep_args.iter().map(String::as_str).collect::<Vec<_>>(),
            RetryRun { action_name: &tf!("installer.utils.install_dep_action", dep = dep), attempts: 3, tx: Some(tx), cancel },
        )?;

        completed_units += 1.0;
        let ratio = completed_units / total_units;
        send_progress(
            tx,
            ratio,
            tf!("installer.utils.installed_dep_status", dep = dep),
            lerp(overall_start, overall_end, ratio),
            tf!("installer.utils.stage_installing_label", label = label),
        );
    }

    Ok(())
}

/// Installs the torch-dependent extras (`TORCH_DEPENDENCIES`) one spec per call after the
/// Torch stage, each under `target.constraints`, plus the Paddle CUDA packages when
/// `install_cuda_extra_packages`; progress maps onto `overall_range`.
///
/// # Errors
/// The localized cancel text or the last output of the failed install command.
pub(crate) fn install_torch_python_dependencies(
    target: &PostTorchInstallTarget<'_>,
    install_cuda_extra_packages: bool,
    overall_range: (f32, f32),
) -> Result<(), String> {
    let PostTorchInstallTarget { root_dir, pip_runner, python_exe, tx, cancel, constraints } = *target;
    let (overall_start, overall_end) = overall_range;
    install_static_python_dependencies(DependencyInstallRequest {
        root_dir,
        pip_runner,
        python_exe,
        tx,
        cancel,
        label: t!("installer.utils.torch_deps_label"),
        dependencies: TORCH_DEPENDENCIES,
        constraints,
        overall_start,
        overall_end: if install_cuda_extra_packages {
            lerp(overall_start, overall_end, 0.88)
        } else {
            overall_end
        },
    })?;

    if install_cuda_extra_packages {
        install_cuda_paddle_packages(
            root_dir,
            pip_runner,
            python_exe,
            tx,
            lerp(overall_start, overall_end, 0.88),
            overall_end,
            cancel,
        )?;
    }

    Ok(())
}

fn install_cuda_paddle_packages(
    root_dir: &Path,
    pip_runner: &PipInstallRunner,
    python_exe: &Path,
    tx: &mpsc::Sender<InstallEvent>,
    overall_start: f32,
    overall_end: f32,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let cuda_packages = ["paddlepaddle-gpu==3.3.0", "nvidia-cuda-cccl-cu12"];
    let _ = tx.send(InstallEvent::Step(
        t!("installer.utils.installing_paddle_cuda_status").to_string(),
    ));
    send_progress(
        tx,
        0.0,
        tf!("installer.utils.installing_two_packages_status", cuda_packages = cuda_packages[0], cuda_packages_2 = cuda_packages[1]),
        overall_start,
        t!("installer.utils.stage_paddle_cuda"),
    );
    run_pip_install_with_retry(
        pip_runner,
        python_exe,
        root_dir,
        &[
            "--no-deps",
            "--index-url",
            PADDLE_CU126_INDEX_URL,
            cuda_packages[0],
            cuda_packages[1],
        ],
        RetryRun { action_name: t!("installer.utils.install_paddle_cuda_action"), attempts: 3, tx: Some(tx), cancel },
    )?;
    send_progress(
        tx,
        1.0,
        t!("installer.utils.paddle_cuda_installed_status"),
        overall_end,
        t!("installer.utils.paddle_cuda_stage_done_status"),
    );
    Ok(())
}
