//! `rows_for` over hand-built disk facts: no `Ui`, no filesystem.

use super::super::scan::pinned_own_bytes;
use super::*;
use super::super::scan::{DiskFile, FileKey};
use ms_sysprobe::ai_models::easyocr::{EASYOCR_DETECTOR_FILE, EasyOcrScript, easyocr_spec};
use ms_sysprobe::ai_models::external::ExternalDiskFacts;
use ms_sysprobe::ai_models::external_catalog::{FLUX1_FILL_COMPONENTS, FLUX1_FILL_GGUF_Q8_0, FLUX2_KLEIN_9B_BASE, FLUX2_KLEIN_9B_TRANSFORMER_GGUF_Q8_0, all_specs};
use ms_sysprobe::ai_models::reline::{RelineCatalogEntry, RelineInstalled};
use serde_json::Value;
use std::sync::{Arc, MutexGuard, PoisonError};

fn english() -> MutexGuard<'static, ()> {
    let guard = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let tag = ms_i18n::LocaleTag::parse("en").unwrap_or_else(|err| panic!("the `en` tag parses: {err:?}"));
    ms_i18n::set_locale(&tag).unwrap_or_else(|err| panic!("the embedded catalog installs: {err:?}"));
    guard
}

/// A file at a fictional place.
fn file_at(path: &str, size: u64) -> DiskFile {
    DiskFile { key: FileKey::Path(path.to_owned()), size }
}

/// The facts a stat of `spec` would give with `published` of its files on disk.
fn pinned_facts(spec: &'static ExternalModelSpec, status: ExternalModelStatus, published: &[&'static str]) -> LeafFacts {
    let published: Vec<(&'static str, u64)> = spec.files.iter().filter(|file| published.contains(&file.path)).map(|file| (file.path, file.size)).collect();
    let files = published.iter().map(|(path, size)| file_at(&format!("{}/{path}", spec.dir), *size)).collect();
    let disk = ExternalDiskFacts { published, staged_bytes: 0, download_started: false };
    LeafFacts::Pinned { status, files, own_bytes: pinned_own_bytes(spec, &disk, &all_specs()), adoptable: false, disk, delete_leftovers: 0, reusable_bytes: 0 }
}

/// [`pinned_facts`] of a spec with every file on disk and no marker.
fn adoptable(spec: &'static ExternalModelSpec) -> (&'static str, LeafFacts) {
    let mut facts = pinned_facts(spec, ExternalModelStatus::Missing, &all_files(spec));
    if let LeafFacts::Pinned { adoptable, .. } = &mut facts {
        *adoptable = true;
    }
    (spec.id, facts)
}

fn all_files(spec: &'static ExternalModelSpec) -> Vec<&'static str> {
    spec.files.iter().map(|file| file.path).collect()
}

fn installed(spec: &'static ExternalModelSpec) -> (&'static str, LeafFacts) {
    (spec.id, pinned_facts(spec, ExternalModelStatus::Installed, &all_files(spec)))
}

fn store(facts: Vec<(&'static str, LeafFacts)>) -> StoreSnapshot {
    StoreSnapshot { leaves: facts.into_iter().collect(), ..StoreSnapshot::default() }
}

fn every_runtime(_runtime: ModelRuntime) -> bool {
    true
}

fn allowed() -> LocalAiAvailability {
    LocalAiAvailability { backend: Ok(()), native_onnx: Ok(()), sdcpp: Ok(()) }
}

fn rows_over(store: &StoreSnapshot) -> Vec<RowView> {
    rows_for(&RowContext { store, running: None, reline_catalog: &RelineCatalogState::NotRead, local_ai: &allowed(), runtime_exists: &every_runtime })
}

fn find_leaf<'a>(rows: &'a [RowView], id: &str) -> Option<&'a LeafRow> {
    rows.iter().find_map(|row| match row {
        RowView::Leaf(leaf) => (leaf.leaf_id == id).then_some(&**leaf),
        RowView::Group(group) => find_leaf(&group.children, id),
    })
}

fn leaf_of<'a>(rows: &'a [RowView], id: &str) -> &'a LeafRow {
    find_leaf(rows, id).unwrap_or_else(|| panic!("no row for {id}"))
}

fn find_group<'a>(rows: &'a [RowView], salt: &str) -> Option<&'a GroupRow> {
    rows.iter().find_map(|row| match row {
        RowView::Leaf(_) => None,
        RowView::Group(group) if group.salt == salt => Some(group),
        RowView::Group(group) => find_group(&group.children, salt),
    })
}

fn group_of<'a>(rows: &'a [RowView], salt: &str) -> &'a GroupRow {
    find_group(rows, salt).unwrap_or_else(|| panic!("no group {salt}"))
}

fn offer(row: &LeafRow) -> &DownloadOffer {
    row.download.as_ref().unwrap_or_else(|| panic!("{} offers no download", row.leaf_id))
}

fn target_ids(target: &JobTarget) -> Vec<&'static str> {
    target.specs().iter().map(|spec| spec.id).collect()
}

