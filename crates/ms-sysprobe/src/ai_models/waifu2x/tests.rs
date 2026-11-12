/*
File: crates/ms-sysprobe/src/ai_models/waifu2x/tests.rs

Purpose:
Tests of the waifu2x package over a temp root and the scripted fetcher: the pin table, the
resumable download, the generation switch and its failure points, the probe, and the delete with
its hook, busy key, link refusal and the download staging it removes, and the cleanup and
adoption of the legacy root leftovers.

Notes:
- No network, no real package: `package_for` pins an in-memory zip, and no library is ever loaded.
*/

use std::fs::{self, File};
use std::io::{self, Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ms_download::busy::BusyGuard;
use ms_download::resumable::RetryPolicy;
use ms_download::test_support::{ScriptedFetcher, Step};
use sha2::{Digest, Sha256};
use zip::ZipArchive;
use zip::write::SimpleFileOptions;

use super::install::{delete_package, download_package, extract_package, install_with, publish_generation, remove_legacy_leftovers};
use super::{ACTIVE_MARKER, PLATFORM_PACKAGE, Waifu2xInstallError, Waifu2xInstallProgress, Waifu2xPackage, Waifu2xProbeState, generation_name, legacy_tree_present, package, probe, probe_package};
use crate::ai_models::external::{DeleteError, DeleteTarget};
use crate::ai_models::store_revision;

/// Retry schedule without real waits.
fn instant_retry() -> RetryPolicy<'static> {
    RetryPolicy { max_retries: 5, first_delay: Duration::ZERO, max_delay: Duration::ZERO, retry_after_cap: Duration::ZERO, wait_slice: Duration::from_millis(1), sleep: &|_| {} }
}

fn temp_root() -> tempfile::TempDir {
    tempfile::Builder::new().prefix("ms-sysprobe-waifu2x-").tempdir_in(std::env::temp_dir()).unwrap_or_else(|err| panic!("cannot create a temp dir: {err}"))
}

/// A stored (uncompressed) zip holding `entries` (name, content).
fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, content) in entries {
        writer.start_file(*name, options).unwrap_or_else(|err| panic!("{err}"));
        writer.write_all(content).unwrap_or_else(|err| panic!("{err}"));
    }
    writer.finish().unwrap_or_else(|err| panic!("{err}")).into_inner()
}

/// A package pinned to `body` (or to `sha256` when given).
fn package_for(body: &[u8], sha256: Option<&'static str>) -> Waifu2xPackage {
    // The pin must be `'static` like the production table; leaking one short string per test is
    // harmless.
    let sha256 = sha256.unwrap_or_else(|| Box::leak(format!("{:x}", Sha256::digest(body)).into_boxed_str()));
    Waifu2xPackage { dir: "Lin", library: "lib.so", model_dir: "models-cunet", archive: "Lin.zip", url: "https://example.invalid/Lin.zip", size: u64::try_from(body.len()).unwrap_or_else(|err| panic!("{err}")), sha256 }
}

const OLD_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NEW_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// A package archive with the library and one model file.
fn package_zip(root: &Path) -> PathBuf {
    let archive = root.join(".download").join("pkg.zip");
    fs::create_dir_all(archive.parent().unwrap_or(root)).unwrap_or_else(|err| panic!("{err}"));
    fs::write(&archive, zip_bytes(&[("Lin/lib.so", b"library"), ("Lin/models-cunet/model.bin", b"weights")])).unwrap_or_else(|err| panic!("{err}"));
    archive
}

/// Installs `package` as the active generation by hand (the state after a good install).
fn install_by_hand(root: &Path, package: &Waifu2xPackage) {
    let generation = root.join(generation_name(package));
    fs::create_dir_all(generation.join("Lin/models-cunet")).unwrap_or_else(|err| panic!("{err}"));
    fs::write(generation.join("Lin/lib.so"), b"old library").unwrap_or_else(|err| panic!("{err}"));
    fs::write(root.join(ACTIVE_MARKER), format!("{}\n", generation_name(package))).unwrap_or_else(|err| panic!("{err}"));
}

fn no_progress(_step: Waifu2xInstallProgress) {}

