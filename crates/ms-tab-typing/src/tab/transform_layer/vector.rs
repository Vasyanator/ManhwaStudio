/*
File: tab/transform_layer/vector.rs

Purpose:
The «Векторный» kind of a transformation layer in the typing tab: a bound TEXT layer is drawn as
glyph outlines warped through the surface's exact mapping (`ms_text_render::pipeline::
render_text_to_page`), its effects drawn after the warp in page px, instead of its plain render
resampled through the materialized mesh. The product is DERIVED and never persisted: the plain
render plus the materialized `transform` / `deform` stay the stored truth (older builds and the PS
editor keep drawing those), and the raster path stays the fallback of every layer the vector render
refuses.

Main items:
- `vector_route` — the ONE owner of "does this bound layer render as page vectors": a text with a
  warp-enabled binding to an active «Векторный» layer; everything else (a raster layer, the warp
  off, a raster-kind or inert layer) keeps the raster warp. A refusal of the render itself is the
  per-render half of the decision (`VectorFallback`), owned here too.
- `page_warp_for` — the page-space mesh of a binding: the binding's footprint over the plain
  render's domain (`surface::materialize::footprint_uv`, the chain materialization uses) sampled
  through the EXACT mapping on a grid refined until every cell is within `PAGE_WARP_MAX_ERROR_PX`
  of it; `effect_scale` = page px per text px at the binding centre.
- `vector_key` — what makes a product current: the render data (hashed structurally, no JSON
  string), the plain size, the binding, the projected page mesh (which follows the mapping, so a grid
  or source edit, a move or a live preview changes it) and the font source's identity (a font reload
  retries a fallback). Hashed once per frame per text by the page's drive (`seen_key`); the upload
  and the draw compare against that.
- `SurfaceVectorRenders` — per text uid, the latest-wins worker job (cancelled by a newer key),
  its outcome and the clipped canvas texture; `TypingTextOverlayLayer::{drive_surface_vector_renders,
  poll_surface_vector_renders, upload_surface_vector_textures, paint_surface_vector,
  export_surface_vector, surface_vector_fallbacks}`.
- Export side: `SurfaceVectorExport` (a ready product, or the inputs to render it on the export
  worker), `resolve_surface_vector`, `export_vector_clipped_rgba`, `PsdTextCase`.

Notes:
- While an editor drag of the surface is open, or the layer is being moved, the product is not
  current and the canvas shows the raster preview (the materialized mesh); the job is dispatched on
  the settled state only.
- `effect_scale` under a non-uniform surface scale: the geometric mean of the surface's local
  scales at the binding centre (`sqrt |det J|`) times the binding scale, so an effect keeps the
  layer's AREA scale (a stroke is neither the thin nor the thick side of a stretched surface).
- No GUI-thread render: jobs run on `ms_thread` workers, at most `MAX_IN_FLIGHT` at once; a text
  whose key moved has its old job cancelled at once even without a free slot; a worker that unwinds
  still reports through its `JobReport` drop, so its slot frees. The GUI thread only hashes the key,
  polls and uploads (clipping the product like the raster texture, within the frame's upload byte
  budget shared with the raster textures).
- Lifecycle: a removed text (`remove_overlay_runtime`), a chapter reload (`ensure_loader_started`)
  and any uid no overlay carries (the poll) drop their product and texture and cancel their job; the
  canvas textures are listed in the tab's GPU accounting and evictable (rebuilt from the kept pixels).
*/

use super::*;
use crate::render_next::pipeline::render_text_to_page;
use crate::render_next::types::{PageRenderOutcome, PageRenderRefusal, PageWarp, PageWarpError, TextRenderParams};
use ms_models::layer_model::surface::materialize::footprint_uv;
use std::hash::{Hash, Hasher};

/// Largest distance (page px) between a cell of the page warp's bilinear mesh and the exact
/// mapping, checked at every cell centre and edge midpoint.
pub(in crate::tab) const PAGE_WARP_MAX_ERROR_PX: f32 = 0.2;
/// First page warp grid side (nodes); refined by doubling the cells.
const PAGE_WARP_FIRST_SIDE: usize = 9;
/// Last page warp grid side (nodes): `9 -> 17 -> 33 -> 65 -> 129 -> 257`; used even when it still
/// misses the error bound (a pathological mapping), within the renderer's node limit.
const PAGE_WARP_LAST_SIDE: usize = 257;
/// Vector render jobs running at once (switching a layer with many bound texts to «Векторный» must
/// not start a thread per text in one frame).
const MAX_IN_FLIGHT: usize = 2;
/// The renderer's cancellation error text (`render_next`).
const RENDER_CANCELLED: &str = "render_next render cancelled";

/// How a layer bound to a transformation layer is drawn (`vector_route`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::tab) enum SurfaceRenderRoute {
    /// The plain render resampled through the materialized page mesh (the stored geometry).
    Raster,
    /// Glyph outlines warped through the exact mapping (a derived page render), when it succeeds.
    Vector,
}

/// The ONE decision whether a layer renders as page vectors: `Vector` only for a TEXT layer
/// (`is_text`) whose `binding` is warp-enabled and names `surface`, an active transformation layer
/// of the «Векторный» kind. A raster layer, a warp-disabled binding, a raster- or unknown-kind or
/// inert layer: `Raster`. Every consumer (canvas, PNG, PDF, PSD) asks this, never the kind itself.
#[must_use]
pub(in crate::tab) fn vector_route(is_text: bool, binding: Option<&SurfaceBindingRec>, surface: Option<&ProjectedSurface>) -> SurfaceRenderRoute {
    let vector_kind = surface.is_some_and(|surface| {
        surface.active_mapping.is_some()
            && match surface.transform_kind {
                SurfaceTransformKind::Vector => true,
                SurfaceTransformKind::Raster | SurfaceTransformKind::Unknown(_) => false,
            }
    });
    let bound = binding.is_some_and(|binding| !binding.warp_disabled && surface.is_some_and(|surface| surface.uid == binding.surface_uid));
    if is_text && bound && vector_kind { SurfaceRenderRoute::Vector } else { SurfaceRenderRoute::Raster }
}