#[test]
fn a_leaf_needs_a_runtime_of_this_platform() {
    let _locale = english();
    let empty = StoreSnapshot::default();
    let native_only = |runtime| runtime == ModelRuntime::NativeOnnx;
    let rows = rows_for(&RowContext { store: &empty, running: None, reline_catalog: &RelineCatalogState::NotRead, local_ai: &allowed(), runtime_exists: &native_only });
    assert!(find_leaf(&rows, "manga_base_onnx").is_some(), "read by the native runtime");
    assert!(find_leaf(&rows, easyocr_spec(EasyOcrScript::ALL[0]).id).is_none());
    assert!(find_group(&rows, "easyocr").is_none(), "a model with nothing listed is left out");
    assert!(find_group(&rows, "inpaint").is_none(), "and so is a type");

    let nothing = |_runtime| false;
    assert!(rows_for(&RowContext { store: &empty, running: None, reline_catalog: &RelineCatalogState::NotRead, local_ai: &allowed(), runtime_exists: &nothing }).is_empty());
}

#[test]
fn the_reline_row_opens_on_a_catalog_and_keeps_the_disk_offline() {
    let _locale = english();
    let on_disk = StoreSnapshot { reline: vec![RelineInstalled { name: "mine".to_owned(), path: "/m/mine.pth".into(), bytes: 2048 }], reline_files: vec![file_at("/m/mine.pth", 2048)], ..StoreSnapshot::default() };
    let rows = rows_for(&RowContext { store: &on_disk, running: None, reline_catalog: &RelineCatalogState::Unavailable, local_ai: &allowed(), runtime_exists: &every_runtime });
    let group = group_of(&rows, "reline");
    assert!(group.reads_reline_catalog);
    assert_eq!(group.notes, [t!("settings.models.reline_catalog_unavailable_status")]);
    assert_eq!((group.downloaded, group.listed, group.bytes), (1, 1, 2048));
    let row = leaf_of(&rows, "reline.mine");
    assert_eq!(row.status, RowStatus::Installed);
    assert!(row.download.is_none() && row.verify.is_none());
    assert!(matches!(&row.delete, Some(JobTarget::Reline(entry)) if entry.filename == "mine.pth"));

    // Nothing anywhere: the row still exists, opening it is what reads the catalog.
    let empty = rows_over(&StoreSnapshot::default());
    let group = group_of(&empty, "reline");
    assert_eq!((group.listed, group.children.len()), (0, 0));
    assert!(group.reads_reline_catalog);
}

#[test]
fn a_reline_file_that_runs_code_carries_the_mark_and_its_download_says_so() {
    let _locale = english();
    let mut entries = vec![RelineCatalogEntry { filename: "4x_pt.pt".to_owned(), ..reline_entry("4x_pt", Some("https://bucket.invalid/4x_pt.pt"), Some(2048)) }];
    entries.push(reline_entry("4x_archive", Some("https://bucket.invalid/4x_archive.tar.xz"), Some(2048)));
    entries.push(reline_entry("4x_held", Some("https://bucket.invalid/4x_held.tar.xz"), Some(2048)));
    let catalog = RelineCatalogState::Ready(Arc::new(entries));
    let store = StoreSnapshot { reline: vec![RelineInstalled { name: "4x_held".to_owned(), path: "/m/4x_held.pt".into(), bytes: 2048 }], ..StoreSnapshot::default() };
    let rows = rows_for(&RowContext { store: &store, running: None, reline_catalog: &catalog, local_ai: &allowed(), runtime_exists: &every_runtime });
    let warning = t!("settings.models.reline_runs_code_tooltip");

    let plain = leaf_of(&rows, "reline.4x_pt");
    assert_eq!(plain.code_warning.as_deref(), Some(warning));
    let offer = plain.download.as_ref().unwrap_or_else(|| panic!("a download is offered"));
    assert!(offer.hover_text().is_some_and(|text| text.contains(warning)), "{:?}", offer.hover_text());

    let archive = leaf_of(&rows, "reline.4x_archive");
    assert_eq!(archive.code_warning, None, "its content is unknown before the download");
    assert!(!archive.download.as_ref().and_then(DownloadOffer::hover_text).is_some_and(|text| text.contains(warning)));

    assert_eq!(leaf_of(&rows, "reline.4x_held").code_warning.as_deref(), Some(warning), "the unpacked file decides");
}

fn reline_entry(name: &str, url: Option<&str>, size: Option<u64>) -> RelineCatalogEntry {
    RelineCatalogEntry { name: name.to_owned(), filename: format!("{name}.tar.xz"), url: url.map(str::to_owned), source_page: None, size }
}

