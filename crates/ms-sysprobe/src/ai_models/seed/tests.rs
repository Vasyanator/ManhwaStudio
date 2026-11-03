/*
File: crates/ms-sysprobe/src/ai_models/seed/tests.rs

Purpose:
Tests of seed by pin: the stat-only probes, one seed (hard link of the real inode, copy when the
link is refused, cancel, failures) and the seed inside `download_with`, whose first duty is that a
corrupt twin stays byte-for-byte what it was. Scratch data lies under a unique self-removing temp
directory; the fetcher is scripted, so nothing touches the network.

Notes:
- Each test builds leaked `'static` specs with a unique id, because the busy guard is process-wide
  and tests run in parallel.
*/

use std::path::Path;
use std::sync::atomic::AtomicBool;

use ms_download::resumable::{CHUNK, RangeFetcher, RetryPolicy};
use ms_download::test_support::ScriptedFetcher;
use sha2::{Digest, Sha256};

use super::super::disk_usage::PhysicalFileId;
use super::super::external::{DirLayout, ExternalFile, ExternalModelError, ExternalModelSpec, ExternalModelStatus, ExternalSource, FileOrigin, RemoteSource, delete_external_models, download_with, external_model_status};
use super::super::hf_access::HfAccess;
use super::{SeedFs, SeedOutcome, nothing_to_fetch, reusable_bytes, reusable_source, seed_file};

fn temp_root() -> tempfile::TempDir {
    tempfile::Builder::new().prefix("ms-sysprobe-seed-").tempdir_in(std::env::temp_dir()).unwrap_or_else(|err| panic!("cannot create a temp dir: {err}"))
}

fn leak(value: String) -> &'static str {
    Box::leak(value.into_boxed_str())
}

fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn pinned_file(path: &str, body: &[u8]) -> ExternalFile {
    ExternalFile::direct(leak(path.to_owned()), u64::try_from(body.len()).unwrap_or(u64::MAX), leak(sha_hex(body)))
}

/// A leaked spec in its own directory `Test/<id>`, over `(path, body)` pairs.
fn spec_of(id: &str, gated: bool, files: &[(&str, &[u8])]) -> &'static ExternalModelSpec {
    let entries: Vec<ExternalFile> = files.iter().map(|(path, body)| pinned_file(path, body)).collect();
    Box::leak(Box::new(ExternalModelSpec {
        id: leak(id.to_owned()),
        source: ExternalSource::HuggingFace { repo_id: "owner/repo", revision: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", gated },
        dir: leak(format!("Test/{id}")),
        layout: DirLayout::Shared,
        files: Box::leak(entries.into_boxed_slice()),
    }))
}

fn write(path: &Path, body: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap_or(path)).unwrap_or_else(|err| panic!("{err}"));
    std::fs::write(path, body).unwrap_or_else(|err| panic!("{err}"));
}

fn path_of(root: &Path, spec: &ExternalModelSpec, index: usize) -> std::path::PathBuf {
    spec.local_dir(root).join(spec.files[index].path)
}

