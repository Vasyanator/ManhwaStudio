//! Tests of `TemplateStore`: round trip, optimistic concurrency, damaged folders, sweeps.
//! Every test works in its own `tempfile::TempDir`.

use std::collections::BTreeMap;
use std::path::Path;

use super::*;
use crate::geometry::PageKey;
use crate::library::{CopyWindow, LibraryConstants, OfferOutcome, RefKind};
use crate::test_fixture::{FRAME, fixture_library, fixture_library_with_frame, render_window};

fn temp_store() -> (tempfile::TempDir, TemplateStore) {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let store = TemplateStore::new(dir.path().join("watermark_templates"));
    (dir, store)
}

/// Every file under `dir` with its bytes.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in fs::read_dir(&next).expect("readable dir") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                stack.push(path);
            } else {
                files.insert(path.clone(), fs::read(&path).expect("readable file"));
            }
        }
    }
    files
}

fn only_ok(entries: Vec<ListEntry>) -> Vec<TemplateSummary> {
    entries
        .into_iter()
        .map(|entry| match entry {
            ListEntry::Ok(summary) => summary,
            ListEntry::Broken { folder, error } => panic!("unexpected broken folder {folder}: {error}"),
        })
        .collect()
}

/// A new copy (on another chapter) for growing a loaded library.
fn extra_copy(page: u32) -> CopyWindow {
    CopyWindow { key: PageKey { chapter: "c2".to_owned(), page }, x: 1, y: 2, kind: RefKind::Auto, window: render_window(FRAME, [40, 40, 40], 99, 1), bg: [40.0; 3] }
}

#[test]
fn a_missing_root_lists_nothing() {
    let (_dir, store) = temp_store();
    assert!(store.list().expect("list").is_empty());
}

#[test]
fn create_load_save_rename_delete_round_trip() {
    let (_dir, store) = temp_store();
    let library = fixture_library();
    let created = store.create("  Logo A  ", &library).expect("create");
    assert_eq!(created.name, "Logo A");
    assert_eq!(created.revision, 1);
    assert_eq!(created.frame, FRAME);
    assert_eq!(created.copies, 32);
    assert_eq!(created.groups.len(), 4);
    assert_eq!(created.groups[1].side, PickBackground::Dark);
    assert!(created.preview_mark.is_some() && created.preview_alpha.is_some());
    let folder = store.folder(&created.id);
    assert!(folder.join("refs/00031.png").is_file());
    assert!(folder.join("sums-1.bin").is_file());

    let listed = only_ok(store.list().expect("list"));
    assert_eq!(listed, vec![created.clone()]);

    // The loaded library is the stored one, bit for bit, and rebuilds the same template.
    let loaded = store.load(&created.id).expect("load");
    assert_eq!(loaded.summary, created);
    assert_eq!(loaded.library.constants(), LibraryConstants::default());
    for (stored, original) in loaded.library.groups().iter().zip(library.groups()) {
        assert_eq!(stored.bg(), original.bg());
        assert_eq!(stored.n(), original.n());
        assert_eq!(stored.sy(), original.sy());
        assert_eq!(stored.sxy(), original.sxy());
    }
    assert_eq!(loaded.library.refs()[5].file.as_deref(), Some("refs/00005.png"));
    assert!(loaded.library.refs()[5].window().is_none());
    assert_eq!(loaded.library.template().expect("template").m(), library.template().expect("template").m());

    // Grow and save: rev + 1, the new ref is written, the old sums file is removed.
    let mut grown = loaded.library.clone();
    assert_eq!(grown.offer(extra_copy(0)), Ok(OfferOutcome::NewGroup { group: 4 }));
    let saved = store.save_library(&created.id, 1, &grown).expect("save");
    assert_eq!(saved.revision, 2);
    assert_eq!(saved.copies, 33);
    assert_eq!(saved.stale_files, Vec::<PathBuf>::new());
    assert!(folder.join("refs/00032.png").is_file());
    assert!(folder.join("sums-2.bin").is_file());
    assert!(!folder.join("sums-1.bin").exists());
    let reloaded = store.load(&created.id).expect("load");
    assert_eq!(reloaded.library.refs().len(), 33);
    assert_eq!(reloaded.library.groups().len(), 5);
    assert_eq!(reloaded.library.groups()[4].n(), 1);

    let renamed = store.rename(&created.id, 2, "Logo B").expect("rename");
    assert_eq!((renamed.name.as_str(), renamed.revision), ("Logo B", 3));
    assert_eq!(store.load(&created.id).expect("load").summary.name, "Logo B");

    store.delete(&created.id).expect("delete");
    assert!(store.list().expect("list").is_empty());
    assert!(matches!(store.load(&created.id), Err(StoreError::NotFound { .. })));
    assert!(matches!(store.delete(&created.id), Err(StoreError::NotFound { .. })));
}

