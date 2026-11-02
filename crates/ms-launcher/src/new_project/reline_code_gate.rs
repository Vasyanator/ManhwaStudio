/*
File: crates/ms-launcher/src/new_project/reline_code_gate.rs

Purpose:
The gate in front of a Reline run: a checkpoint that can execute code when loaded
(`ai_models::reline::model_runs_code_on_load`) reaches the backend only when its CONTENT is trusted
or the user allows it now.

Key items:
- `ensure_model_allowed()`: the decision; hashes, reads the trust list, asks, remembers.
- `CodeModelAnswer`: what the asker answers. `NoDialog` is the answer of a flow nobody can be asked
  in, and of a window that closed while the question stood open.
- `CodeModelRefusal`: why a model was not let through.

Notes:
- Trust belongs to the bytes: a list of sha256 digests under `Reline.trusted_code_models` in
  `user_config`, written by one `ms_config::update_user_config_file`. A file name never counts, so a
  replaced file with other content asks again. A digest stays when its model is deleted: it says
  nothing about any file but one with these bytes.
- Every failure errs towards asking: an unreadable list reads as empty, and a list that could not be
  written costs the same question next time.
- Worker threads only: hashing reads the whole file.
- The check runs in the app, before `reline.process` is sent, so the wire is unchanged. It answers
  "did the user allow these bytes"; it is no sandbox against a process that rewrites the file
  between the check and the backend's read.
*/

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use ms_config::ort_load_guard::read_user_config_root;
use ms_sysprobe::ai_models::reline::model_runs_code_on_load;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// `user_config` section of the trust list.
const TRUST_SECTION: &str = "Reline";
/// Key of the trust list in [`TRUST_SECTION`]: an array of lowercase hex sha256 digests.
const TRUST_KEY: &str = "trusted_code_models";

/// What the user, or the lack of one, answers to "run this file?".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CodeModelAnswer {
    /// Load it, and remember these bytes.
    Run,
    /// Do not load it.
    Cancel,
    /// Nobody can be asked: a flow without a dialog, or the window is gone.
    NoDialog,
}

/// Why [`ensure_model_allowed`] did not let a model through.
#[derive(Debug)]
pub(super) enum CodeModelRefusal {
    /// The user said no.
    Declined { file: String },
    /// The content is not trusted and nobody could be asked; the model must be allowed once where
    /// a dialog exists.
    NoDialog { file: String },
    /// The file cannot be read, so nothing can be said about its content.
    Unreadable { path: PathBuf, source: io::Error },
}

