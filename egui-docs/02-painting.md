# 02 — Painting: Painter, Shape, Mesh, textures

Target version: **egui / epaint / emath / ecolor 0.36.2** (`Cargo.toml:46`, `Cargo.lock` `egui 0.36.2`).
Every API claim below is cited to the vendored crate source under
`~/.cargo/registry/src/index.crates.io-*/`. Do not write egui code from memory: 0.32–0.36
renamed or removed several things older models still emit (`Rounding`, `ColorImage::new(size, color)`,
`Painter::rect_stroke` without `StrokeKind`).

## Painter: how to get one

```rust
let painter = ui.painter();                 // egui-0.36.2/src/ui.rs:458   -> &Painter (clipped to the ui)
let painter = ui.painter_at(rect);          // egui-0.36.2/src/ui.rs:620   -> Painter clipped to `rect`
let painter = painter.with_clip_rect(rect); // egui-0.36.2/src/painter.rs:71 -> new Painter, clip = rect
painter.set_clip_rect(rect);                // egui-0.36.2/src/painter.rs:183 (&mut self)
```

`with_clip_rect` returns a *new* `Painter`; it does not mutate. Repo examples:
`src/launcher/new_project/window.rs:2605`, `src/tabs/ps_editor/mod.rs:3758`.

All painter coordinates are **screen-space logical points**, not widget-local.

## Painter primitives — exact 0.36 signatures

```rust
// egui-0.36.2/src/painter.rs:213
pub fn add(&self, shape: impl Into<Shape>) -> ShapeIdx;
// egui-0.36.2/src/painter.rs:226
pub fn extend<I: IntoIterator<Item = Shape>>(&self, shapes: I);

// egui-0.36.2/src/painter.rs:397  — NOTE: CornerRadius, not `Rounding`
pub fn rect_filled(&self, rect: Rect, corner_radius: impl Into<CornerRadius>,
                   fill_color: impl Into<Color32>) -> ShapeIdx;
// egui-0.36.2/src/painter.rs:406  — NOTE: extra `StrokeKind` argument
pub fn rect_stroke(&self, rect: Rect, corner_radius: impl Into<CornerRadius>,
                   stroke: impl Into<Stroke>, stroke_kind: StrokeKind) -> ShapeIdx;
// egui-0.36.2/src/painter.rs:380  — fill + stroke in one shape
pub fn rect(&self, rect: Rect, corner_radius: impl Into<CornerRadius>,
            fill_color: impl Into<Color32>, stroke: impl Into<Stroke>,
            stroke_kind: StrokeKind) -> ShapeIdx;

// egui-0.36.2/src/painter.rs:318
pub fn line_segment(&self, points: [Pos2; 2], stroke: impl Into<Stroke>) -> ShapeIdx;
// egui-0.36.2/src/painter.rs:327  — polyline; takes PathStroke, not Stroke
pub fn line(&self, points: Vec<Pos2>, stroke: impl Into<PathStroke>) -> ShapeIdx;
// egui-0.36.2/src/painter.rs:332 / :337
pub fn hline(&self, x: impl Into<Rangef>, y: f32, stroke: impl Into<Stroke>) -> ShapeIdx;
pub fn vline(&self, x: f32, y: impl Into<Rangef>, stroke: impl Into<Stroke>) -> ShapeIdx;

// egui-0.36.2/src/painter.rs:356 / :370 / :341
pub fn circle_filled(&self, center: Pos2, radius: f32, fill_color: impl Into<Color32>) -> ShapeIdx;
pub fn circle_stroke(&self, center: Pos2, radius: f32, stroke: impl Into<Stroke>) -> ShapeIdx;
pub fn circle(&self, center: Pos2, radius: f32, fill_color: impl Into<Color32>,
              stroke: impl Into<Stroke>) -> ShapeIdx;

// egui-0.36.2/src/painter.rs:417  — returns ()
pub fn arrow(&self, origin: Pos2, vec: Vec2, stroke: impl Into<Stroke>);

// egui-0.36.2/src/painter.rs:447  — raw textured quad
pub fn image(&self, texture_id: epaint::TextureId, rect: Rect, uv: Rect, tint: Color32) -> ShapeIdx;

// egui-0.36.2/src/painter.rs:469  — lays out + paints, returns the Rect it occupied
pub fn text(&self, pos: Pos2, anchor: Align2, text: impl ToString,
            font_id: FontId, text_color: Color32) -> Rect;
// egui-0.36.2/src/painter.rs:529 / :541
pub fn galley(&self, pos: Pos2, galley: Arc<Galley>, fallback_color: Color32);
pub fn galley_with_override_text_color(&self, pos: Pos2, galley: Arc<Galley>, text_color: Color32);
// Build the galley first: painter.layout(..) / layout_no_wrap(..) / layout_job(..)
// egui-0.36.2/src/painter.rs:488 / :503 / :517 -> Arc<Galley>
```

