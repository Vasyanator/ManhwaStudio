//! Tests of the job service and of controllers viewing it. Every test owns its `JobService` and
//! its revision counter: no filesystem, no network, no state shared with a parallel test.

use super::*;
use crate::controller::fakes::{
    FAKE_SPEC, GRANTED_ACCESS, NO_ADOPTION, OTHER_SPEC, THIRD_SPEC, always_unmarked, complete_download, installed_probe, intact_verify, missing_probe, never_unmarked, no_token,
    ok_adopt, ok_download, third_fails, verify_waits_for_cancel, waits_for_cancel,
};
use crate::controller::{OcrModelDownloadController, OcrModelDownloadState};
use ms_sysprobe::ai_models::external::ExternalModelError;
use ms_sysprobe::ai_models::registry::MainRepoEntry;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

const FAKE: &[&ExternalModelSpec] = &[&FAKE_SPEC];
const OTHER: &[&ExternalModelSpec] = &[&OTHER_SPEC];

static ENTRY: MainRepoEntry = MainRepoEntry { id: "test_entry", files: &["a/one.bin", "a/two.bin"], pin: None, requires: &[] };

fn pinned(specs: &[&'static ExternalModelSpec]) -> JobTarget {
    JobTarget::Pinned(specs.to_vec())
}

fn jobs(download: crate::controller::DownloadJob) -> Jobs {
    Jobs { status: missing_probe, download, verify: intact_verify }
}

fn service(download: crate::controller::DownloadJob) -> &'static JobService {
    JobService::leaked(JobBodies::fake(jobs(download), NO_ADOPTION.adopt, GRANTED_ACCESS))
}

fn fresh_record() -> &'static Mutex<BTreeSet<&'static str>> {
    Box::leak(Box::new(Mutex::new(BTreeSet::new())))
}

fn viewer(service: &'static JobService) -> OcrModelDownloadController {
    OcrModelDownloadController::over_service(service, missing_probe, never_unmarked, GRANTED_ACCESS, fresh_record(), crate::controller::fakes::fixed_revision)
}

/// Spins until `done` holds or a generous deadline passes (job threads are real).
fn wait_until(mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "condition not reached in time");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn wait_idle(service: &JobService) {
    wait_until(|| service.snapshot().running.is_none());
}

#[test]
fn a_second_start_is_refused_naming_what_runs() {
    let service = service(waits_for_cancel);
    let first = service.start(JobKind::Download, pinned(FAKE)).expect("the slot is free");
    let refused = service.start(JobKind::Verify, pinned(OTHER)).expect_err("one job at a time");
    assert_eq!(refused, StartError::Busy { kind: JobKind::Download, name: first.target.display_name() });
    service.cancel();
    wait_idle(service);
    assert_eq!(service.finished_since(0).len(), 1, "the refused job never ran");
}

#[test]
fn an_empty_bundle_and_a_verify_of_the_main_repo_are_refused() {
    let service = service(ok_download);
    assert_eq!(service.start(JobKind::Download, pinned(&[])).map(|job| job.seq), Err(StartError::Empty));
    assert_eq!(service.start(JobKind::Verify, JobTarget::MainRepo(&ENTRY)).map(|job| job.seq), Err(StartError::Unsupported));
    assert!(service.snapshot().running.is_none());
}

#[test]
fn a_delete_is_refused_while_a_download_runs_and_ignores_cancel() {
    fn slow_delete(_specs: &[&'static ExternalModelSpec]) -> BundleDelete {
        std::thread::sleep(Duration::from_millis(50));
        BundleDelete { report: DeleteReport { removed: vec!["a.bin"], kept_shared: vec!["b.bin"] }, failure: None }
    }
    let bodies = JobBodies { delete_pinned: slow_delete, ..JobBodies::fake(jobs(waits_for_cancel), NO_ADOPTION.adopt, GRANTED_ACCESS) };
    let service = JobService::leaked(bodies);
    service.start(JobKind::Download, pinned(FAKE)).expect("the slot is free");
    assert!(matches!(service.start(JobKind::Delete, pinned(OTHER)), Err(StartError::Busy { kind: JobKind::Download, .. })));
    service.cancel();
    wait_idle(service);

    service.start(JobKind::Delete, pinned(OTHER)).expect("idle again");
    service.cancel();
    assert!(!service.snapshot().running.expect("still deleting").cancel_requested, "a delete is not cancellable");
    wait_idle(service);
    let finished = service.finished_since(1);
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].notice, None);
    assert_eq!(finished[0].delete_report, Some(DeleteReport { removed: vec!["a.bin"], kept_shared: vec!["b.bin"] }));
}

