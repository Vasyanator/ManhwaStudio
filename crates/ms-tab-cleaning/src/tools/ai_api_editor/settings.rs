/*
File: ai_api_editor/settings.rs

Purpose:
Everything the cloud engine persists to `ms_config::ai_api_edit_settings_path()` — the selected
provider, each visited provider's model id and endpoint (region id or server address), the
prompt and the variant count — plus the file IO. The post-processing of the answer is NOT here:
it is the host's own document (`region_edit_v2::postprocess_store`,
`ms_config::ai_api_edit_postprocess_settings_path()`). WHEN the file is written is the shared
`SettingsSaver`'s decision (`region_edit_v2::engine_settings_file`: quiet-time debounce, retry,
teardown flush); this file only writes it, atomically, through the shared `write_settings_json`.

Key structures:
- `ApiEditSettings`, `StoredChoice`

Key functions:
- `load_api_edit_settings()`, `save_api_edit_settings()`
- `suppress_settings_persistence_for_tests()`: the test-only door that arms the sticky latch
- `ApiEditSettings::{capture, selection}`: the bridge to the engine's live state

Notes:
NEVER an API key: keys live only in the OS credential store (`ms_ai_api::image_edit::keys`).
Providers are stored by their frozen `ImageEditProvider::key()`; an unknown key in a hand-edited
or newer file is skipped, never mapped onto another provider. A document of an earlier build may
still carry `dilate_px` / `feather_px` (the removed «Вклейка в страницу» blend): unknown keys are
ignored on load (no `deny_unknown_fields`) and dropped by the next save; their values are not
carried over into the host's post-processing.
The file IO runs on worker threads only, and a test process never writes the file (the file is
the user's): `save_api_edit_settings` refuses under `cfg!(test)` OR once the sticky test latch
is armed (`persistence_suppressed_by_tests`, the pattern of
`ms-tab-typing/src/panel/font_settings_store.rs`).
*/

use crate::tools::region_edit_v2::engine_settings_file::{SettingsWriteError, write_settings_json};
use crate::tools::region_edit_v2::variants::{DEFAULT_VARIANT_COUNT, normalize_variant_count};
use ms_ai_api::image_edit::{ImageEditProvider, ImageEditSelection, ProviderChoice};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};

/// Current format version written to the file. Read back only for diagnostics: every field is
/// `#[serde(default)]`, so an older or partial document loads with defaults for what it lacks.
const SETTINGS_VERSION: u32 = 1;

/// One provider's persisted choice (mirrors `ms_ai_api::image_edit::ProviderChoice`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct StoredChoice {
    /// The model id as the provider's API expects it.
    pub model_id: String,
    /// Region id, server address, or empty for a fixed endpoint.
    pub endpoint: String,
}

/// The engine's persisted state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct ApiEditSettings {
    /// Format version of the document.
    pub version: u32,
    /// `ImageEditProvider::key()` of the selected provider.
    pub provider: String,
    /// Each visited provider's choice, by `ImageEditProvider::key()`.
    pub choices: BTreeMap<String, StoredChoice>,
    /// The edit instruction.
    pub prompt: String,
    /// «Вариантов за запуск»: every variant is one paid request. A document of an earlier build
    /// reads as one.
    pub variant_count: u32,
}

impl Default for ApiEditSettings {
    fn default() -> Self {
        Self {
            version: SETTINGS_VERSION,
            provider: default_provider().key().to_string(),
            choices: BTreeMap::new(),
            prompt: String::new(),
            variant_count: DEFAULT_VARIANT_COUNT,
        }
    }
}

/// The provider a fresh install starts with: the head of the catalogue's provider order.
fn default_provider() -> ImageEditProvider {
    ImageEditProvider::ALL[0]
}

impl ApiEditSettings {
    /// The document for the engine's live state.
    #[must_use]
    pub(super) fn capture(selection: &ImageEditSelection, prompt: &str, variant_count: u32) -> Self {
        let choices = selection
            .choices
            .iter()
            .map(|(provider, choice)| (provider.key().to_string(), StoredChoice { model_id: choice.model_id.clone(), endpoint: choice.endpoint.clone() }))
            .collect();
        Self {
            version: SETTINGS_VERSION,
            provider: selection.provider.key().to_string(),
            choices,
            prompt: prompt.to_string(),
            variant_count: normalize_variant_count(variant_count),
        }
    }

    /// The variant count this document describes, clamped to the offered range.
    #[must_use]
    pub(super) fn variant_count(&self) -> u32 {
        normalize_variant_count(self.variant_count)
    }