#[test]
fn platform_package_follows_the_capability_table() {
    let available = ms_platform::PlatformFeature::Waifu2xUpscaler.is_available();
    assert_eq!(package().is_ok(), available);
    assert_eq!(PLATFORM_PACKAGE.sha256.len(), 64);
    assert!(PLATFORM_PACKAGE.sha256.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()));
    assert!(PLATFORM_PACKAGE.url.starts_with("https://") && PLATFORM_PACKAGE.url.ends_with(PLATFORM_PACKAGE.archive));
    let root = temp_root();
    let answer = probe(root.path());
    if available {
        assert_eq!(answer.state, Waifu2xProbeState::LibraryMissing);
    } else {
        assert!(matches!(answer.state, Waifu2xProbeState::PlatformUnsupported(_)), "{answer:?}");
    }
}

#[test]
fn download_resumes_after_a_drop_and_reports_the_retry() {
    let root = temp_root();
    let body: Vec<u8> = (0..50_000_u32).map(|i| u8::try_from(i % 251).unwrap_or_default()).collect();
    let package = package_for(&body, None);
    let fetcher = ScriptedFetcher::new(&body, &[Step::Drop(10_000)]);
    let cancel = AtomicBool::new(false);
    let mut steps = Vec::new();
    let archive = download_package(&fetcher, &instant_retry(), &cancel, &package, root.path(), &mut |step| steps.push(step)).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(fs::read(&archive).unwrap_or_default(), body);
    assert!(!root.path().join(".download/Lin.zip.part").exists());
    assert_eq!(fetcher.offsets(), vec![0, 10_000]);
    assert!(steps.iter().any(|step| matches!(step, Waifu2xInstallProgress::Retrying { .. })), "{steps:?}");

    // A second run finds the verified archive and makes no request.
    let idle = ScriptedFetcher::new(&body, &[]);
    download_package(&idle, &instant_retry(), &cancel, &package, root.path(), &mut no_progress).unwrap_or_else(|err| panic!("{err}"));
    assert!(idle.offsets().is_empty());
}

#[test]
fn hash_mismatch_fails_and_drops_the_staged_bytes() {
    let root = temp_root();
    let body = vec![7_u8; 4096];
    let package = package_for(&body, Some("0000000000000000000000000000000000000000000000000000000000000000"));
    let fetcher = ScriptedFetcher::new(&body, &[]);
    let err = download_package(&fetcher, &instant_retry(), &AtomicBool::new(false), &package, root.path(), &mut no_progress).err().map(|err| err.to_string()).unwrap_or_default();
    assert!(err.contains("sha256 mismatch"), "{err}");
    assert!(!root.path().join(".download/Lin.zip").exists());
    assert!(!root.path().join(".download/Lin.zip.part").exists());
}

#[test]
fn cancel_stops_the_download_and_keeps_the_part() {
    let root = temp_root();
    let body = vec![3_u8; 8192];
    let package = package_for(&body, None);
    // The first attempt drops after 1000 bytes; the cancel set meanwhile ends the backoff.
    let cancel = AtomicBool::new(false);
    let sleep_cancel = |_: Duration| cancel.store(true, Ordering::SeqCst);
    let retry = RetryPolicy { sleep: &sleep_cancel, first_delay: Duration::from_millis(5), max_delay: Duration::from_millis(5), ..instant_retry() };
    let fetcher = ScriptedFetcher::new(&body, &[Step::Drop(1000)]);
    let err = download_package(&fetcher, &retry, &cancel, &package, root.path(), &mut no_progress).err().map(|err| err.to_string()).unwrap_or_default();
    assert!(err.contains("cancelled"), "{err}");
    assert_eq!(fs::metadata(root.path().join(".download/Lin.zip.part")).map(|meta| meta.len()).unwrap_or_default(), 1000);
}

