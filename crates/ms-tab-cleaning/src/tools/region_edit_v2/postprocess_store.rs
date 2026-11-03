/*
File: region_edit_v2/postprocess_store.rs

Purpose:
The ONE live «Постобработка» settings instance of a hosted region-edit tool (feather and colour
match of a raw answer), and its own settings file. Every raw variant of the tool follows it,
whichever engine produced the answer: the settings belong to the host, not to an engine.

Main responsibilities:
- declare what a consumer tool says about its settings file (`PostprocessStoreSpec`: the path,
  the legacy engine files to adopt once, the section's frozen id salt, the log label);
- load the file on a worker through the shared `read_settings_file` (a damaged file is moved
  aside, an unreadable one blocks saving, `load_postprocess_from`);
- migrate ONCE: when the file is missing, adopt the first legacy engine file whose post-process
  keys differ from the defaults (`adopt_legacy`, read-only: a legacy file is never moved,
  quarantined or written), then write the host's file at once (`write_back`), so the migration
  never runs again;
- keep the live value for the GUI thread and save it through the shared `SettingsSaver`
  (quiet-time debounce, retry, teardown flush): `PostprocessStore`;
- never write in a test process (`cfg!(test)` OR a sticky latch armed by
  `suppress_postprocess_persistence_for_tests`).

Key structures:
- `PostprocessStoreSpec`, `PostprocessDocument`, `PostprocessLoad`, `PostprocessStore`

Key functions:
- `load_postprocess_from()`, `adopt_legacy()`, `suppress_postprocess_persistence_for_tests()`
- `PostprocessStore::{new, settings, edit, poll, flush_blocking, notice}`

Notes:
Every disk access runs on a worker (`ms_thread`, the saver's writer, or the studio teardown
worker for `flush_blocking`); the paths are resolved there too, because `ms_config::data_dir`
may stat the disk. The document keeps the frozen `PostprocessSettings` key names, flattened, so a
legacy engine file and the host's file share them.
Race with the engines' own savers: an engine rewrites its file WITHOUT the legacy keys only after
its own load landed and 700 ms of quiet, and only on a change; the host's read is spawned at host
construction, before any engine is polled, so it reads the legacy keys first. Should an engine
still win that race, the adoption finds defaults and the user's old values are not carried over
(nothing is corrupted).
*/

use super::engine_settings_file::{SaveGate, SettingsProblem, SettingsSaver, SettingsWriteError, read_settings_file, unix_now_secs, write_settings_json};
use ms_region_postprocess::PostprocessSettings;
use ms_thread as thread;
use serde::Serialize;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use web_time::{Duration, Instant};

/// Format version of the host's post-process file. Written for diagnostics only: the settings
/// are `#[serde(default)]`, so any version loads.
const POSTPROCESS_DOCUMENT_VERSION: u32 = 1;

/// How long the teardown flush waits for a load still in flight before an edit made before it
/// would be flushed; a small JSON read lands in milliseconds.
const FLUSH_LOAD_WAIT: Duration = Duration::from_secs(5);

/// What a consumer tool declares about its «Постобработка» settings (a field of `HostSpec`).
///
/// Every value is frozen once shipped: the path is the user's file, the salt keys egui's stored
/// fold state of the section. Both must differ between hosted tools.
#[derive(Debug)]
pub(in crate::tools) struct PostprocessStoreSpec {
    /// The tool's own file. Called on the load worker only (it may stat the disk).
    pub path: fn() -> PathBuf,
    /// The legacy engine files adopted once while `path` is missing, in priority order (the
    /// first tuned one wins). Called on the load worker only.
    pub legacy_paths: fn() -> Vec<PathBuf>,
    /// The stable, never localized id salt of the «Постобработка» section.
    pub section_salt: &'static str,
    /// Names the tool in log lines, e.g. `"AI region editor"`.
    pub log_label: &'static str,
}

/// The host's post-process file: the frozen `PostprocessSettings` keys at the top level, plus a
/// version. `path` is where the document is written; it is not part of the file.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct PostprocessDocument {
    /// The file this document is written to (the saver's write fn is a bare `fn`, so the
    /// document carries it). Empty until the load resolved it.
    #[serde(skip)]
    path: PathBuf,
    version: u32,
    #[serde(flatten)]
    settings: PostprocessSettings,
}

