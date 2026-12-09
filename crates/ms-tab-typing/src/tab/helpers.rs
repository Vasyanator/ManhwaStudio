/*
File: tab/helpers.rs

Purpose:
Free-function helpers for the typing tab: selection/page geometry resolution,
bubble seed-text selection, overlay runtime materialization/merge, and the
overlay/layout image file IO and legacy `text_info.json` loader routines.

Main responsibilities:
- resolve drawn selections to a page and compute page-pixel geometry;
- pick and prefer seed text for a selection from nearby bubble anchors;
- build overlay runtimes from doc nodes and decoded legacy entries, and merge
  freshly-loaded legacy overlays into an existing set;
- name/save overlay and adjacent layout images, read RGBA from file/clipboard,
  and load typing overlays/page sizes from a directory.

Notes:
Extracted verbatim from `tab.rs`. Free fns are `pub(super)` so `tab.rs` and
sibling submodules of `tab` can use them. `use super::*;` pulls in the parent
module's types and imports.

Contracts:
- A created overlay's `file_name` is `typing_overlay_p{page+1:04}_{uid}.png`
  (`created_overlay_file_name`), minted from the overlay's own fresh v4 uid, so uniqueness is
  STRUCTURAL (no filesystem probe, no clock). It is a RUNTIME handle only: the doc owns the persisted
  name, and a reloaded overlay's handle is rebuilt from the uid by `text_runtime_from_doc_node`. The
  `typing_overlay_p{page:04}_` prefix stays because `page_ops` documents it as the typing overlay PNG
  shape in `text_images/`; nothing parses what follows it.
- `save_drawn_lines_layout_image_if_needed` writes the `CustomRasterLines` `_layout.png`, whose disk
  copy is its SOLE store (the renderer reads it back); it derives from `file_name` + dimensions only,
  so it is the only disk artifact keyed to a created overlay's `file_name`.
- `BubbleClass::Hint` bubbles are never a text source: a hint's single line lives in `Bubble.text`
  (the field a replica's translation uses) and `BubbleClass::from_str` falls back to `Text`, so the class
  must be checked explicitly. `pick_bubble_text_for_selection` filters hints out of the create-drag
  seed candidates, and `bubble_offers_create_text_header` (body of `CanvasHooks::has_bubble_header`)
  withholds «Создать текст» — load-bearing, because a hint with
  `extra["hint_show_outside_translation"] == true` IS drawn here. Any new bubble -> text path adds the
  same check.
*/

use super::*;

pub(super) fn contains_any_page(canvas: &CanvasView, project: &ProjectData, pos: Pos2) -> bool {
    project.pages.iter().any(|page| {
        canvas
            .page_scene_rect(page.idx)
            .map(|rect| rect.contains(pos))
            .unwrap_or(false)
    })
}

pub(super) fn viewport_center_page_px_for_page(
    canvas_rect: Rect,
    canvas: &CanvasView,
    project: &ProjectData,
) -> [f32; 2] {
    let current_idx = canvas.current_page_idx();
    let page_rect = canvas.page_scene_rect(current_idx).or_else(|| {
        project
            .pages
            .first()
            .and_then(|p| canvas.page_scene_rect(p.idx))
    });
    let Some(page_rect) = page_rect else {
        return [0.5, 0.5];
    };
    if !page_rect.is_positive() {
        return [0.5, 0.5];
    }
    let center_scene = canvas_rect.center();
    let clamped_scene = Pos2::new(
        center_scene.x.clamp(page_rect.left(), page_rect.right()),
        center_scene.y.clamp(page_rect.top(), page_rect.bottom()),
    );
    page_px_from_scene(page_rect, canvas.zoom(), clamped_scene)
}