/// Why a vector-routed text is drawn through the raster warp instead (the panel's note).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(in crate::tab) enum VectorFallback {
    /// A colour / emoji / bitmap glyph cannot follow the warp.
    ColorGlyphs,
    /// An effect that cannot be drawn after the warp (the mirror).
    Effect,
    /// The warped text would exceed the page render budget.
    TooLarge,
    /// The stored plain render is not what these params render to (an older renderer, a pending
    /// edit render): re-rendering the text fixes it.
    Stale,
    /// The render or its page mesh could not be built (beyond the horizon, no render data, a render
    /// error).
    Other,
}

impl VectorFallback {
    /// The fallback class of a renderer refusal.
    #[must_use]
    pub(in crate::tab) fn of_refusal(refusal: PageRenderRefusal) -> Self {
        match refusal {
            PageRenderRefusal::ColorGlyphs => Self::ColorGlyphs,
            PageRenderRefusal::UnsupportedEffect { .. } => Self::Effect,
            PageRenderRefusal::OutputTooLarge { .. } => Self::TooLarge,
            PageRenderRefusal::DomainMismatch { .. } => Self::Stale,
            PageRenderRefusal::LayoutNotTrackable => Self::Other,
        }
    }
}

/// Why `page_warp_for` built no page mesh.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(in crate::tab) enum PageWarpBuildError {
    /// Part of the footprint (or its centre) has no page image.
    BeyondHorizon,
    /// The renderer rejected the mesh (non-finite node, empty domain, bad scale).
    Warp(PageWarpError),
}

/// Bilinear point of a cyclic quad (TL, TR, BR, BL) at `(tu, tv)` — exact for the footprint, a
/// parallelogram.
fn quad_point(quad: &[[f32; 2]; 4], tu: f32, tv: f32) -> [f32; 2] {
    let lerp = |a: [f32; 2], b: [f32; 2], t: f32| [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t];
    lerp(lerp(quad[0], quad[1], tu), lerp(quad[3], quad[2], tu), tv)
}

/// The page warp of a text whose plain render is `domain` (`[W, H]` px) bound by `binding` to
/// `mapping`: node `(i, j)` is the exact page image of plain-image point `(j/(n-1)·W, i/(n-1)·H)`
/// placed by the binding (centre `(u, v)`, flat rotation, scale; `footprint_uv`), on the smallest
/// `n × n` grid of `9, 17, 33, …, PAGE_WARP_LAST_SIDE` whose cells stay within
/// `PAGE_WARP_MAX_ERROR_PX` of the mapping at every cell centre and edge midpoint. `effect_scale` =
/// `binding.scale * sqrt|det J(u, v)|` (file header).
///
/// # Errors
/// `BeyondHorizon` when a sample or the centre has no image (or no Jacobian); `Warp` when the
/// renderer's validation rejects the mesh.
pub(in crate::tab) fn page_warp_for(binding: &SurfaceBindingRec, mapping: &SurfaceMapping, domain: [u32; 2]) -> Result<PageWarp, PageWarpBuildError> {
    let size_px = [usize::try_from(domain[0]).unwrap_or(usize::MAX), usize::try_from(domain[1]).unwrap_or(usize::MAX)];
    let footprint = footprint_uv(binding, size_px);
    let sample = |tu: f32, tv: f32| mapping.forward(quad_point(&footprint, tu, tv)).ok_or(PageWarpBuildError::BeyondHorizon);
    let mut n = PAGE_WARP_FIRST_SIDE;
    let points = loop {
        // Grid sides are at most `PAGE_WARP_LAST_SIDE`: the conversions are exact.
        let step = 1.0 / (n - 1) as f32;
        let mut points = Vec::with_capacity(n * n);
        for row in 0..n {
            for col in 0..n {
                points.push(sample(col as f32 * step, row as f32 * step)?);
            }
        }
        if n >= PAGE_WARP_LAST_SIDE || max_cell_error(&points, n, &sample)? <= PAGE_WARP_MAX_ERROR_PX {
            break points;
        }
        n = n * 2 - 1;
    };
    let jacobian = mapping.jacobian([binding.u, binding.v]).ok_or(PageWarpBuildError::BeyondHorizon)?;
    let det = jacobian[0][0] * jacobian[1][1] - jacobian[0][1] * jacobian[1][0];
    let effect_scale = binding.scale * det.abs().sqrt();
    PageWarp::new(n, n, points, domain, effect_scale).map_err(PageWarpBuildError::Warp)
}

/// The largest distance between the bilinear cells of an `n × n` grid (`points`, row-major) and
/// the exact `sample`, over every cell centre and edge midpoint (stops early above the bound).
fn max_cell_error(points: &[[f32; 2]], n: usize, sample: &impl Fn(f32, f32) -> Result<[f32; 2], PageWarpBuildError>) -> Result<f32, PageWarpBuildError> {
    let step = 1.0 / (n - 1) as f32;
    let at = |col: usize, row: usize| points[row * n + col];
    let mid = |a: [f32; 2], b: [f32; 2]| [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5];
    let error = |tu: f32, tv: f32, approx: [f32; 2]| -> Result<f32, PageWarpBuildError> {
        let exact = sample(tu, tv)?;
        Ok((exact[0] - approx[0]).hypot(exact[1] - approx[1]))
    };
    let mut worst = 0.0_f32;
    for row in 0..n - 1 {
        for col in 0..n - 1 {
            let (p00, p10, p01, p11) = (at(col, row), at(col + 1, row), at(col, row + 1), at(col + 1, row + 1));
            let (tu0, tv0) = (col as f32 * step, row as f32 * step);
            let (tum, tvm) = (tu0 + step * 0.5, tv0 + step * 0.5);
            worst = worst.max(error(tum, tvm, mid(mid(p00, p10), mid(p01, p11)))?);
            worst = worst.max(error(tum, tv0, mid(p00, p10))?);
            worst = worst.max(error(tu0, tvm, mid(p00, p01))?);
            if col == n - 2 {
                worst = worst.max(error(tu0 + step, tvm, mid(p10, p11))?);
            }
            if row == n - 2 {
                worst = worst.max(error(tum, tv0 + step, mid(p01, p11))?);
            }
            if worst > PAGE_WARP_MAX_ERROR_PX {
                return Ok(worst);
            }
        }
    }
    Ok(worst)
}