`galley()` only substitutes the fallback color into parts painted with `Color32::PLACEHOLDER`
(`egui-0.36.2/src/painter.rs:521-528`); any explicitly-colored run keeps its color. Use
`galley_with_override_text_color` to force one color.

### CornerRadius (was `Rounding`)

`epaint-0.36.2/src/corner_radius.rs:13` — struct with `u8` fields `nw, ne, sw, se`;
`From<u8>` (:34) and `From<f32>` (:41); `CornerRadius::ZERO` (:50), `CornerRadius::same(radius: u8)` (:59).
Repo usage: `src/launcher/pages/settings_page.rs:520`.

### StrokeKind (new required arg)

`epaint-0.36.2/src/stroke.rs:102` — `Inside` / `Middle` / `Outside`: whether the stroke is painted
inside the rect, centered on its edge, or outside it. Repo usage:
`src/launcher/new_project/window.rs:2610` (`Inside`), `src/launcher/pages/settings_page.rs:530` (`Middle`).
`Stroke::new(width, color)` — `epaint-0.36.2/src/stroke.rs:26`. `PathStroke::new` — same file, :140.

## Shape

`epaint-0.36.2/src/shapes/shape.rs:27` — variants:
`Noop`, `Vec(Vec<Shape>)` (:33), `Circle(CircleShape)` (:36), `Ellipse` (:39),
`LineSegment { points: [Pos2; 2], stroke: Stroke }` (:42), `Path(PathShape)` (:46),
`Rect(RectShape)` (:49), `Text(TextShape)` (:54), **`Mesh(Arc<Mesh>)`** (:61),
`QuadraticBezier` (:64), `CubicBezier` (:67), `Callback(PaintCallback)` (:70).

Constructors that matter:

```rust
Shape::mesh(mesh: impl Into<Arc<Mesh>>) -> Shape      // shapes/shape.rs:361 (debug_asserts mesh.is_valid())
Shape::convex_polygon(points: Vec<Pos2>, fill: impl Into<Color32>,
                      stroke: impl Into<PathStroke>) -> Shape   // :251 (clockwise winding is fastest)
Shape::dashed_line(path: &[Pos2], stroke: impl Into<Stroke>,
                   dash_length: f32, gap_length: f32) -> Vec<Shape>   // :170  — returns a Vec!
Shape::dashed_line_with_offset(path, stroke, dash_lengths: &[f32],
                               gap_lengths: &[f32], dash_offset: f32) -> Vec<Shape>  // :189
Shape::dotted_line(path: &[Pos2], color: impl Into<Color32>,
                   spacing: f32, radius: f32) -> Vec<Shape>     // :158
Shape::line(points: Vec<Pos2>, stroke: impl Into<PathStroke>)   // :147
Shape::closed_line(...)                                          // :153
Shape::image(texture_id, rect, uv, tint) -> Shape                // :373 (builds a Mesh internally)
Shape::rect_filled / rect_stroke                                 // :281 / :291 (same args as Painter)
```

`dashed_line` returns `Vec<Shape>` — feed it to `painter.extend(..)`, not `painter.add(..)`.

## Mesh and Vertex — custom textured geometry

**`Mesh::new` does not exist** (`epaint-0.36.2/src/mesh.rs` has no `fn new`). Construct with
`Mesh::default()` or `Mesh::with_texture(id)` (`epaint-0.36.2/src/mesh.rs:77`).