#[test]
fn install_downloads_extracts_activates_and_moves_the_revision() {
    let root = temp_root();
    let body = zip_bytes(&[("Lin/lib.so", b"library"), ("Lin/models-cunet/model.bin", b"weights")]);
    let package = package_for(&body, None);
    let fetcher = ScriptedFetcher::new(&body, &[]);
    let before = store_revision::current();
    let mut steps = Vec::new();
    install_with(&fetcher, &instant_retry(), &package, root.path(), &AtomicBool::new(false), &mut |step| steps.push(step)).unwrap_or_else(|err| panic!("{err}"));

    assert!(probe_package(root.path(), &package).is_available());
    assert!(!root.path().join(".download/Lin.zip").exists(), "the archive goes once unpacked");
    assert!(store_revision::current() > before);
    assert_eq!(steps.last(), Some(&Waifu2xInstallProgress::Extracting { done: 2, total: 2 }));

    // Already active: no request.
    let idle = ScriptedFetcher::new(&body, &[]);
    install_with(&idle, &instant_retry(), &package, root.path(), &AtomicBool::new(false), &mut no_progress).unwrap_or_else(|err| panic!("{err}"));
    assert!(idle.offsets().is_empty());
}

#[test]
fn extraction_publishes_a_new_generation_and_switches_the_marker() {
    let root = temp_root();
    let old = package_for(b"x", Some(OLD_SHA));
    let new = package_for(b"x", Some(NEW_SHA));
    install_by_hand(root.path(), &old);
    // Leftovers: an interrupted extraction and a legacy unversioned install.
    fs::create_dir_all(root.path().join(".staging/Lin")).unwrap_or_else(|err| panic!("{err}"));
    fs::write(root.path().join(".staging/Lin/junk"), b"junk").unwrap_or_else(|err| panic!("{err}"));
    fs::create_dir_all(root.path().join("Lin")).unwrap_or_else(|err| panic!("{err}"));
    // Crash leftovers of earlier marker switches (old fixed name and the hidden temp) and an
    // unrelated file that must survive.
    fs::write(root.path().join("active.tmp"), b"gen-old\n").unwrap_or_else(|err| panic!("{err}"));
    fs::write(root.path().join(".active.4242.tmp"), b"gen-old\n").unwrap_or_else(|err| panic!("{err}"));
    fs::write(root.path().join("notes.tmp"), b"keep").unwrap_or_else(|err| panic!("{err}"));
    let archive = package_zip(root.path());
    extract_package(&archive, root.path(), &generation_name(&new), &AtomicBool::new(false), &mut no_progress).unwrap_or_else(|err| panic!("{err}"));

    let generation = root.path().join(generation_name(&new));
    assert_eq!(fs::read(generation.join("Lin/lib.so")).unwrap_or_default(), b"library");
    assert_eq!(fs::read(generation.join("Lin/models-cunet/model.bin")).unwrap_or_default(), b"weights");
    assert!(!generation.join("Lin/junk").exists());
    assert!(probe_package(root.path(), &new).is_available());
    assert!(!probe_package(root.path(), &old).is_available());
    assert!(!root.path().join(generation_name(&old)).exists());
    assert!(!root.path().join("Lin").exists());
    assert!(!root.path().join(".staging").exists());
    let leftovers: Vec<PathBuf> = fs::read_dir(root.path()).into_iter().flatten().filter_map(Result::ok).map(|entry| entry.path()).filter(|path| ms_atomic_file::is_temp_artifact(path)).collect();
    assert!(leftovers.is_empty(), "leftover marker temp: {leftovers:?}");
    assert!(!root.path().join("active.tmp").exists(), "the old fixed marker temp is swept");
    assert!(root.path().join("notes.tmp").is_file(), "only marker temps are swept");
}

