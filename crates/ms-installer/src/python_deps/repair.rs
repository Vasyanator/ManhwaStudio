/*
File: crates/ms-installer/src/python_deps/repair.rs

Purpose:
The dependencies tab's repair: installs the rows the report offers for repair (one, or all of
them) into the program's Python environment.

Main responsibilities:
- choose the specs to install from report rows (`repair_specs`, pure);
- the blocking worker (`run_dependency_repair_worker`): a fresh scan of the environment, the
  torch constraints file, then the existing group install step per dependency group.

Notes:
Worker-thread only. The worker takes `&PythonEnvJob` as proof that the environment-job slot is
held; stopping the AI backend (the maintenance lease) is the caller's duty. It offers no cancel,
like the Torch upgrade. Installation reuses `install_steps::install_missing_static_dependencies`
unchanged (cv2 cleanup, the readiness "missing" filter, `-c` constraints), so a repair installs
exactly what the installer's own repair would for those specs.
*/

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;

use ms_config::AiInstallType;
use ms_sysprobe::python_manager;

use super::env_job::PythonEnvJob;
use super::install_steps::{DependencyInstallRequest, install_missing_static_dependencies};
use super::report::{DependencyGroup, DependencyRow, DependencyScanError, RepairAvailability, classify_dependencies};
use super::runner::resolve_runtime_pip_runner;
use super::status::freeze_installed_packages;
use crate::install::InstallEvent;
use crate::torch::write_torch_constraints;
use crate::utils::{send_console_line, send_progress};

/// Which offered rows a repair installs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RepairSelection {
    /// The row whose `DependencyRow::package` equals this name exactly.
    One(String),
    /// Every row the report offers for repair.
    AllOffered,
}

/// What a finished repair did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RepairOutcome {
    /// These specs were installed (base specs first, then torch-dependent extras).
    Installed { specs: Vec<&'static str> },
    /// The fresh scan offered nothing for the selection (the environment changed since the
    /// tab's scan); nothing was run.
    NothingToRepair,
}

/// Why a repair failed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DependencyRepairError {
    /// The fresh scan before installing failed (no install type, no interpreter, failed freeze).
    Scan(DependencyScanError),
    /// The torch constraints file could not be written; carries its localized message.
    Constraints(String),
    /// An uninstall or install command failed; carries its localized message.
    Install(String),
}

/// The specs to install for `selection`: the `spec` of every row whose repair is
/// [`RepairAvailability::Offered`], narrowed to the named package for
/// [`RepairSelection::One`], in row order. Empty when nothing matches (a satisfied, managed or
/// unknown package).
#[must_use]
pub fn repair_specs(rows: &[DependencyRow], selection: &RepairSelection) -> Vec<&'static str> {
    rows.iter()
        .filter(|row| row.repair == RepairAvailability::Offered)
        .filter(|row| match selection {
            RepairSelection::One(package) => row.package == *package,
            RepairSelection::AllOffered => true,
        })
        .map(|row| row.spec)
        .collect()
}

/// Repairs `selection` in the Python environment of the program root `root` for
/// `install_type`, reporting progress and console lines on `tx`.
///
/// Steps: interpreter and runner; a fresh `pip freeze`; [`classify_dependencies`] and
/// [`repair_specs`] (empty -> [`RepairOutcome::NothingToRepair`], nothing run); the torch
/// constraints file from that freeze (none without torch); then
/// `install_missing_static_dependencies` once for the base specs and once for the torch extras
/// of the selection (each skipped when empty; the overall bar is split by spec count), each
/// under the constraints. `_job` proves the environment-job slot is held for the whole call.
///
/// WORKER THREADS ONLY, blocking. No cancel: the commands' retry loops see a flag that never
/// sets, like the Torch upgrade's.
///
/// # Errors
/// [`DependencyRepairError::Scan`] when the install type is `None`, no interpreter is found or
/// the freeze fails; [`DependencyRepairError::Constraints`] when the constraints file cannot be
/// written; [`DependencyRepairError::Install`] when an uninstall or install step fails (the
/// environment may then be partly repaired; a rescan shows its state).
pub fn run_dependency_repair_worker(
    root: PathBuf,
    install_type: AiInstallType,
    selection: RepairSelection,
    _job: &PythonEnvJob,
    tx: &mpsc::Sender<InstallEvent>,
) -> Result<RepairOutcome, DependencyRepairError> {
    match install_type {
        AiInstallType::None => return Err(DependencyRepairError::Scan(DependencyScanError::InstallTypeUnknown)),
        AiInstallType::Base | AiInstallType::Full => {}
    }
    let python_exe = python_manager::resolve_python_executable(&root).map_err(|err| {
        ms_log::runtime_log::log_warn(format!("[Deps] repair in '{}': no Python interpreter: {err}", root.display()));
        DependencyRepairError::Scan(DependencyScanError::PythonNotFound(err))
    })?;
    let pip_runner = resolve_runtime_pip_runner(&root, &python_exe);
    send_console_line(tx, format!("[Deps] Python: {}; installer: {}", python_exe.display(), pip_runner.label()));
    // `freeze_installed_packages` echoes into the UPDATE console type only, so the command is
    // echoed here on the installer channel instead.
    send_console_line(tx, "[Deps] pip freeze");
    let installed = freeze_installed_packages(&pip_runner, &python_exe, &root, None).map_err(|err| {
        ms_log::runtime_log::log_warn(format!("[Deps] repair in '{}': pip freeze failed: {err}", python_exe.display()));
        DependencyRepairError::Scan(DependencyScanError::FreezeFailed(err))
    })?;
    let rows = classify_dependencies(install_type, &installed);
    let specs = repair_specs(&rows, &selection);
    if specs.is_empty() {
        ms_log::runtime_log::log_info(format!("[Deps] repair {selection:?}: nothing offered by the fresh scan"));
        send_progress(tx, 1.0, t!("installer.utils.python_deps_current_status"), 1.0, t!("installer.utils.deps_current_status"));
        return Ok(RepairOutcome::NothingToRepair);
    }
    ms_log::runtime_log::log_info(format!("[Deps] repair {selection:?}: installing {}", specs.join(", ")));
    let constraints = write_torch_constraints(&root, &installed).map_err(DependencyRepairError::Constraints)?;

    let in_group = |group: DependencyGroup| -> Vec<&'static str> {
        rows.iter().filter(|row| row.group == group && specs.contains(&row.spec)).map(|row| row.spec).collect()
    };
    let base = in_group(DependencyGroup::Base);
    let extras = in_group(DependencyGroup::TorchExtras);
    // Overall progress split by spec count; both counts are tiny (the embedded lists), so the
    // ratio is exact enough in `f32`.
    let split = ratio(base.len(), specs.len());
    let never_cancelled = AtomicBool::new(false);
    let groups = [
        (base.as_slice(), t!("installer.utils.base_deps_label"), 0.0, split),
        (extras.as_slice(), t!("installer.utils.torch_deps_label"), split, 1.0),
    ];
    for (dependencies, label, overall_start, overall_end) in groups {
        if dependencies.is_empty() {
            continue;
        }
        // The freeze stays the pre-repair snapshot for the second group: its specs are absent
        // or out of spec there exactly as in the fresh scan, so the "missing" filter keeps them.
        install_missing_static_dependencies(
            DependencyInstallRequest {
                root_dir: &root,
                pip_runner: &pip_runner,
                python_exe: &python_exe,
                tx,
                cancel: &never_cancelled,
                label,
                dependencies,
                constraints: constraints.as_deref(),
                overall_start,
                overall_end,
            },
            &installed,
        )
        .map_err(|err| {
            ms_log::runtime_log::log_error(format!("[Deps] repair {selection:?} failed: {err}"));
            DependencyRepairError::Install(err)
        })?;
    }
    send_progress(tx, 1.0, t!("installer.utils.python_deps_current_status"), 1.0, t!("installer.common.ready"));
    ms_log::runtime_log::log_info(format!("[Deps] repair {selection:?} finished"));
    let mut installed_specs = base;
    installed_specs.extend(extras);
    Ok(RepairOutcome::Installed { specs: installed_specs })
}