```rust
// epaint-0.36.2/src/mesh.rs:12 (default build; a `unity` feature reorders the fields, :43)
pub struct Vertex {
    pub pos: Pos2,      // logical points, screen space, (0,0) = top-left of the screen
    pub uv: Pos2,       // normalized [0,1]^2 texture coords, (0,0) = top-left texel
    pub color: Color32, // sRGBA, PREMULTIPLIED alpha
}

// epaint-0.36.2/src/mesh.rs:60
pub struct Mesh {
    pub indices: Vec<u32>,   // length must be a multiple of 3; triangle list
    pub vertices: Vec<Vertex>,
    pub texture_id: TextureId,
}
```

Contracts:
- `indices.len() % 3 == 0`, every index `< vertices.len()`; `Mesh::is_valid()` checks the bound
  (`mesh.rs:99`) and `Shape::mesh` `debug_assert!`s it (`shapes/shape.rs:363`).
- **Winding order is not consistent in egui — backface culling must be off** (`mesh.rs:66-68`).
- `colored_vertex()` panics (debug-asserts) if the mesh has a texture (`mesh.rs:169-176`); with a
  texture, push `Vertex` values directly or use `add_rect_with_uv` (`mesh.rs:199`).
- Untextured geometry must use `WHITE_UV` (`Vertex::untextured`, `mesh.rs:28`).
- Helpers: `add_triangle(a,b,c)` (:179), `reserve_vertices` (:193), `reserve_triangles` (:186),
  `append`/`append_ref` (:132/:147), `split_to_u16` (:243) for 16-bit-index backends.

Repo does exactly this for the deformable typing-text overlay and for rotated raster layers:

- `src/tabs/typing/tab/mesh_geometry.rs:724-745` — `build_textured_deform_mesh`: `Mesh::with_texture`,
  a row-major `cols × rows` grid of `egui::epaint::Vertex { pos, uv: (s, t), color: tint }`,
  two triangles per cell, painted via `egui::Shape::mesh(mesh)` (`mesh_geometry.rs:704`).
- `src/tabs/typing/tab/doc_layers.rs:805-826` — rotated quad: 4 vertices, uv corners
  `(0,0) (1,0) (1,1) (0,1)`, `add_triangle(0,1,2)` + `add_triangle(0,2,3)`, tint from layer opacity via
  `Color32::from_white_alpha(..)`.
- `src/launcher/app.rs:924-935` — blurred background mesh.

## Colors — premultiplied alpha is the contract

`Color32` is **sRGBA u8 with premultiplied alpha** (`ecolor-0.36.2/src/color32.rs:8`, struct at :31).

```rust
Color32::from_rgb(r, g, b)                       // color32.rs:108  (const, a = 255)
Color32::from_rgba_premultiplied(r, g, b, a)     // color32.rs:122  (const) — raw bytes, no math
Color32::from_rgba_unmultiplied(r, g, b, a)      // color32.rs:133  — multiplies for you (forwards to `_const`)
Color32::from_rgba_unmultiplied_const(r,g,b,a)   // color32.rs:139  — same result, const-usable
Color32::from_white_alpha(a) == [a,a,a,a]        // color32.rs:171  — premultiplied white tint
color.to_array() -> [u8; 4]                      // color32.rs:231  — PREMULTIPLIED bytes
color.to_srgba_unmultiplied() -> [u8; 4]         // color32.rs:248  — un-premultiplied (lossy round-trip)
color.gamma_multiply(f32)                        // color32.rs:269
Color32::PLACEHOLDER                             // color32.rs:104  — "fill in the fallback color here"
```

Where premultiplication bites:
- `to_array()` gives premultiplied bytes. Exporting a semi-transparent overlay with `to_array()` and
  then re-importing it with `from_rgba_unmultiplied` double-darkens it — the repo has a regression test
  for exactly this (`src/tabs/typing/tab/tests.rs:480`).
- Any RGBA coming from the `image` crate is **un-premultiplied**, so it must go through
  `ColorImage::from_rgba_unmultiplied` (repo: `src/studio/residency/decode.rs:110`, `src/studio/residency/mod.rs:346`).

`Rgba` (`ecolor-0.36.2/src/rgba.rs:10`) is linear-space `[f32; 4]`, also premultiplied;
`From<Color32> for Rgba` / `From<Rgba> for Color32` at `ecolor-0.36.2/src/lib.rs:51` and `:74`.
Scalar helpers: `linear_f32_from_gamma_u8` (`ecolor-0.36.2/src/lib.rs:97`),
`gamma_u8_from_linear_f32` (:114), `hsv_from_rgb`/`rgb_from_hsv` (`ecolor-0.36.2/src/hsva.rs:191/:215`).

