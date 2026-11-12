/*
File: crates/ms-download/src/unpack/tests.rs

Purpose:
Unit tests of `zip_member_atomic`: verified extraction, hash and size mismatches (the
temporary file removed, the destination untouched), missing and directory members, an
already-matching destination kept without opening the archive, replacement of a differing
destination, and the busy guard on a shared destination. Unit tests of `stage_members`:
zip / tar.gz / tar.zst staging with sizes and digests in `wanted` order, the all-or-nothing
rule (a missing member removes every temporary), `./` tar-key normalization with symlink and
directory entries skipped, and the open / read error variants. Unit tests of `list_members`:
regular files only, keys usable by `stage_members`, unsafe names refused. Unit tests of
`zip_entry_name` / `enclosed_member_path`: enclosed paths for safe names (Windows-unrepresentable
ones included), `None` for rooted, drive-prefixed and parent-escaping ones; zip symlink entries
are not staged.
tar.xz: staging and
listing, a truncated or corrupt stream refused after the tar end marker, the decoder memory
limit. The tar extension-header cap: an oversized GNU long-name / long-link / PAX header refused
for every tar kind before its body, a body at the cap and real long names accepted, the guard
kept in step past a PAX `size` override and a GNU sparse extension block.

Notes:
- Archives are written with `zip::ZipWriter` / `tar::Builder` / `lzma_rust2::XzWriter` into
  self-removing temp directories. `tar::Builder` refuses unsafe names, so the hostile tar header
  is written by hand.
*/

use super::*;
use crate::test_fs::{content, len_u64, read, sha256_hex, temp_root, write};

/// Writes a deflate zip at `path` with the given (name, bytes) members and one directory.
fn make_zip(path: &Path, members: &[(&str, &[u8])]) {
    let file = std::fs::File::create(path).unwrap_or_else(|err| panic!("create {}: {err}", path.display()));
    let mut writer = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default();
    if let Err(err) = writer.add_directory("dir/", options) {
        panic!("add_directory: {err}");
    }
    for (name, bytes) in members {
        if let Err(err) = writer.start_file(*name, options) {
            panic!("start_file {name}: {err}");
        }
        if let Err(err) = writer.write_all(bytes) {
            panic!("write {name}: {err}");
        }
    }
    if let Err(err) = writer.finish() {
        panic!("finish: {err}");
    }
}

#[test]
fn member_is_extracted_and_verified() {
    let root = temp_root("ms-download-unpack-");
    let weights = content(250_000, 1);
    let sha = sha256_hex(&weights);
    let archive = root.path().join("craft.zip");
    make_zip(&archive, &[("craft.pth", &weights), ("other.txt", b"x")]);
    let dest = root.path().join("models/craft.pth");
    let result = zip_member_atomic(&archive, "craft.pth", &dest, Expected::SizeSha256 { size: len_u64(&weights), sha256: &sha });
    assert_eq!(result.ok(), Some(len_u64(&weights)));
    assert_eq!(read(&dest), weights);
    assert!(!root.path().join("models/craft.pth.unpack").exists());
}

#[test]
fn announced_size_extracts_the_declared_member() {
    let root = temp_root("ms-download-unpack-");
    let archive = root.path().join("a.zip");
    make_zip(&archive, &[("m.bin", b"hello")]);
    let dest = root.path().join("m.bin");
    assert_eq!(zip_member_atomic(&archive, "m.bin", &dest, Expected::Announced).ok(), Some(5));
    assert_eq!(read(&dest), b"hello");
}

#[test]
fn hash_mismatch_leaves_the_destination_untouched() {
    let root = temp_root("ms-download-unpack-");
    let weights = content(10_000, 2);
    let archive = root.path().join("a.zip");
    make_zip(&archive, &[("m.bin", &weights)]);
    let dest = root.path().join("m.bin");
    write(&dest, b"previous");
    let wrong = sha256_hex(b"something else");
    let result = zip_member_atomic(&archive, "m.bin", &dest, Expected::SizeSha256 { size: len_u64(&weights), sha256: &wrong });
    assert!(matches!(result, Err(DownloadError::HashMismatch { ref expected, .. }) if *expected == wrong), "{result:?}");
    assert_eq!(read(&dest), b"previous");
    assert!(!root.path().join("m.bin.unpack").exists());
}

#[test]
fn declared_size_mismatch_fails_before_writing() {
    let root = temp_root("ms-download-unpack-");
    let archive = root.path().join("a.zip");
    make_zip(&archive, &[("m.bin", b"12345")]);
    let dest = root.path().join("m.bin");
    let result = zip_member_atomic(&archive, "m.bin", &dest, Expected::Size(4));
    assert!(matches!(result, Err(DownloadError::SizeMismatch { expected: 4, actual: 5 })), "{result:?}");
    assert!(!dest.exists());
    assert!(!root.path().join("m.bin.unpack").exists());
}

