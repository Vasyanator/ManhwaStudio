/*
File: crates/ms-installer/src/python_deps/status.rs

Purpose:
Reads what a Python environment holds and compares it with the embedded package list.

Main responsibilities:
- probe the installed distributions (`freeze_installed_packages`: `uv pip freeze` /
  `python -m pip freeze` -> normalized name -> version);
- the per-spec verdict (`evaluate_spec` -> `SpecStatus`), the one owner of "is this spec
  satisfied": marker, absent, installed outside the spec's version pin (read through
  `pip_spec`), or unverifiable (fail-open toward installing);
- the "missing" view used by readiness AND by every install into an existing environment
  (`missing_specs_for_readiness`: the strict `SpecStatus::is_missing_strict` rule, softened to
  accept an interchangeable distribution of the same module, `ONNXRUNTIME_DISTRIBUTIONS` /
  `OPENCV_DISTRIBUTIONS`, for an unpinned spec), a filter over `evaluate_spec`;
- decide which `cv2` distributions collide with a required one
  (`conflicting_module_distributions`) and apply that decision to a snapshot around an
  injected uninstall (`remove_conflicting_module_distributions`).

Notes:
Only `freeze_installed_packages` spawns a process (worker threads only); everything else is
pure over a freeze snapshot. The real uninstall lives in `install_steps.rs`.
*/

use std::collections::HashMap;
use std::path::Path;
use std::sync::mpsc;

use super::catalog::dependency_marker_matches_current_platform;
use super::runner::PipInstallRunner;
use crate::command_runner::run_command_streaming;
use crate::pip_spec::{Pep440Version, Requirement};
use crate::utils::{UpdateWorkerEvent, send_update_console_line};

/// Returns the packages installed in `python_exe`'s environment as a map of
/// normalized package name -> version, taken from `pip freeze`.
///
/// `tx` is optional: update/repair workers pass their console channel so the
/// executed command is echoed into the installer console, while non-interactive
/// callers (the `--check-venv` console flow) pass `None` and stay silent.
///
/// # Errors
/// Returns the command output when `pip freeze` cannot be started or exits with a
/// failure status. A failed probe is never reported as "nothing installed".
pub fn freeze_installed_packages(
    pip_runner: &PipInstallRunner,
    python_exe: &Path,
    root_dir: &Path,
    tx: Option<&mpsc::Sender<UpdateWorkerEvent>>,
) -> Result<HashMap<String, String>, String> {
    let (executable, args) = match pip_runner {
        PipInstallRunner::Uv(uv_exe) => {
            let python_arg = python_exe.to_string_lossy().into_owned();
            (
                uv_exe.as_path(),
                vec![
                    "pip".to_string(),
                    "freeze".to_string(),
                    "--python".to_string(),
                    python_arg,
                ],
            )
        }
        PipInstallRunner::PythonPip => (
            python_exe,
            vec!["-m".to_string(), "pip".to_string(), "freeze".to_string()],
        ),
    };
    let args_ref = args.iter().map(String::as_str).collect::<Vec<_>>();
    if let Some(tx) = tx {
        send_update_console_line(tx, format!("$ {} {}", executable.display(), args.join(" ")));
    }
    let (status, output) = run_command_streaming(executable, root_dir, &args_ref, None, &[])?;
    if !status.success() {
        return Err(tf!("installer.utils.uv_pip_freeze_error", output = output.trim()));
    }
    Ok(parse_pip_freeze_packages(&output))
}

fn parse_pip_freeze_packages(output: &str) -> HashMap<String, String> {
    output
        .lines()
        .filter_map(parse_pip_freeze_line)
        .collect::<HashMap<_, _>>()
}

fn parse_pip_freeze_line(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("-e ") {
        return None;
    }
    let (name, version) = trimmed.split_once("==")?;
    Some((normalize_package_name(name), version.trim().to_string()))
}

