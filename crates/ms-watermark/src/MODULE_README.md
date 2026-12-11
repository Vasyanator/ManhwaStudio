# Module: crates/ms-watermark/src (crate `ms-watermark`)

## Purpose
The single owner of watermark TEMPLATES: what a template library is, how a found copy is
offered to it, how the mark colour `m` and opacity `a` follow from it, how its previews look,
how it is stored, and how it is BUILT: the pick rules (size, light / dark side, context), the
initial frame from 2-4 picks, the uniform-background search of a page and library growth, and how
a template's copies are DETECTED on any background, page by page, and how one detected copy is
REMOVED (class, blend inversion or uniform fill of its source pixels). A copy of the mark over a background `bg` is modelled as
`O = m + (1 − a)·bg` per pixel and channel; `m` and `a` are the least-squares fit over every
accepted copy. The maths authority is the prototype in `dev-docs/watermark_blend_inversion/`
(`fast/wmfast.py` `Library`, `ch41/wmgen.py` `estimate_template`).

## Architecture
Level 1 of the workspace: depends only on `ms-atomic-file` (atomic writes, staging rename,
directory fsync) and `ms-raster` (preview box downscale; removal's straight-alpha over and
square dilation) among `ms-*` crates (third party:
`rustfft` for the detection's matched map). GUI-free, no i18n, no logging, no threads of its
own (the CPU-bound alignment, prefilter, fits and detection use rayon's global pool;
removal is single-threaded per copy):
errors are typed and carry their context; the caller logs and localizes. Consumer:
`ms-tab-cleaning` (the «Водяные знаки» tool), which runs every store call, build and scan on a
worker thread and decodes ONE page at a time.

```text
CopyWindow (window + bg) -> Library::offer -> OfferOutcome   (groups: exact f64 sums)
Library::template -> Template { m, a } -> render_previews -> TemplatePreviews
TemplateStore: list / load / create / save_library / rename / delete   (<root>/<id>/, format 1)

build:  PickInput×2-4 -> build_initial -> InitialBuild { library (picks offered), origins }
extend: Library::template -> SearchTemplate::new -> scan_page (per page) -> FoundCopy[]
        -> grow (pool, flattest first) -> Library::template
detect: Template -> DetectTemplate::new -> detect_page(page, next page) -> PageDetections
        -> drop_seam_duplicates (consecutive pages, earlier page wins)
remove: Template + RemovalArea (working page P = clean over source, window ± REMOVAL_MARGIN)
        -> classify -> Classification -> RemovalParams::default_for -> remove_copy
        -> RemovalPatch { R(P), written }
```

## Files and submodules
- `lib.rs`: crate root, lints, re-exports.
- `geometry.rs`: `PageKey` (opaque chapter + page), `PxRect`, `Frame`,
  `PickBackground::from_background` (the one light / dark rule: channel mean > 128).
- `constants.rs`: every engine constant with its recorded rationale.
- `library.rs`: `Library`, `LibraryConstants`, `BgGroup`, `RefRecord`, `CopyWindow`,
  `OfferOutcome`, `LibraryError`, `LibraryWarning`. Tests in `library/tests.rs`.
- `template.rs`: the least-squares solve and `Template` (masks, per-channel opacity maxima),
  `TemplateError`; `Template::from_parts` (validated raw arrays, `TemplatePartsError`).
- `preview.rs`: `render_previews` (mark over grey 128; normalized channel-mean opacity).
- `store/mod.rs`: `TemplateStore` and its types; `store/format.rs`: `template.json`;
  `store/sums.rs`: the binary sums file. Tests in `store/tests.rs`.
- `median.rs`: the exact per-channel u8-histogram median (numpy even-count averaging), the one
  background-median rule (copy bg over the outside mask, pick bg over the border ring).
- `pick.rs`: `PickCrop`, `classify_pick`, `validate_pick_rect`, `pick_context_rect`,
  `PickError`.
- `initial.rs`: `build_initial` with `PickInput`, `InitialBuild`, `PickAlignment`,
  `BuildError`, `BuildWarning`. Tests in `initial/tests.rs`.
- `search/`: `mod.rs` (`SearchTemplate`, `scan_page`, `FoundCopy`, `FoundVerdict`, `PageScan`,
  `ScanError`, `SearchSetupError`, banding, flatness verdict), `prefilter.rs` (integral images,
  rectangle choice, the three necessary conditions), `fit.rs` (two-pass direct fit), `nms.rs`
  (suppression among candidates). Tests in `search/tests.rs`.
- `grow.rs`: `grow`, `GrowthReport`. Tests in `grow/tests.rs`.
- `detect/`: `DetectTemplate`, `detect_page`, `Detection`, `CellVerdict`, `GridCell`,
  `PageDetections`, `DetectError`, `DetectSetupError`, `drop_seam_duplicates`; its own
  `MODULE_README.md` holds the contracts.
- `remove/`: `classify`, `remove_copy`, `RemovalArea`, `RemovalParams`, `RemovalPatch`,
  `Classification`, `CopyClass`, `RemovalError`; its own `MODULE_README.md` holds the contracts.
- `test_fixture.rs` (tests only): the procedural mark over flat backgrounds.
- `test_page.rs` (tests only): synthetic 690 px pages (white, black, coloured, textured
  patches) with a mixed-colour mark, the standard picks and build.
- `../examples/build_template.rs`: developer tool running the whole build on a chapter folder
  with prototype-format picks and printing the golden-run numbers (not part of the app).
- `../examples/detect_chapter.rs`: developer tool running the detection over the golden
  chapters with the prototype's `.npy` templates and comparing with `detect-golden.json`.

## Contracts and invariants
- **Offer order** (`Library::offer`): frame and background check (errors), then `Duplicate`
  (same chapter AND page, `|Δx|`, `|Δy|` ≤ `same_pos`), then the FIRST group in creation order
  within `bg_tol` in every channel (first match, not nearest), then `Full` at `n_cap` (or
  `GroupLimit` when no group matches and `MAX_GROUPS` = 32 exist; callers count it as full), then
  accumulation (`n`, running-mean bg, `Sx`, `Sxx`, `Sy += O − bg`, `Sxy += (O − bg)·bg`). Every
  refusal leaves the library unchanged. Refs are append-only.
- **Grouping loses nothing**: the template is exactly the OLS over every accepted copy (tested to
  1e-9). `template()` refuses an empty library and a background standard deviation below
  `min_bg_spread` (or zero) in any channel.
- **Stored vs engine constants**: `LibraryConstants` (offer semantics) are stored per library
  and used as stored; everything else in `constants.rs` is an engine constant, never stored.
- **Frame** is fixed at creation (`1..=MAX_FRAME_SIDE` per side) and immutable; a window of
  another size is `FrameMismatch`, a library of another frame is never saved into a template.
- **Numerics**: regression sums f64, accumulated in the prototype's operation order; `m` / `a`
  f32 (rounded from the f64 solution).
- **On-disk format 1**, `<root>/<id>/` (`id` = UUID v4 simple form, also the folder name):
  - `template.json` — THE commit point, written last and atomically:
    `{format:1, id, name, revision, frame{w,h}, constants{bg_tol,n_cap,min_bg_spread,same_pos},
    sums{file,sha256}, groups[{bg,n,sx,sxx}], refs[{chapter,page,x,y,kind:"pick"|"auto",bg,group,file}]}`;
  - `sums-N.bin` — magic `MSWMSUM\0`, u32 version 1, h, w, groups, then per group `Sy`, `Sxy`
    (`h·w·3` f64 LE each); exact length, SHA-256 and finiteness are checked on every read;
  - `refs/NNNNN.png` — raw windows, named by ref index, append-only;
  - `preview_mark.png`, `preview_alpha.png` — derived, rewritten on every save, ignored when
    broken. `m` / `a` are never stored.
- **Write order of a save**: new ref PNGs, `sums-{rev+1}.bin`, previews, `template.json`
  (`revision + 1`, durable), then the old sums file is removed best effort (a failure is
  reported in `TemplateSummary::stale_files`, never as an error). Create writes into
  `.staging-<uuid>/` and renames it in; delete renames to `.trash-<uuid>/` first; both
  fsync the root after their rename. `list`
  sweeps staging / trash folders and unreferenced sums files older than one hour.
- **Damage is contained**: `list` reads and validates `template.json` ONLY (the summary needs
  nothing else): a corrupt document is `ListEntry::Broken`; a corrupt sums file (or checksum)
  still lists as `Ok` and is caught by `load` (`Corrupt`), so a consumer meets it when it opens
  the template. Either way `load`, `save_library` and `rename` refuse it without a byte changed,
  and only `delete` removes it. An unknown `format` is `UnsupportedFormat`.
- **Every stored library yields a template**: create and save refuse one that does not.
- **Offer semantics are range-checked** (`LibraryConstants::is_valid`: `bg_tol`,
  `min_bg_spread` in `(0, 255]`, `n_cap ≥ 1`, `same_pos ≤ MAX_FRAME_SIDE`): `Library::new`
  refuses others (`BadConstants`), a stored document with others is `Corrupt { BadConstants }`.
- **A loaded library is saved back, never created**: its refs carry files, not windows, so
  `create` refuses it with `MissingRefWindow` before touching the disk; extend a template with
  `load` -> grow a clone -> `save_library(id, revision, ..)`.
- The pre-rework `watermark_library/` folder is never read.
- **Build** (`build_initial`, explore-algo S1): 2-4 picks with at least one light and one dark;
  the reference is the FIRST light pick in caller order; `pick_origins` / `pick_alignments`
  and `pick_offers` have one entry per pick (`pick_offers[i]` is `None` for a light fit
  outlier, dropped as in the prototype and reported as `PickFitOutlier`). The caller cuts each pick's context
  with `pick_context_rect` (a smaller one is `ContextMismatch`, never cropped silently).
  Failure order: count, rects and contexts, sides, reference mark (none / cut), alignment
  (`PicksDisagree`: light NCC < 0.9, dark edge NCC < 0.6, or the ±40 border), edge trim,
  frame size, outside mask, template.
- **Search** (`scan_page`, S3): candidates `rms < 4`, `sig > 3`; NMS radius `h/2 × w/2`;
  pool when `flat_std < 1` and `flat_max ≤ 10` around the FITTED background; a found copy
  carries the outside-median background it is offered with and, for `Pool`, its window. The
  prefilter (frame strips + largest interior outside rectangles, `PREFILTER_MAX_RECTS`) only
  drops positions that cannot pass the pool test, so every pool copy survives; past
  `MAX_SURVIVORS_PER_PAGE` the page is `PrefilterIneffective`. A page smaller than the frame is
  an empty scan.
- **Scan memory is bounded**: one band of integral images is at most `INTEGRAL_BAND_BYTES`
  (64 MiB): `(rows + 1)·(width + 1)·48` bytes, so a band holds `64 MiB / ((width + 1)·48) − 1`
  page rows — 2022 rows at width 690, 1744 at 800, 872 at 1600; bands overlap by `h − 1` rows
  (a 690 × 16000 page with a 177 px high frame scans in 9 bands). A page whose smallest band
  (`h` rows) does not fit is `PageTooWideForBudget` (with h = 177 above width 7853; with the
  largest frame, h = 1100, above width 1268); a failed allocation is `OutOfMemory`, never an
  abort. At most `MAX_SURVIVORS_PER_PAGE + 1` survivor positions are stored (collection stops
  there), and `cancel` is checked per prefilter row and per 4096 fits.
- **Growth** (`grow`): pool copies flattest first, at most `MAX_POOL`, all-or-nothing
  validation before the first offer; one pass.
- **Numerics of the build**: f64 everywhere; two-pass direct fit (never `ΣD² − (ΣD·om)²/K`);
  `sse0` from exact integer sums; Sobel with scipy `reflect`; ties in every integer search
  keep the first offset in `dy`, then `dx` order. Golden parity: the ch41 and ch144 prototype
  templates are reproduced bit-exactly in f32 (example `build_template`).
- **Deviations from the prototype**: per page, not a stitched strip (windows never cross a
  page seam; the edge trim uses each pick's page); a pick's background is its border-ring
  median, not `crop[0, 0]`; the reference's mark checks run before the alignment; positions
  failing the prefilter's frame tests never become candidates (one prototype "not flat" reject
  per golden chapter disappears; the pool is unchanged).

- **Detection** (`detect/MODULE_README.md`): per page with the next page's top rows as
  context (same width only); only copies whose refined origin lies on the page are returned
  (their window may extend into the next page); consecutive pages go through
  `drop_seam_duplicates` (earlier page wins). Each record carries the refined origin, the
  verdict numbers and one `CellVerdict` per kept cell of `cell_grid()`, everything a later
  cleaning step needs. A page smaller than the frame is an empty result. Golden parity: the
  four prototype chapters give identical copy sets (example `detect_chapter`).
- **Flatness has one rule** (`initial::is_flat` over `flat_stats` / `flat_stats_of`): the pick
  warning, the search's pool verdict and the removal's uniform class all call it.
- **Removal** (`remove/MODULE_README.md`): restores the caller's WORKING PAGE `P` (the clean
  over the source, the composite detection searches) inside the caller-cut area, writes only the
  mark (inversion) or the dilated mark (fill); the final pixel (`lerp(P, R(P), keep)`) is the
  consumer's.

