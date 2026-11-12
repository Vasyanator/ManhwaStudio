/*
File: crates/ms-text-render/src/test_fixtures.rs

Purpose:
Test-only owner of the repository-tracked "caller font" fixture the unit tests of this crate
load: one path, so a fresh clone runs every test and a move of the file is one edit.

Key functions:
- caller_font_path(): Arimo Regular, tracked as the bundled typesetting font
  `fonts/простой V2.ttf`.
- with_table_u16(): test-only font surgery (one big-endian `u16` of one sfnt table), used to
  derive siblings of the fixture (a Bold or Italic face of its family, a same-face copy).

Notes:
- Why Arimo and not the `fonts/ui` stack: the registry, pool and degrade tests need a font
  that is NOT part of the bundled base database and has no other face of its family (an
  upright-only caller font). Every `fonts/ui` family is in the base, and Noto Sans even
  ships its Bold there. Arimo also keeps the tests' recorded geometry: it is the metric
  source of Liberation Sans 2.x, the untracked fixture these tests were written against.
- The characterization matrices use the `fonts/ui` stack on purpose (`characterization.rs`).
*/

use std::path::PathBuf;

/// Path of the tracked caller-font fixture (Arimo Regular: Latin, Cyrillic, Greek, Hebrew;
/// GPOS pair kerning such as `AV`; one upright face, family outside the bundled base).
///
/// Resolved from `CARGO_MANIFEST_DIR` (this crate sits two levels below the repository
/// root). Tests read it and fail loudly when it is missing: it is tracked, so absence
/// means a broken checkout, not an optional fixture.
pub(crate) fn caller_font_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fonts/простой V2.ttf")
}

/// Copy of `bytes` (a plain sfnt, not a collection) with the big-endian `u16` at
/// `offset` inside table `tag` replaced by `value`. Test-only font surgery: fontdb
/// and the shapers do not verify table checksums, so the copy stays loadable.
pub(crate) fn with_table_u16(bytes: &[u8], tag: &[u8; 4], offset: usize, value: u16) -> Vec<u8> {
    let read_u16 = |at: usize| u16::from_be_bytes([bytes[at], bytes[at + 1]]);
    let read_u32 =
        |at: usize| u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    let table_count = usize::from(read_u16(4));
    let record = (0..table_count)
        .map(|index| 12 + 16 * index)
        .find(|record| &bytes[*record..*record + 4] == tag)
        .unwrap_or_else(|| panic!("the fixture must carry a {:?} table", String::from_utf8_lossy(tag)));
    let table_offset =
        usize::try_from(read_u32(record + 8)).expect("a table offset fits in usize");
    let mut patched = bytes.to_vec();
    patched[table_offset + offset..table_offset + offset + 2].copy_from_slice(&value.to_be_bytes());
    patched
}