#[test]
fn a_loaded_library_cannot_be_created_as_a_new_template() {
    let (dir, store) = temp_store();
    let created = store.create("Logo", &fixture_library()).expect("create");
    let mut grown = store.load(&created.id).expect("load").library;
    grown.offer(extra_copy(0)).expect("valid copy");
    let before = snapshot(dir.path());
    assert!(matches!(store.create("Copy", &grown), Err(StoreError::MissingRefWindow { r#ref: 0 })));
    assert_eq!(snapshot(dir.path()), before);
    // Saving it back into its own folder works (old refs keep their files, the new one is written).
    assert_eq!(store.save_library(&created.id, 1, &grown).expect("save").copies, 33);
}

#[test]
fn a_stale_revision_is_refused_and_changes_nothing() {
    let (dir, store) = temp_store();
    let created = store.create("Logo", &fixture_library()).expect("create");
    store.rename(&created.id, 1, "Renamed").expect("rename");
    let before = snapshot(dir.path());
    let mut grown = store.load(&created.id).expect("load").library;
    grown.offer(extra_copy(0)).expect("valid copy");
    assert!(matches!(store.save_library(&created.id, 1, &grown), Err(StoreError::RevisionConflict { expected: 1, found: 2 })));
    assert!(matches!(store.rename(&created.id, 1, "Again"), Err(StoreError::RevisionConflict { expected: 1, found: 2 })));
    assert_eq!(snapshot(dir.path()), before);
}

#[test]
fn invalid_names_and_untemplatable_libraries_are_refused() {
    let (_dir, store) = temp_store();
    let library = fixture_library();
    for name in ["", "   ", "a\nb", &"x".repeat(201)] {
        assert!(matches!(store.create(name, &library), Err(StoreError::InvalidName)), "{name:?}");
    }
    let empty = Library::new(FRAME, LibraryConstants::default()).expect("valid frame");
    assert!(matches!(store.create("Empty", &empty), Err(StoreError::Template(TemplateError::Empty))));
    // Nothing was created, not even a staging folder.
    assert!(store.list().expect("list").is_empty());
    assert!(!store.root.exists() || fs::read_dir(&store.root).expect("root").next().is_none());
}

#[test]
fn a_library_of_another_frame_is_not_saved_into_a_template() {
    let (_dir, store) = temp_store();
    let created = store.create("Logo", &fixture_library()).expect("create");
    let other = fixture_library_with_frame(Frame { w: 61, h: 40 });
    assert!(matches!(store.save_library(&created.id, 1, &other), Err(StoreError::Library(LibraryError::FrameMismatch { .. }))));
}

/// How a damaged template must be listed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Listed {
    /// `template.json` itself is damaged: `Broken` with the expected error.
    Broken,
    /// Only the sums file (or its checksum) is damaged: `list` reads the document alone, so the
    /// entry is `Ok`, and `load` fails with the expected error.
    OkUntilLoad,
}

/// Applies `damage` to a fresh template's folder and checks it is listed as `listed` says,
/// that `load` fails with the expected error, that every mutation is refused without a byte
/// changing, and that it is deletable.
fn assert_damage_is_contained(damage: impl FnOnce(&Path), listed: Listed, expect: impl Fn(&StoreError) -> bool) {
    let (dir, store) = temp_store();
    let created = store.create("Logo", &fixture_library()).expect("create");
    let folder = store.folder(&created.id);
    damage(&folder);
    let before = snapshot(dir.path());

    let entries = store.list().expect("list");
    assert_eq!(entries.len(), 1);
    match (&entries[0], listed) {
        (ListEntry::Broken { folder: name, error }, Listed::Broken) => {
            assert_eq!(name, created.id.as_str());
            assert!(expect(error), "unexpected error: {error:?}");
        }
        (ListEntry::Ok(summary), Listed::OkUntilLoad) => assert_eq!(summary.id, created.id),
        (entry, _) => panic!("damaged template listed wrongly: {entry:?}"),
    }
    match store.load(&created.id) {
        Err(error) => assert!(expect(&error), "unexpected load error: {error:?}"),
        Ok(_) => panic!("a damaged template loaded"),
    }
    let mut grown = fixture_library();
    grown.offer(extra_copy(0)).expect("valid copy");
    assert!(store.save_library(&created.id, 1, &grown).is_err());
    assert!(store.rename(&created.id, 1, "New").is_err());
    assert_eq!(snapshot(dir.path()), before, "a damaged template must never be rewritten");

    store.delete(&created.id).expect("a broken template is deletable");
    assert!(store.list().expect("list").is_empty());
}

/// Rewrites `template.json` through a JSON value edit.
fn edit_document(folder: &Path, edit: impl FnOnce(&mut serde_json::Value)) {
    let path = folder.join(DOCUMENT_FILE);
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&path).expect("document")).expect("valid json");
    edit(&mut value);
    fs::write(&path, serde_json::to_vec(&value).expect("serializable")).expect("writable");
}

#[test]
fn a_truncated_sums_file_fails_on_load() {
    assert_damage_is_contained(
        |folder| {
            let path = folder.join("sums-1.bin");
            let bytes = fs::read(&path).expect("sums");
            fs::write(&path, &bytes[..bytes.len() - 8]).expect("writable");
        },
        Listed::OkUntilLoad,
        |error| matches!(error, StoreError::Corrupt { reason: CorruptReason::SumsLength { .. }, .. }),
    );
}

#[test]
fn a_flipped_checksum_fails_on_load() {
    assert_damage_is_contained(
        |folder| {
            edit_document(folder, |doc| {
                let sha = doc["sums"]["sha256"].as_str().expect("sha").to_owned();
                let flipped = match sha.strip_prefix('0') {
                    Some(rest) => format!("1{rest}"),
                    None => format!("0{}", &sha[1..]),
                };
                doc["sums"]["sha256"] = serde_json::Value::String(flipped);
            });
        },
        Listed::OkUntilLoad,
        |error| matches!(error, StoreError::Corrupt { reason: CorruptReason::SumsChecksum, .. }),
    );
}

#[test]
fn a_nan_in_the_sums_fails_on_load() {
    assert_damage_is_contained(
        |folder| {
            let path = folder.join("sums-1.bin");
            let mut bytes = fs::read(&path).expect("sums");
            bytes[24..32].copy_from_slice(&f64::NAN.to_le_bytes());
            let sha = sums::sha256_hex(&bytes);
            fs::write(&path, &bytes).expect("writable");
            // A consistent checksum, so the NaN itself is what is caught.
            edit_document(folder, |doc| doc["sums"]["sha256"] = serde_json::Value::String(sha));
        },
        Listed::OkUntilLoad,
        |error| matches!(error, StoreError::Corrupt { reason: CorruptReason::NonFinite, .. }),
    );
}

#[test]
fn an_unparsable_document_is_broken() {
    assert_damage_is_contained(
        |folder| fs::write(folder.join(DOCUMENT_FILE), b"{\"format\":1,").expect("writable"),
        Listed::Broken,
        |error| matches!(error, StoreError::Corrupt { reason: CorruptReason::Json(_), .. }),
    );
    for (field, value) in [("n_cap", serde_json::Value::from(0)), ("bg_tol", serde_json::Value::from(-1.0)), ("min_bg_spread", serde_json::Value::from(0.0)), ("same_pos", serde_json::Value::from(100_000))] {
        assert_damage_is_contained(
            |folder| edit_document(folder, |doc| doc["constants"][field] = value),
            Listed::Broken,
            |error| matches!(error, StoreError::Corrupt { reason: CorruptReason::BadConstants, .. }),
        );
    }
}

#[test]
fn an_unknown_format_is_broken() {
    assert_damage_is_contained(
        |folder| edit_document(folder, |doc| doc["format"] = serde_json::Value::from(2)),
        Listed::Broken,
        |error| matches!(error, StoreError::UnsupportedFormat { found: 2, .. }),
    );
}

#[test]
fn inconsistent_documents_are_broken() {
    assert_damage_is_contained(
        |folder| edit_document(folder, |doc| doc["refs"][3]["group"] = serde_json::Value::from(7)),
        Listed::Broken,
        |error| matches!(error, StoreError::Corrupt { reason: CorruptReason::RefGroupOutOfRange { r#ref: 3 }, .. }),
    );
    assert_damage_is_contained(
        |folder| edit_document(folder, |doc| doc["groups"][0]["n"] = serde_json::Value::from(7)),
        Listed::Broken,
        |error| matches!(error, StoreError::Corrupt { reason: CorruptReason::GroupCountMismatch, .. }),
    );
    assert_damage_is_contained(
        |folder| edit_document(folder, |doc| doc["id"] = serde_json::Value::from("0".repeat(32))),
        Listed::Broken,
        |error| matches!(error, StoreError::Corrupt { reason: CorruptReason::BadId, .. }),
    );
    assert_damage_is_contained(
        |folder| edit_document(folder, |doc| doc["frame"]["w"] = serde_json::Value::from(0)),
        Listed::Broken,
        |error| matches!(error, StoreError::Corrupt { reason: CorruptReason::FrameOutOfRange, .. }),
    );
    assert_damage_is_contained(
        |folder| edit_document(folder, |doc| doc["sums"]["file"] = serde_json::Value::from("../escape.bin")),
        Listed::Broken,
        |error| matches!(error, StoreError::Corrupt { reason: CorruptReason::Json(_), .. }),
    );
    for (field, value) in [("n_cap", serde_json::Value::from(0)), ("bg_tol", serde_json::Value::from(-1.0)), ("min_bg_spread", serde_json::Value::from(0.0)), ("same_pos", serde_json::Value::from(100_000))] {
        assert_damage_is_contained(
            |folder| edit_document(folder, |doc| doc["constants"][field] = value),
            Listed::Broken,
            |error| matches!(error, StoreError::Corrupt { reason: CorruptReason::BadConstants, .. }),
        );
    }
}

#[test]
fn stale_staging_trash_and_sums_artefacts_are_swept() {
    let (_dir, store) = temp_store();
    let created = store.create("Logo", &fixture_library()).expect("create");
    let folder = store.folder(&created.id);
    let staging = store.root.join(".staging-0123");
    let trash = store.root.join(".trash-4567");
    fs::create_dir_all(staging.join("refs")).expect("staging");
    fs::create_dir_all(&trash).expect("trash");
    fs::write(folder.join("sums-9.bin"), b"orphan").expect("orphan sums");
    let foreign = store.root.join("not-a-template");
    fs::create_dir_all(&foreign).expect("foreign folder");

    // Fresh artefacts survive (another process may be working on them).
    assert_eq!(only_ok(store.list().expect("list")).len(), 1);
    assert!(staging.exists() && trash.exists() && folder.join("sums-9.bin").exists());

    // Two hours later they are swept; the live sums file and foreign folders stay.
    let later = SystemTime::now() + Duration::from_hours(2);
    assert_eq!(only_ok(store.list_at(later).expect("list")).len(), 1);
    assert!(!staging.exists() && !trash.exists() && !folder.join("sums-9.bin").exists());
    assert!(folder.join("sums-1.bin").exists());
    assert!(foreign.exists());
    store.load(&created.id).expect("still loadable");
}

#[test]
fn template_ids_are_32_lowercase_hex_digits() {
    let id = TemplateId::generate();
    assert_eq!(TemplateId::parse(id.as_str()), Some(id.clone()));
    assert_eq!(id.to_string().len(), 32);
    for bad in ["", "../x", &"A".repeat(32), &"0".repeat(31), &"g".repeat(32), &"0".repeat(33)] {
        assert_eq!(TemplateId::parse(bad), None, "{bad:?}");
    }
}
