/*
File: crates/ms-sysprobe/src/ai_models/reline/tests.rs

Purpose:
Tests of the Reline models over a temp root and the scripted fetcher: the catalog read (rows
without a URL, the cap, a broken answer), the file-name rules, the download of a plain checkpoint
and of a tar.xz, the refusals made before any request, the installed scan and the delete.

Notes:
- No network. The tar.xz fixtures are inline bytes made once with Python's `tarfile` and `lzma`
  (USTAR, CRC32 check, zero mtime): `WITH_CHECKPOINT` holds, in order, a directory, a symbolic link
  `pkg/link.pth`, `pkg/readme.txt`, a hidden `pkg/.pth`, `pkg/first.PTH` and `pkg/second.pth`;
  `NO_CHECKPOINT` holds only the text file; `UNSAFE_MEMBER` holds `../evil.pth`; `WITH_PT` holds
  only `pkg/model.PT`. An encoder here
  would need `lzma-rust2` in a second manifest for three short constants.
*/

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use ms_download::DownloadError;
use ms_download::busy::BusyGuard;
use ms_download::resumable::{RemoteIdentity, RetryPolicy};
use ms_download::test_support::{ScriptedFetcher, Step};

use super::*;
use crate::ai_models::external::DeleteError;
use crate::ai_models::store_revision;

/// See the file header.
const WITH_CHECKPOINT: &[u8] = &[
    253, 55, 122, 88, 90, 0, 0, 1, 105, 34, 222, 54, 2, 0, 33, 1, 22, 0, 0, 0, 116, 47, 229, 163,
    224, 39, 255, 0, 219, 93, 0, 56, 26, 201, 21, 152, 172, 209, 178, 52, 183, 198, 116, 103, 29,
    14, 40, 125, 18, 157, 19, 245, 181, 196, 130, 143, 44, 169, 250, 186, 1, 98, 7, 17, 47, 136,
    100, 207, 32, 54, 236, 31, 162, 91, 39, 182, 208, 154, 26, 220, 60, 191, 25, 196, 228, 89, 201,
    115, 169, 9, 232, 76, 242, 16, 244, 233, 246, 86, 34, 2, 246, 16, 162, 197, 76, 51, 225, 181,
    113, 135, 93, 252, 48, 24, 118, 180, 19, 192, 108, 127, 244, 29, 6, 185, 150, 136, 83, 230, 138,
    223, 205, 158, 12, 152, 5, 177, 163, 76, 11, 152, 21, 148, 49, 236, 218, 170, 248, 173, 196,
    146, 77, 12, 231, 196, 90, 240, 21, 8, 46, 83, 242, 204, 77, 145, 58, 233, 149, 21, 10, 146, 80,
    252, 151, 89, 1, 121, 12, 182, 97, 134, 251, 249, 48, 135, 232, 44, 25, 113, 1, 79, 36, 11, 25,
    223, 29, 185, 80, 254, 167, 44, 152, 8, 177, 130, 38, 72, 78, 200, 157, 21, 223, 84, 234, 19,
    201, 8, 2, 194, 128, 57, 120, 238, 54, 213, 2, 63, 178, 119, 25, 229, 229, 97, 76, 50, 99, 78,
    21, 247, 136, 53, 15, 118, 76, 198, 85, 120, 242, 182, 148, 0, 0, 0, 12, 152, 129, 63, 0, 1,
    243, 1, 128, 80, 0, 0, 81, 14, 214, 236, 62, 48, 13, 139, 2, 0, 0, 0, 0, 1, 89, 90,
];

/// See the file header.
const WITH_PT: &[u8] = &[
    253, 55, 122, 88, 90, 0, 0, 1, 105, 34, 222, 54, 2, 0, 33, 1, 22, 0, 0, 0, 116, 47, 229, 163,
    224, 39, 255, 0, 112, 93, 0, 56, 26, 201, 21, 156, 124, 192, 251, 211, 112, 214, 153, 234, 61, 150, 74, 85,
    31, 216, 165, 216, 45, 27, 142, 146, 124, 168, 14, 121, 21, 250, 60, 31, 57, 0, 106, 52, 32, 113, 169, 14,
    79, 3, 14, 56, 224, 192, 201, 4, 117, 102, 211, 135, 214, 224, 152, 164, 170, 167, 48, 80, 71, 212, 89, 112,
    125, 124, 122, 73, 85, 49, 242, 49, 36, 158, 4, 24, 136, 136, 200, 68, 30, 85, 239, 93, 163, 216, 182, 20,
    73, 128, 143, 81, 97, 81, 108, 194, 220, 16, 90, 48, 234, 225, 227, 135, 177, 161, 252, 130, 19, 48, 0, 0,
    235, 98, 171, 48, 0, 1, 136, 1, 128, 80, 0, 0, 83, 243, 51, 141, 62, 48, 13, 139, 2, 0, 0, 0,
    0, 1, 89, 90,
];

/// See the file header.
const NO_CHECKPOINT: &[u8] = &[
    253, 55, 122, 88, 90, 0, 0, 1, 105, 34, 222, 54, 2, 0, 33, 1, 22, 0, 0, 0, 116, 47, 229, 163,
    224, 39, 255, 0, 103, 93, 0, 56, 26, 201, 21, 156, 169, 140, 32, 255, 253, 111, 136, 101, 204,
    231, 228, 80, 255, 122, 247, 212, 20, 139, 30, 34, 184, 44, 249, 211, 197, 174, 35, 240, 212,
    89, 197, 70, 1, 40, 96, 227, 195, 75, 135, 63, 27, 34, 170, 190, 76, 65, 117, 94, 169, 153, 244,
    10, 14, 50, 106, 45, 113, 254, 65, 206, 176, 161, 105, 17, 134, 14, 168, 56, 159, 192, 247, 66,
    91, 190, 218, 25, 35, 196, 239, 115, 150, 155, 138, 193, 217, 100, 36, 180, 193, 168, 1, 121, 8,
    214, 111, 247, 50, 0, 0, 0, 249, 20, 100, 127, 0, 1, 127, 128, 80, 0, 0, 0, 249, 212, 202, 67,
    62, 48, 13, 139, 2, 0, 0, 0, 0, 1, 89, 90,
];