    /// The picker selection this document describes, with the selected provider's empty fields
    /// filled with defaults. Unknown provider keys are skipped; an unknown selected provider
    /// falls back to the default provider (the other providers' choices are kept).
    #[must_use]
    pub(super) fn selection(&self) -> ImageEditSelection {
        let provider = ImageEditProvider::from_key(&self.provider).unwrap_or_else(default_provider);
        let mut selection = ImageEditSelection::new(provider);
        for (key, stored) in &self.choices {
            if let Some(provider) = ImageEditProvider::from_key(key) {
                selection.choices.insert(provider, ProviderChoice { model_id: stored.model_id.clone(), endpoint: stored.endpoint.clone() });
            }
        }
        // The stored choice may have empty fields (or none at all for the selected provider).
        selection.fill_defaults();
        selection
    }
}

/// Reads the settings file. A missing file is the first-run case and yields the defaults
/// silently; an unreadable or malformed one yields the defaults and a warning in the log (the
/// next user edit then replaces it). Runs on a worker thread.
#[must_use]
pub(super) fn load_api_edit_settings() -> ApiEditSettings {
    let path = ms_config::ai_api_edit_settings_path();
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return ApiEditSettings::default(),
        Err(error) => {
            ms_log::runtime_log::log_warn(format!("[cleaning/ai_api_editor] could not read the settings file {}: {error}; using defaults", path.display()));
            return ApiEditSettings::default();
        }
    };
    match serde_json::from_str::<ApiEditSettings>(&raw) {
        Ok(settings) => settings,
        Err(error) => {
            ms_log::runtime_log::log_warn(format!("[cleaning/ai_api_editor] the settings file {} is malformed: {error}; using defaults", path.display()));
            ApiEditSettings::default()
        }
    }
}

/// `true` once this process has been identified as a TEST process; never cleared.
///
/// Why a runtime latch and not `cfg!(test)` alone: `cfg!(test)` holds only while THIS crate is
/// its own test target. Another crate's test binary (the app's, which builds the cleaning tab
/// and with it this tool) links this crate as a plain dependency, where `cfg!(test)` is false
/// and a save would write the developer's real settings file. A `test-support` feature gate on
/// the save itself would not do either: `cargo build --all-targets` unifies dev-dependency
/// features into the runnable binary, which would then silently stop saving. So the feature
/// only exposes the door (`suppress_settings_persistence_for_tests`), and the door arms this
/// latch at runtime.
static TEST_PROCESS_LATCH: AtomicBool = AtomicBool::new(false);

/// Marks this process as a test process: from now on the cloud-edit tool never writes its
/// settings file. Sticky. For tests only: this crate's own (`cfg(test)`) and, through the
/// `test-support` feature enabled from a `[dev-dependencies]` entry, any other crate's test
/// that builds the cleaning tab.
#[cfg(any(test, feature = "test-support"))]
pub fn suppress_settings_persistence_for_tests() {
    TEST_PROCESS_LATCH.store(true, Ordering::Release);
}

/// Whether the settings file must not be written because this process runs tests:
/// `cfg!(test)` for this crate's own tests, the latch for every other crate's.
#[must_use]
fn persistence_suppressed_by_tests() -> bool {
    cfg!(test) || TEST_PROCESS_LATCH.load(Ordering::Acquire)
}

/// Names this engine in the shared settings saver's log lines.
pub(super) const API_EDIT_LOG_LABEL: &str = "cloud image edit (API)";