#[test]
fn a_catalog_model_offers_its_download_at_the_catalogs_size() {
    let _locale = english();
    let catalog = RelineCatalogState::Ready(Arc::new(vec![reline_entry("4x_a", Some("https://bucket.invalid/4x_a.tar.xz"), Some(2048)), reline_entry("4x_b", None, None), reline_entry("4x_c", Some("https://bucket.invalid/4x_c.tar.xz"), None)]));
    let empty = StoreSnapshot::default();
    let rows = rows_for(&RowContext { store: &empty, running: None, reline_catalog: &catalog, local_ai: &allowed(), runtime_exists: &every_runtime });
    assert!(group_of(&rows, "reline").notes.is_empty());

    let row = leaf_of(&rows, "reline.4x_a");
    assert_eq!(row.status, RowStatus::Missing);
    assert_eq!(row.size, format_bytes(2048));
    assert_eq!(offer(row).caption, t!("settings.models.download_button"));
    assert!(offer(row).hover_text().unwrap_or_default().contains(&format_bytes(2048)));
    assert!(matches!(&offer(row).target, JobTarget::Reline(entry) if entry.name == "4x_a"));
    assert!(row.delete.is_none());

    let manual = leaf_of(&rows, "reline.4x_b");
    assert_eq!(manual.size, t!("settings.models.reline_manual_label"));
    assert!(manual.download.is_none(), "there is no file to fetch");

    let unsized_row = leaf_of(&rows, "reline.4x_c");
    assert_eq!(unsized_row.size, t!("settings.models.size_unknown_label"));
    assert_eq!(offer(unsized_row).caption, t!("settings.models.download_button"));
    assert_eq!(offer(unsized_row).hover_text(), None);
}

#[test]
fn a_running_reline_job_owns_its_row_alone() {
    let _locale = english();
    let catalog = RelineCatalogState::Ready(Arc::new(vec![reline_entry("4x_a", Some("https://bucket.invalid/a"), Some(1)), reline_entry("4x_b", Some("https://bucket.invalid/b"), Some(1))]));
    let running = RunningRef { seq: 1, key: "reline:4x_a".to_owned(), kind: JobKind::Download, name: "4x_a".to_owned(), target_ids: Vec::new(), done_ids: Vec::new(), progress: None, cancel_requested: false };
    let empty = StoreSnapshot::default();
    let rows = rows_for(&RowContext { store: &empty, running: Some(&running), reline_catalog: &catalog, local_ai: &allowed(), runtime_exists: &every_runtime });
    assert!(matches!(leaf_of(&rows, "reline.4x_a").status, RowStatus::Running(..)));
    assert!(leaf_of(&rows, "reline.4x_a").download.is_none());
    assert!(leaf_of(&rows, "reline.4x_b").download.is_some());
}

#[test]
fn no_ai_closes_a_reline_download() {
    let _locale = english();
    let off = LocalAiAvailability::resolve(true, Ok(()), Ok(()), Ok(()));
    let catalog = RelineCatalogState::Ready(Arc::new(vec![reline_entry("4x_a", Some("https://bucket.invalid/a"), Some(1))]));
    let empty = StoreSnapshot::default();
    let rows = rows_for(&RowContext { store: &empty, running: None, reline_catalog: &catalog, local_ai: &off, runtime_exists: &every_runtime });
    assert!(offer(leaf_of(&rows, "reline.4x_a")).disabled_reason.is_some());
}

#[test]
fn the_waifu2x_row_follows_its_probe() {
    let _locale = english();
    let package_size = waifu2x::package().map(|package| package.size).ok();
    let with = |available, bytes| store(vec![("waifu2x", LeafFacts::Waifu2x { available, bytes, legacy: false })]);
    let rows = rows_over(&with(false, 0));
    let row = leaf_of(&rows, "waifu2x");
    assert_eq!(row.status, RowStatus::Missing);
    assert!(row.delete.is_none() && row.verify.is_none());
    match package_size {
        Some(size) => {
            assert_eq!(row.size, format_bytes(size));
            assert_eq!(offer(row).caption, t!("settings.models.download_button"));
            assert!(offer(row).hover_text().unwrap_or_default().contains(&format_bytes(size)));
            assert!(matches!(offer(row).target, JobTarget::Waifu2x));
            assert!(offer(row).disabled_reason.is_none());
        }
        None => assert!(row.download.is_none(), "no package on this platform"),
    }

    let installed_rows = rows_over(&with(true, 4096));
    let row = leaf_of(&installed_rows, "waifu2x");
    assert_eq!(row.status, RowStatus::Installed);
    assert!(matches!(row.delete, Some(JobTarget::Waifu2x)) && row.download.is_none());

    let unfinished = rows_over(&with(false, 10));
    assert_eq!(leaf_of(&unfinished, "waifu2x").status, RowStatus::Partial);
}