/// The key of a text's vector product: its render data (the params), its plain size, its binding,
/// its projected page mesh (`cols`, `rows`, points) and the font source's identity (`fonts_epoch`, the
/// address of the installed `FontProvider`, replaced by every font reload). The mesh is the binding
/// materialized through the mapping, so a grid / source edit, a move or a live preview of the surface
/// changes the key, and an unchanged layer keeps it across frames. Allocates nothing (the render data
/// is hashed by walking it, `hash_json`).
#[must_use]
pub(in crate::tab) fn vector_key(render_data: Option<&Value>, size_px: [usize; 2], binding: Option<&SurfaceBindingRec>, mesh: Option<(usize, usize, &[[f32; 2]])>, fonts_epoch: usize) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    match render_data {
        Some(value) => hash_json(value, &mut hasher),
        None => 0_u8.hash(&mut hasher),
    }
    size_px.hash(&mut hasher);
    fonts_epoch.hash(&mut hasher);
    if let Some(binding) = binding {
        binding.surface_uid.hash(&mut hasher);
        [binding.u, binding.v, binding.rotation, binding.scale].map(f32::to_bits).hash(&mut hasher);
        binding.warp_disabled.hash(&mut hasher);
    }
    if let Some((cols, rows, points)) = mesh {
        (cols, rows).hash(&mut hasher);
        for point in points {
            point.map(f32::to_bits).hash(&mut hasher);
        }
    }
    hasher.finish()
}

/// Feeds a JSON value into `hasher` structurally (a tag per kind, object keys in their stored
/// order, numbers by their exact representation), without serializing it.
fn hash_json(value: &Value, hasher: &mut impl Hasher) {
    match value {
        Value::Null => 0_u8.hash(hasher),
        Value::Bool(b) => (1_u8, b).hash(hasher),
        Value::Number(n) => {
            2_u8.hash(hasher);
            // Every exact form the number has (an integer reads as both u64 and i64 when it fits).
            (n.as_u64(), n.as_i64(), n.as_f64().map(f64::to_bits)).hash(hasher);
        }
        Value::String(text) => (3_u8, text).hash(hasher),
        Value::Array(items) => {
            (4_u8, items.len()).hash(hasher);
            for item in items {
                hash_json(item, hasher);
            }
        }
        Value::Object(map) => {
            (5_u8, map.len()).hash(hasher);
            for (key, item) in map {
                key.hash(hasher);
                hash_json(item, hasher);
            }
        }
    }
}

/// A vector product: straight RGBA in page px, its top-left page pixel at `origin_page_px`.
#[derive(Debug, Clone)]
pub(crate) struct VectorPixels {
    pub(crate) origin_page_px: [i32; 2],
    pub(crate) size_px: [usize; 2],
    pub(crate) rgba: Arc<Vec<u8>>,
}

impl VectorPixels {
    /// The 2×2 page mesh of the product's rectangle (unclamped: a product may reach off the page),
    /// for the clips that sample through a mesh.
    #[must_use]
    pub(crate) fn rect_mesh(&self) -> TypingOverlayDeformMesh {
        // Product sides are within the renderer's 16384 px budget: the conversions are exact.
        let [x0, y0] = [self.origin_page_px[0] as f32, self.origin_page_px[1] as f32];
        let [x1, y1] = [x0 + self.size_px[0] as f32, y0 + self.size_px[1] as f32];
        TypingOverlayDeformMesh { cols: 2, rows: 2, points_px: vec![[x0, y0], [x1, y0], [x0, y1], [x1, y1]] }
    }
}

/// Everything a vector render needs, captured on the GUI thread (cheap clones).
#[derive(Clone)]
pub(crate) struct VectorRenderInput {
    pub(crate) params: TextRenderParams,
    pub(crate) binding: SurfaceBindingRec,
    pub(crate) mapping: SurfaceMapping,
    /// The plain render's size (the stored image), the page warp's domain.
    pub(crate) domain: [u32; 2],
    pub(crate) fonts: Arc<dyn FontProvider>,
}

/// The outcome of a vector render.
#[derive(Debug)]
pub(in crate::tab) enum VectorOutcome {
    Rendered(VectorPixels),
    Refused(VectorFallback),
}

/// Renders `input` as page vectors (blocking: a worker or the export thread). A page mesh that
/// cannot be built is a refusal (`Other`), like the renderer's own refusals.
///
/// # Errors
/// The renderer's error text (font, layout, effects, or `RENDER_CANCELLED` when `cancel` moved on).
pub(in crate::tab) fn render_vector(input: &VectorRenderInput, cancel: Option<(&Arc<AtomicU64>, u64)>) -> Result<VectorOutcome, String> {
    let warp = match page_warp_for(&input.binding, &input.mapping, input.domain) {
        Ok(warp) => warp,
        Err(err) => {
            ms_log::runtime_log::log_warn(format!("[typing] vector text on transformation layer {}: page mesh not built ({err:?}); drawn as raster", input.binding.surface_uid));
            return Ok(VectorOutcome::Refused(VectorFallback::Other));
        }
    };
    match render_text_to_page(&input.params, &warp, input.fonts.as_ref(), cancel)? {
        PageRenderOutcome::Rendered(rendered) => {
            let size_px = [usize::try_from(rendered.image.width).unwrap_or(0), usize::try_from(rendered.image.height).unwrap_or(0)];
            Ok(VectorOutcome::Rendered(VectorPixels { origin_page_px: rendered.origin_page_px, size_px, rgba: Arc::new(rendered.image.rgba) }))
        }
        PageRenderOutcome::Refused(refusal) => {
            Ok(VectorOutcome::Refused(VectorFallback::of_refusal(refusal)))
        }
    }
}

/// The vector product an export job carries for one text: ready pixels, or the inputs to render
/// them on the export worker (the canvas product was missing or stale).
#[derive(Clone)]
pub(crate) enum SurfaceVectorExport {
    Ready(VectorPixels),
    Render(Arc<VectorRenderInput>),
}

