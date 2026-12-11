/*
File: crates/ms-watermark/src/lib.rs

Purpose:
Crate root of `ms-watermark`, the single owner of watermark templates: what a template library
is (a fixed frame, background groups with exact regression sums, accepted copies), how a copy
is offered to it, how the mark colour `m` and opacity `a` follow from it, its previews, and
its on-disk store, how one is built and detected, and how a detected copy is removed.

Main responsibilities:
- `geometry`: `PageKey`, `PxRect`, `Frame`, `PickBackground` (the light / dark rule).
- `constants`: the engine's constants with their recorded rationale.
- `library`: `Library`, `LibraryConstants`, `BgGroup`, `RefRecord`, `CopyWindow`, `offer`
  with `OfferOutcome`, `LibraryError`, `LibraryWarning`.
- `template`: `Template` and `TemplateError` (least squares over every accepted copy),
  `Template::from_parts` with `TemplatePartsError`.
- `preview`: `render_previews` -> `TemplatePreviews`.
- `store`: `TemplateStore` (format 1) and its types.
- `pick`: one pick's rules (`classify_pick`, `validate_pick_rect`, `pick_context_rect`).
- `initial`: `build_initial` (picks -> frame, origins, first library).
- `search`: `SearchTemplate`, `scan_page` (uniform-background copies of one page).
- `grow`: `grow` (offer the pool, flattest first).
- `detect`: `DetectTemplate`, `detect_page`, `drop_seam_duplicates` (copies on any
  background, per page with the next page as context).
- `median`: the exact per-channel background median.
- `remove`: `classify`, `remove_copy` (one detected copy: uniform / textured, cut, restored
  working-page pixels by blend inversion or uniform fill).

Contract:
GUI-free, no i18n, no logging, no threads of its own (the CPU-bound search, alignment and
detection use rayon's global pool): errors are typed and carry their context
for the caller to log and localize. The store does blocking file I/O; callers run it on a
worker thread. Detail: `MODULE_README.md` next to this file.
*/

#![warn(clippy::all)]
#![warn(clippy::pedantic)]

pub mod constants;
mod detect;
mod geometry;
mod grow;
mod initial;
mod library;
mod median;
mod pick;
mod preview;
mod remove;
mod search;
mod store;
mod template;

#[cfg(test)]
mod test_fixture;
#[cfg(test)]
mod test_page;

pub use detect::{CellVerdict, DetectError, DetectSetupError, DetectTemplate, Detection, GridCell, PageDetections, detect_page, drop_seam_duplicates};
pub use geometry::{Frame, PageKey, PickBackground, PxRect};
pub use grow::{GrowthReport, grow};
pub use initial::{BuildError, BuildWarning, InitialBuild, PickAlignment, PickInput, build_initial};
pub use library::{BgGroup, CopyWindow, Library, LibraryConstants, LibraryError, LibraryWarning, OfferOutcome, RefKind, RefRecord};
pub use pick::{PickCrop, PickError, classify_pick, pick_context_rect, validate_pick_rect};
pub use preview::{TemplatePreviews, render_previews};
pub use remove::{Classification, CopyClass, RemovalArea, RemovalError, RemovalParams, RemovalPatch, classify, remove_copy};
pub use search::{FoundCopy, FoundVerdict, PageScan, ScanError, SearchSetupError, SearchTemplate, scan_page};
pub use store::{CorruptReason, GroupSummary, ListEntry, StoreError, StoredTemplate, TemplateId, TemplateStore, TemplateSummary};
pub use template::{Template, TemplateError, TemplatePartsError};
