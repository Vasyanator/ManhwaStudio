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
  colliding `cv2` distributions removed first, then the readiness-missing set, so a module an
  interchangeable distribution already provides gets no second build);
- the choice of those specs (`select_missing_specs`, pure around an injected uninstall) and the
  real uninstall of colliding `cv2` distributions (`uninstall_colliding_distributions`);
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
use super::status::{missing_specs_for_readiness, remove_conflicting_module_distributions};
use crate::command_runner::RetryRun;
use crate::install::InstallEvent;
use crate::utils::{lerp, send_console_line, send_progress, send_step};

/// Paddle's CUDA 12.6 wheel index, read only by `install_cuda_paddle_packages`.
const PADDLE_CU126_INDEX_URL: &str = "https://www.paddlepaddle.org.cn/packages/stable/cu126/";
/// Gate of the Paddle CUDA packages after a CUDA Torch stage (`install_cuda_paddle_packages`);
/// currently off, so no install path runs them.
pub(crate) const ENABLE_PADDLE_CUDA_EXTRA_PACKAGES_INSTALL: bool = false;
/// Attempt budget of every pip / uv command of this file (`RetryRun::attempts`): each one may
/// hit the network (PyPI, an index), so a transient failure is retried with the capped backoff
/// of `command_runner::run_command_with_retry` (PROJECT_RULES "Network downloads").
const PIP_COMMAND_ATTEMPTS: usize = 3;

/// Installs only the dependencies of `request` that `installed` does not provide, or provides
/// at a version outside the spec's pin, after uninstalling distributions that collide with one
/// of them on a module ([`super::status::conflicting_module_distributions`]; the required one is
/// then reinstalled).
///
/// "Does not provide" is [`missing_specs_for_readiness`], the rule the readiness check and the
/// launcher's `RepairAvailability::Offered` are built on: an unpinned spec whose module an
/// interchangeable distribution already provides (`onnxruntime` beside `onnxruntime-gpu`) is
/// NOT installed, because a second build of one module would overwrite the first. The one
/// exception, the `cv2` family, is resolved before the filter by the collision cleanup, which
/// removes every family member, so the required build is then missing and reinstalled.
/// Every caller (environment repair, update continuation, launcher repair) installs through
/// here, so "what a repair installs" and "what readiness reports" cannot drift apart.
///
/// `installed` is a `pip freeze` snapshot (see [`super::freeze_installed_packages`]). When
/// nothing is missing the request is skipped entirely — including the pip/wheel
/// upgrade [`install_static_python_dependencies`] performs — and the stage is
/// reported as complete.
///
/// # Errors
/// The localized cancel text or the last output of the failed uninstall / install command.
pub(crate) fn install_missing_static_dependencies(
    request: DependencyInstallRequest<'_>,
    installed: &HashMap<String, String>,
) -> Result<(), String> {
    let missing = select_missing_specs(request.dependencies, installed, |names| {
        uninstall_colliding_distributions(request.pip_runner, request.python_exe, request.root_dir, names, request.tx, request.cancel)
    })?;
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

/// The specs of `dependencies` to install into the environment `installed` describes: the
/// colliding `cv2` distributions are removed first through `uninstall`
/// ([`remove_conflicting_module_distributions`]), then [`missing_specs_for_readiness`] runs on
/// the remaining snapshot. Pure apart from `uninstall`; in `dependencies` order.
///
/// # Errors
/// The error of `uninstall`; nothing is selected then.
fn select_missing_specs<'a>(
    dependencies: &[&'a str],
    installed: &HashMap<String, String>,
    uninstall: impl FnOnce(&[String]) -> Result<(), String>,
) -> Result<Vec<&'a str>, String> {
    let remaining = remove_conflicting_module_distributions(dependencies, installed, uninstall)?;
    Ok(missing_specs_for_readiness(dependencies, &remaining))
}