#[test]
fn missing_and_directory_members_are_archive_errors() {
    let root = temp_root("ms-download-unpack-");
    let archive = root.path().join("a.zip");
    make_zip(&archive, &[("m.bin", b"1")]);
    let dest = root.path().join("m.bin");
    let missing = zip_member_atomic(&archive, "nope.bin", &dest, Expected::Announced);
    assert!(matches!(missing, Err(DownloadError::Archive { .. })), "{missing:?}");
    let directory = zip_member_atomic(&archive, "dir/", &dest, Expected::Announced);
    assert!(matches!(directory, Err(DownloadError::Archive { .. })), "{directory:?}");
    let not_zip = root.path().join("plain.zip");
    write(&not_zip, b"not a zip archive");
    let unreadable = zip_member_atomic(&not_zip, "m.bin", &dest, Expected::Announced);
    assert!(matches!(unreadable, Err(DownloadError::Archive { .. })), "{unreadable:?}");
}

#[test]
fn matching_destination_needs_no_archive() {
    let root = temp_root("ms-download-unpack-");
    let weights = content(4_000, 3);
    let sha = sha256_hex(&weights);
    let dest = root.path().join("shared.pth");
    write(&dest, &weights);
    // A second model sharing the member: the archive may already be gone.
    let result = zip_member_atomic(&root.path().join("missing.zip"), "shared.pth", &dest, Expected::SizeSha256 { size: len_u64(&weights), sha256: &sha });
    assert_eq!(result.ok(), Some(len_u64(&weights)));
}

#[test]
fn differing_destination_is_replaced() {
    let root = temp_root("ms-download-unpack-");
    let weights = content(4_000, 4);
    let sha = sha256_hex(&weights);
    let archive = root.path().join("a.zip");
    make_zip(&archive, &[("m.bin", &weights)]);
    let dest = root.path().join("m.bin");
    write(&dest, &content(4_000, 40));
    let result = zip_member_atomic(&archive, "m.bin", &dest, Expected::SizeSha256 { size: len_u64(&weights), sha256: &sha });
    assert_eq!(result.ok(), Some(len_u64(&weights)));
    assert_eq!(read(&dest), weights);
}

#[test]
fn concurrent_extraction_of_one_destination_is_busy() {
    let root = temp_root("ms-download-unpack-");
    let archive = root.path().join("a.zip");
    make_zip(&archive, &[("m.bin", b"abc")]);
    let dest = root.path().join("m.bin");
    let key = dest_key(&dest);
    let held = BusyGuard::try_acquire(&key).unwrap_or_else(|err| panic!("{err}"));
    let result = zip_member_atomic(&archive, "m.bin", &dest, Expected::Size(3));
    assert!(matches!(result, Err(DownloadError::Busy { key: ref busy }) if *busy == key), "{result:?}");
    drop(held);
    assert_eq!(zip_member_atomic(&archive, "m.bin", &dest, Expected::Size(3)).ok(), Some(3));
}

#[test]
fn malformed_pin_and_nameless_destination_are_rejected() {
    let root = temp_root("ms-download-unpack-");
    let archive = root.path().join("a.zip");
    make_zip(&archive, &[("m.bin", b"abc")]);
    let bad_pin = zip_member_atomic(&archive, "m.bin", &root.path().join("m.bin"), Expected::SizeSha256 { size: 3, sha256: "zz" });
    assert!(matches!(bad_pin, Err(DownloadError::InvalidRequest { .. })), "{bad_pin:?}");
    let nameless = zip_member_atomic(&archive, "m.bin", Path::new(""), Expected::Size(3));
    assert!(matches!(nameless, Err(DownloadError::InvalidRequest { .. })), "{nameless:?}");
}

/// The `(archive path, destination)` pairs as `WantedMember`s.
fn wanted<'a>(pairs: &'a [(&'a str, PathBuf)]) -> Vec<WantedMember<'a>> {
    pairs.iter().map(|(archive_path, dest)| WantedMember { archive_path, dest }).collect()
}

/// No `.tmp` staging file anywhere in `dir` (a missing `dir` has none).
fn assert_no_staging(dir: &Path) {
    let Ok(items) = std::fs::read_dir(dir) else { return };
    for item in items {
        let name = item.unwrap_or_else(|err| panic!("dir entry: {err}")).file_name();
        assert!(!name.to_string_lossy().ends_with(".tmp"), "leftover temporary {name:?}");
    }
}

/// A tar stream holding `./pkg/lib.so` (regular file), `./pkg/link.so` (symlink to it), a
/// `pkg/dir/` directory entry and `pkg/other.txt`.
fn tar_bytes(lib: &[u8]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Directory);
    header.set_size(0);
    header.set_mode(0o755);
    builder.append_data(&mut header, "pkg/dir/", std::io::empty()).unwrap_or_else(|err| panic!("dir entry: {err}"));
    let mut header = tar::Header::new_gnu();
    header.set_size(len_u64(lib));
    header.set_mode(0o644);
    builder.append_data(&mut header, "./pkg/lib.so", lib).unwrap_or_else(|err| panic!("file entry: {err}"));
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Symlink);
    header.set_size(0);
    header.set_mode(0o777);
    builder.append_link(&mut header, "./pkg/link.so", "lib.so").unwrap_or_else(|err| panic!("symlink entry: {err}"));
    let mut header = tar::Header::new_gnu();
    header.set_size(5);
    header.set_mode(0o644);
    builder.append_data(&mut header, "pkg/other.txt", b"other".as_slice()).unwrap_or_else(|err| panic!("other entry: {err}"));
    builder.into_inner().unwrap_or_else(|err| panic!("finish tar: {err}"))
}