/// See the file header.
const UNSAFE_MEMBER: &[u8] = &[
    253, 55, 122, 88, 90, 0, 0, 1, 105, 34, 222, 54, 2, 0, 33, 1, 22, 0, 0, 0, 116, 47, 229, 163,
    224, 39, 255, 0, 101, 93, 0, 23, 96, 184, 202, 118, 51, 174, 192, 22, 63, 90, 56, 196, 192, 190,
    132, 205, 16, 96, 42, 102, 137, 124, 87, 229, 92, 233, 60, 56, 187, 128, 114, 187, 53, 85, 1,
    45, 187, 190, 97, 236, 253, 151, 232, 160, 219, 64, 3, 185, 155, 37, 245, 47, 134, 55, 214, 115,
    194, 95, 197, 46, 120, 8, 37, 23, 44, 49, 212, 126, 106, 222, 2, 45, 62, 17, 20, 191, 47, 219,
    220, 235, 137, 241, 20, 196, 204, 101, 44, 203, 140, 216, 196, 215, 147, 58, 149, 70, 245, 111,
    202, 0, 0, 0, 0, 0, 32, 212, 218, 28, 0, 1, 125, 128, 80, 0, 0, 0, 242, 117, 2, 14, 62, 48, 13,
    139, 2, 0, 0, 0, 0, 1, 89, 90,
];

/// Retry schedule without real waits.
fn instant_retry() -> RetryPolicy<'static> {
    RetryPolicy { max_retries: 2, first_delay: Duration::ZERO, max_delay: Duration::ZERO, retry_after_cap: Duration::ZERO, wait_slice: Duration::from_millis(1), sleep: &|_| {} }
}

fn temp_root() -> tempfile::TempDir {
    tempfile::Builder::new().prefix("ms-sysprobe-reline-").tempdir_in(std::env::temp_dir()).unwrap_or_else(|err| panic!("cannot create a temp dir: {err}"))
}

fn put(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap_or_else(|err| panic!("{err}"));
    }
    std::fs::write(path, bytes).unwrap_or_else(|err| panic!("{err}"));
}

/// A catalog row for `filename` at a URL of the same name.
fn entry(filename: &str) -> RelineCatalogEntry {
    RelineCatalogEntry { name: storage_stem(filename).to_owned(), filename: filename.to_owned(), url: Some(format!("https://models.invalid/{filename}")), source_page: None, size: None }
}

/// Runs [`download_with`] against `fetcher`, without a cancel.
fn download(fetcher: &ScriptedFetcher, root: &Path, model: &RelineCatalogEntry) -> Result<PathBuf, RelineError> {
    download_with(fetcher, &instant_retry(), root, model, &AtomicBool::new(false), &mut |_event| {})
}

/// Writes the record that binds the staging of the model `key` to `url`.
fn bind(root: &Path, key: &str, url: &str) {
    put(&staging_dir(root, key).join(SOURCE_RECORD), canonical_url(url).as_bytes());
}

/// A strong entity tag.
fn etag(tag: &str) -> Option<RemoteIdentity> {
    RemoteIdentity::from_headers(None, Some(&format!("\"{tag}\"")))
}

/// Stages the first 1000 bytes of `body` for `model`, as a run that lost the connection for good.
fn stage_a_prefix(root: &Path, model: &RelineCatalogEntry, body: &[u8], identity: Option<RemoteIdentity>) {
    let fetcher = ScriptedFetcher::new(body, &[Step::Short(1000), Step::Status(404, None)]).with_identity(identity);
    let answer = download(&fetcher, root, model);
    assert!(matches!(answer, Err(RelineError::Download(_))), "{answer:?}");
    let part = staging_dir(root, "model").join("model.pth.part");
    assert_eq!(std::fs::metadata(part).map(|meta| meta.len()).unwrap_or_default(), 1000);
}

/// Every file under `dir`, relative and sorted.
fn tree(dir: &Path) -> Vec<String> {
    fn walk(dir: &Path, base: &Path, found: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, base, found);
            } else {
                found.push(path.strip_prefix(base).unwrap_or(&path).to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut found = Vec::new();
    walk(dir, dir, &mut found);
    found.sort_unstable();
    found
}

#[test]
fn the_catalog_keeps_url_less_extras_and_skips_unusable_rows() {
    let body = br#"[
        {"filename": "1x-Manga.tar.xz", "name": "ignored", "url": " https://bucket.invalid/1x-Manga.tar.xz ", "size": 18464928},
        {"url": "https://bucket.invalid/deep/2x_from_url.pth?download=1#top"},
        {"name": "named_only.safetensors"},
        {"filename": "../../escape.pth", "url": "https://bucket.invalid/escape.pth"},
        {"filename": ".."},
        {"filename": "C:evil.pth"},
        {"size": 5},
        "not an object"
    ]"#;
    let entries = parse_catalog(body).unwrap_or_else(|err| panic!("{err}"));
    let files: Vec<&str> = entries.iter().map(|entry| entry.filename.as_str()).collect();
    assert_eq!(files, ["1x-Manga.tar.xz", "2x_from_url.pth", "named_only.safetensors", "escape.pth", "2x_enhancr_da_smosr.pth"]);
    assert_eq!(entries[0], RelineCatalogEntry { name: "1x-Manga".to_owned(), filename: "1x-Manga.tar.xz".to_owned(), url: Some("https://bucket.invalid/1x-Manga.tar.xz".to_owned()), source_page: None, size: Some(18_464_928) });
    assert_eq!(entries[2].url, None);
    let extra = &entries[4];
    assert_eq!((extra.name.as_str(), extra.url.as_deref()), ("2x_enhancr_da_smosr", None));
    assert!(extra.source_page.as_deref().is_some_and(|page| page.starts_with("https://")));
}