/// The layout of older builds is no unfinished install: nothing reads it, an update replaces it,
/// and a delete would not reach it.
#[test]
fn a_legacy_waifu2x_tree_reads_as_such_and_only_offers_the_update() {
    let _locale = english();
    let facts = store(vec![("waifu2x", LeafFacts::Waifu2x { available: false, bytes: 150, legacy: true })]);
    let rows = rows_over(&facts);
    let row = leaf_of(&rows, "waifu2x");
    assert_eq!(row.status, RowStatus::Legacy);
    assert!(row.delete.is_none() && row.verify.is_none() && row.adopt.is_none());
    if waifu2x::package().is_ok() {
        assert_eq!(offer(row).caption, t!("settings.models.update_button"));
    }
    assert_eq!(group_of(&rows, "other").downloaded, 0, "not usable, so not downloaded");
    assert_eq!(group_of(&rows, "other").bytes, 150, "its files still take the space");

    let new_install = store(vec![("waifu2x", LeafFacts::Waifu2x { available: true, bytes: 150, legacy: true })]);
    assert_eq!(leaf_of(&rows_over(&new_install), "waifu2x").status, RowStatus::Installed, "a working generation wins");
}

#[test]
fn the_waifu2x_row_needs_its_runtime_and_ignores_no_ai() {
    let _locale = english();
    let empty = StoreSnapshot::default();
    let others = |runtime| runtime != ModelRuntime::Waifu2xNcnn;
    let rows = rows_for(&RowContext { store: &empty, running: None, reline_catalog: &RelineCatalogState::NotRead, local_ai: &allowed(), runtime_exists: &others });
    assert!(find_leaf(&rows, "waifu2x").is_none());

    let off = LocalAiAvailability::resolve(true, Ok(()), Ok(()), Ok(()));
    let rows = rows_for(&RowContext { store: &empty, running: None, reline_catalog: &RelineCatalogState::NotRead, local_ai: &off, runtime_exists: &every_runtime });
    if let Some(download) = &leaf_of(&rows, "waifu2x").download {
        assert!(download.disabled_reason.is_none());
    }
}

#[test]
fn a_when_present_leaf_exists_only_on_disk_and_can_only_be_removed() {
    let _locale = english();
    assert!(find_leaf(&rows_over(&StoreSnapshot::default()), "lama_1anime_manga_big").is_none());

    let on_disk = store(vec![("lama_1anime_manga_big", LeafFacts::MainRepo { status: MainRepoStatus::Partial { bytes_on_disk: 10, files_present: 1 } })]);
    let rows = rows_over(&on_disk);
    let row = leaf_of(&rows, "lama_1anime_manga_big");
    assert_eq!(row.status, RowStatus::Partial);
    assert!(row.download.is_none(), "nothing offers it any more");
    assert!(row.delete.is_some());
}

#[test]
fn no_ai_closes_download_with_its_reason_and_never_delete() {
    let _locale = english();
    let off = LocalAiAvailability::resolve(true, Ok(()), Ok(()), Ok(()));
    let facts = store(vec![installed(&FLUX2_KLEIN_9B_BASE)]);
    let rows = rows_for(&RowContext { store: &facts, running: None, reline_catalog: &RelineCatalogState::NotRead, local_ai: &off, runtime_exists: &every_runtime });

    let reason = offer(leaf_of(&rows, "flux2_klein_9b_text_encoder_config")).disabled_reason.clone();
    assert!(reason.is_some_and(|text| !text.is_empty()));
    assert!(leaf_of(&rows, FLUX2_KLEIN_9B_BASE.id).delete.is_some());
    assert!(leaf_of(&rows, FLUX2_KLEIN_9B_BASE.id).verify.is_some(), "a verify is no download");

    let open = rows_over(&facts);
    assert!(offer(leaf_of(&open, "flux2_klein_9b_text_encoder_config")).disabled_reason.is_none());
}

/// One runtime left is enough: a leaf read by the native runtime and the backend stays offered
/// where only the backend is off.
#[test]
fn a_download_stays_open_while_one_runtime_may_run() {
    let _locale = english();
    let off = LocalAiAvailability::resolve(true, Ok(()), Ok(()), Ok(()));
    let one_left = LocalAiAvailability { native_onnx: Ok(()), ..off };
    let empty = StoreSnapshot::default();
    let rows = rows_for(&RowContext { store: &empty, running: None, reline_catalog: &RelineCatalogState::NotRead, local_ai: &one_left, runtime_exists: &every_runtime });
    assert!(offer(leaf_of(&rows, "manga_base_onnx")).disabled_reason.is_none());
    assert!(offer(leaf_of(&rows, "aot")).disabled_reason.is_some(), "the backend alone reads this one");
}

#[test]
fn a_pinned_download_takes_its_unmet_pinned_dependencies() {
    let _locale = english();
    let spec = &FLUX2_KLEIN_9B_TRANSFORMER_GGUF_Q8_0;
    let rows = rows_over(&StoreSnapshot::default());
    let download = offer(leaf_of(&rows, spec.id));
    assert_eq!(target_ids(&download.target), vec![FLUX2_KLEIN_9B_BASE.id, spec.id], "the base first");
    let tooltip = download.tooltip.clone().unwrap_or_default();
    assert!(tooltip.contains(&external_model_display_name(&FLUX2_KLEIN_9B_BASE)), "{tooltip}");
    assert_eq!(download.caption, t!("settings.models.download_button"), "the size is a column");
    let transfer = format_bytes(FLUX2_KLEIN_9B_BASE.total_bytes().saturating_add(spec.total_bytes()));
    assert!(download.hover_text().unwrap_or_default().contains(&transfer), "the base counts in what is transferred");

    let rows = rows_over(&store(vec![installed(&FLUX2_KLEIN_9B_BASE)]));
    let download = offer(leaf_of(&rows, spec.id));
    assert_eq!(target_ids(&download.target), vec![spec.id], "a met dependency is not fetched");
    assert_eq!(download.tooltip, None);
}

