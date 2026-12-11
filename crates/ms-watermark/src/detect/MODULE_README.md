# Module: crates/ms-watermark/src/detect

## Purpose
Detection of a watermark template's copies on ANY background (art, text, flat), one decoded
page at a time: the port of the prototype's `G:detect` (`dev-docs/watermark_blend_inversion/
ch41/wmgen.py:280-365`; exact port spec `dev-docs/watermark_blend_inversion/detect/
explore-algo-result.md`). Its record of a copy is the input of a later cleaning step, which is
NOT here.

## Architecture
```text
Template -> DetectTemplate::new  (M = hp(mean_c m), A = hp(mean_c a), ΣM², ΣA², ΣMA, cell grid)
page (+ next page's top rows) -> matched map (FFT blocks) -> candidates (peaks)
   -> verdict per candidate (rayon) -> accept tests -> overlap removal -> PageDetections
consecutive pages: drop_seam_duplicates(previous, previous_height, &mut next)
```
Pure computation: no I/O, no logging, rayon's global pool only, `cancel` per FFT block and per
`DETECT_CANDIDATE_BATCH` candidates.

## Files
- `mod.rs`: public types (`DetectTemplate`, `GridCell`, `Detection`, `CellVerdict`,
  `PageDetections`, `DetectError`, `DetectSetupError`), template preparation, `PageRows`
  (page + context rows, luminance), `detect_page` orchestration, accept tests, overlap removal.
- `gauss.rs`: the scipy-exact high-pass (hard-coded weights, outermost-pair-first order,
  `nearest`); `Band` evaluates any rows of a page from a luminance band.
- `matched.rs`: block plan (5-smooth FFT sides, `DETECT_BLOCK_BYTES`), kernel spectrum
  `conj(FFT2(M − i·A))`, overlap-save giving `OM + i·OA` per origin, the f32 map.
- `peaks.rs`: separable sliding maximum, peak test, greedy suppression (ties row-major).
- `verdict.rs`: cell state of one window (window-local high-pass), ±2 refinement, ±5 side
  windows, numpy median.
- `seam.rs`: the overlap rule and `drop_seam_duplicates`.
- `tests.rs`: synthetic tests (own sharp two-colour mark built with `Template::from_parts`).

## Contracts and invariants
- **Per page with forward context.** `detect_page(t, page, next, cancel)` appends the first
  `h + DETECT_CONTEXT_EXTRA_ROWS + h / 3` rows of `next` when it has the page's width (otherwise
  no context; `PageDetections::context_rows` says how many). A detection is returned only when
  its refined origin lies on the page (`y < page height`); its window may extend into the next
  page (`Detection::extends_below`; consumers clip). Candidates that cannot be refined onto the
  page get no verdict.
- **Seams: the earlier page wins.** Callers run `drop_seam_duplicates(frame, &prev_raw,
  prev_h, &mut next)` over consecutive pages in order, `prev_raw` being page `i`'s list exactly
  as `detect_page` returned it (not the already filtered one); it drops copies of `next`
  overlapping (strip coordinates, `|Δy| < h && |Δx| < w`) a copy of `prev_raw`. Only the next
  page is context, so a window never reaches past page `i + 1` (even when that page is shorter
  than the frame) and comparing adjacent pages is enough.
- **Record completeness** (for cleaning): refined origin, `median`, `side`, `agree`,
  `informative`, the candidate's `matched` value, and `cells`: one `CellVerdict { score,
  informative }` per KEPT cell in `DetectTemplate::cell_grid()` order (grid cells in frame px).
- **Confidence** has one owner, `Detection::confidence()`: the agreement share `agree` clamped
  to `0..=1` (at least `AGREE_MIN` for every accepted copy). Consumers show it, never derive a
  score of their own from the other fields.
- **Accept** (`G:357-358`): `MED_MIN ≤ med ≤ MED_MAX`, `med − side ≥ PEAK_MIN`,
  `side ≤ SIDE_MAX`, `agree ≥ AGREE_MIN`, `informative ≥ INFO_MIN · kept`. Overlap removal over
  the page's accepted verdicts: most informative first, then lowest side (stable, candidate
  order); output sorted by `(y, x)`, pairwise non-overlapping.
- **Small pages**: a page narrower than the frame, or shorter together with its context, is an
  empty result, never an error.
- **Memory**: one FFT block within `DETECT_BLOCK_BYTES`, or the smallest block (frame height)
  up to `DETECT_BLOCK_HARD_BYTES` (`PageTooWideForBudget` beyond it), which covers every page
  and frame the build search scans (tested); verdict tasks bounded by `DETECT_VERDICT_BYTES`,
  each reusing one window buffer set; the f32 map, its row-maximum map, the raw peaks (at most
  one per origin) and every list are allocated with `try_reserve` (`OutOfMemory`, never an
  abort). Candidate suppression is linear (bucket grid).
- **Cancel**: per FFT block, per row / column task of the peak search, around the sort, per
  65536 suppressed peaks and per `DETECT_CANDIDATE_BATCH` verdicts.
- **Setup**: `NoDetail` when `ΣA² = 0` or no cell has energy; `TooFewCells` below
  `MIN_INFORMATIVE_CELLS` kept cells.
- **Numerics**: f64 throughout, the map and the record rounded to f32. The high-pass is
  bit-exact with scipy 1.15 (tested); FFT and sums are not numpy's operation order. Golden
  parity (example `detect_chapter`): identical copy sets on the four prototype chapters, record
  numbers within 6e-8 (f32 rounding).

## Deviations from the prototype
- per page with next-page context instead of one stitched strip; no backward context, so a
  copy whose ±2 refinement or −5 side window would need the previous page's rows is judged
  without them (none on the golden chapters);
- page-wide high-pass, not per 6000-row chunk (no chunk-edge artefacts);
- candidate ties row-major (the prototype's quicksort order is unspecified);
- across a seam the earlier page wins instead of the strip-wide `(−informative, side)` order;
- a cell with `ΣAb² = 0` or `WW = 0` is not informative (undefined in the prototype).

## Known gaps
- A single-colour mark (`m` proportional to `a`) makes the matched response ill-conditioned over
  a background of the mark's colour (`WW → 0`); the prototype has the same property. Real marks
  with an outline are not affected.
- Seam behaviour is measured on two seam-crossing copies only (ch41).

## Editing map
- Thresholds: `../constants.rs` (detection section). Context size: `DETECT_CONTEXT_EXTRA_ROWS`.
- Map maths or memory: `matched.rs`; high-pass: `gauss.rs` (keep the scipy bit test green).
- Candidate rule: `peaks.rs`; cell maths or refinement: `verdict.rs`; seam rule: `seam.rs`.
- Record fields and `Detection::confidence`: `mod.rs`, consumed by `ms-tab-cleaning`.