/// Verdict of one embedded dependency spec against a `pip freeze` snapshot.
///
/// The ONE owner of "is this spec satisfied": the "missing" view ([`missing_specs_for_readiness`])
/// and the launcher's per-row report (`report.rs`) are both filters over [`evaluate_spec`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SpecStatus {
    /// The spec's environment marker does not apply to this platform; nothing is required.
    NotForThisPlatform,
    /// The package is installed at a version the specifier accepts (any version for an
    /// unpinned spec).
    Satisfied { installed: String },
    /// The package is installed, but at a version the specifier rejects.
    OutOfSpec { installed: String },
    /// The package is not installed. `provided_by` names an installed interchangeable
    /// distribution of the same Python module (see [`equivalent_distributions`]); it is set only
    /// for a spec without a version specifier.
    Missing { provided_by: Option<ProvidedBy> },
    /// The spec or the installed version cannot be read, so nothing can be verified
    /// (fail-open: counted as missing by both views). `installed` is the version text when the
    /// package is installed.
    Unverifiable { installed: Option<String>, reason: UnverifiableReason },
}

/// An installed distribution that provides the module of an absent spec
/// (`onnxruntime-gpu` for `onnxruntime`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProvidedBy {
    /// The distribution name as listed in the family table (`onnxruntime-gpu`).
    pub distribution: String,
    /// Its installed version, as `pip freeze` reported it.
    pub version: String,
}

/// Why a spec could not be verified ([`SpecStatus::Unverifiable`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnverifiableReason {
    /// The embedded spec is outside the `pip_spec` subset (guarded against by
    /// `catalog::tests::every_embedded_spec_parses`).
    SpecUnparsable,
    /// The installed version is not a PEP 440 version, so the pin cannot be checked.
    VersionUnparsable,
}

impl SpecStatus {
    /// The strict rule: this exact distribution is not installed within its pin. True for
    /// `Missing` (with or without `provided_by`), `OutOfSpec` and `Unverifiable`. The base of
    /// [`Self::is_missing_for_readiness`]; never used alone to install (that would put a second
    /// build of a module beside an interchangeable one).
    #[must_use]
    pub fn is_missing_strict(&self) -> bool {
        match self {
            Self::NotForThisPlatform | Self::Satisfied { .. } => false,
            Self::OutOfSpec { .. } | Self::Missing { .. } | Self::Unverifiable { .. } => true,
        }
    }

    /// The readiness rule: the strict rule minus an absent spec whose module an interchangeable
    /// distribution already provides (`Missing { provided_by: Some(_) }`). Never harder than
    /// [`Self::is_missing_strict`].
    #[must_use]
    pub fn is_missing_for_readiness(&self) -> bool {
        match self {
            Self::Missing { provided_by: Some(_) } => false,
            other => other.is_missing_strict(),
        }
    }
}