/// The pixels of `export` (rendering them now for `Render`; blocking, export worker only); `None`
/// when the render refused or failed (logged), so the text exports through its raster mesh.
#[must_use]
pub(crate) fn resolve_surface_vector(export: &SurfaceVectorExport, uid: &str) -> Option<VectorPixels> {
    match export {
        SurfaceVectorExport::Ready(pixels) => Some(pixels.clone()),
        SurfaceVectorExport::Render(input) => match render_vector(input, None) {
            Ok(VectorOutcome::Rendered(pixels)) => Some(pixels),
            Ok(VectorOutcome::Refused(reason)) => {
                ms_log::runtime_log::log_info(format!("[typing] export: text {uid} is drawn as raster on its vector transformation layer ({reason:?})"));
                None
            }
            Err(err) => {
                ms_log::runtime_log::log_warn(format!("[typing] export: vector render of text {uid} failed: {err}; exported as raster"));
                None
            }
        },
    }
}

/// The product's pixels as the PNG / PDF / PSD exports write them: clipped by the page mask when the
/// text's mask clip is on, and by its transformation layer's outline (`surface_clip`), both sampled
/// at each product pixel's page point (`page_size` = the flattened page's `[width, height]`).
#[must_use]
pub(crate) fn export_vector_clipped_rgba(mask: Option<&TypingMaskExportPage>, overlay: &TypingExportOverlaySnapshot, pixels: &VectorPixels, page_size: [usize; 2]) -> Vec<u8> {
    let mesh = pixels.rect_mesh();
    let mut rgba = if overlay.mask_clip_enabled {
        mask.and_then(|mask| export_clip_overlay_rgba_if_needed(mask, pixels.size_px, pixels.rgba.as_slice(), &mesh)).unwrap_or_else(|| pixels.rgba.as_ref().clone())
    } else {
        pixels.rgba.as_ref().clone()
    };
    if let Some(coverage) = overlay.surface_clip.as_deref().and_then(|clip| clip.coverage(page_size)) {
        clip::apply_coverage_to_rgba(&mut rgba, pixels.size_px, mesh.cols, mesh.rows, &mesh.points_px, coverage);
    }
    rgba
}

/// How the PSD export writes one text layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PsdTextCase {
    /// One visible text layer with its baked affine preview.
    VisibleText,
    /// A hidden editable text layer plus a visible raster of what the page shows (a warped text:
    /// its own or materialized mesh, or a vector product).
    HiddenTextAndRaster,
}

/// The PSD case of a text: a deform mesh OR a vector product makes it a warped text (the decision
/// does not hang on the mesh alone).
#[must_use]
pub(crate) fn psd_text_case(has_deform_mesh: bool, has_vector: bool) -> PsdTextCase {
    if has_deform_mesh || has_vector { PsdTextCase::HiddenTextAndRaster } else { PsdTextCase::VisibleText }
}

/// One text's vector render state.
struct VectorEntry {
    /// The key the job in flight, or `status`, belongs to.
    key: u64,
    /// The text's settled key as of the last `drive_surface_vector_renders` of its page (`None`
    /// while a drag / move shows the raster preview): what the upload and the draw compare against,
    /// so the key is hashed once per frame, not per consumer.
    seen_key: Option<u64>,
    /// The job generation; the entry's `cancel` holds the latest one (a newer job cancels it).
    generation: u64,
    cancel: Arc<AtomicU64>,
    status: VectorStatus,
}

enum VectorStatus {
    Pending,
    // The tiles are boxed: `GpuTiles` is large and `Pending` / `Fallback` are the common states.
    Ready { pixels: VectorPixels, texture: Option<Box<GpuTiles>>, texture_stale: bool },
    Fallback(VectorFallback),
}

/// A finished job (`poll_surface_vector_renders`).
struct VectorJobDone {
    uid: String,
    generation: u64,
    result: Result<VectorOutcome, String>,
}

/// The error a job reports when its worker panicked (`JobReport`'s drop).
const WORKER_PANICKED: &str = "vector render worker panicked";

/// The worker's one report of its job: sent explicitly with the result, or — when the worker
/// unwinds before that — as `WORKER_PANICKED` by its drop, so the in-flight count always comes back
/// down (a lost report would leave a slot taken for the session).
struct JobReport {
    tx: Option<mpsc::Sender<VectorJobDone>>,
    uid: String,
    generation: u64,
}

impl JobReport {
    /// Sends `result` (consumes the report: the drop then sends nothing).
    fn send(mut self, result: Result<VectorOutcome, String>) {
        self.deliver(result);
    }

    fn deliver(&mut self, result: Result<VectorOutcome, String>) {
        let Some(tx) = self.tx.take() else {
            return;
        };
        // A closed channel means the tab was dropped while this ran: nothing waits for it.
        if tx.send(VectorJobDone { uid: std::mem::take(&mut self.uid), generation: self.generation, result }).is_err() {
            ms_log::trace_log!(cat::RENDER, "surface_vector result dropped: the tab is gone");
        }
    }
}

impl Drop for JobReport {
    fn drop(&mut self) {
        if self.tx.is_some() {
            ms_log::runtime_log::log_warn(format!("[typing] vector render worker of text {} ended without a result", self.uid));
            self.deliver(Err(WORKER_PANICKED.to_owned()));
        }
    }
}

/// The vector render state of the tab: one entry per text uid that is vector-routed, the result
/// channel (made on the first job) and the count of running jobs.
#[derive(Default)]
pub(in crate::tab) struct SurfaceVectorRenders {
    entries: HashMap<String, VectorEntry>,
    channel: Option<(mpsc::Sender<VectorJobDone>, Receiver<VectorJobDone>)>,
    in_flight: usize,
    next_generation: u64,
}

impl std::fmt::Debug for SurfaceVectorRenders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SurfaceVectorRenders").field("entries", &self.entries.len()).field("in_flight", &self.in_flight).finish()
    }
}

impl SurfaceVectorRenders {
    /// Marks the canvas texture of text `uid` for a re-clip (its mask or outline changed).
    pub(in crate::tab) fn mark_texture_stale(&mut self, uid: &str) {
        if let Some(VectorEntry { status: VectorStatus::Ready { texture_stale, .. }, .. }) = self.entries.get_mut(uid) {
            *texture_stale = true;
        }
    }

    /// The ready pixels of text `uid` when they belong to `key`.
    fn ready(&self, uid: &str, key: u64) -> Option<&VectorPixels> {
        match self.entries.get(uid) {
            Some(VectorEntry { key: entry_key, status: VectorStatus::Ready { pixels, .. }, .. }) if *entry_key == key => Some(pixels),
            Some(_) | None => None,
        }
    }