#[test]
fn zip_members_are_staged_in_wanted_order() {
    let root = temp_root("ms-download-stage-");
    let archive = root.path().join("pkg.zip");
    let lib = content(70_000, 5);
    make_zip(&archive, &[("capi/side.dll", b"side"), ("capi/lib.dll", &lib), ("capi/big.pdb", b"skip")]);
    let out = root.path().join("out");
    let pairs = [("capi/lib.dll", out.join("lib.dll")), ("capi/side.dll", out.join("side.dll"))];
    let staged = stage_members(&archive, ArchiveKind::Zip, &wanted(&pairs)).unwrap_or_else(|err| panic!("stage: {err}"));
    assert_eq!(
        staged,
        vec![
            StagedMember { archive_path: "capi/lib.dll".to_owned(), size: len_u64(&lib), sha256: sha256_hex(&lib) },
            StagedMember { archive_path: "capi/side.dll".to_owned(), size: 4, sha256: sha256_hex(b"side") },
        ]
    );
    // Staged, not published: only the `.tmp` siblings exist, unlisted members are untouched.
    assert_eq!(read(&out.join("lib.dll.tmp")), lib);
    assert_eq!(read(&out.join("side.dll.tmp")), b"side");
    assert!(!out.join("lib.dll").exists() && !out.join("side.dll").exists());
    assert!(!out.join("big.pdb.tmp").exists());
}

#[test]
fn extraction_stages_every_member_before_publishing_any() {
    let root = temp_root("ms-download-stage-");
    let archive = root.path().join("fixture.zip");
    make_zip(&archive, &[("capi/onnxruntime.dll", b"primary"), ("capi/dxil.dll", b"dxil")]);
    let out = root.path().join("out");

    // One wanted member is absent: nothing may remain staged, no destination is touched.
    let incomplete = [("capi/dxil.dll", out.join("dxil.dll")), ("capi/absent.dll", out.join("absent.dll"))];
    let err = stage_members(&archive, ArchiveKind::Zip, &wanted(&incomplete)).err();
    assert!(matches!(&err, Some(UnpackError::MemberMissing { member }) if member == "capi/absent.dll"), "{err:?}");
    assert!(!out.join("dxil.dll").exists(), "a member was published before the set was complete");
    assert_no_staging(&out);

    let complete = [("capi/dxil.dll", out.join("dxil.dll")), ("capi/onnxruntime.dll", out.join("onnxruntime.dll"))];
    let staged = stage_members(&archive, ArchiveKind::Zip, &wanted(&complete)).unwrap_or_else(|err| panic!("stage: {err}"));
    assert_eq!(staged.len(), 2);
    assert_eq!(read(&staging_path(&out.join("onnxruntime.dll"))), b"primary");
    assert_eq!(read(&staging_path(&out.join("dxil.dll"))), b"dxil");
}

#[test]
fn tar_gz_keys_are_normalized_and_links_skipped() {
    let root = temp_root("ms-download-stage-");
    let lib = content(3_000, 6);
    let archive = root.path().join("pkg.tgz");
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(&tar_bytes(&lib)).unwrap_or_else(|err| panic!("gzip: {err}"));
    write(&archive, &encoder.finish().unwrap_or_else(|err| panic!("gzip finish: {err}")));
    let out = root.path().join("out");
    // `pkg/lib.so` matches the `./`-prefixed entry; `pkg/dir/` is only a directory entry.
    let pairs = [("pkg/lib.so", out.join("lib.so"))];
    let staged = stage_members(&archive, ArchiveKind::TarGz, &wanted(&pairs)).unwrap_or_else(|err| panic!("stage: {err}"));
    assert_eq!(staged[0].size, len_u64(&lib));
    assert_eq!(read(&out.join("lib.so.tmp")), lib);

    // A wanted path that only exists as a symlink (or a directory) is never staged.
    let links = [("pkg/link.so", out.join("link.so"))];
    let err = stage_members(&archive, ArchiveKind::TarGz, &wanted(&links)).err();
    assert!(matches!(&err, Some(UnpackError::MemberMissing { member }) if member == "pkg/link.so"), "{err:?}");
    let dirs = [("pkg/dir", out.join("dir"))];
    let err = stage_members(&archive, ArchiveKind::TarGz, &wanted(&dirs)).err();
    assert!(matches!(&err, Some(UnpackError::MemberMissing { .. })), "{err:?}");
    assert!(!out.join("link.so.tmp").exists() && !out.join("dir.tmp").exists());
}

#[test]
fn tar_zst_members_are_staged() {
    let root = temp_root("ms-download-stage-");
    let lib = content(2_000, 7);
    let archive = root.path().join("pkg.tar.zst");
    write(&archive, &zstd::stream::encode_all(tar_bytes(&lib).as_slice(), 1).unwrap_or_else(|err| panic!("zstd: {err}")));
    let out = root.path().join("out");
    let pairs = [("pkg/other.txt", out.join("other.txt")), ("pkg/lib.so", out.join("lib.so"))];
    let staged = stage_members(&archive, ArchiveKind::TarZst, &wanted(&pairs)).unwrap_or_else(|err| panic!("stage: {err}"));
    assert_eq!(staged.iter().map(|member| member.archive_path.as_str()).collect::<Vec<_>>(), vec!["pkg/other.txt", "pkg/lib.so"]);
    assert_eq!(staged[0].sha256, sha256_hex(b"other"));
    assert_eq!(read(&out.join("lib.so.tmp")), lib);
}