/// Evaluates `dep` against `installed` (a `pip freeze` snapshot keyed by normalized name).
///
/// Order: the environment marker (`NotForThisPlatform`), the spec grammar (`SpecUnparsable`,
/// logged as an error), presence (`Missing`, with the readiness-equivalent distribution when
/// the spec is unpinned), then the pin (`Satisfied` / `OutOfSpec`, or `VersionUnparsable`,
/// logged as a warning). Pure apart from those log lines.
#[must_use]
pub(crate) fn evaluate_spec(dep: &str, installed: &HashMap<String, String>) -> SpecStatus {
    if !dependency_marker_matches_current_platform(dep) {
        return SpecStatus::NotForThisPlatform;
    }
    let requirement = match Requirement::parse(dep) {
        Ok(requirement) => requirement,
        Err(err) => {
            ms_log::runtime_log::log_error(format!(
                "[Deps] cannot read dependency spec '{dep}': {err}. Treating it as missing so the installer asks pip for it."
            ));
            return SpecStatus::Unverifiable { installed: None, reason: UnverifiableReason::SpecUnparsable };
        }
    };
    let normalized = normalize_package_name(requirement.name);
    let Some(installed_version) = installed.get(&normalized) else {
        // A pin names one distribution's version line, which another distribution's version
        // says nothing about: only an unpinned spec may be provided by a family member.
        let provided_by = if requirement.specifier.is_any() { installed_equivalent(&normalized, installed) } else { None };
        return SpecStatus::Missing { provided_by };
    };
    if requirement.specifier.is_any() {
        return SpecStatus::Satisfied { installed: installed_version.clone() };
    }
    match Pep440Version::parse(installed_version) {
        Ok(version) if requirement.specifier.is_satisfied_by(&version) => {
            SpecStatus::Satisfied { installed: installed_version.clone() }
        }
        Ok(_) => SpecStatus::OutOfSpec { installed: installed_version.clone() },
        Err(err) => {
            ms_log::runtime_log::log_warn(format!(
                "[Deps] installed version of '{}' is unreadable ({err}); reinstalling it at '{dep}'.",
                requirement.name
            ));
            SpecStatus::Unverifiable { installed: Some(installed_version.clone()), reason: UnverifiableReason::VersionUnparsable }
        }
    }
}

/// PyPI distributions that all ship the same importable `onnxruntime` module.
///
/// Mirrors the distribution list probed by `ms_sysprobe::ai_install_probe`, plus the WebGPU
/// build. Exactly one of them can be installed at a time (they collide on the module),
/// so from the runtime's point of view any single one satisfies "onnxruntime is
/// available".
const ONNXRUNTIME_DISTRIBUTIONS: &[&str] = &[
    "onnxruntime",
    "onnxruntime-gpu",
    "onnxruntime-directml",
    "onnxruntime-openvino",
    "onnxruntime-migraphx",
    "onnxruntime-webgpu",
];

/// PyPI distributions that all ship the same importable `cv2` module.
///
/// The app installs `opencv-python-headless`, but an environment built by an older installer
/// (which named `opencv-python`) or by hand may provide `cv2` through another of them; they
/// collide on the module just like the onnxruntime builds.
const OPENCV_DISTRIBUTIONS: &[&str] = &[
    "opencv-python-headless",
    "opencv-python",
    "opencv-contrib-python-headless",
    "opencv-contrib-python",
];

/// The families of distributions that provide one Python module each.
const EQUIVALENT_DISTRIBUTION_FAMILIES: &[&[&str]] = &[ONNXRUNTIME_DISTRIBUTIONS, OPENCV_DISTRIBUTIONS];

/// Returns the interchangeable distributions of `normalized_name`, if it belongs to a
/// family where several distributions provide the same Python module.
///
/// A FRESH install picks ONE concrete distribution (`BASE_DEPENDENCIES` names `onnxruntime`
/// off Windows and `onnxruntime-directml` on Windows); an existing environment only has to
/// answer "will the runtime find this module?", and a user or a GPU-specific setup may
/// legitimately have chosen a different build of the same thing. Treating those as missing
/// would offer a repair on every launch of a perfectly working environment, and installing
/// the named build beside them would put two builds of one module into it.
fn equivalent_distributions(normalized_name: &str) -> Option<&'static [&'static str]> {
    EQUIVALENT_DISTRIBUTION_FAMILIES.iter().copied().find(|family| {
        family
            .iter()
            .any(|candidate| normalize_package_name(candidate) == normalized_name)
    })
}

/// The first installed distribution (in family-table order) of `normalized_name`'s family of
/// interchangeable distributions, or `None` when the name belongs to no family or no member is
/// installed. Callers ask only for an ABSENT package, so the result is always another member.
fn installed_equivalent(normalized_name: &str, installed: &HashMap<String, String>) -> Option<ProvidedBy> {
    equivalent_distributions(normalized_name)?.iter().find_map(|variant| {
        installed.get(&normalize_package_name(variant)).map(|version| ProvidedBy {
            distribution: (*variant).to_string(),
            version: version.clone(),
        })
    })
}

