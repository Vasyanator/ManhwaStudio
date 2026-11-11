/*
File: telemetry.rs

Purpose:
The persisted side of the anonymous launch counter: the user's switch and the record of which
events were already counted, both in the `user_config` section `Telemetry`. This file owns the
frozen section and key spellings, the default, the pure readers, the process-global live switch
and the one write of a "counted" mark. Scheduling, the date rules and the HTTP request live in
the `ms-telemetry` crate; the Settings › General checkbox in `ms-settings-ui`.

Key items:
- TELEMETRY_SECTION / *_KEY      : the frozen `Telemetry` section and its four keys
- DEFAULT_ENABLED                : the switch's default (on); the defaults tree carries it
- enabled_from_user_settings()   : pure reader of the switch
- current() / set() / seed_from_user_settings() : the process-global live switch
- TelemetryState / state_from_user_settings() / read_state() : what was already counted
- SentMark / apply_sent_mark() / persist_sent_mark() : record one counted event

Notes:
- `install_sent`, `last_daily` ("YYYY-MM-DD", UTC) and `last_monthly` ("YYYY-MM", UTC) are
  NOT in the defaults tree: absent means "never counted". The date strings are stored and
  returned verbatim; their grammar and comparison belong to `ms-telemetry`.
- The live switch is a relaxed atomic: the settings pane flips it at once, the telemetry worker
  reads it before every check, so an unticked box stops sending even if its save failed.
- Readers never fail: a wrong-typed value resolves to the default / "not counted" with a
  warning, so a hand-edited config can at worst cause one extra count, never a crash.
*/

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use ms_docstore::{DocKind, DocRef};
use ms_log::runtime_log;
use serde_json::{Map, Value};

/// The `user_config` section of the launch counter. Frozen spelling (persisted).
pub const TELEMETRY_SECTION: &str = "Telemetry";
/// `Telemetry` key of the user's switch (JSON boolean). Frozen spelling.
pub const ENABLED_KEY: &str = "enabled";
/// `Telemetry` key: the one-time `install` event was counted (JSON boolean). Frozen spelling.
pub const INSTALL_SENT_KEY: &str = "install_sent";
/// `Telemetry` key: UTC day of the last counted `daily` event, `"YYYY-MM-DD"`. Frozen spelling.
pub const LAST_DAILY_KEY: &str = "last_daily";
/// `Telemetry` key: UTC month of the last counted `monthly` event, `"YYYY-MM"`. Frozen spelling.
pub const LAST_MONTHLY_KEY: &str = "last_monthly";

/// The switch's default: on (the user unticks it in Settings › General or starts with
/// `--no-telemetry`). The `Telemetry` default tree carries it.
pub const DEFAULT_ENABLED: bool = true;

/// Backing store of the live switch; relaxed suffices for one independent flag. Starts at the
/// default so a reader before the startup seed agrees with a fresh install.
static CURRENT: AtomicBool = AtomicBool::new(DEFAULT_ENABLED);

/// The live switch ([`DEFAULT_ENABLED`] until [`set`] or [`seed_from_user_settings`] ran).
#[must_use]
pub fn current() -> bool {
    CURRENT.load(Ordering::Relaxed)
}

/// Replaces the live switch; the telemetry worker obeys it at its next check. Nothing is
/// persisted here.
pub fn set(enabled: bool) {
    CURRENT.store(enabled, Ordering::Relaxed);
}

/// Seeds the live switch from a loaded `user_config` root (see [`enabled_from_user_settings`]).
pub fn seed_from_user_settings(user_settings: &Value) {
    set(enabled_from_user_settings(user_settings));
}

/// Reads the switch out of a user-config value: `Telemetry.enabled` when it is a JSON boolean.
/// Absent resolves silently to [`DEFAULT_ENABLED`]; a present non-boolean resolves to it with a
/// warning.
#[must_use]
pub fn enabled_from_user_settings(user_settings: &Value) -> bool {
    let Some(raw) = section(user_settings).and_then(|telemetry| telemetry.get(ENABLED_KEY)) else {
        return DEFAULT_ENABLED;
    };
    raw.as_bool().unwrap_or_else(|| {
        runtime_log::log_warn(format!("[telemetry] invalid {TELEMETRY_SECTION}.{ENABLED_KEY} value {raw} (expected true/false); using {DEFAULT_ENABLED}"));
        DEFAULT_ENABLED
    })
}

