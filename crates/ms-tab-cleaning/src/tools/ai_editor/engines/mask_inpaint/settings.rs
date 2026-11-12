/*
File: cleaning/tools/ai_editor/engines/mask_inpaint/settings.rs

Purpose:
What one entry of the mask-inpaint engine persists to its own settings file (the descriptor's
`settings_path`): a flat JSON object `{ "<param key>": <u32>, … }`. WHEN the file is written is
the shared `SettingsSaver`'s decision; this file only reads it (shared `read_settings_file`) and
writes it (shared `write_settings_json`).

Main responsibilities:
- own `MaskInpaintSettings`, the per-key read with clamping and default (`value`), the wire view
  (`normalized_params`) and the persisted view (`persisted`);
- read the file on a worker (`load_mask_inpaint_settings*`) and write it
  (`save_mask_inpaint_settings`); a test process does neither on the real path
  (`user_data_suppressed_by_tests`).

Key structures:
- `MaskInpaintSettings`, `MaskInpaintSettingsLoad`

Notes:
A key the descriptor does not declare is kept verbatim (a newer build's parameter, a hand-added
note) and never sent. A declared key whose value is not a non-negative integer reads as the
parameter's default; a value above `u32::MAX` saturates and is then clamped. Only a document that
is not a JSON object is damaged: it is moved aside, or saving is blocked when that fails.
*/

use super::*;

/// The persisted parameters of one entry: the file's JSON object, verbatim.
///
/// Read through [`Self::value`], never by indexing `values`: that is what applies the range and
/// the default.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct MaskInpaintSettings {
    pub(super) values: Map<String, Value>,
}

impl MaskInpaintSettings {
    /// The value of `param`, inside its range: the stored integer clamped (saturated to `u32`
    /// first), or the parameter's default when the key is absent or not a non-negative integer.
    #[must_use]
    pub(super) fn value(&self, param: &IntParam) -> u32 {
        self.values
            .get(param.key)
            .and_then(Value::as_u64)
            .map_or(param.default, |stored| param.clamp(u32::try_from(stored).unwrap_or(u32::MAX)))
    }

    /// Stores `value` (clamped) under `param`'s key.
    pub(super) fn set_value(&mut self, param: &IntParam, value: u32) {
        self.values.insert(param.key.to_string(), Value::from(param.clamp(value)));
    }

    /// The `params` object of a request: EXACTLY the descriptor's keys, each at its effective
    /// value. A foreign key never reaches the wire.
    #[must_use]
    pub(super) fn normalized_params(&self, desc: &MaskInpaintDescriptor) -> Map<String, Value> {
        desc.params.iter().map(|param| (param.key.to_string(), Value::from(self.value(param)))).collect()
    }

    /// The document written to disk: every stored key kept, the descriptor's keys replaced by
    /// their effective values, so a hand-edited out-of-range value does not persist itself.
    #[must_use]
    pub(super) fn persisted(&self, desc: &MaskInpaintDescriptor) -> Self {
        let mut values = self.values.clone();
        values.extend(self.normalized_params(desc));
        Self { values }
    }
}

/// The outcome of the settings load the engine applies on the GUI thread.
#[derive(Debug, Clone)]
pub(super) struct MaskInpaintSettingsLoad {
    pub(super) settings: MaskInpaintSettings,
    /// What was wrong with the file (moved aside, or saving blocked); `None` when nothing was.
    pub(super) problem: Option<SettingsProblem>,
}

impl MaskInpaintSettingsLoad {
    /// Whether the engine must not write the settings file this session.
    #[must_use]
    pub(super) fn save_blocked(&self) -> bool {
        matches!(self.problem, Some(SettingsProblem::SaveBlocked(_)))
    }
}