/// Returns the specs from `required` that the environment `installed` describes does not
/// provide: the [`SpecStatus::is_missing_for_readiness`] filter over [`evaluate_spec`], in
/// `required` order.
///
/// THE "missing" view of an existing environment, shared by the readiness check
/// (`--check-venv`) and every install into such an environment
/// (`install_steps::install_missing_static_dependencies`: environment repair, update
/// continuation, launcher repair), so "ready" and "nothing left to install" cannot drift.
///
/// A spec is skipped when its environment marker does not apply to this platform
/// (`onnxruntime-directml; platform_system == "Windows"` off Windows). It is missing when its
/// package (name normalized like `pip freeze` output) is absent, OR installed at a version the
/// specifier rejects (`transformers>=4.57.1,<4.58` with 5.20.1 installed), so installing the
/// returned spec brings the package to the pin. An absent UNPINNED spec counts as provided when
/// an interchangeable distribution of its module is installed (see
/// [`equivalent_distributions`]). Fail-open toward installing: a spec this module cannot parse,
/// or an installed version that is not PEP 440, counts as missing (logged).
#[must_use]
pub fn missing_specs_for_readiness<'a>(
    required: &[&'a str],
    installed: &HashMap<String, String>,
) -> Vec<&'a str> {
    required
        .iter()
        .copied()
        .filter(|dep| evaluate_spec(dep, installed).is_missing_for_readiness())
        .collect()
}

/// Installed distributions that must be uninstalled before the dependencies `required` are
/// installed into the environment `installed` describes (a `pip freeze` snapshot).
///
/// Only the OpenCV family is cleaned ([`OPENCV_DISTRIBUTIONS`]): an environment built by an
/// older installer holds `opencv-python`, and installing the `opencv-python-headless` that
/// `required` names beside it leaves two distributions writing one `cv2` package. The
/// onnxruntime family is NOT cleaned: a GPU build there is a legitimate user choice.
///
/// Empty unless `required` holds an OpenCV-family spec whose marker applies to this platform
/// AND `installed` holds a family member other than that spec's. Then it is EVERY installed
/// family member, the required one included: colliding distributions overwrite each other's
/// files, so a survivor cannot be trusted after its sibling's uninstall removed shared files,
/// and it is reinstalled from scratch. Names are the normalized `installed` keys, sorted.
#[must_use]
fn conflicting_module_distributions(required: &[&str], installed: &HashMap<String, String>) -> Vec<String> {
    let family: Vec<String> = OPENCV_DISTRIBUTIONS.iter().map(|name| normalize_package_name(name)).collect();
    // An unparsable spec is left to `missing_specs_for_readiness`, which logs it and installs it.
    let wanted = required
        .iter()
        .filter(|dep| dependency_marker_matches_current_platform(dep))
        .filter_map(|dep| Requirement::parse(dep).ok())
        .map(|requirement| normalize_package_name(requirement.name))
        .find(|name| family.contains(name));
    let Some(wanted) = wanted else {
        return Vec::new();
    };
    let mut present: Vec<String> = family.into_iter().filter(|name| installed.contains_key(name)).collect();
    if present.iter().all(|name| *name == wanted) {
        return Vec::new();
    }
    present.sort_unstable();
    present
}

/// Uninstalls [`conflicting_module_distributions`] of `required` through `uninstall` (the
/// pip / uv runner in production) and returns the snapshot the missing-spec computation must
/// use from then on: `installed` without the removed names, so the caller's install pass
/// (re)installs the required distribution. `uninstall` is not called when nothing conflicts.
///
/// # Errors
/// The error of `uninstall`; the snapshot is then unknown and the caller stops.
pub(super) fn remove_conflicting_module_distributions(
    required: &[&str],
    installed: &HashMap<String, String>,
    uninstall: impl FnOnce(&[String]) -> Result<(), String>,
) -> Result<HashMap<String, String>, String> {
    let conflicting = conflicting_module_distributions(required, installed);
    if conflicting.is_empty() {
        return Ok(installed.clone());
    }
    ms_log::runtime_log::log_info(format!(
        "[Deps] removing colliding cv2 distributions before installing the required one: {}",
        conflicting.join(", ")
    ));
    uninstall(&conflicting)?;
    let mut remaining = installed.clone();
    for name in &conflicting {
        remaining.remove(name);
    }
    Ok(remaining)
}