## Known gaps
- **Concurrent writers across processes: last commit wins.** `save_library` / `rename` check
  the revision when they start, not at the commit, and no lock spans the save. Two app
  processes saving (or renaming) the same template at the same moment can both pass the check
  and both report success: the later `template.json` commit wins and the other process's update
  is silently lost (its new ref PNGs may be overwritten or left unreferenced). Inside one
  process the cleaning tool runs store jobs one at a time, so this cannot happen there. A
  per-template cross-process lock with the revision re-checked under it would remove the gap.
- **Saturated backgrounds** (pure 0 / 255) clip compression noise to one side, which may bias
  the regression there (prototype side finding, unmeasured).

- **Dark re-alignment is weak** (prototype parity, `G:157-168`): it picks the offset whose
  opacity estimate is smoothest. With two background levels a misaligned dark copy blends two
  shifted opacity maps, which for a mark of UNIFORM colour is never rougher (triangle
  inequality), so the search can drift to the ±`REALIGN_DARK` border; it works when the mark
  mixes colours (an outline), as on the golden marks (every golden re-alignment was (0, 0)).
- **Unmeasured survivor bound**: `MAX_SURVIVORS_PER_PAGE` and the band budget are reasoned, not
  measured on chapters with many flat-bordered textures.
- `grow` drops pool copies past `MAX_POOL` without listing them, and the caller holds every
  page's pool windows until `grow`; both bounds are far above real chapters.

## Editing map
- Offer semantics or group sums: `library.rs` (and the sums layout in `store/sums.rs`).
- Template maths or masks: `template.rs`; thresholds: `constants.rs`.
- Pick rules: `pick.rs`; the initial frame and alignment: `initial.rs`.
- Detection thresholds: `constants.rs` (detection section); its maths: `detect/`.
- Search conditions or speed: `search/` (`fit.rs` closed form, `prefilter.rs` necessary
  conditions, `nms.rs`, banding in `mod.rs`); growth order: `grow.rs`.
- Preview look: `preview.rs`.
- Removal maths, classes, parameter ranges: `remove/mod.rs`, `constants.rs` removal section.
- Stored document shape: `store/format.rs` (a shape change needs a new `format` number);
  folder operations, sweeps, error types: `store/mod.rs`.