#[test]
fn unreadable_archives_are_typed_errors() {
    let root = temp_root("ms-download-stage-");
    let out = root.path().join("out");
    let pairs = [("m.bin", out.join("m.bin"))];
    let missing = stage_members(&root.path().join("absent.zip"), ArchiveKind::Zip, &wanted(&pairs)).err();
    assert!(matches!(missing, Some(UnpackError::OpenArchive { .. })), "{missing:?}");
    let junk = root.path().join("junk.bin");
    write(&junk, b"not an archive at all");
    let not_zip = stage_members(&junk, ArchiveKind::Zip, &wanted(&pairs)).err();
    assert!(matches!(not_zip, Some(UnpackError::ZipRead { .. })), "{not_zip:?}");
    let not_zstd = stage_members(&junk, ArchiveKind::TarZst, &wanted(&pairs)).err();
    assert!(matches!(not_zstd, Some(UnpackError::TarRead { .. } | UnpackError::TarEntry { .. } | UnpackError::ZstdOpen { .. })), "{not_zstd:?}");
    assert_no_staging(&out);
}

#[test]
fn staging_path_is_a_tmp_sibling() {
    assert_eq!(staging_path(Path::new("/cache/lib.so.1")), PathBuf::from("/cache/lib.so.1.tmp"));
}

/// What `list_members` must answer for an archive of [`tar_bytes`]`(lib)`.
fn tar_listing(lib: &[u8]) -> Vec<(String, u64)> {
    vec![("pkg/lib.so".to_owned(), len_u64(lib)), ("pkg/other.txt".to_owned(), 5)]
}

#[test]
fn zip_listing_names_regular_files_with_sizes() {
    let root = temp_root("ms-download-list-");
    let archive = root.path().join("pkg.zip");
    make_zip(&archive, &[("capi/lib.dll", b"library"), ("readme.txt", b"hi")]);
    let listed = list_members(&archive, ArchiveKind::Zip).unwrap_or_else(|err| panic!("list: {err}"));
    // `make_zip` also adds a `dir/` entry, which must not be listed.
    assert_eq!(listed, vec![("capi/lib.dll".to_owned(), 7), ("readme.txt".to_owned(), 2)]);
}

#[test]
fn tar_listing_skips_links_and_its_keys_stage() {
    let root = temp_root("ms-download-list-");
    let lib = content(2_500, 9);
    let archive = root.path().join("pkg.tar.zst");
    write(&archive, &zstd::stream::encode_all(tar_bytes(&lib).as_slice(), 1).unwrap_or_else(|err| panic!("zstd: {err}")));
    let listed = list_members(&archive, ArchiveKind::TarZst).unwrap_or_else(|err| panic!("list: {err}"));
    assert_eq!(listed, tar_listing(&lib));

    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&tar_bytes(&lib)).unwrap_or_else(|err| panic!("gzip: {err}"));
    let gz_archive = root.path().join("pkg.tgz");
    write(&gz_archive, &gz.finish().unwrap_or_else(|err| panic!("gzip finish: {err}")));
    assert_eq!(list_members(&gz_archive, ArchiveKind::TarGz).ok(), Some(tar_listing(&lib)));

    // A listed key is exactly what `stage_members` matches, `./` prefix or not.
    let out = root.path().join("out");
    let pairs: Vec<(&str, PathBuf)> = listed.iter().enumerate().map(|(index, (name, _))| (name.as_str(), out.join(format!("{index}.bin")))).collect();
    let staged = stage_members(&archive, ArchiveKind::TarZst, &wanted(&pairs)).unwrap_or_else(|err| panic!("stage: {err}"));
    assert_eq!(staged.iter().map(|member| member.size).collect::<Vec<_>>(), listed.iter().map(|(_, size)| *size).collect::<Vec<_>>());
}

#[test]
fn a_parent_escaping_member_refuses_the_whole_listing() {
    let root = temp_root("ms-download-list-");
    let archive = root.path().join("evil.zip");
    make_zip(&archive, &[("good.bin", b"x"), ("../evil.bin", b"y")]);
    let err = list_members(&archive, ArchiveKind::Zip).err();
    assert!(matches!(&err, Some(ListError::UnsafeMemberPath { member }) if member == "../evil.bin"), "{err:?}");
}

#[test]
fn member_path_safety() {
    for safe in ["model.pth", "dir/model.pth", "a..b/c..", "dir/.hidden"] {
        assert!(is_safe_member_path(safe), "{safe}");
    }
    for unsafe_name in ["", "/etc/passwd", r"\\share\x", r"C:\x", "C:/x", "../x", "a/../../x", r"a\..\x", ".."] {
        assert!(!is_safe_member_path(unsafe_name), "{unsafe_name}");
    }
}

/// The [`zip_entry_name`] answers for each member name of a zip written at `path`, in order.
fn entry_names(path: &Path, names: &[&str]) -> Vec<ZipEntryName> {
    let members: Vec<(&str, &[u8])> = names.iter().map(|name| (*name, b"x".as_slice())).collect();
    make_zip(path, &members);
    let file = std::fs::File::open(path).unwrap_or_else(|err| panic!("open {}: {err}", path.display()));
    let mut zip = ZipArchive::new(file).unwrap_or_else(|err| panic!("read zip: {err}"));
    // Entry 0 is the `dir/` directory `make_zip` always adds.
    (1..zip.len())
        .map(|index| {
            let entry = zip.by_index(index).unwrap_or_else(|err| panic!("entry {index}: {err}"));
            zip_entry_name(&entry).unwrap_or_else(|err| panic!("name of entry {index}: {err}"))
        })
        .collect()
}