### Which colour to use — project rule

Semantic colours are not typed at the call site. Status text (error/warning/success/in-progress)
comes from `ms_theme::Severity::color()` / `ms_theme::status::*` or from `ui.visuals()`
(`error_fg_color` / `warn_fg_color` carry the same values once `ms_theme::apply` ran, see
`crates/ms-theme/src/lib.rs`); chrome drawn over page images (selection, crop, split, tool state,
modal scrim) comes from `ms_theme::canvas::*`; a transparency checkerboard is a
`ms_theme::checkerboard` preset (`paint` = one textured rect over a cached `NEAREST_REPEAT` tile,
`color_at` for pixel buffers). Raster colours baked into images/masks stay local. The launcher has
its own palette (`crates/ms-launcher/src/theme.rs`). Contract: `crates/ms-theme/MODULE_README.md`.

## Fading things out without touching layout

Three different tools; picking the wrong one changes geometry or interactivity.

```rust
Frame::multiply_with_opacity(t)  // egui-0.36.2/src/containers/frame.rs:313-318
Ui::set_opacity(t) / Ui::multiply_opacity(t) / Ui::opacity()   // ui.rs:561 / :568 / :576
Ui::set_invisible()              // ui.rs:538-541
```

- **`Frame::multiply_with_opacity(t)` scales `fill`, `stroke.color` and `shadow.color` — and
  nothing else.** `inner_margin`, `outer_margin` and `stroke.WIDTH` survive untouched, so a frame
  faded this way allocates exactly what it allocated before. At `t == 0.0` the shadow disappears
  with the rest; no separate `Shadow::NONE` is needed.
- **`Ui::set_opacity(t)` is a property of the `Ui`'s `Painter`, not of its layout.** Everything
  painted after it — including child `Ui`s, which copy the painter — is multiplied by `t`
  (`egui-0.36.2/src/painter.rs:201-221`); at `t == 0.0` `Painter::add` emits `Shape::Noop`, so a fully faded
  element costs nothing. Nothing about allocation or the cursor changes, which makes
  `let saved = ui.opacity(); ui.set_opacity(saved * t); …; ui.set_opacity(saved);` the way to fade
  ONE widget of a row without moving anything. `Ui::scope` would also work visually but allocates a
  child `Ui` and advances the parent's cursor by it — a layout change.
- **`Ui::set_invisible()` is not "opacity 0".** It also calls `Ui::disable()`, so the widgets stop
  responding. Use it only when invisible AND dead is what you mean.

A `ScrollArea`'s bars are the exception that neither tool reaches: they are painted by the
container itself, from the `ScrollStyle` of the `Ui` the area is shown in, one frame-level
`ui.painter()` call each (`egui-0.36.2/src/containers/scroll_area.rs:1270`, `:1469-1519`). Fading
them means scaling the six floating-bar opacities — `dormant`/`active`/`interact` × handle/background
(`style.rs:495-583`) — **before** creating the `ScrollArea`, and touching nothing that decides a
size, or `ScrollStyle::allocated_width()` (`style.rs:656-662`) changes and the bar starts stealing
room from the content. Note that egui hard-codes both opacities to `1.0` for a SOLID style
(`scroll_area.rs:1483-1484`, `:1495-1496`), so this only works on a floating one — which is egui's
default (`style.rs:643-654`). The area's edge-fade gradients need nothing: they are painted from
`ui.stack().bg_color()` (`scroll_area.rs:1564-1575`), i.e. from the enclosing `Frame`'s fill, which
`multiply_with_opacity` has already faded.

Repo example: `crates/ms-widgets/src/panel_dock/panel.rs` (`chrome_opacity`, `faded`, `faded_scroll_style`)
hides a dock panel's frame, grips and body scroll bars until the pointer is over it while keeping
its geometry and every gesture bit-identical to the opaque state.

Crossfading between the two states is `Context::animate_bool_responsive(id, value)`
(`context.rs:3201`): it requests the repaints the animation needs by itself (`:3247-3250`) and
returns the TARGET value on the first call for a given id
(`egui-0.36.2/src/animation_manager.rs:38-46`), so nothing flashes on the frame it first appears.