/// Which events were already counted for this data directory. `Default` is "nothing counted".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TelemetryState {
    /// The one-time `install` event was counted.
    pub install_sent: bool,
    /// UTC day of the last counted `daily` event, verbatim (`"YYYY-MM-DD"` when written by
    /// this program); `None` when never counted.
    pub last_daily: Option<String>,
    /// UTC month of the last counted `monthly` event, verbatim (`"YYYY-MM"` when written by
    /// this program); `None` when never counted.
    pub last_monthly: Option<String>,
}

/// Reads [`TelemetryState`] out of a user-config value. Absent keys read as "not counted"; a
/// wrong-typed value reads the same with a warning (the next check counts that event again).
#[must_use]
pub fn state_from_user_settings(user_settings: &Value) -> TelemetryState {
    let Some(telemetry) = section(user_settings) else {
        return TelemetryState::default();
    };
    let install_sent = match telemetry.get(INSTALL_SENT_KEY) {
        None => false,
        Some(raw) => raw.as_bool().unwrap_or_else(|| {
            runtime_log::log_warn(format!("[telemetry] invalid {TELEMETRY_SECTION}.{INSTALL_SENT_KEY} value {raw} (expected true/false); treating it as not sent"));
            false
        }),
    };
    TelemetryState { install_sent, last_daily: string_key(telemetry, LAST_DAILY_KEY), last_monthly: string_key(telemetry, LAST_MONTHLY_KEY) }
}

/// Reads [`TelemetryState`] from the user-config document at `user_config` exactly as stored
/// (no defaults, never writes; an absent document is "nothing counted"). Blocking: one
/// document read under its lock, so it runs on a worker.
///
/// # Errors
/// The document exists but cannot be read or does not parse (the path is in the context).
pub fn read_state(user_config: &Path) -> Result<TelemetryState> {
    let root = crate::read_raw_user_config(&DocRef::new(user_config, DocKind::UserConfig))?;
    Ok(state_from_user_settings(&root))
}

/// One counted event to record in `Telemetry`. The dates are written verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SentMark {
    /// Sets `install_sent = true`.
    Install,
    /// Sets `last_daily` to this UTC day (`"YYYY-MM-DD"`).
    Daily(String),
    /// Sets `last_monthly` to this UTC month (`"YYYY-MM"`).
    Monthly(String),
}

/// Applies `mark` to a user-config root (pure): creates the `Telemetry` object when absent (a
/// non-object root or section is replaced by an object) and keeps every other key.
pub fn apply_sent_mark(root: &mut Value, mark: &SentMark) {
    if !root.is_object() {
        *root = Value::Object(Map::new());
    }
    let Value::Object(root_obj) = root else {
        return;
    };
    crate::edit_section(root_obj, TELEMETRY_SECTION, |telemetry| {
        let (key, value) = match mark {
            SentMark::Install => (INSTALL_SENT_KEY, Value::Bool(true)),
            SentMark::Daily(day) => (LAST_DAILY_KEY, Value::String(day.clone())),
            SentMark::Monthly(month) => (LAST_MONTHLY_KEY, Value::String(month.clone())),
        };
        telemetry.insert(key.to_owned(), value);
    });
}

/// Records `mark` in the user-config document at `user_config`: ONE serialized
/// read-modify-write ([`crate::update_user_config_file`]), every other key kept. Blocking;
/// called by the telemetry worker right after the server counted the event.
///
/// # Errors
/// The document is malformed (left untouched) or cannot be read or written.
pub fn persist_sent_mark(user_config: &Path, mark: &SentMark) -> Result<()> {
    crate::update_user_config_file(user_config, |root| {
        apply_sent_mark(root, mark);
        Ok(())
    })
}

/// The `Telemetry` object of a user-config root, if it is one.
fn section(user_settings: &Value) -> Option<&Map<String, Value>> {
    user_settings.get(TELEMETRY_SECTION).and_then(Value::as_object)
}