/// Reads the settings file of `desc`. Runs on a worker thread. A test process reads nothing
/// (and so never moves a damaged file aside) and gets the first-run answer: empty settings, no
/// problem (`user_data_suppressed_by_tests`: the path is the user's real data directory).
#[must_use]
pub(super) fn load_mask_inpaint_settings(desc: &MaskInpaintDescriptor) -> MaskInpaintSettingsLoad {
    if user_data_suppressed_by_tests() {
        return MaskInpaintSettingsLoad { settings: MaskInpaintSettings::default(), problem: None };
    }
    load_mask_inpaint_settings_from(desc, &(desc.settings_path)(), unix_now_secs())
}

/// Reads the settings file at `path` under the shared rules (`read_settings_file`): missing ->
/// empty settings (every parameter at its default); not a JSON object -> moved aside to
/// `<stem>.malformed-<unix_secs>[-<n>].json` and defaults; unreadable or unmovable -> defaults with
/// saving BLOCKED. The problem is reported for the panel either way.
#[must_use]
pub(super) fn load_mask_inpaint_settings_from(desc: &MaskInpaintDescriptor, path: &Path, unix_secs: u64) -> MaskInpaintSettingsLoad {
    let read = read_settings_file(path, unix_secs, desc.log_label, parse_settings);
    MaskInpaintSettingsLoad { settings: read.document.unwrap_or_default(), problem: read.problem }
}

/// Parses one settings document: only a JSON OBJECT is one; its values are kept verbatim.
///
/// # Errors
/// A `serde_json` error when the value is not an object (the loader then moves the file aside).
fn parse_settings(value: &Value) -> Result<MaskInpaintSettings, serde_json::Error> {
    value
        .as_object()
        .map(|values| MaskInpaintSettings { values: values.clone() })
        .ok_or_else(|| <serde_json::Error as serde::de::Error>::custom("the settings document is not a JSON object"))
}