#[test]
fn zip_entry_names_are_enclosed_or_refused() {
    let root = temp_root("ms-download-names-");
    let safe = ["model.pth", "dir/model.pth", "a/../b.bin", "./c.bin", "bin/a:b.txt", "CON.txt", "dir./x"];
    let answers = entry_names(&root.path().join("safe.zip"), &safe);
    let enclosed: Vec<Option<PathBuf>> = answers.iter().map(|answer| answer.enclosed.clone()).collect();
    let expected = ["model.pth", "dir/model.pth", "b.bin", "c.bin", "bin/a:b.txt", "CON.txt", "dir./x"];
    assert_eq!(enclosed, expected.iter().map(|path| Some(PathBuf::from(path))).collect::<Vec<_>>());
    assert_eq!(answers.iter().map(|answer| answer.name.as_str()).collect::<Vec<_>>(), safe);

    // Rooted names (which zip 9 alone would relativize) and parent escapes are refused.
    let unsafe_names = ["/etc/passwd", r"\\share\x", r"C:\x", "C:/x", "./c:x", "../x", "a/../../x"];
    let answers = entry_names(&root.path().join("unsafe.zip"), &unsafe_names);
    for (answer, name) in answers.iter().zip(unsafe_names) {
        assert_eq!(answer.name, name);
        assert_eq!(answer.enclosed, None, "{name} must be refused");
    }
}

#[test]
fn enclosed_member_paths() {
    let accepted = [
        ("x", "x"),
        ("a/b", "a/b"),
        (r"a\b", "a/b"),
        ("a//b/./c", "a/b/c"),
        ("a/b/../c", "a/c"),
        ("dir/", "dir"),
        ("1: Лента", "1: Лента"),
        ("ab:x", "ab:x"),
        ("a/D:x", "a/D:x"),
        ("bad<name>|?.", "bad<name>|?."),
        ("dir./x", "dir./x"),
        ("LPT1/CON.txt", "LPT1/CON.txt"),
        ("...a", "...a"),
    ];
    for (name, path) in accepted {
        assert_eq!(enclosed_member_path(name), Some(PathBuf::from(path)), "{name}");
    }
    for refused in ["/x", r"\x", r"\\server\share\x", r"\\?\C:\x", "C:", "c:x", r"C:\x", "./c:x", "a/../c:x", "..", "a/../..", "../x", "...", "a/.. /b", "a/ /b", "a\0b"] {
        assert_eq!(enclosed_member_path(refused), None, "{refused:?}");
    }
}

#[test]
fn zip_symlink_entries_are_not_staged() {
    let root = temp_root("ms-download-stage-");
    let archive = root.path().join("links.zip");
    {
        let file = std::fs::File::create(&archive).unwrap_or_else(|err| panic!("create: {err}"));
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        if let Err(err) = writer.start_file("lib/libreal.so.1", options) {
            panic!("start_file: {err}");
        }
        if let Err(err) = writer.write_all(b"real library") {
            panic!("write: {err}");
        }
        if let Err(err) = writer.add_symlink("lib/libreal.so", "libreal.so.1", options) {
            panic!("add_symlink: {err}");
        }
        if let Err(err) = writer.finish() {
            panic!("finish: {err}");
        }
    }
    let out = root.path().join("out");

    // A wanted path that only exists as a symlink is missing, like in a tar archive.
    let link_pairs = [("lib/libreal.so", out.join("libreal.so"))];
    let err = stage_members(&archive, ArchiveKind::Zip, &wanted(&link_pairs)).err();
    assert!(matches!(&err, Some(UnpackError::MemberMissing { member }) if member == "lib/libreal.so"), "{err:?}");
    assert_no_staging(&out);

    // The regular file next to it stages normally.
    let real_pairs = [("lib/libreal.so.1", out.join("libreal.so.1"))];
    let staged = stage_members(&archive, ArchiveKind::Zip, &wanted(&real_pairs)).unwrap_or_else(|err| panic!("stage: {err}"));
    assert_eq!(staged.len(), 1);
    assert_eq!(read(&staging_path(&out.join("libreal.so.1"))), b"real library");
}

#[test]
fn listing_an_unreadable_archive_is_a_typed_error() {
    let root = temp_root("ms-download-list-");
    let missing = list_members(&root.path().join("absent.zip"), ArchiveKind::Zip).err();
    assert!(matches!(missing, Some(ListError::Read(UnpackError::OpenArchive { .. }))), "{missing:?}");
    let junk = root.path().join("junk.bin");
    write(&junk, b"not an archive at all");
    let not_zip = list_members(&junk, ArchiveKind::Zip).err();
    assert!(matches!(not_zip, Some(ListError::Read(UnpackError::ZipRead { .. }))), "{not_zip:?}");
}

