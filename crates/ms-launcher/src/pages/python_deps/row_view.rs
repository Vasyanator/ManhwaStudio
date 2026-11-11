/*
File: crates/ms-launcher/src/pages/python_deps/row_view.rs

Purpose:
GUI-free presentation of the Python dependencies tab: how one report row, the PyTorch row and
a scan error are shown (status, colour role, offered button or note) and their localized texts.

Main responsibilities:
- `row_view`: `DependencyRow` -> `RowView` (installed text, `StatusView`, `Tone`, `ActionView`);
- `torch_row_view`: `TorchRow` -> `TorchRowView`;
- the localized wording of statuses, notes and scan errors.

Notes:
Nothing is decided here: whether a row needs a repair and whether the tab may run it come from
`ms_installer::python_deps` (`SpecStatus`, `RepairAvailability`); this file only maps them to
what the user sees. Tests next to it.
*/

use egui::Color32;
use ms_installer::python_deps::{DependencyRow, DependencyScanError, RepairAvailability, SpecStatus, TorchRow};
use ms_installer::torch::TorchReadiness;

use crate::theme;

/// The colour role of a status text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tone {
    /// Satisfied (also through an interchangeable distribution).
    Good,
    /// Cannot be verified, or waits for something else (PyTorch first).
    Notice,
    /// Needs a repair: missing or out of the required range.
    Bad,
    /// Informational or managed elsewhere: drawn greyed.
    Muted,
}

impl Tone {
    /// The launcher palette colour of the role.
    pub(super) fn color(self) -> Color32 {
        match self {
            Tone::Good => theme::STATUS_SUCCESS,
            Tone::Notice => theme::NOTICE_TEXT,
            Tone::Bad => theme::STATUS_ERROR,
            Tone::Muted => theme::TEXT_FAINT,
        }
    }
}

/// What the status column says about a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum StatusView {
    /// Installed at an accepted version.
    Ok,
    /// Not installed.
    Missing,
    /// Installed, but `installed` is outside `required` (the specifier text).
    OutOfSpec { installed: String, required: String },
    /// Not installed itself, but `distribution` `version` provides the same module.
    ProvidedBy { distribution: String, version: String },
    /// The spec or the installed version cannot be read.
    Unverifiable,
    /// The spec does not apply here (the report leaves such rows out; kept for exhaustiveness).
    NotForThisPlatform,
}

/// What the action column shows for a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ActionView {
    /// Nothing to do.
    None,
    /// "Install" for a package that is not installed; `enabled` is false while any job runs.
    Install { enabled: bool },
    /// "Repair" for an installed package that needs another version; `enabled` as above.
    Repair { enabled: bool },
    /// A torch-dependent extra installed by the PyTorch tab, never here (greyed note).
    ManagedByTorchUpgrade,
    /// A torch-dependent extra that needs PyTorch installed first (note).
    NeedsTorchFirst,
}

/// One dependency row as drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RowView {
    /// The installed version text; `None` when not installed.
    pub(super) installed: Option<String>,
    pub(super) status: StatusView,
    pub(super) tone: Tone,
    pub(super) action: ActionView,
}

/// The PyTorch row as drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TorchRowView {
    /// The localized status text.
    pub(super) status: String,
    pub(super) tone: Tone,
}

/// Maps a report row to its presentation. `actions_enabled` is false while a scan or any
/// environment job runs: an offered button is then drawn disabled.
///
/// Status from `row.status`; a `ManagedByTorchUpgrade` row is greyed (`Tone::Muted`) whatever
/// its status. The button exists only for `RepairAvailability::Offered`: "Install" when nothing
/// is installed, "Repair" when a version is.
pub(super) fn row_view(row: &DependencyRow, actions_enabled: bool) -> RowView {
    let (installed, status, tone) = match &row.status {
        SpecStatus::Satisfied { installed } => (Some(installed.clone()), StatusView::Ok, Tone::Good),
        SpecStatus::OutOfSpec { installed } => {
            (Some(installed.clone()), StatusView::OutOfSpec { installed: installed.clone(), required: row.required.clone() }, Tone::Bad)
        }
        SpecStatus::Missing { provided_by: None } => (None, StatusView::Missing, Tone::Bad),
        SpecStatus::Missing { provided_by: Some(provider) } => (
            None,
            StatusView::ProvidedBy { distribution: provider.distribution.clone(), version: provider.version.clone() },
            Tone::Good,
        ),
        SpecStatus::Unverifiable { installed, reason: _ } => (installed.clone(), StatusView::Unverifiable, Tone::Notice),
        SpecStatus::NotForThisPlatform => (None, StatusView::NotForThisPlatform, Tone::Muted),
    };
    let action = match row.repair {
        RepairAvailability::NotNeeded => ActionView::None,
        RepairAvailability::Offered if installed.is_some() => ActionView::Repair { enabled: actions_enabled },
        RepairAvailability::Offered => ActionView::Install { enabled: actions_enabled },
        RepairAvailability::ManagedByTorchUpgrade => ActionView::ManagedByTorchUpgrade,
        RepairAvailability::NeedsTorchFirst => ActionView::NeedsTorchFirst,
    };
    let tone = if action == ActionView::ManagedByTorchUpgrade { Tone::Muted } else { tone };
    RowView { installed, status, tone, action }
}