/// The lowercase hex sha256 of the file at `path`, which is read whole. Blocking.
fn file_sha256(path: &Path) -> io::Result<String> {
    let mut hasher = Sha256::new();
    io::copy(&mut File::open(path)?, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}

/// The digests of the `user_config` root `root`; what is not a list of strings holds none.
fn trusted_digests(root: &Value) -> impl Iterator<Item = &str> {
    root.get(TRUST_SECTION).and_then(|section| section.get(TRUST_KEY)).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
}

/// Adds `digest` to the list in `root`, once. A section or a list of another shape is replaced:
/// this key is ours, and an emptied list only asks again.
fn add_digest(root: &mut Map<String, Value>, digest: &str) {
    let section = root.entry(TRUST_SECTION).or_insert_with(|| Value::Object(Map::new()));
    if !section.is_object() {
        *section = Value::Object(Map::new());
    }
    let Value::Object(section) = section else { return };
    let list = section.entry(TRUST_KEY).or_insert_with(|| Value::Array(Vec::new()));
    if !list.is_array() {
        *list = Value::Array(Vec::new());
    }
    if let Value::Array(digests) = list
        && !digests.iter().any(|known| known.as_str() == Some(digest))
    {
        digests.push(Value::String(digest.to_owned()));
    }
}

/// Whether the trust list of the document `store` holds `digest`. An unreadable document is an
/// empty list: the answer that asks.
fn is_trusted(store: &Path, digest: &str) -> bool {
    match read_user_config_root(store) {
        Ok(root) => trusted_digests(&root).any(|known| known == digest),
        Err(err) => {
            ms_log::runtime_log::log_warn(format!("[new-project] the Reline trust list was not read: path={} error={err}", store.display()));
            false
        }
    }
}

/// Stores `digest` in the document `store` in one serialized read-modify-write. A failure is logged
/// and costs only the question next time: the user has already allowed this run.
fn remember(store: &Path, digest: &str) {
    let written = ms_config::update_user_config_file(store, |root| {
        if let Value::Object(root) = root {
            add_digest(root, digest);
        }
        Ok(())
    });
    if let Err(err) = written {
        ms_log::runtime_log::log_error(format!("[new-project] the Reline trust list was not written: path={} error={err:#}", store.display()));
    }
}

/// Lets the checkpoint at `path` through when it cannot run code, or when its content is trusted in
/// the document `store`; otherwise `ask` is called with the file's name and decides. A yes is
/// remembered by content, and only when the file still holds what was hashed before the question:
/// it can stand open for minutes, and a file that changed meanwhile is asked about anew.
///
/// Blocking, worker threads only; `ask` may wait for the user. `store` is `user_config`, injected so
/// that a test never reaches the real one.
///
/// # Errors
/// [`CodeModelRefusal`]: nothing was loaded and the trust list is unchanged.
pub(super) fn ensure_model_allowed(path: &Path, store: &Path, ask: &mut dyn FnMut(&str) -> CodeModelAnswer) -> Result<(), CodeModelRefusal> {
    if !model_runs_code_on_load(path) {
        return Ok(());
    }
    let file = path.file_name().map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned());
    let hash = || file_sha256(path).map_err(|source| CodeModelRefusal::Unreadable { path: path.to_path_buf(), source });
    loop {
        let digest = hash()?;
        if is_trusted(store, &digest) {
            ms_log::runtime_log::log_info(format!("[new-project] Reline model allowed by its content: file={file} sha256={digest}"));
            return Ok(());
        }
        match ask(&file) {
            CodeModelAnswer::Run => {}
            CodeModelAnswer::Cancel => return Err(CodeModelRefusal::Declined { file }),
            CodeModelAnswer::NoDialog => return Err(CodeModelRefusal::NoDialog { file }),
        }
        if hash()? == digest {
            remember(store, &digest);
            ms_log::runtime_log::log_info(format!("[new-project] Reline model allowed by the user: file={file} sha256={digest}"));
            return Ok(());
        }
        ms_log::runtime_log::log_warn(format!("[new-project] Reline model changed while the question was open: file={file}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    /// A model file and a private `user_config` beside it.
    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            Self { dir: tempfile::Builder::new().prefix("ms-launcher-reline-gate-").tempdir_in(std::env::temp_dir()).expect("a temp dir") }
        }

        fn store(&self) -> PathBuf {
            self.dir.path().join("user_config.json")
        }

        fn model(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.dir.path().join(name);
            fs::write(&path, bytes).expect("the fixture");
            path
        }

        fn list(&self) -> Vec<String> {
            let root: Value = fs::read(self.store()).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or(Value::Null);
            trusted_digests(&root).map(str::to_owned).collect()
        }
    }

    fn never_ask(file: &str) -> CodeModelAnswer {
        panic!("{file}: nothing to ask")
    }

    #[test]
    fn a_file_that_runs_no_code_is_never_asked_about_nor_read() {
        let fixture = Fixture::new();
        for name in ["absent.pth", "absent.ckpt", "absent.safetensors"] {
            ensure_model_allowed(&fixture.dir.path().join(name), &fixture.store(), &mut never_ask).expect("no gate");
        }
        assert!(!fixture.store().exists());
    }

    #[test]
    fn a_yes_is_remembered_by_content_and_not_asked_again() {
        let fixture = Fixture::new();
        let model = fixture.model("model.pt", b"weights");
        let mut asked = Vec::new();
        ensure_model_allowed(&model, &fixture.store(), &mut |file| {
            asked.push(file.to_owned());
            CodeModelAnswer::Run
        })
        .expect("allowed");
        assert_eq!(asked, ["model.pt"]);
        assert_eq!(fixture.list(), [file_sha256(&model).expect("the digest")]);

        ensure_model_allowed(&model, &fixture.store(), &mut never_ask).expect("trusted");
        // The same bytes under another name are the same trust.
        let renamed = fixture.model("other.PT", b"weights");
        ensure_model_allowed(&renamed, &fixture.store(), &mut never_ask).expect("trusted by content");
    }

    #[test]
    fn a_replaced_file_asks_again_under_the_same_name() {
        let fixture = Fixture::new();
        let model = fixture.model("model.pt", b"weights");
        ensure_model_allowed(&model, &fixture.store(), &mut |_| CodeModelAnswer::Run).expect("allowed");
        fixture.model("model.pt", b"something else");
        let mut asked = 0;
        ensure_model_allowed(&model, &fixture.store(), &mut |_| {
            asked += 1;
            CodeModelAnswer::Cancel
        })
        .expect_err("refused");
        assert_eq!(asked, 1);
        assert_eq!(fixture.list().len(), 1);
    }

    #[test]
    fn a_file_changed_while_the_question_stood_open_is_asked_about_anew() {
        let fixture = Fixture::new();
        let model = fixture.model("model.pt", b"first");
        let mut questions = 0;
        ensure_model_allowed(&model, &fixture.store(), &mut |_| {
            questions += 1;
            if questions == 1 {
                fs::write(&model, b"second").expect("the fixture");
            }
            CodeModelAnswer::Run
        })
        .expect("allowed the second time");
        assert_eq!(questions, 2);
        assert_eq!(fixture.list(), [file_sha256(&model).expect("the digest")]);
    }

    #[test]
    fn a_cancel_is_typed_and_writes_nothing() {
        let fixture = Fixture::new();
        let model = fixture.model("model.pt", b"weights");
        let refused = ensure_model_allowed(&model, &fixture.store(), &mut |_| CodeModelAnswer::Cancel);
        assert!(matches!(refused, Err(CodeModelRefusal::Declined { ref file }) if file == "model.pt"), "{refused:?}");
        assert!(!fixture.store().exists());
    }

    /// The contract of a flow without a dialog (and of a window closed under the question): refused,
    /// typed, nothing run, nothing stored. A trusted file passes without anyone asked.
    #[test]
    fn with_nobody_to_ask_an_untrusted_file_is_refused() {
        let fixture = Fixture::new();
        let model = fixture.model("model.pt", b"weights");
        let refused = ensure_model_allowed(&model, &fixture.store(), &mut |_| CodeModelAnswer::NoDialog);
        assert!(matches!(refused, Err(CodeModelRefusal::NoDialog { ref file }) if file == "model.pt"), "{refused:?}");
        assert!(!fixture.store().exists());

        ensure_model_allowed(&model, &fixture.store(), &mut |_| CodeModelAnswer::Run).expect("allowed");
        ensure_model_allowed(&model, &fixture.store(), &mut |_| CodeModelAnswer::NoDialog).expect("trusted");
    }

    #[test]
    fn a_file_that_cannot_be_read_is_refused_unasked() {
        let fixture = Fixture::new();
        let refused = ensure_model_allowed(&fixture.dir.path().join("absent.pt"), &fixture.store(), &mut never_ask);
        assert!(matches!(refused, Err(CodeModelRefusal::Unreadable { .. })), "{refused:?}");
    }

    #[test]
    fn the_list_round_trips_beside_every_other_key() {
        let fixture = Fixture::new();
        fs::write(fixture.store(), br#"{"General": {"x": 1}, "Reline": {"other": true}}"#).expect("the fixture");
        remember(&fixture.store(), "aa");
        remember(&fixture.store(), "bb");
        remember(&fixture.store(), "aa");
        let root: Value = serde_json::from_slice(&fs::read(fixture.store()).expect("the document")).expect("JSON");
        assert_eq!(root, json!({"General": {"x": 1}, "Reline": {"other": true, "trusted_code_models": ["aa", "bb"]}}));
        assert!(is_trusted(&fixture.store(), "bb"));
        assert!(!is_trusted(&fixture.store(), "cc"));
    }

    #[test]
    fn a_list_of_another_shape_holds_nothing_and_is_replaced() {
        let mut root = json!({"Reline": {"trusted_code_models": "aa"}});
        assert_eq!(trusted_digests(&root).count(), 0);
        let object = root.as_object_mut().expect("an object");
        add_digest(object, "bb");
        assert_eq!(trusted_digests(&root).collect::<Vec<_>>(), ["bb"]);

        let mut flat = json!({"Reline": 3});
        add_digest(flat.as_object_mut().expect("an object"), "cc");
        assert_eq!(trusted_digests(&flat).collect::<Vec<_>>(), ["cc"]);
    }

    /// A malformed `user_config` is never overwritten, and the question stays.
    #[test]
    fn a_malformed_document_reads_as_no_trust_and_survives() {
        let fixture = Fixture::new();
        let model = fixture.model("model.pt", b"weights");
        fs::write(fixture.store(), b"{ not json").expect("the fixture");
        let mut asked = 0;
        ensure_model_allowed(&model, &fixture.store(), &mut |_| {
            asked += 1;
            CodeModelAnswer::Run
        })
        .expect("allowed for this run");
        assert_eq!(asked, 1);
        assert_eq!(fs::read(fixture.store()).expect("the document"), b"{ not json");
    }
}