pub(super) fn resolve_selection_to_page(
    canvas: &CanvasView,
    project: &ProjectData,
    selection_rect: Rect,
) -> Option<(usize, Rect, Rect)> {
    let mut best_area = 0.0_f32;
    let mut best_page: Option<(usize, Rect)> = None;

    for page in &project.pages {
        let Some(page_rect) = canvas.page_scene_rect(page.idx) else {
            continue;
        };
        let intersection = page_rect.intersect(selection_rect);
        if !intersection.is_positive() {
            continue;
        }
        let area = intersection.width() * intersection.height();
        if area > best_area {
            best_area = area;
            best_page = Some((page.idx, page_rect));
        }
    }

    let (page_idx, page_rect) = best_page?;
    let scene_rect = selection_rect.intersect(page_rect);
    if !scene_rect.is_positive() {
        return None;
    }
    Some((page_idx, page_rect, scene_rect))
}

pub(super) fn selection_width_in_source_px(
    canvas: &CanvasView,
    page_idx: usize,
    page_rect: Rect,
    scene_rect: Rect,
) -> u32 {
    if !page_rect.is_positive() || !scene_rect.is_positive() {
        return 0;
    }

    let source_w = canvas
        .overlay_size(page_idx)
        .map(|size| size[0] as f32)
        .unwrap_or_else(|| {
            let zoom = canvas.state.zoom.max(f32::EPSILON);
            (page_rect.width() / zoom).max(1.0)
        });
    let ratio = (scene_rect.width() / page_rect.width().max(1.0)).clamp(0.0, 1.0);
    (source_w * ratio).round().max(1.0) as u32
}

pub(super) fn selection_center_page_px(page_rect: Rect, scene_rect: Rect, zoom: f32) -> [f32; 2] {
    page_px_from_scene(page_rect, zoom, scene_rect.center())
}

pub(super) fn is_font_family_bound(ctx: &egui::Context, family: &egui::FontFamily) -> bool {
    ctx.fonts(|fonts| fonts.definitions().families.contains_key(family))
}

/// Reports whether `bubble` is a hint bubble (an author note, not a replica).
///
/// A hint's single line lives in `Bubble.text`, so every text-seeding or replica-oriented path in
/// this tab must exclude it explicitly — the class is otherwise indistinguishable from a plain text
/// bubble, since [`BubbleClass::from_str`] falls back to `Text` for anything unknown.
#[must_use]
pub(super) fn is_hint_bubble(bubble: &Bubble) -> bool {
    bubble.bubble_class.as_deref().map(BubbleClass::from_str) == Some(BubbleClass::Hint)
}

/// Decides whether a read-only aside for `bubble` offers the «Создать текст» header button.
///
/// The button seeds a text layer from the bubble's own area rect, so it requires an area rect AND a
/// class whose content is a replica. A hint that opted into being shown outside the translation tab
/// IS drawn here, so the class guard — not the rect — is what keeps an author note from becoming a
/// text layer.
#[must_use]
pub(super) fn bubble_offers_create_text_header(bubble: &Bubble) -> bool {
    !is_hint_bubble(bubble) && bubble_rect_coords(bubble).is_some()
}