#[test]
fn a_dependency_chain_is_followed_once_each() {
    let _locale = english();
    let rows = rows_over(&StoreSnapshot::default());
    let ids = target_ids(&offer(leaf_of(&rows, "flux2_klein_9b_text_encoder_bf16")).target);
    assert_eq!(ids.iter().filter(|id| **id == FLUX2_KLEIN_9B_BASE.id).count(), 1, "{ids:?}");
    assert_eq!(ids.last(), Some(&"flux2_klein_9b_text_encoder_bf16"));
    assert!(ids.contains(&"flux2_klein_9b_text_encoder_config"));
}

/// The main repository's `requires` are the ensure's business; a logical dependency is named.
#[test]
fn a_main_repo_download_only_names_what_it_also_needs() {
    let _locale = english();
    let rows = rows_over(&StoreSnapshot::default());
    let download = offer(leaf_of(&rows, "manga_base_onnx"));
    assert!(matches!(download.target, JobTarget::MainRepo(entry) if entry.id == "manga_base_onnx"));
    assert!(download.tooltip.clone().unwrap_or_default().contains("MangaOCR 2025"));
}

#[test]
fn delete_warns_about_what_depends_on_it_and_never_blocks() {
    let _locale = english();
    let quant = &FLUX2_KLEIN_9B_TRANSFORMER_GGUF_Q8_0;
    let alone = rows_over(&store(vec![installed(&FLUX2_KLEIN_9B_BASE)]));
    assert_eq!(leaf_of(&alone, FLUX2_KLEIN_9B_BASE.id).delete_warning, None, "nothing on disk needs it");

    let both = rows_over(&store(vec![installed(&FLUX2_KLEIN_9B_BASE), installed(quant)]));
    let base = leaf_of(&both, FLUX2_KLEIN_9B_BASE.id);
    assert!(base.delete_warning.clone().unwrap_or_default().contains(&external_model_display_name(quant)));
    assert!(base.delete.is_some());
}

#[test]
fn a_models_notes_reach_the_row_and_the_delete_warning() {
    let _locale = english();
    let spec = easyocr_spec(EasyOcrScript::ALL[0]);
    let rows = rows_over(&store(vec![installed(spec)]));
    let note = ms_i18n::resolve_key("settings.models.note.easyocr_shared_detector");
    assert_eq!(group_of(&rows, "easyocr").notes, vec![note]);
    assert_eq!(leaf_of(&rows, spec.id).delete_warning.as_deref(), Some(note));
}

/// The trap: the catalog says `Partial` for a never-installed script as soon as a sibling's
/// detector is on disk.
#[test]
fn a_script_that_only_sees_the_shared_detector_is_not_downloaded() {
    let _locale = english();
    let first = easyocr_spec(EasyOcrScript::ALL[0]);
    let second = easyocr_spec(EasyOcrScript::ALL[1]);
    let third = easyocr_spec(EasyOcrScript::ALL[2]);
    let detector = first.files.iter().find(|file| file.path == EASYOCR_DETECTOR_FILE).unwrap_or_else(|| panic!("no detector file"));
    let foreign = ExternalModelStatus::Partial { bytes_present: detector.download_size() };
    let facts = store(vec![
        installed(first),
        (second.id, pinned_facts(second, foreign, &[EASYOCR_DETECTOR_FILE])),
        (third.id, pinned_facts(third, foreign, &[EASYOCR_DETECTOR_FILE])),
    ]);
    let rows = rows_over(&facts);
    let row = leaf_of(&rows, second.id);
    assert_eq!(row.status, RowStatus::Missing);
    assert!(row.delete.is_none(), "a delete would have nothing of its own to take");
    let rest = format_bytes(second.total_bytes().saturating_sub(detector.download_size()));
    assert!(offer(row).hover_text().unwrap_or_default().contains(&rest), "only the rest is transferred");

    let group = group_of(&rows, "easyocr");
    assert_eq!((group.downloaded, group.listed), (1, 14));
    let first_bytes: u64 = first.files.iter().map(|file| file.size).sum();
    assert_eq!(group.bytes, first_bytes, "the detector counts once, however many scripts see it");
    assert_eq!(group_of(&rows, "text_recognition").bytes, first_bytes);
}

