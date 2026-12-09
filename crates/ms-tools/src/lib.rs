/*
FILE HEADER (crates/ms-tools/src/lib.rs)
- Назначение: crate root of `ms-tools` — reusable UI/drawing tooling primitives that are
  not bound to a particular tab. Named directly by the binary as
  `ms_tools::`.
- Layer: ABOVE `ms-canvas` / `ms-widgets`, BELOW the tabs. This crate must never name
  `tabs`, `studio` or `launcher`; hosts drive the patch core through `PatchHost`.
- Экспорт:
  - `MaskBrush`: переиспользуемая кисть для рисования бинарной маски в `egui::ColorImage`
    (радиус, отрисовка курсора, штрихи по сегменту).
  - `mask_brush`: also the shared brush OWNER of the unified input system — `declarations()`
    (`brush.size` / `brush.smaller` / `brush.larger`, active under `BRUSH_ACTIVE`) and
    `MaskBrush::apply_input`. The studio registers the declarations once; brush hosts publish
    the context and call `apply_input`.
  - `paint_soft_line_mask` (+ `SoftDabTip`, `SoftDabSampling`): the ONE soft stroke-mask
    painter (hardness falloff, anti-aliased or pixel-centre sampling) of the Cleaning brushes and
    the Translation advanced-recognition brush.
  - `fill_polygon_spans`: re-export of `ms_raster::fill_polygon_spans`, the one even-odd
    scanline polygon rasterizer (PS-editor lasso, cleaning tools, the patch core). It lives in
    `ms-raster` (level 0) so lower crates can use it; this path is kept for existing callers.
  - `red_black_sor_sweeps` (inputs `SorProblem` + `SorSchedule`): the ONE red-black SOR kernel of
    the project. Shared by the cleaning tab's gradient fill and by the patch tool's membrane
    solve; a second implementation anywhere is a defect.
  - `overlay_pixel_for_final_color`: solves the DENSE overlay pixel that reproduces a desired
    final colour over a known, opaque backdrop at an alpha of at least the given coverage.
  - `png_wire`: the ONE codec of the region/mask PNGs exchanged over the AI backend wire
    (`encode_rgba_png`, unmultiplied RGBA8; `encode_mask_png_l8`; `decode_png_luma8` for
    returned masks) with the typed, text-free `PngWireError` / `PngDecodeError`. Callers map the
    errors onto their own localized messages.
  - `patch`: the host-neutral core of the «Заплатка» (patch) tool — selection, gesture, ROI
    geometry, the membrane solve and the outline painting, driven by a host through `PatchHost`.
    The core stops at `(page, rect, rgb, coverage)`; storage is the host's decision.
*/

#![warn(clippy::all)]

// The `ms-i18n` UI-string macros (`t!` / `tf!` / `tp!`), mounted crate-wide exactly as
// `src/lib.rs` mounts them for the binary: the patch tool's localized labels use the bare
// macro names the extraction tool emits and the key-validation test scans for.
#[macro_use]
extern crate ms_i18n;

pub mod mask_brush;
mod overlay_pixel;
pub mod patch;
pub mod png_wire;
mod sor;

pub use mask_brush::{BinaryMaskMut, BrushPainter, LineSegmentPx, MaskBrush, SoftDabSampling, SoftDabTip, brush_segment_footprint, paint_soft_line_mask};
pub use overlay_pixel::overlay_pixel_for_final_color;
pub use ms_raster::fill_polygon_spans;
pub use sor::{red_black_sor_sweeps, SorProblem, SorSchedule};