/// The bundle goes to the store in one call, and the typed failure reaches the viewer as text.
#[test]
fn a_bundle_delete_is_one_call_and_reports_what_it_did() {
    fn third_is_locked(specs: &[&'static ExternalModelSpec]) -> BundleDelete {
        assert_eq!(specs.iter().map(|spec| spec.id).collect::<Vec<_>>(), [FAKE_SPEC.id, THIRD_SPEC.id, OTHER_SPEC.id]);
        BundleDelete {
            report: DeleteReport { removed: vec![FAKE_SPEC.id], kept_shared: Vec::new() },
            failure: Some(DeleteError::InUse { path: "weights.bin".into(), source: std::io::Error::other("locked") }),
        }
    }
    let _locale = crate::english_locale_for_test();
    let bodies = JobBodies { delete_pinned: third_is_locked, ..JobBodies::fake(jobs(ok_download), NO_ADOPTION.adopt, GRANTED_ACCESS) };
    let service = JobService::leaked(bodies);
    service.start(JobKind::Delete, pinned(&[&FAKE_SPEC, &THIRD_SPEC, &OTHER_SPEC])).expect("the slot is free");
    wait_idle(service);
    let finished = service.finished_since(0);
    assert_eq!(finished[0].delete_report.as_ref().map(|report| report.removed.clone()), Some(vec![FAKE_SPEC.id]));
    let expected = delete_error_message(&DeleteError::InUse { path: "weights.bin".into(), source: std::io::Error::other("locked") });
    assert_eq!(finished[0].notice, Some(DownloadNotice::Failed(expected.clone())));
    assert!(expected.contains("weights.bin"), "{expected}");
    assert!(!expected.contains("locked"), "no English OS text: {expected}");
}

#[test]
fn a_panicking_body_frees_the_slot_and_reports_a_failed_finish() {
    fn panics(_spec: &'static ExternalModelSpec, _cancel: &AtomicBool, _progress: &mut dyn FnMut(&ExternalDownloadProgress)) -> Result<PathBuf, ExternalModelError> {
        panic!("deliberate test panic");
    }
    let service = service(panics);
    let mut watcher = viewer(service);
    service.start(JobKind::Download, pinned(FAKE)).expect("the slot is free");
    wait_idle(service);
    let finished = service.finished_since(0);
    assert_eq!(finished.len(), 1);
    assert!(matches!(finished[0].notice, Some(DownloadNotice::Failed(_))), "{:?}", finished[0].notice);
    // The service works on, and a viewer sees the failure on the bundle.
    watcher.poll();
    assert!(matches!(watcher.panel_snapshot(FAKE).notice, Some(DownloadNotice::Failed(_))));
    assert!(service.start(JobKind::Verify, pinned(FAKE)).is_ok());
    wait_idle(service);
}

#[test]
fn two_controllers_see_one_job_and_one_finish() {
    let service = service(waits_for_cancel);
    let mut starter = viewer(service);
    let mut watcher = viewer(service);
    watcher.request_status(&FAKE_SPEC);
    wait_until(|| {
        watcher.poll();
        !watcher.is_active()
    });
    starter.start_download(FAKE);
    wait_until(|| {
        watcher.poll();
        matches!(watcher.state_for(FAKE_SPEC.id), OcrModelDownloadState::Downloading(progress) if progress.total_done == 7)
    });
    assert_eq!(watcher.running_job(), Some(JobKind::Download));
    // A start from the second view changes nothing: one job.
    watcher.start_download(OTHER);
    assert_eq!(service.snapshot().running.expect("running").job.key, FAKE_SPEC.id);
    starter.cancel();
    wait_until(|| {
        starter.poll();
        watcher.poll();
        !starter.is_active() && !watcher.is_active()
    });
    for view in [&starter, &watcher] {
        assert_eq!(view.panel_snapshot(FAKE).notice, Some(DownloadNotice::Cancelled));
        assert_eq!(view.panel_snapshot(FAKE).state, OcrModelDownloadState::Missing);
    }
    assert_eq!(service.finished_since(0).len(), 1);
}

#[test]
fn a_dropped_starter_leaves_the_job_running_and_another_controller_cancels_it() {
    let service = service(waits_for_cancel);
    let mut starter = viewer(service);
    starter.start_download(FAKE);
    drop(starter);
    let running = service.snapshot().running.expect("the job outlives its starter");
    assert!(!running.cancel_requested);
    let mut later = viewer(service);
    wait_until(|| {
        later.poll();
        later.running_job() == Some(JobKind::Download)
    });
    later.cancel();
    wait_idle(service);
    later.poll();
    assert_eq!(later.panel_snapshot(FAKE).notice, Some(DownloadNotice::Cancelled));
}

/// The end of a job nobody watched still reaches the next screen; a refusal of another token
/// does not.
#[test]
fn a_later_controller_inherits_the_last_notice() {
    let service = service(crate::controller::fakes::hash_failure);
    service.start(JobKind::Download, pinned(FAKE)).expect("the slot is free");
    wait_idle(service);
    let later = viewer(service);
    assert!(matches!(later.panel_snapshot(FAKE).notice, Some(DownloadNotice::Failed(_))));

    let notice = DownloadNotice::Access { repo_id: "owner/gated", access: HfAccess::NoToken };
    service.lock().notices.insert("gated".to_owned(), (notice, 1));
    assert!(service.notices_for(2).contains_key(FAKE_SPEC.id));
    assert!(!service.notices_for(2).contains_key("gated"));
    assert!(service.notices_for(1).contains_key("gated"));
}

#[test]
fn the_finished_list_is_capped_and_read_by_seq() {
    let service = service(ok_download);
    for _job in 0..=FINISHED_CAP {
        service.start(JobKind::Download, pinned(FAKE)).expect("the slot is free");
        wait_idle(service);
    }
    let all = service.finished_since(0);
    assert_eq!(all.len(), FINISHED_CAP);
    let last = service.snapshot().last_finished_seq;
    assert_eq!(all.last().map(|job| job.seq), Some(last));
    assert!(service.finished_since(last).is_empty());
    assert_eq!(service.finished_since(last - 1).len(), 1);
}

/// The record is taken back when the slot is lost, so the adoption runs once the slot is free.
#[test]
fn an_adoption_that_finds_the_service_busy_is_deferred_and_not_recorded() {
    let service = JobService::leaked(JobBodies::fake(
        Jobs { status: missing_probe, download: waits_for_cancel, verify: intact_verify },
        ok_adopt,
        GRANTED_ACCESS,
    ));
    let record = fresh_record();
    let mut controller = OcrModelDownloadController::over_service(service, missing_probe, always_unmarked, GRANTED_ACCESS, record, crate::controller::fakes::fixed_revision);
    controller.request_bundle_status(FAKE);
    // A foreign job takes the slot before this view has polled once.
    service.start(JobKind::Download, pinned(OTHER)).expect("the slot is free");
    wait_until(|| {
        controller.poll();
        !matches!(controller.state_for(FAKE_SPEC.id), OcrModelDownloadState::Checking | OcrModelDownloadState::Unknown)
    });
    assert_eq!(controller.running_job(), Some(JobKind::Download));
    assert!(record.lock().expect("record").is_empty(), "not attempted while busy");
    service.cancel();
    wait_until(|| {
        controller.poll();
        controller.state_for(FAKE_SPEC.id) == OcrModelDownloadState::Installed
    });
    assert!(record.lock().expect("record").contains(FAKE_SPEC.id), "attempted once the slot was free");
}

/// A start that loses the race for the slot to adoption is told what runs, at once.
#[test]
fn a_user_start_while_an_unseen_adoption_runs_says_what_runs() {
    let service = JobService::leaked(JobBodies::fake(
        Jobs { status: missing_probe, download: ok_download, verify: verify_waits_for_cancel },
        crate::controller::fakes::adopt_waits_for_cancel,
        GRANTED_ACCESS,
    ));
    let mut controller = viewer(service);
    let adoption = service.start(JobKind::Adopt, pinned(OTHER)).expect("the slot is free");
    controller.start_download(FAKE);
    let expected = StartError::Busy { kind: JobKind::Adopt, name: adoption.target.display_name() }.user_message();
    assert_eq!(controller.panel_snapshot(FAKE).notice, Some(DownloadNotice::Failed(expected)));
    service.cancel();
    wait_idle(service);
}

static REVISION: AtomicU64 = AtomicU64::new(0);
static PROBES_INSTALLED: AtomicBool = AtomicBool::new(false);

fn test_revision() -> u64 {
    REVISION.load(Ordering::SeqCst)
}

fn flipping_probe(spec: &'static ExternalModelSpec) -> ms_sysprobe::ai_models::external::ExternalModelStatus {
    if PROBES_INSTALLED.load(Ordering::SeqCst) { installed_probe(spec) } else { missing_probe(spec) }
}

/// A move drops what the view knew; a screen that never calls `probe_unknown` gets it too.
#[test]
fn a_store_revision_move_reprobes_every_known_spec_without_a_checking_flicker() {
    let service = service(ok_download);
    let mut controller = OcrModelDownloadController::over_service(service, flipping_probe, never_unmarked, GRANTED_ACCESS, fresh_record(), test_revision);
    controller.request_status(&FAKE_SPEC);
    wait_until(|| {
        controller.poll();
        !controller.is_active()
    });
    assert_eq!(controller.state_for(FAKE_SPEC.id), OcrModelDownloadState::Missing);

    assert!(!controller.poll(), "nothing moved");
    PROBES_INSTALLED.store(true, Ordering::SeqCst);
    REVISION.fetch_add(1, Ordering::SeqCst);
    assert!(controller.poll(), "a move is a change");
    assert_eq!(controller.state_for(FAKE_SPEC.id), OcrModelDownloadState::Missing, "the old state stands until the answer");
    wait_until(|| {
        controller.poll();
        !controller.is_active()
    });
    assert_eq!(controller.state_for(FAKE_SPEC.id), OcrModelDownloadState::Installed);
    assert_eq!(controller.state_for(OTHER_SPEC.id), OcrModelDownloadState::Unknown, "only known specs are probed");
}

/// A delete of the shown bundle is no state of its own: the block names it, and probes go on.
#[test]
fn a_running_delete_blocks_the_bundle_without_owning_its_state() {
    fn slow_delete(_specs: &[&'static ExternalModelSpec]) -> BundleDelete {
        std::thread::sleep(Duration::from_millis(100));
        BundleDelete::default()
    }
    let bodies = JobBodies { delete_pinned: slow_delete, ..JobBodies::fake(jobs(ok_download), NO_ADOPTION.adopt, GRANTED_ACCESS) };
    let service = JobService::leaked(bodies);
    let mut controller = viewer(service);
    controller.request_status(&FAKE_SPEC);
    service.start(JobKind::Delete, pinned(FAKE)).expect("the slot is free");
    wait_until(|| {
        controller.poll();
        controller.running_job() == Some(JobKind::Delete)
    });
    let snapshot = controller.panel_snapshot(FAKE);
    assert_eq!(snapshot.other_download.expect("the delete blocks the button").kind, JobKind::Delete);
    wait_until(|| {
        controller.poll();
        !controller.is_active()
    });
    assert_eq!(controller.state_for(FAKE_SPEC.id), OcrModelDownloadState::Missing);
}

/// A main-repository transfer reports the unified shape, with totals over its files.
#[test]
fn a_main_repo_download_reports_unified_progress_and_a_cancel_notice() {
    fn two_files(_entry: &'static MainRepoEntry, cancel: &AtomicBool, progress: &mut dyn FnMut(&ModelDownloadEvent)) -> Result<(), ModelEnsureError> {
        for (file_index, file) in ["a/one.bin", "a/two.bin"].into_iter().enumerate() {
            progress(&ModelDownloadEvent { file: file.to_owned(), file_index, file_count: 2, phase: ModelDownloadPhase::Downloading, staged: 100, total: Some(100) });
        }
        while !cancel.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(2));
        }
        Err(ModelEnsureError::Cancelled)
    }
    let bodies = JobBodies { main_repo_download: two_files, ..JobBodies::fake(jobs(ok_download), NO_ADOPTION.adopt, GRANTED_ACCESS) };
    let service = JobService::leaked(bodies);
    let job = service.start(JobKind::Download, JobTarget::MainRepo(&ENTRY)).expect("the slot is free");
    assert_eq!(job.key, ENTRY.id);
    assert!(job.target.specs().is_empty());
    wait_until(|| service.snapshot().running.and_then(|running| running.progress).is_some_and(|progress| progress.file_index == 1));
    let progress = service.snapshot().running.and_then(|running| running.progress).expect("reported");
    assert_eq!((progress.total_done, progress.total_bytes, progress.file_total), (200, None, Some(100)));
    assert_eq!(progress.file_path, "a/two.bin");
    assert_eq!(progress.phase, JobPhase::Downloading);
    service.cancel();
    wait_idle(service);
    assert_eq!(service.finished_since(0)[0].notice, Some(DownloadNotice::Cancelled));
}