/// What the load worker found.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct PostprocessLoad {
    /// The values to use; `None` = the defaults (first run with nothing to adopt, or a damaged
    /// or unreadable file).
    pub(super) settings: Option<PostprocessSettings>,
    /// The legacy engine file the values were adopted from, if any.
    pub(super) adopted_from: Option<PathBuf>,
    /// What was wrong with the host's own file (moved aside, or saving blocked).
    pub(super) problem: Option<SettingsProblem>,
    /// The host's file must be written once now: it was missing (whatever was adopted), or it
    /// was damaged and moved aside, so the next start finds a file and never migrates again.
    pub(super) write_back: bool,
}

/// Parses one post-process document: only a JSON OBJECT is one (serde also builds a struct from
/// an array, by position); absent keys read as the defaults, unknown keys are ignored.
fn parse_settings(value: &Value) -> Result<PostprocessSettings, serde_json::Error> {
    if !value.is_object() {
        return Err(<serde_json::Error as serde::de::Error>::custom("the post-process settings document is not a JSON object"));
    }
    serde_json::from_value(value.clone())
}

/// Reads the host's post-process file at `path`, adopting a legacy engine file when it is
/// missing. Runs on a worker thread.
///
/// The file rules are the shared `read_settings_file` (a damaged file is moved aside to
/// `<stem>.malformed-<unix_secs>[-<n>].json`, an unreadable one blocks saving; both logged under
/// `log_label`). A present file wins over every legacy file; a damaged or unreadable one never
/// adopts (the user's file existed). A MISSING file adopts the first tuned legacy document
/// ([`adopt_legacy`]) and asks for a `write_back`; so does a file moved aside.
#[must_use]
pub(super) fn load_postprocess_from(path: &Path, legacy: &[PathBuf], unix_secs: u64, log_label: &str) -> PostprocessLoad {
    let read = read_settings_file(path, unix_secs, log_label, parse_settings);
    match (read.document, read.problem) {
        (Some(settings), _) => PostprocessLoad { settings: Some(settings.normalized()), adopted_from: None, problem: None, write_back: false },
        (None, Some(problem)) => {
            let write_back = matches!(problem, SettingsProblem::MovedAside(_));
            PostprocessLoad { settings: None, adopted_from: None, problem: Some(problem), write_back }
        }
        (None, None) => {
            let adopted = adopt_legacy(legacy, log_label);
            if let Some((from, settings)) = &adopted {
                ms_log::runtime_log::log_info(format!(
                    "[cleaning] {log_label} post-process settings adopted from {} (feather {}, colour match {}, local {} %, scale {} px); {} will be written",
                    from.display(),
                    settings.mask_feather_px,
                    settings.color_match,
                    settings.color_match_local_pct,
                    settings.color_match_scale_px,
                    path.display()
                ));
            }
            let (adopted_from, settings) = adopted.map_or((None, None), |(from, settings)| (Some(from), Some(settings)));
            PostprocessLoad { settings, adopted_from, problem: None, write_back: true }
        }
    }
}

/// The first of `paths` whose JSON object yields post-process settings that, normalized, differ
/// from the defaults, with those settings (normalized). Runs on a worker thread.
///
/// READ-ONLY: a legacy file is never moved, quarantined or written — it is an engine's file, and
/// that engine still reads it. A missing file is skipped silently; an unreadable or damaged one
/// (not UTF-8, not JSON, not an object, a wrong type in a post-process key) is skipped with one
/// log line. A file carrying only the defaults (or no post-process key at all) is no tuning and
/// is skipped too, so a later tuned file wins.
#[must_use]
pub(super) fn adopt_legacy(paths: &[PathBuf], log_label: &str) -> Option<(PathBuf, PostprocessSettings)> {
    let defaults = PostprocessSettings::default().normalized();
    paths.iter().find_map(|path| {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
            Err(err) => {
                ms_log::runtime_log::log_warn(format!("[cleaning] {log_label} post-process migration skips {}: cannot read it ({err})", path.display()));
                return None;
            }
        };
        let parsed = std::str::from_utf8(&bytes)
            .map_err(|err| err.to_string())
            .and_then(|raw| serde_json::from_str::<Value>(raw).map_err(|err| err.to_string()))
            .and_then(|value| parse_settings(&value).map_err(|err| err.to_string()));
        match parsed {
            Ok(settings) => {
                let settings = settings.normalized();
                (settings != defaults).then(|| (path.clone(), settings))
            }
            Err(err) => {
                ms_log::runtime_log::log_warn(format!("[cleaning] {log_label} post-process migration skips {}: not a readable settings document ({err})", path.display()));
                None
            }
        }
    })
}