/// `plain` compressed as one xz stream with the fastest preset.
fn xz_bytes(plain: &[u8]) -> Vec<u8> {
    let options = lzma_rust2::XzOptions::with_preset(1);
    let mut writer = lzma_rust2::XzWriter::new(Vec::new(), options).unwrap_or_else(|err| panic!("xz writer: {err}"));
    writer.write_all(plain).unwrap_or_else(|err| panic!("xz write: {err}"));
    writer.finish().unwrap_or_else(|err| panic!("xz finish: {err}"))
}

/// A tar holding one regular file named `name`, whose header is written by hand: the name goes
/// straight into the header field, past `tar::Builder`'s own path checks.
fn tar_with_raw_name(name: &[u8], body: &[u8]) -> Vec<u8> {
    let mut header = tar::Header::new_old();
    header.as_old_mut().name[..name.len()].copy_from_slice(name);
    header.set_size(len_u64(body));
    header.set_mode(0o644);
    header.set_entry_type(tar::EntryType::Regular);
    header.set_cksum();
    let mut builder = tar::Builder::new(Vec::new());
    builder.append(&header, body).unwrap_or_else(|err| panic!("raw entry: {err}"));
    builder.into_inner().unwrap_or_else(|err| panic!("finish tar: {err}"))
}

#[test]
fn tar_xz_members_are_listed_and_staged() {
    let root = temp_root("ms-download-xz-");
    let lib = content(200_000, 11);
    let archive = root.path().join("pkg.tar.xz");
    write(&archive, &xz_bytes(&tar_bytes(&lib)));
    assert_eq!(list_members(&archive, ArchiveKind::TarXz).ok(), Some(tar_listing(&lib)));
    let out = root.path().join("out");
    let pairs = [("pkg/lib.so", out.join("lib.so"))];
    let staged = stage_members(&archive, ArchiveKind::TarXz, &wanted(&pairs)).unwrap_or_else(|err| panic!("stage: {err}"));
    assert_eq!(staged, vec![StagedMember { archive_path: "pkg/lib.so".to_owned(), size: len_u64(&lib), sha256: sha256_hex(&lib) }]);
    assert_eq!(read(&out.join("lib.so.tmp")), lib);
}

#[test]
fn concatenated_xz_streams_decode_as_one_tar() {
    let root = temp_root("ms-download-xz-");
    let lib = content(30_000, 12);
    let plain = tar_bytes(&lib);
    let (head, tail) = plain.split_at(1024);
    let archive = root.path().join("pkg.tar.xz");
    write(&archive, &[xz_bytes(head), xz_bytes(tail)].concat());
    assert_eq!(list_members(&archive, ArchiveKind::TarXz).ok(), Some(tar_listing(&lib)));
}

/// The members all precede the tar end marker, so only the check after it notices the damage.
#[test]
fn a_tar_xz_without_its_footer_is_refused_and_nothing_stays_staged() {
    let root = temp_root("ms-download-xz-");
    let lib = content(5_000, 13);
    let packed = xz_bytes(&tar_bytes(&lib));
    let archive = root.path().join("cut.tar.xz");
    write(&archive, &packed[..packed.len() - 12]);
    let out = root.path().join("out");
    let pairs = [("pkg/lib.so", out.join("lib.so"))];
    let err = stage_members(&archive, ArchiveKind::TarXz, &wanted(&pairs)).err();
    assert!(matches!(err, Some(UnpackError::TarRead { .. })), "{err:?}");
    assert_no_staging(&out);
    let err = list_members(&archive, ArchiveKind::TarXz).err();
    assert!(matches!(err, Some(ListError::Read(UnpackError::TarRead { .. }))), "{err:?}");
}

#[test]
fn a_stream_that_is_not_xz_is_a_typed_error() {
    let root = temp_root("ms-download-xz-");
    let junk = root.path().join("junk.tar.xz");
    write(&junk, b"not an archive at all");
    let out = root.path().join("out");
    let pairs = [("m.bin", out.join("m.bin"))];
    let err = stage_members(&junk, ArchiveKind::TarXz, &wanted(&pairs)).err();
    assert!(matches!(err, Some(UnpackError::TarRead { .. } | UnpackError::TarEntry { .. })), "{err:?}");
    assert_no_staging(&out);
}

#[test]
fn a_stream_over_the_decoder_memory_limit_is_refused() {
    let root = temp_root("ms-download-xz-");
    let archive = root.path().join("pkg.tar.xz");
    write(&archive, &xz_bytes(&tar_bytes(b"x")));
    let open = || File::open(&archive).unwrap_or_else(|err| panic!("open: {err}"));
    let err = list_tar_xz(open(), 1).err();
    assert!(matches!(err, Some(ListError::Read(UnpackError::TarRead { .. } | UnpackError::TarEntry { .. }))), "{err:?}");
    assert!(list_tar_xz(open(), XZ_MEMORY_LIMIT_KB).is_ok());
}

#[test]
fn an_unsafe_tar_member_refuses_the_listing() {
    let root = temp_root("ms-download-xz-");
    for name in [b"../evil.bin".as_slice(), b"/etc/evil.bin", b"a/../../evil.bin"] {
        let archive = root.path().join("evil.tar.xz");
        write(&archive, &xz_bytes(&tar_with_raw_name(name, b"payload")));
        let err = list_members(&archive, ArchiveKind::TarXz).err();
        let expected = String::from_utf8_lossy(name).into_owned();
        assert!(matches!(&err, Some(ListError::UnsafeMemberPath { member }) if *member == expected), "{err:?}");
    }
}