/// Writes `settings` (its [`MaskInpaintSettings::persisted`] view) to the settings file of `desc`,
/// replacing it atomically. Runs on a worker (the saver's, or the studio teardown worker); reached
/// through the descriptor's `save_settings`.
///
/// A test process writes NOTHING and answers `Ok(())` (`user_data_suppressed_by_tests`:
/// this crate's tests, and another crate's test that armed the latch before building the
/// cleaning tab): the path is the user's real data directory, and the saver's teardown flush
/// can reach this function from any test that leaves a loaded, dirty engine behind.
///
/// # Errors
/// A user-facing message when the directory cannot be created, the settings cannot be
/// serialized, or the write fails.
pub(super) fn save_mask_inpaint_settings(desc: &MaskInpaintDescriptor, settings: &MaskInpaintSettings) -> Result<(), String> {
    if user_data_suppressed_by_tests() {
        ms_log::runtime_log::log_info(format!("[cleaning] {} settings not written: a test process never writes the user's settings file", desc.log_label));
        return Ok(());
    }
    let model = (desc.title)();
    write_settings_json(&(desc.settings_path)(), &settings.persisted(desc)).map_err(|err| match err {
        SettingsWriteError::CreateDir(err) => tf!("cleaning.settings_io.create_dir_error", err = err),
        SettingsWriteError::Serialize(err) => tf!("cleaning.tools.mask_inpaint.serialize_settings_error", model = model, err = err),
        SettingsWriteError::Write(err) => tf!("cleaning.tools.mask_inpaint.write_settings_error", model = model, err = err),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ai_editor::engines::mask_inpaint::models::test_support::test_descriptor;

    /// A unique scratch directory under the OS temp dir, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            static SERIAL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let serial = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("ms_mask_inpaint_settings_{name}_{}_{serial}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("create the scratch dir");
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            if let Err(err) = std::fs::remove_dir_all(&self.0) {
                eprintln!("could not remove the scratch dir {}: {err}", self.0.display());
            }
        }
    }

    fn settings(json: &str) -> MaskInpaintSettings {
        serde_json::from_str(json).expect("a settings object")
    }

    /// Absent, out of range, oversized and non-integer values: each reads inside the range.
    #[test]
    fn a_value_is_clamped_or_defaulted() {
        let desc = test_descriptor();
        let size = &desc.params[0];
        assert_eq!(MaskInpaintSettings::default().value(size), size.default, "absent -> default");
        assert_eq!(settings(r#"{"size": 1}"#).value(size), size.min, "below -> min");
        assert_eq!(settings(r#"{"size": 99999999999}"#).value(size), size.max, "above u32 -> saturated, then max");
        assert_eq!(settings(r#"{"size": 300}"#).value(size), 300);
        for wrong in [r#"{"size": "big"}"#, r#"{"size": -5}"#, r#"{"size": 512.5}"#, r#"{"size": null}"#] {
            assert_eq!(settings(wrong).value(size), size.default, "{wrong}: not an integer -> default");
        }
    }

    /// The wire carries exactly the descriptor's keys; a foreign key is persisted, never sent.
    #[test]
    fn a_foreign_key_is_kept_on_disk_and_never_sent() {
        let desc = test_descriptor();
        let stored = settings(r#"{"size": 5000, "later_param": "x"}"#);
        let params = stored.normalized_params(desc);
        assert_eq!(Value::Object(params), json!({ "size": desc.params[0].max, "steps": desc.params[1].default }));
        let persisted = stored.persisted(desc);
        assert_eq!(persisted.values.get("later_param"), Some(&json!("x")), "kept verbatim");
        assert_eq!(persisted.values.get("size"), Some(&json!(desc.params[0].max)), "clamped on disk too");
        assert_eq!(persisted.values.get("steps"), Some(&json!(desc.params[1].default)), "a missing key is written at its default");
    }

    #[test]
    fn set_value_clamps() {
        let desc = test_descriptor();
        let mut stored = MaskInpaintSettings::default();
        stored.set_value(&desc.params[0], 0);
        assert_eq!(stored.values.get("size"), Some(&json!(desc.params[0].min)));
    }

    /// Missing -> defaults, no problem; an object -> read; not an object -> moved aside.
    #[test]
    fn the_file_rules_are_the_shared_ones() {
        let desc = test_descriptor();
        let scratch = Scratch::new("rules");
        let path = scratch.0.join("x_engine_settings.json");
        let missing = load_mask_inpaint_settings_from(desc, &path, 1);
        assert_eq!(missing.settings, MaskInpaintSettings::default());
        assert!(missing.problem.is_none());

        std::fs::write(&path, r#"{ "size": 300, "note": true }"#).expect("write");
        let valid = load_mask_inpaint_settings_from(desc, &path, 1);
        assert_eq!(valid.settings.value(&desc.params[0]), 300);
        assert_eq!(valid.settings.values.get("note"), Some(&json!(true)));
        assert!(valid.problem.is_none());

        for damaged in ["{ not json", "[1, 2]", "3"] {
            std::fs::write(&path, damaged).expect("write");
            let load = load_mask_inpaint_settings_from(desc, &path, 7);
            let Some(SettingsProblem::MovedAside(aside)) = load.problem.clone() else {
                panic!("{damaged:?}: {:?}", load.problem);
            };
            assert!(!load.save_blocked());
            assert_eq!(std::fs::read_to_string(&aside).expect("the aside copy"), damaged, "kept byte for byte");
            std::fs::remove_file(&aside).expect("remove the aside copy");
            assert_eq!(load.settings, MaskInpaintSettings::default());
        }
    }

    /// A test build never writes the user's settings file; the writer still answers `Ok`, which
    /// the saver reads as "nothing owed".
    #[test]
    fn a_test_build_writes_nothing() {
        let desc = test_descriptor();
        assert_eq!((desc.save_settings)(&settings(r#"{"size": 300}"#)), Ok(()));
        assert!(!(desc.settings_path)().exists(), "the test descriptor's file is never created");
    }
}