    /// A new job generation.
    fn bump_generation(&mut self) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1);
        self.next_generation
    }

    /// Cancels the job of text `uid` without starting another (its result is then ignored); the
    /// entry stays `Pending` for a later dispatch.
    fn supersede(&mut self, uid: &str) {
        let generation = self.bump_generation();
        if let Some(entry) = self.entries.get_mut(uid) {
            entry.generation = generation;
            entry.cancel.store(generation, Ordering::Release);
        }
    }

    /// Forgets text `uid`: cancels its job, drops its product and texture.
    pub(in crate::tab) fn forget(&mut self, uid: &str) {
        if let Some(entry) = self.entries.remove(uid) {
            entry.cancel.store(entry.generation.wrapping_add(1), Ordering::Release);
        }
    }

    /// Forgets every text (a chapter reload): cancels every job, drops every product and texture.
    /// Results still in flight are ignored when they arrive (no entry), and still free their slot.
    pub(in crate::tab) fn clear(&mut self) {
        for (_, entry) in self.entries.drain() {
            entry.cancel.store(entry.generation.wrapping_add(1), Ordering::Release);
        }
    }

    /// Forgets every text whose uid `known` does not contain (removed or never loaded overlays).
    fn retain_known(&mut self, known: &HashSet<&str>) {
        let gone: Vec<String> = self.entries.keys().filter(|uid| !known.contains(uid.as_str())).cloned().collect();
        for uid in gone {
            self.forget(&uid);
        }
    }

    /// Drops the canvas texture of text `uid` (GPU eviction); the next upload rebuilds it. Returns
    /// whether one was held.
    pub(in crate::tab) fn evict_texture(&mut self, uid: &str) -> bool {
        match self.entries.get_mut(uid) {
            Some(VectorEntry { status: VectorStatus::Ready { texture, texture_stale, .. }, .. }) => {
                *texture_stale = true;
                texture.take().is_some()
            }
            Some(_) | None => false,
        }
    }

    /// `(uid, product bytes)` of every held canvas texture (GPU accounting).
    pub(in crate::tab) fn texture_bytes(&self) -> Vec<(&str, u64)> {
        self.entries
            .iter()
            .filter_map(|(uid, entry)| match &entry.status {
                VectorStatus::Ready { pixels, texture: Some(_), .. } => Some((uid.as_str(), u64::try_from(pixels.size_px[0].saturating_mul(pixels.size_px[1]).saturating_mul(4)).unwrap_or(u64::MAX))),
                VectorStatus::Ready { texture: None, .. } | VectorStatus::Pending | VectorStatus::Fallback(_) => None,
            })
            .collect()
    }
}

impl TypingTextOverlayLayer {
    /// [`vector_route`] of overlay `idx` (its kind, binding and the projected layer it names).
    #[must_use]
    pub(in crate::tab) fn surface_vector_route(&self, idx: usize) -> SurfaceRenderRoute {
        let Some(overlay) = self.overlays.get(idx) else {
            return SurfaceRenderRoute::Raster;
        };
        let surface = overlay.surface_binding.as_ref().and_then(|binding| self.transform_layers.surface(overlay.page_idx, &binding.surface_uid));
        vector_route(overlay.kind == TypingOverlayKind::Text, overlay.surface_binding.as_ref(), surface)
    }

    /// The identity of the installed font source (replaced by every font reload), for `vector_key`.
    fn fonts_epoch(&self) -> usize {
        Arc::as_ptr(&self.font_provider).cast::<()>().addr()
    }

    /// The key of overlay `idx`'s product NOW (hashed), when it is vector-routed and settled (no
    /// editor drag of its transformation layer and no move of the text open: those show the raster
    /// preview). Per-frame consumers read the entry's `seen_key` instead.
    fn settled_vector_key(&self, idx: usize) -> Option<u64> {
        if self.surface_vector_route(idx) != SurfaceRenderRoute::Vector {
            return None;
        }
        let overlay = self.overlays.get(idx)?;
        let binding = overlay.surface_binding.as_ref()?;
        let surface_dragged = self.transform_layers.drag.as_ref().is_some_and(|drag| drag.page_idx == overlay.page_idx && drag.uid == binding.surface_uid);
        let moving = self.move_session.as_ref().is_some_and(|session| session.target == TypingLayerMoveTarget::Overlay(idx));
        let dragged = self.drag_state.as_ref().is_some_and(|state| state.overlay_idx == idx);
        if surface_dragged || moving || dragged {
            return None;
        }
        let mesh = overlay.deform_mesh.as_ref().map(|mesh| (mesh.cols, mesh.rows, mesh.points_px.as_slice()));
        Some(vector_key(overlay.render_data_json.as_ref(), overlay.size_px, Some(binding), mesh, self.fonts_epoch()))
    }

    /// The CURRENT vector product of overlay `idx` (vector-routed, settled, rendered for its
    /// present key, hashed now: the export's one-off question); `None` draws the raster warp.
    #[must_use]
    pub(in crate::tab) fn current_surface_vector(&self, idx: usize) -> Option<&VectorPixels> {
        let key = self.settled_vector_key(idx)?;
        self.transform_layers.vector.ready(&self.overlays.get(idx)?.uid, key)
    }

    /// The inputs of a vector render of overlay `idx` (`None`: no render data, an unparsable one,
    /// or no usable mapping).
    fn vector_render_input(&self, idx: usize) -> Option<VectorRenderInput> {
        let overlay = self.overlays.get(idx)?;
        let binding = overlay.surface_binding.clone()?;
        let mapping = self.transform_layers.mapping(overlay.page_idx, &binding.surface_uid)?;
        let params = text_render_params_from_render_data(overlay.render_data_json.as_ref()?)?;
        // The `CustomRasterLines` layout image sits next to the text, as for its edit renders.
        let params = match self.text_images_save_dir.as_deref() {
            Some(dir) => render_params_with_adjacent_layout_path(dir, &overlay.file_name, &params),
            None => params,
        };
        let domain = [u32::try_from(overlay.size_px[0]).ok()?, u32::try_from(overlay.size_px[1]).ok()?];
        Some(VectorRenderInput { params, binding, mapping, domain, fonts: Arc::clone(&self.font_provider) })
    }