fn read(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

fn id_of(path: &Path) -> PhysicalFileId {
    PhysicalFileId::of(path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

/// The answer of an access probe that must not run.
fn no_probe(repo_id: &str, _cancel: &AtomicBool) -> HfAccess {
    panic!("unexpected access probe of {repo_id}")
}

fn url_of(file: &ExternalFile) -> String {
    format!("mem://{}", file.remote_path())
}

/// [`download_with`] with `reuse` as its seed catalog and an access probe that must not run.
fn download(fetcher: &dyn RangeFetcher, root: &Path, spec: &'static ExternalModelSpec, reuse: &[&'static ExternalModelSpec]) -> Result<std::path::PathBuf, ExternalModelError> {
    let remote = RemoteSource { url: &url_of, token_sent: false, probe: &no_probe, reuse, seed_fs: &SeedFs::REAL };
    download_with(fetcher, &remote, root, spec, &AtomicBool::new(false), &RetryPolicy::standard(), &mut |_| {})
}

/// A server that refuses every request and records them.
fn no_server() -> ScriptedFetcher {
    ScriptedFetcher::new(b"", &[ms_download::test_support::Step::Status(404, None)])
}

#[test]
fn a_source_needs_the_same_pin_at_its_exact_size() {
    let root = temp_root();
    let wanted = pinned_file("vae.bin", b"same bytes");
    let twin = spec_of("seed_probe_twin", false, &[("ae.bin", b"same bytes")]);
    let stranger = spec_of("seed_probe_stranger", false, &[("ae.bin", b"same_bytes")]);
    let catalog = [stranger, twin];
    assert_eq!(reusable_source(root.path(), &wanted, &catalog), None, "nothing on disk");

    write(&path_of(root.path(), twin, 0), b"short");
    assert_eq!(reusable_source(root.path(), &wanted, &catalog), None, "not its exact size");

    write(&path_of(root.path(), stranger, 0), b"same_bytes");
    assert_eq!(reusable_source(root.path(), &wanted, &catalog), None, "same size, another pin");

    write(&path_of(root.path(), twin, 0), b"same bytes");
    assert_eq!(reusable_source(root.path(), &wanted, &catalog), Some(path_of(root.path(), twin, 0)));
}

#[test]
fn a_zip_member_is_not_seeded_and_a_file_is_not_its_own_source() {
    let root = temp_root();
    let spec = spec_of("seed_probe_self", false, &[("a.bin", b"bytes")]);
    assert_eq!(reusable_source(root.path(), &spec.files[0], &[spec]), None, "absent at its own path");

    let twin = spec_of("seed_probe_member_twin", false, &[("a.bin", b"bytes")]);
    write(&path_of(root.path(), twin, 0), b"bytes");
    let direct = spec.files[0];
    let member = ExternalFile { origin: FileOrigin::ZipMember { archive: "a.zip", archive_size: 9, archive_sha256: direct.sha256, member: "a.bin" }, ..direct };
    assert!(reusable_source(root.path(), &direct, &[twin]).is_some());
    assert_eq!(reusable_source(root.path(), &member, &[twin]), None);
}

#[test]
fn reusable_bytes_counts_only_absent_files_and_what_staging_does_not_hold() {
    let root = temp_root();
    let spec = spec_of("seed_bytes", false, &[("a.bin", b"aaaaaaaa"), ("b.bin", b"bbbb"), ("c.bin", b"cc"), ("d.bin", b"dddddd")]);
    let twin = spec_of("seed_bytes_twin", false, &[("x.bin", b"aaaaaaaa"), ("y.bin", b"bbbb"), ("z.bin", b"dddddd")]);
    let catalog = [spec, twin];
    assert_eq!(reusable_bytes(root.path(), spec, &catalog), 0, "no twin on disk");

    write(&path_of(root.path(), twin, 0), b"aaaaaaaa");
    write(&path_of(root.path(), twin, 1), b"bbbb");
    write(&path_of(root.path(), twin, 2), b"dddddd");
    assert_eq!(reusable_bytes(root.path(), spec, &catalog), 8 + 4 + 6, "c.bin has no twin");

    write(&path_of(root.path(), spec, 1), b"bbbb");
    assert_eq!(reusable_bytes(root.path(), spec, &catalog), 8 + 6, "b.bin is at its target");

    // A `.part` of `d.bin` is already in the `Partial` figure: subtracting it twice underprices.
    write(&spec.staging_dir(root.path()).join("d.bin.part"), b"dd");
    assert_eq!(reusable_bytes(root.path(), spec, &catalog), 8 + 4);
}

#[test]
fn nothing_to_fetch_needs_every_file_present_or_reusable() {
    let root = temp_root();
    let spec = spec_of("seed_local", false, &[("a.bin", b"aaaa"), ("b.bin", b"bb")]);
    let twin = spec_of("seed_local_twin", false, &[("x.bin", b"aaaa")]);
    assert!(!nothing_to_fetch(root.path(), spec, &[twin]));
    write(&path_of(root.path(), twin, 0), b"aaaa");
    assert!(!nothing_to_fetch(root.path(), spec, &[twin]), "b.bin has to travel");
    write(&path_of(root.path(), spec, 1), b"bb");
    assert!(nothing_to_fetch(root.path(), spec, &[twin]));
    // A wrong file at the target is not replaced by a seed, so the network is needed after all.
    write(&path_of(root.path(), spec, 0), b"wrong size");
    assert!(!nothing_to_fetch(root.path(), spec, &[twin]));
}

fn refuse_link(_from: &Path, _to: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other("cross-device link"))
}

fn fail_sync(_dir: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other("injected fsync failure"))
}