/// Picks the seed text for a freshly drawn typing selection from the bubble anchor closest to the
/// selection center whose anchor falls inside the selection rectangle.
///
/// A multi-area `ImageBubble` is a single `Bubble` in the data model but splits into one read-only
/// aside per text area, each with its own anchor. To match what the user sees, every image text
/// area is treated as an independent anchor candidate here; a plain text bubble contributes its one
/// `img_u`/`img_v` anchor. Hint bubbles are never candidates: their line is an author note, not a
/// replica, so it must never seed a text layer. Returns `None` when no eligible anchor with
/// non-empty text overlaps.
pub(super) fn pick_bubble_text_for_selection(
    bubbles: &[Bubble],
    page_idx: usize,
    scene_rect: Rect,
    page_rect: Rect,
) -> Option<String> {
    let selection_center = scene_rect.center();
    let mut best: Option<(f32, String)> = None;

    let mut consider = |anchor_uv: (f32, f32), text: String| {
        if text.is_empty() {
            return;
        }
        let anchor_pos = scene_from_uv(page_rect, anchor_uv.0, anchor_uv.1);
        if !scene_rect.contains(anchor_pos) {
            return;
        }
        let dist_sq = selection_center.distance_sq(anchor_pos);
        let should_replace = best
            .as_ref()
            .is_none_or(|(best_dist, _)| dist_sq < *best_dist);
        if should_replace {
            best = Some((dist_sq, text));
        }
    };

    // Hints are filtered out here rather than inside `consider`, so they are rejected on BOTH paths
    // (whole-bubble anchor and any future area anchor) regardless of what they carry in `extra`.
    for bubble in bubbles
        .iter()
        .filter(|bubble| bubble.img_idx == page_idx && !is_hint_bubble(bubble))
    {
        // Image bubbles expose one anchor per text area (matching the split read-only asides); text
        // bubbles expose a single anchor at `img_u`/`img_v`.
        let areas = parse_image_text_areas(bubble);
        if areas.is_empty() {
            consider(
                (bubble.img_u, bubble.img_v),
                preferred_bubble_seed_text(bubble),
            );
        } else {
            for area in &areas {
                consider(
                    (area.anchor.x, area.anchor.y),
                    preferred_area_seed_text(area),
                );
            }
        }
    }

    best.map(|(_, text)| text)
}

/// Seed text for a plain text bubble: the translation when present, otherwise the original.
pub(super) fn preferred_bubble_seed_text(bubble: &ms_project::Bubble) -> String {
    let translated = bubble.text.trim();
    if !translated.is_empty() {
        return translated.to_string();
    }
    bubble.original_text.trim().to_string()
}

/// Seed text for one image text area: the translation when present, otherwise the original. The
/// description is intentionally excluded so a selection never seeds editor text with a note.
pub(super) fn preferred_area_seed_text(area: &ms_canvas::ImageTextArea) -> String {
    let translated = area.translation.trim();
    if !translated.is_empty() {
        return translated.to_string();
    }
    area.original.trim().to_string()
}

/// Flattens a `ColorImage` into a row-major STRAIGHT (un-premultiplied) RGBA byte buffer (4 bytes/pixel),
/// the `source_rgba` layout every consumer expects. egui `Color32` stores PREMULTIPLIED bytes, so we use
/// `to_srgba_unmultiplied()` (NOT `to_array()`, which would return premultiplied). Every consumer of
/// `source_rgba` treats it as straight alpha — the display upload and effects/mask-clip paths feed it
/// back through `ColorImage::from_rgba_unmultiplied`, and the export composite blends it as straight — so
/// emitting premultiplied here would premultiply the text TWICE, darkening semi-transparent (antialiased
/// stroke) edges to gray.
pub(super) fn color_image_to_rgba(image: &ColorImage) -> Vec<u8> {
    let mut out = Vec::with_capacity(image.pixels.len() * 4);
    for px in &image.pixels {
        out.extend_from_slice(&px.to_srgba_unmultiplied());
    }
    out
}

/// Page placement of one typing overlay: where it sits on its page and how it is transformed and
/// clipped. Shared by the doc-node runtime constructor ([`text_runtime_from_doc_node`]) and the
/// legacy storage-entry encoder (`codec::build_storage_overlay_entry`), so both take the same six
/// fields in one value instead of six positional arguments.
#[derive(Clone, Debug)]
pub(super) struct OverlayPlacement {
    /// Overlay center in page pixels.
    pub(super) center_page_px: [f32; 2],
    /// User scale factor (1.0 = rendered size).
    pub(super) scale: f32,
    /// Rotation in DEGREES (the runtime's `angle_deg`; the storage encoder converts to radians).
    pub(super) rotation_deg: f32,
    /// Optional mesh deformation in overlay-local pixels.
    pub(super) deform_mesh: Option<TypingOverlayDeformMesh>,
    /// Whether the overlay is clipped by the page's typing mask.
    pub(super) mask_clip_enabled: bool,
    /// The overlay's text-layer index on its page.
    pub(super) layer_idx: usize,
}