/// What a catalog twin on disk provides stays out of the offer, down to nothing.
#[test]
fn a_twin_on_disk_leaves_its_bytes_out_of_the_offer() {
    let _locale = english();
    let spec = &FLUX2_KLEIN_9B_BASE;
    let offered = |reusable: u64| {
        let mut facts = pinned_facts(spec, ExternalModelStatus::Missing, &[]);
        if let LeafFacts::Pinned { reusable_bytes, .. } = &mut facts {
            *reusable_bytes = reusable;
        }
        let rows = rows_over(&store(vec![(spec.id, facts)]));
        offer(leaf_of(&rows, spec.id)).hover_text().unwrap_or_default()
    };
    let saved = spec.total_bytes() / 2;
    assert!(offered(0).contains(&format_bytes(spec.total_bytes())));
    assert!(offered(saved).contains(&format_bytes(spec.total_bytes() - saved)));
    let nothing_travels = t!("settings.models.download_repair_tooltip").to_string();
    assert!(offered(spec.total_bytes() + 1).contains(&nothing_travels), "floor 0");
}

/// A download of this script that really started stays `Partial` however little it staged.
#[test]
fn a_started_download_of_a_script_stays_partial() {
    let _locale = english();
    let second = easyocr_spec(EasyOcrScript::ALL[1]);
    let detector = second.files.iter().find(|file| file.path == EASYOCR_DETECTOR_FILE).unwrap_or_else(|| panic!("no detector file"));
    let mut facts = pinned_facts(second, ExternalModelStatus::Partial { bytes_present: detector.download_size() }, &[EASYOCR_DETECTOR_FILE]);
    if let LeafFacts::Pinned { disk, .. } = &mut facts {
        disk.download_started = true;
    }
    let rows = rows_over(&store(vec![(second.id, facts)]));
    let row = leaf_of(&rows, second.id);
    assert_eq!(row.status, RowStatus::Partial);
    assert!(row.delete.is_some());
}

/// Files without a marker read `Missing` in the catalog: the row says what they are and offers the
/// explicit adoption, next to the download that repairs a file a mismatch names, and a delete.
#[test]
fn files_without_a_marker_are_unverified_and_not_downloaded() {
    let _locale = english();
    let spec = &FLUX1_FILL_COMPONENTS;
    let rows = rows_over(&store(vec![adoptable(spec)]));
    let row = leaf_of(&rows, spec.id);
    assert_eq!(row.status, RowStatus::Unverified);
    assert_eq!(row.adopt.as_ref().map(target_ids), Some(vec![spec.id]));
    assert!(row.verify.is_none() && row.delete.is_some());
    assert_eq!(offer(row).caption, t!("settings.models.resume_button"));
    assert_eq!(offer(row).hover_text().as_deref(), Some(t!("settings.models.download_repair_tooltip")));

    let group = group_of(&rows, "flux1_fill");
    assert_eq!(group.downloaded, 0, "unverified files are not a download");
    assert_eq!(group.bytes, spec.files.iter().map(|file| file.size).sum::<u64>(), "but they take the space");
    assert!(group.adopt_all.is_empty(), "one variant keeps its own button");
}

/// A tombstoned spec is never adoptable, whatever is still there: the probe says so.
#[test]
fn what_a_delete_left_has_no_adoption() {
    let _locale = english();
    let spec = &FLUX1_FILL_COMPONENTS;
    let rows = rows_over(&store(vec![(spec.id, pinned_facts(spec, ExternalModelStatus::Missing, &all_files(spec)))]));
    let row = leaf_of(&rows, spec.id);
    assert_eq!(row.status, RowStatus::Partial);
    assert!(row.adopt.is_none());
    assert!(row.delete.is_some());
    assert_eq!(offer(row).caption, t!("settings.models.resume_button"));
}

#[test]
fn several_unverified_variants_are_one_adoption_below_a_model_and_none_on_a_type() {
    let _locale = english();
    let rows = rows_over(&store(vec![adoptable(&FLUX1_FILL_COMPONENTS), adoptable(&FLUX1_FILL_GGUF_Q8_0)]));
    let ids: Vec<&str> = group_of(&rows, "flux1_fill").adopt_all.iter().map(|spec| spec.id).collect();
    assert_eq!(ids, vec![FLUX1_FILL_COMPONENTS.id, FLUX1_FILL_GGUF_Q8_0.id]);
    assert!(group_of(&rows, "inpaint").adopt_all.is_empty());
}

#[test]
fn a_running_adoption_takes_the_button_and_no_bundle_is_left() {
    let _locale = english();
    let running = RunningRef { key: String::new(), seq: 1, kind: JobKind::Adopt, name: "x".to_owned(), target_ids: vec![FLUX1_FILL_COMPONENTS.id], done_ids: Vec::new(), progress: None, cancel_requested: false };
    let facts = store(vec![adoptable(&FLUX1_FILL_COMPONENTS), adoptable(&FLUX1_FILL_GGUF_Q8_0)]);
    let rows = rows_for(&RowContext { store: &facts, running: Some(&running), reline_catalog: &RelineCatalogState::NotRead, local_ai: &allowed(), runtime_exists: &every_runtime });
    assert!(matches!(leaf_of(&rows, FLUX1_FILL_COMPONENTS.id).status, RowStatus::Running(..)));
    assert!(leaf_of(&rows, FLUX1_FILL_COMPONENTS.id).adopt.is_none());
    assert!(group_of(&rows, "flux1_fill").adopt_all.is_empty());
}