fn fail_remove(_path: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other("injected remove failure"))
}

/// A filesystem without hard links.
const NO_LINKS: SeedFs<'static> = SeedFs { link: &refuse_link, ..SeedFs::REAL };

#[test]
fn a_seed_links_the_same_inode() {
    let root = temp_root();
    let source = root.path().join("source.bin");
    write(&source, b"weights");
    let target = root.path().join("nested/dir/target.bin");
    let outcome = seed_file(&SeedFs::REAL, &source, &target, &root.path().join("staged"), &AtomicBool::new(false), &mut |_| panic!("no copy"));
    assert_eq!(outcome, SeedOutcome::Linked);
    assert_eq!(id_of(&source), id_of(&target));
}

#[cfg(unix)]
#[test]
fn a_symlinked_source_links_the_real_inode_not_the_link() {
    let root = temp_root();
    let real = root.path().join("elsewhere/real.bin");
    write(&real, b"weights");
    let link = root.path().join("link.bin");
    std::os::unix::fs::symlink(&real, &link).unwrap_or_else(|err| panic!("{err}"));
    let target = root.path().join("target.bin");

    let outcome = seed_file(&SeedFs::REAL, &link, &target, &root.path().join("staged"), &AtomicBool::new(false), &mut |_| panic!("no copy"));
    assert_eq!(outcome, SeedOutcome::Linked);
    let metadata = std::fs::symlink_metadata(&target).unwrap_or_else(|err| panic!("{err}"));
    assert!(metadata.file_type().is_file(), "a second name of the file, not of the link");
    assert_eq!(id_of(&real), id_of(&target));
    // The target outlives the link: nothing of it depended on the link.
    std::fs::remove_file(&link).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(read(&target), b"weights");
}

#[test]
fn a_refused_link_copies_into_a_new_inode_and_leaves_no_staged_file() {
    let root = temp_root();
    let source = root.path().join("source.bin");
    write(&source, b"weights");
    let (target, staged) = (root.path().join("target.bin"), root.path().join("staging/deep/target.bin.seed"));
    let mut reported = Vec::new();
    let outcome = seed_file(&NO_LINKS, &source, &target, &staged, &AtomicBool::new(false), &mut |copied| reported.push(copied));
    assert_eq!(outcome, SeedOutcome::Copied);
    assert_eq!(read(&target), b"weights");
    assert_ne!(id_of(&source), id_of(&target));
    assert!(!staged.exists());
    assert_eq!(reported, [0, 7]);
}

#[test]
fn a_copy_never_reuses_a_stale_staged_inode() {
    let root = temp_root();
    let source = root.path().join("source.bin");
    write(&source, b"weights");
    let (target, staged) = (root.path().join("target.bin"), root.path().join("target.bin.seed"));
    // The worst staged file there can be: another name of something precious.
    let precious = root.path().join("precious.bin");
    write(&precious, b"precious bytes");
    std::fs::hard_link(&precious, &staged).unwrap_or_else(|err| panic!("{err}"));

    let outcome = seed_file(&NO_LINKS, &source, &target, &staged, &AtomicBool::new(false), &mut |_| {});
    assert_eq!(outcome, SeedOutcome::Copied);
    assert_eq!(read(&target), b"weights");
    assert_eq!(read(&precious), b"precious bytes");
}