#[cfg(test)]
impl OverlayPlacement {
    /// Identity placement at `center_page_px`: scale 1, no rotation, no mesh, no mask clip, layer 0.
    pub(super) fn at(center_page_px: [f32; 2]) -> Self {
        Self {
            center_page_px,
            scale: 1.0,
            rotation_deg: 0.0,
            deform_mesh: None,
            mask_clip_enabled: false,
            layer_idx: 0,
        }
    }
}

/// Materializes a typing overlay runtime from a doc Text node's projected fields. `is_image` selects
/// the runtime image kind for placed-PNG overlays. Used by
/// `sync_from_doc` when a doc Text node has no local runtime (the migrated-chapter case, where the
/// legacy `text_info.json` loader populated nothing). The rendered-PNG `file_name` is reconstructed
/// deterministically from `page_idx`+`uid` via [`persist::text_image_file_name`] — the SAME name the
/// doc's text flush (`write_text_image`) writes — so a later placement-save/flush round-trips. Pure
/// (no egui), so it is unit-testable. The new runtime starts with no GPU texture and is stale, so the
/// caller queues it for upload.
pub(super) fn text_runtime_from_doc_node(
    uid: &str,
    page_idx: usize,
    placement: OverlayPlacement,
    is_image: bool,
    render_data_json: Option<Value>,
    size_px: [usize; 2],
    source_rgba: Vec<u8>,
) -> TypingOverlayRuntime {
    TypingOverlayRuntime {
        uid: uid.to_string(),
        kind: if is_image {
            TypingOverlayKind::Image
        } else {
            TypingOverlayKind::Text
        },
        page_idx,
        center_page_px: placement.center_page_px,
        mask_clip_enabled: placement.mask_clip_enabled,
        layer_idx: placement.layer_idx,
        // Doc-only composite metadata: like `extra`, assigned by `sync_from_doc` right after this
        // call; the defaults (ungrouped, visible) are what a node without them composites as.
        group_uid: None,
        visible: true,
        user_scale: placement.scale,
        angle_deg: placement.rotation_deg,
        deform_mesh: placement.deform_mesh,
        // Doc-only placement metadata: like `extra`, assigned by `sync_from_doc` right after this call.
        surface_binding: None,
        file_name: ms_models::layer_model::persist::text_image_file_name(page_idx, uid),
        original_file_name: None,
        render_data_json,
        size_px,
        source_rgba,
        // Centering-assist centers are NOT a constructor parameter: `sync_from_doc` assigns them
        // from the doc node right after this call, next to the pixels they belong to. A caller
        // that skips that assignment gets the neutral default.
        extra: RenderedTextExtraInfo::default(),
        // No centering-assist frame until the reconciliation creates one for the selected overlay.
        centering_frame: None,
        texture: None,
        display_texture_stale: true,
        last_texture_used_frame: 0,
    }
}

/// Builds an overlay runtime from a freshly-decoded legacy `text_info.json` entry. Fresh runtimes
/// start with no GPU texture and are stale, so the caller queues them for upload.
pub(super) fn runtime_from_decoded(entry: TypingOverlayDecoded) -> TypingOverlayRuntime {
    TypingOverlayRuntime {
        uid: entry.uid,
        kind: entry.kind,
        page_idx: entry.page_idx,
        center_page_px: entry.center_page_px,
        mask_clip_enabled: entry.mask_clip_enabled,
        layer_idx: entry.layer_idx,
        // Legacy `text_info.json` carries no PS group or visibility; the doc projection
        // (`sync_from_doc`) owns both, and `merge_loaded_overlays` keeps an already projected value.
        group_uid: None,
        visible: true,
        user_scale: entry.user_scale,
        angle_deg: entry.angle_deg,
        deform_mesh: entry.deform_mesh,
        // Legacy `text_info.json` predates transformation layers; the doc projection owns the binding.
        surface_binding: None,
        file_name: entry.file_name,
        original_file_name: entry.original_file_name,
        render_data_json: entry.render_data_json,
        size_px: entry.size_px,
        source_rgba: entry.rgba,
        // Carry the decoded overlay's mean/median centers for the centering-assist marker/binding.
        extra: entry.extra,
        centering_frame: None,
        texture: None,
        display_texture_stale: true,
        last_texture_used_frame: 0,
    }
}