// The size cap on tar extension headers (`tar_guard.rs`).

/// A tar block holding a header of `entry_type` announcing `size` body bytes (GNU format, so
/// the `tar` crate recognizes extension headers), checksum set.
fn raw_header(entry_type: tar::EntryType, name: &str, size: u64) -> Vec<u8> {
    let mut header = tar::Header::new_gnu();
    header.set_path(name).unwrap_or_else(|err| panic!("set_path: {err}"));
    header.set_entry_type(entry_type);
    header.set_size(size);
    header.set_mode(0o644);
    header.set_cksum();
    header.as_bytes().to_vec()
}

/// `body` padded with zeros to a whole number of tar blocks.
fn padded(body: &[u8]) -> Vec<u8> {
    let mut out = body.to_vec();
    out.resize(body.len().div_ceil(512) * 512, 0);
    out
}

/// A tar stream: a regular `first.txt`, then an `entry_type` header announcing `announced` bytes
/// with only `body` actually following it, then the member it describes (`last.txt` by its own
/// header) and the end marker.
fn tar_with_extension(entry_type: tar::EntryType, announced: u64, body: &[u8]) -> Vec<u8> {
    let mut out = raw_header(tar::EntryType::Regular, "first.txt", 5);
    out.extend(padded(b"first"));
    out.extend(raw_header(entry_type, "@LongLink", announced));
    out.extend(padded(body));
    out.extend(raw_header(tar::EntryType::Regular, "last.txt", 4));
    out.extend(padded(b"last"));
    out.extend([0_u8; 1024]);
    out
}

/// Every archive kind's bytes of the tar stream `plain`, with the file name to store them under.
fn every_tar_kind(plain: &[u8]) -> Vec<(ArchiveKind, &'static str, Vec<u8>)> {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(plain).unwrap_or_else(|err| panic!("gz: {err}"));
    let gz = gz.finish().unwrap_or_else(|err| panic!("gz finish: {err}"));
    let zst = zstd::stream::encode_all(plain, 1).unwrap_or_else(|err| panic!("zstd: {err}"));
    vec![(ArchiveKind::TarGz, "pkg.tar.gz", gz), (ArchiveKind::TarZst, "pkg.tar.zst", zst), (ArchiveKind::TarXz, "pkg.tar.xz", xz_bytes(plain))]
}

#[test]
fn an_oversized_tar_extension_header_is_refused_for_every_tar_kind() {
    let root = temp_root("ms-download-tarcap-");
    let over = TAR_EXTENSION_MAX_BYTES + 1;
    for (entry_type, kind) in [(tar::EntryType::GNULongName, TarExtensionKind::GnuLongName), (tar::EntryType::GNULongLink, TarExtensionKind::GnuLongLink), (tar::EntryType::XHeader, TarExtensionKind::PaxLocal)] {
        // Only the header is there: the refusal must come before any of the body is read.
        let plain = tar_with_extension(entry_type, over, b"");
        for (archive_kind, name, bytes) in every_tar_kind(&plain) {
            let archive = root.path().join(name);
            write(&archive, &bytes);
            let expected = TarExtensionTooLarge { kind, size: over, limit: TAR_EXTENSION_MAX_BYTES };
            let listed = list_members(&archive, archive_kind).err();
            assert!(matches!(&listed, Some(ListError::Read(error)) if error.tar_extension_too_large() == Some(&expected)), "{archive_kind:?} {kind:?}: {listed:?}");
            let out = root.path().join("out");
            let pairs = [("last.txt", out.join("last.txt"))];
            let staged = stage_members(&archive, archive_kind, &wanted(&pairs)).err();
            assert!(matches!(&staged, Some(error @ UnpackError::TarEntry { .. }) if error.tar_extension_too_large() == Some(&expected)), "{archive_kind:?} {kind:?}: {staged:?}");
            assert_no_staging(&out);
        }
    }
}

#[test]
fn an_extension_header_at_the_cap_and_real_long_names_pass() {
    let root = temp_root("ms-download-tarcap-");
    // A GNU long name exactly at the cap: allowed, and the member after it is listed under it.
    let mut long_name = vec![b'n'; usize::try_from(TAR_EXTENSION_MAX_BYTES).unwrap_or(1) - 1];
    long_name.push(0);
    let plain = tar_with_extension(tar::EntryType::GNULongName, TAR_EXTENSION_MAX_BYTES, &long_name);
    let archive = root.path().join("cap.tar.gz");
    let (_, _, gz) = every_tar_kind(&plain).swap_remove(0);
    write(&archive, &gz);
    let listed = list_members(&archive, ArchiveKind::TarGz).unwrap_or_else(|err| panic!("list: {err}"));
    let expected_name = String::from_utf8_lossy(&long_name[..long_name.len() - 1]).into_owned();
    assert_eq!(listed, vec![("first.txt".to_owned(), 5), (expected_name, 4)]);

    // `tar::Builder` writes a GNU long-name entry for a path over 100 bytes.
    let deep = format!("{}/lib.so", "d".repeat(150));
    let lib = content(3_000, 21);
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(len_u64(&lib));
    header.set_mode(0o644);
    builder.append_data(&mut header, &deep, lib.as_slice()).unwrap_or_else(|err| panic!("entry: {err}"));
    let plain = builder.into_inner().unwrap_or_else(|err| panic!("finish tar: {err}"));
    for (archive_kind, name, bytes) in every_tar_kind(&plain) {
        let archive = root.path().join(name);
        write(&archive, &bytes);
        assert_eq!(list_members(&archive, archive_kind).ok(), Some(vec![(deep.clone(), len_u64(&lib))]), "{archive_kind:?}");
        let out = root.path().join("out");
        let pairs = [(deep.as_str(), out.join("lib.so"))];
        let staged = stage_members(&archive, archive_kind, &wanted(&pairs)).unwrap_or_else(|err| panic!("{archive_kind:?}: {err}"));
        assert_eq!(staged[0].sha256, sha256_hex(&lib));
    }
}