#[test]
fn a_main_repo_job_blocks_a_bundle_and_names_itself() {
    fn waits(_entry: &'static MainRepoEntry, cancel: &AtomicBool, _progress: &mut dyn FnMut(&ModelDownloadEvent)) -> Result<(), ModelEnsureError> {
        while !cancel.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(2));
        }
        Err(ModelEnsureError::Cancelled)
    }
    let bodies = JobBodies { main_repo_download: waits, ..JobBodies::fake(jobs(ok_download), NO_ADOPTION.adopt, GRANTED_ACCESS) };
    let service = JobService::leaked(bodies);
    let mut controller = viewer(service);
    service.start(JobKind::Download, JobTarget::MainRepo(&ENTRY)).expect("the slot is free");
    controller.poll();
    let other = controller.panel_snapshot(FAKE).other_download.expect("blocked");
    assert!(other.specs.is_empty());
    assert_eq!(other.name, ENTRY.id, "an entry no model lists falls back to its id");
    service.cancel();
    wait_idle(service);
}

#[test]
fn a_bundle_download_reports_finished_specs_while_it_runs_and_at_its_end() {
    let service = service(third_fails);
    service.start(JobKind::Download, pinned(&[&FAKE_SPEC, &THIRD_SPEC])).expect("the slot is free");
    wait_idle(service);
    let finished = service.finished_since(0);
    assert_eq!(finished[0].installed, [FAKE_SPEC.id]);
    assert!(matches!(finished[0].notice, Some(DownloadNotice::Failed(_))));
}