/// `true` once this process has been identified as a TEST process; never cleared.
///
/// Why a runtime latch and not `cfg!(test)` alone: `cfg!(test)` holds only while THIS crate is
/// its own test target. Another crate's test binary that builds the cleaning tab links this crate
/// as a plain dependency, where `cfg!(test)` is false and a save would write the developer's real
/// file. A `test-support` feature gate on the write itself would not do either (`cargo build
/// --all-targets` unifies dev-dependency features into the runnable binary), so the feature only
/// exposes the door and the door arms this latch at runtime. The pattern of
/// `ms-tab-typing/src/panel/font_settings_store.rs`.
static TEST_PROCESS_LATCH: AtomicBool = AtomicBool::new(false);

/// Marks this process as a test process: from now on no hosted tool writes its «Постобработка»
/// file. Sticky. For tests only: this crate's own and, through the `test-support` feature enabled
/// from a `[dev-dependencies]` entry, any other crate's test that builds the cleaning tab.
#[cfg(any(test, feature = "test-support"))]
pub fn suppress_postprocess_persistence_for_tests() {
    TEST_PROCESS_LATCH.store(true, Ordering::Release);
}

/// Whether the file must not be written because this process runs tests.
#[must_use]
fn persistence_suppressed_by_tests() -> bool {
    cfg!(test) || TEST_PROCESS_LATCH.load(Ordering::Acquire)
}

/// The saver's write fn: replaces `document.path` atomically (the shared `write_settings_json`).
/// Runs on a worker (the saver's, or the studio teardown worker). A test process writes nothing
/// and answers `Ok` (the saver reads `Ok` as "nothing owed any more").
///
/// # Errors
/// A technical description naming the failed step and the path; the store shows it inside its
/// localized `postprocess_save_error` line and the saver logs it.
fn write_postprocess_document(document: &PostprocessDocument) -> Result<(), String> {
    if persistence_suppressed_by_tests() {
        return Ok(());
    }
    if document.path.as_os_str().is_empty() {
        // The saver never writes before the load landed, and the load resolves the path first.
        return Err("the post-process settings path is not known yet".to_string());
    }
    write_settings_json(&document.path, document).map_err(|err| {
        let step = match &err {
            SettingsWriteError::CreateDir(_) => "could not create the settings directory for",
            SettingsWriteError::Serialize(_) => "could not serialize",
            SettingsWriteError::Write(_) => "could not write",
        };
        format!("{step} {}: {err}", document.path.display())
    })
}

/// The live «Постобработка» settings of one hosted tool and their file.
///
/// Lives on the GUI thread inside `RegionEditHost`; its load and every write run on workers. The
/// in-memory value exists from construction (the defaults) and is usable before the load landed;
/// an edit made before the load wins over the loaded value (the same rule as the engines'
/// settings) and is written once the load resolved the path.
pub(super) struct PostprocessStore {
    /// The live value (normalized) and the path it is written to (empty until the load landed).
    document: PostprocessDocument,
    /// The load in flight: the resolved path and what was found.
    load_rx: Option<Receiver<(PathBuf, PostprocessLoad)>>,
    /// The load landed (or failed): saving may start.
    loaded: bool,
    /// The value differs from the file (an edit, or a load that asks for a write-back).
    dirty: bool,
    /// The user edited before the load landed: the loaded value is then ignored.
    edited_before_load: bool,
    /// The file is never written this session (unreadable, could not be moved aside, or the
    /// load worker died before resolving the path).
    blocked: bool,
    /// What was wrong with the file at load, for the section's notice.
    problem: Option<SettingsProblem>,
    saver: SettingsSaver<PostprocessDocument>,
    log_label: &'static str,
}