#[test]
fn cancel_stops_a_copy_and_removes_what_it_staged() {
    let root = temp_root();
    let source = root.path().join("source.bin");
    let body = vec![7_u8; CHUNK * 3];
    write(&source, &body);
    let (target, staged) = (root.path().join("target.bin"), root.path().join("target.bin.seed"));
    let cancel = AtomicBool::new(false);
    let mut reports = 0;
    let outcome = seed_file(&NO_LINKS, &source, &target, &staged, &cancel, &mut |copied| {
        reports += 1;
        if copied > 0 {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    });
    assert_eq!(outcome, SeedOutcome::Cancelled);
    assert_eq!(reports, 2, "the initial report and one chunk");
    assert!(!target.exists() && !staged.exists());
    assert_eq!(read(&source), body);
}

#[test]
fn a_failed_seed_says_why_and_leaves_nothing() {
    let root = temp_root();
    let (target, staged) = (root.path().join("target.bin"), root.path().join("target.bin.seed"));
    let gone = seed_file(&SeedFs::REAL, &root.path().join("gone.bin"), &target, &staged, &AtomicBool::new(false), &mut |_| {});
    assert!(matches!(gone, SeedOutcome::Failed(reason) if reason.contains("gone.bin")));

    // The source can be resolved and then not read: a directory cannot be opened as a stream.
    let directory = root.path().join("directory");
    std::fs::create_dir_all(&directory).unwrap_or_else(|err| panic!("{err}"));
    let unreadable = seed_file(&NO_LINKS, &directory, &target, &staged, &AtomicBool::new(false), &mut |_| {});
    assert!(matches!(unreadable, SeedOutcome::Failed(_)), "{unreadable:?}");
    assert!(!target.exists() && !staged.exists());
}

#[test]
fn a_target_that_appears_meanwhile_is_left_to_the_download() {
    let root = temp_root();
    let source = root.path().join("source.bin");
    write(&source, b"weights");
    let target = root.path().join("target.bin");
    write(&target, b"a sibling's");
    let outcome = seed_file(&SeedFs::REAL, &source, &target, &root.path().join("staged"), &AtomicBool::new(false), &mut |_| panic!("no copy"));
    assert!(matches!(outcome, SeedOutcome::Failed(_)), "{outcome:?}");
    assert_eq!(read(&target), b"a sibling's");
}

#[test]
fn a_download_seeds_a_twin_and_requests_nothing() {
    let root = temp_root();
    let spec = spec_of("seed_download", false, &[("sub/vae.bin", b"vae bytes"), ("small.txt", b"own file")]);
    let twin = spec_of("seed_download_twin", false, &[("ae.bin", b"vae bytes"), ("small.txt", b"own file")]);
    write(&path_of(root.path(), twin, 0), b"vae bytes");
    write(&path_of(root.path(), twin, 1), b"own file");

    let fetcher = no_server();
    let dir = download(&fetcher, root.path(), spec, &[spec, twin]).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(fetcher.urls(), Vec::<String>::new());
    assert_eq!(external_model_status(root.path(), spec), ExternalModelStatus::Installed);
    assert_eq!(id_of(&dir.join("sub").join("vae.bin")), id_of(&path_of(root.path(), twin, 0)));
    assert!(!spec.staging_dir(root.path()).exists(), "no staged file stays behind");
}

#[test]
fn an_empty_reuse_list_downloads_as_before() {
    let root = temp_root();
    let spec = spec_of("seed_download_off", false, &[("a.bin", b"bytes")]);
    let twin = spec_of("seed_download_off_twin", false, &[("x.bin", b"bytes")]);
    write(&path_of(root.path(), twin, 0), b"bytes");
    let fetcher = ScriptedFetcher::new(b"bytes", &[]);
    download(&fetcher, root.path(), spec, &[]).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(fetcher.urls().len(), 1);
    assert_ne!(id_of(&path_of(root.path(), spec, 0)), id_of(&path_of(root.path(), twin, 0)));
}

/// The contract the whole design rests on: the twin is the user's file, and a seed must not touch
/// it, however wrong it is. Same size, wrong bytes, so only the hash can tell.
#[test]
fn a_corrupt_twin_costs_a_real_download_and_keeps_its_bytes_and_inode() {
    let root = temp_root();
    let spec = spec_of("seed_corrupt", false, &[("vae.bin", b"the real bytes")]);
    let twin = spec_of("seed_corrupt_twin", false, &[("ae.bin", b"the real bytes")]);
    let twin_path = path_of(root.path(), twin, 0);
    write(&twin_path, b"the rEAl bytes");
    let twin_id = id_of(&twin_path);

    let fetcher = ScriptedFetcher::new(b"the real bytes", &[]);
    download(&fetcher, root.path(), spec, &[twin]).unwrap_or_else(|err| panic!("{err}"));

    assert_eq!(fetcher.urls().len(), 1, "the hash failed, so the file travelled");
    let target = path_of(root.path(), spec, 0);
    assert_eq!(read(&target), b"the real bytes");
    assert_eq!(read(&twin_path), b"the rEAl bytes", "the twin's bytes are its owner's");
    assert_eq!(id_of(&twin_path), twin_id, "the twin keeps its inode");
    assert_ne!(id_of(&target), twin_id, "the download replaced the name, it did not write through it");
}

#[test]
fn deleting_one_name_leaves_the_other_model_installed() {
    let root = temp_root();
    let spec = spec_of("seed_delete", false, &[("vae.bin", b"shared bytes")]);
    let twin = spec_of("seed_delete_twin", false, &[("ae.bin", b"shared bytes")]);
    let fetcher = ScriptedFetcher::new(b"shared bytes", &[]);
    download(&fetcher, root.path(), twin, &[]).unwrap_or_else(|err| panic!("{err}"));
    download(&no_server(), root.path(), spec, &[twin]).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(id_of(&path_of(root.path(), spec, 0)), id_of(&path_of(root.path(), twin, 0)));

    let deleted = delete_external_models(root.path(), &[spec], &[spec, twin]);
    assert!(deleted.failure.is_none(), "{:?}", deleted.failure);
    assert!(!path_of(root.path(), spec, 0).exists());
    assert_eq!(external_model_status(root.path(), spec), ExternalModelStatus::Missing);
    assert_eq!(external_model_status(root.path(), twin), ExternalModelStatus::Installed);
    assert_eq!(read(&path_of(root.path(), twin, 0)), b"shared bytes");
}

/// A failed directory fsync must not lead to a marker: the seeded name goes, the file takes the
/// normal path, and the source stays what it was. Run for the hard link and for the copy.
#[test]
fn a_failed_fsync_takes_the_seeded_name_back_and_only_the_normal_path_can_install() {
    for (case, link) in [("link", SeedFs::REAL.link), ("copy", NO_LINKS.link)] {
        let fs = SeedFs { link, sync_dir: &fail_sync, ..SeedFs::REAL };
        let root = temp_root();
        let twin = spec_of(&format!("seed_sync_{case}_twin"), false, &[("ae.bin", b"shared bytes")]);
        let twin_path = path_of(root.path(), twin, 0);
        write(&twin_path, b"shared bytes");
        let twin_id = id_of(&twin_path);
        let remote = RemoteSource { url: &url_of, token_sent: false, probe: &no_probe, reuse: &[twin], seed_fs: &fs };
        let run = |fetcher: &dyn RangeFetcher, spec| download_with(fetcher, &remote, root.path(), spec, &AtomicBool::new(false), &RetryPolicy::standard(), &mut |_| {});

        // The normal path fails too: no name, no marker.
        let refused = spec_of(&format!("seed_sync_{case}_refused"), false, &[("vae.bin", b"shared bytes")]);
        let result = run(&no_server(), refused);
        assert!(matches!(result, Err(ExternalModelError::Http { .. })), "{case}: {result:?}");
        assert!(!path_of(root.path(), refused, 0).exists(), "{case}: the seeded name was taken back");
        assert!(!refused.marker_path(root.path()).exists(), "{case}");
        assert_ne!(external_model_status(root.path(), refused), ExternalModelStatus::Installed, "{case}");

        // The normal path succeeds: what is installed is its file, not the seed's.
        let spec = spec_of(&format!("seed_sync_{case}_installed"), false, &[("vae.bin", b"shared bytes")]);
        let fetcher = ScriptedFetcher::new(b"shared bytes", &[]);
        run(&fetcher, spec).unwrap_or_else(|err| panic!("{case}: {err}"));
        assert_eq!(fetcher.urls().len(), 1, "{case}: the file travelled");
        assert_eq!(external_model_status(root.path(), spec), ExternalModelStatus::Installed, "{case}");
        assert_ne!(id_of(&path_of(root.path(), spec, 0)), twin_id, "{case}");

        assert_eq!(read(&twin_path), b"shared bytes", "{case}");
        assert_eq!(id_of(&twin_path), twin_id, "{case}");
    }
}

/// A name that is neither durable nor removable would pass the keep-by-hash: the job ends, as a
/// publish that cannot fsync ends it, and no request or marker follows.
#[test]
fn a_seeded_name_that_cannot_be_taken_back_ends_the_download_without_a_marker() {
    for (case, link) in [("link", SeedFs::REAL.link), ("copy", NO_LINKS.link)] {
        let fs = SeedFs { link, sync_dir: &fail_sync, remove_name: &fail_remove };
        let root = temp_root();
        let twin = spec_of(&format!("seed_stuck_{case}_twin"), false, &[("ae.bin", b"shared bytes")]);
        let twin_path = path_of(root.path(), twin, 0);
        write(&twin_path, b"shared bytes");
        let twin_id = id_of(&twin_path);
        let spec = spec_of(&format!("seed_stuck_{case}"), false, &[("vae.bin", b"shared bytes")]);
        let remote = RemoteSource { url: &url_of, token_sent: false, probe: &no_probe, reuse: &[twin], seed_fs: &fs };
        let fetcher = no_server();
        let result = download_with(&fetcher, &remote, root.path(), spec, &AtomicBool::new(false), &RetryPolicy::standard(), &mut |_| {});
        assert!(matches!(result, Err(ExternalModelError::Io { .. })), "{case}: {result:?}");
        assert_eq!(fetcher.urls(), Vec::<String>::new(), "{case}");
        assert!(!spec.marker_path(root.path()).exists(), "{case}");
        assert_eq!(read(&twin_path), b"shared bytes", "{case}");
        assert_eq!(id_of(&twin_path), twin_id, "{case}");
    }
}

#[test]
fn a_gated_spec_with_every_file_reusable_asks_nothing() {
    let root = temp_root();
    let spec = spec_of("seed_gated", true, &[("a.bin", b"aaaa"), ("b.bin", b"bb")]);
    let twin = spec_of("seed_gated_twin", false, &[("x.bin", b"aaaa")]);
    write(&path_of(root.path(), twin, 0), b"aaaa");
    write(&path_of(root.path(), spec, 1), b"bb");
    let fetcher = no_server();
    // `download` panics on any access probe.
    download(&fetcher, root.path(), spec, &[twin]).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(fetcher.urls(), Vec::<String>::new());
    assert_eq!(external_model_status(root.path(), spec), ExternalModelStatus::Installed);
}

#[test]
fn a_gated_spec_with_a_file_to_fetch_is_still_asked() {
    let root = temp_root();
    let spec = spec_of("seed_gated_asked", true, &[("a.bin", b"aaaa"), ("b.bin", b"bb")]);
    let twin = spec_of("seed_gated_asked_twin", false, &[("x.bin", b"aaaa")]);
    write(&path_of(root.path(), twin, 0), b"aaaa");
    let refusing = |_repo_id: &str, _cancel: &AtomicBool| HfAccess::NoToken;
    let remote = RemoteSource { url: &url_of, token_sent: false, probe: &refusing, reuse: &[twin], seed_fs: &SeedFs::REAL };
    let result = download_with(&no_server(), &remote, root.path(), spec, &AtomicBool::new(false), &RetryPolicy::standard(), &mut |_| {});
    assert!(matches!(result, Err(ExternalModelError::AccessDenied { .. })), "{result:?}");
    assert!(!path_of(root.path(), spec, 0).exists(), "a refusal touches nothing");
}