/// A file two rows reach through links counts once on the row above both.
#[test]
fn one_physical_file_counts_once_in_every_total() {
    let _locale = english();
    let mut first = pinned_facts(&FLUX1_FILL_COMPONENTS, ExternalModelStatus::Installed, &[]);
    let mut second = pinned_facts(&FLUX1_FILL_GGUF_Q8_0, ExternalModelStatus::Installed, &[]);
    for facts in [&mut first, &mut second] {
        if let LeafFacts::Pinned { files, .. } = facts {
            files.push(file_at("/models/the_one_file.bin", 1000));
        }
    }
    let rows = rows_over(&store(vec![(FLUX1_FILL_COMPONENTS.id, first), (FLUX1_FILL_GGUF_Q8_0.id, second)]));
    assert_eq!(group_of(&rows, "flux1_fill").bytes, 1000);
    assert_eq!(group_of(&rows, "inpaint").bytes, 1000);
}

/// Everything the columns show, and the name that leaves the parents' words to the parents.
#[test]
fn a_variant_row_carries_its_columns_and_a_short_name() {
    let _locale = english();
    let rows = rows_over(&StoreSnapshot::default());
    let row = leaf_of(&rows, FLUX2_KLEIN_9B_TRANSFORMER_GGUF_Q8_0.id);
    assert_eq!(row.name, "GGUF Q8_0");
    assert_eq!(row.full_name, external_model_display_name(&FLUX2_KLEIN_9B_TRANSFORMER_GGUF_Q8_0));
    assert_eq!(row.size, format_bytes(FLUX2_KLEIN_9B_TRANSFORMER_GGUF_Q8_0.total_bytes()));
    assert!(row.runtimes.contains(t!("settings.models.runtime.sdcpp")));
    assert_eq!(offer(row).caption, t!("settings.models.download_button"));
    assert_eq!(leaf_of(&rows, "lama_best").name, "best");
    assert_eq!(leaf_of(&rows, "paddle_rec_korean").name, t!("settings.models.short.paddle_korean"));
}

/// Short names lean on their parents, so they must tell the siblings apart.
#[test]
fn short_names_are_distinct_among_siblings() {
    fn check(rows: &[RowView]) {
        let mut seen = HashSet::new();
        for row in rows {
            match row {
                RowView::Leaf(leaf) => assert!(seen.insert(leaf.name.clone()), "{} repeats", leaf.name),
                RowView::Group(group) => check(&group.children),
            }
        }
    }
    let _locale = english();
    let on_disk = all_leaves().filter_map(|leaf_entry| pinned_spec(leaf_entry).map(installed)).collect();
    check(&rows_over(&store(on_disk)));
}

/// A verify that left files names the Resume button the row then offers, one that took everything
/// the Download button.
#[test]
fn a_notice_names_the_button_the_row_offers() {
    let _locale = english();
    assert_eq!(repair_caption(Some(&DownloadNotice::VerifyRemoved { files: 1 }), 3), t!("settings.models.resume_button"));
    assert_eq!(repair_caption(Some(&DownloadNotice::VerifyRemoved { files: 3 }), 3), t!("settings.models.download_button"));
    assert_eq!(repair_caption(Some(&DownloadNotice::AdoptCancelled), 3), t!("settings.models.resume_button"));
}

#[test]
fn a_hidden_requirement_counts_with_its_rows_and_a_listed_one_on_its_own_row() {
    let _locale = english();
    let mut facts = store(vec![
        ("lama_best", LeafFacts::MainRepo { status: MainRepoStatus::Present }),
        ("lama_large_512px", LeafFacts::MainRepo { status: MainRepoStatus::Present }),
        ("paddle_detector", LeafFacts::MainRepo { status: MainRepoStatus::Present }),
    ]);
    facts.entry_files = [("lama_best", 100), ("lama_large_512px", 10), ("lama_v2_config", 1), ("paddle_detector", 50)].into_iter().map(|(id, size)| (id, vec![file_at(id, size)])).collect();
    let rows = rows_over(&facts);
    assert_eq!(group_of(&rows, "lama").bytes, 111, "the hidden config counts once");
    assert_eq!(group_of(&rows, "paddle_ocr.recognizers").bytes, 0, "the detector has its own row");
    assert_eq!(group_of(&rows, "paddle_ocr.detector").bytes, 50);
    assert_eq!(group_of(&rows, "paddle_ocr").bytes, 50);
}