#[test]
fn a_verify_finish_carries_its_notice() {
    let service = JobService::leaked(JobBodies::fake(
        Jobs { status: installed_probe, download: complete_download, verify: crate::controller::fakes::damaged_verify },
        NO_ADOPTION.adopt,
        GRANTED_ACCESS,
    ));
    service.start(JobKind::Verify, pinned(FAKE)).expect("the slot is free");
    wait_idle(service);
    let finished = service.finished_since(0);
    assert_eq!(finished[0].notice, Some(DownloadNotice::VerifyRemoved { files: 1 }));
    assert_eq!(finished[0].invalidated, [FAKE_SPEC.id, OTHER_SPEC.id]);
}

#[test]
fn a_stale_cancel_cannot_stop_the_next_job() {
    let service = service(waits_for_cancel);
    let job = service.start(JobKind::Download, pinned(FAKE)).expect("the slot is free");
    service.cancel_job(job.seq.wrapping_add(1));
    assert!(!service.snapshot().running.expect("running").cancel_requested);
    service.cancel_job(job.seq);
    assert!(service.snapshot().running.is_none_or(|running| running.cancel_requested));
    wait_idle(service);
}

#[test]
fn revision_moved_says_so_once() {
    let mut seen = 3;
    assert!(!revision_moved_to(&mut seen, 3));
    assert!(revision_moved_to(&mut seen, 4));
    assert_eq!(seen, 4);
    assert!(!revision_moved_to(&mut seen, 4));
}