#[test]
fn a_catalog_that_publishes_an_extra_replaces_the_built_in_row() {
    let entries = parse_catalog(br#"[{"filename": "2X_Enhancr_DA_SMOSR.tar.xz", "url": "https://bucket.invalid/a.tar.xz"}]"#).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(entries.len(), 1);
    assert!(entries[0].url.is_some());
}

#[test]
fn a_broken_catalog_answer_is_typed() {
    for body in [&b"<html>down for maintenance</html>"[..], b"{\"models\": []}", b""] {
        let fetcher = ScriptedFetcher::new(body, &[]);
        let answer = fetch_catalog_with(&fetcher, &instant_retry(), &AtomicBool::new(false));
        assert!(matches!(answer, Err(RelineError::CatalogMalformed { .. })), "{answer:?}");
    }
}

#[test]
fn the_catalog_is_read_from_its_url_and_over_the_cap_is_refused() {
    let fetcher = ScriptedFetcher::new(b"[]", &[]);
    let entries = fetch_catalog_with(&fetcher, &instant_retry(), &AtomicBool::new(false)).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(entries.len(), EXTRA_MODELS.len());
    assert_eq!(fetcher.urls(), [CATALOG_URL]);

    let fetcher = ScriptedFetcher::new(b"[]", &[Step::Announce(Some(CATALOG_MAX_BYTES + 1))]);
    let answer = fetch_catalog_with(&fetcher, &instant_retry(), &AtomicBool::new(false));
    assert!(matches!(answer, Err(RelineError::CatalogUnavailable(DownloadError::SizeMismatch { .. }))), "{answer:?}");
}

/// Offline: typed, so a UI still shows the installed list, which needs no network.
#[test]
fn an_unreachable_catalog_is_typed_and_the_installed_list_does_not_care() {
    let root = temp_root();
    put(&root.path().join("local.pth"), b"model");
    let fetcher = ScriptedFetcher::new(b"[]", &[Step::Status(503, None); 3]);
    let answer = fetch_catalog_with(&fetcher, &instant_retry(), &AtomicBool::new(false));
    assert!(matches!(answer, Err(RelineError::CatalogUnavailable(DownloadError::Http { .. }))), "{answer:?}");
    assert_eq!(installed_models(root.path()).len(), 1);
}

#[test]
fn a_cancelled_catalog_read_is_cancelled() {
    let fetcher = ScriptedFetcher::new(b"[]", &[]);
    let answer = fetch_catalog_with(&fetcher, &instant_retry(), &AtomicBool::new(true));
    assert!(matches!(answer, Err(RelineError::Cancelled)), "{answer:?}");
    assert!(fetcher.urls().is_empty());
}

#[test]
fn safe_filename_keeps_one_harmless_component() {
    for (raw, safe) in [("model.pth", "model.pth"), ("  model.pth ", "model.pth"), ("a/b/model.pth", "model.pth"), ("a\\b\\model.pth", "model.pth"), ("../model.pth", "model.pth"), ("..\\..\\model.pth", "model.pth")] {
        assert_eq!(safe_filename(raw).as_deref(), Some(safe), "{raw}");
    }
    for raw in ["", "   ", ".", "..", "a/..", "a\\..", "dir/", "C:evil.pth", "x.pth:stream", "bad\u{0}.pth", "bad\n.pth"] {
        assert_eq!(safe_filename(raw), None, "{raw:?}");
    }
}

#[test]
fn a_stem_that_is_no_component_has_no_staging_key() {
    assert_eq!(staging_key("X-Model.tar.xz").as_deref(), Some("x-model"));
    assert_eq!(staging_key(".pth"), None);
    assert_eq!(staging_key("...pth"), None);
}

#[test]
fn the_stem_ignores_case_of_the_suffix_and_keeps_inner_dots() {
    for (name, stem) in [("2x.Model.TAR.XZ", "2x.Model"), ("x.txz", "x"), ("x.SafeTensors", "x"), ("x.zip", "x")] {
        assert_eq!(storage_stem(name), stem);
    }
    assert_eq!(lookup_key("X.tar.xz"), lookup_key("x.PTH"));
}

#[test]
fn filename_from_url_takes_the_last_segment() {
    assert_eq!(filename_from_url("https://h.invalid/a/b.pth?x=1#y").as_deref(), Some("b.pth"));
    assert_eq!(filename_from_url("https://h.invalid/a/"), None);
    assert_eq!(filename_from_url("https://h.invalid"), None);
    assert_eq!(filename_from_url("no-scheme/b.pth"), None);
}

#[test]
fn a_plain_checkpoint_is_published_and_its_staging_goes() {
    let root = temp_root();
    let body = vec![9_u8; 4096];
    let fetcher = ScriptedFetcher::new(&body, &[Step::Drop(1000)]);
    let before = store_revision::current();
    let mut events = Vec::new();
    let path = download_with(&fetcher, &instant_retry(), root.path(), &entry("model.pth"), &AtomicBool::new(false), &mut |event| events.push(event.clone())).unwrap_or_else(|err| panic!("{err}"));

    assert_eq!(path, root.path().join("model.pth"));
    assert_eq!(std::fs::read(&path).unwrap_or_default(), body);
    assert_eq!(fetcher.offsets(), [0, 1000], "a retry resumes");
    assert_eq!(fetcher.urls()[0], "https://models.invalid/model.pth");
    assert_eq!(tree(root.path()), ["model.pth"], "no staging left");
    assert!(!root.path().join(RELINE_STAGING_DIR).exists());
    assert!(store_revision::current() > before);
    assert!(events.iter().any(|event| matches!(event.phase, ModelDownloadPhase::Retrying { .. })), "{events:?}");
    assert!(events.iter().all(|event| event.file == "model.pth" && event.file_count == 1), "{events:?}");
}

#[test]
fn staging_stays_out_of_the_legacy_python_directory() {
    let root = temp_root();
    let legacy = root.path().join(".download/old.pth.part");
    put(&legacy, b"python left this");
    let fetcher = ScriptedFetcher::new(b"body", &[Step::Status(404, None)]);
    let answer = download(&fetcher, root.path(), &entry("model.pth"));
    assert!(matches!(answer, Err(RelineError::Download(_))), "{answer:?}");
    assert!(legacy.is_file(), "a leftover is removed only by its explicit action");
    assert_eq!(tree(root.path()), [".download/old.pth.part", ".staging/model/source.url"], "only the source record is new");
}

#[test]
fn a_size_the_server_never_announces_is_refused_and_the_part_kept() {
    let root = temp_root();
    let fetcher = ScriptedFetcher::new(b"unverifiable bytes", &[Step::Announce(None), Step::Announce(None), Step::Announce(None)]);
    let answer = download(&fetcher, root.path(), &entry("model.pth"));
    assert!(matches!(answer, Err(RelineError::Download(DownloadError::Http { status: None, .. }))), "{answer:?}");
    assert!(!root.path().join("model.pth").exists(), "never published unverified");
    assert!(staging_dir(root.path(), "model").join("model.pth.part").is_file());
}

#[test]
fn an_html_answer_is_refused_and_nothing_is_staged_as_the_model() {
    let root = temp_root();
    let fetcher = ScriptedFetcher::new(b"<html>sign in</html>", &[]).with_content_type("text/html; charset=utf-8");
    let answer = download(&fetcher, root.path(), &entry("model.pth"));
    assert!(matches!(answer, Err(RelineError::Download(_))), "{answer:?}");
    assert!(installed_models(root.path()).is_empty());
}

#[test]
fn a_cancel_keeps_the_staged_bytes_for_the_next_run() {
    let root = temp_root();
    let body = vec![3_u8; 8192];
    let cancel = AtomicBool::new(false);
    let sleep_cancel = |_: Duration| cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    let retry = RetryPolicy { sleep: &sleep_cancel, first_delay: Duration::from_millis(5), max_delay: Duration::from_millis(5), ..instant_retry() };
    let fetcher = ScriptedFetcher::new(&body, &[Step::Drop(1000)]);
    let answer = download_with(&fetcher, &retry, root.path(), &entry("model.pth"), &cancel, &mut |_event| {});
    assert!(matches!(answer, Err(RelineError::Cancelled)), "{answer:?}");
    assert_eq!(std::fs::metadata(staging_dir(root.path(), "model").join("model.pth.part")).map(|meta| meta.len()).unwrap_or_default(), 1000);
}

#[test]
fn a_tar_xz_yields_its_first_checkpoint_under_the_archive_stem() {
    let root = temp_root();
    let fetcher = ScriptedFetcher::new(WITH_CHECKPOINT, &[]);
    let path = download(&fetcher, root.path(), &entry("2x-Model.tar.xz")).unwrap_or_else(|err| panic!("{err}"));

    assert_eq!(path, root.path().join("2x-Model.pth"), "first checkpoint, lowercase suffix; the link and the hidden file are no checkpoints");
    assert_eq!(std::fs::read(&path).unwrap_or_default(), b"first checkpoint");
    assert_eq!(tree(root.path()), ["2x-Model.pth"], "archive and staging are gone");

    // A later name lookup finds it, and a second call makes no request.
    let idle = ScriptedFetcher::new(WITH_CHECKPOINT, &[]);
    assert_eq!(download(&idle, root.path(), &entry("2x-Model.tar.xz")).ok(), Some(path));
    assert!(idle.urls().is_empty());
}

#[test]
fn only_a_pt_runs_code_on_load_in_any_case_and_as_a_path_too() {
    for name in ["model.pt", "MODEL.PT", "4x_x.Pt", "/models/deep/model.pt", "a.b.pt"] {
        assert!(model_runs_code_on_load(name), "{name}");
    }
    for name in ["model.pth", "model.ckpt", "model.safetensors", "model.tar.xz", "model.txz", "model.pt.tar.xz", "model", ".pt", "pt"] {
        assert!(!model_runs_code_on_load(name), "{name}");
    }
    assert!(model_runs_code_on_load(Path::new("/models/model.pt")));
}

/// The name of the archive says nothing; what it published decides.
#[test]
fn a_tar_xz_holding_a_pt_is_decided_on_the_published_file() {
    let root = temp_root();
    let model = entry("hidden.tar.xz");
    let undownloaded = RelineRow { entry: model.clone(), installed: None };
    assert!(!undownloaded.runs_code_on_load());

    let fetcher = ScriptedFetcher::new(WITH_PT, &[]);
    let path = download(&fetcher, root.path(), &model).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(path, root.path().join("hidden.pt"));
    assert!(model_runs_code_on_load(&path));

    let rows = merge_rows(std::slice::from_ref(&model), installed_models(root.path()));
    assert_eq!(rows.len(), 1);
    assert!(rows[0].runs_code_on_load());
}

#[test]
fn a_row_of_a_pt_says_so_before_the_download() {
    let row = RelineRow { entry: entry("plain.pt"), installed: None };
    assert!(row.runs_code_on_load());
    let safe = RelineRow { entry: entry("plain.pth"), installed: None };
    assert!(!safe.runs_code_on_load());
}

#[test]
fn an_archive_without_a_checkpoint_is_removed_so_the_next_run_downloads_again() {
    let root = temp_root();
    let fetcher = ScriptedFetcher::new(NO_CHECKPOINT, &[]);
    let answer = download(&fetcher, root.path(), &entry("empty.tar.xz"));
    assert!(matches!(answer, Err(RelineError::NoCheckpoint { .. })), "{answer:?}");
    assert!(!staging_dir(root.path(), "empty").join("empty.tar.xz").exists());
}

#[test]
fn an_archive_with_an_escaping_member_is_refused_and_removed() {
    let holder = temp_root();
    let root = holder.path().join("Reline");
    let fetcher = ScriptedFetcher::new(UNSAFE_MEMBER, &[]);
    let answer = download(&fetcher, &root, &entry("evil.tar.xz"));
    assert!(matches!(answer, Err(RelineError::ArchiveCorrupt { .. })), "{answer:?}");
    assert!(tree(holder.path()).iter().all(|file| !file.ends_with("evil.pth")), "{:?}", tree(holder.path()));
}

#[test]
fn a_truncated_archive_is_proven_wrong_and_removed() {
    let root = temp_root();
    let fetcher = ScriptedFetcher::new(&WITH_CHECKPOINT[..WITH_CHECKPOINT.len() - 40], &[]);
    let answer = download(&fetcher, root.path(), &entry("cut.tar.xz"));
    assert!(matches!(answer, Err(RelineError::ArchiveCorrupt { .. })), "{answer:?}");
    assert!(installed_models(root.path()).is_empty());
    assert!(!staging_dir(root.path(), "cut").join("cut.tar.xz").exists());
}

/// A crash between the download and the unpack must not cost the transfer.
#[test]
fn a_complete_staged_archive_is_unpacked_without_a_request() {
    let root = temp_root();
    let model = entry("model.tar.xz");
    put(&staging_dir(root.path(), "model").join("model.tar.xz"), WITH_CHECKPOINT);
    bind(root.path(), "model", model.url.as_deref().unwrap_or_default());
    let fetcher = ScriptedFetcher::new(b"never asked for", &[]);
    let path = download(&fetcher, root.path(), &model).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(path, root.path().join("model.pth"));
    assert!(fetcher.urls().is_empty());
}

/// The model is the one the catalog names now: a finished archive of its former URL is not it.
#[test]
fn a_complete_staged_archive_of_another_url_is_never_unpacked() {
    let root = temp_root();
    put(&staging_dir(root.path(), "model").join("model.tar.xz"), NO_CHECKPOINT);
    bind(root.path(), "model", "https://former.invalid/model.tar.xz");
    let fetcher = ScriptedFetcher::new(WITH_CHECKPOINT, &[]);
    let path = download(&fetcher, root.path(), &entry("model.tar.xz")).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(std::fs::read(path).unwrap_or_default(), b"first checkpoint");
    assert_eq!(fetcher.urls().len(), 1);
}

/// Nothing says whose bytes these are, so they are not used.
#[test]
fn staged_bytes_without_a_source_record_restart_from_zero() {
    let root = temp_root();
    put(&staging_dir(root.path(), "model").join("model.pth.part"), &[1_u8; 1000]);
    let body = vec![2_u8; 4096];
    let fetcher = ScriptedFetcher::new(&body, &[]).with_identity(etag("blob"));
    let path = download(&fetcher, root.path(), &entry("model.pth")).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(std::fs::read(path).unwrap_or_default(), body);
    assert_eq!(fetcher.offsets(), [0]);
}

/// Equal length and even an equal tag: another URL is another source, and nothing else would
/// catch the splice, this model having no hash.
#[test]
fn another_url_under_the_same_name_restarts_and_never_appends() {
    let root = temp_root();
    let (old, new) = (vec![1_u8; 4096], vec![2_u8; 4096]);
    stage_a_prefix(root.path(), &entry("model.pth"), &old, etag("blob"));

    let moved = RelineCatalogEntry { url: Some("https://mirror.invalid/model.pth".to_owned()), ..entry("model.pth") };
    let fetcher = ScriptedFetcher::new(&new, &[]).with_identity(etag("blob"));
    let path = download(&fetcher, root.path(), &moved).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(std::fs::read(path).unwrap_or_default(), new, "no byte of the first source");
    assert_eq!(fetcher.offsets(), [0]);
    assert_eq!(fetcher.urls(), ["https://mirror.invalid/model.pth"]);
}

/// The replaced file has the length of the old one, so the engine's size check cannot see it.
#[test]
fn a_changed_entity_tag_at_equal_length_restarts_and_never_appends() {
    let root = temp_root();
    let (old, new) = (vec![1_u8; 4096], vec![2_u8; 4096]);
    stage_a_prefix(root.path(), &entry("model.pth"), &old, etag("version-1"));

    let fetcher = ScriptedFetcher::new(&new, &[]).with_identity(etag("version-2"));
    let path = download(&fetcher, root.path(), &entry("model.pth")).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(std::fs::read(path).unwrap_or_default(), new, "no byte of the first version");
    assert_eq!(fetcher.offsets(), [1000, 0], "the resume was asked for, then dropped");
}

/// No validator proves the remote file unchanged since the earlier run.
#[test]
fn a_server_without_an_entity_tag_restarts_across_runs() {
    let root = temp_root();
    let (old, new) = (vec![1_u8; 4096], vec![2_u8; 4096]);
    stage_a_prefix(root.path(), &entry("model.pth"), &old, None);

    let fetcher = ScriptedFetcher::new(&new, &[]);
    let path = download(&fetcher, root.path(), &entry("model.pth")).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(std::fs::read(path).unwrap_or_default(), new);
    assert_eq!(fetcher.offsets(), [1000, 0]);
}

#[test]
fn the_same_source_and_tag_resume_across_runs_whatever_the_url_spelling() {
    let root = temp_root();
    let body = vec![7_u8; 4096];
    stage_a_prefix(root.path(), &entry("model.pth"), &body, etag("blob"));

    let respelled = RelineCatalogEntry { url: Some("HTTPS://Models.INVALID/model.pth#fragment".to_owned()), ..entry("model.pth") };
    let fetcher = ScriptedFetcher::new(&body, &[]).with_identity(etag("blob"));
    let path = download(&fetcher, root.path(), &respelled).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(std::fs::read(path).unwrap_or_default(), body);
    assert_eq!(fetcher.offsets(), [1000]);
    assert_eq!(tree(root.path()), ["model.pth"], "the record goes with the staging");
}

#[test]
fn a_canonical_url_keeps_path_and_query_exact() {
    assert_eq!(canonical_url(" HTTPS://H.Invalid/A/b.PTH?Key=V#top "), "https://h.invalid/A/b.PTH?Key=V");
    assert_eq!(canonical_url("HTTPS://H.Invalid?x=Y"), "https://h.invalid?x=Y");
    assert_ne!(canonical_url("https://h.invalid/a.pth"), canonical_url("https://h.invalid/a.pth?v=2"));
}

#[test]
fn a_bad_staged_archive_is_downloaded_again() {
    let root = temp_root();
    put(&staging_dir(root.path(), "model").join("model.tar.xz"), b"not an archive");
    let fetcher = ScriptedFetcher::new(WITH_CHECKPOINT, &[]);
    let path = download(&fetcher, root.path(), &entry("model.tar.xz")).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(path, root.path().join("model.pth"));
    assert_eq!(fetcher.urls().len(), 1);
}

#[test]
fn refusals_come_before_any_request() {
    let root = temp_root();
    let fetcher = ScriptedFetcher::new(b"body", &[]);
    for url in ["http://models.invalid/model.pth", "ftp://models.invalid/model.pth", "file:///etc/passwd", "https://", "models.invalid/model.pth"] {
        let model = RelineCatalogEntry { url: Some(url.to_owned()), ..entry("model.pth") };
        let answer = download(&fetcher, root.path(), &model);
        assert!(matches!(answer, Err(RelineError::InsecureUrl { .. })), "{url}: {answer:?}");
    }
    for filename in ["model.exe", "..", "../model", "C:model.pth", ".pth", "...pth"] {
        let model = RelineCatalogEntry { filename: filename.to_owned(), ..entry("model.pth") };
        let answer = download(&fetcher, root.path(), &model);
        assert!(matches!(answer, Err(RelineError::UnsupportedFilename { .. })), "{filename}: {answer:?}");
    }
    let manual = RelineCatalogEntry { url: None, source_page: Some("https://drive.invalid/folder".to_owned()), ..entry("manual.pth") };
    let answer = download(&fetcher, root.path(), &manual);
    assert!(matches!(answer, Err(RelineError::NoDirectDownload { source_page: Some(_), .. })), "{answer:?}");
    assert!(fetcher.urls().is_empty());
}

#[test]
fn an_uppercase_https_scheme_is_https() {
    assert!(is_https("HTTPS://models.invalid/x.pth"));
}

/// A model placed by hand needs no URL at all.
#[test]
fn an_installed_url_less_model_is_simply_found() {
    let root = temp_root();
    put(&root.path().join("2x_enhancr_da_smosr.pth"), b"placed by hand");
    let manual = RelineCatalogEntry { url: None, ..entry("2x_enhancr_da_smosr.pth") };
    let fetcher = ScriptedFetcher::new(b"body", &[]);
    assert_eq!(download(&fetcher, root.path(), &manual).ok(), Some(root.path().join("2x_enhancr_da_smosr.pth")));
}

#[test]
fn a_running_download_of_the_same_model_answers_busy() {
    let root = temp_root();
    let _held = BusyGuard::try_acquire(&busy_key(root.path(), "model")).unwrap_or_else(|err| panic!("{err}"));
    let fetcher = ScriptedFetcher::new(b"body", &[]);
    let answer = download(&fetcher, root.path(), &entry("Model.tar.xz"));
    assert!(matches!(answer, Err(RelineError::Busy { .. })), "{answer:?}");
    assert!(fetcher.urls().is_empty());
}

#[test]
fn installed_models_lists_checkpoints_only_sorted_by_name() {
    let root = temp_root();
    put(&root.path().join("b.PTH"), b"123");
    put(&root.path().join("A.safetensors"), b"1");
    put(&root.path().join("c.ckpt"), b"12");
    put(&root.path().join("d.pt"), b"12");
    put(&root.path().join("notes.txt"), b"x");
    put(&root.path().join("half.pth.part"), b"x");
    put(&root.path().join(".download/py.pth"), b"x");
    put(&root.path().join(".staging/key/s.pth"), b"x");
    std::fs::create_dir_all(root.path().join("dir.pth")).unwrap_or_else(|err| panic!("{err}"));

    let models = installed_models(root.path());
    let names: Vec<(&str, u64)> = models.iter().map(|model| (model.name.as_str(), model.bytes)).collect();
    assert_eq!(names, [("A", 1), ("b", 3), ("c", 2), ("d", 2)]);
    assert_eq!(models[1].path, root.path().join("b.PTH"));
    assert!(installed_models(&root.path().join("absent")).is_empty());
}

#[test]
fn find_installed_matches_by_file_or_stem_and_ignores_unsafe_names() {
    let root = temp_root();
    let path = root.path().join("Model.PTH");
    put(&path, b"x");
    for name in ["Model.PTH", "model.pth", "model.tar.xz", "MODEL.txz", "model"] {
        assert_eq!(find_installed(root.path(), name).as_ref(), Some(&path), "{name}");
    }
    assert_eq!(find_installed(root.path(), "other.pth"), None);
    assert_eq!(find_installed(root.path(), ".."), None);
}

#[test]
fn delete_removes_the_file_and_its_staging_only() {
    let root = temp_root();
    let (model, other) = (root.path().join("model.pth"), root.path().join("other.pth"));
    put(&model, b"x");
    put(&other, b"x");
    put(&staging_dir(root.path(), "model").join("model.tar.xz.part"), b"x");
    put(&staging_dir(root.path(), "other").join("other.tar.xz.part"), b"x");
    put(&root.path().join(".download/legacy.part"), b"x");
    let before = store_revision::current();

    delete_with(root.path(), &model, None).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(tree(root.path()), [".download/legacy.part", ".staging/other/other.tar.xz.part", "other.pth"]);
    assert!(store_revision::current() > before);

    // Idempotent.
    delete_with(root.path(), &model, None).unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn delete_clears_a_stopped_download_of_a_model_never_installed() {
    let root = temp_root();
    put(&staging_dir(root.path(), "model").join("model.pth.part"), b"x");
    delete_with(root.path(), &root.path().join("model.pth"), None).unwrap_or_else(|err| panic!("{err}"));
    assert!(tree(root.path()).is_empty());
}

#[test]
fn delete_refuses_anything_but_a_checkpoint_directly_in_the_root() {
    let root = temp_root();
    let outside = temp_root();
    let foreign = outside.path().join("model.pth");
    put(&foreign, b"x");
    let nested = root.path().join("sub/model.pth");
    put(&nested, b"x");
    let staged = root.path().join(".staging/key/model.pth");
    put(&staged, b"x");
    let text = root.path().join("notes.txt");
    put(&text, b"x");
    let climbing = root.path().join("sub/../model.pth");
    for path in [foreign.as_path(), nested.as_path(), staged.as_path(), text.as_path(), climbing.as_path(), root.path()] {
        let refused = delete_with(root.path(), path, None);
        assert!(matches!(refused, Err(DeleteError::InvalidSpec(_))), "{}: {refused:?}", path.display());
    }
    assert!(foreign.exists() && nested.exists() && staged.exists() && text.exists());
}

#[test]
fn a_hook_refusal_keeps_the_model_and_the_hook_sees_its_path() {
    fn refuses(target: &DeleteTarget<'_>) -> Result<(), String> {
        assert!(matches!(target, DeleteTarget::Reline(path) if path.ends_with("model.pth")), "{target:?}");
        Err("in use".to_owned())
    }
    let root = temp_root();
    let model = root.path().join("model.pth");
    put(&model, b"x");
    let refused = delete_with(root.path(), &model, Some(refuses));
    assert!(matches!(refused, Err(DeleteError::Unload(_))), "{refused:?}");
    assert!(model.exists());
}

#[test]
fn a_running_download_refuses_the_delete() {
    let root = temp_root();
    let model = root.path().join("model.pth");
    put(&model, b"x");
    let _held = BusyGuard::try_acquire(&busy_key(root.path(), "model")).unwrap_or_else(|err| panic!("{err}"));
    let refused = delete_with(root.path(), &model, None);
    assert!(matches!(refused, Err(DeleteError::Busy { .. })), "{refused:?}");
    assert!(model.exists());
}

#[cfg(unix)]
#[test]
fn a_linked_store_refuses_the_delete_and_a_linked_file_goes_as_a_link() {
    let (holder, outside) = (temp_root(), temp_root());
    let target = outside.path().join("model.pth");
    put(&target, b"x");

    // A linked root.
    let linked_root = holder.path().join("Reline");
    std::os::unix::fs::symlink(outside.path(), &linked_root).unwrap_or_else(|err| panic!("{err}"));
    let refused = delete_with(&linked_root, &linked_root.join("model.pth"), None);
    assert!(matches!(refused, Err(DeleteError::Symlinked { .. })), "{refused:?}");
    assert!(target.exists());

    // A linked staging directory inside a real root.
    let root = holder.path().join("real");
    put(&root.join("model.pth"), b"x");
    std::os::unix::fs::symlink(outside.path(), root.join(RELINE_STAGING_DIR)).unwrap_or_else(|err| panic!("{err}"));
    let refused = delete_with(&root, &root.join("model.pth"), None);
    assert!(matches!(refused, Err(DeleteError::Symlinked { .. })), "{refused:?}");
    assert!(root.join("model.pth").exists());

    // A checkpoint that is itself a link: the link goes, its target stays.
    let root = holder.path().join("with_link");
    std::fs::create_dir_all(&root).unwrap_or_else(|err| panic!("{err}"));
    let link = root.join("linked.pth");
    std::os::unix::fs::symlink(&target, &link).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(installed_models(&root).len(), 1);
    delete_with(&root, &link, None).unwrap_or_else(|err| panic!("{err}"));
    assert!(std::fs::symlink_metadata(&link).is_err());
    assert!(target.exists());
}

#[test]
fn an_announced_body_above_the_limit_is_refused_before_anything_is_staged() {
    let root = temp_root();
    let fetcher = ScriptedFetcher::new(b"0123456789", &[]);
    let answer = download_capped(&fetcher, &instant_retry(), root.path(), &entry("model.pth"), 9, &AtomicBool::new(false), &mut |_event| {});
    assert!(matches!(answer, Err(RelineError::TooLarge { bytes: 10, limit: 9, .. })), "{answer:?}");
    assert!(!root.path().join("model.pth").exists());
    assert!(tree(root.path()).iter().all(|file| !file.ends_with(".part")), "{:?}", tree(root.path()));
}

#[test]
fn a_body_at_the_limit_passes() {
    let root = temp_root();
    let fetcher = ScriptedFetcher::new(b"0123456789", &[]);
    let path = download_capped(&fetcher, &instant_retry(), root.path(), &entry("model.pth"), 10, &AtomicBool::new(false), &mut |_event| {}).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(path, root.path().join("model.pth"));
}

#[test]
fn an_archive_member_above_the_limit_is_refused_and_the_archive_goes() {
    let root = temp_root();
    let staging = root.path().join("staged");
    let archive = staging.join("model.tar.xz");
    put(&archive, WITH_CHECKPOINT);
    let members = list_members(&archive, ArchiveKind::TarXz).unwrap_or_else(|err| panic!("{err}"));
    let size = members.iter().find_map(|(member, size)| checkpoint_suffix(member).map(|_| *size)).unwrap_or_else(|| panic!("no checkpoint"));
    let over = Unpack { root: root.path(), archive: &archive, stem: "model", staging: &staging, name: "model", limit: size - 1 };
    let answer = unpack_checkpoint(&over, &AtomicBool::new(false));
    assert!(matches!(answer, Err(RelineError::TooLarge { bytes, .. }) if bytes == size), "{answer:?}");
    assert!(!archive.exists(), "a retry must not meet the same bytes");
    assert!(installed_models(root.path()).is_empty());

    put(&archive, WITH_CHECKPOINT);
    let at_limit = Unpack { limit: size, ..over };
    assert!(unpack_checkpoint(&at_limit, &AtomicBool::new(false)).is_ok());
}

fn catalog_row(name: &str, url: Option<&str>) -> RelineCatalogEntry {
    RelineCatalogEntry { name: name.to_owned(), filename: format!("{name}.tar.xz"), url: url.map(str::to_owned), source_page: None, size: Some(7) }
}

fn file_row(name: &str, bytes: u64) -> RelineInstalled {
    RelineInstalled { name: name.to_owned(), path: Path::new("/models").join(format!("{name}.pth")), bytes }
}

#[test]
fn merge_rows_joins_by_model_and_keeps_what_only_the_disk_knows() {
    let catalog = [catalog_row("Beta", Some("https://bucket.invalid/Beta.tar.xz")), catalog_row("alpha", Some("https://bucket.invalid/alpha.tar.xz"))];
    let rows = merge_rows(&catalog, vec![file_row("ALPHA", 5), file_row("local_only", 9)]);
    let names: Vec<&str> = rows.iter().map(|row| row.entry.name.as_str()).collect();
    assert_eq!(names, ["alpha", "Beta", "local_only"], "sorted without case");
    assert_eq!(rows[0].installed.as_ref().map(|file| file.bytes), Some(5), "the archive name meets its checkpoint");
    assert!(rows[0].entry.url.is_some(), "the catalog's entry wins");
    assert!(rows[1].installed.is_none());
    assert_eq!((rows[2].entry.url.as_deref(), rows[2].entry.size), (None, Some(9)));
    assert_eq!(rows[2].entry.filename, "local_only.pth");
}

#[test]
fn an_unreadable_catalog_still_lists_the_installed_models() {
    let rows = merge_rows(&[], vec![file_row("kept", 3)]);
    assert_eq!(rows.len(), 1);
    assert!(rows[0].installed.is_some());
}

#[test]
fn a_run_finds_its_entry_by_stem_or_file_name_and_from_a_url() {
    let catalog = [catalog_row("1x-Manga", Some("https://bucket.invalid/1x-Manga.tar.xz"))];
    assert!(find_catalog_entry(&catalog, " 1x-manga ").is_some());
    assert!(find_catalog_entry(&catalog, "1x-Manga.pth").is_some());
    assert!(find_catalog_entry(&catalog, "other").is_none());
    let typed = entry_from_url(" https://bucket.invalid/deep/4x_model.pth?x=1 ").unwrap_or_else(|| panic!("a usable URL"));
    assert_eq!((typed.name.as_str(), typed.filename.as_str()), ("4x_model", "4x_model.pth"));
    assert_eq!(typed.url.as_deref(), Some("https://bucket.invalid/deep/4x_model.pth?x=1"));
    assert!(entry_from_url("https://bucket.invalid/").is_none());
}
