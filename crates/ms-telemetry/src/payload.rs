/*
File: crates/ms-telemetry/src/payload.rs

Purpose:
The body of one ping and the facts it carries: the event name, the program version (checked
against the server's grammar before anything is sent), the OS and the CPU architecture.

Key items:
- Ping                 : the serde body `{"event","version","os","arch"}` (exact key set; the
                         server rejects unknown fields)
- is_valid_version()   : the server's version grammar, mirrored
- os_name() / arch_name() : the build target's OS and architecture as the server names them

Notes:
Pure; no I/O, no logging.
*/

use serde::Serialize;

/// One ping body. Field names and the closed value sets are the server's contract
/// (`POST /v1/ping`, unknown fields rejected); nothing else is ever added.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Ping<'a> {
    /// `install`, `daily` or `monthly` (`schedule::Event::wire_name`).
    pub event: &'static str,
    /// The program version, already accepted by [`is_valid_version`].
    pub version: &'a str,
    /// `windows`, `linux`, `macos` or `android` ([`os_name`]).
    pub os: &'static str,
    /// `x86_64`, `aarch64` or `other` ([`arch_name`]).
    pub arch: &'static str,
}

impl Ping<'_> {
    /// The JSON body of this ping (key order: event, version, os, arch).
    ///
    /// # Errors
    /// Never in practice (four string fields); the serializer's error is passed through rather
    /// than unwrapped.
    pub fn to_json(&self) -> serde_json::Result<String> {
        serde_json::to_string(self)
    }
}

/// Whether `version` matches the server's grammar: a commit count of 1 to 7 digits without a
/// leading zero (`"367"`), or `N.N.N` whose parts have 1 to 3 digits without a leading zero
/// (a lone `"0"` part is allowed: `"367.0.0"`). Both forms `MS_APP_VERSION` takes (commit count,
/// or `CARGO_PKG_VERSION` without git) pass; build metadata (`+hash`) does not.
#[must_use]
pub fn is_valid_version(version: &str) -> bool {
    if is_plain_number(version, 7) && version != "0" {
        return true;
    }
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3 && parts.iter().all(|part| is_plain_number(part, 3))
}

/// `text` is 1..=`max_digits` ASCII digits, with no leading zero unless it is exactly `"0"`.
fn is_plain_number(text: &str, max_digits: usize) -> bool {
    let len = text.len();
    (1..=max_digits).contains(&len) && text.bytes().all(|byte| byte.is_ascii_digit()) && (len == 1 || !text.starts_with('0'))
}

/// The build target's OS as the server names it; `None` for any other OS (the counter then
/// stays off, `gates::DisabledBy::UnknownOs`).
#[must_use]
pub const fn os_name() -> Option<&'static str> {
    if cfg!(target_os = "windows") {
        Some("windows")
    } else if cfg!(target_os = "android") {
        Some("android")
    } else if cfg!(target_os = "macos") {
        Some("macos")
    } else if cfg!(target_os = "linux") {
        Some("linux")
    } else {
        None
    }
}

/// The build target's CPU architecture as the server names it: `x86_64`, `aarch64`, else
/// `other`.
#[must_use]
pub const fn arch_name() -> &'static str {
    if cfg!(target_arch = "x86_64") {
        "x86_64"
    } else if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else {
        "other"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_grammar_matches_the_server() {
        for valid in ["1", "9", "367", "1234567", "367.0.0", "0.0.0", "1.22.333", "10.0.1"] {
            assert!(is_valid_version(valid), "{valid}");
        }
        for invalid in ["", "0", "01", "12345678", "367.0", "367.0.0.0", "1.2.3+abc", "1.02.3", "1.2.1000", "v367", "367 ", " 367", "1..3", "-1", "३६७"] {
            assert!(!is_valid_version(invalid), "{invalid}");
        }
    }

    #[test]
    fn ping_json_has_exactly_the_contract_shape() -> serde_json::Result<()> {
        let ping = Ping { event: "daily", version: "367", os: "linux", arch: "x86_64" };
        assert_eq!(ping.to_json()?, r#"{"event":"daily","version":"367","os":"linux","arch":"x86_64"}"#);
        Ok(())
    }

    #[test]
    fn os_and_arch_follow_the_build_target() {
        let expected_os = if cfg!(target_os = "linux") {
            Some("linux")
        } else if cfg!(target_os = "windows") {
            Some("windows")
        } else if cfg!(target_os = "macos") {
            Some("macos")
        } else if cfg!(target_os = "android") {
            Some("android")
        } else {
            None
        };
        assert_eq!(os_name(), expected_os);
        assert!(["x86_64", "aarch64", "other"].contains(&arch_name()));
        assert_eq!(arch_name() == "x86_64", cfg!(target_arch = "x86_64"));
    }
}
