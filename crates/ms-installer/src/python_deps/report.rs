/*
File: crates/ms-installer/src/python_deps/report.rs

Purpose:
The per-package status report of the program's Python environment that the launcher's
"Python dependencies" settings tab shows: one row per embedded spec that applies here, plus
one read-only PyTorch row.

Main responsibilities:
- classify every embedded spec (`classify_dependencies`): its group, its `SpecStatus` (from
  `status::evaluate_spec`) and whether a repair is offered for it (`RepairAvailability`, the
  one owner of "offered for install");
- the PyTorch row (`torch_row`) from the shared `torch::torch_readiness` predicate;
- the worker-only scan (`scan_python_dependencies`): interpreter, runner, `pip freeze`, the
  recorded torch choice, then the two pure steps above.

Key structures:
- `DependencyReport`, `DependencyRow`, `TorchRow`, `DependencyGroup`, `RepairAvailability`,
  `DependencyScanError`.

Notes:
Everything but `scan_python_dependencies` is pure (no I/O; `evaluate_spec` may log an
unreadable spec or version). No user-visible text is built here: errors are typed and the
launcher composes its own localized strings.
*/

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use ms_config::AiInstallType;
use ms_config::torch_choice::TorchChoiceRecord;
use ms_sysprobe::python_manager;

use super::catalog::{BASE_DEPENDENCIES, TORCH_DEPENDENCIES};
use super::runner::resolve_runtime_pip_runner;
use super::status::{SpecStatus, evaluate_spec, freeze_installed_packages};
use crate::pip_spec::Requirement;
use crate::torch::{TorchReadiness, installed_torch_version, read_torch_choice_record, required_torch_version, torch_readiness};

/// Package name of torchvision in a normalized `pip freeze` snapshot.
const TORCHVISION_PACKAGE_NAME: &str = "torchvision";

/// Which embedded list a row comes from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DependencyGroup {
    /// `BASE_DEPENDENCIES`: required by every install type.
    Base,
    /// `TORCH_DEPENDENCIES`: the torch-dependent extras, required by a `Full` install only.
    TorchExtras,
}

/// Whether the dependencies tab offers a repair for a row, and if not, why.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RepairAvailability {
    /// The row needs nothing: satisfied, or absent but provided by an interchangeable
    /// distribution (`SpecStatus::Missing { provided_by: Some(_) }`).
    NotNeeded,
    /// The row needs a repair and the dependencies tab may install it.
    Offered,
    /// A torch-dependent extra of a non-`Full` install: it is installed together with PyTorch
    /// by the Torch upgrade, never by this tab (whatever its status).
    ManagedByTorchUpgrade,
    /// A torch-dependent extra of a `Full` install that needs a repair while no PyTorch is
    /// installed: installing it now could pull a PyPI torch of the wrong flavour, so PyTorch
    /// must be installed first (Torch upgrade).
    NeedsTorchFirst,
}

/// One embedded spec as the dependencies tab shows it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DependencyRow {
    /// The embedded spec, verbatim (the string a repair installs).
    pub spec: &'static str,
    /// The distribution name as written in the spec (`Pillow`, `onnxruntime-directml`); the
    /// key of `repair::RepairSelection::One`.
    pub package: String,
    /// The version specifier text (`>=4.57.1,<4.58`); empty when any version is accepted.
    pub required: String,
    /// The list the spec comes from.
    pub group: DependencyGroup,
    /// The spec's verdict against the scanned environment; never `NotForThisPlatform`.
    pub status: SpecStatus,
    /// Whether a repair is offered for this row.
    pub repair: RepairAvailability,
}

/// The read-only PyTorch row (PyTorch is in neither embedded list; it is installed and
/// replaced only by the Torch stage / Torch upgrade).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TorchRow {
    /// Installed torch version, as `pip freeze` reported it.
    pub torch: Option<String>,
    /// Installed torchvision version.
    pub torchvision: Option<String>,
    /// The torch version the recorded choice requires (`required_torch_version`).
    pub required_torch: &'static str,
    /// The installed PyTorch against the recorded choice (`torch_readiness`).
    pub readiness: TorchReadiness,
    /// Whether the install type requires PyTorch at all (`Full`); otherwise the row is
    /// informational only.
    pub applicable: bool,
}

