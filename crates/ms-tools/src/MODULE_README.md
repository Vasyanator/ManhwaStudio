# Module: crates/ms-tools/src (crate `ms-tools`)

## Purpose
This directory contains shared tool code that is useful across UI tools but does not belong to a
single tab: low-level primitives (mask brush, polygon rasterization, the SOR kernel, the overlay
pixel solver, the AI-backend wire PNG encoders) and, in `patch/`, a whole host-neutral TOOL that several tabs can drive.

## Architecture
`lib.rs` is the crate root and the public boundary. It exports `MaskBrush` (with the binary-mask
view `BinaryMaskMut` and the stroke segment `LineSegmentPx`) from `mask_brush.rs`,
`red_black_sor_sweeps` (inputs `SorProblem` + `SorSchedule`) from `sor.rs` and `overlay_pixel_for_final_color` from `overlay_pixel.rs`,
exposes `png_wire` as a public submodule, re-exports `fill_polygon_spans` from `ms-raster` (its owner since it moved down to level 0, so
lower crates can use it), and re-exports `patch` as a public submodule.

The primitives are leaves: they take buffers and geometry and know nothing about tabs. `patch/` is
the one exception in shape, not in principle — it is a complete tool, but it reaches its
surroundings only through the `PatchHost` trait it defines, so it still depends on no tab.

`fill_polygon_spans` is buffer-agnostic: it rasterizes a closed polygon and hands each filled
horizontal span to a caller-supplied closure, so the same geometry can be written into a `u8`
selection mask, a `Vec<bool>` region mask, or anything else without duplicating the scanline code.

`MaskBrush` stores only brush configuration (radius and bounds). It draws a circle cursor in an
egui image viewport and paints continuous stroke segments by stamping filled circles along the
segment. `mask_brush` is also the shared BRUSH OWNER of the unified input system (`ms-input`):
`declarations()` declares `brush.size` (Shift+wheel, also on the horizontal wheel), `brush.smaller`
(-) and `brush.larger` (= / Shift+= / numpad +), scope `Sub(None)`, active only under the context
`BRUSH_ACTIVE`; the studio registers them once, a brush host publishes `BRUSH_ACTIVE` while its
brush mode is on and calls `MaskBrush::apply_input(&InputFrame)` once per frame (Translation mask
edit and advanced recognition, Typing mask edit, the Cleaning brushes, region frame and region
editor window). The radius laws are `step_by_notches` (2 px per notch), `shrink_one_step`
(`floor(r * 0.9)`) and `grow_one_step` (`ceil(r * 1.1)`), each at least one pixel and clamped;
`MaskBrush` reads no raw input.

The painting functions are synchronous pixel-buffer helpers. Callers are responsible for invoking
them only on appropriately scoped buffers, typically small masks, scratch overlays, or worker-owned
images. They perform bounds clipping and return early on invalid binary-mask dimensions.

## Files and submodules
- `lib.rs`: crate root; shared-tool exports and the `ms-i18n` macro mount.
- `mask_brush.rs` (public module): `MaskBrush`, internal ColorImage painting helpers, binary-mask
  painting helpers, the ONE soft stroke-mask painter `paint_soft_line_mask` (`SoftDabTip`,
  `SoftDabSampling`: Cleaning brushes and Translation advanced recognition; a second copy in a
  tab is a defect), the segment footprint `brush_segment_footprint` (`BrushPainter`), cursor
  drawing, and the shared brush input set (`declarations`, `BRUSH_ACTIVE`, `apply_input`).
- `sor.rs`: `red_black_sor_sweeps`, the ONE red-black SOR kernel of the project. Consumers are the
  cleaning tab's gradient fill and `patch/membrane.rs`.
- `overlay_pixel.rs`: `overlay_pixel_for_final_color`, which solves the DENSE overlay pixel that
  reproduces a desired final colour over a known, opaque backdrop at an alpha of at least the given
  coverage. Consumers are the cleaning tab's brushes and stamp (through `base::`) and BOTH patch
  hosts — the cleaning tab's and the PS editor's.
- `png_wire.rs`: `encode_rgba_png` (unmultiplied RGBA8 from an `egui::ColorImage`) and
  `encode_mask_png_l8`, the ONE encoder pair of the region/mask PNGs sent to the AI backend, plus
  `decode_png_luma8` for the mask PNGs it returns, with the typed, text-free `PngWireError` /
  `PngDecodeError`. Consumers: the cleaning tab's Flux-Fill, AI-editor engines and watermark
  sources (through its localized `tools/region_png.rs`).