/// Maps the PyTorch row to its presentation: greyed "not required" when the install type does
/// not use PyTorch, else OK for `Current` and the installer's own readiness message otherwise.
pub(super) fn torch_row_view(row: &TorchRow) -> TorchRowView {
    if !row.applicable {
        return TorchRowView { status: t!("launcher.settings.python_deps.torch_not_applicable_label").to_string(), tone: Tone::Muted };
    }
    match row.readiness.user_message(row.required_torch) {
        None => TorchRowView { status: t!("launcher.settings.python_deps.status_ok_label").to_string(), tone: Tone::Good },
        Some(message) => {
            let tone = match row.readiness {
                TorchReadiness::Current => Tone::Good,
                TorchReadiness::Missing
                | TorchReadiness::Outdated { .. }
                | TorchReadiness::FlavourMismatch { .. }
                | TorchReadiness::DevicePackagesMissing { .. } => Tone::Bad,
            };
            TorchRowView { status: message, tone }
        }
    }
}

/// The localized status text of `status`.
pub(super) fn status_text(status: &StatusView) -> String {
    match status {
        StatusView::Ok => t!("launcher.settings.python_deps.status_ok_label").to_string(),
        StatusView::Missing => t!("launcher.settings.python_deps.status_missing_label").to_string(),
        StatusView::OutOfSpec { installed, required } => {
            tf!("launcher.settings.python_deps.status_out_of_spec_label", installed = installed, required = required_text(required))
        }
        StatusView::ProvidedBy { distribution, version } => {
            tf!("launcher.settings.python_deps.status_provided_by_label", distribution = distribution, version = version)
        }
        StatusView::Unverifiable => t!("launcher.settings.python_deps.status_unverifiable_label").to_string(),
        StatusView::NotForThisPlatform => t!("launcher.settings.python_deps.status_not_for_platform_label").to_string(),
    }
}

/// The required-version cell: the specifier text, or "any version" when there is none.
pub(super) fn required_text(required: &str) -> &str {
    if required.is_empty() { t!("launcher.settings.python_deps.any_version_label") } else { required }
}

/// The installed-version cell: the version, or a dash-like "not installed" text.
pub(super) fn installed_text(installed: Option<&str>) -> &str {
    installed.unwrap_or(t!("launcher.settings.python_deps.not_installed_label"))
}

/// The localized explanation of a scan error. `InstallTypeUnknown` is the notice shown
/// instead of the table.
pub(super) fn scan_error_text(error: &DependencyScanError) -> String {
    match error {
        DependencyScanError::InstallTypeUnknown => t!("launcher.settings.python_deps.install_type_none_notice_label").to_string(),
        DependencyScanError::PythonNotFound(message) => tf!("launcher.settings.python_deps.python_missing_error", err = message),
        DependencyScanError::FreezeFailed(message) => tf!("launcher.settings.python_deps.scan_failed_error", err = message),
    }
}

#[cfg(test)]
mod tests {
    use super::{ActionView, StatusView, Tone, row_view, torch_row_view};
    use ms_installer::python_deps::{DependencyGroup, DependencyRow, ProvidedBy, RepairAvailability, SpecStatus, TorchRow, UnverifiableReason};
    use ms_installer::torch::TorchReadiness;

    fn row(status: SpecStatus, repair: RepairAvailability) -> DependencyRow {
        DependencyRow {
            spec: "transformers>=4.57.1,<4.58",
            package: "transformers".to_string(),
            required: ">=4.57.1,<4.58".to_string(),
            group: DependencyGroup::Base,
            status,
            repair,
        }
    }

    #[test]
    fn a_satisfied_row_is_good_and_offers_nothing() {
        let view = row_view(&row(SpecStatus::Satisfied { installed: "4.57.1".to_string() }, RepairAvailability::NotNeeded), true);
        assert_eq!(view.installed.as_deref(), Some("4.57.1"));
        assert_eq!((view.status, view.tone, view.action), (StatusView::Ok, Tone::Good, ActionView::None));
    }