#[test]
fn a_failed_rename_keeps_the_old_generation_usable_and_the_next_run_repairs() {
    let root = temp_root();
    let old = package_for(b"x", Some(OLD_SHA));
    let new = package_for(b"x", Some(NEW_SHA));
    install_by_hand(root.path(), &old);
    let unpack = |root: &Path| {
        let archive = package_zip(root);
        let staging = root.join(".staging");
        fs::create_dir_all(&staging).unwrap_or_else(|err| panic!("{err}"));
        let mut zip = ZipArchive::new(File::open(&archive).unwrap_or_else(|err| panic!("{err}"))).unwrap_or_else(|err| panic!("{err}"));
        zip.extract(&staging).unwrap_or_else(|err| panic!("{err}"));
        staging
    };

    // Step 2 (tree rename) fails: nothing new is visible.
    let staging = unpack(root.path());
    let fail_all = |_: &Path, _: &Path| Err(io::Error::other("injected rename failure"));
    assert!(publish_generation(&staging, root.path(), &generation_name(&new), &fail_all).is_err());
    assert!(probe_package(root.path(), &old).is_available());
    assert!(!probe_package(root.path(), &new).is_available());

    // Step 3 (marker switch) fails: the new tree exists but is not active. The marker write is
    // `ms_atomic_file`'s, so the failure is injected there (this thread only).
    ms_atomic_file::arm_fault(Some(ms_atomic_file::FaultPoint::TempWrite));
    let marker_switch = publish_generation(&staging, root.path(), &generation_name(&new), &|from, to| fs::rename(from, to));
    ms_atomic_file::arm_fault(None);
    assert!(marker_switch.is_err());
    assert!(root.path().join(generation_name(&new)).join("Lin/lib.so").is_file());
    assert!(probe_package(root.path(), &old).is_available());
    assert!(!probe_package(root.path(), &new).is_available());

    // The next run repairs the interrupted switch.
    let archive = package_zip(root.path());
    extract_package(&archive, root.path(), &generation_name(&new), &AtomicBool::new(false), &mut no_progress).unwrap_or_else(|err| panic!("{err}"));
    assert!(probe_package(root.path(), &new).is_available());
    assert!(!root.path().join(generation_name(&old)).exists());
}

/// The layout of older builds: the package folder right under the root.
#[test]
fn a_legacy_tree_is_told_from_a_generation_and_from_leftovers() {
    let root = temp_root();
    let package = package_for(b"x", None);
    assert!(!legacy_tree_present(root.path(), &package));
    install_by_hand(root.path(), &package);
    assert!(!legacy_tree_present(root.path(), &package), "a generation is no legacy tree");

    let legacy = temp_root();
    fs::create_dir_all(legacy.path().join(package.dir)).unwrap_or_else(|err| panic!("{err}"));
    fs::write(legacy.path().join(package.dir).join(package.library), b"lib").unwrap_or_else(|err| panic!("{err}"));
    assert!(legacy_tree_present(legacy.path(), &package));
    assert!(!probe_package(legacy.path(), &package).is_available(), "and it never reads as available");
}

#[test]
fn an_unmarked_tree_is_never_available() {
    let root = temp_root();
    let package = package_for(b"x", Some(NEW_SHA));
    install_by_hand(root.path(), &package);
    fs::remove_file(root.path().join(ACTIVE_MARKER)).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(probe_package(root.path(), &package).state, Waifu2xProbeState::LibraryMissing);
    fs::write(root.path().join(ACTIVE_MARKER), "gen-somethingelse\n").unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(probe_package(root.path(), &package).state, Waifu2xProbeState::LibraryMissing);
}

#[test]
fn a_generation_without_models_reads_as_models_missing() {
    let root = temp_root();
    let package = package_for(b"x", Some(NEW_SHA));
    install_by_hand(root.path(), &package);
    fs::remove_dir_all(root.path().join(generation_name(&package)).join("Lin/models-cunet")).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(probe_package(root.path(), &package).state, Waifu2xProbeState::ModelsDirMissing);
}

#[test]
fn extraction_rejects_unsafe_entries_and_publishes_nothing() {
    let root = temp_root();
    let archive = root.path().join("pkg.zip");
    fs::write(&archive, zip_bytes(&[("Lin/lib.so", b"library"), ("../evil", b"x")])).unwrap_or_else(|err| panic!("{err}"));
    let error = extract_package(&archive, root.path(), "gen-test", &AtomicBool::new(false), &mut no_progress);
    assert!(matches!(error, Err(Waifu2xInstallError::UnsafeEntry { .. })), "{error:?}");
    assert!(!root.path().join("gen-test").exists());
    assert!(!root.path().join(ACTIVE_MARKER).exists());
}

#[test]
fn extraction_rejects_absolute_entries() {
    let root = temp_root();
    let archive = root.path().join("pkg.zip");
    fs::write(&archive, zip_bytes(&[("Lin/lib.so", b"library"), ("/Lin/evil.so", b"x")])).unwrap_or_else(|err| panic!("{err}"));
    let error = extract_package(&archive, root.path(), "gen-test", &AtomicBool::new(false), &mut no_progress);
    assert!(matches!(&error, Err(Waifu2xInstallError::UnsafeEntry { entry, .. }) if entry == "/Lin/evil.so"), "{error:?}");
    assert!(!root.path().join("gen-test").exists());
    assert!(!root.path().join(ACTIVE_MARKER).exists());
}