#[test]
fn a_running_job_replaces_the_buttons_of_its_leaves_only() {
    let _locale = english();
    let quant = &FLUX2_KLEIN_9B_TRANSFORMER_GGUF_Q8_0;
    let running = RunningRef {
        key: String::new(),
        seq: 1,
        kind: JobKind::Download,
        name: "x".to_owned(),
        target_ids: vec![FLUX2_KLEIN_9B_BASE.id, quant.id],
        done_ids: vec![FLUX2_KLEIN_9B_BASE.id],
        progress: None,
        cancel_requested: false,
    };
    let empty = StoreSnapshot::default();
    let rows = rows_for(&RowContext { store: &empty, running: Some(&running), reline_catalog: &RelineCatalogState::NotRead, local_ai: &allowed(), runtime_exists: &every_runtime });

    assert_eq!(leaf_of(&rows, FLUX2_KLEIN_9B_BASE.id).status, RowStatus::Installed, "done before the next scan");
    let row = leaf_of(&rows, quant.id);
    assert!(matches!(row.status, RowStatus::Running(None, _)));
    assert!(row.download.is_none() && row.delete.is_none() && row.verify.is_none());
    assert!(leaf_of(&rows, "aot").download.is_some(), "a second click there gets the service's refusal");
}

#[test]
fn a_one_variant_model_is_one_row_and_a_gated_model_is_a_group_with_one_token_row() {
    let _locale = english();
    let rows = rows_over(&StoreSnapshot::default());
    assert!(find_group(&rows, "aot").is_none());
    assert_eq!(leaf_of(&rows, "aot").name, "AOT");
    assert_eq!(leaf_of(&rows, "waifu2x").name, "waifu2x");
    assert!(group_of(&rows, "inpaint").default_open, "types start open");
    assert!(!group_of(&rows, "lama").default_open, "models start closed");

    let group = group_of(&rows, "flux2_klein_9b");
    assert_eq!(group.gated_repos.iter().filter(|repo| Some(**repo) == FLUX2_KLEIN_9B_BASE.gated_repo()).count(), 1, "{:?}", group.gated_repos);
    assert!(group_of(&rows, "easyocr").gated_repos.is_empty());
}

#[test]
fn a_gated_model_with_everything_installed_needs_no_token_row() {
    let _locale = english();
    let specs = all_specs();
    let facts = store(specs.iter().map(|spec| installed(spec)).collect());
    let rows = rows_over(&facts);
    assert!(group_of(&rows, "flux2_klein_9b").gated_repos.is_empty());
}

/// The one row named by its task, not a product: localized, and its checkpoints take their code.
#[test]
fn the_watermark_row_is_localized_and_a_checkpoint_takes_its_code() {
    let _locale = english();
    let rows = rows_over(&StoreSnapshot::default());
    let group = group_of(&rows, "watermark_removal");
    assert_eq!(group.title, t!("translation.ocr_model.watermark_removal_model_name"));
    assert_eq!(group.listed, 6);
    let weights = group.children.iter().find_map(|row| match row {
        RowView::Leaf(leaf) if leaf.leaf_id.ends_with("_weights") => Some(leaf),
        RowView::Leaf(_) | RowView::Group(_) => None,
    });
    let weights = weights.unwrap_or_else(|| panic!("no weights leaf"));
    assert_eq!(target_ids(&offer(weights).target).len(), 2, "the code first, then the checkpoint");
}

#[test]
fn a_size_is_exact_when_pinned_and_labelled_when_it_is_not() {
    let _locale = english();
    let rows = rows_over(&StoreSnapshot::default());
    assert_eq!(leaf_of(&rows, FLUX2_KLEIN_9B_BASE.id).size, format_bytes(FLUX2_KLEIN_9B_BASE.total_bytes()));
    let main_repo = leaf_of(&rows, "aot").size.clone();
    assert!(main_repo.starts_with('~') || main_repo == t!("settings.models.size_unknown_label"), "{main_repo}");
}

#[test]
fn a_delete_failure_reads_as_itself_and_success_says_what_stayed() {
    let _locale = english();
    let no_button = || panic!("this notice names no button");
    let failed = DownloadNotice::Failed("the text".to_owned());
    let message = outcome_message(JobKind::Delete, Some(&failed), 0, "X", &no_button).unwrap_or_else(|| panic!("a failure leaves a line"));
    assert!(message.is_error);
    assert_eq!(message.text, "X: the text");
    assert_eq!(outcome_message(JobKind::Download, None, 0, "X", &no_button), None);
    let kept = outcome_message(JobKind::Delete, None, 1, "X", &no_button).unwrap_or_else(|| panic!("a delete always reports"));
    assert!(!kept.is_error);
    assert!(kept.text.contains('1'), "{}", kept.text);
}

/// Every catalog key the registry names resolves in the reference catalog and in `ru`.
#[test]
fn every_key_the_registry_names_resolves() {
    for (tag, source) in ms_i18n::embedded_locales().iter().filter(|(tag, _)| matches!(*tag, "en" | "ru")) {
        let catalog: Value = serde_json::from_str(source).unwrap_or_else(|err| panic!("locale `{tag}`: {err}"));
        for model in all_models() {
            let parts = model.parts.iter().filter_map(|part| part.name_key);
            for key in parts.chain(model.model_deps.iter().copied()) {
                assert!(catalog.get(key).and_then(Value::as_str).is_some_and(|text| !text.trim().is_empty()), "locale `{tag}` lacks `{key}`");
            }
        }
    }
}
