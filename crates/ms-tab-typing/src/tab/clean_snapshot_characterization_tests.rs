/*
File: tab/clean_snapshot_characterization_tests.rs

Purpose:
Characterization tests that PIN the typing export's клин snapshot (`load_clean_overlay_snapshot_for_export`
and `prepare_export_clean_overlay_snapshots`) at the tab's seam: which image a job receives and the
exact user-facing error text. Written against the pre-move code, before the snapshot rule moved
into `ms_models::clean_assign::page_clean_snapshot`; every assertion must stay unchanged after it.

Covered:
- the model's in-memory overlay is handed out as the SAME `Arc` and the disk is not consulted;
- `None` model and a poisoned model lock both fall back to the disk file;
- a size-mismatched клин exports nothing (`Ok(None)`);
- a read failure, a decode failure and an over-limit file each produce exactly the localized
  message the export showed before (`typing.errors.open_clean_overlay_error` /
  `ms_project::page_too_large_message`).
The staged-over-committed shadowing and the read-only rule toward the model are pinned by
`tab/tests.rs` `export_clean_fallback_follows_loader_scope_and_leaves_model_untouched`.

Notes:
Scratch files live in a uniquely named directory under `std::env::temp_dir()`, removed by `Drop`.
The error tests hold `GLOBAL_LOCALE_LOCK`, so a concurrent locale switch cannot make the expected
and the actual text come from different catalogs.
*/

use super::*;
use std::cell::Cell;

/// A uniquely named scratch directory under the system temp dir, removed on drop (also on panic).
struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    /// Creates `<temp>/typ_cleansnap_<label>_<pid>_<nanos>`; panics with context if it cannot.
    fn new(label: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!("typ_cleansnap_{label}_{}_{nanos}", std::process::id()));
        if let Err(err) = std::fs::create_dir_all(&path) {
            panic!("could not create scratch dir {}: {err}", path.display());
        }
        Self { path }
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("test cleanup: could not remove {}: {err}", self.path.display());
        }
    }
}

/// Writes a solid `width x height` straight-RGBA PNG at `path`.
fn save_png(path: &Path, width: u32, height: u32, rgba: [u8; 4]) {
    if let Err(err) = image::RgbaImage::from_pixel(width, height, image::Rgba(rgba)).save(path) {
        panic!("could not write {}: {err}", path.display());
    }
}

/// A chapter-shaped fixture: a source page plus its committed / staged клин paths (no клин yet).
struct Fixture {
    _dir: ScratchDir,
    page: PathBuf,
    clean_paths: ms_models::clean_assign::PageCleanPaths,
}

/// Builds a [`Fixture`] whose source page is a `width x height` opaque PNG.
fn fixture(label: &str, width: u32, height: u32) -> Fixture {
    let dir = ScratchDir::new(label);
    let committed_dir = dir.path.join("clean_layers");
    let staged_dir = dir.path.join("_unsaved").join("clean_layers");
    for path in [&committed_dir, &staged_dir] {
        if let Err(err) = std::fs::create_dir_all(path) {
            panic!("could not create {}: {err}", path.display());
        }
    }
    let page = dir.path.join("001.png");
    save_png(&page, width, height, [0, 0, 0, 255]);
    let clean_paths = ms_models::clean_assign::PageCleanPaths { committed: committed_dir.join("001.png"), staged: staged_dir.join("001.png") };
    Fixture { _dir: dir, page, clean_paths }
}

/// An export job for page 0 of `fx` with no overlays: only the клин fields matter here.
fn job(fx: &Fixture) -> TypingExportPageJob {
    TypingExportPageJob {
        page_idx: 0,
        page_path: fx.page.clone(),
        output_path: None,
        clean_paths: Some(fx.clean_paths.clone()),
        clean_overlay_rgba: None,
        overlays: Vec::new(),
        rasters: Vec::new(),
        bands: Vec::new(),
        groups: Vec::new(),
        mask: None,
        export_format: TypingExportFormat::Png,
        layers_primary_dir: None,
        layers_fallback_dir: None,
        font_post_script_names: Default::default(),
    }
}

/// Runs the export's snapshot preparation for one job and returns its клин or the error text.
fn prepare_one(fx: &Fixture, model: Option<Arc<Mutex<CleanOverlaysModel>>>) -> Result<Option<Arc<image::RgbaImage>>, String> {
    let mut jobs = [job(fx)];
    prepare_export_clean_overlay_snapshots(&mut jobs, model)?;
    let [only] = jobs;
    Ok(only.clean_overlay_rgba)
}

/// A one-page clean model built from `fx`'s page.
fn model_for(fx: &Fixture) -> Arc<Mutex<CleanOverlaysModel>> {
    Arc::new(Mutex::new(CleanOverlaysModel::new_from_pages(std::slice::from_ref(&fx.page))))
}

#[test]
fn model_overlay_is_the_same_arc_and_the_disk_is_not_consulted() {
    let fx = fixture("model_arc", 4, 4);
    // A committed клин that differs from the model's: had the disk been read, its pixel would show.
    save_png(&fx.clean_paths.committed, 4, 4, [0, 0, 255, 255]);
    let model = model_for(&fx);
    model.lock().expect("model lock").replace_from_rgba(0, image::RgbaImage::from_pixel(4, 4, image::Rgba([9, 8, 7, 200])));
    let held = model.lock().expect("model lock").overlay_rgba(0).expect("the model holds the overlay");

    let disk_called = Cell::new(false);
    let snapshot = load_clean_overlay_snapshot_for_export(Some(&model), 0, || {
        disk_called.set(true);
        Some(fx.clean_paths.committed.clone())
    })
    .expect("an in-memory overlay never fails");
    let snapshot = snapshot.expect("the model's overlay is exported");
    assert!(Arc::ptr_eq(&snapshot, &held), "the export must share the model's Arc, not copy it");
    assert!(!disk_called.get(), "the disk closure must not run when the model holds the overlay");

    // Through the job seam as well.
    let via_job = prepare_one(&fx, Some(Arc::clone(&model))).expect("prepare succeeds").expect("клин present");
    assert!(Arc::ptr_eq(&via_job, &held));
}