impl std::fmt::Debug for PostprocessStore {
    /// Hand-written: the saver holds a channel and a fn pointer, nothing a log line needs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostprocessStore")
            .field("settings", &self.document.settings)
            .field("path", &self.document.path)
            .field("loaded", &self.loaded)
            .field("dirty", &self.dirty)
            .field("blocked", &self.blocked)
            .field("problem", &self.problem)
            .finish_non_exhaustive()
    }
}

impl PostprocessStore {
    /// The store of the tool `spec` describes, with its load already running on a worker (the
    /// paths are resolved there). The defaults are live until it lands.
    #[must_use]
    pub(super) fn new(spec: &'static PostprocessStoreSpec) -> Self {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let path = (spec.path)();
            let legacy = (spec.legacy_paths)();
            let load = load_postprocess_from(&path, &legacy, unix_now_secs(), spec.log_label);
            // A failed send means the host was dropped meanwhile: nobody waits for the answer.
            let _ = tx.send((path, load));
        });
        Self::with_load(Some(rx), spec.log_label)
    }

    /// A store in its initial state, waiting on `load_rx` (or already loaded without one).
    fn with_load(load_rx: Option<Receiver<(PathBuf, PostprocessLoad)>>, log_label: &'static str) -> Self {
        Self {
            document: PostprocessDocument { path: PathBuf::new(), version: POSTPROCESS_DOCUMENT_VERSION, settings: PostprocessSettings::default() },
            loaded: load_rx.is_none(),
            load_rx,
            dirty: false,
            edited_before_load: false,
            blocked: false,
            problem: None,
            saver: SettingsSaver::new(write_postprocess_document, log_label),
            log_label,
        }
    }

    /// A loaded store holding `settings`, with no file behind it (its writer refuses in a test
    /// build anyway): what the host's tests drive.
    #[cfg(test)]
    #[must_use]
    pub(super) fn loaded_for_tests(settings: PostprocessSettings) -> Self {
        let mut store = Self::with_load(None, "test");
        store.document.settings = settings.normalized();
        store
    }

    /// The live settings, normalized. Cheap: read every frame.
    #[must_use]
    pub(super) fn settings(&self) -> PostprocessSettings {
        self.document.settings
    }

    /// Stores an edit of the section. A no-op when the normalized value is unchanged; otherwise a
    /// save is owed, a moved-aside notice retires (as on the engines' first edit), and an edit
    /// before the load landed wins over the loaded value.
    pub(super) fn edit(&mut self, settings: PostprocessSettings) {
        let settings = settings.normalized();
        if settings == self.document.settings {
            return;
        }
        self.document.settings = settings;
        self.dirty = true;
        if !self.loaded {
            self.edited_before_load = true;
        }
        if matches!(self.problem, Some(SettingsProblem::MovedAside(_))) {
            self.problem = None;
        }
    }

    /// One frame of the store: takes a landed load, then runs the saver. Returns how long the
    /// GUI may sleep before the saver needs another poll (`SettingsSaver::wake_after`).
    pub(super) fn poll(&mut self, now: Instant) -> Option<Duration> {
        self.drain_load(None);
        let gate = SaveGate { dirty: &mut self.dirty, loaded: self.loaded, blocked: self.blocked };
        self.saver.poll(now, gate, &self.document, |err| tf!("cleaning.tools.area_editor.postprocess_save_error", err = err));
        self.saver.wake_after(now)
    }

    /// Teardown only (the studio teardown worker): writes the value still owed synchronously. A
    /// load still in flight is awaited first, at most [`FLUSH_LOAD_WAIT`] and only when an edit
    /// is owed, so an edit made before it is written under the resolved path. Blocks.
    pub(super) fn flush_blocking(&mut self) {
        self.drain_load(self.dirty.then_some(FLUSH_LOAD_WAIT));
        let gate = SaveGate { dirty: &mut self.dirty, loaded: self.loaded, blocked: self.blocked };
        self.saver.flush_blocking(gate, &self.document);
    }

    /// Applies the load answer if it arrived (waiting at most `wait` when given).
    fn drain_load(&mut self, wait: Option<Duration>) {
        let Some(rx) = self.load_rx.as_ref() else {
            return;
        };
        let answer = match wait {
            None => match rx.try_recv() {
                Ok(answer) => Ok(answer),
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => Err(()),
            },
            Some(wait) => match rx.recv_timeout(wait) {
                Ok(answer) => Ok(answer),
                Err(RecvTimeoutError::Timeout) => return,
                Err(RecvTimeoutError::Disconnected) => Err(()),
            },
        };
        self.load_rx = None;
        self.loaded = true;
        let Ok((path, load)) = answer else {
            // The worker died before answering: the path is unknown, so nothing may be written.
            self.blocked = true;
            ms_log::runtime_log::log_error(format!("[cleaning] {} post-process settings load worker ended without an answer; defaults are in use and saving is blocked", self.log_label));
            return;
        };
        self.apply_load(path, load);
    }

    /// Takes a landed load: the path always (an earlier edit is written there), the values only
    /// when the user has not edited meanwhile.
    fn apply_load(&mut self, path: PathBuf, load: PostprocessLoad) {
        let PostprocessLoad { settings, adopted_from, problem, write_back } = load;
        self.document.path = path;
        self.blocked = matches!(problem, Some(SettingsProblem::SaveBlocked(_)));
        if !(self.edited_before_load && matches!(problem, Some(SettingsProblem::MovedAside(_)))) {
            self.problem = problem;
        }
        if self.edited_before_load {
            if adopted_from.is_some() || settings.is_some() {
                ms_log::runtime_log::log_info(format!("[cleaning] {} post-process settings: an edit made before the load landed wins over the stored values", self.log_label));
            }
        } else if let Some(settings) = settings {
            self.document.settings = settings.normalized();
        }
        if write_back {
            self.dirty = true;
        }
    }

    /// The line the section shows at the top of its body, localized, and whether it is an error:
    /// a failed write (retried), a file that blocks saving, or a damaged file moved aside (a
    /// one-off, retired by the first edit).
    #[must_use]
    pub(super) fn notice(&self) -> Option<(String, bool)> {
        if let Some(error) = &self.saver.error {
            return Some((error.clone(), true));
        }
        match &self.problem {
            None => None,
            Some(SettingsProblem::SaveBlocked(err)) => Some((tf!("cleaning.tools.area_editor.postprocess_save_blocked_error", err = err), true)),
            Some(SettingsProblem::MovedAside(path)) => Some((tf!("cleaning.tools.area_editor.postprocess_moved_aside_status", path = path.display()), false)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A unique scratch directory under the OS temp dir, removed by [`Scratch::drop`].
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            static SERIAL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("ms_postprocess_store_{name}_{}_{serial}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("create the scratch dir");
            Self(dir)
        }
        fn file(&self, name: &str, contents: &str) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, contents).expect("write a scratch file");
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            if let Err(err) = std::fs::remove_dir_all(&self.0) {
                eprintln!("could not remove the scratch dir {}: {err}", self.0.display());
            }
        }
    }

    const TUNED: PostprocessSettings = PostprocessSettings { mask_feather_px: 5, color_match: false, color_match_local_pct: 30, color_match_scale_px: 40 };
    const TUNED2: PostprocessSettings = PostprocessSettings { mask_feather_px: 7, color_match: true, color_match_local_pct: 10, color_match_scale_px: 50 };

    /// A legacy engine document carrying `settings` among keys of its own.
    fn legacy_doc(settings: PostprocessSettings) -> String {
        format!(
            r#"{{ "prompt": "edit", "steps": 8, "mask_feather_px": {}, "color_match": {}, "color_match_local_pct": {}, "color_match_scale_px": {} }}"#,
            settings.mask_feather_px, settings.color_match, settings.color_match_local_pct, settings.color_match_scale_px
        )
    }

    #[test]
    fn a_missing_file_adopts_the_first_tuned_legacy_document() {
        let scratch = Scratch::new("adopt");
        let legacy = vec![
            scratch.file("flux2_klein_settings.json", &legacy_doc(PostprocessSettings::default())),
            scratch.file("flux3_klein_settings.json", &legacy_doc(TUNED)),
            scratch.file("fibo2_edit_settings.json", &legacy_doc(TUNED2)),
        ];
        let load = load_postprocess_from(&scratch.0.join("ai_editor_postprocess_settings.json"), &legacy, 1, "test");
        assert_eq!(load.settings, Some(TUNED), "the first TUNED document wins, in priority order");
        assert_eq!(load.adopted_from.as_deref(), Some(legacy[1].as_path()));
        assert!(load.write_back, "the host's file is created once, so the migration never runs again");
        assert!(load.problem.is_none());
    }

    #[test]
    fn untuned_legacy_documents_leave_the_defaults() {
        let scratch = Scratch::new("untuned");
        let legacy = vec![
            scratch.file("a.json", &legacy_doc(PostprocessSettings::default())),
            scratch.file("b.json", r#"{ "prompt": "no post keys at all" }"#),
            scratch.0.join("missing.json"),
        ];
        let load = load_postprocess_from(&scratch.0.join("host.json"), &legacy, 1, "test");
        assert_eq!((load.settings, load.adopted_from), (None, None));
        assert!(load.write_back, "a first run still writes the host's file");
    }

    #[test]
    fn a_present_file_wins_over_legacy() {
        let scratch = Scratch::new("present");
        let legacy = vec![scratch.file("legacy.json", &legacy_doc(TUNED))];
        let host = scratch.file("host.json", r#"{ "version": 1, "mask_feather_px": 3 }"#);
        let load = load_postprocess_from(&host, &legacy, 1, "test");
        assert_eq!(load.settings, Some(PostprocessSettings { mask_feather_px: 3, ..PostprocessSettings::default() }));
        assert_eq!((load.adopted_from, load.write_back), (None, false));
    }

    #[test]
    fn a_damaged_file_is_moved_aside_and_adopts_nothing() {
        let scratch = Scratch::new("damaged");
        let legacy = vec![scratch.file("legacy.json", &legacy_doc(TUNED))];
        for damaged in ["{ not json", "[1, 2]", r#"{ "mask_feather_px": "wide" }"#] {
            let host = scratch.file("host.json", damaged);
            let load = load_postprocess_from(&host, &legacy, 42, "test");
            let Some(SettingsProblem::MovedAside(aside)) = load.problem.clone() else {
                panic!("{damaged:?}: {:?}", load.problem);
            };
            assert_eq!(std::fs::read_to_string(&aside).expect("the aside copy"), damaged, "kept byte for byte");
            std::fs::remove_file(&aside).expect("remove the aside copy");
            assert!(!host.exists());
            assert_eq!((load.settings, load.adopted_from), (None, None), "{damaged:?}: the user's file existed, nothing is adopted");
            assert!(load.write_back, "the defaults take the freed name, so the migration never runs");
        }
    }

    #[test]
    fn legacy_files_are_never_modified() {
        let scratch = Scratch::new("readonly");
        let damaged = "{ broken legacy";
        let legacy = vec![scratch.file("damaged.json", damaged), scratch.file("wrong_type.json", r#"{ "color_match": "yes" }"#), scratch.file("tuned.json", &legacy_doc(TUNED))];
        let before: Vec<Vec<u8>> = legacy.iter().map(|path| std::fs::read(path).expect("read")).collect();
        let adopted = adopt_legacy(&legacy, "test");
        assert_eq!(adopted, Some((legacy[2].clone(), TUNED)), "a damaged legacy file is skipped, not adopted");
        let after: Vec<Vec<u8>> = legacy.iter().map(|path| std::fs::read(path).expect("read")).collect();
        assert_eq!(before, after, "byte for byte");
        let entries = std::fs::read_dir(&scratch.0).expect("list").count();
        assert_eq!(entries, 3, "nothing was quarantined or created beside them");
    }

    #[test]
    fn an_edit_before_the_load_wins_and_keeps_the_path() {
        let (tx, rx) = mpsc::channel();
        let mut store = PostprocessStore::with_load(Some(rx), "test");
        store.edit(TUNED2);
        assert!(store.dirty && !store.loaded);
        let path = PathBuf::from("/home/u/fictional/ai_editor_postprocess_settings.json");
        tx.send((path.clone(), PostprocessLoad { settings: Some(TUNED), adopted_from: Some(PathBuf::from("/home/u/fictional/flux3.json")), problem: None, write_back: true }))
            .expect("the store listens");
        store.poll(Instant::now());
        assert!(store.loaded);
        assert_eq!(store.settings(), TUNED2, "the user's edit wins over the loaded value");
        assert_eq!(store.document.path, path, "the edit is written to the resolved path");
        assert!(store.dirty, "and is still owed");
    }

    #[test]
    fn a_load_applies_its_values_and_asks_for_the_write_back() {
        let (tx, rx) = mpsc::channel();
        let mut store = PostprocessStore::with_load(Some(rx), "test");
        tx.send((PathBuf::from("/home/u/fictional/host.json"), PostprocessLoad { settings: Some(TUNED), adopted_from: None, problem: None, write_back: true })).expect("the store listens");
        store.poll(Instant::now());
        assert_eq!(store.settings(), TUNED);
        assert!(store.dirty, "a write-back is owed");
        store.edit(TUNED);
        assert_eq!(store.settings(), TUNED, "an unchanged edit is a no-op");
    }

    #[test]
    fn a_dead_load_worker_blocks_saving() {
        let (tx, rx) = mpsc::channel::<(PathBuf, PostprocessLoad)>();
        drop(tx);
        let mut store = PostprocessStore::with_load(Some(rx), "test");
        store.edit(TUNED);
        store.poll(Instant::now());
        assert!(store.loaded && store.blocked, "the path is unknown: nothing may be written");
    }

    #[test]
    fn the_document_keeps_the_flattened_keys() {
        let document = PostprocessDocument { path: PathBuf::from("/home/u/fictional/x.json"), version: POSTPROCESS_DOCUMENT_VERSION, settings: TUNED };
        let value = serde_json::to_value(&document).expect("serializes");
        let mut keys: Vec<&str> = value.as_object().expect("an object").keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["color_match", "color_match_local_pct", "color_match_scale_px", "mask_feather_px", "version"], "the frozen keys, flat; never the path");
        assert_eq!(parse_settings(&value).expect("reads back"), TUNED);
    }

    #[test]
    fn a_test_process_never_writes() {
        let scratch = Scratch::new("nowrite");
        let path = scratch.0.join("host.json");
        let document = PostprocessDocument { path: path.clone(), version: POSTPROCESS_DOCUMENT_VERSION, settings: TUNED };
        assert_eq!(write_postprocess_document(&document), Ok(()));
        assert!(!path.exists(), "a test build writes nothing");
        suppress_postprocess_persistence_for_tests();
        assert!(TEST_PROCESS_LATCH.load(Ordering::Acquire) && persistence_suppressed_by_tests());
    }

    #[test]
    fn the_notice_names_the_problem() {
        let _locale_guard = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().expect("locale lock");
        let en = ms_i18n::LocaleTag::parse("en").expect("en tag is valid");
        ms_i18n::set_locale(&en).expect("en catalog installs");
        let mut store = PostprocessStore::loaded_for_tests(PostprocessSettings::default());
        assert!(store.notice().is_none());
        store.problem = Some(SettingsProblem::MovedAside(PathBuf::from("/home/u/fictional/x.malformed-1.json")));
        let (text, error) = store.notice().expect("a notice");
        assert!(!error && text.contains("x.malformed-1.json"), "{text}");
        store.edit(TUNED);
        assert!(store.notice().is_none(), "the first edit retires the one-off notice");
        store.problem = Some(SettingsProblem::SaveBlocked("denied".to_string()));
        let (text, error) = store.notice().expect("a notice");
        assert!(error && text.contains("denied"), "{text}");
    }
}