## ColorImage in 0.36 — the shape changed

```rust
// epaint-0.36.2/src/image.rs:48
pub struct ColorImage {
    pub size: [usize; 2],     // [width, height] in texels
    pub source_size: Vec2,    // original SVG size, else texel size  (NEW vs older egui)
    pub pixels: Vec<Color32>, // row-major, top-to-bottom
}
```

- `ColorImage::new(size, pixels: Vec<Color32>)` — `image.rs:61`. **This is not the old API.** In 0.31 it
  was `new(size: [usize; 2], color: Color32)` (`epaint-0.31.1/src/image.rs:59`). The 0.36 equivalent of
  the old call is `ColorImage::filled(size, color)` (`image.rs:75`, repo: `src/tabs/typing/tab/tests.rs:22`).
- `from_rgba_unmultiplied(size, &[u8])` — `image.rs:113` (the normal path from `image::RgbaImage`).
- `from_rgba_premultiplied` (:128), `from_rgb` (:193), `from_gray` (:146), `as_raw`/`as_raw_mut` (:177/:183),
  `region`/`region_by_pixels` (:249/:273), `with_source_size` (:227).
- `ImageData` (`image.rs:16`) is a one-variant enum `Color(Arc<ColorImage>)`; `load_texture` takes
  `impl Into<ImageData>`, so passing a `ColorImage` directly works.

**Repo rule (`ARCHITECTURE.md` "Root runtime and shared models", `crates/ms-models/src/MODULE_README.md`):** clean overlays keep a **dual CPU representation** —
`egui::ColorImage` for UI/canvas *and* `Arc<image::RgbaImage>` for export/save/tools. Dropping either
side silently breaks export. Never "simplify" one away.

## Textures: handle lifecycle

```rust
// egui-0.36.2/src/context.rs:2390
pub fn load_texture(&self, name: impl Into<String>, image: impl Into<ImageData>,
                    options: TextureOptions) -> TextureHandle;
```

**Trap: `TextureHandle` frees the GPU texture on `Drop`** (`epaint-0.36.2/src/texture_handle.rs:25-29`
— `impl Drop { self.tex_mngr.write().free(self.id) }`). Store the handle in your app/tab state for as
long as you paint with it; a handle created inside `fn ui(..)` and dropped at the end of the frame
produces a blank/garbage texture. Cloning the handle is cheap and refcounts the texture
(`texture_handle.rs:31`). Repo keeps handles in tile structs: `src/studio/residency/mod.rs` (`PageTexture` tiles).

Other handle methods: `id() -> TextureId` (:64), `set` (:70), `set_partial` (:78), `size()` (:90),
`byte_size` (:104).

`TextureId` (`epaint-0.36.2/src/lib.rs:95`): `Managed(u64)` (allocated via `load_texture`; `Managed(0)`
is the font atlas) or `User(u64)` (custom renderer texture).

`TextureOptions` (`epaint-0.36.2/src/textures.rs:160`): fields `magnification`, `minification`,
`wrap_mode`, `mipmap_mode`. Constants: `LINEAR` (:183), `NEAREST` (:191), `LINEAR_REPEAT` (:199),
`NEAREST_REPEAT` (:215). Repo: `TextureOptions::LINEAR` for page tiles (`src/studio/residency/mod.rs:353`),
`NEAREST` for masks (`src/tabs/translation/tab.rs:254`, `src/tabs/cleaning/tab.rs:1591`).

Displaying a texture:

```rust
ui.image(source)                       // egui-0.36.2/src/ui.rs:2034 -> Response; = Image::new(source).ui(self)
egui::Image::new(source)               // egui-0.36.2/src/widgets/image.rs:64
```
`ImageSource` (`egui-0.36.2/src/widgets/image.rs:571`): `Uri`, `Texture(SizedTexture)`, `Bytes { .. }`.
`SizedTexture { id, size }` (`egui-0.36.2/src/load.rs:456`), `SizedTexture::from_handle(&TextureHandle)`
(`load.rs:473`); any `Into<SizedTexture>` converts into `ImageSource` (`widgets/image.rs:790`), so
`ui.image(&texture_handle)` works. For manual placement inside a canvas, prefer
`painter.image(id, rect, uv, tint)` — that is what the repo does.

### Images larger than one texture — `ms_widgets::tiled_image`