/// MERGES freshly-loaded legacy overlays (`decoded`) INTO `existing` by `(uid, page_idx)` instead of
/// wholesale-replacing. CRITICAL for migrated chapters: their `text_info.json` is retired, so the loader
/// returns an EMPTY set; `sync_from_doc` may have already MATERIALIZED text runtimes from the doc on an
/// earlier frame (that path is not gated on `loading_rx`). A wholesale `self.overlays = decoded` would
/// then WIPE those doc-created runtimes the instant the loader completes → the user's intermittent
/// "text shows then vanishes" symptom. Merge semantics: a loaded entry whose (uid, page) already exists
/// REPLACES that entry (legacy data is authoritative for a legacy chapter); a new one is APPENDED; an
/// existing runtime whose uid is ABSENT from the loaded set is KEPT (doc-created on a migrated chapter).
/// Cross-chapter reset is handled separately by `ensure_loader_started`, which clears `overlays` at the
/// START of a chapter open — so a stale chapter's overlays never linger; this merge only governs the
/// COMPLETION within one open. Returns the indices of entries that need a texture upload (replaced or
/// appended), so the caller can queue exactly those.
pub(super) fn merge_loaded_overlays(
    existing: &mut Vec<TypingOverlayRuntime>,
    decoded: Vec<TypingOverlayDecoded>,
) -> Vec<usize> {
    let mut touched: Vec<usize> = Vec::with_capacity(decoded.len());
    for entry in decoded {
        let runtime = runtime_from_decoded(entry);
        let idx = existing
            .iter()
            .position(|o| o.uid == runtime.uid && o.page_idx == runtime.page_idx);
        match idx {
            Some(i) => {
                // The PS group and visibility are doc-owned (`sync_from_doc`), never in the legacy
                // entry: keep the projected values instead of resetting them to the defaults.
                let mut runtime = runtime;
                runtime.group_uid = existing[i].group_uid.take();
                runtime.visible = existing[i].visible;
                existing[i] = runtime;
                touched.push(i);
            }
            None => {
                existing.push(runtime);
                touched.push(existing.len() - 1);
            }
        }
    }
    touched
}

/// Mints the in-session `file_name` handle for a newly created overlay, from its uid.
///
/// The name is `typing_overlay_p{page+1:04}_{uid}.png`. `uid` must be the overlay's own uid (a fresh
/// v4 UUID from the create worker), which makes uniqueness STRUCTURAL — no filesystem probe, and no
/// dependence on wall-clock resolution. (The previous shape stamped `unix_ms` and probed the dir to
/// disambiguate; the probe could not do that job once the create path stopped writing a PNG under
/// this name, since then nothing it looked for existed and two creates in one millisecond collided.)
///
/// This is a RUNTIME handle, not the overlay's persisted image name: the doc's text flush writes the
/// rendered pixels under its own uid-keyed `ps_p{page:04}_{uid}_text.png`, and a reloaded overlay's
/// `file_name` is rebuilt from the uid (`text_runtime_from_doc_node`). The only disk artifact keyed to
/// this name is the `CustomRasterLines` `_layout.png` sibling.
///
/// The `typing_overlay_p{page:04}_` prefix is preserved: `page_ops` documents it as the typing overlay
/// PNG shape in `text_images/`.
#[must_use]
pub(super) fn created_overlay_file_name(page_idx: usize, uid: &str) -> String {
    let page_token = page_idx.saturating_add(1);
    format!("typing_overlay_p{page_token:04}_{uid}.png")
}