- `patch/`: the host-neutral core of the «Заплатка» (patch) tool, driven by a host through the
  `PatchHost` trait. Own `MODULE_README.md`.

## Contracts and invariants
- `MaskBrush` is UI/tool state, not durable project state. Do not serialize it into project files.
- `paint_mask_segment` writes transparent pixels when erasing and white pixels when painting.
- `paint_binary_mask_segment` writes `0` when erasing and `255` when painting into a
  `BinaryMaskMut` whose `data` holds at least `width * height` bytes; a shorter buffer or a zero
  dimension is a no-op.
- `brush_segment_footprint(from, to, radius, painter, bounds)` (integer form
  `LineSegmentPx::footprint`) is the ONE "pixel box a brush segment can touch" rule (dirty
  marking after a stroke): the union of the named painter's own
  per-dab loop bounds over the segment's dab centres, clamped to `bounds`, hence a superset of
  every pixel it writes (pinned by sweep tests against the painters). A tab never re-derives brush
  reach; a painter change here re-verifies those tests. Rotation or other mappings of the box stay
  with the caller.
- `fill_polygon_spans` emits `span(y, x0, x1)` with an INCLUSIVE `x0..=x1`, already clamped to the
  caller's `width`/`height`, in increasing `y`, and never inverted. Insideness is sampled at the
  scanline centre `y + 0.5` under the even-odd rule. These sampling rules are a CONTRACT, not an
  implementation detail: callers rasterizing the same polygon into differently sized buffers must
  agree pixel for pixel, so changing them means updating every caller and its tests.
- Public helpers operate in image pixel coordinates. Callers must convert scene/screen/UV
  coordinates before calling them.
- These helpers must not perform file I/O, model access, backend calls, or shared-model mutation.
- `red_black_sor_sweeps` updates only the INTERIOR of its grid: a caller must pad its region by at
  least one pixel, and a `SorProblem` width/height below 3 makes the call a no-op. `lam[i] == 0` is a free
  (membrane-like) cell, a large `lam[i]` a soft Dirichlet pin. A second SOR implementation anywhere
  in the project is a defect.
- `overlay_pixel_for_final_color` returns the DENSE solution, not the minimum-alpha one; its
  declaration comment carries the renderer-level reason, which is not a property of any one tool.
- `png_wire` output bytes are a cross-process contract (the Python backend decodes them) pinned
  by characterization hashes in `png_wire.rs` tests: the encoder settings must not change
  without re-pinning them. The RGBA path writes UNMULTIPLIED sRGB bytes. A buffer that is not
  `width * height` pixels is `SizeMismatch`, never a panic (the `image` encoder would panic).
  The decoder only decodes to 8-bit gray: binary normalization and the mask pixel limit are the
  caller's (`ms_text_detect::mask`). Errors carry no user-facing text; callers localize them.
- Keep this directory independent of tab-specific state. If behavior needs project paths, canvas
  state, or cleaning/typing-specific policy, it belongs in that tab module — or, for `patch/`,
  behind `PatchHost`.

## Editing map
- To change shared brush radius controls (their bindings, laws or context), cursor rendering,
  stroke stamping or the segment footprint, edit `mask_brush.rs` (bindings changes also show in the studio golden test
  `input_registry_golden`).
- To change lasso/polygon fill semantics (both the PS-editor selection and the cleaning tools),
  edit `crates/ms-raster/src/polygon.rs`; `ms_tools::fill_polygon_spans` is only a re-export.
- To change the Laplacian/screened-Poisson solve shared by the gradient fill and the patch
  membrane, edit `sor.rs`; both consumers must be re-verified.
- To change how a desired final colour becomes an overlay pixel, edit `overlay_pixel.rs`.
- To change the patch tool's gesture, geometry or maths — or what it needs from a host — edit
  `patch/`; to change how a patch is stored, edit the host instead.
- To change the wire PNG encoding of backend request payloads, edit `png_wire.rs` and re-pin
  the characterization hashes in its tests and in the cleaning callers.
- To expose another low-level reusable tool primitive, add its module here and re-export only the
  narrow API needed by callers.
- To change cleaning-specific mask editor behavior, edit `crates/ms-tab-cleaning/src/tools/base.rs` instead.