    #[test]
    fn an_offered_missing_row_gets_install_and_an_out_of_spec_row_gets_repair() {
        let missing = row_view(&row(SpecStatus::Missing { provided_by: None }, RepairAvailability::Offered), true);
        assert_eq!(missing.installed, None);
        assert_eq!((missing.status, missing.tone, missing.action), (StatusView::Missing, Tone::Bad, ActionView::Install { enabled: true }));

        let outdated = row_view(&row(SpecStatus::OutOfSpec { installed: "4.40.0".to_string() }, RepairAvailability::Offered), true);
        assert_eq!(outdated.installed.as_deref(), Some("4.40.0"));
        assert_eq!(
            outdated.status,
            StatusView::OutOfSpec { installed: "4.40.0".to_string(), required: ">=4.57.1,<4.58".to_string() }
        );
        assert_eq!((outdated.tone, outdated.action), (Tone::Bad, ActionView::Repair { enabled: true }));
    }

    #[test]
    fn a_row_provided_by_another_distribution_is_good_without_a_button() {
        let provided = ProvidedBy { distribution: "onnxruntime-gpu".to_string(), version: "1.22.0".to_string() };
        let view = row_view(&row(SpecStatus::Missing { provided_by: Some(provided) }, RepairAvailability::NotNeeded), true);
        assert_eq!(view.status, StatusView::ProvidedBy { distribution: "onnxruntime-gpu".to_string(), version: "1.22.0".to_string() });
        assert_eq!((view.tone, view.action), (Tone::Good, ActionView::None));
    }

    #[test]
    fn unverifiable_rows_are_notices_and_follow_the_offer() {
        let installed = row_view(
            &row(
                SpecStatus::Unverifiable { installed: Some("weird".to_string()), reason: UnverifiableReason::VersionUnparsable },
                RepairAvailability::Offered,
            ),
            true,
        );
        assert_eq!((installed.status, installed.tone, installed.action), (StatusView::Unverifiable, Tone::Notice, ActionView::Repair { enabled: true }));

        let absent = row_view(
            &row(SpecStatus::Unverifiable { installed: None, reason: UnverifiableReason::SpecUnparsable }, RepairAvailability::Offered),
            true,
        );
        assert_eq!(absent.action, ActionView::Install { enabled: true });
    }

    #[test]
    fn rows_managed_by_the_torch_upgrade_are_greyed_without_a_button() {
        for status in [SpecStatus::Missing { provided_by: None }, SpecStatus::Satisfied { installed: "1.0".to_string() }] {
            let view = row_view(&row(status, RepairAvailability::ManagedByTorchUpgrade), true);
            assert_eq!((view.tone, view.action), (Tone::Muted, ActionView::ManagedByTorchUpgrade));
        }
    }

    #[test]
    fn rows_needing_torch_first_keep_their_status_colour_and_get_a_note() {
        let view = row_view(&row(SpecStatus::Missing { provided_by: None }, RepairAvailability::NeedsTorchFirst), true);
        assert_eq!((view.status, view.tone, view.action), (StatusView::Missing, Tone::Bad, ActionView::NeedsTorchFirst));
    }

    #[test]
    fn a_busy_tab_draws_offered_buttons_disabled() {
        let missing = row_view(&row(SpecStatus::Missing { provided_by: None }, RepairAvailability::Offered), false);
        assert_eq!(missing.action, ActionView::Install { enabled: false });
        let outdated = row_view(&row(SpecStatus::OutOfSpec { installed: "1.0".to_string() }, RepairAvailability::Offered), false);
        assert_eq!(outdated.action, ActionView::Repair { enabled: false });
    }

    fn torch(readiness: TorchReadiness, applicable: bool) -> TorchRow {
        TorchRow { torch: Some("2.9.0+cpu".to_string()), torchvision: None, required_torch: "2.9.0", readiness, applicable }
    }

    #[test]
    fn the_torch_row_is_muted_when_not_required_and_follows_readiness_otherwise() {
        assert_eq!(torch_row_view(&torch(TorchReadiness::Missing, false)).tone, Tone::Muted);
        assert_eq!(torch_row_view(&torch(TorchReadiness::Current, true)).tone, Tone::Good);
        let outdated = torch_row_view(&torch(TorchReadiness::Outdated { installed: "2.8.0".to_string(), required: "2.9.0".to_string() }, true));
        assert_eq!(outdated.tone, Tone::Bad);
        assert!(!outdated.status.is_empty());
        assert_eq!(torch_row_view(&torch(TorchReadiness::Missing, true)).tone, Tone::Bad);
    }
}
