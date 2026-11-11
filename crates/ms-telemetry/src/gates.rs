/*
File: crates/ms-telemetry/src/gates.rs

Purpose:
The gates that keep the launch counter off for the whole process, decided once at start: the
platform, the `--no-telemetry` flag, a repository build, a source checkout, a version the
server would reject and an OS the server does not know. The user's switch is NOT here: it can
change at runtime, so the worker reads it before every check (`ms_config::telemetry::current`).

Key items:
- StaticGates          : the facts, gathered by `StaticGates::probe` (I/O) or built in tests
- DisabledBy           : the first gate that is closed, with its log text
- StaticGates::disabled_by() : the pure decision

Notes:
`probe` asks `ms_config::repo_build_root` about the running executable and
`ms_config::is_source_checkout` about `ms_config::program_dir()`: the owners of those rules.
*/

use std::fmt;
use std::path::PathBuf;

use ms_platform::PlatformFeature;

use crate::payload;

/// The process-wide facts of the start decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(clippy::struct_excessive_bools, reason = "six independent yes/no facts of one decision; an enum per fact would add nothing")]
pub struct StaticGates {
    /// `PlatformFeature::Telemetry` is available on this target.
    pub platform_available: bool,
    /// `--no-telemetry` was given.
    pub cli_disabled: bool,
    /// The executable lies in `<repo>/target/<profile>/` (`ms_config::repo_build_root`).
    pub repo_build: bool,
    /// The program directory is a source checkout (`ms_config::is_source_checkout`).
    pub source_checkout: bool,
    /// The program version matches the server's grammar (`payload::is_valid_version`).
    pub version_valid: bool,
    /// The OS has a server name (`payload::os_name`).
    pub os_known: bool,
}

/// Why the counter is off for this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisabledBy {
    /// `PlatformFeature::Telemetry` is not available here.
    Platform,
    /// The `--no-telemetry` command-line flag.
    CliFlag,
    /// The executable is a repository build (`target/<profile>/`).
    RepositoryBuild,
    /// The program directory is a source checkout (`Cargo.toml` + `.git`).
    SourceCheckout,
    /// The program version does not match the server's grammar.
    InvalidVersion,
    /// The OS is none of windows / linux / macos / android.
    UnknownOs,
}

impl fmt::Display for DisabledBy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DisabledBy::Platform => "not available on this platform",
            DisabledBy::CliFlag => "disabled by --no-telemetry",
            DisabledBy::RepositoryBuild => "repository build (target/<profile>)",
            DisabledBy::SourceCheckout => "the program directory is a source checkout",
            DisabledBy::InvalidVersion => "the program version does not match the server's grammar",
            DisabledBy::UnknownOs => "the OS has no server name",
        })
    }
}

impl StaticGates {
    /// Gathers the facts for this process. Blocking: reads the executable path and probes the
    /// program directory (a few `exists` checks), so it runs on the telemetry worker. A missing
    /// executable path counts as "not a repository build".
    #[must_use]
    pub fn probe(cli_disabled: bool, app_version: &str) -> Self {
        let repo_build = std::env::current_exe().ok().and_then(|exe| ms_config::repo_build_root(&exe)).is_some();
        let program_dir: PathBuf = ms_config::program_dir();
        Self {
            platform_available: PlatformFeature::Telemetry.is_available(),
            cli_disabled,
            repo_build,
            source_checkout: ms_config::is_source_checkout(&program_dir),
            version_valid: payload::is_valid_version(app_version),
            os_known: payload::os_name().is_some(),
        }
    }

    /// The first closed gate, in the order platform, flag, repository build, source checkout,
    /// version, OS; `None` when the counter may run.
    #[must_use]
    pub const fn disabled_by(&self) -> Option<DisabledBy> {
        if !self.platform_available {
            Some(DisabledBy::Platform)
        } else if self.cli_disabled {
            Some(DisabledBy::CliFlag)
        } else if self.repo_build {
            Some(DisabledBy::RepositoryBuild)
        } else if self.source_checkout {
            Some(DisabledBy::SourceCheckout)
        } else if !self.version_valid {
            Some(DisabledBy::InvalidVersion)
        } else if !self.os_known {
            Some(DisabledBy::UnknownOs)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPEN: StaticGates = StaticGates { platform_available: true, cli_disabled: false, repo_build: false, source_checkout: false, version_valid: true, os_known: true };

    #[test]
    fn every_gate_closes_the_counter_on_its_own() {
        assert_eq!(OPEN.disabled_by(), None);
        assert_eq!(StaticGates { platform_available: false, ..OPEN }.disabled_by(), Some(DisabledBy::Platform));
        assert_eq!(StaticGates { cli_disabled: true, ..OPEN }.disabled_by(), Some(DisabledBy::CliFlag));
        assert_eq!(StaticGates { repo_build: true, ..OPEN }.disabled_by(), Some(DisabledBy::RepositoryBuild));
        assert_eq!(StaticGates { source_checkout: true, ..OPEN }.disabled_by(), Some(DisabledBy::SourceCheckout));
        assert_eq!(StaticGates { version_valid: false, ..OPEN }.disabled_by(), Some(DisabledBy::InvalidVersion));
        assert_eq!(StaticGates { os_known: false, ..OPEN }.disabled_by(), Some(DisabledBy::UnknownOs));
    }

    #[test]
    fn the_first_closed_gate_is_reported() {
        let all_closed = StaticGates { platform_available: false, cli_disabled: true, repo_build: true, source_checkout: true, version_valid: false, os_known: false };
        assert_eq!(all_closed.disabled_by(), Some(DisabledBy::Platform));
        assert_eq!(StaticGates { cli_disabled: true, repo_build: true, ..OPEN }.disabled_by(), Some(DisabledBy::CliFlag));
    }

    /// The test binary runs from `target/<profile>/deps/`, which is NOT a repository-build
    /// layout, but the working directory of `cargo test` is the crate inside this checkout.
    /// So the probe must at least see the flag and the version it was given.
    #[test]
    fn probe_reports_the_given_facts() {
        let gates = StaticGates::probe(true, "367");
        assert!(gates.cli_disabled);
        assert!(gates.version_valid);
        assert_eq!(gates.platform_available, PlatformFeature::Telemetry.is_available());
        assert!(!StaticGates::probe(false, "not-a-version").version_valid);
    }
}