/// The scanned status of the program's Python environment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DependencyReport {
    /// The interpreter the scan probed.
    pub python_exe: PathBuf,
    /// The package installer the scan used (`uv pip (...)` / `python -m pip`), for display.
    pub runner_label: String,
    /// The recorded install type the rows were classified for; never `None`.
    pub install_type: AiInstallType,
    /// Base rows first, then the torch-dependent extras, each in list order; specs whose
    /// marker does not apply here are left out.
    pub rows: Vec<DependencyRow>,
    /// The PyTorch row.
    pub torch: TorchRow,
}

/// Why the environment could not be scanned.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DependencyScanError {
    /// The recorded install type is `None`: the required set is undecided, so the tab shows
    /// a notice and offers no action.
    InstallTypeUnknown,
    /// No interpreter under the program root; carries `python_manager`'s localized message.
    PythonNotFound(String),
    /// `pip freeze` failed to start or exited with an error; carries its localized message.
    FreezeFailed(String),
}

/// Classifies every embedded spec that applies to this platform against `installed` (a
/// normalized `pip freeze` snapshot) for `install_type`.
///
/// Rows: every `BASE_DEPENDENCIES` spec, then every `TORCH_DEPENDENCIES` spec, in list order;
/// `NotForThisPlatform` specs are dropped. Availability:
/// - a row whose status is not [`SpecStatus::is_missing_for_readiness`] -> `NotNeeded`
///   (so a row provided by an interchangeable distribution is never offered);
/// - a base row -> `Offered`;
/// - a torch extra of a `Base` or `None` install -> `ManagedByTorchUpgrade`, whatever its status
///   (`None` is classified like `Base`, as `required_dependency_specs` does);
/// - a torch extra of a `Full` install with no torch in `installed` -> `NeedsTorchFirst`,
///   otherwise `Offered`.
#[must_use]
pub fn classify_dependencies(install_type: AiInstallType, installed: &HashMap<String, String>) -> Vec<DependencyRow> {
    let torch_present = installed_torch_version(installed).is_some();
    let base = BASE_DEPENDENCIES.iter().map(|spec| (*spec, DependencyGroup::Base));
    let extras = TORCH_DEPENDENCIES.iter().map(|spec| (*spec, DependencyGroup::TorchExtras));
    base.chain(extras)
        .filter_map(|(spec, group)| {
            let status = evaluate_spec(spec, installed);
            if status == SpecStatus::NotForThisPlatform {
                return None;
            }
            let repair = repair_availability(install_type, group, &status, torch_present);
            let (package, required) = spec_display_parts(spec);
            Some(DependencyRow { spec, package, required, group, status, repair })
        })
        .collect()
}

/// The availability rule of [`classify_dependencies`] for one row.
fn repair_availability(install_type: AiInstallType, group: DependencyGroup, status: &SpecStatus, torch_present: bool) -> RepairAvailability {
    let extras_installable = match install_type {
        AiInstallType::Full => true,
        AiInstallType::Base | AiInstallType::None => false,
    };
    if group == DependencyGroup::TorchExtras && !extras_installable {
        return RepairAvailability::ManagedByTorchUpgrade;
    }
    if !status.is_missing_for_readiness() {
        return RepairAvailability::NotNeeded;
    }
    match group {
        DependencyGroup::Base => RepairAvailability::Offered,
        DependencyGroup::TorchExtras if torch_present => RepairAvailability::Offered,
        DependencyGroup::TorchExtras => RepairAvailability::NeedsTorchFirst,
    }
}

/// Splits `spec` into the distribution name as written and the version specifier text (the
/// marker dropped). An unparsable spec keeps its text before `;` as the name and no specifier.
fn spec_display_parts(spec: &str) -> (String, String) {
    let body = spec.split_once(';').map_or(spec, |(body, _)| body).trim();
    match Requirement::parse(spec) {
        // `Requirement::parse` takes the name as the leading run of the trimmed body, so the
        // body starts with it; the remainder is the specifier text.
        Ok(requirement) => {
            let rest = body.strip_prefix(requirement.name).unwrap_or_default();
            (requirement.name.to_string(), rest.trim().to_string())
        }
        Err(_) => (body.to_string(), String::new()),
    }
}