#[test]
fn the_token_of_a_job_is_the_fingerprint_of_the_reader() {
    let service = service(ok_download);
    let job = service.start(JobKind::Download, pinned(FAKE)).expect("the slot is free");
    assert_eq!(job.token, token_fingerprint(&no_token()));
    wait_idle(service);
}

/// Leftovers are removed by a delete job, its failure is a notice naming a file, and no other
/// kind runs on them.
#[test]
fn leftovers_are_a_delete_only_target() {
    fn half_fails(paths: &[PathBuf]) -> LeftoverRemoval {
        LeftoverRemoval { removed: vec![paths[0].clone()], failed: vec![(paths[1].clone(), std::io::Error::other("no"))] }
    }
    let _locale = crate::english_locale_for_test();
    let bodies = JobBodies { remove_leftovers: half_fails, ..JobBodies::fake(jobs(ok_download), NO_ADOPTION.adopt, GRANTED_ACCESS) };
    let service = JobService::leaked(bodies);
    let target = JobTarget::Leftovers(vec![PathBuf::from("/x/a.part"), PathBuf::from("/x/b.part")]);
    assert_eq!(service.start(JobKind::Download, target.clone()).map(|job| job.seq), Err(StartError::Unsupported));
    let job = service.start(JobKind::Delete, target).expect("the slot is free");
    assert!(job.target.specs().is_empty());
    wait_idle(service);
    let finished = service.finished_since(0);
    assert_eq!(finished.len(), 1);
    let Some(DownloadNotice::Failed(text)) = &finished[0].notice else { panic!("a failed removal leaves a notice: {:?}", finished[0].notice) };
    assert!(text.contains("b.part"), "{text}");
}