#[test]
fn extraction_rejects_symlink_entries() {
    let root = temp_root();
    let archive = root.path().join("pkg.zip");
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    writer.start_file("Lin/lib.so.1", options).unwrap_or_else(|err| panic!("{err}"));
    writer.write_all(b"library").unwrap_or_else(|err| panic!("{err}"));
    writer.add_symlink("Lin/lib.so", "lib.so.1", options).unwrap_or_else(|err| panic!("{err}"));
    fs::write(&archive, writer.finish().unwrap_or_else(|err| panic!("{err}")).into_inner()).unwrap_or_else(|err| panic!("{err}"));
    let error = extract_package(&archive, root.path(), "gen-test", &AtomicBool::new(false), &mut no_progress);
    assert!(matches!(&error, Err(Waifu2xInstallError::UnsafeEntry { entry, .. }) if entry == "Lin/lib.so"), "{error:?}");
    assert!(fs::symlink_metadata(root.path().join(".staging/Lin/lib.so")).is_err(), "the link is not written");
    assert!(!root.path().join("gen-test").exists());
    assert!(!root.path().join(ACTIVE_MARKER).exists());
}

#[test]
fn extraction_honours_cancel() {
    let root = temp_root();
    let archive = root.path().join("pkg.zip");
    fs::write(&archive, zip_bytes(&[("Lin/lib.so", b"library")])).unwrap_or_else(|err| panic!("{err}"));
    let error = extract_package(&archive, root.path(), "gen-test", &AtomicBool::new(true), &mut no_progress);
    assert!(matches!(error, Err(Waifu2xInstallError::Cancelled)), "{error:?}");
    assert!(!root.path().join("gen-test").exists());
}

#[test]
fn delete_takes_the_marker_this_generation_and_the_staging_only() {
    let root = temp_root();
    let package = package_for(b"x", Some(NEW_SHA));
    install_by_hand(root.path(), &package);
    fs::create_dir_all(root.path().join("gen-other")).unwrap_or_else(|err| panic!("{err}"));
    fs::create_dir_all(root.path().join(".download")).unwrap_or_else(|err| panic!("{err}"));
    fs::write(root.path().join(".download/Lin.zip.part"), b"resumable").unwrap_or_else(|err| panic!("{err}"));
    let before = store_revision::current();

    let report = delete_package(root.path(), &package, None).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(report.removed, vec!["Lin"]);
    assert!(!root.path().join(ACTIVE_MARKER).exists());
    assert!(!root.path().join(generation_name(&package)).exists());
    assert!(root.path().join("gen-other").is_dir(), "only this generation");
    assert!(!root.path().join(".download").exists(), "the staged bytes go too");
    assert!(root.path().is_dir(), "never the root");
    assert!(store_revision::current() > before);
    assert!(!probe_package(root.path(), &package).is_available());

    // Idempotent.
    assert_eq!(delete_package(root.path(), &package, None).unwrap_or_else(|err| panic!("{err}")), Default::default());
}

#[test]
fn a_stopped_download_alone_is_deleted_without_the_hook() {
    fn never(_target: &DeleteTarget<'_>) -> Result<(), String> {
        Err("nothing is installed, so nothing may be unloaded".to_owned())
    }
    let root = temp_root();
    let package = package_for(b"x", Some(NEW_SHA));
    fs::create_dir_all(root.path().join(".download")).unwrap_or_else(|err| panic!("{err}"));
    fs::write(root.path().join(".download/Lin.zip.part"), b"resumable").unwrap_or_else(|err| panic!("{err}"));
    fs::write(root.path().join(".download/Lin.zip.part.identity"), b"etag").unwrap_or_else(|err| panic!("{err}"));
    let before = store_revision::current();

    let report = delete_package(root.path(), &package, Some(never)).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(report, Default::default(), "no generation was there");
    assert!(!root.path().join(".download").exists());
    assert!(root.path().is_dir(), "never the root");
    assert!(store_revision::current() > before);
    assert_eq!(delete_package(root.path(), &package, Some(never)).unwrap_or_else(|err| panic!("{err}")), Default::default());
}