/// The read-only PyTorch row for `install_type`, `installed` and the recorded torch choice.
#[must_use]
pub fn torch_row(install_type: AiInstallType, installed: &HashMap<String, String>, record: &TorchChoiceRecord) -> TorchRow {
    TorchRow {
        torch: installed_torch_version(installed).map(str::to_string),
        torchvision: installed.get(TORCHVISION_PACKAGE_NAME).cloned(),
        required_torch: required_torch_version(record),
        readiness: torch_readiness(installed, record),
        applicable: install_type == AiInstallType::Full,
    }
}

/// Scans the Python environment of the program root `root` (the caller passes
/// `ms_config::program_dir()`) for `install_type`.
///
/// WORKER THREADS ONLY: it runs `uv pip freeze` / `python -m pip freeze` and reads `root`'s
/// `user_config` for the recorded torch choice.
///
/// # Errors
/// [`DependencyScanError::InstallTypeUnknown`] for `AiInstallType::None` (checked first, no
/// process runs), [`DependencyScanError::PythonNotFound`] when no interpreter is found,
/// [`DependencyScanError::FreezeFailed`] when the freeze fails.
pub fn scan_python_dependencies(root: &Path, install_type: AiInstallType) -> Result<DependencyReport, DependencyScanError> {
    match install_type {
        AiInstallType::None => return Err(DependencyScanError::InstallTypeUnknown),
        AiInstallType::Base | AiInstallType::Full => {}
    }
    let python_exe = python_manager::resolve_python_executable(root).map_err(|err| {
        ms_log::runtime_log::log_warn(format!("[Deps] scan of '{}': no Python interpreter: {err}", root.display()));
        DependencyScanError::PythonNotFound(err)
    })?;
    let pip_runner = resolve_runtime_pip_runner(root, &python_exe);
    let runner_label = pip_runner.label();
    ms_log::runtime_log::log_info(format!(
        "[Deps] scanning '{}' ({} install) with {runner_label}",
        python_exe.display(),
        install_type.as_str()
    ));
    let installed = freeze_installed_packages(&pip_runner, &python_exe, root, None).map_err(|err| {
        ms_log::runtime_log::log_warn(format!("[Deps] scan of '{}': pip freeze failed: {err}", python_exe.display()));
        DependencyScanError::FreezeFailed(err)
    })?;
    let record = read_torch_choice_record(root);
    let rows = classify_dependencies(install_type, &installed);
    let torch = torch_row(install_type, &installed, &record);
    let offered = rows.iter().filter(|row| row.repair == RepairAvailability::Offered).count();
    ms_log::runtime_log::log_info(format!(
        "[Deps] scan finished: {} rows, {offered} offered for repair, torch {:?}",
        rows.len(),
        torch.readiness
    ));
    Ok(DependencyReport { python_exe, runner_label, install_type, rows, torch })
}

#[cfg(test)]
mod tests {
    use super::{DependencyGroup, RepairAvailability, classify_dependencies, spec_display_parts, torch_row};
    use crate::python_deps::catalog::TORCH_DEPENDENCIES;
    use crate::python_deps::status::SpecStatus;
    use crate::torch::TorchReadiness;
    use ms_config::AiInstallType;
    use ms_config::torch_choice::TorchChoiceRecord;
    use std::collections::HashMap;

    fn installed_map(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries.iter().map(|(name, version)| ((*name).to_string(), (*version).to_string())).collect()
    }