/// Writes `settings` to the settings file, replacing it atomically (the shared
/// `write_settings_json`). Runs on a worker thread (the saver's, or the studio teardown
/// worker). A test process writes nothing (`persistence_suppressed_by_tests`): the path is the
/// user's real data directory.
///
/// # Errors
/// A technical description naming the failed step and the path. It is only LOGGED (by the
/// saver), never shown in the panel, so it is not localized (`dev-docs/i18n_exclusions.md`:
/// log text).
pub(super) fn save_api_edit_settings(settings: &ApiEditSettings) -> Result<(), String> {
    if persistence_suppressed_by_tests() {
        return Ok(());
    }
    let path = ms_config::ai_api_edit_settings_path();
    write_settings_json(&path, settings).map_err(|err| {
        let step = match &err {
            SettingsWriteError::CreateDir(_) => "could not create the settings directory for",
            SettingsWriteError::Serialize(_) => "could not serialize the settings for",
            SettingsWriteError::Write(_) => "could not write",
        };
        format!("{step} {}: {err}", path.display())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Live state -> document -> live state keeps every provider's choice, the prompt and the
    /// variant count; the JSON round trip is lossless.
    #[test]
    fn the_document_round_trips_the_live_state() {
        let mut selection = ImageEditSelection::new(ImageEditProvider::OpenAi);
        selection.select_provider(ImageEditProvider::DashScope);
        let document = ApiEditSettings::capture(&selection, "remove the text", 3);
        let parsed: ApiEditSettings = serde_json::from_str(&serde_json::to_string(&document).expect("serialize")).expect("deserialize");
        assert_eq!(parsed, document);

        let restored = parsed.selection();
        assert_eq!(restored.provider, ImageEditProvider::DashScope);
        assert_eq!(restored.choices, selection.choices, "every visited provider's choice survives");
        assert_eq!(parsed.variant_count(), 3);
        assert_eq!(parsed.prompt, "remove the text");
        assert!(!serde_json::to_string(&document).expect("serialize").contains("key\""), "no key field is ever written");
    }

    /// A partial, hand-edited or newer document loads: missing fields default, an unknown
    /// provider is skipped (never mapped onto another).
    #[test]
    fn a_partial_or_foreign_document_loads_with_defaults() {
        let parsed: ApiEditSettings = serde_json::from_str(r#"{"provider":"martian_ai","choices":{"martian_ai":{"model_id":"x"},"openai":{"model_id":"gpt-image-2"}},"dilate_px":1000}"#).expect("parses");
        let selection = parsed.selection();
        assert_eq!(selection.provider, default_provider());
        assert!(selection.choices.keys().all(|provider| ImageEditProvider::ALL.contains(provider)));
        assert_eq!(selection.choices.get(&ImageEditProvider::OpenAi).map(|choice| choice.model_id.as_str()), Some("gpt-image-2"));
        assert!(parsed.prompt.is_empty());
    }

    /// A document of an earlier build carrying the removed blend keys (`dilate_px`,
    /// `feather_px`) still loads, every other field intact; the keys are ignored and a re-saved
    /// document no longer carries them.
    #[test]
    fn an_old_document_with_blend_keys_still_loads() {
        let old: ApiEditSettings = serde_json::from_str(r#"{"version":1,"provider":"openai","choices":{"openai":{"model_id":"gpt-image-2","endpoint":""}},"prompt":"remove the text","dilate_px":7,"feather_px":3,"variant_count":2}"#).expect("an old document parses");
        assert_eq!(old.selection().provider, ImageEditProvider::OpenAi);
        assert_eq!(old.prompt, "remove the text");
        assert_eq!(old.variant_count(), 2);
        let resaved = serde_json::to_string(&ApiEditSettings::capture(&old.selection(), &old.prompt, old.variant_count())).expect("serialize");
        assert!(!resaved.contains("dilate_px") && !resaved.contains("feather_px"), "the removed keys are not written back: {resaved}");
    }

    /// A document of an earlier build runs one variant; a hand-edited count is clamped on load
    /// and on capture.
    #[test]
    fn an_old_document_reads_one_variant() {
        let old: ApiEditSettings = serde_json::from_str(r#"{"provider":"openai"}"#).expect("parses");
        assert_eq!(old.variant_count(), 1);
    }

    #[test]
    fn the_count_is_clamped_on_load() {
        let edited: ApiEditSettings = serde_json::from_str(r#"{"variant_count":99}"#).expect("parses");
        assert_eq!(edited.variant_count(), 8);
        let zero: ApiEditSettings = serde_json::from_str(r#"{"variant_count":0}"#).expect("parses");
        assert_eq!(zero.variant_count(), 1);
    }

    /// The test build never touches the user's file.
    #[test]
    fn a_test_build_never_writes_the_settings_file() {
        let path = ms_config::ai_api_edit_settings_path();
        let before = fs::metadata(&path).and_then(|meta| meta.modified()).ok();
        assert!(save_api_edit_settings(&ApiEditSettings::default()).is_ok());
        let after = fs::metadata(&path).and_then(|meta| meta.modified()).ok();
        assert_eq!(before, after);
    }

    /// The test-only door arms the sticky latch that suppresses saving in a test binary where
    /// `cfg!(test)` is false (another crate's).
    #[test]
    fn the_test_door_arms_the_sticky_latch() {
        suppress_settings_persistence_for_tests();
        assert!(TEST_PROCESS_LATCH.load(Ordering::Acquire));
        assert!(persistence_suppressed_by_tests());
    }
}