#[test]
fn no_model_and_poisoned_model_fall_back_to_the_disk_file() {
    let fx = fixture("fallback", 4, 4);
    save_png(&fx.clean_paths.committed, 4, 4, [0, 0, 255, 255]);
    let disk_pixel = |result: Result<Option<Arc<image::RgbaImage>>, String>| result.expect("decode succeeds").map(|image| image.get_pixel(0, 0).0);

    assert_eq!(disk_pixel(load_clean_overlay_snapshot_for_export(None, 0, || Some(fx.clean_paths.committed.clone()))), Some([0, 0, 255, 255]));
    assert_eq!(disk_pixel(load_clean_overlay_snapshot_for_export(None, 0, || None)), None);
    assert_eq!(disk_pixel(prepare_one(&fx, None)), Some([0, 0, 255, 255]));

    // Poison the lock while the model holds a DIFFERENT overlay: the disk file must win.
    let model = model_for(&fx);
    model.lock().expect("model lock").replace_from_rgba(0, image::RgbaImage::from_pixel(4, 4, image::Rgba([1, 1, 1, 255])));
    let poisoner = Arc::clone(&model);
    let joined = std::thread::spawn(move || {
        let _guard = poisoner.lock().expect("model lock");
        panic!("poison the clean model lock on purpose");
    })
    .join();
    assert!(joined.is_err(), "the poisoning thread must panic");
    assert!(model.is_poisoned());
    assert_eq!(disk_pixel(load_clean_overlay_snapshot_for_export(Some(&model), 0, || Some(fx.clean_paths.committed.clone()))), Some([0, 0, 255, 255]));
    assert_eq!(disk_pixel(prepare_one(&fx, Some(model))), Some([0, 0, 255, 255]));
}

#[test]
fn size_mismatched_clean_exports_nothing() {
    let fx = fixture("mismatch", 4, 4);
    save_png(&fx.clean_paths.committed, 5, 4, [0, 0, 255, 255]);
    assert_eq!(prepare_one(&fx, Some(model_for(&fx))).expect("a mismatch is not an error").map(|image| image.dimensions()), None);
}

#[test]
fn read_failure_keeps_the_localized_open_error_text() {
    let _locale = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().expect("locale lock");
    let fx = fixture("read_err", 4, 4);
    // Never created: the storage read fails.
    let missing = fx.clean_paths.committed.clone();
    let storage_err = match ms_storage::global::storage().read(missing.to_string_lossy().as_ref()) {
        Ok(_) => panic!("{} must not exist", missing.display()),
        Err(err) => err,
    };
    let expected = tf!("typing.errors.open_clean_overlay_error", clean_overlay_path = missing.display(), err = storage_err);
    let actual = load_clean_overlay_snapshot_for_export(None, 0, || Some(missing.clone())).expect_err("a missing file is an error");
    assert_eq!(actual, expected);
}

#[test]
fn decode_failure_keeps_the_localized_open_error_text() {
    let _locale = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().expect("locale lock");
    let fx = fixture("decode_err", 4, 4);
    // Not an image at all: the header probe fails (`CleanUnreadable`), which the loader rule
    // still decodes, so the decode reports the failure.
    let bytes = b"definitely not a png".to_vec();
    if let Err(err) = std::fs::write(&fx.clean_paths.committed, &bytes) {
        panic!("could not write {}: {err}", fx.clean_paths.committed.display());
    }
    let decode_err = match ms_page_ops::page_decode::decode_page_image(&bytes) {
        Ok(_) => panic!("garbage must not decode"),
        Err(err) => err,
    };
    let expected = tf!("typing.errors.open_clean_overlay_error", clean_overlay_path = fx.clean_paths.committed.display(), err = decode_err);
    assert_eq!(prepare_one(&fx, Some(model_for(&fx))).expect_err("garbage is an error"), expected);
}

#[test]
fn over_limit_clean_keeps_the_page_too_large_text() {
    let _locale = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().expect("locale lock");
    // One side over `MAX_PAGE_SIDE_PX` (65535): the header binds (equal sizes), the decode refuses.
    let width = u32::from(u16::MAX) + 1;
    let fx = fixture("too_large", width, 1);
    save_png(&fx.clean_paths.committed, width, 1, [0, 0, 255, 255]);
    let bytes = match std::fs::read(&fx.clean_paths.committed) {
        Ok(bytes) => bytes,
        Err(err) => panic!("could not read back {}: {err}", fx.clean_paths.committed.display()),
    };
    let size = match ms_page_ops::page_decode::decode_page_image(&bytes) {
        Ok(_) => panic!("an over-limit page must be refused"),
        Err(err) => err.too_large().expect("refused by the page limits"),
    };
    let expected = ms_project::page_too_large_message(&fx.clean_paths.committed, size);
    assert_eq!(prepare_one(&fx, None).expect_err("over the limits is an error"), expected);
}