    /// Once per drawn page: hashes the key of every vector-routed text of `page_idx` ONCE (stored
    /// as the entry's `seen_key` for the frame's upload and draw), cancels the job of every text
    /// whose key moved (even when no slot is free: a stale job never runs on), dispatches the missing
    /// or stale products at most `MAX_IN_FLIGHT` at once (latest-wins), and forgets the entries of
    /// texts no longer routed.
    pub(in crate::tab) fn drive_surface_vector_renders(&mut self, page_idx: usize) {
        let mut wanted: Vec<(usize, u64)> = Vec::new();
        let mut not_routed: Vec<String> = Vec::new();
        let mut seen: Vec<(String, Option<u64>)> = Vec::new();
        for (idx, overlay) in self.overlays.iter().enumerate() {
            if overlay.page_idx != page_idx {
                continue;
            }
            if self.surface_vector_route(idx) != SurfaceRenderRoute::Vector {
                not_routed.push(overlay.uid.clone());
                continue;
            }
            let key = self.settled_vector_key(idx);
            seen.push((overlay.uid.clone(), key));
            if let Some(key) = key
                && self.transform_layers.vector.entries.get(&overlay.uid).is_none_or(|entry| entry.key != key)
            {
                wanted.push((idx, key));
            }
        }
        let renders = &mut self.transform_layers.vector;
        for uid in not_routed {
            renders.forget(&uid);
        }
        for (uid, key) in seen {
            if let Some(entry) = renders.entries.get_mut(&uid) {
                entry.seen_key = key;
            }
        }
        for (idx, key) in wanted {
            let Some(uid) = self.overlays.get(idx).map(|overlay| overlay.uid.clone()) else {
                continue;
            };
            if self.transform_layers.vector.in_flight >= MAX_IN_FLIGHT {
                // No slot: still cancel the superseded job now; the text is dispatched when a
                // slot frees (its entry keeps the old key, so the next drive wants it again).
                if matches!(self.transform_layers.vector.entries.get(&uid), Some(VectorEntry { status: VectorStatus::Pending, .. })) {
                    self.transform_layers.vector.supersede(&uid);
                }
                continue;
            }
            let input = self.vector_render_input(idx);
            self.start_vector_job(uid, key, input);
        }
    }

    /// Starts the job of text `uid` for `key` (cancelling its previous one); with no `input` the
    /// entry is a fallback at once.
    fn start_vector_job(&mut self, uid: String, key: u64, input: Option<VectorRenderInput>) {
        let renders = &mut self.transform_layers.vector;
        let generation = renders.bump_generation();
        let cancel = match renders.entries.get(&uid) {
            Some(entry) => Arc::clone(&entry.cancel),
            None => Arc::new(AtomicU64::new(generation)),
        };
        cancel.store(generation, Ordering::Release);
        let Some(input) = input else {
            ms_log::runtime_log::log_info(format!("[typing] text {uid} on a vector transformation layer has no usable render data or mapping; drawn as raster"));
            renders.entries.insert(uid, VectorEntry { key, seen_key: Some(key), generation, cancel, status: VectorStatus::Fallback(VectorFallback::Other) });
            return;
        };
        let tx = renders.channel.get_or_insert_with(mpsc::channel).0.clone();
        renders.entries.insert(uid.clone(), VectorEntry { key, seen_key: Some(key), generation, cancel: Arc::clone(&cancel), status: VectorStatus::Pending });
        renders.in_flight += 1;
        ms_log::trace_log!(cat::RENDER, "surface_vector dispatch uid={} generation={}", uid, generation);
        let report = JobReport { tx: Some(tx), uid, generation };
        thread::spawn(move || {
            // The report is sent on return, or by its drop if the render unwinds.
            let result = render_vector(&input, Some((&cancel, generation)));
            report.send(result);
        });
    }

    /// Applies the finished vector jobs (a job a newer one superseded is dropped) and forgets the
    /// entries of texts that no longer exist (a removed layer, a reloaded chapter). Returns whether
    /// anything changed (the caller repaints).
    pub(in crate::tab) fn poll_surface_vector_renders(&mut self) -> bool {
        if !self.transform_layers.vector.entries.is_empty() {
            let known: HashSet<&str> = self.overlays.iter().map(|overlay| overlay.uid.as_str()).collect();
            self.transform_layers.vector.retain_known(&known);
        }
        let renders = &mut self.transform_layers.vector;
        let Some((_, rx)) = renders.channel.as_ref() else {
            return false;
        };
        let mut changed = false;
        while let Ok(done) = rx.try_recv() {
            renders.in_flight = renders.in_flight.saturating_sub(1);
            changed = true;
            if renders.entries.get(&done.uid).is_none_or(|entry| entry.generation != done.generation) {
                continue;
            }
            let status = match done.result {
                Ok(VectorOutcome::Rendered(pixels)) => VectorStatus::Ready { pixels, texture: None, texture_stale: true },
                Ok(VectorOutcome::Refused(reason)) => {
                    ms_log::runtime_log::log_info(format!("[typing] text {} on a vector transformation layer is drawn as raster ({reason:?})", done.uid));
                    VectorStatus::Fallback(reason)
                }
                Err(err) if err == RENDER_CANCELLED => {
                    // Only a newer job or a removal cancels, and both change the generation: a
                    // cancelled LATEST job is forgotten so the next drive dispatches it again.
                    renders.entries.remove(&done.uid);
                    continue;
                }
                Err(err) => {
                    ms_log::runtime_log::log_warn(format!("[typing] vector render of text {} failed: {err}; drawn as raster", done.uid));
                    VectorStatus::Fallback(VectorFallback::Other)
                }
            };
            if let Some(entry) = renders.entries.get_mut(&done.uid) {
                entry.status = status;
            }
        }
        changed
    }