#[test]
fn a_hook_refusal_touches_nothing_and_the_hook_sees_the_target() {
    fn refuses(target: &DeleteTarget<'_>) -> Result<(), String> {
        assert!(matches!(target, DeleteTarget::Waifu2x), "{target:?}");
        Err("still loaded".to_owned())
    }
    let root = temp_root();
    let package = package_for(b"x", Some(NEW_SHA));
    install_by_hand(root.path(), &package);
    fs::create_dir_all(root.path().join(".download")).unwrap_or_else(|err| panic!("{err}"));
    fs::write(root.path().join(".download/Lin.zip.part"), b"resumable").unwrap_or_else(|err| panic!("{err}"));

    let error = delete_package(root.path(), &package, Some(refuses));
    assert!(matches!(error, Err(DeleteError::Unload(_))), "{error:?}");
    assert!(probe_package(root.path(), &package).is_available());
    assert!(root.path().join(".download/Lin.zip.part").is_file(), "nothing touched");
}

std::thread_local! {
    /// The marker the observing hook below looks at: a hook is a plain `fn`, it captures nothing.
    static WATCHED_MARKER: std::cell::RefCell<Option<std::path::PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// The library is released while the package still reads installed, so a refusal costs nothing.
#[test]
fn the_hook_runs_before_the_marker_goes() {
    fn sees_the_marker(_target: &DeleteTarget<'_>) -> Result<(), String> {
        WATCHED_MARKER.with_borrow(|marker| {
            let marker = marker.as_deref().unwrap_or_else(|| panic!("no marker to watch"));
            assert!(marker.is_file(), "the hook comes first");
        });
        Ok(())
    }
    let root = temp_root();
    let package = package_for(b"x", Some(NEW_SHA));
    install_by_hand(root.path(), &package);
    WATCHED_MARKER.set(Some(root.path().join(ACTIVE_MARKER)));

    delete_package(root.path(), &package, Some(sees_the_marker)).unwrap_or_else(|err| panic!("{err}"));
    assert!(!root.path().join(ACTIVE_MARKER).exists());
}

#[test]
fn delete_and_install_share_one_busy_key() {
    let root = temp_root();
    let body = zip_bytes(&[("Lin/lib.so", b"library"), ("Lin/models-cunet/model.bin", b"weights")]);
    let package = package_for(&body, None);
    install_by_hand(root.path(), &package);
    let key = format!("waifu2x:{}", ms_download::busy::dest_key(root.path()));
    let _held = BusyGuard::try_acquire(&key).unwrap_or_else(|err| panic!("{err}"));

    let refused = delete_package(root.path(), &package, None);
    assert!(matches!(refused, Err(DeleteError::Busy { .. })), "{refused:?}");
    assert!(probe_package(root.path(), &package).is_available());

    // An install waits instead of refusing; a set cancel ends the wait with nothing fetched.
    let fetcher = ScriptedFetcher::new(&body, &[]);
    let waited = install_with(&fetcher, &instant_retry(), &package, root.path(), &AtomicBool::new(true), &mut no_progress);
    assert!(matches!(waited, Err(Waifu2xInstallError::Download { source: ms_download::DownloadError::Cancelled, .. })), "{waited:?}");
    assert!(fetcher.offsets().is_empty());
}

#[cfg(unix)]
#[test]
fn a_linked_component_refuses_the_delete_and_its_target_survives() {
    let (holder, outside) = (temp_root(), temp_root());
    let package = package_for(b"x", Some(NEW_SHA));
    install_by_hand(outside.path(), &package);
    let root = holder.path().join("waifu2x");
    fs::create_dir_all(&root).unwrap_or_else(|err| panic!("{err}"));
    let generation = generation_name(&package);
    std::os::unix::fs::symlink(outside.path().join(&generation), root.join(&generation)).unwrap_or_else(|err| panic!("{err}"));
    fs::write(root.join(ACTIVE_MARKER), format!("{generation}\n")).unwrap_or_else(|err| panic!("{err}"));

    let refused = delete_package(&root, &package, None);
    assert!(matches!(refused, Err(DeleteError::Symlinked { .. })), "{refused:?}");
    assert!(root.join(ACTIVE_MARKER).is_file(), "nothing touched");
    assert!(outside.path().join(&generation).join("Lin/lib.so").is_file());

    // A linked download staging is refused too, its target untouched.
    fs::remove_file(root.join(&generation)).unwrap_or_else(|err| panic!("{err}"));
    let staged = temp_root();
    fs::write(staged.path().join("Lin.zip.part"), b"resumable").unwrap_or_else(|err| panic!("{err}"));
    std::os::unix::fs::symlink(staged.path(), root.join(".download")).unwrap_or_else(|err| panic!("{err}"));
    let refused = delete_package(&root, &package, None);
    assert!(matches!(&refused, Err(DeleteError::Symlinked { path }) if *path == root.join(".download")), "{refused:?}");
    assert!(staged.path().join("Lin.zip.part").is_file());

    // The root itself as a link is refused the same way.
    let linked_root = holder.path().join("linked");
    std::os::unix::fs::symlink(outside.path(), &linked_root).unwrap_or_else(|err| panic!("{err}"));
    let refused = delete_package(&linked_root, &package, None);
    assert!(matches!(refused, Err(DeleteError::Symlinked { .. })), "{refused:?}");
    assert!(outside.path().join(&generation).join("Lin/lib.so").is_file());
}

#[test]
fn install_adopts_a_pinned_legacy_archive_and_removes_the_other_leftovers() {
    let root = temp_root();
    let body = zip_bytes(&[("Lin/lib.so", b"library"), ("Lin/models-cunet/model.bin", b"weights")]);
    let package = package_for(&body, None);
    fs::write(root.path().join("Lin.zip"), &body).unwrap_or_else(|err| panic!("{err}"));
    fs::write(root.path().join("Win.zip"), b"other platform").unwrap_or_else(|err| panic!("{err}"));
    fs::create_dir_all(root.path().join("temp_images/in")).unwrap_or_else(|err| panic!("{err}"));
    fs::write(root.path().join("temp_images/in/page.png"), b"png").unwrap_or_else(|err| panic!("{err}"));
    fs::write(root.path().join("notes.txt"), b"keep").unwrap_or_else(|err| panic!("{err}"));
    let fetcher = ScriptedFetcher::new(&body, &[]);
    let mut steps = Vec::new();
    install_with(&fetcher, &instant_retry(), &package, root.path(), &AtomicBool::new(false), &mut |step| steps.push(step)).unwrap_or_else(|err| panic!("{err}"));

    assert!(fetcher.offsets().is_empty(), "the adopted archive needs no request");
    assert!(probe_package(root.path(), &package).is_available());
    for leftover in ["Lin.zip", "Win.zip", "temp_images"] {
        assert!(!root.path().join(leftover).exists(), "{leftover} must go");
    }
    assert!(root.path().join("notes.txt").is_file(), "only the known names are touched");
    assert!(steps.iter().any(|step| matches!(step, Waifu2xInstallProgress::Verifying { .. })), "{steps:?}");
}

#[test]
fn a_legacy_archive_that_differs_from_the_pin_is_deleted_and_downloaded() {
    let root = temp_root();
    let body = zip_bytes(&[("Lin/lib.so", b"library"), ("Lin/models-cunet/model.bin", b"weights")]);
    let package = package_for(&body, None);
    // Same size, other bytes: hashed, then deleted.
    let mut wrong = body.clone();
    if let Some(first) = wrong.first_mut() {
        *first ^= 0xff;
    }
    fs::write(root.path().join("Lin.zip"), &wrong).unwrap_or_else(|err| panic!("{err}"));
    let fetcher = ScriptedFetcher::new(&body, &[]);
    install_with(&fetcher, &instant_retry(), &package, root.path(), &AtomicBool::new(false), &mut no_progress).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(fetcher.offsets(), vec![0]);
    assert!(!root.path().join("Lin.zip").exists());
    assert!(probe_package(root.path(), &package).is_available());
}

#[test]
fn leftovers_go_even_when_the_package_is_already_active() {
    let root = temp_root();
    let body = zip_bytes(&[("Lin/lib.so", b"library"), ("Lin/models-cunet/model.bin", b"weights")]);
    let package = package_for(&body, None);
    install_by_hand(root.path(), &package);
    // A pinned archive is not adopted when nothing needs it.
    fs::write(root.path().join("Lin.zip"), &body).unwrap_or_else(|err| panic!("{err}"));
    let before = store_revision::current();
    let fetcher = ScriptedFetcher::new(&body, &[]);
    install_with(&fetcher, &instant_retry(), &package, root.path(), &AtomicBool::new(false), &mut no_progress).unwrap_or_else(|err| panic!("{err}"));
    assert!(fetcher.offsets().is_empty());
    assert!(!root.path().join("Lin.zip").exists());
    assert!(!root.path().join(".download/Lin.zip").exists());
    assert!(store_revision::current() > before);
}

#[test]
fn a_cancel_while_hashing_a_legacy_archive_keeps_it() {
    let root = temp_root();
    let body = vec![3_u8; 4096];
    let package = package_for(&body, None);
    fs::write(root.path().join("Lin.zip"), &body).unwrap_or_else(|err| panic!("{err}"));
    let cancelled = remove_legacy_leftovers(root.path(), &package, true, &AtomicBool::new(true), &mut no_progress);
    assert!(matches!(cancelled, Err(Waifu2xInstallError::Cancelled)), "{cancelled:?}");
    assert!(root.path().join("Lin.zip").is_file());
}

#[test]
fn leftovers_of_an_unexpected_kind_stay() {
    let root = temp_root();
    let package = package_for(b"x", Some(NEW_SHA));
    fs::create_dir_all(root.path().join("Win.zip")).unwrap_or_else(|err| panic!("{err}"));
    fs::write(root.path().join("temp_images"), b"a file").unwrap_or_else(|err| panic!("{err}"));
    let changed = remove_legacy_leftovers(root.path(), &package, true, &AtomicBool::new(false), &mut no_progress).unwrap_or_else(|err| panic!("{err}"));
    assert!(!changed);
    assert!(root.path().join("Win.zip").is_dir());
    assert!(root.path().join("temp_images").is_file());
}

#[cfg(unix)]
#[test]
fn linked_legacy_leftovers_and_a_linked_root_are_left_alone() {
    let (holder, outside) = (temp_root(), temp_root());
    let package = package_for(b"x", Some(NEW_SHA));
    fs::create_dir_all(outside.path().join("images")).unwrap_or_else(|err| panic!("{err}"));
    fs::write(outside.path().join("images/page.png"), b"png").unwrap_or_else(|err| panic!("{err}"));
    fs::write(outside.path().join("Win.zip"), b"zip").unwrap_or_else(|err| panic!("{err}"));
    let root = holder.path().join("waifu2x");
    fs::create_dir_all(&root).unwrap_or_else(|err| panic!("{err}"));
    std::os::unix::fs::symlink(outside.path().join("images"), root.join("temp_images")).unwrap_or_else(|err| panic!("{err}"));
    std::os::unix::fs::symlink(outside.path().join("Win.zip"), root.join("Win.zip")).unwrap_or_else(|err| panic!("{err}"));
    let changed = remove_legacy_leftovers(&root, &package, true, &AtomicBool::new(false), &mut no_progress).unwrap_or_else(|err| panic!("{err}"));
    assert!(!changed);
    assert!(fs::symlink_metadata(root.join("temp_images")).is_ok_and(|meta| meta.file_type().is_symlink()));
    assert!(outside.path().join("images/page.png").is_file());
    assert!(outside.path().join("Win.zip").is_file());

    // The root itself as a link: its real leftovers are not reached through it.
    fs::write(outside.path().join("Lin.zip"), b"legacy").unwrap_or_else(|err| panic!("{err}"));
    let linked_root = holder.path().join("linked");
    std::os::unix::fs::symlink(outside.path(), &linked_root).unwrap_or_else(|err| panic!("{err}"));
    let changed = remove_legacy_leftovers(&linked_root, &package, true, &AtomicBool::new(false), &mut no_progress).unwrap_or_else(|err| panic!("{err}"));
    assert!(!changed);
    assert!(outside.path().join("Lin.zip").is_file());
}