/// The guard must stay in step with the `tar` crate past a PAX `size` override and a GNU sparse
/// member with an extension block: an oversized long name AFTER them is still caught, which it
/// would not be if the guard had lost its place in the stream.
#[test]
fn the_guard_follows_pax_sizes_and_sparse_extension_blocks() {
    let over = TAR_EXTENSION_MAX_BYTES + 7;

    // PAX `x` whose `size=600` overrides the next member's header size of 0.
    let record = b"12 size=600\n";
    let mut pax = raw_header(tar::EntryType::XHeader, "pax", len_u64(record));
    pax.extend(padded(record));
    pax.extend(raw_header(tar::EntryType::Regular, "big.bin", 0));
    pax.extend(padded(&content(600, 3)));

    // GNU sparse member: 512 stored bytes at offset 0, one (empty, last) extension block.
    let mut header = tar::Header::new_gnu();
    header.set_path("sparse.bin").unwrap_or_else(|err| panic!("set_path: {err}"));
    header.set_entry_type(tar::EntryType::GNUSparse);
    header.set_size(512);
    header.set_mode(0o644);
    let gnu = header.as_gnu_mut().unwrap_or_else(|| panic!("a new_gnu header is GNU"));
    gnu.sparse[0].set_offset(0);
    gnu.sparse[0].set_length(512);
    gnu.set_real_size(512);
    gnu.set_is_extended(true);
    header.set_cksum();
    let mut sparse = header.as_bytes().to_vec();
    sparse.extend(tar::GnuExtSparseHeader::new().as_bytes());
    sparse.extend(content(512, 4));

    for (label, prefix) in [("pax", pax), ("sparse", sparse)] {
        let mut plain = prefix.clone();
        plain.extend(tar_with_extension(tar::EntryType::GNULongName, over, b""));
        let mut archive = TarArchive::new(TarExtensionGuard::new(plain.as_slice(), TAR_EXTENSION_MAX_BYTES));
        let mut entries = archive.entries().unwrap_or_else(|err| panic!("{label}: {err}"));
        let first = entries.next().unwrap_or_else(|| panic!("{label}: no member")).unwrap_or_else(|err| panic!("{label}: {err}"));
        assert_eq!(first.size(), if label == "pax" { 600 } else { 512 }, "{label}: the tar crate read the same member");
        drop(first);
        let second = entries.next().unwrap_or_else(|| panic!("{label}: no second member")).unwrap_or_else(|err| panic!("{label}: {err}"));
        assert_eq!(second.path().unwrap_or_else(|err| panic!("{err}")).to_string_lossy(), "first.txt", "{label}");
        drop(second);
        let refused = entries.next().unwrap_or_else(|| panic!("{label}: the stream ended early"));
        let error = refused.err().unwrap_or_else(|| panic!("{label}: the oversized long name passed"));
        let refusal = error.get_ref().and_then(|inner| inner.downcast_ref::<TarExtensionTooLarge>());
        assert_eq!(refusal, Some(&TarExtensionTooLarge { kind: TarExtensionKind::GnuLongName, size: over, limit: TAR_EXTENSION_MAX_BYTES }), "{label}");

        // The same prefix without the oversized header reads to the end with the guard in place.
        let mut plain = prefix;
        plain.extend([0_u8; 1024]);
        let mut archive = TarArchive::new(TarExtensionGuard::new(plain.as_slice(), TAR_EXTENSION_MAX_BYTES));
        let count = archive.entries().unwrap_or_else(|err| panic!("{err}")).inspect(|entry| {
            if let Err(err) = entry {
                panic!("{label}: {err}");
            }
        }).count();
        assert_eq!(count, 1, "{label}");
    }
}

#[test]
fn a_small_guard_limit_refuses_a_builder_long_name() {
    let deep = format!("{}/lib.so", "d".repeat(150));
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(1);
    header.set_mode(0o644);
    builder.append_data(&mut header, &deep, b"x".as_slice()).unwrap_or_else(|err| panic!("entry: {err}"));
    let plain = builder.into_inner().unwrap_or_else(|err| panic!("finish tar: {err}"));
    let mut archive = TarArchive::new(TarExtensionGuard::new(plain.as_slice(), 100));
    let error = archive.entries().unwrap_or_else(|err| panic!("{err}")).next().and_then(Result::err).unwrap_or_else(|| panic!("a 158-byte long name passed a 100-byte limit"));
    let refusal = error.get_ref().and_then(|inner| inner.downcast_ref::<TarExtensionTooLarge>());
    assert!(matches!(refusal, Some(TarExtensionTooLarge { kind: TarExtensionKind::GnuLongName, limit: 100, .. })), "{error}");
}