    /// Uploads (clipped like the raster texture: page mask when on, transformation-layer outline;
    /// GUI-thread work) the canvas textures of current products that have none or a stale one, while
    /// `byte_budget` lasts (each product counts its RGBA bytes; the raster uploads of the frame took
    /// their share first). Returns the bytes uploaded.
    pub(in crate::tab) fn upload_surface_vector_textures(&mut self, ctx: &egui::Context, mask_layer: &TypingMaskLayer, byte_budget: usize) -> usize {
        let mut todo: Vec<(usize, String, u64)> = Vec::new();
        for (idx, overlay) in self.overlays.iter().enumerate() {
            if let Some(VectorEntry { key, seen_key: Some(seen), status: VectorStatus::Ready { texture, texture_stale, .. }, .. }) = self.transform_layers.vector.entries.get(&overlay.uid)
                && key == seen
                && (texture.is_none() || *texture_stale)
            {
                todo.push((idx, overlay.uid.clone(), *key));
            }
        }
        let mut uploaded = 0usize;
        for (idx, uid, key) in todo {
            if uploaded >= byte_budget {
                break;
            }
            let Some(pixels) = self.transform_layers.vector.ready(&uid, key).cloned() else {
                continue;
            };
            let (page_idx, mask_clip, binding) = {
                let overlay = &self.overlays[idx];
                (overlay.page_idx, overlay.mask_clip_enabled, overlay.surface_binding.clone())
            };
            let coverage = self.surface_coverage_for(page_idx, binding.as_ref());
            let mesh = pixels.rect_mesh();
            let mut rgba = if mask_clip && let Some(mask_size) = mask_layer.page_mask_size(page_idx) {
                // Unclamped page UV (the product may reach off the page; the mask sampler clamps).
                // Page sides are far below 2^24: the conversions are exact.
                let uv: Vec<[f32; 2]> = mesh.points_px.iter().map(|p| [p[0] / mask_size[0].max(1) as f32, p[1] / mask_size[1].max(1) as f32]).collect();
                mask_layer.clip_overlay_rgba_if_needed(page_idx, pixels.size_px, &pixels.rgba, mesh.cols, mesh.rows, &uv).unwrap_or_else(|| pixels.rgba.as_ref().clone())
            } else {
                pixels.rgba.as_ref().clone()
            };
            if let Some(coverage) = coverage {
                clip::apply_coverage_to_rgba(&mut rgba, pixels.size_px, mesh.cols, mesh.rows, &mesh.points_px, &coverage);
            }
            uploaded = uploaded.saturating_add(rgba.len());
            let image = ColorImage::from_rgba_unmultiplied(pixels.size_px, &rgba);
            if let Some(VectorEntry { status: VectorStatus::Ready { texture, texture_stale, .. }, .. }) = self.transform_layers.vector.entries.get_mut(&uid) {
                // Kept even when the grid is refused (logged once by `GpuTiles`), so the product is
                // not re-clipped every frame.
                texture.get_or_insert_with(|| Box::new(GpuTiles::new(format!("typing-surface-vector-{uid}")))).upload(ctx, &image);
                *texture_stale = false;
            }
        }
        uploaded
    }

    /// Draws, for overlay `idx`, its current product (current = its key as hashed by this frame's
    /// drive) over the product's page rectangle (unclamped: it may reach off the page, the painter
    /// clips it) instead of its raster warp, tinted by `tint`. Returns `false` (nothing drawn: draw
    /// the raster warp) when there is no current uploaded product. A one-tile product draws the
    /// former 2x2 rectangle mesh exactly.
    pub(in crate::tab) fn paint_surface_vector(&mut self, idx: usize, painter: &egui::Painter, view: PageView, tint: egui::Color32) -> bool {
        let Some(uid) = self.overlays.get(idx).map(|overlay| overlay.uid.as_str()) else { return false };
        match self.transform_layers.vector.entries.get_mut(uid) {
            // A stale texture (a re-clip pending, uploaded before the draw) still shows: no
            // one-frame flash of the raster on a mask edit.
            Some(VectorEntry { key, seen_key: Some(seen), status: VectorStatus::Ready { pixels, texture: Some(texture), .. }, .. }) if key == seen => {
                let mesh = pixels.rect_mesh();
                let (top_left, bottom_right) = (mesh.points_px[0], mesh.points_px[3]);
                let scene = |p: [f32; 2]| Pos2::new(view.image_rect.left() + p[0] * view.zoom, view.image_rect.top() + p[1] * view.zoom);
                let (a, b) = (scene(top_left), scene(bottom_right));
                texture.paint_scene_mesh(painter, &[a, Pos2::new(b.x, a.y), Pos2::new(a.x, b.y), b], 2, 2, tint)
            }
            Some(VectorEntry { .. }) | None => false,
        }
    }

    /// The vector textures for the GPU accounting (`gpu_memory_snapshot`): `(overlay index, uid,
    /// bytes)` of every held one whose text still exists.
    #[must_use]
    pub(in crate::tab) fn surface_vector_textures(&self) -> Vec<(usize, &str, u64)> {
        let index: HashMap<&str, usize> = self.overlays.iter().enumerate().map(|(idx, overlay)| (overlay.uid.as_str(), idx)).collect();
        self.transform_layers.vector.texture_bytes().into_iter().filter_map(|(uid, bytes)| index.get(uid).map(|idx| (*idx, uid, bytes))).collect()
    }

    /// The vector product overlay `idx` exports with: the current one, else (vector-routed) the
    /// inputs for the export worker to render it; `None` for a raster-routed text.
    #[must_use]
    pub(in crate::tab) fn export_surface_vector(&self, idx: usize) -> Option<SurfaceVectorExport> {
        if self.surface_vector_route(idx) != SurfaceRenderRoute::Vector {
            return None;
        }
        if let Some(pixels) = self.current_surface_vector(idx) {
            return Some(SurfaceVectorExport::Ready(pixels.clone()));
        }
        self.vector_render_input(idx).map(|input| SurfaceVectorExport::Render(Arc::new(input)))
    }