pub(super) fn layout_image_file_name_for_overlay(file_name: &str) -> String {
    let path = Path::new(file_name);
    let stem = path
        .file_stem()
        .and_then(|raw| raw.to_str())
        .filter(|raw| !raw.is_empty())
        .unwrap_or(file_name);
    let extension = path
        .extension()
        .and_then(|raw| raw.to_str())
        .filter(|raw| !raw.is_empty())
        .unwrap_or("png");
    format!("{stem}{TEXT_LAYOUT_IMAGE_SUFFIX}.{extension}")
}

pub(super) fn render_params_with_adjacent_layout_path(
    text_images_dir: &Path,
    overlay_file_name: &str,
    render_params: &TextRenderParams,
) -> TextRenderParams {
    let mut out = render_params.clone();
    if out.text_layout_mode == TextLayoutMode::CustomRasterLines {
        out.drawn_lines_layout.image_path =
            Some(text_images_dir.join(layout_image_file_name_for_overlay(overlay_file_name)));
    }
    out
}

pub(super) fn save_drawn_lines_layout_image_if_needed(
    text_images_dir: &Path,
    overlay_file_name: &str,
    render_params: &TextRenderParams,
    width: u32,
    height: u32,
) -> Result<Option<PathBuf>, String> {
    if render_params.text_layout_mode != TextLayoutMode::CustomRasterLines {
        return Ok(None);
    }
    let pixel_count = usize::try_from(width)
        .ok()
        .and_then(|width_usize| {
            usize::try_from(height)
                .ok()
                .map(|height_usize| width_usize.saturating_mul(height_usize))
        })
        .ok_or_else(|| t!("typing.errors.layout_image_too_large").to_string())?;
    let layout_path = text_images_dir.join(layout_image_file_name_for_overlay(overlay_file_name));
    if layout_path.is_file() {
        return Ok(Some(layout_path));
    }
    let rgba = vec![0u8; pixel_count.saturating_mul(4)];
    image::save_buffer(
        &layout_path,
        rgba.as_slice(),
        width.max(1),
        height.max(1),
        image::ColorType::Rgba8,
    )
    .map_err(|err| {
        tf!(
            "typing.errors.save_layout_error",
            layout_path = layout_path.display(),
            err = err
        )
    })?;
    Ok(Some(layout_path))
}

/// Decodes the image file at `path` (a picture placed as a layer, up to page size) into straight
/// RGBA8 bytes with its width and height, under the page limits of `ms_page_ops::page_decode`.
///
/// # Errors
/// `ms_project::page_too_large_message` for a file over the page limits (logged);
/// `typing.errors.open_file_error` when it cannot be opened or decoded.
pub(super) fn read_image_rgba_from_file(path: &Path) -> Result<(Vec<u8>, usize, usize), String> {
    let img = ms_page_ops::page_decode::open_page_image(path)
        .map_err(|err| match err {
            ms_page_ops::page_decode::PageDecodeError::TooLarge(size) => {
                ms_log::runtime_log::log_warn(format!("[typing] image file {} refused by the page limits: {size}", path.display()));
                ms_project::page_too_large_message(path, size)
            }
            other @ (ms_page_ops::page_decode::PageDecodeError::Io(_) | ms_page_ops::page_decode::PageDecodeError::Image(_)) => tf!(
                "typing.errors.open_file_error",
                path = path.display(),
                err = other
            ),
        })?
        .to_rgba8();
    let width = img.width() as usize;
    let height = img.height() as usize;
    Ok((img.into_raw(), width, height))
}

pub(super) fn read_image_rgba_from_clipboard() -> Result<(Vec<u8>, usize, usize), String> {
    let image = paste_image::read_image_from_clipboard()?;
    Ok((image.rgba, image.width, image.height))
}

pub(super) fn parse_effects_json_array(raw: &str) -> Vec<Value> {
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default()
}

pub(super) fn load_typing_page_sizes(
    page_paths: &[(usize, PathBuf)],
) -> HashMap<usize, [usize; 2]> {
    let mut out = HashMap::with_capacity(page_paths.len());
    for (page_idx, path) in page_paths {
        let size = image::image_dimensions(path)
            .ok()
            .map(|(w, h)| [w as usize, h as usize])
            .unwrap_or([1, 1]);
        out.insert(*page_idx, size);
    }
    out
}