/// `part / total` as a progress fraction in `0.0..=1.0`; `0.0` for an empty total.
fn ratio(part: usize, total: usize) -> f32 {
    if total == 0 {
        return 0.0;
    }
    // Lossless for these sizes: both are counts of embedded specs (well under 2^24).
    let to_f32 = |value: usize| u16::try_from(value).map_or(f32::from(u16::MAX), f32::from);
    (to_f32(part) / to_f32(total)).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::{RepairSelection, ratio, repair_specs};
    use crate::python_deps::report::classify_dependencies;
    use ms_config::AiInstallType;
    use std::collections::HashMap;

    fn installed_map(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries.iter().map(|(name, version)| ((*name).to_string(), (*version).to_string())).collect()
    }

    #[test]
    fn all_offered_excludes_provided_by_and_managed_rows() {
        // onnxruntime-gpu provides the onnxruntime module; opencv-python provides cv2; torch
        // extras of a Base install belong to the Torch upgrade.
        let installed = installed_map(&[("onnxruntime-gpu", "1.27.0"), ("opencv-python", "4.10.0.84"), ("numpy", "2.4.4")]);
        let rows = classify_dependencies(AiInstallType::Base, &installed);
        let specs = repair_specs(&rows, &RepairSelection::AllOffered);
        assert!(!specs.is_empty());
        assert!(!specs.iter().any(|spec| spec.starts_with("onnxruntime")), "{specs:?}");
        assert!(!specs.contains(&"opencv-python-headless"));
        assert!(!specs.contains(&"numpy"), "a satisfied row is never offered");
        assert!(!specs.contains(&"kornia"), "a Base install never installs torch extras here");
        assert!(specs.contains(&"Pillow"));
        assert!(specs.contains(&"transformers>=4.57.1,<4.58"));
    }

    #[test]
    fn one_selects_only_the_named_offered_row() {
        let installed = installed_map(&[("numpy", "2.4.4"), ("transformers", "5.1.0")]);
        let rows = classify_dependencies(AiInstallType::Base, &installed);
        assert_eq!(repair_specs(&rows, &RepairSelection::One("transformers".to_string())), vec!["transformers>=4.57.1,<4.58"]);
        assert!(repair_specs(&rows, &RepairSelection::One("numpy".to_string())).is_empty(), "a satisfied row repairs nothing");
        assert!(repair_specs(&rows, &RepairSelection::One("no-such-package".to_string())).is_empty());
    }

    #[test]
    fn extras_wait_for_torch_and_follow_it() {
        let without_torch = classify_dependencies(AiInstallType::Full, &installed_map(&[]));
        assert!(repair_specs(&without_torch, &RepairSelection::One("kornia".to_string())).is_empty(), "NeedsTorchFirst is not offered");
        let with_torch = classify_dependencies(AiInstallType::Full, &installed_map(&[("torch", "2.9.1")]));
        assert_eq!(repair_specs(&with_torch, &RepairSelection::One("kornia".to_string())), vec!["kornia"]);
    }

    #[test]
    fn ratio_handles_empty_and_full_totals() {
        assert!((ratio(0, 0) - 0.0).abs() < f32::EPSILON);
        assert!((ratio(3, 3) - 1.0).abs() < f32::EPSILON);
        assert!((ratio(1, 4) - 0.25).abs() < f32::EPSILON);
    }
}