/// A string key of the `Telemetry` object: `None` when absent, and (with a warning) when not a
/// string.
fn string_key(telemetry: &Map<String, Value>, key: &str) -> Option<String> {
    let raw = telemetry.get(key)?;
    if let Some(text) = raw.as_str() {
        return Some(text.to_owned());
    }
    runtime_log::log_warn(format!("[telemetry] invalid {TELEMETRY_SECTION}.{key} value {raw} (expected a string); treating it as never sent"));
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn switch_reader_falls_back_to_the_default() {
        assert_eq!(enabled_from_user_settings(&json!({})), DEFAULT_ENABLED);
        assert_eq!(enabled_from_user_settings(&json!({"Telemetry": "on"})), DEFAULT_ENABLED);
        assert_eq!(enabled_from_user_settings(&json!({"Telemetry": {}})), DEFAULT_ENABLED);
        assert_eq!(enabled_from_user_settings(&json!({"Telemetry": {"enabled": "false"}})), DEFAULT_ENABLED);
        assert!(!enabled_from_user_settings(&json!({"Telemetry": {"enabled": false}})));
        assert!(enabled_from_user_settings(&json!({"Telemetry": {"enabled": true}})));
    }

    /// The only test that writes the process-global switch: it restores it before returning.
    #[test]
    fn seed_and_set_round_trip_through_the_live_value() {
        let before = current();
        seed_from_user_settings(&json!({"Telemetry": {"enabled": false}}));
        assert!(!current());
        set(true);
        assert!(current());
        seed_from_user_settings(&json!({}));
        assert_eq!(current(), DEFAULT_ENABLED);
        set(before);
    }

    #[test]
    fn state_reader_treats_absent_and_wrong_types_as_not_sent() {
        assert_eq!(state_from_user_settings(&json!({})), TelemetryState::default());
        assert_eq!(state_from_user_settings(&json!({"Telemetry": []})), TelemetryState::default());
        let wrong = json!({"Telemetry": {"install_sent": "yes", "last_daily": 20261110, "last_monthly": null}});
        assert_eq!(state_from_user_settings(&wrong), TelemetryState::default());
        let stored = json!({"Telemetry": {"install_sent": true, "last_daily": "2026-11-10", "last_monthly": "2026-11"}});
        assert_eq!(
            state_from_user_settings(&stored),
            TelemetryState { install_sent: true, last_daily: Some("2026-11-10".into()), last_monthly: Some("2026-11".into()) }
        );
    }

    #[test]
    fn apply_sent_mark_creates_the_section_and_keeps_other_keys() {
        let mut root = json!({"General": {"theme": "dark"}, "Telemetry": {"enabled": false}});
        apply_sent_mark(&mut root, &SentMark::Install);
        apply_sent_mark(&mut root, &SentMark::Monthly("2026-11".into()));
        apply_sent_mark(&mut root, &SentMark::Daily("2026-11-10".into()));
        assert_eq!(
            root,
            json!({"General": {"theme": "dark"}, "Telemetry": {"enabled": false, "install_sent": true, "last_monthly": "2026-11", "last_daily": "2026-11-10"}})
        );
        let mut broken = json!([1, 2]);
        apply_sent_mark(&mut broken, &SentMark::Install);
        assert_eq!(broken, json!({"Telemetry": {"install_sent": true}}));
    }

    /// Persist then read back through the document store, on a scratch file (never the real
    /// `user_config`).
    #[test]
    fn persist_and_read_state_round_trip_on_a_scratch_document() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join(crate::USER_CONFIG_FILE);
        assert_eq!(read_state(&path)?, TelemetryState::default());
        std::fs::write(&path, r#"{"General": {"ui_language": "en"}}"#)?;
        persist_sent_mark(&path, &SentMark::Install)?;
        persist_sent_mark(&path, &SentMark::Daily("2026-11-10".into()))?;
        let state = read_state(&path)?;
        assert_eq!(state, TelemetryState { install_sent: true, last_daily: Some("2026-11-10".into()), last_monthly: None });
        let root: Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
        assert_eq!(root["General"]["ui_language"], json!("en"));
        Ok(())
    }

    #[test]
    fn default_tree_carries_the_switch_only() {
        let defaults = crate::user_config_defaults();
        assert_eq!(defaults[TELEMETRY_SECTION], json!({ENABLED_KEY: DEFAULT_ENABLED}));
    }
}