    /// The fallback classes of the vector-routed texts of transformation layer `surface_uid` on
    /// `page_idx` that are drawn as raster, with their counts, sorted (the panel's note).
    #[must_use]
    pub(in crate::tab) fn surface_vector_fallbacks(&self, page_idx: usize, surface_uid: &str) -> Vec<(VectorFallback, usize)> {
        let mut counts: std::collections::BTreeMap<VectorFallback, usize> = std::collections::BTreeMap::new();
        for overlay in self.overlays.iter().filter(|overlay| overlay.page_idx == page_idx && overlay.surface_binding.as_ref().is_some_and(|binding| binding.surface_uid == surface_uid)) {
            if let Some(VectorEntry { status: VectorStatus::Fallback(reason), .. }) = self.transform_layers.vector.entries.get(&overlay.uid) {
                *counts.entry(*reason).or_default() += 1;
            }
        }
        counts.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    //! The runtime lifecycle of the vector products: removal, reload and unknown uids free them and
    //! cancel their jobs, a superseded job is cancelled without a free slot, a worker that unwinds
    //! still reports, and the GPU accounting / eviction see the textures.
    use super::*;
    use crate::tab::tests::{layer_with_doc_text_nodes, remove_fixture_dir};

    fn pixels() -> VectorPixels {
        VectorPixels { origin_page_px: [1, 2], size_px: [2, 2], rgba: Arc::new(vec![255; 16]) }
    }

    /// Inserts a `status` entry for `uid` (generation 1) and returns its cancel token.
    fn insert(renders: &mut SurfaceVectorRenders, uid: &str, status: VectorStatus) -> Arc<AtomicU64> {
        let cancel = Arc::new(AtomicU64::new(1));
        renders.entries.insert(uid.to_owned(), VectorEntry { key: 7, seen_key: Some(7), generation: 1, cancel: Arc::clone(&cancel), status });
        cancel
    }

    #[test]
    fn forgetting_or_clearing_drops_the_product_and_cancels_the_job() {
        let mut renders = SurfaceVectorRenders::default();
        let cancel = insert(&mut renders, "a", VectorStatus::Pending);
        renders.forget("a");
        assert!(renders.entries.is_empty());
        assert_ne!(cancel.load(Ordering::Acquire), 1, "the running job sees a newer generation");
        let first = insert(&mut renders, "a", VectorStatus::Pending);
        let second = insert(&mut renders, "b", VectorStatus::Ready { pixels: pixels(), texture: None, texture_stale: true });
        renders.clear();
        assert!(renders.entries.is_empty(), "a reload forgets every text");
        assert_ne!(first.load(Ordering::Acquire), 1);
        assert_ne!(second.load(Ordering::Acquire), 1);
    }

    #[test]
    fn removed_and_unknown_texts_lose_their_products() {
        let dir = std::env::temp_dir().join(format!("typ_tl_vector_life_{}", std::process::id()));
        let (mut layer, _doc) = layer_with_doc_text_nodes(&dir, &["ta", "tb"]);
        let uid_a = layer.overlays[0].uid.clone();
        let uid_b = layer.overlays[1].uid.clone();
        insert(&mut layer.transform_layers.vector, &uid_a, VectorStatus::Pending);
        insert(&mut layer.transform_layers.vector, &uid_b, VectorStatus::Pending);
        insert(&mut layer.transform_layers.vector, "gone", VectorStatus::Pending);
        // The poll forgets a uid no overlay carries.
        assert!(!layer.poll_surface_vector_renders(), "no result arrived");
        assert!(!layer.transform_layers.vector.entries.contains_key("gone"));
        // Removing a text's runtime forgets its product.
        layer.remove_overlay_runtime(0);
        assert!(!layer.transform_layers.vector.entries.contains_key(&uid_a));
        assert!(layer.transform_layers.vector.entries.contains_key(&uid_b), "another text keeps its own");
        remove_fixture_dir(&dir);
    }

    #[test]
    fn a_superseded_job_is_cancelled_even_without_a_free_slot() {
        let mut renders = SurfaceVectorRenders::default();
        let cancel = insert(&mut renders, "a", VectorStatus::Pending);
        renders.in_flight = MAX_IN_FLIGHT;
        // The inserted entry's job is generation 1; the counter is past it, as after a dispatch.
        renders.next_generation = 1;
        renders.supersede("a");
        let generation = renders.entries["a"].generation;
        assert_ne!(generation, 1);
        assert_eq!(cancel.load(Ordering::Acquire), generation, "the stale job stops at its next check");
        assert!(matches!(renders.entries["a"].status, VectorStatus::Pending), "dispatched again when a slot frees");
        assert_eq!(renders.entries["a"].key, 7, "the old key keeps the text wanted");
    }

    #[test]
    fn a_worker_that_unwinds_still_frees_its_slot() {
        let (tx, rx) = mpsc::channel();
        let report = JobReport { tx: Some(tx.clone()), uid: "a".into(), generation: 3 };
        // A worker that panics drops its report without sending.
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _held = report;
            panic!("render panicked");
        }));
        assert!(unwound.is_err());
        let done = rx.try_recv().expect("the drop reports");
        assert_eq!((done.uid.as_str(), done.generation), ("a", 3));
        assert!(matches!(done.result, Err(ref err) if err == WORKER_PANICKED));
        // A normal return reports exactly once.
        JobReport { tx: Some(tx), uid: "b".into(), generation: 4 }.send(Ok(VectorOutcome::Refused(VectorFallback::Other)));
        assert_eq!(rx.try_recv().map(|done| done.generation).ok(), Some(4));
        assert!(rx.try_recv().is_err(), "no second report from the drop");
        // `poll` gives the slot back on such a report.
        let dir = std::env::temp_dir().join(format!("typ_tl_vector_panic_{}", std::process::id()));
        let (mut layer, _doc) = layer_with_doc_text_nodes(&dir, &["ta"]);
        let (tx, rx) = mpsc::channel();
        drop(JobReport { tx: Some(tx.clone()), uid: "c".into(), generation: 9 });
        layer.transform_layers.vector.channel = Some((tx, rx));
        layer.transform_layers.vector.in_flight = 1;
        assert!(layer.poll_surface_vector_renders());
        assert_eq!(layer.transform_layers.vector.in_flight, 0);
        remove_fixture_dir(&dir);
    }

    #[test]
    fn product_textures_are_accounted_and_evictable() {
        let ctx = egui::Context::default();
        let texture = GpuTiles::uploaded(&ctx, "test", &ColorImage::new([2, 2], vec![egui::Color32::WHITE; 4])).map(Box::new);
        assert!(texture.is_some());
        let mut renders = SurfaceVectorRenders::default();
        insert(&mut renders, "a", VectorStatus::Ready { pixels: pixels(), texture, texture_stale: false });
        insert(&mut renders, "b", VectorStatus::Pending);
        assert_eq!(renders.texture_bytes(), vec![("a", 16)], "only held textures count");
        assert!(renders.evict_texture("a"));
        assert!(renders.texture_bytes().is_empty());
        assert!(matches!(renders.entries["a"].status, VectorStatus::Ready { texture: None, texture_stale: true, .. }), "rebuilt by the next upload");
        assert!(!renders.evict_texture("b"));
    }
}