// The cross-entry legacy migration (absolute ribbon `x`/`y`+`region_w`/`region_h`, top-left
// `u`/`v`) and its helpers now live in the shared `text_payload::migrate_overlay_entries` codec,
// so the typing loader and the doc loader normalize old chapters identically before per-entry
// decode. The former `overlay_entry_is_modern` / `legacy_overlay_page_*` / `legacy_overlay_png_size`
// / `migrate_legacy_text_overlays` here were removed.

pub(super) fn load_typing_overlays_from_dir(
    text_images_dir: &Path,
    fallback_dirs: &[&Path],
    page_sizes: &HashMap<usize, [usize; 2]>,
) -> Result<Vec<TypingOverlayDecoded>, String> {
    let text_info_path = text_images_dir.join(TEXT_INFO_FILE_NAME);
    if !text_info_path.is_file() {
        return Ok(Vec::new());
    }

    let raw = fs::read_to_string(&text_info_path).map_err(|err| {
        tf!(
            "typing.errors.read_text_info_error",
            text_info_path = text_info_path.display(),
            err = err
        )
    })?;
    let parsed: Value = serde_json::from_str(&raw).map_err(|err| {
        tf!(
            "typing.errors.parse_file_error",
            text_info_path = text_info_path.display(),
            err = err
        )
    })?;
    let Some(items) = parsed.as_array() else {
        return Err(tf!(
            "typing.errors.text_info_not_array_error",
            text_info_path = text_info_path.display()
        ));
    };

    // Migrate the cross-entry legacy placement families (absolute ribbon x/y, top-left u/v) up front
    // via the SHARED codec so the per-entry decode below — and the doc loader — see modern
    // center-anchored `img_idx`/`img_u`/`img_v`. The PNG footprint (top-left case) is resolved from the
    // text dirs (the model codec owns no image IO).
    let fallback_png_dir = fallback_dirs.first().copied();
    let migrated_items = ms_models::layer_model::text_payload::migrate_overlay_entries(
        items,
        page_sizes,
        |obj| {
            obj.get("file")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|file| Path::new(file).file_name().and_then(|n| n.to_str()))
                .map(|name| {
                    let dims = image::image_dimensions(text_images_dir.join(name))
                        .ok()
                        .or_else(|| {
                            fallback_png_dir
                                .and_then(|d| image::image_dimensions(d.join(name)).ok())
                        });
                    match dims {
                        Some((w, h)) => (w as f32, h as f32),
                        None => (0.0, 0.0),
                    }
                })
                .unwrap_or((0.0, 0.0))
        },
    );

    let mut decoded_out = Vec::new();

    for item in migrated_items.iter() {
        let page_idx = item
            .as_object()
            .and_then(|obj| obj.get("img_idx"))
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(0);
        let page_size = page_sizes.get(&page_idx).copied().unwrap_or([1, 1]);
        let normalized = item
            .as_object()
            .and_then(|obj| normalize_overlay_storage_entry(obj, page_size))
            .unwrap_or_else(|| item.clone());

        if let Some(decoded) = normalized.as_object().and_then(|obj| {
            // Try the primary dir first, then each fallback in order — covering PNGs left in the
            // committed `layers/` dir or the legacy `text_images/` dir after a metadata migration.
            decode_overlay_from_storage_entry(text_images_dir, obj, page_size).or_else(|| {
                fallback_dirs
                    .iter()
                    .find_map(|d| decode_overlay_from_storage_entry(d, obj, page_size))
            })
        }) {
            decoded_out.push(decoded);
        }
    }

    // NOTE: `text_info.json` is now READ-ONLY legacy. The in-memory normalization above feeds the
    // session; it is NOT written back. The doc persists the overlays inline into `layers.json` on the
    // next flush, after which this legacy file is no longer read (the doc loads from the inline payload).
    Ok(decoded_out)
}