/// The delete failures the Settings pane shows say what the typed error means: a refused delete
/// also fits a model load in progress, and `InUse` also covers a permission refusal.
#[test]
fn delete_error_texts_fit_every_cause() {
    let _locale = crate::english_locale_for_test();
    let busy = delete_error_message(&DeleteError::Busy { id: "x" });
    assert!(busy.contains("load"), "{busy}");
    let in_use = delete_error_message(&DeleteError::InUse { path: PathBuf::from("/x/a.bin"), source: std::io::Error::other("no") });
    assert!(in_use.contains("not permitted") && in_use.contains("a.bin"), "{in_use}");
}

fn reline_entry() -> RelineCatalogEntry {
    RelineCatalogEntry { name: "4x_model".to_owned(), filename: "4x_model.tar.xz".to_owned(), url: Some("https://bucket.invalid/4x_model.tar.xz".to_owned()), source_page: None, size: Some(10) }
}

fn with_stores(mut bodies: JobBodies, reline: RelineDownloadJob, waifu2x: Waifu2xInstallJob) -> &'static JobService {
    bodies.reline_download = reline;
    bodies.waifu2x_install = waifu2x;
    JobService::leaked(bodies)
}

fn fake_bodies() -> JobBodies {
    JobBodies::fake(jobs(ok_download), NO_ADOPTION.adopt, GRANTED_ACCESS)
}

fn no_waifu2x(_cancel: &AtomicBool, _progress: &mut dyn FnMut(Waifu2xInstallProgress)) -> Result<(), Waifu2xInstallError> {
    Err(Waifu2xInstallError::Cancelled)
}

fn no_reline(_entry: &RelineCatalogEntry, _cancel: &AtomicBool, _progress: &mut dyn FnMut(&ModelDownloadEvent)) -> Result<PathBuf, RelineError> {
    Err(RelineError::Cancelled)
}

#[test]
fn a_reline_job_keeps_its_key_and_name_and_takes_no_verify() {
    let target = JobTarget::Reline(reline_entry());
    assert_eq!(target.key(), "reline:4x_model");
    assert_eq!(target.display_name(), "4x_model");
    assert!(target.specs().is_empty());
    let service = JobService::leaked(fake_bodies());
    for kind in [JobKind::Verify, JobKind::Adopt] {
        assert_eq!(service.start(kind, target.clone()).map(|job| job.seq), Err(StartError::Unsupported));
        assert_eq!(service.start(kind, JobTarget::Waifu2x).map(|job| job.seq), Err(StartError::Unsupported));
    }
}

#[test]
fn a_waiter_sees_a_reline_download_and_its_finish() {
    fn file(entry: &RelineCatalogEntry, _cancel: &AtomicBool, progress: &mut dyn FnMut(&ModelDownloadEvent)) -> Result<PathBuf, RelineError> {
        let event = ModelDownloadEvent { file: entry.filename.clone(), file_index: 0, file_count: 1, phase: ModelDownloadPhase::Downloading, staged: 4, total: Some(10) };
        progress(&event);
        // Long enough for one `WAIT_POLL` to read the report.
        std::thread::sleep(WAIT_POLL.saturating_mul(3));
        Ok(PathBuf::from("/m/4x_model.pth"))
    }
    let service = with_stores(fake_bodies(), file, no_waifu2x);
    let job = service.start(JobKind::Download, JobTarget::Reline(reline_entry())).expect("the slot is free");
    let mut seen = Vec::new();
    let finished = service.wait_for(job.seq, &mut |progress| seen.push((progress.file_done, progress.file_total))).expect("the finish is kept");
    assert_eq!(finished.key, "reline:4x_model");
    assert!(finished.notice.is_none());
    assert_eq!(seen.first(), Some(&(4, Some(10))));
    assert!(service.wait_for(job.seq.saturating_add(1), &mut |_progress| {}).is_none(), "a job that never ran answers at once");
}