/// Uninstalls the colliding distributions `names` with the real pip / uv uninstall, reporting
/// the step on `tx` (the `uninstall` of [`select_missing_specs`]).
///
/// # Errors
/// The localized cancel text or the last output of the failed uninstall command.
fn uninstall_colliding_distributions(
    pip_runner: &PipInstallRunner,
    python_exe: &Path,
    root_dir: &Path,
    names: &[String],
    tx: &mpsc::Sender<InstallEvent>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    send_console_line(tx, format!("[Deps] removing colliding cv2 distributions: {}", names.join(", ")));
    if tx.send(InstallEvent::Step(t!("installer.utils.removing_conflicting_opencv_status").to_string())).is_err() {
        ms_log::runtime_log::log_warn("[Deps] installer window gone; removing colliding cv2 distributions without a status line");
    }
    run_pip_uninstall_with_retry(
        pip_runner,
        python_exe,
        root_dir,
        names,
        RetryRun { action_name: t!("installer.utils.remove_conflicting_opencv_action"), attempts: PIP_COMMAND_ATTEMPTS, tx: Some(tx), cancel },
    )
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

    send_step(tx, t!("installer.utils.updating_pip_status"));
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
        RetryRun { action_name: t!("installer.utils.update_pip_action"), attempts: PIP_COMMAND_ATTEMPTS, tx: Some(tx), cancel },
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
        send_step(tx, tf!("installer.utils.installing_dep_status", dep = dep));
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
            RetryRun { action_name: &tf!("installer.utils.install_dep_action", dep = dep), attempts: PIP_COMMAND_ATTEMPTS, tx: Some(tx), cancel },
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
    send_step(tx, t!("installer.utils.installing_paddle_cuda_status"));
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
        RetryRun { action_name: t!("installer.utils.install_paddle_cuda_action"), attempts: PIP_COMMAND_ATTEMPTS, tx: Some(tx), cancel },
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use ms_config::AiInstallType;

    use super::select_missing_specs;
    use crate::python_deps::catalog::{BASE_DEPENDENCIES, required_dependency_specs};

    /// A `pip freeze` style snapshot keyed by the normalized names the real parser produces
    /// (every name below is already normalized).
    fn installed_map(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries.iter().map(|(name, version)| ((*name).to_string(), (*version).to_string())).collect()
    }

    /// The platform's onnxruntime spec of the base group (`onnxruntime` off Windows,
    /// `onnxruntime-directml` on Windows).
    fn platform_onnxruntime_spec() -> &'static str {
        let wanted = if cfg!(target_os = "windows") { "onnxruntime-directml;" } else { "onnxruntime;" };
        BASE_DEPENDENCIES.iter().copied().find(|dep| dep.starts_with(wanted)).expect("the base group names the platform's onnxruntime build")
    }

    fn never_uninstall(names: &[String]) -> Result<(), String> {
        panic!("nothing collides, yet the stub was asked to uninstall {names:?}")
    }

    /// S-146: an environment built on a GPU onnxruntime must not get the CPU / DirectML build
    /// installed beside it; the other absent base specs still are.
    #[test]
    fn an_interchangeable_onnxruntime_build_is_not_installed_twice() {
        for gpu_build in ["onnxruntime-gpu", "onnxruntime-directml", "onnxruntime-migraphx"] {
            let installed = installed_map(&[(gpu_build, "1.22.0"), ("numpy", "2.1.0")]);
            let selected = select_missing_specs(BASE_DEPENDENCIES, &installed, never_uninstall).expect("nothing to uninstall");
            assert!(
                !selected.contains(&platform_onnxruntime_spec()),
                "{gpu_build} provides the onnxruntime module; selected {selected:?}"
            );
            assert!(selected.contains(&"Pillow"), "an absent base spec is still installed");
            assert!(!selected.contains(&"numpy"), "an installed unpinned spec is never reinstalled");
        }
    }

    #[test]
    fn the_platform_onnxruntime_is_installed_when_no_build_is_present() {
        let selected = select_missing_specs(BASE_DEPENDENCIES, &installed_map(&[]), never_uninstall).expect("nothing to uninstall");
        assert!(selected.contains(&platform_onnxruntime_spec()));
    }

    /// The `cv2` family is the exception: the cleanup removes the older `opencv-python`, after
    /// which the required headless build is missing and selected.
    #[test]
    fn an_old_opencv_build_is_removed_and_the_headless_build_selected() {
        let installed = installed_map(&[("opencv-python", "4.10.0.84")]);
        let mut uninstalled = Vec::new();
        let selected = select_missing_specs(BASE_DEPENDENCIES, &installed, |names| {
            uninstalled.extend_from_slice(names);
            Ok(())
        })
        .expect("the stub uninstall succeeds");
        assert_eq!(uninstalled, vec!["opencv-python".to_string()]);
        assert!(selected.contains(&"opencv-python-headless"));
    }

    /// S-147: the update continuation passes the whole `required_dependency_specs` set of a
    /// `Full` install through the same selection; a provided onnxruntime module is skipped there
    /// too, while absent torch extras are selected.
    #[test]
    fn the_full_required_set_skips_a_provided_module_and_keeps_absent_extras() {
        let required = required_dependency_specs(AiInstallType::Full);
        let installed = installed_map(&[("onnxruntime-gpu", "1.22.0")]);
        let selected = select_missing_specs(&required, &installed, never_uninstall).expect("nothing to uninstall");
        assert!(!selected.contains(&platform_onnxruntime_spec()));
        assert!(selected.contains(&"easyocr==1.7.2") && selected.contains(&"accelerate"));
    }

    #[test]
    fn a_package_outside_its_pin_is_selected_and_a_failed_uninstall_selects_nothing() {
        let installed = installed_map(&[("transformers", "5.20.1")]);
        let selected = select_missing_specs(&["transformers>=4.57.1,<4.58"], &installed, never_uninstall).expect("nothing to uninstall");
        assert_eq!(selected, vec!["transformers>=4.57.1,<4.58"]);

        let installed = installed_map(&[("opencv-python", "4.10.0.84")]);
        let result = select_missing_specs(&["opencv-python-headless"], &installed, |_| Err("uninstall failed".to_string()));
        assert_eq!(result, Err("uninstall failed".to_string()));
    }
}