**An image that may exceed `max_texture_side` goes through `ms_widgets::tiled_image`, never one
`load_texture`.** egui_glow release-asserts each side of every uploaded texture
(`egui_glow-0.36.2/src/painter.rs:552-558`; the limit is `GL_MAX_TEXTURE_SIZE`, read at
`painter.rs:167`, reported to the UI as `InputState::max_texture_side`, see `03-input.md`), so a
760x18561 layer aborts the app on a 16384 GPU. `TiledImage` (`crates/ms-widgets/src/tiled_image/image.rs`)
tiles at `min(preferred, max_texture_side)`, uploads under a per-frame budget and paints fitted,
affine (`paint_mapped`) or mesh-deformed (`paint_deformed`); brush edits re-upload in place
through a cloned handle's `set_partial` (`epaint-0.36.2/src/texture_handle.rs:31`, `:78`).
Contract: `crates/ms-widgets/src/tiled_image/MODULE_README.md`. Headless tests cannot use a
`RawInput::max_texture_side` below 1024: egui's font atlas asserts that size
(`epaint-0.36.2/src/texture_atlas.rs:83`).

## Getting a Rect to paint into

```rust
// egui-0.36.2/src/ui.rs:1151
pub fn allocate_exact_size(&mut self, desired_size: Vec2, sense: Sense) -> (Rect, Response);
// egui-0.36.2/src/ui.rs:1257 — you already know the rect
pub fn allocate_rect(&mut self, rect: Rect, sense: Sense) -> Response;   // Response::rect == rect
// egui-0.36.2/src/ui.rs:1139
pub fn allocate_response(&mut self, desired_size: Vec2, sense: Sense) -> Response;
// egui-0.36.2/src/ui.rs:1188 — no interaction
pub fn allocate_space(&mut self, desired_size: Vec2) -> (Id, Rect);
```
Repo: `src/launcher/pages/settings_page.rs:511` (`allocate_exact_size`),
`src/launcher/psd_import_window.rs:672` (`allocate_rect`). Then paint into `response.rect` with
`ui.painter_at(rect)` so nothing bleeds outside.

## Coordinates: points vs pixels

Everything in `Painter`/`Shape`/`Vertex`/`Rect` is in **logical points**. Physical pixels =
points × `pixels_per_point`.

- `Context::pixels_per_point()` — `egui-0.36.2/src/context.rs:2288`; `set_pixels_per_point` (:2296).
- `InputState::pixels_per_point` field — `egui-0.36.2/src/input_state/mod.rs:263`.
- `emath::Rect` (`emath-0.36.2/src/rect.rs:25`) — `from_min_max` (:73, const), `from_min_size` (:79),
  `from_center_size` (:87). `Pos2` (`emath-0.36.2/src/pos2.rs:18`), `Vec2` (`emath-0.36.2/src/vec2.rs:16`).
- Y grows **downwards**; `Rect::min` is top-left.
- Textures are sized in **texels**; the mapping texel→point is yours (the repo carries an explicit
  page-px ↔ scene-point transform, e.g. `scene_from_page_px` in `src/tabs/typing/tab/doc_layers.rs`).

## Editing map

- Studio semantic colours and the transparency checkerboard: `crates/ms-theme/`.
- Custom textured geometry / deform meshes: `src/tabs/typing/tab/mesh_geometry.rs`
  (`build_textured_deform_mesh`, `draw_textured_deform_mesh`).
- Layer/raster quads on the typing canvas: `src/tabs/typing/tab/doc_layers.rs`.
- An image that may exceed `max_texture_side` (layers, masks, previews): `crates/ms-widgets/src/tiled_image/`.
- Page tile texture upload (frame-budgeted, `ColorImage` → `TextureHandle`): `src/studio.rs`
  (`upload_textures_incremental`, :1718).
- Mask textures (`NEAREST`): `src/tabs/cleaning/tools/base.rs`, `src/tabs/translation/tab.rs`.
- Anything that must also be exported: keep the `Arc<image::RgbaImage>` side alive (`CleanOverlaysModel`, `ARCHITECTURE.md`).
- Fading a widget or a frame in/out without moving anything: `crates/ms-widgets/src/panel_dock/panel.rs`
  (`faded`, `chrome_opacity`); see "Fading things out without touching layout" above.