fn normalize_package_name(name: &str) -> String {
    name.trim().replace(['_', '.'], "-").to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::{
        ONNXRUNTIME_DISTRIBUTIONS, OPENCV_DISTRIBUTIONS, ProvidedBy, SpecStatus, UnverifiableReason,
        conflicting_module_distributions, evaluate_spec, missing_specs_for_readiness,
        normalize_package_name, parse_pip_freeze_packages, remove_conflicting_module_distributions,
    };
    use crate::pip_spec::Requirement;
    use crate::python_deps::catalog::BASE_DEPENDENCIES;
    use std::collections::HashMap;

    /// Builds a `pip freeze` style snapshot from `name==version` pairs, normalizing
    /// the keys exactly like the real parser does.
    fn installed_map(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries
            .iter()
            .map(|(name, version)| (normalize_package_name(name), (*version).to_string()))
            .collect()
    }

    /// The specs of `required` that [`SpecStatus::is_missing_strict`] reports: the strict rule
    /// the "missing" view softens, exercised directly.
    fn missing_dependency_specs<'a>(required: &[&'a str], installed: &HashMap<String, String>) -> Vec<&'a str> {
        required.iter().copied().filter(|dep| evaluate_spec(dep, installed).is_missing_strict()).collect()
    }

    /// The readiness view accepts any interchangeable onnxruntime distribution, while
    /// the strict rule keeps requiring the exact one.
    #[test]
    fn readiness_accepts_every_onnxruntime_distribution() {
        let required = [
            "onnxruntime; platform_system != \"Windows\"",
            "onnxruntime-directml; platform_system == \"Windows\"",
        ];
        for variant in ONNXRUNTIME_DISTRIBUTIONS {
            let installed = installed_map(&[(variant, "1.27.0")]);
            assert!(
                missing_specs_for_readiness(&required, &installed).is_empty(),
                "{variant} must satisfy the onnxruntime requirement for readiness"
            );
        }
        // Underscore/case spellings normalize like any other package name.
        let installed = installed_map(&[("ONNXRuntime_WebGPU", "1.27.0")]);
        assert!(
            missing_specs_for_readiness(&required, &installed).is_empty(),
            "the equivalence table must compare normalized package names"
        );
    }

    #[test]
    fn readiness_still_reports_onnxruntime_when_no_variant_is_installed() {
        let installed = installed_map(&[("numpy", "2.4.4")]);
        let required = [
            "onnxruntime; platform_system != \"Windows\"",
            "onnxruntime-directml; platform_system == \"Windows\"",
        ];
        assert_eq!(
            missing_specs_for_readiness(&required, &installed).len(),
            1,
            "with no onnxruntime distribution installed the platform's spec stays missing"
        );
        // The strict rule is unaffected by the readiness leniency.
        let installed_variant = installed_map(&[("onnxruntime-webgpu", "1.27.0")]);
        assert_eq!(
            missing_dependency_specs(&required, &installed_variant).len(),
            1,
            "the strict rule must keep requiring its exact distribution"
        );
    }

    #[test]
    fn readiness_does_not_soften_unrelated_packages() {
        let installed = installed_map(&[("onnxruntime-webgpu", "1.27.0")]);
        assert_eq!(
            missing_specs_for_readiness(&["numpy", "Pillow"], &installed),
            vec!["numpy", "Pillow"],
            "the equivalence table must only cover the onnxruntime and opencv families"
        );
    }

    #[test]
    fn missing_specs_ignore_installed_packages_and_normalize_names() {
        // `Pillow` -> `pillow` and `manga-ocr` vs `manga_ocr` must both be recognized
        // as installed despite the differing spelling in the freeze output.
        let installed = installed_map(&[("pillow", "11.0.0"), ("manga_ocr", "0.1.14")]);
        let missing = missing_dependency_specs(&["Pillow", "manga-ocr", "numpy"], &installed);
        assert_eq!(missing, vec!["numpy"]);
    }

    #[test]
    fn missing_specs_compare_installed_versions_with_pins() {
        let installed = installed_map(&[
            ("torch", "2.9.1+cu126"),
            ("transformers", "5.20.1"),
            ("diffusers", "0.39.0"),
            ("easyocr", "1.7.1"),
        ]);
        assert!(
            missing_dependency_specs(&["torch==2.9.1", "diffusers>=0.39,<0.40"], &installed).is_empty(),
            "an installed version inside the pin satisfies it (local build tags ignored)"
        );
        assert_eq!(
            missing_dependency_specs(&["transformers>=4.57.1,<4.58", "easyocr==1.7.2"], &installed),
            vec!["transformers>=4.57.1,<4.58", "easyocr==1.7.2"],
            "a version outside the pin is missing and is returned as the spec to install"
        );
        assert_eq!(
            missing_dependency_specs(&["torchvision>=0.24"], &installed),
            vec!["torchvision>=0.24"],
            "an absent package stays missing and is returned as the original spec"
        );
    }

    #[test]
    fn missing_specs_fail_open_toward_installing() {
        let installed = installed_map(&[("easyocr", "not-a-version"), ("weird", "1.0")]);
        assert_eq!(
            missing_dependency_specs(&["easyocr==1.7.2", "weird[extra]>=1"], &installed),
            vec!["easyocr==1.7.2", "weird[extra]>=1"],
            "an unreadable installed version or spec must never count as satisfied"
        );
        // An unpinned spec never looks at the version, readable or not.
        assert!(missing_dependency_specs(&["easyocr"], &installed).is_empty());
    }

    /// The readiness view must report an outdated pinned package too: a "ready" verdict
    /// implies the repair worker has nothing left to do.
    #[test]
    fn readiness_reports_a_package_outside_its_pin() {
        let installed = installed_map(&[("transformers", "5.20.1")]);
        assert_eq!(
            missing_specs_for_readiness(&["transformers>=4.57.1,<4.58"], &installed),
            vec!["transformers>=4.57.1,<4.58"]
        );
    }

    #[test]
    fn readiness_accepts_every_opencv_distribution_for_the_unpinned_spec() {
        for variant in OPENCV_DISTRIBUTIONS {
            let installed = installed_map(&[(variant, "4.12.0.88")]);
            assert!(
                missing_specs_for_readiness(&["opencv-python-headless"], &installed).is_empty(),
                "{variant} provides cv2 and must satisfy readiness"
            );
        }
    }

    #[test]
    fn old_opencv_python_is_removed_before_the_headless_build_is_installed() {
        // The environment of an older installer: only `opencv-python` provides cv2.
        let installed = installed_map(&[("opencv-python", "4.10.0.84"), ("numpy", "2.1.0")]);
        let mut uninstalled = Vec::new();
        let remaining = remove_conflicting_module_distributions(BASE_DEPENDENCIES, &installed, |names| {
            uninstalled.extend_from_slice(names);
            Ok(())
        })
        .expect("the stub uninstall succeeds");
        assert_eq!(uninstalled, vec!["opencv-python".to_string()]);
        assert!(!remaining.contains_key("opencv-python"));
        assert!(remaining.contains_key("numpy"), "unrelated packages stay in the snapshot");
        assert_eq!(
            missing_dependency_specs(&["opencv-python-headless"], &remaining),
            vec!["opencv-python-headless"],
            "the headless build must still be installed after the cleanup"
        );
    }

    #[test]
    fn a_headless_build_beside_a_sibling_is_removed_too_and_reinstalled() {
        // Both distributions wrote one `cv2` package: removing the sibling deletes shared files,
        // so the headless build is uninstalled as well and reinstalled by the install pass.
        let installed = installed_map(&[
            ("opencv-python-headless", "4.12.0.88"),
            ("opencv-contrib-python", "4.12.0.88"),
        ]);
        assert_eq!(
            conflicting_module_distributions(&["opencv-python-headless"], &installed),
            vec!["opencv-contrib-python".to_string(), "opencv-python-headless".to_string()]
        );
        let mut calls = 0;
        let remaining = remove_conflicting_module_distributions(&["opencv-python-headless"], &installed, |_| {
            calls += 1;
            Ok(())
        })
        .expect("the stub uninstall succeeds");
        assert_eq!(calls, 1);
        assert_eq!(missing_dependency_specs(&["opencv-python-headless"], &remaining), vec!["opencv-python-headless"]);
    }

    #[test]
    fn a_clean_or_unrelated_environment_uninstalls_nothing() {
        for installed in [
            installed_map(&[("opencv-python-headless", "4.12.0.88")]),
            installed_map(&[("numpy", "2.1.0")]),
            // A GPU onnxruntime build is a user choice, never cleaned up.
            installed_map(&[("onnxruntime-gpu", "1.20.0"), ("onnxruntime", "1.20.0")]),
        ] {
            let remaining = remove_conflicting_module_distributions(BASE_DEPENDENCIES, &installed, |names| {
                panic!("nothing collides, yet the stub was asked to uninstall {names:?}")
            })
            .expect("no uninstall runs");
            assert_eq!(remaining, installed);
        }
        // No OpenCV spec required: a stray `opencv-python` is not this request's business.
        let installed = installed_map(&[("opencv-python", "4.10.0.84")]);
        assert!(conflicting_module_distributions(&["numpy", "Pillow"], &installed).is_empty());
    }

    #[test]
    fn a_failed_uninstall_stops_the_cleanup_with_its_error() {
        let installed = installed_map(&[("opencv-python", "4.10.0.84")]);
        let result = remove_conflicting_module_distributions(&["opencv-python-headless"], &installed, |_| {
            Err("uninstall failed".to_string())
        });
        assert_eq!(result, Err("uninstall failed".to_string()));
    }

    #[test]
    fn missing_specs_apply_platform_markers() {
        let installed = installed_map(&[]);
        let required = [
            "onnxruntime; platform_system != \"Windows\"",
            "onnxruntime-directml; platform_system == \"Windows\"",
        ];
        let missing = missing_dependency_specs(&required, &installed);
        assert_eq!(
            missing.len(),
            1,
            "exactly one of the two mutually exclusive specs applies here"
        );
        if cfg!(target_os = "windows") {
            assert!(missing[0].starts_with("onnxruntime-directml"));
        } else {
            assert!(missing[0].starts_with("onnxruntime;"));
        }
    }

    #[test]
    fn evaluate_spec_reports_satisfied_missing_and_out_of_spec() {
        let installed = installed_map(&[("numpy", "2.4.4"), ("transformers", "5.1.0"), ("diffusers", "0.39.0")]);
        assert_eq!(evaluate_spec("numpy", &installed), SpecStatus::Satisfied { installed: "2.4.4".to_string() });
        assert_eq!(
            evaluate_spec("diffusers>=0.39,<0.40", &installed),
            SpecStatus::Satisfied { installed: "0.39.0".to_string() }
        );
        let out_of_spec = evaluate_spec("transformers>=4.57.1,<4.58", &installed);
        assert_eq!(out_of_spec, SpecStatus::OutOfSpec { installed: "5.1.0".to_string() });
        assert!(out_of_spec.is_missing_strict() && out_of_spec.is_missing_for_readiness());
        let missing = evaluate_spec("Pillow", &installed);
        assert_eq!(missing, SpecStatus::Missing { provided_by: None });
        assert!(missing.is_missing_strict() && missing.is_missing_for_readiness());
    }

    #[test]
    fn evaluate_spec_is_unverifiable_for_an_unreadable_spec_or_version() {
        let installed = installed_map(&[("easyocr", "not-a-version")]);
        let status = evaluate_spec("easyocr==1.7.2", &installed);
        assert_eq!(
            status,
            SpecStatus::Unverifiable { installed: Some("not-a-version".to_string()), reason: UnverifiableReason::VersionUnparsable }
        );
        assert!(status.is_missing_strict() && status.is_missing_for_readiness(), "fail-open toward installing");
        let status = evaluate_spec("weird[extra]>=1", &installed);
        assert_eq!(status, SpecStatus::Unverifiable { installed: None, reason: UnverifiableReason::SpecUnparsable });
        assert!(status.is_missing_for_readiness());
    }

    #[test]
    fn evaluate_spec_names_the_interchangeable_distribution_of_an_absent_unpinned_spec() {
        let installed = installed_map(&[("onnxruntime-gpu", "1.27.0"), ("easyocr", "1.7.1")]);
        let status = evaluate_spec("onnxruntime", &installed);
        assert_eq!(
            status,
            SpecStatus::Missing {
                provided_by: Some(ProvidedBy { distribution: "onnxruntime-gpu".to_string(), version: "1.27.0".to_string() })
            }
        );
        assert!(status.is_missing_strict(), "the strict rule keeps requiring the exact distribution");
        assert!(!status.is_missing_for_readiness(), "readiness accepts the interchangeable build");
        // A pin is never softened, neither by a family member nor otherwise.
        assert_eq!(evaluate_spec("onnxruntime==1.27.0", &installed), SpecStatus::Missing { provided_by: None });
        let pinned = evaluate_spec("easyocr==1.7.2", &installed);
        assert_eq!(pinned, SpecStatus::OutOfSpec { installed: "1.7.1".to_string() });
        assert!(pinned.is_missing_for_readiness());
    }

    #[test]
    fn evaluate_spec_skips_a_marker_for_another_platform() {
        let installed = installed_map(&[]);
        let windows_only = evaluate_spec("onnxruntime-directml; platform_system == \"Windows\"", &installed);
        let elsewhere = evaluate_spec("onnxruntime; platform_system != \"Windows\"", &installed);
        let (applies, skipped) = if cfg!(target_os = "windows") { (windows_only, elsewhere) } else { (elsewhere, windows_only) };
        assert_eq!(skipped, SpecStatus::NotForThisPlatform);
        assert!(!skipped.is_missing_strict() && !skipped.is_missing_for_readiness());
        assert_eq!(applies, SpecStatus::Missing { provided_by: None });
    }

    #[test]
    fn parse_pip_freeze_packages_normalizes_distribution_names() {
        let packages = parse_pip_freeze_packages(
            "deep_translator==1.11.4\nopencv-python==4.12.0\n# comment\n-e ./local\n",
        );

        assert_eq!(
            packages.get("deep-translator").map(String::as_str),
            Some("1.11.4")
        );
        assert_eq!(
            packages.get("opencv-python").map(String::as_str),
            Some("4.12.0")
        );
        assert!(!packages.contains_key("local"));
    }

    #[test]
    fn dependency_package_name_ignores_versions_and_markers() {
        let name = |dep: &'static str| Requirement::parse(dep).ok().map(|requirement| requirement.name);
        assert_eq!(name("onnxruntime; platform_system != \"Windows\""), Some("onnxruntime"));
        assert_eq!(name("torch==2.9.1"), Some("torch"));
        assert_eq!(normalize_package_name("deep_translator"), "deep-translator");
    }
}