    fn row<'a>(rows: &'a [super::DependencyRow], package: &str) -> &'a super::DependencyRow {
        rows.iter().find(|row| row.package == package).unwrap_or_else(|| panic!("no row for {package}"))
    }

    #[test]
    fn display_parts_split_name_and_specifier_and_drop_the_marker() {
        assert_eq!(spec_display_parts("transformers>=4.57.1,<4.58"), ("transformers".to_string(), ">=4.57.1,<4.58".to_string()));
        assert_eq!(spec_display_parts("Pillow"), ("Pillow".to_string(), String::new()));
        assert_eq!(
            spec_display_parts("onnxruntime-directml; platform_system == \"Windows\""),
            ("onnxruntime-directml".to_string(), String::new())
        );
        assert_eq!(spec_display_parts("weird[extra]>=1"), ("weird[extra]>=1".to_string(), String::new()));
    }

    #[test]
    fn rows_drop_specs_for_other_platforms_and_keep_list_order() {
        let rows = classify_dependencies(AiInstallType::Full, &installed_map(&[]));
        assert!(rows.iter().all(|row| row.status != SpecStatus::NotForThisPlatform));
        let onnx: Vec<&str> = rows.iter().filter(|row| row.package.starts_with("onnxruntime")).map(|row| row.package.as_str()).collect();
        assert_eq!(onnx.len(), 1, "exactly one of the two platform-exclusive onnxruntime specs applies");
        let first_extra = rows.iter().position(|row| row.group == DependencyGroup::TorchExtras).expect("Full lists the extras");
        assert!(rows[..first_extra].iter().all(|row| row.group == DependencyGroup::Base), "base rows come first");
        assert_eq!(rows.len() - first_extra, TORCH_DEPENDENCIES.len());
    }

    #[test]
    fn base_install_hands_every_extra_to_the_torch_upgrade() {
        let installed = installed_map(&[("easyocr", "1.7.2"), ("torch", "2.9.1")]);
        let rows = classify_dependencies(AiInstallType::Base, &installed);
        for row in rows.iter().filter(|row| row.group == DependencyGroup::TorchExtras) {
            assert_eq!(row.repair, RepairAvailability::ManagedByTorchUpgrade, "{}", row.package);
        }
        // The status is still reported truthfully.
        assert_eq!(row(&rows, "easyocr").status, SpecStatus::Satisfied { installed: "1.7.2".to_string() });
        // `None` is classified like `Base`.
        let none_rows = classify_dependencies(AiInstallType::None, &installed);
        assert_eq!(row(&none_rows, "kornia").repair, RepairAvailability::ManagedByTorchUpgrade);
        assert_eq!(row(&rows, "numpy").repair, RepairAvailability::Offered);
    }

    #[test]
    fn full_install_without_torch_needs_torch_first_for_extras_only() {
        let rows = classify_dependencies(AiInstallType::Full, &installed_map(&[]));
        assert_eq!(row(&rows, "kornia").repair, RepairAvailability::NeedsTorchFirst);
        assert_eq!(row(&rows, "numpy").repair, RepairAvailability::Offered, "base rows never wait for torch");
    }

    #[test]
    fn full_install_with_torch_offers_missing_and_out_of_spec_extras() {
        let installed = installed_map(&[("torch", "2.9.1+cu126"), ("easyocr", "1.7.1"), ("kornia", "0.8.0")]);
        let rows = classify_dependencies(AiInstallType::Full, &installed);
        let easyocr = row(&rows, "easyocr");
        assert_eq!(easyocr.status, SpecStatus::OutOfSpec { installed: "1.7.1".to_string() });
        assert_eq!(easyocr.required, "==1.7.2");
        assert_eq!(easyocr.repair, RepairAvailability::Offered);
        assert_eq!(row(&rows, "kornia").repair, RepairAvailability::NotNeeded);
        assert_eq!(row(&rows, "einops").repair, RepairAvailability::Offered);
    }

    #[test]
    fn a_row_provided_by_an_interchangeable_distribution_is_never_offered() {
        let installed = installed_map(&[("onnxruntime-gpu", "1.27.0"), ("opencv-python", "4.10.0.84")]);
        let rows = classify_dependencies(AiInstallType::Base, &installed);
        for package in [if cfg!(target_os = "windows") { "onnxruntime-directml" } else { "onnxruntime" }, "opencv-python-headless"] {
            let row = row(&rows, package);
            assert!(matches!(row.status, SpecStatus::Missing { provided_by: Some(_) }), "{package}: {:?}", row.status);
            assert_eq!(row.repair, RepairAvailability::NotNeeded, "{package}");
        }
    }

    #[test]
    fn torch_row_reports_versions_and_applicability() {
        let installed = installed_map(&[("torch", "2.9.1+cu126"), ("torchvision", "0.24.1+cu126")]);
        let full = torch_row(AiInstallType::Full, &installed, &TorchChoiceRecord::Unrecorded);
        assert_eq!(full.torch.as_deref(), Some("2.9.1+cu126"));
        assert_eq!(full.torchvision.as_deref(), Some("0.24.1+cu126"));
        assert!(full.applicable);
        let base = torch_row(AiInstallType::Base, &installed_map(&[]), &TorchChoiceRecord::Unrecorded);
        assert!(!base.applicable);
        assert_eq!(base.readiness, TorchReadiness::Missing);
        assert_eq!(base.torch, None);
    }
}