#[test]
fn a_failed_reline_download_says_why_and_a_cancelled_one_is_only_cancelled() {
    fn too_large(entry: &RelineCatalogEntry, _cancel: &AtomicBool, _progress: &mut dyn FnMut(&ModelDownloadEvent)) -> Result<PathBuf, RelineError> {
        Err(RelineError::TooLarge { name: entry.name.clone(), bytes: 9 << 30, limit: 8 << 30 })
    }
    let _locale = crate::hold_locale_for_test();
    let service = with_stores(fake_bodies(), too_large, no_waifu2x);
    let job = service.start(JobKind::Download, JobTarget::Reline(reline_entry())).expect("the slot is free");
    let finished = service.wait_for(job.seq, &mut |_progress| {}).expect("the finish is kept");
    let expected = crate::display::reline_error_message(&RelineError::TooLarge { name: "4x_model".to_owned(), bytes: 9 << 30, limit: 8 << 30 });
    assert_eq!(finished.notice, Some(DownloadNotice::Failed(expected)));

    let service = with_stores(fake_bodies(), no_reline, no_waifu2x);
    let job = service.start(JobKind::Download, JobTarget::Reline(reline_entry())).expect("the slot is free");
    assert_eq!(service.wait_for(job.seq, &mut |_progress| {}).expect("kept").notice, Some(DownloadNotice::Cancelled));
}

#[test]
fn a_waifu2x_install_reports_its_steps_and_a_delete_leaves_a_report() {
    fn steps(_cancel: &AtomicBool, progress: &mut dyn FnMut(Waifu2xInstallProgress)) -> Result<(), Waifu2xInstallError> {
        progress(Waifu2xInstallProgress::Downloading { done: 5, total: 9 });
        std::thread::sleep(WAIT_POLL.saturating_mul(3));
        Ok(())
    }
    fn gone() -> Result<DeleteReport, DeleteError> {
        Ok(DeleteReport { removed: vec!["waifu2x"], ..DeleteReport::default() })
    }
    let mut bodies = fake_bodies();
    bodies.waifu2x_delete = gone;
    let service = with_stores(bodies, no_reline, steps);
    let job = service.start(JobKind::Download, JobTarget::Waifu2x).expect("the slot is free");
    assert_eq!(job.key, "waifu2x");
    let mut seen = Vec::new();
    let finished = service.wait_for(job.seq, &mut |progress| seen.push((progress.total_done, progress.total_bytes))).expect("kept");
    assert!(finished.notice.is_none());
    assert_eq!(seen.first(), Some(&(5, Some(9))));

    let job = service.start(JobKind::Delete, JobTarget::Waifu2x).expect("the slot is free");
    let finished = service.wait_for(job.seq, &mut |_progress| {}).expect("kept");
    assert_eq!(finished.delete_report.map(|report| report.removed), Some(vec!["waifu2x"]));
}

#[test]
fn a_waifu2x_step_maps_onto_one_progress_shape() {
    let download = JobProgress::from_waifu2x(Waifu2xInstallProgress::Downloading { done: 0, total: 0 });
    assert_eq!((download.phase, download.total_bytes), (JobPhase::Downloading, None), "no size announced yet");
    let unpack = JobProgress::from_waifu2x(Waifu2xInstallProgress::Extracting { done: 3, total: 4 });
    assert_eq!((unpack.phase, unpack.total_done, unpack.total_bytes), (JobPhase::Verifying, 3, Some(4)));
    let retry = JobProgress::from_waifu2x(Waifu2xInstallProgress::Retrying { attempt: 2, max_attempts: 5 });
    assert_eq!(retry.phase, JobPhase::Retrying { attempt: 2, max_attempts: 5, delay_secs: 0 });
}

#[test]
fn the_scan_roots_hold_the_model_folder_and_waifu2x() {
    assert_eq!(disk_scan_roots(), vec![config::models_dir(), config::waifu2x_dir()]);
}
