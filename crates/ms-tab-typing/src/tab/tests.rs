// Unit tests for the typing tab; `super` resolves to the `tab` module.
use super::*;
use super::draw_page::MergedFillItem;

#[test]
fn flatten_composites_raster_from_disk_fallback() {
    // Disk-fallback path (no snapshot in the job): rasters are read from `layers.json`, including the
    // migrated layout (committed-only page reached via the per-page fallback).
    use ms_models::layer_model::persist;
    let dir = std::env::temp_dir().join(format!("typ_flat_disk_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let layers = dir.join("layers");
    std::fs::create_dir_all(&layers).unwrap();
    let base = dir.join("page.png");
    image::save_buffer(
        &base,
        &vec![0u8; 20 * 20 * 4],
        20,
        20,
        image::ColorType::Rgba8,
    )
    .unwrap();
    let red = ColorImage::filled([10, 10], Color32::from_rgba_unmultiplied(255, 0, 0, 255));
    persist::add_page_raster(
        &layers,
        None,
        &persist::PageRasterSpec {
            page_idx: 0,
            uid: "r0",
            name: "R",
            visible: true,
            opacity: 1.0,
            transform: ms_models::layer_model::manifest::TransformRec {
                cx: 10.0,
                cy: 10.0,
                rotation: 0.0,
                scale: 1.0,
            },
            image: &red,
        },
    )
    .unwrap();
    let job = TypingExportPageJob {
        page_idx: 0,
        page_path: base,
        output_path: Some(dir.join("out.png")),
        clean_paths: None,
        clean_overlay_rgba: None,
        overlays: Vec::new(),
        rasters: Vec::new(), // force the disk-read path
        bands: Vec::new(),
        groups: Vec::new(),
        mask: None,
        export_format: TypingExportFormat::Png,
        layers_primary_dir: Some(layers.clone()),
        layers_fallback_dir: None,
        font_post_script_names: Default::default(),
    };
    let (rgba, w, h) = flatten_typing_export_page_rgba(&job).unwrap();
    assert_eq!([w, h], [20, 20]);
    let center = (10 * 20 + 10) * 4;
    assert_eq!(
        &rgba[center..center + 4],
        &[255, 0, 0, 255],
        "disk raster composited at center"
    );

    // Migrated layout: primary=unsaved (manifest exists, lacks page 0), raster on committed page 0.
    let committed = dir.join("committed");
    let unsaved = dir.join("unsaved");
    std::fs::create_dir_all(&committed).unwrap();
    std::fs::create_dir_all(&unsaved).unwrap();
    persist::add_page_raster(
        &committed,
        None,
        &persist::PageRasterSpec {
            page_idx: 0,
            uid: "rc",
            name: "R",
            visible: true,
            opacity: 1.0,
            transform: ms_models::layer_model::manifest::TransformRec {
                cx: 10.0,
                cy: 10.0,
                rotation: 0.0,
                scale: 1.0,
            },
            image: &red,
        },
    )
    .unwrap();
    persist::add_page_raster(
        &unsaved,
        None,
        &persist::PageRasterSpec {
            page_idx: 5,
            uid: "rs",
            name: "R",
            visible: true,
            opacity: 1.0,
            transform: ms_models::layer_model::manifest::TransformRec {
                cx: 10.0,
                cy: 10.0,
                rotation: 0.0,
                scale: 1.0,
            },
            image: &red,
        },
    )
    .unwrap();
    let base2 = dir.join("page2.png");
    image::save_buffer(
        &base2,
        &vec![0u8; 20 * 20 * 4],
        20,
        20,
        image::ColorType::Rgba8,
    )
    .unwrap();
    let job2 = TypingExportPageJob {
        page_idx: 0,
        page_path: base2,
        output_path: Some(dir.join("out2.png")),
        clean_paths: None,
        clean_overlay_rgba: None,
        overlays: Vec::new(),
        rasters: Vec::new(),
        bands: Vec::new(),
        groups: Vec::new(),
        mask: None,
        export_format: TypingExportFormat::Png,
        layers_primary_dir: Some(unsaved.clone()),
        layers_fallback_dir: Some(committed.clone()),
        font_post_script_names: Default::default(),
    };
    let (rgba2, _, _) = flatten_typing_export_page_rgba(&job2).unwrap();
    assert_eq!(
        &rgba2[center..center + 4],
        &[255, 0, 0, 255],
        "committed-only raster composited (migrated)"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn flatten_composites_raster_from_on_screen_snapshot() {
    // PRIMARY Bug B fix: the export composites the ON-SCREEN raster snapshot (`job.rasters`) even when
    // the disk dirs would yield NOTHING (no `layers.json` at all) — proving the bake no longer depends
    // on a disk re-read that can silently drop the raster.
    let dir = std::env::temp_dir().join(format!("typ_flat_snap_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(err) = std::fs::create_dir_all(&dir) {
        panic!("could not create deferred-raster test directory: {err}");
    }
    let base = dir.join("page.png");
    image::save_buffer(
        &base,
        &vec![0u8; 20 * 20 * 4],
        20,
        20,
        image::ColorType::Rgba8,
    )
    .unwrap_or_else(|err| panic!("could not seed deferred-raster test layer: {err}"));
    // A 10x10 RED straight-alpha snapshot centered at (10,10), no disk dirs.
    let snap = TypingExportRasterSnapshot {
        surface_clip: None,
        visible: true,
        opacity: 1.0,
        transform: ms_models::layer_model::manifest::TransformRec {
            cx: 10.0,
            cy: 10.0,
            rotation: 0.0,
            scale: 1.0,
        },
        deform: None,
        rgba: [255, 0, 0, 255].repeat(10 * 10),
        size_px: [10, 10],
        uid: "r0".into(),
        group_uid: None,
        mask_clip_enabled: false,
    };
    let job = TypingExportPageJob {
        page_idx: 0,
        page_path: base,
        output_path: Some(dir.join("out.png")),
        clean_paths: None,
        clean_overlay_rgba: None,
        overlays: Vec::new(),
        rasters: vec![snap],
        bands: Vec::new(),
        groups: Vec::new(),
        mask: None,
        export_format: TypingExportFormat::Png,
        layers_primary_dir: None, // no disk source at all
        layers_fallback_dir: None,
        font_post_script_names: Default::default(),
    };
    let (rgba, w, h) = flatten_typing_export_page_rgba(&job).unwrap();
    assert_eq!([w, h], [20, 20]);
    let center = (10 * 20 + 10) * 4;
    assert_eq!(
        &rgba[center..center + 4],
        &[255, 0, 0, 255],
        "on-screen snapshot raster composited"
    );
    // A hidden snapshot is skipped.
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn flatten_clips_mask_clip_enabled_raster_in_export() {
    // ITEM B: a mask-clip-ENABLED raster must export CLIPPED — pixels over an inactive page mask are
    // absent (transparent), matching the on-screen `clipped_image`. An unclipped raster is unchanged.
    use crate::mask::TypingMaskExportPage;
    let dir = std::env::temp_dir().join(format!("typ_flat_maskclip_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let base = dir.join("page.png");
    // 20x20 OPAQUE black base (alpha 255), so a clipped raster reveals the base, not transparency.
    let base_px: Vec<u8> = (0..20 * 20).flat_map(|_| [0u8, 0, 0, 255]).collect();
    image::save_buffer(&base, &base_px, 20, 20, image::ColorType::Rgba8).unwrap();

    // A 10x10 RED raster centered at (10,10) → covers page px [5..15]x[5..15].
    let make_snap = |mask_clip: bool| TypingExportRasterSnapshot {
        surface_clip: None,
        visible: true,
        opacity: 1.0,
        transform: ms_models::layer_model::manifest::TransformRec {
            cx: 10.0,
            cy: 10.0,
            rotation: 0.0,
            scale: 1.0,
        },
        deform: None,
        rgba: [255, 0, 0, 255].repeat(10 * 10),
        size_px: [10, 10],
        uid: "r0".into(),
        group_uid: None,
        mask_clip_enabled: mask_clip,
    };
    // Page mask ACTIVE only on the LEFT half (x < 10) of the 20x20 page.
    let mask = TypingMaskExportPage {
        width: 20,
        height: 20,
        data: (0..20 * 20)
            .map(|i| if (i % 20) < 10 { 255 } else { 0 })
            .collect(),
    };
    let make_job = |snap: TypingExportRasterSnapshot, mask: Option<TypingMaskExportPage>| {
        TypingExportPageJob {
            page_idx: 0,
            page_path: base.clone(),
            output_path: Some(dir.join("out.png")),
            clean_paths: None,
            clean_overlay_rgba: None,
            overlays: Vec::new(),
            rasters: vec![snap],
            bands: Vec::new(),
            groups: Vec::new(),
            mask,
            export_format: TypingExportFormat::Png,
            layers_primary_dir: None,
            layers_fallback_dir: None,
            font_post_script_names: Default::default(),
        }
    };

    // CLIPPED export: left-half page pixels keep the raster (red); right-half are clipped → base (black).
    let (rgba, _, _) =
        flatten_typing_export_page_rgba(&make_job(make_snap(true), Some(mask.clone()))).unwrap();
    let px = |x: usize, y: usize| -> [u8; 4] {
        let i = (y * 20 + x) * 4;
        [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
    };
    assert_eq!(
        px(7, 10),
        [255, 0, 0, 255],
        "raster kept where mask is active (left half)"
    );
    assert_eq!(
        px(13, 10),
        [0, 0, 0, 255],
        "raster CLIPPED where mask is inactive (right half)"
    );

    // UNCLIPPED (mask_clip OFF): the same right-half pixel keeps the raster.
    let (rgba2, _, _) =
        flatten_typing_export_page_rgba(&make_job(make_snap(false), Some(mask))).unwrap();
    let i = (10 * 20 + 13) * 4;
    assert_eq!(
        &rgba2[i..i + 4],
        &[255, 0, 0, 255],
        "unclipped raster unchanged on the right half"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn preview_char_budget_floors_at_min_and_grows_with_width() {
    let cp = 8.0; // representative char width px
    // At/below the min available width (5 chars fit) → exactly the min (5).
    assert_eq!(preview_char_budget(5.0 * cp, cp), 5, "5 chars fit → 5");
    assert_eq!(preview_char_budget(0.0, cp), 5, "no room → still min 5");
    assert_eq!(
        preview_char_budget(-50.0, cp),
        5,
        "negative (overhead > width) → min 5"
    );
    assert_eq!(
        preview_char_budget(3.0 * cp, cp),
        5,
        "only 3 fit but floor is 5"
    );
    // Grows by 1 per ~char_px wider.
    assert_eq!(preview_char_budget(6.0 * cp, cp), 6, "6 chars wide → 6");
    assert_eq!(
        preview_char_budget(6.0 * cp + cp / 2.0, cp),
        6,
        "partial char floors down"
    );
    assert_eq!(preview_char_budget(12.0 * cp, cp), 12, "12 chars wide → 12");
    // Degenerate inputs → min (helper guards non-finite available + non-positive char_px).
    assert_eq!(
        preview_char_budget(1000.0, 0.0),
        5,
        "zero char width → min 5"
    );
    assert_eq!(
        preview_char_budget(f32::INFINITY, cp),
        5,
        "non-finite available → min 5"
    );
    assert_eq!(
        preview_char_budget(f32::NAN, cp),
        5,
        "NaN available → min 5"
    );
}

#[test]
fn text_preview_label_appends_dots_to_three_accounting_for_existing() {
    // First `max_chars` CHARACTERS (Unicode), trailing dot-equivalents brought to >= 3 (regular dot
    // = 1, ellipsis '…' = 3), accounting for what's already there. These use max_chars = 5 (the min).
    assert_eq!(
        text_preview_label("Привет мир", 5),
        "Приве...",
        "no trailing dots → append 3"
    );
    assert_eq!(
        text_preview_label("Да.", 5),
        "Да...",
        "1 existing dot → append 2"
    );
    assert_eq!(
        text_preview_label("Эй..", 5),
        "Эй...",
        "2 existing dots → append 1"
    );
    // "Стоп..." → first5 = "Стоп." (С,т,о,п,.), 1 trailing dot → append 2.
    assert_eq!(
        text_preview_label("Стоп...", 5),
        "Стоп...",
        "first-5 truncation keeps one dot → append 2"
    );
    // Ellipsis char counts as 3 → append none.
    assert_eq!(
        text_preview_label("Всё…", 5),
        "Всё…",
        "ellipsis = 3 → append none"
    );
    // "Хм….." → first5 = Х,м,…,.,. → trailing .,. then … = 1+1+3 = 5 → append none.
    assert_eq!(
        text_preview_label("Хм…..", 5),
        "Хм…..",
        "ellipsis + 2 dots → already >= 3"
    );
    // Short text (< 5 chars), not truncated, still gets dots.
    assert_eq!(text_preview_label("Да", 5), "Да...");
    // Empty (after trim) → empty preview (caller shows just "Текст").
    assert_eq!(text_preview_label("", 5), "");
    assert_eq!(
        text_preview_label("   ", 5),
        "",
        "whitespace-only trims to empty"
    );
    // Leading whitespace is trimmed before taking the first 5 chars.
    assert_eq!(text_preview_label("  Привет", 5), "Приве...");
    // Cyrillic char-boundary safety: exactly 5 chars taken, no byte-panic on multibyte text.
    let long = "Текстовая строка";
    assert!(long.chars().count() > 5);
    assert_eq!(text_preview_label(long, 5), "Текст...");
    // A 5-char prefix that is ALL dots stays as-is (>= 3).
    assert_eq!(text_preview_label(".....", 5), ".....");

    // Larger max_chars → more preview chars before the dots (wider panel). "Длинноеслово" has no
    // space in the first 10, so the prefix is exactly its first 10 chars.
    assert_eq!(
        text_preview_label("Длинноеслово", 10),
        "Длинноесло...",
        "first 10 chars + dots"
    );
    // A text SHORTER than max_chars still gets the dots.
    assert_eq!(
        text_preview_label("Привет", 10),
        "Привет...",
        "short-than-max still gets dots"
    );
    // Dot accounting still applies with a larger budget.
    assert_eq!(
        text_preview_label("Конец..", 10),
        "Конец...",
        "2 trailing dots → append 1"
    );
}

#[test]
fn order_unified_layer_rows_is_the_composite_plan_order_top_first() {
    use ms_models::layer_model::ordering::{Band, CompositeKey};
    use TypingLayerRow::*;
    let bands = vec![
        Band::Raster { uid: "r0".into(), z: 2 },
        Band::PinnedText { uid: "a".into(), z: 2 },
        Band::Raster { uid: "r1".into(), z: 1 },
        Band::PinnedText { uid: "b".into(), z: 0 },
    ];
    let text = |uid| CompositeKey::Text { uid, layer_idx: 0 };
    // Canvas input order: rasters (cache order), then overlays (overlay-index order).
    let rows = vec![
        (Raster(0), CompositeKey::Raster { uid: "r0" }),
        (Raster(1), CompositeKey::Raster { uid: "r1" }),
        (Overlay(0), text("a")),
        (Overlay(1), text("b")),
        // No band yet (not saved): both sit at the top-of-stack key `bands.len()`, an equal-Z tie.
        (Overlay(2), text("c")),
        (Overlay(3), text("d")),
    ];
    // TOP-first: the later of the two band-less overlays draws on top, so it is listed first; at
    // Z 2 the overlay sits above the raster; then r1 (1) and b (0).
    assert_eq!(
        order_unified_layer_rows(&bands, &rows),
        vec![Overlay(3), Overlay(2), Overlay(0), Raster(0), Raster(1), Overlay(1)]
    );
    assert!(order_unified_layer_rows(&bands, &[]).is_empty());
}

/// The «Слои» panel lists the page's rows in exactly the canvas fill order reversed, including the
/// equal-Z ties of not-yet-saved overlays and rasters (newest on top in both).
#[test]
fn layers_panel_rows_equal_the_canvas_fill_order_for_equal_z_ties() {
    use ms_models::layer_model::ordering::Band;
    let raster = |uid: &str| TypingRasterLayer {
        surface_binding: None,
        uid: uid.into(),
        name: uid.into(),
        visible: true,
        opacity: 1.0,
        transform: ms_models::layer_model::manifest::TransformRec { cx: 1.0, cy: 1.0, rotation: 0.0, scale: 1.0 },
        image: ColorImage::filled([2, 2], Color32::WHITE),
        base_file: String::new(),
        effects: Vec::new(),
        deform: None,
        mask_clip_enabled: false,
        group_uid: None,
        clipped_image: None,
        clip_stale: false,
        texture: None,
    };
    let text = |uid: &str, page_idx: usize| {
        text_runtime_from_doc_node(uid, page_idx, OverlayPlacement::at([1.0, 1.0]), false, None, [2, 2], vec![255; 16])
    };
    let mut layer = TypingTextOverlayLayer::default();
    // One saved raster band; everything else is band-less (top-of-stack Z, equal ties).
    layer.bands_by_page.insert(0, vec![Band::Raster { uid: "saved".into(), z: 0 }]);
    layer
        .raster_layers_by_page
        .insert(0, vec![raster("saved"), raster("new_a"), raster("new_b")]);
    layer.overlays = vec![text("t0", 0), text("other_page", 1), text("t1", 0), text("t2", 0)];

    let panel = layer.unified_layer_rows(0);
    let page_overlays: Vec<usize> = vec![0, 2, 3];
    let mut canvas: Vec<TypingLayerRow> = layer
        .page_fill_plan(0, &page_overlays)
        .iter()
        .map(|step| match step.item {
            MergedFillItem::Raster(idx) => TypingLayerRow::Raster(idx),
            MergedFillItem::Overlay(pos) => TypingLayerRow::Overlay(page_overlays[pos]),
        })
        .collect();
    canvas.reverse();
    assert_eq!(panel, canvas, "panel rows == canvas order, top first");
    assert_eq!(
        panel.first(),
        Some(&TypingLayerRow::Overlay(3)),
        "the newest band-less overlay is on top in both"
    );
}

/// A doc-only page for the typing sync tests: raster `r` and text `t` in PS group `g` plus an
/// ungrouped text `u`, all visible, at unified Z 0, 1, 2 (no disk involved).
fn doc_with_grouped_raster_and_texts() -> ms_models::layer_model::layer_doc::LayerDoc {
    use ms_models::layer_model::layer_doc::{DecodedPagePayload, LayerDoc, LayerNode, NodeBody, NodeKind};
    use ms_models::layer_model::manifest::TransformRec;
    let node = |uid: &str, kind: NodeKind, z: u32, group: Option<&str>| {
        let image = ColorImage::filled([2, 2], Color32::WHITE);
        let body = match kind {
            NodeKind::Raster => NodeBody::Raster {
                base_image: image.clone(),
                display_image: image,
                effects: Vec::new(),
                base_file: format!("{uid}.png"),
                mask_clip: None,
            },
            NodeKind::Text => NodeBody::Text {
                render_data: json!({ "text": uid }),
                image,
                is_image: false,
                payload_uid: uid.to_string(),
                mask_clip: None,
                extra_centers: Default::default(),
                centering_frame: None,
            },
            NodeKind::Surface => panic!("this fixture builds raster and text nodes only"),
        };
        LayerNode {
            uid: uid.to_string(),
            name: uid.to_string(),
            kind,
            z,
            visible: true,
            opacity: 1.0,
            group_uid: group.map(str::to_string),
            text_layer_idx: (kind == NodeKind::Text).then_some(0),
            text_pinned: kind == NodeKind::Text,
            text_pinned_by_group: false,
            transform: TransformRec { cx: 1.0, cy: 1.0, rotation: 0.0, scale: 1.0 },
            deform: None,
            generation: 0,
            pixels_dirty: false,
            surface_binding: None,
            body,
        }
    };
    let mut doc = LayerDoc::new();
    doc.insert_decoded_page(
        0,
        DecodedPagePayload {
            nodes: vec![
                node("r", NodeKind::Raster, 0, Some("g")),
                node("t", NodeKind::Text, 1, Some("g")),
                node("u", NodeKind::Text, 2, None),
            ],
            groups: vec![ms_models::layer_model::persist::GroupMeta {
                uid: "g".into(),
                name: "G".into(),
                visible: true,
                opacity: 1.0,
                collapsed: false,
            }],
        },
    );
    doc
}

/// The kept items of `layer`'s page-0 fill plan over all its overlays, as `(raster|overlay uid, opacity)`.
fn kept_fill_items(layer: &TypingTextOverlayLayer) -> Vec<(String, f32)> {
    let overlay_indices: Vec<usize> = (0..layer.overlays.len()).collect();
    layer
        .page_fill_plan(0, &overlay_indices)
        .iter()
        .filter_map(|step| {
            let uid = match step.item {
                MergedFillItem::Raster(idx) => layer.raster_layers_by_page.get(&0)?.get(idx)?.uid.clone(),
                MergedFillItem::Overlay(pos) => layer.overlays.get(overlay_indices[pos])?.uid.clone(),
            };
            Some((uid, step.opacity))
        })
        .collect()
}

/// A PS group meta change made in the doc (`set_group_meta`, what the PS group eye / opacity write)
/// reaches the typing canvas and the export inputs on the next `sync_from_doc`.
#[test]
fn a_doc_group_meta_change_reaches_the_typing_plan_after_sync() {
    let mut doc = doc_with_grouped_raster_and_texts();
    let mut layer = TypingTextOverlayLayer::default();
    layer.sync_from_doc(0, &doc);
    let all: Vec<String> = kept_fill_items(&layer).into_iter().map(|(uid, _)| uid).collect();
    assert_eq!(all, ["r", "t", "u"], "everything drawn before the toggle");

    assert!(doc.set_group_meta(0, "g", false, 1.0));
    layer.sync_from_doc(0, &doc);
    assert!(
        layer.groups_by_page.get(&0).is_some_and(|groups| groups.iter().any(|g| g.uid == "g" && !g.visible)),
        "the export job's groups (groups_by_page) carry the hidden group"
    );
    let kept: Vec<String> = kept_fill_items(&layer).into_iter().map(|(uid, _)| uid).collect();
    assert_eq!(kept, ["u"], "the hidden group's raster and text are omitted");

    assert!(doc.set_group_meta(0, "g", true, 0.5));
    layer.sync_from_doc(0, &doc);
    assert_eq!(
        kept_fill_items(&layer),
        vec![("r".to_string(), 0.5), ("t".to_string(), 0.5), ("u".to_string(), 1.0)],
        "a dimmed group dims its members only"
    );
}

/// The PS text eye writes the doc node's `visible`; after `sync_from_doc` the typing canvas omits the
/// text and the export snapshot carries `visible: false` (so the flatten omits it as well).
#[test]
fn a_doc_hidden_text_node_is_omitted_after_sync() {
    let mut doc = doc_with_grouped_raster_and_texts();
    let mut layer = TypingTextOverlayLayer::default();
    layer.sync_from_doc(0, &doc);
    doc.set_visibility(0, "u", false);
    layer.sync_from_doc(0, &doc);
    let kept: Vec<String> = kept_fill_items(&layer).into_iter().map(|(uid, _)| uid).collect();
    assert_eq!(kept, ["r", "t"], "the hidden text is not drawn");
    let snapshot = layer
        .export_overlay_snapshots_for_page(0)
        .into_iter()
        .find(|s| s.uid == "u")
        .map(|s| s.visible);
    assert_eq!(snapshot, Some(false), "the export snapshot carries the hidden flag");
}

/// The «Слои» row eye writes the doc text node's `visible` (shared with the PS text eye), the
/// runtime is re-projected from the doc, and the deferred text save is owed; a second click shows the
/// text again. Without a doc nothing changes (no runtime-only state the save would never write).
#[test]
fn the_layers_panel_eye_toggles_the_doc_text_visibility() {
    use std::sync::{Arc, Mutex};
    let doc = Arc::new(Mutex::new(doc_with_grouped_raster_and_texts()));
    let mut layer = TypingTextOverlayLayer::default();
    layer.sync_from_doc(0, &doc.lock().expect("doc lock"));
    let u_idx = layer.overlays.iter().position(|o| o.uid == "u").expect("u runtime");

    assert!(!layer.toggle_overlay_visibility(0, u_idx), "no doc wired: nothing changes");
    assert!(layer.overlays[u_idx].visible);
    assert!(!layer.has_pending_placement_save());

    layer.set_layer_doc(Arc::clone(&doc));
    let doc_visible = |doc: &Arc<Mutex<ms_models::layer_model::layer_doc::LayerDoc>>| {
        doc.lock().expect("doc lock").node(0, "u").map(|n| n.visible)
    };
    assert!(layer.toggle_overlay_visibility(0, u_idx));
    assert_eq!(doc_visible(&doc), Some(false), "the doc node is hidden");
    assert!(!layer.overlays[u_idx].visible, "the runtime is re-projected from the doc");
    assert!(layer.has_pending_placement_save(), "the text save is owed");

    assert!(layer.toggle_overlay_visibility(0, u_idx));
    assert_eq!(doc_visible(&doc), Some(true), "a second click shows it again");
    assert!(!layer.toggle_overlay_visibility(1, u_idx), "a row index of another page is refused");
}

#[test]
fn unified_topmost_pointer_target_picks_by_z_overlay_wins_ties() {
    let t = TypingPointerTarget::Overlay;
    let r = TypingPointerTarget::Raster;
    let n = TypingPointerTarget::None;
    // Text above raster → text wins.
    assert_eq!(unified_topmost_pointer_target(Some(5), Some(2)), t);
    // Raster above text → raster wins (text can now sit BELOW a raster).
    assert_eq!(unified_topmost_pointer_target(Some(2), Some(5)), r);
    // Equal band-Z → overlay wins (text draws above a raster at the same band).
    assert_eq!(unified_topmost_pointer_target(Some(3), Some(3)), t);
    // Only one present → that one.
    assert_eq!(unified_topmost_pointer_target(Some(0), None), t);
    assert_eq!(unified_topmost_pointer_target(None, Some(0)), r);
    // Neither under the pointer → None.
    assert_eq!(unified_topmost_pointer_target(None, None), n);
}

#[test]
fn topmost_raster_target_skips_selected_and_picks_topmost() {
    // The normal-mode raster interaction creates the SELECTED raster's response unconditionally, so
    // the hit-test for the OTHER rasters must skip the selected idx (else egui gets a duplicate Id).
    // It must also pick the TOPMOST (last in bottom-to-top `entries`) when quads overlap.
    let image_rect = Rect::from_min_size(Pos2::new(0.0, 0.0), egui::vec2(1000.0, 1000.0));
    let quad = |cx: f32, cy: f32| -> [Pos2; 4] {
        [
            Pos2::new(cx - 20.0, cy - 20.0),
            Pos2::new(cx + 20.0, cy - 20.0),
            Pos2::new(cx + 20.0, cy + 20.0),
            Pos2::new(cx - 20.0, cy + 20.0),
        ]
    };
    // Two overlapping rasters at the same center: idx 0 (bottom), idx 1 (top).
    let entries = vec![
        (0usize, quad(100.0, 100.0), Pos2::new(100.0, 100.0)),
        (1usize, quad(100.0, 100.0), Pos2::new(100.0, 100.0)),
    ];
    let p = Some(Pos2::new(100.0, 100.0));

    // No exclusion → topmost (idx 1) wins.
    let t = topmost_raster_target(&entries, p, image_rect, None).expect("hit");
    assert_eq!(t.0, 1, "topmost (last) raster wins on overlap");

    // Exclude the selected top raster → the hit-test falls through to idx 0 (no duplicate Id).
    let t = topmost_raster_target(&entries, p, image_rect, Some(1)).expect("hit");
    assert_eq!(t.0, 0, "selected idx skipped, next raster targeted");

    // Pointer far outside every quad → no target.
    assert!(
        topmost_raster_target(&entries, Some(Pos2::new(900.0, 900.0)), image_rect, None).is_none()
    );

    // No pointer → no target.
    assert!(topmost_raster_target(&entries, None, image_rect, None).is_none());

    // Excluding the only raster under the pointer → no target.
    let single = vec![(5usize, quad(100.0, 100.0), Pos2::new(100.0, 100.0))];
    assert!(topmost_raster_target(&single, p, image_rect, Some(5)).is_none());
}

#[test]
fn color_image_to_rgba_round_trips_straight_alpha() {
    // BUG A: `color_image_to_rgba` must return STRAIGHT (un-premultiplied) alpha so it round-trips
    // through `ColorImage::from_rgba_unmultiplied`. With the old `to_array()` (premultiplied), white
    // (255,255,255,128) came back as (128,128,128,128) — graying antialiased stroke edges.
    let straight: Vec<u8> = vec![
        255, 255, 255, 128, 200, 100, 50, 64, 10, 20, 30, 255, 0, 0, 0, 0,
    ];
    let image = ColorImage::from_rgba_unmultiplied([4, 1], &straight);
    let out = color_image_to_rgba(&image);
    assert_eq!(out.len(), straight.len());
    // Alpha round-trips exactly; RGB is recovered within the unavoidable premultiply→u8→unpremultiply
    // quantization (≈255/alpha), which the OLD `to_array()` (premultiplied) would blow past entirely.
    for px in 0..4 {
        let a = straight[px * 4 + 3] as i32;
        assert_eq!(
            out[px * 4 + 3],
            straight[px * 4 + 3],
            "alpha exact at pixel {px}"
        );
        // Worst-case round-trip error ≈ ceil(255 / (2*alpha)).
        let tol = if a == 0 {
            0
        } else {
            ((255 + 2 * a - 1) / (2 * a)).max(1)
        };
        for ch in 0..3 {
            let (g, o) = (out[px * 4 + ch] as i32, straight[px * 4 + ch] as i32);
            // A fully-transparent pixel's RGB is undefined post-premult; skip it.
            if a == 0 {
                continue;
            }
            assert!(
                (g - o).abs() <= tol,
                "pixel {px} ch {ch}: round-tripped {g} != original {o} (±{tol}, alpha {a})"
            );
        }
    }
    // The CRITICAL guard: un-premultiplied white (255,255,255,128) must NOT come back grayed to ~128
    // (the old `to_array()` premultiplied bug). With the fix it stays white.
    assert!(
        out[0] >= 254 && out[1] >= 254 && out[2] >= 254,
        "white stays white, not premultiplied gray"
    );
}

#[test]
fn image_effects_fx_file_name_appends_fx_suffix() {
    assert_eq!(
        image_effects_fx_file_name("image_p0_1.png"),
        "image_p0_1_fx.png"
    );
    assert_eq!(image_effects_fx_file_name("photo.jpeg"), "photo_fx.jpeg");
    // Без расширения — по умолчанию png.
    assert_eq!(image_effects_fx_file_name("noext"), "noext_fx.png");
}

#[test]
fn raster_identity_deform_seed_is_a_valid_grid_over_the_affine_quad() {
    // Entering raster transform mode seeds an identity deform from the affine transform via
    // `default_deform_mesh_for_page` (the same fn `ensure_raster_deform_mesh` uses for a raster
    // with no deform). It must produce a valid cols×rows grid whose corners equal the affine quad.
    let page_size = [200, 100];
    let center = [100.0_f32, 50.0];
    let size = [40usize, 20];
    let mesh = default_deform_mesh_for_page(center, size, 1.0, 0.0, page_size);
    assert_eq!(mesh.cols, DEFORM_EDIT_GRID[0]);
    assert_eq!(mesh.rows, DEFORM_EDIT_GRID[1]);
    assert_eq!(mesh.points_px.len(), mesh.cols * mesh.rows);
    // The 4 grid corners are the affine image quad corners (centered, unrotated, unit scale).
    let tl = mesh.point(0, 0);
    let br = mesh.point(mesh.cols - 1, mesh.rows - 1);
    assert!(
        (tl[0] - (center[0] - size[0] as f32 * 0.5)).abs() < 1e-2,
        "TL x = cx - w/2"
    );
    assert!(
        (tl[1] - (center[1] - size[1] as f32 * 0.5)).abs() < 1e-2,
        "TL y = cy - h/2"
    );
    assert!(
        (br[0] - (center[0] + size[0] as f32 * 0.5)).abs() < 1e-2,
        "BR x = cx + w/2"
    );
    assert!(
        (br[1] - (center[1] + size[1] as f32 * 0.5)).abs() < 1e-2,
        "BR y = cy + h/2"
    );
}

#[test]
fn perspective_corner_drag_moves_the_dragged_corner_fully() {
    // The raster perspective transform mode drags a mesh corner via `apply_perspective_corner_drag`
    // (shared with overlays): the dragged corner moves by the full delta; the opposite corner is
    // untouched.
    let page_size = [500, 500];
    let mesh = default_deform_mesh_for_page([250.0, 250.0], [100, 100], 1.0, 0.0, page_size);
    let tl_before = mesh.point(0, 0);
    let br_before = mesh.point(mesh.cols - 1, mesh.rows - 1);
    // Drag handle 0 (top-left) by (+10, +20) page px.
    let dragged = apply_perspective_corner_drag(&mesh, 0, [10.0, 20.0], page_size);
    let tl_after = dragged.point(0, 0);
    let br_after = dragged.point(dragged.cols - 1, dragged.rows - 1);
    assert!(
        (tl_after[0] - (tl_before[0] + 10.0)).abs() < 1e-3,
        "TL fully follows the drag x"
    );
    assert!(
        (tl_after[1] - (tl_before[1] + 20.0)).abs() < 1e-3,
        "TL fully follows the drag y"
    );
    assert!(
        (br_after[0] - br_before[0]).abs() < 1e-3,
        "opposite corner unaffected x"
    );
    assert!(
        (br_after[1] - br_before[1]).abs() < 1e-3,
        "opposite corner unaffected y"
    );
}

#[test]
fn deform_mesh_clamps_to_page_size_not_text_bitmap_size() {
    // Regression: a deformed text overlay's `DeformRec.points_px` are ABSOLUTE PAGE pixels. When
    // `sync_from_doc` re-materializes the runtime mesh after a drag-release round-trip through the
    // doc, it must clamp against the PAGE size, not the small text-bitmap size. Passing the bitmap
    // size collapses the full-page control points into a degenerate box near the origin, so the
    // deformed text vanishes on the first idle frame after release. This asserts the invariant the
    // fix restores: page-size construction preserves lower/right-page points; bitmap-size
    // construction collapses them.
    let cols = DEFORM_EDIT_GRID[0];
    let rows = DEFORM_EDIT_GRID[1];
    let page_size = [800usize, 1200];
    // A grid placed in the lower-right region of the page — outside the small bitmap's clamp range.
    let (x0, x1) = (350.0_f32, 650.0);
    let (y0, y1) = (900.0_f32, 1100.0);
    let mut points_px = Vec::with_capacity(cols * rows);
    for row in 0..rows {
        let tv = row as f32 / (rows - 1) as f32;
        for col in 0..cols {
            let tu = col as f32 / (cols - 1) as f32;
            points_px.push([x0 + (x1 - x0) * tu, y0 + (y1 - y0) * tv]);
        }
    }
    let br = [points_px[cols * rows - 1][0], points_px[cols * rows - 1][1]];

    // Page-size construction: control points survive intact (all within [-0.9·side, 1.9·side]).
    let good = TypingOverlayDeformMesh::new(cols, rows, points_px.clone(), page_size)
        .expect("valid grid builds a mesh");
    let br_good = good.point(cols - 1, rows - 1);
    assert!((br_good[0] - br[0]).abs() < 1e-3, "page-size keeps BR x");
    assert!((br_good[1] - br[1]).abs() < 1e-3, "page-size keeps BR y");

    // Bitmap-size construction (the bug): the small size clamps the lower-right point away from its
    // true page position, proving the size argument must be the page size.
    let bitmap_size = [300usize, 120];
    let bad = TypingOverlayDeformMesh::new(cols, rows, points_px, bitmap_size)
        .expect("valid grid builds a mesh");
    let br_bad = bad.point(cols - 1, rows - 1);
    // 1.9 * 120 = 228 is the max clamped y; the true y (1100) is far above it.
    assert!(
        br_bad[1] < br[1] - 1.0,
        "bitmap-size collapses BR y (the bug the fix avoids)"
    );
}

#[test]
fn effects_json_array_emptiness_is_detected() {
    assert!(effects_json_array_is_empty(""));
    assert!(effects_json_array_is_empty("   "));
    assert!(effects_json_array_is_empty("[]"));
    assert!(!effects_json_array_is_empty(r#"[{"effect":"stroke"}]"#));
    // Некорректный JSON трактуем как «пусто», чтобы не падать на мусоре.
    assert!(effects_json_array_is_empty("not-json"));
}

#[test]
fn raster_selection_tracks_by_uid_across_a_reorder() {
    // FIX 2 (wrong-layer): `selected_raster_idx` / `transform_mode_raster_idx` /
    // `raster_drag_state.raster_idx` are POSITIONS into `raster_layers_by_page[page]`, which
    // `sync_from_doc` rebuilds in z-order on every reproject. After a raster reorder the SAME position
    // points at a DIFFERENT raster — so transform/delete would hit the wrong one. The remap at the end
    // of `sync_from_doc` must keep these tracking the SAME raster by uid.
    use ms_models::layer_model::layer_doc::LayerDoc;
    use ms_models::layer_model::persist;
    use std::collections::HashMap;

    let dir = std::env::temp_dir().join(format!("typ_rsel_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let tf = ms_models::layer_model::manifest::TransformRec {
        cx: 1.0,
        cy: 1.0,
        rotation: 0.0,
        scale: 1.0,
    };
    let pic = ColorImage::filled([2, 2], Color32::WHITE);
    // Add order is bottom-to-top: r0 (bottom), r1 (top).
    persist::add_page_raster(&dir, None, &persist::PageRasterSpec { page_idx: 0, uid: "r0", name: "Bottom", visible: true, opacity: 1.0, transform: tf, image: &pic }).unwrap();
    persist::add_page_raster(&dir, None, &persist::PageRasterSpec { page_idx: 0, uid: "r1", name: "Top", visible: true, opacity: 1.0, transform: tf, image: &pic }).unwrap();

    let mut doc = LayerDoc::new();
    let mut page_sizes: HashMap<usize, [usize; 2]> = HashMap::new();
    page_sizes.insert(0, [100, 100]);
    doc.ensure_page_loaded(0, &dir, None, None, &page_sizes).unwrap();

    let mut layer = TypingTextOverlayLayer::default();
    layer.sync_from_doc(0, &doc);
    let rasters = &layer.raster_layers_by_page[&0];
    assert_eq!(rasters.len(), 2);
    // Projected bottom-to-top: index 0 == r0, index 1 == r1.
    let r0_pos = rasters.iter().position(|l| l.uid == "r0").unwrap();
    let r1_pos = rasters.iter().position(|l| l.uid == "r1").unwrap();
    assert_eq!(r0_pos, 0);

    // Select r0 (bottom), enter transform mode on it, and start a drag tracking it.
    layer.selected_raster_idx = Some(r0_pos);
    layer.selected_raster_page = Some(0);
    layer.transform_mode_raster_idx = Some(r0_pos);
    layer.raster_drag_state = Some(TypingRasterDragState {
        page_idx: 0,
        raster_idx: r0_pos,
        mode: TypingRasterDragMode::Rotate,
        pointer_start_scene: Pos2::ZERO,
        start_transform: tf,
        start_pointer_angle_rad: 0.0,
        start_mesh: None,
    });
    // ...and an open MOVE session on the same raster: it must be remapped by uid too, or it would
    // keep writing (and, on settle, PERSIST) a stranger raster after the reorder.
    layer.move_session = Some(TypingLayerMoveSession {
        target: TypingLayerMoveTarget::Raster(r0_pos),
        page_idx: 0,
        source: TypingLayerMoveSource::Pointer,
        base: TypingLayerMoveBase::Center([1.0, 1.0]),
        page_size_px: [100, 100],
        pointer_start_scene: Some(Pos2::ZERO),
        delta_page_px: [0.0, 0.0],
        snap_applied: false,
        strict_pixel_movement: false,
        has_changes: false,
        undo_before: None,
    });

    // Reorder r0 UP past r1 in the doc, then reproject.
    assert!(doc.reorder_node_one(0, "r0", true));
    layer.sync_from_doc(0, &doc);

    let rasters = &layer.raster_layers_by_page[&0];
    let r0_new = rasters.iter().position(|l| l.uid == "r0").unwrap();
    assert_ne!(
        r0_new, r0_pos,
        "the reorder actually moved r0 to a new position"
    );
    // All three trackers now point at r0's NEW position (the SAME raster), not the stale index.
    assert_eq!(
        layer.selected_raster_idx,
        Some(r0_new),
        "selection follows r0 by uid"
    );
    assert_eq!(
        layer.transform_mode_raster_idx,
        Some(r0_new),
        "transform mode follows r0 by uid"
    );
    assert_eq!(
        layer.raster_drag_state.as_ref().map(|d| d.raster_idx),
        Some(r0_new),
        "drag state follows r0 by uid"
    );
    assert_eq!(
        layer.move_session.as_ref().map(|s| s.target),
        Some(TypingLayerMoveTarget::Raster(r0_new)),
        "the move session follows r0 by uid"
    );
    // The stale position now holds r1 — proof a positional tracker would have retargeted.
    assert_eq!(rasters[r0_pos].uid, "r1");
    let _ = r1_pos;

    // A deleted raster clears the trackers instead of pointing at a neighbour.
    layer.selected_raster_idx = Some(r0_new);
    layer.selected_raster_page = Some(0);
    assert!(doc.remove_node(0, "r0"));
    layer.sync_from_doc(0, &doc);
    assert_eq!(
        layer.selected_raster_idx, None,
        "selection cleared when its raster is gone"
    );
    assert!(
        layer.move_session.is_none(),
        "the move session is dropped when its raster is gone"
    );
    assert_eq!(
        layer.selected_raster_page, None,
        "selection page cleared in lock-step when its raster is gone"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn select_raster_sets_page_and_clear_resets_it_in_lockstep() {
    // The Ctrl+wheel / scale / arrow-nudge shortcuts run once per visible page and guard on
    // `selected_raster_page == Some(page_idx)`, so `select_raster` MUST record the page and every
    // deselect MUST clear both fields together (else one gesture rotates the same index on every
    // page). This locks the invariant without the GUI-coupled wheel handler.
    let mut layer = TypingTextOverlayLayer::default();
    assert_eq!(layer.selected_raster_idx, None);
    assert_eq!(layer.selected_raster_page, None);

    layer.select_raster(7, 2);
    assert_eq!(layer.selected_raster_idx, Some(2));
    assert_eq!(
        layer.selected_raster_page,
        Some(7),
        "select_raster records the page"
    );

    // Re-selecting on a different page moves the page in lock-step.
    layer.select_raster(4, 1);
    assert_eq!(layer.selected_raster_idx, Some(1));
    assert_eq!(layer.selected_raster_page, Some(4));

    layer.clear_selection();
    assert_eq!(layer.selected_raster_idx, None);
    assert_eq!(
        layer.selected_raster_page, None,
        "clear_selection resets the page alongside the index"
    );
}

#[test]
fn remove_raster_clears_page_when_it_empties_the_selected_index() {
    // Deleting the currently-selected raster: `shift_index_after_remove` sets
    // `selected_raster_idx = None` when the removed index equals the selection, and
    // `selected_raster_page` MUST follow (lock-step, per the `tab.rs` invariant). Guarded on the
    // selection's page so an index on another page is never shifted against this page's removal.
    use ms_models::layer_model::layer_doc::LayerDoc;
    use ms_models::layer_model::persist;
    use std::collections::HashMap;

    let dir = std::env::temp_dir().join(format!("typ_rrm_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let tf = ms_models::layer_model::manifest::TransformRec {
        cx: 1.0,
        cy: 1.0,
        rotation: 0.0,
        scale: 1.0,
    };
    let pic = ColorImage::filled([2, 2], Color32::WHITE);
    persist::add_page_raster(&dir, None, &persist::PageRasterSpec { page_idx: 0, uid: "r0", name: "Bottom", visible: true, opacity: 1.0, transform: tf, image: &pic }).unwrap();
    persist::add_page_raster(&dir, None, &persist::PageRasterSpec { page_idx: 0, uid: "r1", name: "Top", visible: true, opacity: 1.0, transform: tf, image: &pic }).unwrap();

    let mut doc = LayerDoc::new();
    let mut page_sizes: HashMap<usize, [usize; 2]> = HashMap::new();
    page_sizes.insert(0, [100, 100]);
    doc.ensure_page_loaded(0, &dir, None, None, &page_sizes).unwrap();

    let mut layer = TypingTextOverlayLayer::default();
    layer.sync_from_doc(0, &doc);
    assert_eq!(layer.raster_layers_by_page[&0].len(), 2);

    // Select the raster at index 1 on page 0, then delete that exact raster.
    layer.select_raster(0, 1);
    assert_eq!(layer.selected_raster_idx, Some(1));
    assert_eq!(layer.selected_raster_page, Some(0));
    layer.remove_raster(0, 1);
    assert_eq!(
        layer.selected_raster_idx, None,
        "removing the selected raster empties the index"
    );
    assert_eq!(
        layer.selected_raster_page, None,
        "and the page is cleared in lock-step"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sync_from_doc_materializes_text_runtimes_for_a_migrated_chapter() {
    // LIVE BUG: after the eager migration `text_info.json` is retired (.bak), so the legacy disk
    // loader populates NO `self.overlays`. `sync_from_doc` must MATERIALIZE a text runtime from each
    // doc Text node that has no local runtime (reconcile-OR-CREATE), else the typing tab shows no
    // text while PS + the doc carry it. A second sync must NOT duplicate them (reconcile path).
    use ms_models::layer_model::layer_doc::LayerDoc;
    use ms_models::layer_model::persist;
    use std::collections::HashMap;

    let dir = std::env::temp_dir().join(format!("typ_migtext_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Seed two inline v3 text nodes on page 0 with real rendered PNGs (no text_info.json — migrated).
    let seed_text = |uid: &str, cx: f32, cy: f32| -> persist::TextPayloadOut {
        let img = ColorImage::filled([4, 3], Color32::GREEN);
        let file = persist::write_text_image(&dir, 0, uid, &img).unwrap();
        persist::TextPayloadOut {
            uid: uid.into(),
            name: uid.into(),
            z: 1,
            layer_idx: 2,
            pinned: false,
            visible: true,
            opacity: 1.0,
            group_uid: None,
            pinned_by_group: false,
            payload_uid: uid.into(),
            render_data: json!({ "text": uid }),
            is_image: false,
            transform: ms_models::layer_model::manifest::TransformRec {
                cx,
                cy,
                rotation: 0.0,
                scale: 1.0,
            },
            deform: None,
            rendered_file: Some(file),
            mask_clip: None,
            text_centers: None,
            centering_frame: None,
        }
    };
    persist::write_page_text_payload(
        &dir,
        None,
        0,
        &[seed_text("ta", 10.0, 20.0), seed_text("tb", 30.0, 40.0)],
    )
    .unwrap();

    let mut doc = LayerDoc::new();
    let mut page_sizes: HashMap<usize, [usize; 2]> = HashMap::new();
    page_sizes.insert(0, [100, 100]);
    doc.ensure_page_loaded(0, &dir, None, None, &page_sizes).unwrap();
    assert_eq!(
        doc.page(0)
            .unwrap()
            .nodes
            .iter()
            .filter(|n| n.is_text())
            .count(),
        2,
        "doc loaded both text nodes"
    );

    // Migrated-chapter state: NO local overlay runtimes.
    let mut layer = TypingTextOverlayLayer::default();
    assert!(layer.overlays.is_empty());

    layer.sync_from_doc(0, &doc);

    // Both text nodes materialized as runtimes with correct projected fields.
    assert_eq!(
        layer.overlays.len(),
        2,
        "sync_from_doc created a runtime per doc text node"
    );
    let ta = layer
        .overlays
        .iter()
        .find(|o| o.uid == "ta")
        .expect("ta runtime");
    assert_eq!(ta.kind, TypingOverlayKind::Text);
    assert_eq!(ta.page_idx, 0);
    assert_eq!(ta.center_page_px, [10.0, 20.0]);
    assert!((ta.angle_deg - 0.0).abs() < 1e-6);
    assert!((ta.user_scale - 1.0).abs() < 1e-6);
    assert_eq!(ta.layer_idx, 2, "text-group axis carried from the node");
    assert_eq!(ta.size_px, [4, 3], "doc image projected");
    assert_eq!(
        ta.source_rgba.len(),
        4 * 3 * 4,
        "rgba populated from the doc image"
    );
    assert_eq!(
        ta.file_name,
        persist::text_image_file_name(0, "ta"),
        "deterministic rendered-PNG name (round-trips with the doc flush)"
    );
    assert!(
        ta.texture.is_none() && ta.display_texture_stale,
        "queued for upload this frame"
    );
    // Newly-created runtimes are queued for texture upload.
    assert_eq!(
        layer.pending_upload_indices.len(),
        2,
        "both runtimes queued for upload"
    );

    // A second sync reconciles (no duplicates).
    layer.sync_from_doc(0, &doc);
    assert_eq!(
        layer.overlays.len(),
        2,
        "second sync does NOT duplicate runtimes"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn real_interleave_doc_text_survives_empty_loader_completion() {
    // End-to-end interleave the unit test missed: a migrated chapter materializes text via
    // `sync_from_doc`, THEN the loader completes with an empty set. The doc text must SURVIVE.
    use ms_models::layer_model::layer_doc::LayerDoc;
    use ms_models::layer_model::persist;
    use std::collections::HashMap;

    let dir = std::env::temp_dir().join(format!("typ_interleave_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let img = ColorImage::filled([4, 3], Color32::GREEN);
    let file = persist::write_text_image(&dir, 0, "ta", &img).unwrap();
    let payload = persist::TextPayloadOut {
        uid: "ta".into(),
        name: "ta".into(),
        z: 1,
        layer_idx: 0,
        pinned: false,
        visible: true,
        opacity: 1.0,
        group_uid: None,
        pinned_by_group: false,
        payload_uid: "ta".into(),
        render_data: json!({ "text": "ta" }),
        is_image: false,
        transform: ms_models::layer_model::manifest::TransformRec {
            cx: 10.0,
            cy: 20.0,
            rotation: 0.0,
            scale: 1.0,
        },
        deform: None,
        rendered_file: Some(file),
        mask_clip: None,
        text_centers: None,
        centering_frame: None,
    };
    persist::write_page_text_payload(&dir, None, 0, &[payload]).unwrap();

    let mut doc = LayerDoc::new();
    let mut page_sizes: HashMap<usize, [usize; 2]> = HashMap::new();
    page_sizes.insert(0, [100, 100]);
    doc.ensure_page_loaded(0, &dir, None, None, &page_sizes).unwrap();

    let mut layer = TypingTextOverlayLayer::default();
    // 1) Early frame: doc materializes the text runtime (loader still in flight).
    layer.sync_from_doc(0, &doc);
    assert_eq!(layer.overlays.len(), 1, "doc-created the text runtime");

    // 2) Loader completes with an EMPTY decoded set (migrated chapter) — drive the exact merge step
    //    `poll_loader` runs. The doc-created runtime must NOT be wiped.
    let touched = merge_loaded_overlays(&mut layer.overlays, Vec::new());
    assert!(touched.is_empty());
    assert_eq!(
        layer.overlays.len(),
        1,
        "doc text SURVIVES the empty loader completion (race fixed)"
    );
    assert_eq!(layer.overlays[0].uid, "ta");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Best-effort cleanup of a duplication-test fixture dir, with the one failure that is EXPECTED
/// tolerated and everything else reported.
///
/// `duplicate_overlay` ends in `dispatch_structural_placement_save`, which spawns a DETACHED save
/// worker; that worker may still be writing into this dir when the test returns, so a removal here can
/// legitimately race it. Correctness does not depend on this call at all — it is the fixture's PRE-wipe
/// (`layer_with_doc_text_nodes`) that guarantees a clean manifest, and that one panics on failure. A
/// failure here is therefore only temp-dir hygiene, and is logged rather than failing a passing test.
pub(in crate::tab) fn remove_fixture_dir(dir: &std::path::Path) {
    if let Err(err) = std::fs::remove_dir_all(dir)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("test cleanup: could not remove {}: {err}", dir.display());
    }
}

/// Wires a layer whose text persistence is live (staging dir + shared doc + known page size) and seeds
/// one doc text node per entry of `uids` on page 0, bottom-to-top in the order given. `dir` is the
/// caller-owned staging dir, wiped here before seeding. Returns the layer and the shared doc handle.
///
/// The duplication tests need a REAL doc (the copy IS a doc node) and a REAL dir (the band order is
/// written to disk, the authority both tabs read back), so they cannot run against a bare default.
pub(in crate::tab) fn layer_with_doc_text_nodes(dir: &std::path::Path, uids: &[&str]) -> (TypingTextOverlayLayer, Arc<Mutex<ms_models::layer_model::layer_doc::LayerDoc>>) {
    use ms_models::layer_model::layer_doc::LayerDoc;
    use ms_models::layer_model::persist;

    // The wipe is load-bearing and its failure must NOT be swallowed: `write_page_text_payload` MERGES
    // into whatever manifest it finds, so a leftover `layers.json` from an earlier run of this test
    // would decide the band-order assertions instead of the seed below.
    match std::fs::remove_dir_all(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => panic!(
            "the fixture dir {} must be wiped before seeding, else a stale manifest decides the result: {err}",
            dir.display()
        ),
    }
    std::fs::create_dir_all(dir).unwrap();
    let payloads: Vec<persist::TextPayloadOut> = uids
        .iter()
        .enumerate()
        .map(|(i, uid)| {
            let img = ColorImage::filled([4, 3], Color32::GREEN);
            let file = persist::write_text_image(dir, 0, uid, &img).unwrap();
            persist::TextPayloadOut {
                uid: (*uid).into(),
                name: (*uid).into(),
                z: u32::try_from(i).unwrap(),
                layer_idx: 0,
                pinned: true,
                visible: true,
                opacity: 1.0,
                group_uid: None,
                pinned_by_group: false,
                payload_uid: (*uid).into(),
                render_data: json!({ "text": *uid }),
                is_image: false,
                transform: ms_models::layer_model::manifest::TransformRec {
                    cx: 10.0,
                    cy: 20.0 + 10.0 * i as f32,
                    rotation: 0.0,
                    scale: 1.0,
                },
                deform: None,
                rendered_file: Some(file),
                mask_clip: None,
                text_centers: None,
                centering_frame: None,
            }
        })
        .collect();
    persist::write_page_text_payload(dir, None, 0, &payloads).unwrap();

    let mut doc = LayerDoc::new();
    let mut page_sizes: HashMap<usize, [usize; 2]> = HashMap::new();
    page_sizes.insert(0, [100, 100]);
    doc.ensure_page_loaded(0, dir, None, None, &page_sizes).unwrap();

    let mut layer = TypingTextOverlayLayer {
        layers_primary_dir: Some(dir.to_path_buf()),
        text_images_save_dir: Some(dir.to_path_buf()),
        // Without a seeded page size, `page_size_px` falls back to [1, 1] and the page clamp would
        // collapse every offset to sub-pixel — the duplication offset would be untestable.
        page_sizes_px: page_sizes.clone(),
        ..Default::default()
    };
    layer.sync_from_doc(0, &doc);
    let doc = Arc::new(Mutex::new(doc));
    layer.set_layer_doc(doc.clone());
    (layer, doc)
}

#[test]
fn duplicating_a_text_layer_appends_a_fresh_copy_below_and_selects_it() {
    // Contract: the copy is APPENDED (the overlay vector is append-only), carries a FRESH uid and
    // file_name (a shared uid would make `sync_from_doc` reconcile two runtimes onto one doc node, and a
    // shared file_name would make both write the same `_layout.png`), is offset DOWNWARD on the page,
    // leaves the source untouched, and takes the selection.
    let dir = std::env::temp_dir().join(format!("typ_dup_basic_{}", std::process::id()));
    let (mut layer, _doc) = layer_with_doc_text_nodes(&dir, &["ta"]);
    assert_eq!(layer.overlays.len(), 1);
    let source_center = layer.overlays[0].center_page_px;
    let source_uid = layer.overlays[0].uid.clone();
    let source_file = layer.overlays[0].file_name.clone();

    let new_idx = layer
        .duplicate_overlay(0)
        .expect("a text overlay duplicates");

    assert_eq!(new_idx, 1, "the copy is APPENDED, never inserted in the middle");
    assert_eq!(layer.overlays.len(), 2);
    assert_eq!(layer.overlays[0].uid, source_uid, "the source keeps its identity");
    assert_eq!(
        layer.overlays[0].center_page_px, source_center,
        "the source is not moved by the duplication"
    );
    let copy = &layer.overlays[new_idx];
    assert_ne!(copy.uid, source_uid, "the copy mints its own uid");
    assert_ne!(copy.file_name, source_file, "and its own runtime file handle");
    assert!(copy.file_name.contains(&copy.uid), "the handle is derived from that uid");
    assert_eq!(
        copy.center_page_px,
        [source_center[0], source_center[1] + selection_rasters::DUPLICATE_OVERLAY_OFFSET_PAGE_PX],
        "the copy sits one offset DOWN the page, so it is visible instead of hidden behind the source"
    );
    assert_eq!(copy.size_px, layer.overlays[0].size_px);
    assert_eq!(copy.source_rgba, layer.overlays[0].source_rgba, "the pixels are copied verbatim");
    assert!(copy.texture.is_none() && copy.display_texture_stale, "the copy owns no GPU texture yet");
    assert_eq!(
        layer.selected_overlay_idx,
        Some(new_idx),
        "the copy becomes the selected layer INSTEAD of the source"
    );
    assert_eq!(layer.selected_raster_idx, None);
    assert_eq!(layer.selected_raster_page, None);

    remove_fixture_dir(&dir);
}

#[test]
fn a_duplicate_lands_directly_above_its_source_in_the_unified_z_order() {
    // The copy is added on TOP of the stack by `add_node`, so it must be moved back down to sit directly
    // above its source — and the move must survive the manifest, which means the copy's node has to be
    // flushed to disk BEFORE the band order is written (`apply_band_order` silently skips an unknown uid).
    let dir = std::env::temp_dir().join(format!("typ_dup_z_{}", std::process::id()));
    // Seeded bottom-to-top: "ta" under "tb".
    let (mut layer, _doc) = layer_with_doc_text_nodes(&dir, &["ta", "tb"]);
    assert_eq!(layer.overlays.len(), 2);

    let new_idx = layer.duplicate_overlay(0).expect("a text overlay duplicates");
    let copy_uid = layer.overlays[new_idx].uid.clone();

    let z_ta = layer.overlay_band_z(0, "ta", 0);
    let z_tb = layer.overlay_band_z(0, "tb", 0);
    let z_copy = layer.overlay_band_z(0, &copy_uid, 0);
    assert!(
        z_ta < z_copy && z_copy < z_tb,
        "the copy sits DIRECTLY above its source, not on top of the whole stack (ta={z_ta}, copy={z_copy}, tb={z_tb})"
    );

    // The same order reached the disk authority both tabs read back.
    let order = ms_models::layer_model::persist::load_page_bands(&dir, None, 0);
    let uids: Vec<String> = {
        let mut bands: Vec<&ms_models::layer_model::ordering::Band> = order.iter().collect();
        bands.sort_by_key(|b| b.z());
        bands
            .iter()
            .filter_map(|b| match b {
                ms_models::layer_model::ordering::Band::PinnedText { uid, .. } => Some(uid.clone()),
                ms_models::layer_model::ordering::Band::Raster { uid, .. } => Some(uid.clone()),
                ms_models::layer_model::ordering::Band::TextGroup { .. } | ms_models::layer_model::ordering::Band::Surface { .. } => None,
            })
            .collect()
    };
    assert_eq!(
        uids,
        vec!["ta".to_string(), copy_uid, "tb".to_string()],
        "the persisted band order carries the copy between its source and the layer above"
    );

    remove_fixture_dir(&dir);
}

/// Reproduces a runtime-only placement edit the doc has not seen yet: the runtime carries the new
/// center, the doc node still carries the old one, and the deferred text save is marked. A settled
/// move no longer leaves this state (its settle pushes the geometry into the doc at once), but the
/// deferred non-gesture edits still do — the visibility-limit clamp and the centering reconcile — and
/// the doc funnel's reconcile must keep protecting them.
fn settle_a_text_drag(layer: &mut TypingTextOverlayLayer, overlay_idx: usize, to: [f32; 2]) {
    layer.overlays[overlay_idx].center_page_px = to;
    layer.mark_placement_save_dirty();
    assert!(layer.move_session.is_none(), "fixture: no gesture is open, as it is before Ctrl+D");
}

/// The `cx`/`cy` the shared doc holds for `uid` on page 0.
fn doc_center(
    doc: &Arc<Mutex<ms_models::layer_model::layer_doc::LayerDoc>>,
    uid: &str,
) -> [f32; 2] {
    let guard = doc.lock().unwrap();
    let node = guard
        .page(0)
        .unwrap()
        .nodes
        .iter()
        .find(|n| n.uid == uid)
        .expect("the node");
    [node.transform.cx, node.transform.cy]
}

#[test]
fn a_settled_drag_survives_a_following_duplicate() {
    // LIVE BUG: drag a text layer, then Ctrl+D — the SOURCE jumped back to its pre-drag position while
    // the copy appeared at the dragged spot, and the eager structural save made that revert permanent.
    // Cause: the dragged center lives only in the runtime, and `insert_runtime_overlay`'s `route_to_doc`
    // re-projects the whole page from the STALE doc node over it.
    let dir = std::env::temp_dir().join(format!("typ_dup_dragged_{}", std::process::id()));
    let (mut layer, doc) = layer_with_doc_text_nodes(&dir, &["ta"]);
    let seeded = layer.overlays[0].center_page_px;

    settle_a_text_drag(&mut layer, 0, [30.0, 20.0]);
    assert_eq!(
        doc_center(&doc, "ta"),
        seeded,
        "fixture: the doc is genuinely STALE at this point — without that, the test proves nothing"
    );

    let new_idx = layer.duplicate_overlay(0).expect("a text overlay duplicates");

    assert_eq!(
        layer.overlays[0].center_page_px,
        [30.0, 20.0],
        "the source stays where it was dragged; the duplicate must not undo the drag"
    );
    assert_eq!(
        layer.overlays[new_idx].center_page_px,
        [30.0, 20.0 + selection_rasters::DUPLICATE_OVERLAY_OFFSET_PAGE_PX],
        "and the copy is offset below the DRAGGED position, not below the old one"
    );
    assert_eq!(
        doc_center(&doc, "ta"),
        [30.0, 20.0],
        "the doc caught up with the drag instead of overwriting it, so the save cannot revert it"
    );

    remove_fixture_dir(&dir);
}

#[test]
fn a_settled_drag_survives_deleting_another_layer() {
    // The same hole is in EVERY structural `route_to_doc` caller, not just duplication: deleting layer A
    // re-projects the page and reverted a just-dragged layer B. The fix lives in the doc funnel, so this
    // path is covered by the same reconcile.
    let dir = std::env::temp_dir().join(format!("typ_del_dragged_{}", std::process::id()));
    let (mut layer, doc) = layer_with_doc_text_nodes(&dir, &["ta", "tb"]);
    let tb_idx = layer
        .overlays
        .iter()
        .position(|o| o.uid == "tb")
        .expect("tb runtime");

    settle_a_text_drag(&mut layer, tb_idx, [55.0, 65.0]);

    // Delete the OTHER layer.
    let ta_idx = layer
        .overlays
        .iter()
        .position(|o| o.uid == "ta")
        .expect("ta runtime");
    layer.remove_overlay(ta_idx);

    let tb = layer
        .overlays
        .iter()
        .find(|o| o.uid == "tb")
        .expect("tb survives the deletion");
    assert_eq!(
        tb.center_page_px,
        [55.0, 65.0],
        "deleting a different layer must not revert a settled drag"
    );
    assert_eq!(doc_center(&doc, "tb"), [55.0, 65.0], "and the doc carries it");

    remove_fixture_dir(&dir);
}

#[test]
fn the_band_order_a_duplicate_writes_carries_a_not_yet_flushed_raster() {
    // REGRESSION: the order written is the FLATTENED page — rasters included — and
    // `persist::apply_band_order` leaves any band whose uid is not in the ON-DISK tree at its stale `z`.
    // A pre-flush covering only TEXT therefore renumbered the text around a raster that lives in the doc
    // but not yet in the manifest, desyncing the two (right on canvas via the doc mirror, snapped back
    // on reload). The pre-flush must write BOTH kinds.
    use ms_models::layer_model::layer_doc::{LayerNode, NodeBody, NodeKind};

    let dir = std::env::temp_dir().join(format!("typ_dup_raster_z_{}", std::process::id()));
    let (mut layer, doc) = layer_with_doc_text_nodes(&dir, &["ta", "tb"]);
    // A raster that exists ONLY in the shared doc (e.g. added by the PS tab, not yet flushed), sitting
    // on TOP of both texts because `add_node` appends at max z + 1.
    {
        let mut guard = doc.lock().unwrap();
        let pixels = ColorImage::filled([2, 2], Color32::RED);
        guard.add_node(
            0,
            LayerNode {
                uid: "r0".into(),
                name: "R".into(),
                kind: NodeKind::Raster,
                z: 0, // replaced by add_node
                visible: true,
                opacity: 1.0,
                group_uid: None,
                text_layer_idx: None,
                text_pinned: false,
                text_pinned_by_group: false,
                transform: ms_models::layer_model::manifest::TransformRec {
                    cx: 1.0,
                    cy: 1.0,
                    rotation: 0.0,
                    scale: 1.0,
                },
                deform: None,
                generation: 0,
                pixels_dirty: true,
                surface_binding: None,
                body: NodeBody::Raster {
                    base_image: pixels.clone(),
                    display_image: pixels,
                    effects: Vec::new(),
                    base_file: String::new(),
                    mask_clip: None,
                },
            },
        );
        layer.sync_from_doc(0, &guard);
    }

    let new_idx = layer.duplicate_overlay(0).expect("a text overlay duplicates");
    let copy_uid = layer.overlays[new_idx].uid.clone();

    let bands = ms_models::layer_model::persist::load_page_bands(&dir, None, 0);
    let mut sorted: Vec<&ms_models::layer_model::ordering::Band> = bands.iter().collect();
    sorted.sort_by_key(|b| b.z());
    let uids: Vec<String> = sorted
        .iter()
        .filter_map(|b| match b {
            ms_models::layer_model::ordering::Band::PinnedText { uid, .. }
            | ms_models::layer_model::ordering::Band::Raster { uid, .. } => Some(uid.clone()),
            ms_models::layer_model::ordering::Band::TextGroup { .. } | ms_models::layer_model::ordering::Band::Surface { .. } => None,
        })
        .collect();
    assert_eq!(
        uids,
        vec!["ta".to_string(), copy_uid, "tb".to_string(), "r0".to_string()],
        "the doc-only raster reached the manifest before the band order was written, so it kept its \
         place on top instead of being left at a stale z"
    );
    let zs: Vec<u32> = sorted.iter().map(|b| b.z()).collect();
    assert_eq!(
        zs,
        (0..u32::try_from(uids.len()).unwrap()).collect::<Vec<_>>(),
        "every band on the page was renumbered — none was skipped for being absent from the tree"
    );

    remove_fixture_dir(&dir);
}

#[test]
fn duplicating_a_deformed_layer_moves_mesh_and_center_by_the_same_delta() {
    // The mesh's control points are ABSOLUTE page px: an untranslated mesh would leave the copy warped
    // onto the original's position, and a mesh translated by a DIFFERENT delta than the center would
    // desync the two geometry stores (the runtime center mirrors the mesh centroid). The page clamp is
    // what makes this non-trivial — near a page bound the mesh can only move part of the way, and the
    // center must follow by exactly that much and no more.
    let dir = std::env::temp_dir().join(format!("typ_dup_mesh_{}", std::process::id()));
    let (mut layer, doc) = layer_with_doc_text_nodes(&dir, &["ta"]);

    // The mesh is seeded on the DOC node, not just on the runtime: the doc is the source of truth and
    // `sync_from_doc` projects its `deform` back over the runtime's, so a runtime-only mesh is a state
    // the tab never actually holds.
    let seed_source_mesh = |layer: &mut TypingTextOverlayLayer, points: &[[f32; 2]], center: [f32; 2]| {
        let mut guard = doc.lock().unwrap();
        let node = guard.node_mut(0, "ta").expect("the seeded text node");
        node.deform = Some(ms_models::layer_model::manifest::DeformRec {
            cols: 2,
            rows: 2,
            points_px: points.to_vec(),
        });
        node.transform.cx = center[0];
        node.transform.cy = center[1];
        layer.sync_from_doc(0, &guard);
    };

    // Case 1: mid-page, so the full offset is allowed.
    let mid_points = vec![[5.0, 40.0], [15.0, 40.0], [5.0, 50.0], [15.0, 50.0]];
    seed_source_mesh(&mut layer, &mid_points, [10.0, 45.0]);
    assert_eq!(
        layer.overlays[0].deform_mesh.as_ref().map(|m| m.points_px.clone()),
        Some(mid_points.clone()),
        "fixture: the source really is deformed before we duplicate it"
    );
    let new_idx = layer.duplicate_overlay(0).expect("a text overlay duplicates");
    let offset = selection_rasters::DUPLICATE_OVERLAY_OFFSET_PAGE_PX;
    let copy_mesh = layer.overlays[new_idx]
        .deform_mesh
        .as_ref()
        .expect("the copy carries its own mesh");
    assert_eq!(
        copy_mesh.points_px,
        mid_points
            .iter()
            .map(|p| [p[0], p[1] + offset])
            .collect::<Vec<_>>(),
        "every control point shifts by the offset, so the mesh keeps its shape"
    );
    assert_eq!(
        layer.overlays[new_idx].center_page_px,
        [10.0, 45.0 + offset],
        "the center follows the same delta"
    );
    assert_eq!(
        layer.overlays[0].deform_mesh.as_ref().map(|m| m.points_px.clone()),
        Some(mid_points),
        "the SOURCE mesh is untouched"
    );

    // Case 2: against the lower page bound (1.9 * 100 = 190), so only part of the offset is allowed.
    let edge_points = vec![[5.0, 175.0], [15.0, 175.0], [5.0, 185.0], [15.0, 185.0]];
    seed_source_mesh(&mut layer, &edge_points, [10.0, 180.0]);
    let clamped_idx = layer.duplicate_overlay(0).expect("a text overlay duplicates");
    let allowed = 5.0f32; // 190 (bound) - 185 (lowest control point)
    assert!(allowed < offset, "the fixture must actually exercise the clamp");
    let clamped_mesh = layer.overlays[clamped_idx]
        .deform_mesh
        .as_ref()
        .expect("the copy carries its own mesh");
    assert_eq!(
        clamped_mesh.points_px,
        edge_points
            .iter()
            .map(|p| [p[0], p[1] + allowed])
            .collect::<Vec<_>>(),
        "the clamp stops the mesh at the page bound WITHOUT squashing it"
    );
    assert_eq!(
        layer.overlays[clamped_idx].center_page_px,
        [10.0, 180.0 + allowed],
        "the center moves by the delta the clamp actually allowed, not by the requested offset"
    );

    remove_fixture_dir(&dir);
}

#[test]
fn a_duplicate_carries_every_placement_parameter_verbatim() {
    // Scale, angle, mask-clip and the text-group axis are the source's own settings, not defaults: the
    // copy must look identical to the original apart from its position, uid and file handle. These
    // round-trip through the doc node `insert_runtime_overlay` builds, so this also covers the
    // projection back onto the runtime.
    let dir = std::env::temp_dir().join(format!("typ_dup_params_{}", std::process::id()));
    let (mut layer, _doc) = layer_with_doc_text_nodes(&dir, &["ta"]);
    let render_data = json!({ "text": "ta", "text_params": { "width_px": 321 } });
    {
        let source = &mut layer.overlays[0];
        source.user_scale = 1.7;
        source.angle_deg = 12.5;
        source.mask_clip_enabled = true;
        source.layer_idx = 3;
        source.render_data_json = Some(render_data.clone());
    }

    let new_idx = layer.duplicate_overlay(0).expect("a text overlay duplicates");

    let copy = &layer.overlays[new_idx];
    assert!((copy.user_scale - 1.7).abs() < 1e-6, "scale carried");
    assert!((copy.angle_deg - 12.5).abs() < 1e-6, "angle carried");
    assert!(copy.mask_clip_enabled, "mask-clip flag carried");
    assert_eq!(copy.layer_idx, 3, "the text-group axis carried");
    assert_eq!(copy.render_data_json, Some(render_data), "render data carried verbatim");
    assert_eq!(copy.kind, TypingOverlayKind::Text);
    assert!(
        copy.centering_frame.is_none(),
        "the centering-assist frame is NOT carried: it is bound to the source's own center"
    );

    remove_fixture_dir(&dir);
}

#[test]
fn duplicating_a_custom_raster_lines_layer_copies_its_layout_image() {
    // `CustomRasterLines` keeps its drawn lines ONLY in the `_layout.png` sibling of the overlay's
    // runtime file handle — the renderer reads them back from there. The copy mints a FRESH handle, so
    // without an explicit file copy its layout would come up blank.
    let dir = std::env::temp_dir().join(format!("typ_dup_layout_{}", std::process::id()));
    let (mut layer, _doc) = layer_with_doc_text_nodes(&dir, &["ta"]);
    layer.overlays[0].render_data_json = Some(json!({
        "text_params": { "text_layout_mode": "custom_raster_lines" }
    }));
    // A layer that HAS drawn lines was created in-session, so it carries the create-path handle. This
    // matters: `prune_orphan_pngs` deletes any unlisted `ps_p{page:04}_*.png`, which is the shape a
    // RELOADED overlay's handle has — so the expected bytes are captured before the duplicate's flush
    // runs either way.
    layer.overlays[0].file_name = created_overlay_file_name(0, "ta");
    let source_layout = dir.join(layout_image_file_name_for_overlay(&layer.overlays[0].file_name));
    image::save_buffer(
        &source_layout,
        &[7u8; 2 * 2 * 4],
        2,
        2,
        image::ColorType::Rgba8,
    )
    .unwrap();
    let expected_bytes = std::fs::read(&source_layout).unwrap();

    let new_idx = layer.duplicate_overlay(0).expect("a text overlay duplicates");

    let copy_layout = dir.join(layout_image_file_name_for_overlay(&layer.overlays[new_idx].file_name));
    assert_ne!(copy_layout, source_layout, "the copy derives its own layout name");
    assert!(
        copy_layout.is_file(),
        "the drawn-lines layout was copied to the new handle ({})",
        copy_layout.display()
    );
    assert_eq!(
        std::fs::read(&copy_layout).unwrap(),
        expected_bytes,
        "and byte-for-byte, so the copy renders the same lines"
    );

    // A layer with any other layout mode has no such sibling and must not grow one.
    let other_dir = std::env::temp_dir().join(format!("typ_dup_nolayout_{}", std::process::id()));
    let (mut plain, _plain_doc) = layer_with_doc_text_nodes(&other_dir, &["tb"]);
    let plain_idx = plain.duplicate_overlay(0).expect("a text overlay duplicates");
    assert!(
        !other_dir
            .join(layout_image_file_name_for_overlay(&plain.overlays[plain_idx].file_name))
            .exists(),
        "a Normal-layout copy gets no layout image"
    );

    remove_fixture_dir(&dir);
    remove_fixture_dir(&other_dir);
}

#[test]
fn duplication_rejects_an_image_overlay_and_an_out_of_range_index() {
    // Image overlays are a placed PNG whose file lifecycle `duplicate_overlay` does not own, so the
    // request is REFUSED rather than half-honoured; the same for an index that names nothing.
    let mut layer = TypingTextOverlayLayer {
        overlays: vec![text_runtime_from_doc_node(
            "img",
            0,
            OverlayPlacement::at([10.0, 20.0]),
            true, // is_image
            None,
            [4, 3],
            vec![0u8; 4 * 3 * 4],
        )],
        ..Default::default()
    };
    layer.selected_overlay_idx = Some(0);

    assert_eq!(layer.duplicate_overlay(0), None, "an image overlay is not duplicated here");
    assert_eq!(layer.duplicate_overlay(7), None, "an out-of-range index changes nothing");
    assert_eq!(layer.overlays.len(), 1, "neither call appended anything");
    assert_eq!(layer.selected_overlay_idx, Some(0), "and neither moved the selection");

    // A TEXT layer with no well-formed pixels is refused too: `insert_runtime_overlay` would build no
    // doc node for it, so the copy could never be given a Z or be persisted.
    let mut layer = TypingTextOverlayLayer {
        overlays: vec![text_runtime_from_doc_node(
            "empty",
            0,
            OverlayPlacement::at([10.0, 20.0]),
            false,
            None,
            [0, 0],
            Vec::new(),
        )],
        ..Default::default()
    };
    assert_eq!(
        layer.duplicate_overlay(0),
        None,
        "a text layer with no rendered pixels is refused rather than half-duplicated"
    );
    assert_eq!(layer.overlays.len(), 1);
}

fn decoded_text_overlay(uid: &str, page_idx: usize, center: [f32; 2]) -> TypingOverlayDecoded {
    TypingOverlayDecoded {
        uid: uid.into(),
        kind: TypingOverlayKind::Text,
        page_idx,
        center_page_px: center,
        mask_clip_enabled: false,
        layer_idx: 0,
        user_scale: 1.0,
        angle_deg: 0.0,
        deform_mesh: None,
        file_name: ms_models::layer_model::persist::text_image_file_name(page_idx, uid),
        original_file_name: None,
        render_data_json: None,
        size_px: [2, 2],
        rgba: vec![0u8; 2 * 2 * 4],
        warnings: Vec::new(),
        extra: RenderedTextExtraInfo::default(),
    }
}

#[test]
fn loader_completion_merge_does_not_wipe_doc_created_runtimes() {
    // CRITICAL RACE (the intermittent "text shows then vanishes, sometimes half"): on a MIGRATED
    // chapter `sync_from_doc` materializes text runtimes from the doc on an early frame, then the
    // loader thread completes with an EMPTY decoded set (no `text_info.json`). The old wholesale
    // `self.overlays = decoded` WIPED the doc-created runtimes. The merge must leave them intact.
    let mut overlays: Vec<TypingOverlayRuntime> = vec![
        text_runtime_from_doc_node(
            "ta",
            0,
            OverlayPlacement { layer_idx: 1, ..OverlayPlacement::at([10.0, 20.0]) },
            false,
            None,
            [4, 3],
            vec![0u8; 4 * 3 * 4],
        ),
        text_runtime_from_doc_node(
            "tb",
            0,
            OverlayPlacement { layer_idx: 1, ..OverlayPlacement::at([30.0, 40.0]) },
            false,
            None,
            [4, 3],
            vec![0u8; 4 * 3 * 4],
        ),
    ];

    // Loader completes with an EMPTY set (migrated chapter).
    let touched = merge_loaded_overlays(&mut overlays, Vec::new());
    assert!(touched.is_empty(), "empty load touches nothing");
    assert_eq!(
        overlays.len(),
        2,
        "doc-created runtimes SURVIVE an empty loader completion"
    );
    assert!(overlays.iter().any(|o| o.uid == "ta"));
    assert!(overlays.iter().any(|o| o.uid == "tb"));
}

#[test]
fn loader_completion_merge_replaces_same_uid_without_duplicating() {
    // LEGACY/dup case: a doc-created runtime with uid "ta" exists (from the race), and the loader
    // returns the SAME uid "ta" (plus a brand-new "tc"). The merge must REPLACE "ta" in place (no
    // duplicate) and APPEND "tc".
    let mut overlays: Vec<TypingOverlayRuntime> = vec![text_runtime_from_doc_node(
        "ta",
        0,
        OverlayPlacement::at([10.0, 20.0]),
        false,
        None,
        [4, 3],
        vec![0u8; 4 * 3 * 4],
    )];

    let touched = merge_loaded_overlays(
        &mut overlays,
        vec![
            decoded_text_overlay("ta", 0, [99.0, 88.0]),
            decoded_text_overlay("tc", 0, [1.0, 2.0]),
        ],
    );

    assert_eq!(
        overlays.len(),
        2,
        "same-uid REPLACED in place (no dup), new uid APPENDED"
    );
    let ta = overlays.iter().find(|o| o.uid == "ta").unwrap();
    assert_eq!(
        ta.center_page_px,
        [99.0, 88.0],
        "loaded entry replaced the doc-created one"
    );
    assert_eq!(
        overlays.iter().filter(|o| o.uid == "ta").count(),
        1,
        "no duplicate ta"
    );
    assert!(
        overlays.iter().any(|o| o.uid == "tc"),
        "new loaded overlay appended"
    );
    // Both the replaced and the appended entry are flagged for upload.
    assert_eq!(touched.len(), 2);
    // Same uid on a DIFFERENT page is NOT treated as a match (page-scoped key).
    let mut o2 = vec![text_runtime_from_doc_node(
        "ta",
        1,
        OverlayPlacement::at([5.0, 6.0]),
        false,
        None,
        [4, 3],
        vec![0u8; 4 * 3 * 4],
    )];
    merge_loaded_overlays(&mut o2, vec![decoded_text_overlay("ta", 0, [7.0, 8.0])]);
    assert_eq!(
        o2.len(),
        2,
        "same uid on a different page is a distinct runtime"
    );
}

#[test]
fn image_overlay_render_data_round_trips_effects() {
    let effects = json!([{ "effect": "stroke", "width_px": 4 }]);
    let render_data = json!({ "effects": effects.clone() });
    let entry = build_storage_overlay_entry(
        "test-uid",
        TypingOverlayKind::Image,
        0,
        "image_p0_1_fx.png",
        Some("image_p0_1.png"),
        OverlayPlacement { mask_clip_enabled: true, ..OverlayPlacement::at([10.0, 20.0]) },
        Some(render_data),
    );
    let obj = entry.as_object().expect("entry must be an object");
    assert_eq!(
        obj.get("image_original_file").and_then(Value::as_str),
        Some("image_p0_1.png")
    );
    let parsed = parse_image_overlay_render_data(obj);
    assert_eq!(
        effects_json_from_render_data(&parsed),
        serde_json::to_string(&effects).unwrap()
    );
    assert_eq!(
        parse_overlay_original_file_name(obj).as_deref(),
        Some("image_p0_1.png")
    );
}

#[test]
fn image_overlay_entry_omits_original_when_same_as_file() {
    // Когда исходник совпадает с показываемым файлом, дублирующий ключ не пишем.
    let entry = build_storage_overlay_entry(
        "test-uid",
        TypingOverlayKind::Image,
        0,
        "image_p0_1.png",
        Some("image_p0_1.png"),
        OverlayPlacement { mask_clip_enabled: true, ..OverlayPlacement::at([0.0, 0.0]) },
        Some(default_render_data_for_image()),
    );
    let obj = entry.as_object().expect("entry must be an object");
    assert!(!obj.contains_key("image_original_file"));
}

fn shape_variant_test_params(text_shape: TextShape) -> TextRenderParams {
    TextRenderParams {
        text: "Просто без елок".to_string(),
        text_color: [0, 0, 0, 255],
        font_name: "font".to_string(),
        font_size_px: 24.0,
        line_spacing_px: 4.0,
        line_spacing_percent: 50.0,
        kerning_mode: KerningMode::Auto,
        kerning_px: 0.0,
        kerning_percent: 0.0,
        glyph_height_percent: 100.0,
        glyph_width_percent: 100.0,
        width_px: 120,
        align: HorizontalAlign::CENTER,
        selected_face_index: 0,
        force_bold: false,
        force_italic: false,
        faux_bold: None,
        faux_italic_slant_deg: None,
        uppercase_text: false,
        trim_extra_spaces: false,
        replace_ellipsis_with_dots: false,
        force_remove_ellipsis_glyph: false,
        hanging_punctuation: 0.0,
        new_line_after_sentence: false,
        enable_inline_style_tags: false,
        text_wrap_mode: TextWrapMode::Moderate,
        text_shape,
        shape_min_width_percent: 50.0,
        shape_variant: 5,
        compare_shape_with: None,
        allow_moderate_trees: false,
        text_line_mode: TextLineMode::Horizontal,
        vertical_line_direction: VerticalLineDirection::RightToLeft,
        text_layout_mode: TextLayoutMode::Normal,
        formula_layout: TextFormulaLayoutParams::default(),
        drawn_lines_layout: TextDrawnLinesLayoutParams::default(),
        vector_lines_layout: TextVectorLinesLayoutParams::default(),
        effects_json: String::new(),
        anti_aliasing: AntiAliasingMode::Strong,
        global_rotation_deg: 0.0,
        line_placement_percent: 0.0,
        line_placement_reference: LinePlacementReference::GlyphHeight,
        raster_transform: None,
        extra_info: crate::render_next::types::RenderExtraInfoRequest::default(),
    }
}

#[test]
fn soft_peak_shape_menu_pairs_variants_with_wrap_strength() {
    let params = shape_variant_test_params(TextShape::SoftPeak);
    let variants = build_shape_variant_grid(&params);

    assert_eq!(variants.len(), 9);
    for (row, expected_variant) in [3, 9, 6].into_iter().enumerate() {
        let row_variants = variants
            .iter()
            .filter(|variant| variant.row == row)
            .collect::<Vec<_>>();
        assert_eq!(row_variants.len(), 3);
        assert!(
            row_variants
                .iter()
                .all(|variant| variant.width_px == params.width_px)
        );
        assert!(
            row_variants
                .iter()
                .all(|variant| variant.shape_min_width_percent == params.shape_min_width_percent)
        );
        assert!(
            row_variants
                .iter()
                .all(|variant| variant.shape_variant == expected_variant)
        );
        assert_eq!(row_variants[0].text_wrap_mode, TextWrapMode::Minimal);
        assert_eq!(row_variants[1].text_wrap_mode, TextWrapMode::Moderate);
        assert_eq!(row_variants[2].text_wrap_mode, TextWrapMode::Aggressive);
    }
}

#[test]
fn shape_variant_preview_does_not_depend_on_current_wrap_strength() {
    let mut params = shape_variant_test_params(TextShape::SoftPeak);
    params.text_wrap_mode = TextWrapMode::WholeWords;

    assert!(shape_variant_preview_available(TypingOverlayKind::Text));
    let variants = build_shape_variant_grid(&params);

    assert_eq!(variants.len(), 9);
    assert_eq!(variants[0].text_wrap_mode, TextWrapMode::Minimal);
    assert_eq!(variants[1].text_wrap_mode, TextWrapMode::Moderate);
    assert_eq!(variants[2].text_wrap_mode, TextWrapMode::Aggressive);
}

#[test]
fn canceled_shape_variant_preview_does_not_start_tiles() {
    let params = shape_variant_test_params(TextShape::SoftPeak);
    let variants = build_shape_variant_grid(&params);
    let cancel_render = Arc::new(AtomicBool::new(true));
    let fonts: Arc<dyn FontProvider> = Arc::new(FontContentSet::default());

    let tiles = render_shape_variant_preview_tiles(params, variants, &fonts, &cancel_render);

    assert!(tiles.is_empty());
}

#[test]
fn storage_normalization_preserves_soft_peak_shape() {
    let raw = json!({
        "schema_version": 2,
        "text_params": {
            "text": "Просто без елок",
            "font_path": "/tmp/font.ttf",
            "width_px": 120,
            "text_shape": "soft_peak",
            "shape_variant": 9
        },
        "effects": []
    });

    let Some(normalized) = normalize_render_data_value(&raw, 500) else {
        panic!("render data should normalize");
    };
    let Some(text_params) = normalized.get("text_params").and_then(Value::as_object) else {
        panic!("normalized render data should contain text params");
    };

    assert_eq!(
        text_params.get("text_shape").and_then(Value::as_str),
        Some("soft_peak")
    );
    assert_eq!(
        text_params.get("shape_variant").and_then(Value::as_u64),
        Some(9)
    );
}

#[test]
fn storage_normalization_preserves_formed_text_and_modern_fields() {
    let raw = json!({
        "schema_version": 2,
        "text_params": {
            "text": "Ты станешь выше и сильнее",
            "font_path": "/tmp/font.ttf",
            "width_px": 120,
            "formed_text": "Ты\nстанешь выше\nи сильнее",
            "kerning_px": 3.0,
            "hanging_punctuation": true,
            "new_line_after_sentence": true,
            "replace_ellipsis_with_dots": false
        },
        "effects": []
    });

    let Some(normalized) = normalize_render_data_value(&raw, 500) else {
        panic!("render data should normalize");
    };
    let Some(text_params) = normalized.get("text_params").and_then(Value::as_object) else {
        panic!("normalized render data should contain text params");
    };

    assert_eq!(
        text_params.get("formed_text").and_then(Value::as_str),
        Some("Ты\nстанешь выше\nи сильнее"),
        "formed_text must survive normalization on project load"
    );
    // Устаревший `kerning_px` мигрирует в единый строковый ключ `kerning`.
    assert_eq!(
        text_params.get("kerning").and_then(Value::as_str),
        Some("3.00")
    );
    // The input is a LEGACY document, so the key is a bool there. Normalization is a
    // whitelist pass-through and must carry it through in whatever shape it arrived;
    // asserting through the schema's normalizer pins the MEANING rather than the shape.
    assert_eq!(
        text_params
            .get("hanging_punctuation")
            .and_then(crate::panel::text_params_schema::hanging_punctuation_weight),
        Some(1.0)
    );
    assert_eq!(
        text_params
            .get("new_line_after_sentence")
            .and_then(Value::as_bool),
        Some(true)
    );
    // An explicit `false` must survive: the whitelist normalizer drops unknown keys,
    // and losing this one would silently re-enable the option on the next load.
    assert_eq!(
        text_params
            .get("replace_ellipsis_with_dots")
            .and_then(Value::as_bool),
        Some(false)
    );
}

fn text_bubble(id: i64, u: f32, v: f32, translation: &str) -> Bubble {
    Bubble {
        id,
        img_idx: 0,
        img_u: u,
        img_v: v,
        side: None,
        bubble_class: None,
        bubble_type: None,
        text: translation.to_string(),
        original_text: String::new(),
        extra: serde_json::Map::new(),
    }
}

/// Builds an image bubble whose red rect spans the whole page and whose `text_areas` carry the
/// given anchors/translations. Area 0 mirrors its text into the legacy `text` field, matching
/// the persisted contract.
fn image_bubble_with_areas(id: i64, areas: &[((f32, f32), &str)]) -> Bubble {
    let mut extra = serde_json::Map::new();
    extra.insert("image_source_type".to_string(), Value::from("external"));
    // Red image-area rect spanning the whole page, in the persisted {p1,p2} object form.
    extra.insert(
        "rect_coords".to_string(),
        json!({
            "p1": {"img_u": 0.0, "img_v": 0.0},
            "p2": {"img_u": 1.0, "img_v": 1.0},
        }),
    );
    let items: Vec<Value> = areas
        .iter()
        .map(|((au, av), text)| {
            json!({
                "rect": [au - 0.02, av - 0.02, au + 0.02, av + 0.02],
                "anchor": [au, av],
                "original": "",
                "description": "",
                "translation": text,
            })
        })
        .collect();
    extra.insert("text_areas".to_string(), Value::Array(items));
    let primary = areas.first().map(|(_, text)| *text).unwrap_or_default();
    Bubble {
        id,
        img_idx: 0,
        img_u: areas.first().map(|((u, _), _)| *u).unwrap_or(0.5),
        img_v: areas.first().map(|((_, v), _)| *v).unwrap_or(0.5),
        side: None,
        bubble_class: Some("image".to_string()),
        bubble_type: None,
        text: primary.to_string(),
        original_text: String::new(),
        extra,
    }
}

#[test]
fn selection_seeds_text_from_each_image_area_anchor() {
    let page_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0, 100.0));
    // One image bubble with three areas at distinct anchors.
    let bubbles = vec![image_bubble_with_areas(
        1,
        &[
            ((0.2, 0.2), "first"),
            ((0.5, 0.5), "second"),
            ((0.8, 0.8), "third"),
        ],
    )];

    // A small selection around the second area's anchor (50,50) must seed the second area's
    // text, not only area 0's. This is the regression: previously only `img_u/img_v` (area 0)
    // was considered, so later areas never matched a selection.
    let around =
        |u: f32, v: f32| Rect::from_center_size(scene_from_uv(page_rect, u, v), Vec2::splat(6.0));
    assert_eq!(
        pick_bubble_text_for_selection(&bubbles, 0, around(0.2, 0.2), page_rect),
        Some("first".to_string())
    );
    assert_eq!(
        pick_bubble_text_for_selection(&bubbles, 0, around(0.5, 0.5), page_rect),
        Some("second".to_string())
    );
    assert_eq!(
        pick_bubble_text_for_selection(&bubbles, 0, around(0.8, 0.8), page_rect),
        Some("third".to_string())
    );
}

#[test]
fn selection_picks_closest_anchor_and_skips_empty_text() {
    let page_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0, 100.0));
    let bubbles = vec![
        text_bubble(1, 0.3, 0.3, "plain"),
        image_bubble_with_areas(2, &[((0.31, 0.31), ""), ((0.6, 0.6), "img-area")]),
    ];

    // Selection covers the plain bubble and the empty image area 0; the empty area is skipped
    // and the closest non-empty anchor (the plain bubble) wins.
    let selection = Rect::from_min_max(
        scene_from_uv(page_rect, 0.25, 0.25),
        scene_from_uv(page_rect, 0.35, 0.35),
    );
    assert_eq!(
        pick_bubble_text_for_selection(&bubbles, 0, selection, page_rect),
        Some("plain".to_string())
    );

    // A selection that contains no anchor returns None.
    let empty = Rect::from_min_max(
        scene_from_uv(page_rect, 0.9, 0.05),
        scene_from_uv(page_rect, 0.98, 0.12),
    );
    assert_eq!(
        pick_bubble_text_for_selection(&bubbles, 0, empty, page_rect),
        None
    );
}

/// Builds a hint bubble: its single author line lives in `text`, `original_text` stays empty, and
/// the class token is the persisted `"hint"`.
fn hint_bubble(id: i64, u: f32, v: f32, line: &str) -> Bubble {
    Bubble {
        id,
        img_idx: 0,
        img_u: u,
        img_v: v,
        side: None,
        bubble_class: Some("hint".to_string()),
        bubble_type: None,
        text: line.to_string(),
        original_text: String::new(),
        extra: serde_json::Map::new(),
    }
}

#[test]
fn selection_never_seeds_text_from_a_hint_bubble() {
    let page_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0, 100.0));
    let around =
        |u: f32, v: f32| Rect::from_center_size(scene_from_uv(page_rect, u, v), Vec2::splat(6.0));

    // A hint alone inside the selection yields nothing: an author note must never seed a text
    // layer, even though its `text` field is non-empty and its anchor is inside the rectangle.
    let only_hint = vec![hint_bubble(1, 0.4, 0.4, "не переводить это")];
    assert_eq!(
        pick_bubble_text_for_selection(&only_hint, 0, around(0.4, 0.4), page_rect),
        None
    );

    // With a text bubble slightly FARTHER from the selection center than the hint, the hint must
    // still lose — it is not a candidate at all, so distance never comes into play.
    let mixed = vec![
        hint_bubble(1, 0.4, 0.4, "не переводить это"),
        text_bubble(2, 0.44, 0.44, "replica"),
    ];
    let selection = Rect::from_min_max(
        scene_from_uv(page_rect, 0.35, 0.35),
        scene_from_uv(page_rect, 0.50, 0.50),
    );
    assert_eq!(
        pick_bubble_text_for_selection(&mixed, 0, selection, page_rect),
        Some("replica".to_string())
    );
}

#[test]
fn hint_bubbles_get_no_create_text_header() {
    let rect_coords = json!({
        "p1": {"img_u": 0.1, "img_v": 0.1},
        "p2": {"img_u": 0.6, "img_v": 0.6},
    });

    // A hint whose "show outside the translation tab" flag is on IS drawn in this tab, so the
    // per-bubble «Создать текст» header must be suppressed by CLASS. Give it a valid area rect so
    // only the class guard can reject it.
    let mut hint = hint_bubble(1, 0.4, 0.4, "author note");
    hint.extra
        .insert("rect_coords".to_string(), rect_coords.clone());
    assert!(
        bubble_rect_coords(&hint).is_some(),
        "the test fixture must carry a parsable area rect"
    );
    assert!(!bubble_offers_create_text_header(&hint));

    // The same rect on an ordinary text bubble still offers the header.
    let mut text = text_bubble(2, 0.4, 0.4, "replica");
    text.extra.insert("rect_coords".to_string(), rect_coords);
    assert!(bubble_offers_create_text_header(&text));

    // No area rect at all: no header, regardless of class.
    assert!(!bubble_offers_create_text_header(&text_bubble(
        3, 0.4, 0.4, "replica"
    )));
}

// Legacy ribbon/page-index migration tests moved to `models::layer_model::text_payload` together
// with the `migrate_overlay_entries` logic (the single shared codec).

#[test]
fn decode_vector_mesh_warp_valid_object() {
    // 2x2 identity-ish mesh: 4 points, row-major.
    let value = serde_json::json!({
        "cols": 2,
        "rows": 2,
        "src_width_px": 512.0,
        "src_height_px": 200.0,
        "points_norm": [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0], [1.0, 1.0]],
    });
    let warp = decode_vector_mesh_warp(&value).expect("valid mesh should decode");
    assert_eq!(warp.cols, 2);
    assert_eq!(warp.rows, 2);
    assert!((warp.src_width_px - 512.0).abs() < f32::EPSILON);
    assert!((warp.src_height_px - 200.0).abs() < f32::EPSILON);
    assert_eq!(warp.points_norm.len(), 4);
    assert_eq!(warp.points_norm[3], [1.0, 1.0]);
}

#[test]
fn decode_vector_mesh_warp_wrong_points_len_is_none() {
    // cols*rows = 4 but only 3 points supplied.
    let value = serde_json::json!({
        "cols": 2,
        "rows": 2,
        "points_norm": [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]],
    });
    assert!(decode_vector_mesh_warp(&value).is_none());
}

#[test]
fn decode_vector_mesh_warp_missing_keys_is_none() {
    // Missing `rows` and `points_norm`.
    let value = serde_json::json!({ "cols": 2 });
    assert!(decode_vector_mesh_warp(&value).is_none());
    // Degenerate grid (cols < 2) is rejected too.
    let degenerate = serde_json::json!({
        "cols": 1,
        "rows": 1,
        "points_norm": [[0.0, 0.0]],
    });
    assert!(decode_vector_mesh_warp(&degenerate).is_none());
}

#[test]
fn vector_transform_layout_gating_predicate() {
    // Enabled for Normal / Shape / CustomVectorLines; disabled for Formula / CustomRasterLines.
    for mode in [
        TextLayoutMode::Normal,
        TextLayoutMode::Shape,
        TextLayoutMode::CustomVectorLines,
    ] {
        assert!(
            vector_transform_allowed_for_layout_mode(mode),
            "{mode:?} must allow the vector transform"
        );
    }
    for mode in [TextLayoutMode::Formula, TextLayoutMode::CustomRasterLines] {
        assert!(
            !vector_transform_allowed_for_layout_mode(mode),
            "{mode:?} must NOT allow the vector transform"
        );
    }
}

#[test]
fn vector_base_reuses_current_texture_when_no_warp() {
    // Phase 3b shortcut: an overlay with NO stored `raster_transform` already IS the un-warped
    // base, so `request_vector_transform_base` reuses its resident `source_rgba` directly with NO
    // extra render (no in-flight render receiver).
    let mut layer = TypingTextOverlayLayer::default();
    let rgba = vec![7u8; 2 * 2 * 4];
    let overlay = text_runtime_from_doc_node(
        "t0",
        0,
        OverlayPlacement::at([10.0, 20.0]),
        false,
        Some(json!({ "text_params": { "text": "hi" } })), // no raster_transform
        [2, 2],
        rgba.clone(),
    );
    layer.overlays.push(overlay);
    layer.transform_mode_overlay_idx = Some(0);
    layer.transform_mode_kind = TypingTransformModeKind::Vector;

    layer.request_vector_transform_base(0);

    let base = layer
        .vector_transform_base
        .as_ref()
        .expect("no-warp overlay yields an immediate reused base");
    assert_eq!(base.overlay_idx, 0);
    assert_eq!(base.size_px, [2, 2]);
    assert_eq!(
        base.rgba, rgba,
        "base reuses the un-warped source_rgba verbatim"
    );
    assert!(
        layer.vector_transform_base_rx.is_none(),
        "no background render is spawned for the no-warp reuse shortcut"
    );
}

#[test]
fn vector_base_render_is_skipped_when_token_superseded() {
    // The one-off un-warped base render early-outs (no render, no fonts, no disk) when its token is
    // no longer the latest — the cancellation contract that lets a re-enter / target change drop a
    // superseded render.
    let latest = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(5));
    let request = TypingVectorBaseRenderRequest {
        token: 3, // stale: latest is 5
        latest_token: std::sync::Arc::clone(&latest),
        overlay_idx: 0,
        // A font NAME is the only required key now; it is never resolved because the stale token
        // short-circuits before any render.
        render_params: text_render_params_from_render_data(
            &json!({ "text_params": { "text": "x", "font_label": "SomeFont" } }),
        )
        .expect("params build when a font name is present"),
        font_provider: Arc::new(FontContentSet::default()),
    };
    let out = render_vector_transform_base(request).expect("stale token returns Ok, not Err");
    assert!(out.is_none(), "a superseded base render produces no result");
}

#[test]
fn vector_preview_active_requires_drag_and_base() {
    // The plain-PNG hide gate: the live warped preview draws only with VECTOR mode + an active drag
    // on the overlay + an available un-warped base.
    let mut layer = TypingTextOverlayLayer::default();
    layer.overlays.push(text_runtime_from_doc_node(
        "t0",
        0,
        OverlayPlacement::at([10.0, 20.0]),
        false,
        None,
        [2, 2],
        vec![0u8; 2 * 2 * 4],
    ));
    layer.transform_mode_overlay_idx = Some(0);
    layer.transform_mode_kind = TypingTransformModeKind::Vector;
    layer.vector_transform_base = Some(TypingVectorTransformBaseTexture {
        overlay_idx: 0,
        size_px: [2, 2],
        rgba: vec![0u8; 2 * 2 * 4],
        texture: None,
    });
    // Base present but no drag yet -> not active (idle shows the baked PNG).
    assert!(!layer.vector_transform_preview_active(0));

    layer.vector_transform_drag = Some(TypingVectorTransformDragState {
        overlay_idx: 0,
        page_idx: 0,
        pointer_start_scene: Pos2::ZERO,
        mode: TypingOverlayDragMode::MoveMesh,
        start_mesh: default_deform_mesh_for_page([10.0, 20.0], [2, 2], 1.0, 0.0, [100, 100]),
        has_changes: false,
    });
    assert!(
        layer.vector_transform_preview_active(0),
        "drag + base -> preview active"
    );

    // Base for a DIFFERENT overlay does not activate the preview.
    layer.vector_transform_base.as_mut().unwrap().overlay_idx = 1;
    assert!(!layer.vector_transform_preview_active(0));
}

#[test]
fn overlay_text_layout_mode_reads_and_defaults() {
    let rd = serde_json::json!({ "text_params": { "text_layout_mode": "custom_vector_lines" } });
    assert_eq!(
        overlay_text_layout_mode(Some(&rd)),
        TextLayoutMode::CustomVectorLines
    );
    // Absent / no render_data -> Normal.
    assert_eq!(overlay_text_layout_mode(None), TextLayoutMode::Normal);
    let empty = serde_json::json!({ "text_params": {} });
    assert_eq!(
        overlay_text_layout_mode(Some(&empty)),
        TextLayoutMode::Normal
    );
}

#[test]
fn vector_footprint_round_trips_identity_and_warp() {
    // Page-px <-> normalized round-trip over an oriented, scaled footprint. For any (u, v) the
    // inverse of the footprint mapping returns (u, v) — the core invariant that makes an identity
    // working mesh settle to identity `points_norm` (a renderer no-op).
    let center = [400.0f32, 260.0];
    let (src_w, src_h) = (512.0f32, 200.0);
    let scale = 1.3f32;
    let angle = 27.0f32; // degrees

    for &(u, v) in &[
        (0.0f32, 0.0f32),
        (1.0, 0.0),
        (0.0, 1.0),
        (1.0, 1.0),
        (0.5, 0.5),
        (0.25, 0.8),
    ] {
        let page = vector_footprint_page_point(center, src_w, src_h, scale, angle, u, v);
        let back = vector_footprint_local_uv(center, src_w, src_h, scale, angle, page);
        assert!(
            (back[0] - u).abs() < 1e-3 && (back[1] - v).abs() < 1e-3,
            "identity round-trip failed for ({u},{v}): got {back:?}"
        );
    }

    // A KNOWN warp: displace one node's normalized position, map it to page px, and confirm the
    // inverse recovers the warped (u, v) — not the identity position.
    let warped_uv = [0.7f32, 0.35];
    let page = vector_footprint_page_point(
        center,
        src_w,
        src_h,
        scale,
        angle,
        warped_uv[0],
        warped_uv[1],
    );
    let back = vector_footprint_local_uv(center, src_w, src_h, scale, angle, page);
    assert!(
        (back[0] - warped_uv[0]).abs() < 1e-3 && (back[1] - warped_uv[1]).abs() < 1e-3,
        "known-warp round-trip failed: got {back:?}"
    );
    // The un-rotated center (u=v=0.5) must map exactly to the footprint center.
    let mid = vector_footprint_page_point(center, src_w, src_h, scale, angle, 0.5, 0.5);
    assert!((mid[0] - center[0]).abs() < 1e-3 && (mid[1] - center[1]).abs() < 1e-3);
}

#[test]
fn sample_points_norm_bilinear_identity_and_interpolation() {
    // Identity 3x3 grid samples back the identity coordinate.
    let mut identity = Vec::new();
    for i in 0..3 {
        for j in 0..3 {
            identity.push([j as f32 / 2.0, i as f32 / 2.0]);
        }
    }
    let s = sample_points_norm_bilinear(&identity, 3, 3, 0.25, 0.75);
    assert!((s[0] - 0.25).abs() < 1e-4 && (s[1] - 0.75).abs() < 1e-4);

    // Degenerate grid returns the query unchanged.
    let bad = sample_points_norm_bilinear(&[[0.0, 0.0]], 1, 1, 0.4, 0.6);
    assert!((bad[0] - 0.4).abs() < f32::EPSILON && (bad[1] - 0.6).abs() < f32::EPSILON);

    // Interpolate a translated grid (+0.1 x): every sample shifts by +0.1.
    let translated: Vec<[f32; 2]> = identity.iter().map(|p| [p[0] + 0.1, p[1]]).collect();
    let t = sample_points_norm_bilinear(&translated, 3, 3, 0.5, 0.5);
    assert!((t[0] - 0.6).abs() < 1e-4 && (t[1] - 0.5).abs() < 1e-4);
}

#[test]
fn text_render_params_round_trips_raster_transform() {
    let render_data = serde_json::json!({
        "text_params": {
            "text": "hi",
            "font_path": "/tmp/font.ttf",
            "raster_transform": {
                "cols": 3,
                "rows": 2,
                "src_width_px": 100.0,
                "src_height_px": 50.0,
                "points_norm": [
                    [0.0, 0.0], [0.5, 0.0], [1.0, 0.0],
                    [0.0, 1.0], [0.5, 1.0], [1.0, 1.0]
                ],
            },
        },
        "effects": [],
    });
    let params = text_render_params_from_render_data(&render_data).expect("params should parse");
    let warp = params.raster_transform.expect("warp should be present");
    assert_eq!(warp.cols, 3);
    assert_eq!(warp.rows, 2);
    assert_eq!(warp.points_norm.len(), 6);

    // Absent key -> None (identity / no warp).
    let no_warp = serde_json::json!({
        "text_params": { "text": "hi", "font_path": "/tmp/font.ttf" },
        "effects": [],
    });
    let params = text_render_params_from_render_data(&no_warp).expect("params should parse");
    assert!(params.raster_transform.is_none());
}

#[test]
fn normalize_preserves_raster_transform() {
    let obj = serde_json::json!({
        "text": "hi",
        "raster_transform": {
            "cols": 2,
            "rows": 2,
            "points_norm": [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0], [1.0, 1.0]],
        },
    });
    let normalized = normalize_text_params_object(obj.as_object().unwrap(), 512);
    let carried = normalized
        .get("raster_transform")
        .and_then(Value::as_object)
        .expect("raster_transform must survive normalize");
    assert_eq!(carried.get("cols").and_then(Value::as_u64), Some(2));
    assert_eq!(
        carried
            .get("points_norm")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(4)
    );
}

/// Schema 2 names the font ONCE, by identity, in `font`. A schema-1 payload keeps the
/// historical resolution chain — `font_original_name` -> `font_label` -> `font_family` ->
/// `font` -> the `font_path` file stem — so projects written before the identity work
/// still open and render.
///
/// (Was `render_params_font_name_prefers_original_name_then_falls_back`; the legacy half
/// of the assertions is UNCHANGED, the schema-2 branch is new.)
#[test]
fn render_params_font_name_reads_the_identity_and_falls_back_on_legacy_data() {
    let params = |tp: Value| {
        text_render_params_from_render_data(&json!({ "text_params": tp, "effects": [] }))
            .expect("params should parse")
            .font_name
    };
    // Schema 2: `font` is the identity and NO legacy key may override it.
    assert_eq!(
        params(json!({
            "schema": 2,
            "text": "x",
            "font": "AnimeAcev05",
            "font_original_name": "Ignored",
            "font_label": "Ignored",
        })),
        "AnimeAcev05"
    );
    // Schema 1: original name wins over every other key.
    assert_eq!(
        params(json!({
            "text": "x",
            "font_original_name": "Anime Ace v05",
            "font_label": "основной",
            "font_family": "Ignored",
            "font": "Ignored2",
            "font_path": "/fonts/основной.ttf",
        })),
        "Anime Ace v05"
    );
    // No original name -> font_label (which on truly old data is a stem/label).
    assert_eq!(
        params(json!({ "text": "x", "font_label": "основной", "font_family": "Fam" })),
        "основной"
    );
    // Then font_family, then font, then the path stem.
    assert_eq!(params(json!({ "text": "x", "font_family": "Fam" })), "Fam");
    assert_eq!(params(json!({ "text": "x", "font": "Solo" })), "Solo");
    assert_eq!(
        params(json!({ "text": "x", "font_path": "/a/b/MyFont.ttf" })),
        "MyFont"
    );
    // Blank/whitespace-only names are skipped, not selected.
    assert_eq!(
        params(json!({ "text": "x", "font_original_name": "   ", "font_label": "Real" })),
        "Real"
    );
}

/// A schema-2 payload omits every value equal to its frozen default; the render params
/// must come out as if those keys had been written explicitly. Pins the fields whose
/// schema-1 absent-meaning DIFFERS from the schema-2 default, which is exactly where a
/// missing schema branch would silently restyle text.
#[test]
fn render_params_apply_the_frozen_schema_two_defaults() {
    let parsed = text_render_params_from_render_data(&json!({
        "text_params": { "schema": 2, "text": "x", "font": "Some-Font" }
    }))
    .expect("params should parse");
    assert_eq!(parsed.line_spacing_percent, 0.0);
    assert_eq!(parsed.line_placement_reference, LinePlacementReference::LineBox);
    assert!(parsed.trim_extra_spaces);
    assert!(parsed.replace_ellipsis_with_dots);
    // The frozen schema-2 default is still the LEGACY bool `true`; it must read back as
    // the fully-hanging strength.
    assert_eq!(parsed.hanging_punctuation, 1.0);
    assert_eq!(parsed.text_shape, TextShape::Free);
    // ...while the very same payload WITHOUT `schema` keeps its legacy meanings.
    let legacy = text_render_params_from_render_data(&json!({
        "text_params": { "text": "x", "font": "Some-Font" }
    }))
    .expect("params should parse");
    assert_eq!(legacy.line_spacing_percent, 50.0);
    assert_eq!(
        legacy.line_placement_reference,
        LinePlacementReference::GlyphHeight
    );
    assert!(!legacy.trim_extra_spaces);
    assert!(!legacy.replace_ellipsis_with_dots);
    assert_eq!(legacy.hanging_punctuation, 0.0);
    assert_eq!(legacy.text_shape, TextShape::Rectangle);
}

/// `hanging_punctuation` changed type (bool -> `0.0..=1.0` strength) WITHOUT a schema
/// bump, so both representations must keep loading forever, and a fractional value must
/// survive the full write -> normalize -> read round trip unchanged.
#[test]
fn hanging_punctuation_reads_legacy_bool_and_round_trips_a_fraction() {
    let read = |stored: Value| {
        text_render_params_from_render_data(&json!({
            "text_params": {
                "schema": 2,
                "text": "x",
                "font": "Some-Font",
                "hanging_punctuation": stored,
            }
        }))
        .expect("params should parse")
        .hanging_punctuation
    };
    // A document written before the slider existed carries a bool.
    assert_eq!(read(json!(true)), 1.0);
    assert_eq!(read(json!(false)), 0.0);
    // A document written by this build carries the strength itself.
    assert_eq!(read(json!(0.4)), 0.4);

    // Full round trip through the REAL write path, so the test pins what the writer
    // actually produces instead of a hand-written literal. A fractional strength has no
    // legacy shape, so it is written as a number and must survive normalization untouched.
    use crate::panel::text_params_schema;
    let round_trip = |weight: f32| {
        let mut params = serde_json::Map::new();
        params.insert("text".to_string(), json!("x"));
        params.insert("font".to_string(), json!("Some-Font"));
        params.insert(
            "hanging_punctuation".to_string(),
            text_params_schema::hanging_punctuation_value(weight),
        );
        let written = text_params_schema::write_text_params(params);
        let raw = json!({ "schema_version": 2, "text_params": written, "effects": [] });
        let Some(normalized) = normalize_render_data_value(&raw, 500) else {
            panic!("render data should normalize");
        };
        text_render_params_from_render_data(&normalized)
            .expect("normalized params should parse")
            .hanging_punctuation
    };
    assert_eq!(round_trip(0.4), 0.4);
    assert_eq!(round_trip(0.05), 0.05);
    // The endpoints survive the same trip even though the writer spells them as bools —
    // and `1.0` gets there through the OMITTED frozen default, which is the whole point
    // of writing it as `true`.
    assert_eq!(round_trip(1.0), 1.0);
    assert_eq!(round_trip(0.0), 0.0);
}

/// A project saved by THIS build must still render correctly in an OLDER one, which reads
/// the key with `Value::as_bool` and falls back to "off" on anything else. The two exact
/// endpoints are therefore written as the legacy bool, and the fully-hanging default is
/// not written at all because it equals the frozen schema-2 default.
#[test]
fn hanging_punctuation_is_written_in_a_shape_an_old_build_can_read() {
    use crate::panel::text_params_schema;
    let write = |weight: f32| {
        let mut params = serde_json::Map::new();
        params.insert("text".to_string(), json!("x"));
        params.insert("font".to_string(), json!("Some-Font"));
        params.insert(
            "hanging_punctuation".to_string(),
            text_params_schema::hanging_punctuation_value(weight),
        );
        text_params_schema::write_text_params(params)
    };
    // Fully hanging == the frozen default -> the key is omitted, and an old build then
    // falls back to its OWN default, which was the same "on".
    assert_eq!(write(1.0).get("hanging_punctuation"), None);
    // Off is written as the legacy `false`, which an old build reads verbatim.
    assert_eq!(write(0.0).get("hanging_punctuation"), Some(&json!(false)));
    // Only a fractional strength — a value an old build could not express at all — is a
    // number; there it degrades to "off", which is accepted.
    assert!(
        write(0.4)
            .get("hanging_punctuation")
            .is_some_and(Value::is_number)
    );
}

/// The whitelist rebuilder must carry the LEGACY font keys through verbatim: they are
/// the only record of which font a schema-1 payload named, and the conversion pass
/// (`upgrade_text_params_to_v2`) is the only thing allowed to remove them — and only
/// once it has resolved them to an identity.
///
/// (Was `normalize_preserves_font_original_name`, which additionally asserted that an
/// ABSENT `font_original_name` is re-emitted as `Null`. The normalizer no longer
/// fabricates font keys at all, so the assertion is now "absent stays absent" —
/// same intent: never lose, never invent.)
#[test]
fn normalize_preserves_legacy_font_keys_verbatim() {
    // Present -> carried through verbatim, each under its own key.
    let obj = json!({
        "text": "hi",
        "font_path": "/fonts/стем.ttf",
        "font_label": "стем",
        "font_family": "Fam",
        "font_original_name": "Real Family",
    });
    let normalized = normalize_text_params_object(obj.as_object().unwrap(), 512);
    for (key, value) in [
        ("font_path", "/fonts/стем.ttf"),
        ("font_label", "стем"),
        ("font_family", "Fam"),
        ("font_original_name", "Real Family"),
    ] {
        assert_eq!(
            normalized.get(key).and_then(Value::as_str),
            Some(value),
            "'{key}' must survive the whitelist rebuild"
        );
    }
    // Absent -> absent. Must not crash or fabricate a key.
    let legacy = json!({ "text": "hi", "font_label": "стем" });
    let normalized_legacy = normalize_text_params_object(legacy.as_object().unwrap(), 512);
    assert!(
        !normalized_legacy
            .as_object()
            .is_some_and(|obj| obj.contains_key("font_original_name")),
        "an absent original name must not be fabricated"
    );
    assert!(
        !normalized_legacy
            .as_object()
            .is_some_and(|obj| obj.contains_key("font_path")),
        "an absent path must not be fabricated"
    );
}

/// A payload that already declares the CURRENT schema is canonical: the legacy
/// whitelist rebuild must not run over it, or it would drop `schema`/`font` and inject
/// legacy defaults for keys whose omission already carries meaning.
#[test]
fn normalize_passes_a_schema_two_payload_through_verbatim() {
    let obj = json!({ "schema": 2, "text": "hi", "font": "Some-Font", "width_px": 300 });
    let normalized = normalize_text_params_object(obj.as_object().unwrap(), 512);
    assert_eq!(normalized, obj);
}

/// Finding 10 (d): the codec leg keeps the seven faux keys through `normalize`
/// (with clamping) and applies the same `force_*` gate when building params.
#[test]
fn normalize_and_render_params_handle_faux_keys() {
    let obj = serde_json::json!({
        "text": "hi",
        "force_bold": true,
        "faux_bold": true,
        "faux_bold_thicken_percent": 99.0,
        "faux_bold_expand_percent": 4.0,
        "faux_bold_sharp_corners": false,
        "faux_bold_outward_only": false,
        "force_italic": true,
        "faux_italic": true,
        "faux_italic_slant_deg": -90.0,
    });
    let normalized = normalize_text_params_object(obj.as_object().unwrap(), 512);
    assert_eq!(normalized.get("faux_bold").and_then(Value::as_bool), Some(true));
    assert_eq!(
        normalized.get("faux_bold_thicken_percent").and_then(value_as_f32),
        Some(25.0) // 99 clamps to 25
    );
    assert_eq!(
        normalized.get("faux_bold_expand_percent").and_then(value_as_f32),
        Some(4.0)
    );
    assert_eq!(
        normalized.get("faux_bold_sharp_corners").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        normalized.get("faux_bold_outward_only").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(normalized.get("faux_italic").and_then(Value::as_bool), Some(true));
    assert_eq!(
        normalized.get("faux_italic_slant_deg").and_then(value_as_f32),
        Some(-45.0) // -90 clamps to -45
    );

    // `thicken` is SIGNED: the legacy normalizer must keep a negative (THINNING)
    // value and clamp only its magnitude, to the renderer's own lower bound.
    let normalized_thicken = |percent: f64| {
        let obj = serde_json::json!({ "text": "hi", "faux_bold_thicken_percent": percent });
        normalize_text_params_object(obj.as_object().unwrap(), 512)
            .get("faux_bold_thicken_percent")
            .and_then(value_as_f32)
    };
    assert_eq!(normalized_thicken(-99.0), Some(-5.0), "-99 clamps to the minimum");
    assert_eq!(normalized_thicken(-3.0), Some(-3.0), "a legitimate thinning survives");

    // force_* off -> faux gated to None even with faux_* on.
    let gated = serde_json::json!({
        "text_params": {
            "text": "hi",
            "font_path": "/tmp/font.ttf",
            "force_bold": false,
            "faux_bold": true,
            "faux_bold_thicken_percent": 7.5,
            "force_italic": false,
            "faux_italic": true,
            "faux_italic_slant_deg": -30.0,
        },
        "effects": [],
    });
    let params = text_render_params_from_render_data(&gated).expect("params should parse");
    assert!(params.faux_bold.is_none());
    assert!(params.faux_italic_slant_deg.is_none());

    // force_* on + faux_* on -> Some with the carried values.
    let enabled = serde_json::json!({
        "text_params": {
            "text": "hi",
            "font_path": "/tmp/font.ttf",
            "force_bold": true,
            "faux_bold": true,
            "faux_bold_thicken_percent": 7.5,
            "force_italic": true,
            "faux_italic": true,
            "faux_italic_slant_deg": -30.0,
        },
        "effects": [],
    });
    let params = text_render_params_from_render_data(&enabled).expect("params should parse");
    assert_eq!(params.faux_bold.map(|f| f.thicken_percent), Some(7.5));
    assert_eq!(params.faux_italic_slant_deg, Some(-30.0));

    // The DECODE leg carries the sign too, and clamps only the magnitude.
    let decoded_thicken = |percent: f64| {
        let render_data = serde_json::json!({
            "text_params": {
                "text": "hi",
                "font_path": "/tmp/font.ttf",
                "force_bold": true,
                "faux_bold": true,
                "faux_bold_thicken_percent": percent,
            },
            "effects": [],
        });
        text_render_params_from_render_data(&render_data)
            .expect("params should parse")
            .faux_bold
            .map(|faux| faux.thicken_percent)
    };
    assert_eq!(decoded_thicken(-99.0), Some(-5.0), "-99 clamps to the minimum");
    assert_eq!(decoded_thicken(-3.0), Some(-3.0), "a legitimate thinning survives");
}

#[test]
fn overlay_transform_rec_maps_runtime_placement_to_doc() {
    // Contract guard for the single source of truth used by BOTH the placement autosave and the
    // text edit-render doc route. The runtime stores rotation in DEGREES; the doc `TransformRec`
    // stores it in RADIANS. If this mapping drifts (e.g. someone drops `to_radians`), the top
    // rotation/scale sliders snap back after an edit re-render, because `sync_from_doc` reads the
    // doc transform back into the runtime. 90° must round-trip to exactly π/2 radians.
    let overlay = text_runtime_from_doc_node(
        "t0",
        0,
        OverlayPlacement { center_page_px: [12.5, 34.0], scale: 2.0, rotation_deg: 90.0, deform_mesh: None, mask_clip_enabled: false, layer_idx: 0 },
        false,
        None,
        [4, 3],
        vec![0u8; 4 * 3 * 4],
    );
    let transform = overlay.transform_rec();
    assert_eq!(transform.cx, 12.5, "cx passes through unchanged");
    assert_eq!(transform.cy, 34.0, "cy passes through unchanged");
    assert_eq!(transform.scale, 2.0, "scale passes through unchanged");
    assert!(
        (transform.rotation - std::f32::consts::FRAC_PI_2).abs() < 1e-6,
        "90 deg maps to π/2 rad, got {}",
        transform.rotation
    );
}

#[test]
fn all_page_indices_resident_transitions() {
    // The deterministic residency core of `all_pages_loaded`: a page counts as resident only when
    // it is BOTH projected here (`raster_layers_by_page` key) AND loaded in the shared doc.
    use ms_models::layer_model::layer_doc::{DecodedPagePayload, LayerDoc};
    use std::sync::{Arc, Mutex};

    let mut layer = TypingTextOverlayLayer::default();
    // No doc wired → nothing can be resident.
    assert!(!layer.all_page_indices_resident(&[0, 1]));

    let doc = Arc::new(Mutex::new(LayerDoc::new()));
    layer.set_layer_doc(Arc::clone(&doc));
    // Doc wired but no pages loaded → still false.
    assert!(!layer.all_page_indices_resident(&[0, 1]));

    // Make page 0 fully resident: loaded in the doc AND projected here.
    doc.lock().unwrap().insert_decoded_page(
        0,
        DecodedPagePayload {
            nodes: Vec::new(),
            groups: Vec::new(),
        },
    );
    layer.raster_layers_by_page.insert(0, Vec::new());
    assert!(layer.all_page_indices_resident(&[0]));
    assert!(
        !layer.all_page_indices_resident(&[0, 1]),
        "page 1 not resident yet"
    );

    // A page loaded in the doc but NOT projected here does not count (this tab has not synced it).
    doc.lock().unwrap().insert_decoded_page(
        1,
        DecodedPagePayload {
            nodes: Vec::new(),
            groups: Vec::new(),
        },
    );
    assert!(
        !layer.all_page_indices_resident(&[0, 1]),
        "doc-resident but not projected here → not loaded for this tab"
    );

    // Project page 1 too → both resident.
    layer.raster_layers_by_page.insert(1, Vec::new());
    assert!(layer.all_page_indices_resident(&[0, 1]));
}

#[test]
fn preload_apply_preserves_edits_and_deletions() {
    // The guarantee the preloader's apply path relies on: applying a freshly decoded (stale) page
    // through the MEMOIZED `insert_decoded_page` must NOT clobber a resident page's unsaved
    // in-memory edit and must NOT resurrect a node deleted this session. This is exactly the step
    // `drive_page_preload` performs for each decoded payload.
    use ms_models::layer_model::layer_doc::LayerDoc;
    use ms_models::layer_model::manifest::TransformRec;
    use ms_models::layer_model::persist;
    use std::collections::HashMap;

    let dir = std::env::temp_dir().join(format!("typ_preload_apply_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Two text overlays on page 0, persisted to disk (uid "ta" at cx=10, "tb" at cx=30).
    let mut payloads = Vec::new();
    for (uid, cx) in [("ta", 10.0_f32), ("tb", 30.0_f32)] {
        let img = ColorImage::filled([4, 3], Color32::GREEN);
        let file = persist::write_text_image(&dir, 0, uid, &img).unwrap();
        payloads.push(persist::TextPayloadOut {
            uid: uid.into(),
            name: uid.into(),
            z: if uid == "ta" { 1 } else { 2 },
            layer_idx: 0,
            pinned: true,
            visible: true,
            opacity: 1.0,
            group_uid: None,
            pinned_by_group: false,
            payload_uid: uid.into(),
            render_data: json!({ "text": uid }),
            is_image: false,
            transform: TransformRec {
                cx,
                cy: 20.0,
                rotation: 0.0,
                scale: 1.0,
            },
            deform: None,
            rendered_file: Some(file),
            mask_clip: None,
            text_centers: None,
            centering_frame: None,
        });
    }
    persist::write_page_text_payload(&dir, None, 0, &payloads).unwrap();

    let mut page_sizes: HashMap<usize, [usize; 2]> = HashMap::new();
    page_sizes.insert(0, [100, 100]);

    let mut doc = LayerDoc::new();
    doc.ensure_page_loaded(0, &dir, None, None, &page_sizes).unwrap();
    assert!(doc.node(0, "ta").is_some());
    assert!(doc.node(0, "tb").is_some());

    // Session edits held ONLY in memory: move "ta", delete "tb" (never flushed to disk).
    doc.set_transform(
        0,
        "ta",
        TransformRec {
            cx: 999.0,
            cy: 20.0,
            rotation: 0.0,
            scale: 1.0,
        },
    );
    assert!(doc.remove_node(0, "tb"));

    // A STALE decode from disk (still carries "ta"@10 and the deleted "tb"), like a preload payload
    // that finished decoding before the edits. `decode_page_payload` is the exact off-thread fn the
    // preload worker runs; `insert_decoded_page` is the exact memoized apply the driver runs.
    let stale = LayerDoc::decode_page_payload(0, &dir, None, None, &page_sizes).unwrap();
    doc.insert_decoded_page(0, stale);

    let ta = doc.node(0, "ta").expect("ta still resident");
    assert_eq!(
        ta.transform.cx, 999.0,
        "unsaved in-memory edit survives the stale preload apply (not clobbered back to disk cx=10)"
    );
    assert!(
        doc.node(0, "tb").is_none(),
        "session deletion is not resurrected by the stale preload apply"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn export_overlay_snapshot_is_empty_before_residency_and_populated_after() {
    // Phase 2 ORDERING FIX (the latent export bug): a migrated/v3 chapter's text overlays for a
    // never-visited page are materialized into `self.overlays` only when the page becomes resident
    // (`sync_from_doc`). Building the export overlay snapshot BEFORE that (the old bug) yields an
    // EMPTY snapshot for the page → text silently dropped from PNG/PSD. After the residency pass /
    // whole-project preload materializes the page, the SAME snapshot builder includes its text. This
    // is the deterministic core of the fix; the async export dispatch itself (thread + egui ctx) is
    // GUI-coupled and exercised only through the live drive point (documented in MODULE_README).
    use ms_models::layer_model::layer_doc::LayerDoc;
    use ms_models::layer_model::persist;
    use std::collections::HashMap;

    let dir = std::env::temp_dir().join(format!("typ_export_order_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // A migrated chapter: page 0 has an inline v3 text node with a real rendered PNG, no text_info.json.
    let img = ColorImage::filled([4, 3], Color32::GREEN);
    let file = persist::write_text_image(&dir, 0, "ta", &img).unwrap();
    let payload = persist::TextPayloadOut {
        uid: "ta".into(),
        name: "ta".into(),
        z: 1,
        layer_idx: 0,
        pinned: true,
        visible: true,
        opacity: 1.0,
        group_uid: None,
        pinned_by_group: false,
        payload_uid: "ta".into(),
        render_data: json!({ "text": "ta" }),
        is_image: false,
        transform: ms_models::layer_model::manifest::TransformRec {
            cx: 10.0,
            cy: 20.0,
            rotation: 0.0,
            scale: 1.0,
        },
        deform: None,
        rendered_file: Some(file),
        mask_clip: None,
        text_centers: None,
        centering_frame: None,
    };
    persist::write_page_text_payload(&dir, None, 0, &[payload]).unwrap();

    let mut page_sizes: HashMap<usize, [usize; 2]> = HashMap::new();
    page_sizes.insert(0, [100, 100]);
    let mut doc = LayerDoc::new();
    doc.ensure_page_loaded(0, &dir, None, None, &page_sizes).unwrap();

    // Migrated-chapter state: the page is loaded in the doc but NOT yet projected into this tab, so
    // `self.overlays` is empty — exactly the pre-preload state of a never-visited page.
    let mut layer = TypingTextOverlayLayer::default();
    assert!(layer.overlays.is_empty());
    assert!(
        layer.build_export_overlay_snapshots().is_empty(),
        "BUG REPRO: snapshotting before residency drops the page's text (empty snapshot)"
    );

    // The residency pass (`ensure_raster_layers_for_page` -> `sync_from_doc`, or a preload apply)
    // materializes the doc's text node into `self.overlays`.
    layer.sync_from_doc(0, &doc);
    assert_eq!(
        layer.overlays.len(),
        1,
        "text node materialized after residency"
    );

    // FIX: the same snapshot builder, run AFTER residency, now includes the page's text.
    let snapshot = layer.build_export_overlay_snapshots();
    let page0 = snapshot
        .get(&0)
        .expect("page 0 present in the export snapshot after residency");
    assert_eq!(
        page0.len(),
        1,
        "the materialized text overlay is in the export snapshot"
    );
    assert_eq!(page0[0].uid, "ta");
    assert_eq!(page0[0].center_page_px, [10.0, 20.0]);
    assert_eq!(page0[0].size_px, [4, 3]);
    assert_eq!(page0[0].source_rgba.len(), 4 * 3 * 4);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn export_dispatch_gate_pass_completion_masks_and_mutual_exclusion() {
    // The pure export dispatch gate (`export_dispatch_ready`) is the testable core of
    // `run_pending_export_if_ready`. It gates on preload-pass COMPLETION (not residency), the mask
    // loader, mutual exclusion with save, and projections current with the shared `LayerDoc`.

    // FINDING 1: once the preload pass has drained, the export dispatches even though a page that
    // failed to decode is still NOT resident — no residency term appears in the gate, so it cannot
    // hang on the give-up path. Masks ready, no save busy.
    assert!(
        export_dispatch_ready(false, true, false, || true),
        "pass drained + masks ready + no save → dispatch (no residency requirement → no hang)"
    );

    // Still waiting while the preload pass is applying pages.
    assert!(!export_dispatch_ready(true, true, false, || true));

    // Masks not yet loaded → keep waiting (an empty mask snapshot would drop clip masks).
    assert!(!export_dispatch_ready(false, false, false, || true));

    // FINDING 2: a project save is pending/in-flight → export must NOT dispatch, even when the
    // preload pass has drained and masks are ready (they share the preloader / doc / staging state).
    assert!(!export_dispatch_ready(false, true, true, || true));
    // S-029: a page's projection lags the shared `LayerDoc` (a PS-tab edit not yet re-projected) →
    // keep waiting even when everything else is ready, or the export composes the stale projection.
    assert!(!export_dispatch_ready(false, true, false, || false));
    // Every gate unmet at once stays blocked.
    assert!(!export_dispatch_ready(true, false, true, || false));
    // The doc-sync term (the export's re-projection of stale pages) is evaluated only once every
    // cheap term holds: never during the preload pass, without masks, or while a save is busy.
    for (preload_active, masks_ready, save_busy) in [(true, true, false), (false, false, false), (false, true, true)] {
        let mut evaluated = false;
        assert!(!export_dispatch_ready(preload_active, masks_ready, save_busy, || {
            evaluated = true;
            true
        }));
        assert!(!evaluated, "doc sync evaluated for gate ({preload_active}, {masks_ready}, {save_busy})");
    }
}

#[test]
fn width_guide_drag_zero_offset_keeps_width() {
    // No pointer movement -> width unchanged.
    assert_eq!(width_from_guide_drag(300, true, 0.0, 1.0), 300);
    assert_eq!(width_from_guide_drag(300, false, 0.0, 2.0), 300);
}

#[test]
fn width_guide_drag_is_symmetric_about_center() {
    // The guide is centered, so a tick's source-px offset changes the TOTAL width by 2x. At scale 1.0,
    // a 20px rightward drag of the RIGHT tick widens by 40; the LEFT tick mirrors (a rightward drag
    // narrows by 40, a leftward drag widens by 40).
    assert_eq!(width_from_guide_drag(300, true, 20.0, 1.0), 340);
    assert_eq!(width_from_guide_drag(300, false, 20.0, 1.0), 260);
    assert_eq!(width_from_guide_drag(300, false, -20.0, 1.0), 340);
    assert_eq!(width_from_guide_drag(300, true, -20.0, 1.0), 260);
}

#[test]
fn width_guide_drag_divides_out_display_scale() {
    // A screen offset is converted to source px by dividing by the display scale (zoom * user_scale),
    // so the same on-screen drag yields a smaller source-px width change when zoomed/scaled up.
    // 40 screen px at scale 2.0 == 20 source px per side == 40 total. 300 + 40 = 340.
    assert_eq!(width_from_guide_drag(300, true, 40.0, 2.0), 340);
    // A non-positive scale must not divide by zero; it falls back to a tiny epsilon and stays finite.
    assert!(width_from_guide_drag(300, true, 0.0, 0.0) >= TEXT_OVERLAY_WIDTH_MIN_PX);
}

#[test]
fn width_guide_drag_clamps_to_settable_range() {
    // Dragging far past the bounds clamps to the min/max settable width.
    assert_eq!(
        width_from_guide_drag(300, false, 100_000.0, 1.0),
        TEXT_OVERLAY_WIDTH_MIN_PX
    );
    assert_eq!(
        width_from_guide_drag(300, true, 100_000.0, 1.0),
        TEXT_OVERLAY_WIDTH_MAX_PX
    );
}

// ---------------------------------------------------------------------------------------------
// Deferred text-layer save: the idle-debounce decision core.
//
// `placement_save_debounce_tick` is the whole state machine of the debounce, factored out of the
// frame loop so it can be tested without an `egui::Context`. The GUI-coupled half is deliberately
// not unit-tested (see the note at the end of this block).
// ---------------------------------------------------------------------------------------------

#[test]
fn debounce_does_not_flush_when_nothing_is_dirty() {
    // Not dirty => never a flush, and no window is kept open (so no repaint is scheduled).
    let (window, flush) = placement_save_debounce_tick(false, None, 100.0);
    assert_eq!(window, None);
    assert!(!flush);

    // Even if a window somehow lingered, clearing the dirty flag must retire it rather than fire.
    let (window, flush) = placement_save_debounce_tick(false, Some(1.0), 100.0);
    assert_eq!(window, None, "a stale window must not survive going clean");
    assert!(!flush);
}

#[test]
fn debounce_seeds_the_window_on_the_first_frame_after_a_mark() {
    // `mark_placement_save_dirty` leaves the window unseeded (`None`); the first frame to observe the
    // mark starts the clock at its own time and must NOT flush, however late that frame is.
    let (window, flush) = placement_save_debounce_tick(true, None, 500.0);
    assert_eq!(
        window,
        Some(500.0),
        "the first frame after a mark seeds the window at `now`"
    );
    assert!(
        !flush,
        "seeding must never flush: the debounce is measured from the seed, not from time zero"
    );
}

#[test]
fn debounce_holds_until_the_window_elapses_then_flushes() {
    let start = 10.0;

    // Inside the window: hold, and keep the SAME start so the deadline does not drift later each frame.
    let (window, flush) = placement_save_debounce_tick(true, Some(start), start + 0.1);
    assert_eq!(window, Some(start));
    assert!(!flush);

    let (window, flush) = placement_save_debounce_tick(
        true,
        Some(start),
        start + PLACEMENT_SAVE_IDLE_DEBOUNCE_SECS - 0.001,
    );
    assert_eq!(window, Some(start));
    assert!(!flush, "must not flush one tick short of the debounce");

    // Exactly at the boundary the window has elapsed (the check is `>=`).
    let (window, flush) =
        placement_save_debounce_tick(true, Some(start), start + PLACEMENT_SAVE_IDLE_DEBOUNCE_SECS);
    assert!(flush, "the window elapses at exactly the debounce duration");
    assert_eq!(window, None, "flushing retires the window");

    // Well past the deadline (e.g. the app was busy and skipped frames) still flushes exactly once.
    let (window, flush) = placement_save_debounce_tick(true, Some(start), start + 60.0);
    assert!(flush);
    assert_eq!(window, None);
}

#[test]
fn re_marking_restarts_the_debounce_window_so_a_drag_writes_nothing() {
    // This is the property that makes a continuous gesture cheap: every frame of a drag re-marks, and
    // a re-mark clears the seed (`mark_placement_save_dirty` sets `since = None`), so the next frame
    // re-seeds at ITS time and the window can never accumulate.
    let mut window: Option<f64> = None;

    // Simulate a 3-second drag at 10 fps: mark, tick, mark, tick, ...
    let mut now = 0.0_f64;
    for _ in 0..30 {
        window = None; // the frame's edit re-marks -> `mark_placement_save_dirty` clears the seed
        let (next_window, flush) = placement_save_debounce_tick(true, window, now);
        assert!(
            !flush,
            "a continuous drag must never reach the debounce, however long it runs (t={now})"
        );
        window = next_window;
        now += 0.1;
    }

    // The gesture settles: no more marks, so the window now survives from frame to frame and elapses.
    let settle_start = now;
    let (window_after_settle, flush) = placement_save_debounce_tick(true, window, now);
    assert!(!flush, "the frame right after the last mark must not flush");
    assert_eq!(
        window_after_settle,
        Some(settle_start - 0.1),
        "the window dates from the last marking frame's seed, not from the drag start"
    );

    let (_, flush) = placement_save_debounce_tick(
        true,
        window_after_settle,
        settle_start + PLACEMENT_SAVE_IDLE_DEBOUNCE_SECS,
    );
    assert!(flush, "once the marks stop, the debounce fires");
}

#[test]
fn debounce_fires_one_window_after_the_last_mark_not_two() {
    // Ordering contract of the CALL SITE, expressed against the pure core: `drive_placement_save_debounce`
    // runs AFTER `canvas.draw`, so a mark made during frame L is observed by frame L's own tick and seeds
    // the window at L. Driving the tick BEFORE the marks (as it was first written) made the L-frame tick
    // see the PREVIOUS state: the frame after the last mark only re-seeded, pushing the flush to
    // ~L + 2 * PLACEMENT_SAVE_IDLE_DEBOUNCE_SECS across two wakeups instead of one window.
    let last_mark_at = 4.0_f64;

    // Frame L: the edit marks (seed cleared), then this frame's tick observes it and seeds at L.
    let (window, flush) = placement_save_debounce_tick(true, None, last_mark_at);
    assert!(!flush);
    assert_eq!(window, Some(last_mark_at), "the marking frame seeds its own window");

    // The wake armed for exactly one window lands at L + 1.5 and flushes — no re-seed, no second wait.
    let (window, flush) = placement_save_debounce_tick(
        true,
        window,
        last_mark_at + PLACEMENT_SAVE_IDLE_DEBOUNCE_SECS,
    );
    assert!(
        flush,
        "the write lands one debounce window after the last edit, not two"
    );
    assert_eq!(window, None);
}

// ---------------------------------------------------------------------------------------------
// Deferred text-layer save: dirty state may retire ONLY when a write is genuinely dispatched.
// ---------------------------------------------------------------------------------------------

/// A layer whose text persistence IS wired (staging dir + shared doc), so dispatch decisions are not
/// short-circuited by `NotWired`. The dir need not exist: these tests never let a write reach disk.
fn wired_overlay_layer() -> TypingTextOverlayLayer {
    TypingTextOverlayLayer {
        layers_primary_dir: Some(std::env::temp_dir().join("typing_deferred_save_tests")),
        layer_doc: Some(Arc::new(Mutex::new(
            ms_models::layer_model::layer_doc::LayerDoc::new(),
        ))),
        ..Default::default()
    }
}

#[test]
fn unwired_flush_keeps_the_edit_dirty_instead_of_dropping_it() {
    // B1: `request_overlay_placement_save` silently writes NOTHING when no staging dir / doc is wired.
    // Clearing the dirty state before/regardless of that made the edit clean FOREVER: the debounce stops
    // arming repaints, `has_pending_placement_save` goes false, and tab-leave/exit never retry — at exit
    // that is silent data loss, because the barrier cannot cover a job that was never enqueued.
    let mut layer = TypingTextOverlayLayer::default(); // nothing wired
    layer.mark_placement_save_dirty();

    assert_eq!(
        layer.request_overlay_placement_save(),
        PlacementSaveDispatch::NotWired,
        "no dir/doc ⇒ the dispatch reports that nothing was written"
    );

    layer.flush_placement_save_if_dirty(TypingSaveFlushReason::SelectionChange);
    assert!(
        layer.has_pending_placement_save(),
        "a flush that dispatched nothing must leave the edit dirty for the next flush point"
    );
    assert!(layer.placement_save_dirty, "the placement axis specifically survives");
}

#[test]
fn unwired_inline_flush_keeps_the_edit_dirty_and_reports_why() {
    // Same contract on the INLINE (tab-leave / exit) path: `flush_text_layers` used to answer an empty
    // page set both when it could not run and when it ran with nothing resident, so the caller cleared
    // the dirty state either way. It now distinguishes them with a typed error.
    let mut layer = TypingTextOverlayLayer::default(); // nothing wired
    layer.mark_placement_save_dirty();

    assert!(
        matches!(
            layer.flush_text_layers(),
            Err(TypingTextFlushError::NoLayersDir)
        ),
        "a flush that could not run is an Err, not an empty owned set"
    );

    layer.flush_text_layers_if_dirty(TypingSaveFlushReason::Exit);
    assert!(
        layer.has_pending_placement_save(),
        "an exit flush that could not run must not mark the edit written"
    );

    // Wiring only the dir still leaves no store for the text: also an error, still dirty.
    layer.layers_primary_dir = Some(std::env::temp_dir().join("typing_deferred_save_tests"));
    assert!(matches!(
        layer.flush_text_layers(),
        Err(TypingTextFlushError::NoLayerDoc)
    ));
    assert!(layer.has_pending_placement_save());
}

#[test]
fn flush_that_ran_with_no_resident_pages_is_ok_and_settles_the_edit() {
    // The other side of the disambiguation: a wired flush over a doc with NO resident pages RAN — it
    // persisted the (empty) live state — so it returns Ok and legitimately retires the dirty flag. This
    // is the case an empty `HashSet` used to be conflated with.
    let mut layer = wired_overlay_layer();
    layer.mark_placement_save_dirty();

    let outcome = layer
        .flush_text_layers()
        .expect("a wired flush over an empty doc RUNS; it simply owns no pages");
    assert!(outcome.owned_pages.is_empty());
    assert_eq!(outcome.failed_pages, 0);
    assert!(
        !layer.has_pending_placement_save(),
        "a flush that ran and fully succeeded settles the deferred edit"
    );
}

#[test]
fn busy_parked_save_still_counts_as_pending() {
    // B4: `request_overlay_placement_save` PARKS (writes nothing) while a save/create/edit render is in
    // flight; `poll_save_jobs` / `poll_edit_overlay_jobs` re-fire it later. Until then the edit is as
    // unwritten as a dirty flag, so `has_pending_placement_save` must say so — otherwise an exit or
    // tab-leave flush sees "nothing pending", no-ops, and the parked write is dropped on close.
    let mut layer = wired_overlay_layer();
    // Stand in for a placement save already in flight. The sender is irrelevant: nothing polls `rx`.
    let (_unused_sender, rx) = mpsc::channel::<Result<(), String>>();
    layer.save_rx = Some(rx);
    layer.mark_placement_save_dirty();

    assert_eq!(
        layer.request_overlay_placement_save(),
        PlacementSaveDispatch::Parked,
        "a wired request behind an in-flight job parks rather than spawning a second writer"
    );

    let mut layer = wired_overlay_layer();
    let (_unused_sender, rx) = mpsc::channel::<Result<(), String>>();
    layer.save_rx = Some(rx);
    layer.mark_placement_save_dirty();
    layer.flush_placement_save_if_dirty(TypingSaveFlushReason::Idle);

    assert!(
        layer.save_requested_while_busy,
        "the flush handed the write to the parked re-fire"
    );
    assert!(
        !layer.placement_save_dirty,
        "parking IS a successful dispatch: the pipeline owns the write, so the axis retires"
    );
    assert!(
        layer.has_pending_placement_save(),
        "but the write has not happened yet, so exit/tab-leave must still see it as pending"
    );
}

#[test]
fn discarding_drops_the_parked_re_fire_too() {
    // B2: on the DISCARD path the staging dir is deleted and the saver is shut down. A surviving parked
    // re-fire would be dispatched afterwards and take `enqueue_page_text_save`'s SYNC fallback,
    // re-creating the deleted dir with the discarded edits — so discard must drop it, unlike the normal
    // `clear_placement_save_dirty` (where the flag is a write to protect, not one to cancel).
    let mut layer = wired_overlay_layer();
    layer.mark_placement_save_dirty();
    layer.save_requested_while_busy = true;

    layer.clear_placement_save_dirty();
    assert!(
        layer.save_requested_while_busy,
        "a normal clear must never cancel a parked re-fire (it may be an eager structural save)"
    );
    assert!(layer.has_pending_placement_save());

    layer.discard_pending_placement_save();
    assert!(!layer.save_requested_while_busy, "discard cancels the re-fire");
    assert!(
        !layer.has_pending_placement_save(),
        "after a discard nothing is pending: the exit dialog must not re-latch and reopen"
    );
}

#[test]
fn deferred_raster_geometry_enqueues_and_barrier_persists_transform_and_deform() {
    use ms_models::layer_model::{
        layer_doc::LayerDoc,
        manifest::{DeformRec, TransformRec},
        persist,
    };

    // This exercises the same deferred helpers used by keyboard scale/nudge and the image-panel
    // slider. `page_has_pending_save` proves the caller enqueued a saver job rather than performing
    // the old targeted manifest RMW; the FIFO barrier is the durability boundary before reload.
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "typing_deferred_raster_geometry_{}_{}",
        std::process::id(),
        unique
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let image = ColorImage::filled([2, 2], Color32::WHITE);
    persist::add_page_raster(
        &dir,
        None,
        &persist::PageRasterSpec {
            page_idx: 0,
            uid: "raster",
            name: "Raster",
            visible: true,
            opacity: 1.0,
            transform: TransformRec {
                cx: 1.0,
                cy: 2.0,
                rotation: 0.0,
                scale: 1.0,
            },
            image: &image,
        },
    )
    .unwrap();

    let mut page_sizes = HashMap::new();
    page_sizes.insert(0, [100, 100]);
    let mut doc = LayerDoc::new();
    doc.ensure_page_loaded(0, &dir, None, None, &page_sizes)
        .unwrap_or_else(|err| panic!("could not load deferred-raster test layer: {err}"));
    doc.enable_background_saver(None);
    let doc = Arc::new(Mutex::new(doc));
    let mut layer = TypingTextOverlayLayer {
        layers_primary_dir: Some(dir.clone()),
        layer_doc: Some(Arc::clone(&doc)),
        ..Default::default()
    };

    let transform = TransformRec {
        cx: 30.0,
        cy: 40.0,
        rotation: 0.5,
        scale: 1.5,
    };
    assert_eq!(
        layer.persist_raster_transform_deferred(0, "raster", transform),
        RasterPersistDispatch::Enqueued,
        "a wired tab reports the deferred transform write as scheduled"
    );
    let handle = {
        let guard = doc
            .lock()
            .unwrap_or_else(|_| panic!("deferred-raster test document lock poisoned"));
        assert!(
            guard.page_has_pending_save(0),
            "the deferred transform must enqueue a page save before a durability barrier"
        );
        guard
            .saver_handle()
            .unwrap_or_else(|| panic!("deferred-raster test saver was not enabled"))
    };
    let failed_text_pages = handle.barrier_blocking();
    assert!(failed_text_pages.is_empty(), "deferred transform save failed");

    let after_transform = persist::load_page_rasters(&dir, None, 0)
        .unwrap_or_else(|err| panic!("could not reload deferred transform: {err}"));
    let persisted_transform = after_transform.layers[0].transform;
    assert_eq!(persisted_transform.cx, transform.cx);
    assert_eq!(persisted_transform.cy, transform.cy);
    assert_eq!(persisted_transform.rotation, transform.rotation);
    assert_eq!(persisted_transform.scale, transform.scale);

    let deform = DeformRec {
        cols: 2,
        rows: 2,
        points_px: vec![[10.0, 20.0], [30.0, 20.0], [10.0, 40.0], [30.0, 40.0]],
    };
    assert_eq!(
        layer.persist_raster_deform_deferred(0, "raster", transform, Some(deform.clone())),
        RasterPersistDispatch::Enqueued,
        "a wired tab reports the deferred deform write as scheduled"
    );
    let handle = doc
        .lock()
        .unwrap_or_else(|_| panic!("deferred-raster test document lock poisoned"))
        .saver_handle()
        .unwrap_or_else(|| panic!("deferred-raster test saver was not enabled"));
    let failed_text_pages = handle.barrier_blocking();
    assert!(failed_text_pages.is_empty(), "deferred deform save failed");

    let after_deform = persist::load_page_rasters(&dir, None, 0)
        .unwrap_or_else(|err| panic!("could not reload deferred deform: {err}"));
    let persisted_transform = after_deform.layers[0].transform;
    assert_eq!(persisted_transform.cx, transform.cx);
    assert_eq!(persisted_transform.cy, transform.cy);
    assert_eq!(persisted_transform.rotation, transform.rotation);
    assert_eq!(persisted_transform.scale, transform.scale);
    let Some(persisted_deform) = after_deform.layers[0].deform.as_ref() else {
        panic!("the barrier must persist the deferred deform mesh");
    };
    assert_eq!(persisted_deform.cols, deform.cols);
    assert_eq!(persisted_deform.rows, deform.rows);
    assert_eq!(persisted_deform.points_px, deform.points_px);

    doc.lock()
        .unwrap_or_else(|_| panic!("deferred-raster test document lock poisoned"))
        .shutdown_saver();
    if let Err(err) = std::fs::remove_dir_all(&dir) {
        panic!("could not remove deferred-raster test directory: {err}");
    }
}

// NOT unit-tested here, and why: the surrounding `drive_placement_save_debounce` needs a live
// `egui::Context` (it reads `input(|i| i.time)` and calls `request_repaint_after`), and the flush
// points that write for real (`flush_placement_save_on_page_change`,
// `flush_edit_save_on_selection_change`) need staging dirs and a running saver thread — i.e. an
// integration harness, not a unit test. The decision they all delegate to is the pure fn above, and
// the dispatch/dirty contract they share is covered by the tests above; `flush_text_layers`'s own
// per-page persistence contract is covered by the `layer_model::persist` tests.
//
// Also NOT unit-tested (needs a running GUI): that `StudioApp::start_exit_cleanup` → `on_exit` performs
// no write, and that the exit dialog does not reopen after "Не сохранять". Both live in `StudioApp`,
// which cannot be constructed without a project, an eframe context, and the loader threads.

// ===================== Centering assist geometry =====================

/// Asserts two page-px points are within a small tolerance.
fn assert_page_close(a: [f32; 2], b: [f32; 2], what: &str) {
    let eps = 1e-3;
    assert!(
        (a[0] - b[0]).abs() <= eps && (a[1] - b[1]).abs() <= eps,
        "{what}: {a:?} vs {b:?}"
    );
}

/// Looks up one corner's page-px position from a frame at a given total visual angle.
fn frame_corner_pos(
    frame: &CenteringFrame,
    angle_deg: f32,
    corner: CenteringFrameCorner,
) -> [f32; 2] {
    let all = centering_frame_corners_page_px(frame, angle_deg);
    let idx = CenteringFrameCorner::ALL
        .iter()
        .position(|c| *c == corner)
        .expect("corner is one of ALL");
    all[idx]
}

#[test]
fn centering_affine_chosen_center_maps_offset_scale_and_rotation() {
    let center = [100.0, 100.0];
    let size = [40, 20];
    // No rotation, unit scale: a +10px x offset from the image center lands +10px in page x.
    assert_page_close(
        affine_chosen_center_page_px(center, size, 1.0, 0.0, [30.0, 10.0]),
        [110.0, 100.0],
        "affine no-rotation offset",
    );
    // Scale doubles the local offset before placing it.
    assert_page_close(
        affine_chosen_center_page_px(center, size, 2.0, 0.0, [30.0, 10.0]),
        [120.0, 100.0],
        "affine scaled offset",
    );
    // 90deg (screen y-down) rotates the +x local offset into +y.
    assert_page_close(
        affine_chosen_center_page_px(center, size, 1.0, 90.0, [30.0, 10.0]),
        [100.0, 110.0],
        "affine rotated offset",
    );
    // The exact image center always maps to the placement center regardless of angle/scale.
    assert_page_close(
        affine_chosen_center_page_px(center, size, 1.7, 37.0, [20.0, 10.0]),
        center,
        "image center is placement center",
    );
}

#[test]
fn centering_chosen_center_falls_back_to_image_center_when_extras_none() {
    // A doc-materialized overlay carries all-`None` extras; Mean/Median must fall back to the plain
    // image center, so the chosen center equals the placement center (reconciliation delta zero).
    let overlay = text_runtime_from_doc_node(
        "c0",
        0,
        OverlayPlacement::at([50.0, 60.0]),
        false,
        None,
        [40, 20],
        vec![0u8; 40 * 20 * 4],
    );
    let page_size = [200, 200];
    for kind in [
        CenteringAssistCenterKind::Image,
        CenteringAssistCenterKind::Mean,
        CenteringAssistCenterKind::Median,
    ] {
        assert_page_close(
            centering_chosen_center_page_px(&overlay, kind, page_size),
            [50.0, 60.0],
            "fallback to image center",
        );
    }
}

#[test]
fn centering_chosen_center_uses_mean_when_present() {
    let mut overlay = text_runtime_from_doc_node(
        "c1",
        0,
        OverlayPlacement::at([50.0, 60.0]),
        false,
        None,
        [40, 20],
        vec![0u8; 40 * 20 * 4],
    );
    // Mean center 10px left / 10px up of the image center [20,10] -> page offset (-10, 0).
    overlay.extra.mean_center = Some([10.0, 10.0]);
    let page_size = [200, 200];
    assert_page_close(
        centering_chosen_center_page_px(&overlay, CenteringAssistCenterKind::Mean, page_size),
        [40.0, 60.0],
        "mean center used",
    );
    // Median still absent -> falls back to the image center.
    assert_page_close(
        centering_chosen_center_page_px(&overlay, CenteringAssistCenterKind::Median, page_size),
        [50.0, 60.0],
        "median falls back",
    );
}

#[test]
fn non_finite_centering_frame_is_not_persisted() {
    // `serde_json` writes a non-finite float as a bare `null` without erroring, and the next
    // `read_manifest` then fails to decode that `null` into an `f32` — which leaves the chapter's whole
    // `layers.json` unreadable AND unwritable. So a frame with any non-finite component must never
    // reach the record; the placement sync then simply writes nothing and keeps the stored frame.
    let good = CenteringFrame {
        center_page_px: [100.0, -20.5],
        half_size_page_px: [20.0, 10.25],
    }
    .to_rec()
    .expect("an all-finite frame is persisted");
    assert!((good.cx - 100.0).abs() < 1e-6 && (good.cy + 20.5).abs() < 1e-6);
    assert!((good.half_w - 20.0).abs() < 1e-6 && (good.half_h - 10.25).abs() < 1e-6);

    for bad in [
        CenteringFrame {
            center_page_px: [f32::NAN, 0.0],
            half_size_page_px: [1.0, 1.0],
        },
        CenteringFrame {
            center_page_px: [0.0, f32::INFINITY],
            half_size_page_px: [1.0, 1.0],
        },
        CenteringFrame {
            center_page_px: [0.0, 0.0],
            half_size_page_px: [f32::NEG_INFINITY, 1.0],
        },
        CenteringFrame {
            center_page_px: [0.0, 0.0],
            half_size_page_px: [1.0, f32::NAN],
        },
    ] {
        assert!(
            bad.to_rec().is_none(),
            "a non-finite component must block persistence: {bad:?}"
        );
    }
}

#[test]
fn centering_frame_corner_drag_lands_pointer_and_fixes_opposite() {
    let frame = CenteringFrame {
        center_page_px: [100.0, 100.0],
        half_size_page_px: [20.0, 10.0],
    };
    let angle = 0.0;
    let start_tl = frame_corner_pos(&frame, angle, CenteringFrameCorner::TopLeft);
    // Drag the bottom-right corner far out to [140, 130].
    let (center, half) = centering_frame_corner_drag(
        frame.center_page_px,
        frame.half_size_page_px,
        CenteringFrameCorner::BottomRight,
        [140.0, 130.0],
        angle,
        4.0,
    );
    let result = CenteringFrame {
        center_page_px: center,
        half_size_page_px: half,
    };
    assert_page_close(
        frame_corner_pos(&result, angle, CenteringFrameCorner::BottomRight),
        [140.0, 130.0],
        "dragged corner lands under pointer",
    );
    assert_page_close(
        frame_corner_pos(&result, angle, CenteringFrameCorner::TopLeft),
        start_tl,
        "opposite corner stays fixed",
    );
}

#[test]
fn centering_frame_corner_drag_fixes_opposite_when_rotated() {
    let frame = CenteringFrame {
        center_page_px: [100.0, 100.0],
        half_size_page_px: [20.0, 10.0],
    };
    let angle = 30.0;
    let start_tr = frame_corner_pos(&frame, angle, CenteringFrameCorner::TopRight);
    // Pick a pointer far from the fixed (top-right) corner and drag the bottom-left corner there.
    let (center, half) = centering_frame_corner_drag(
        frame.center_page_px,
        frame.half_size_page_px,
        CenteringFrameCorner::BottomLeft,
        [40.0, 150.0],
        angle,
        4.0,
    );
    let result = CenteringFrame {
        center_page_px: center,
        half_size_page_px: half,
    };
    assert_page_close(
        frame_corner_pos(&result, angle, CenteringFrameCorner::BottomLeft),
        [40.0, 150.0],
        "rotated dragged corner lands under pointer",
    );
    assert_page_close(
        frame_corner_pos(&result, angle, CenteringFrameCorner::TopRight),
        start_tr,
        "rotated opposite corner stays fixed",
    );
}

#[test]
fn centering_frame_corner_drag_clamps_min_and_keeps_opposite_fixed() {
    let frame = CenteringFrame {
        center_page_px: [100.0, 100.0],
        half_size_page_px: [20.0, 10.0],
    };
    let angle = 0.0;
    let start_tl = frame_corner_pos(&frame, angle, CenteringFrameCorner::TopLeft);
    // Collapse the frame by dragging BR onto TL: half-size clamps to the minimum, opposite still fixed.
    let (center, half) = centering_frame_corner_drag(
        frame.center_page_px,
        frame.half_size_page_px,
        CenteringFrameCorner::BottomRight,
        start_tl,
        angle,
        4.0,
    );
    assert!(half[0] >= 4.0 - 1e-4 && half[1] >= 4.0 - 1e-4, "half clamped to min: {half:?}");
    let result = CenteringFrame {
        center_page_px: center,
        half_size_page_px: half,
    };
    assert_page_close(
        frame_corner_pos(&result, angle, CenteringFrameCorner::TopLeft),
        start_tl,
        "opposite corner fixed even when collapsed",
    );
}

#[test]
fn centering_reconcile_converges_in_one_move_for_unreachable_frame() {
    // An affine overlay whose chosen center sits 10px right of its placement center. The frame center
    // is far off the right page edge (unreachable). The reconcile target must land the overlay at the
    // visibility boundary in ONE move, and a SECOND invocation from that fed-back state must not move
    // it again — i.e. the constrained target is a fixed point.
    let page_size = [200usize, 200usize];
    let half_extent = [20.0f32, 10.0f32]; // affine box half-size (page px)
    let chosen_offset = [10.0f32, 0.0f32]; // chosen center relative to the placement center
    let frame_center = [500.0f32, 100.0f32]; // off-page, unreachable

    // Given a placement center, derive the (chosen, page-px bounds) an affine overlay would present.
    let derive = |center: [f32; 2]| -> ([f32; 2], egui::Rect) {
        let chosen = [center[0] + chosen_offset[0], center[1] + chosen_offset[1]];
        let bounds = egui::Rect::from_min_max(
            egui::Pos2::new(center[0] - half_extent[0], center[1] - half_extent[1]),
            egui::Pos2::new(center[0] + half_extent[0], center[1] + half_extent[1]),
        );
        (chosen, bounds)
    };

    let start = [100.0f32, 100.0f32];
    let (chosen0, bounds0) = derive(start);
    let target1 = centering_reconcile_target_center(
        start, chosen0, frame_center, bounds0, false, false, page_size,
    );
    // It moved (the frame pulls it toward the page edge) and stopped at the visibility boundary: with
    // TEXT_OVERLAY_MIN_VISIBLE_FRACTION = 0.10 and a 40px-wide box, 4px must stay inside the 200px page,
    // so the box's right edge lands on x = 200 + 4 - 40 ... i.e. the box left edge sits at 196 and the
    // center at 216.
    assert!(
        (target1[0] - start[0]).abs() > CENTERING_RECONCILE_EPS_PX,
        "first reconcile must move the overlay: {target1:?}"
    );
    assert_page_close(target1, [216.0, 100.0], "converged to visibility boundary");

    // Feed the result back (the box and chosen center translate rigidly with the placement center) and
    // reconcile again with identical logical inputs: the target must be the SAME point (no movement).
    let (chosen1, bounds1) = derive(target1);
    let target2 = centering_reconcile_target_center(
        target1, chosen1, frame_center, bounds1, false, false, page_size,
    );
    assert_page_close(target2, target1, "second reconcile is a no-op (fixed point)");
    let dx = target2[0] - target1[0];
    let dy = target2[1] - target1[1];
    assert!(
        dx.hypot(dy) <= CENTERING_RECONCILE_EPS_PX,
        "no further movement within epsilon: {target2:?} vs {target1:?}"
    );
}

#[test]
fn translate_rigid_preserves_mesh_shape_and_clamps_box() {
    // A rigid translation toward an unreachable target must shift EVERY control point by the same
    // allowed delta (internal shape preserved) and stop when the control-point box reaches the page's
    // overlay bound — never squashing points independently.
    let page_size = [100usize, 100usize];
    let points = vec![[10.0f32, 10.0], [30.0, 10.0], [10.0, 40.0], [30.0, 40.0]];
    let before = points.clone();
    let mut mesh = TypingOverlayDeformMesh::new(2, 2, points, page_size)
        .expect("2x2 mesh with 4 points is valid");

    // Ask for a far-too-large +x shift; the box (x in [10, 30]) can move until its right edge hits the
    // overlay bound overlay_uv_max * 100 = 190, i.e. an allowed dx of 160. y stays put.
    let applied = mesh.translate_rigid(1000.0, 0.0, page_size);
    assert!(
        (applied[0] - 160.0).abs() <= 1e-3 && applied[1].abs() <= 1e-3,
        "allowed delta clamps the box to the page bound: {applied:?}"
    );

    // Relative offsets between every point and the first are unchanged: the mesh did not deform.
    for (idx, (after, orig)) in mesh.points_px.iter().zip(before.iter()).enumerate() {
        let expected = [orig[0] + applied[0], orig[1] + applied[1]];
        assert!(
            (after[0] - expected[0]).abs() <= 1e-3 && (after[1] - expected[1]).abs() <= 1e-3,
            "point {idx} shifted rigidly: {after:?} vs {expected:?}"
        );
    }
    // The whole box stayed within the page's overlay bounds (right edge exactly on the bound).
    let bounds = deform_mesh_bounds_px(&mesh);
    assert!(bounds.right() <= 190.0 + 1e-3, "box right within bound: {}", bounds.right());
}

#[test]
fn push_rotation_handle_clear_moves_past_obstacles_on_ray() {
    let corner = Pos2::new(100.0, 100.0);
    let handle = Pos2::new(124.0, 100.0); // outward dir = +x
    let clearance = 20.0;

    // No obstacles / far obstacles: untouched.
    assert_eq!(push_rotation_handle_clear(corner, handle, &[], clearance), handle);
    let far = [Pos2::new(0.0, 0.0)];
    assert_eq!(push_rotation_handle_clear(corner, handle, &far, clearance), handle);

    // An obstacle sitting exactly on the handle pushes it forward until `clearance` away.
    let on_top = [handle];
    let cleared = push_rotation_handle_clear(corner, handle, &on_top, clearance);
    assert!(
        (cleared.distance(handle) - clearance).abs() <= 1e-3 && cleared.x > handle.x,
        "pushed forward to exactly the clearance: {cleared:?}"
    );

    // Two obstacles ahead ON the ray with overlapping clearance zones: lands past BOTH.
    let chain = [Pos2::new(130.0, 100.0), Pos2::new(160.0, 100.0)];
    let cleared = push_rotation_handle_clear(corner, handle, &chain, clearance);
    for obstacle in &chain {
        assert!(
            cleared.distance(*obstacle) >= clearance - 1e-3,
            "clear of every obstacle: {cleared:?} vs {obstacle:?}"
        );
    }
    assert!((cleared.y - 100.0).abs() <= 1e-3, "stays on the outward ray: {cleared:?}");
}

#[test]
fn centering_centers_survive_the_render_round_trip_through_the_doc() {
    // LIVE BUG (variant B fix): a render applied its mean/median centers to the overlay runtime and
    // then routed the fresh pixels to the doc; `route_to_doc` re-projects on the SAME call stack, and
    // the projection used to reset `extra`, wiping the centers the render had just produced. With the
    // centers stored on the doc node, the projection restores them instead — so all three
    // `CenteringAssistCenterKind` variants stop collapsing onto the plain image center.
    use ms_models::layer_model::layer_doc::LayerDoc;
    use ms_models::layer_model::persist;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    let dir = std::env::temp_dir().join(format!("typ_centers_rt_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let img = ColorImage::filled([4, 3], Color32::GREEN);
    let file = persist::write_text_image(&dir, 0, "ta", &img).unwrap();
    persist::write_page_text_payload(
        &dir,
        None,
        0,
        &[persist::TextPayloadOut {
            uid: "ta".into(),
            name: "ta".into(),
            z: 1,
            layer_idx: 0,
            pinned: false,
            visible: true,
            opacity: 1.0,
            group_uid: None,
            pinned_by_group: false,
            payload_uid: "ta".into(),
            render_data: json!({ "text": "ta" }),
            is_image: false,
            transform: ms_models::layer_model::manifest::TransformRec {
                cx: 10.0,
                cy: 20.0,
                rotation: 0.0,
                scale: 1.0,
            },
            deform: None,
            rendered_file: Some(file),
            mask_clip: None,
            // Schema v4: disk DOES carry the centering-assist state now, so the projection below is
            // also the close/reopen assertion.
            text_centers: Some(ms_models::layer_model::manifest::TextCentersRec {
                mean: Some([0.5, 0.25]),
                median: Some([0.75, 0.125]),
            }),
            centering_frame: Some(ms_models::layer_model::manifest::CenteringFrameRec {
                cx: 10.0,
                cy: 20.0,
                half_w: 15.0,
                half_h: 12.0,
            }),
        }],
    )
    .unwrap();

    let mut doc = LayerDoc::new();
    let mut page_sizes: HashMap<usize, [usize; 2]> = HashMap::new();
    page_sizes.insert(0, [100, 100]);
    doc.ensure_page_loaded(0, &dir, None, None, &page_sizes).unwrap();

    let mut layer = TypingTextOverlayLayer::default();
    layer.sync_from_doc(0, &doc);
    assert_eq!(layer.overlays.len(), 1, "the doc text node projected");
    // CLOSE/REOPEN: a fresh layer projecting a disk-loaded node recovers BOTH persisted values.
    // (Before schema v4 this asserted `mean_center == None` — the value was deliberately transient.)
    assert_eq!(
        layer.overlays[0].extra.mean_center,
        Some([0.5, 0.25]),
        "the persisted mean center is restored on reopen"
    );
    assert_eq!(
        layer.overlays[0].extra.median_center,
        Some([0.75, 0.125]),
        "the persisted median center is restored on reopen"
    );
    assert_eq!(
        layer.overlays[0].centering_frame,
        Some(CenteringFrame {
            center_page_px: [10.0, 20.0],
            half_size_page_px: [15.0, 12.0],
        }),
        "the persisted guide frame is restored on reopen"
    );

    layer.layer_doc = Some(Arc::new(Mutex::new(doc)));

    // Exactly what `apply_edit_overlay_render_result` does: apply the render's centers to the
    // runtime, then push the same pixels AND centers into the doc (which re-projects inline).
    let rendered_centers = RenderedTextExtraInfo {
        mean_center: Some([1.5, 2.5]),
        median_center: Some([3.5, 4.5]),
    };
    layer.overlays[0].extra = rendered_centers.clone();
    let routed = layer.route_to_doc(0, {
        let centers = rendered_centers.clone();
        move |doc| {
            doc.set_text_render(
                0,
                "ta",
                json!({ "text": "ta-rerendered" }),
                ColorImage::filled([4, 3], Color32::RED),
                centers,
            );
        }
    });
    assert!(routed, "the doc handled the render write");

    assert_eq!(
        layer.overlays[0].extra, rendered_centers,
        "the projection must restore the render's centers, not wipe them"
    );

    // A later projection with no intervening render keeps them too (generation unchanged).
    let doc_handle = layer.layer_doc.clone().expect("doc wired");
    {
        let guard = doc_handle.lock().expect("doc lock");
        layer.sync_from_doc(0, &guard);
    }
    assert_eq!(
        layer.overlays[0].extra, rendered_centers,
        "a plain re-projection does not disturb the centers"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn centering_frame_written_by_the_placement_sync_survives_a_reload() {
    // The WRITE leg of the frame's ownership contract: the runtime is the live owner, the placement
    // sync (`sync_overlay_state_into_doc`) is the ONE place it reaches the doc node, and the doc flush
    // puts it on disk. A frame edit that moves no layer must still come back after a reopen.
    use ms_models::layer_model::layer_doc::LayerDoc;
    use ms_models::layer_model::persist;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    let dir = std::env::temp_dir().join(format!("typ_frame_write_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let img = ColorImage::filled([4, 3], Color32::GREEN);
    let file = persist::write_text_image(&dir, 0, "tf", &img).unwrap();
    persist::write_page_text_payload(
        &dir,
        None,
        0,
        &[persist::TextPayloadOut {
            uid: "tf".into(),
            name: "tf".into(),
            z: 1,
            layer_idx: 0,
            pinned: false,
            visible: true,
            opacity: 1.0,
            group_uid: None,
            pinned_by_group: false,
            payload_uid: "tf".into(),
            render_data: json!({ "text": "tf" }),
            is_image: false,
            transform: ms_models::layer_model::manifest::TransformRec {
                cx: 10.0,
                cy: 20.0,
                rotation: 0.0,
                scale: 1.0,
            },
            deform: None,
            rendered_file: Some(file),
            mask_clip: None,
            text_centers: None,
            centering_frame: None,
        }],
    )
    .unwrap();

    let mut doc = LayerDoc::new();
    let mut page_sizes: HashMap<usize, [usize; 2]> = HashMap::new();
    page_sizes.insert(0, [100, 100]);
    doc.ensure_page_loaded(0, &dir, None, None, &page_sizes).unwrap();

    let mut layer = TypingTextOverlayLayer::default();
    layer.sync_from_doc(0, &doc);
    assert_eq!(layer.overlays.len(), 1);
    assert_eq!(
        layer.overlays[0].centering_frame, None,
        "nothing on disk yet"
    );
    layer.layer_doc = Some(Arc::new(Mutex::new(doc)));

    // A corner-resize-shaped edit: only the frame changes, the layer does not move.
    layer.overlays[0].centering_frame = Some(CenteringFrame {
        center_page_px: [10.0, 20.0],
        half_size_page_px: [33.0, 44.0],
    });
    let pages = layer.sync_overlay_state_into_doc();
    assert!(pages.contains(&0), "page 0 carries text");

    let doc_handle = layer.layer_doc.clone().expect("doc wired");
    {
        let mut guard = doc_handle.lock().expect("doc lock");
        guard.flush_page(0, &dir, None).unwrap();
    }

    // Reopen: a brand-new doc + layer must recover the frame.
    let mut doc2 = LayerDoc::new();
    doc2.ensure_page_loaded(0, &dir, None, None, &page_sizes).unwrap();
    let mut layer2 = TypingTextOverlayLayer::default();
    layer2.sync_from_doc(0, &doc2);
    assert_eq!(
        layer2.overlays[0].centering_frame,
        Some(CenteringFrame {
            center_page_px: [10.0, 20.0],
            half_size_page_px: [33.0, 44.0],
        }),
        "the frame written by the placement sync survives a reopen"
    );

    // A LIVE runtime frame is never clobbered by the doc copy: a drag in progress must win.
    layer2.overlays[0].centering_frame = Some(CenteringFrame {
        center_page_px: [10.0, 20.0],
        half_size_page_px: [1.0, 2.0],
    });
    layer2.sync_from_doc(0, &doc2);
    assert_eq!(
        layer2.overlays[0].centering_frame.map(|f| f.half_size_page_px),
        Some([1.0, 2.0]),
        "the doc only SEEDS a frameless runtime, it never overwrites a live frame"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sticky_centers_bit_tracks_the_overlay_and_reaches_the_edit_panel_payload() {
    // D6 "sticky centers": a layer that ALREADY has renderer-measured centers must keep requesting
    // them on every later render, even with the assist off, or an assist-off edit would store
    // all-`None` and ERASE the persisted value. The render dispatch sites are one `||` over this
    // predicate; what is testable without a GUI context is the predicate and the panel mirror that
    // carries it to the (panel-owned) edit dispatch.
    let mut overlay = text_runtime_from_doc_node(
        "s1",
        0,
        OverlayPlacement::at([50.0, 60.0]),
        false,
        None,
        [40, 20],
        vec![0u8; 40 * 20 * 4],
    );
    assert!(
        !overlay.has_centering_centers(),
        "a layer the assist never touched is not sticky (keeps the no-compute fast path)"
    );

    overlay.extra.median_center = Some([1.0, 2.0]);
    assert!(
        overlay.has_centering_centers(),
        "ONE measured center is enough to make the layer sticky"
    );
    overlay.extra.median_center = None;
    overlay.extra.mean_center = Some([3.0, 4.0]);
    assert!(overlay.has_centering_centers(), "either center counts");

    // The bit must reach the edit-panel payload, which is how the panel-owned edit dispatch (which
    // cannot see the runtimes) learns that its target already has stored centers.
    let mut layer = TypingTextOverlayLayer::default();
    layer.overlays.push(overlay);
    layer.selected_overlay_idx = Some(0);
    let selected = layer
        .selected_item_for_edit(0)
        .expect("the selected overlay produces an edit payload");
    assert!(
        selected.has_centering_centers,
        "the sticky bit is mirrored onto the edit-panel payload"
    );

    layer.overlays[0].extra = RenderedTextExtraInfo::default();
    let selected = layer
        .selected_item_for_edit(0)
        .expect("still selected");
    assert!(
        !selected.has_centering_centers,
        "clearing the centers clears the mirrored bit"
    );
}

// ---------------------------------------------------------------------------
// text_params schema-1 -> schema-2 conversion (phase 3 of
// `dev-docs/font_identity_postscript_plan.md`).
// ---------------------------------------------------------------------------

/// A stub of the panel's legacy resolver: the installed font is `Real-Regular`, whose
/// legacy forms are the family `Real Family`, the label/stem `real` and the file
/// `/fonts/real.ttf`. Everything else is "not installed".
fn stub_legacy_resolver(path: Option<&str>, name: Option<&str>) -> Option<String> {
    if path.is_some_and(|path| path == "/fonts/real.ttf") {
        return Some("Real-Regular".to_string());
    }
    match name.map(str::trim) {
        Some("Real-Regular" | "Real Family" | "real") => Some("Real-Regular".to_string()),
        _ => None,
    }
}

/// A stub of the panel's legacy resolver for the replaced-file scenario: the file
/// `/fonts/dialogue.ttf` now holds a DIFFERENT font, whose identity is `NewDisplay`, while
/// the name the layer remembers (`OldDialogue`) is installed nowhere. It answers a path and
/// a name independently, which is all the conversion ever asks of it — it offers the two
/// separately precisely so a path can never decide the outcome (safety rule D).
fn stub_replaced_file_resolver(path: Option<&str>, name: Option<&str>) -> Option<String> {
    if path.is_some_and(|path| path == "/fonts/dialogue.ttf") {
        return Some("NewDisplay".to_string());
    }
    match name.map(str::trim) {
        Some("NewDisplay") => Some("NewDisplay".to_string()),
        _ => None,
    }
}

/// Runs the conversion with the default stub resolver.
fn upgrade(text_params: Value) -> TextParamsUpgrade {
    upgrade_with(text_params, &stub_legacy_resolver)
}

/// Runs the conversion with an explicit resolver stub.
fn upgrade_with(text_params: Value, resolve: LegacyFontIdentityResolver<'_>) -> TextParamsUpgrade {
    upgrade_text_params_to_v2(text_params.as_object().expect("object literal"), resolve)
}

fn converted_params(text_params: Value) -> serde_json::Map<String, Value> {
    match upgrade(text_params) {
        TextParamsUpgrade::Converted(value) => {
            value.as_object().cloned().expect("converted object")
        }
        other => panic!("expected a conversion, got {other:?}"),
    }
}

/// Every historical way of naming a font converts to the one identity key.
#[test]
fn conversion_resolves_every_legacy_font_form_to_the_identity() {
    for legacy in [
        json!({ "text": "x", "font_original_name": "Real Family" }),
        json!({ "text": "x", "font_label": "real" }),
        json!({ "text": "x", "font_family": "Real Family" }),
        json!({ "text": "x", "font": "real" }),
        // Path only: resolved by the path's file STEM, which is the last NAME candidate of
        // the historical chain. The path itself is never handed to the resolver — see
        // `conversion_never_takes_a_path_match_as_proof_of_identity`.
        json!({ "text": "x", "font_path": "/fonts/real.ttf" }),
    ] {
        let params = converted_params(legacy.clone());
        assert_eq!(
            params.get("font").and_then(Value::as_str),
            Some("Real-Regular"),
            "legacy form {legacy} must convert to the identity"
        );
        assert_eq!(params.get("schema").and_then(Value::as_u64), Some(2));
        for legacy_key in ["font_path", "font_label", "font_original_name", "font_family"] {
            assert!(
                !params.contains_key(legacy_key),
                "'{legacy_key}' must be gone once the identity is known"
            );
        }
    }
}

/// NON-NEGOTIABLE SAFETY RULE: an unresolvable font (not installed) must leave the
/// payload completely untouched — its legacy keys are the only surviving record of
/// which font the text was set in.
#[test]
fn conversion_keeps_the_legacy_keys_when_the_font_is_not_installed() {
    let legacy = json!({
        "text": "x",
        "font_label": "ghost",
        "font_path": "/fonts/ghost.ttf",
        "font_original_name": "Ghost Family",
    });
    match upgrade(legacy.clone()) {
        TextParamsUpgrade::UnresolvedFont { legacy_name } => {
            assert_eq!(legacy_name.as_deref(), Some("Ghost Family"));
        }
        other => panic!("an uninstalled font must not be converted, got {other:?}"),
    }
    // And the payload it was handed is unchanged (the function takes it by reference and
    // returns nothing to store).
    assert_eq!(
        legacy.get("font_path").and_then(Value::as_str),
        Some("/fonts/ghost.ttf")
    );
}

/// The dead keys are dropped, and the ancient `"smart"` wrap token is resolved through
/// `aggressive_word_breaks` BEFORE that key is dropped, so nothing is lost.
#[test]
fn conversion_drops_dead_keys_after_using_them() {
    let params = converted_params(json!({
        "text": "x",
        "font_label": "real",
        "strict_shape_fit": true,
        "aggressive_word_breaks": false,
        "text_wrap_mode": "smart",
    }));
    assert!(!params.contains_key("strict_shape_fit"));
    assert!(!params.contains_key("aggressive_word_breaks"));
    assert_eq!(
        params.get("text_wrap_mode").and_then(Value::as_str),
        Some("minimal"),
        "`smart` + aggressive_word_breaks=false has always meant `minimal`"
    );
}

/// Conversion is MEANING-preserving: the legacy px/percent pairs fold into their token
/// key, and every field whose schema-1 absent-meaning differs from the frozen schema-2
/// default is materialized, so an old payload renders identically after conversion.
#[test]
fn conversion_preserves_what_a_schema_one_payload_rendered_as() {
    let legacy = json!({
        "text": "x",
        "font_label": "real",
        "line_spacing_px": 7.0,
        "line_spacing_percent": 0.0,
        "kerning_percent": 12.0,
    });
    let before = text_render_params_from_render_data(&json!({ "text_params": legacy.clone() }))
        .expect("legacy params");
    let converted = converted_params(legacy);
    let after = text_render_params_from_render_data(&json!({ "text_params": converted }))
        .expect("converted params");
    assert_eq!(before.line_spacing_px, after.line_spacing_px);
    assert_eq!(before.line_spacing_percent, after.line_spacing_percent);
    assert_eq!(before.kerning_percent, after.kerning_percent);
    assert_eq!(before.trim_extra_spaces, after.trim_extra_spaces);
    assert_eq!(before.hanging_punctuation, after.hanging_punctuation);
    assert_eq!(
        before.replace_ellipsis_with_dots,
        after.replace_ellipsis_with_dots
    );
    assert_eq!(before.text_shape, after.text_shape);
    assert_eq!(
        before.line_placement_reference,
        after.line_placement_reference
    );
    assert_eq!(before.width_px, after.width_px);
}

/// The PURE-function half of the no-op guarantee: the conversion reports `AlreadyCurrent`
/// and neither the load-time normalizer nor the writer changes one byte of an already
/// schema-2 `text_params` object.
///
/// This says nothing about documents — it loads and saves nothing. The DOCUMENT-level
/// guarantee (plan risk 1) is
/// `loading_and_re_saving_an_already_schema_two_project_is_a_byte_level_no_op`.
#[test]
fn re_normalizing_and_re_writing_an_already_converted_payload_changes_no_byte() {
    let stored = converted_params(json!({
        "text": "Привет",
        "font_label": "real",
        "width_px": 480,
        "font_size_px": 33.0,
        "uppercase_text": true,
    }));
    assert_eq!(
        upgrade(Value::Object(stored.clone())),
        TextParamsUpgrade::AlreadyCurrent,
        "a converted payload must never be converted again"
    );
    let normalized = normalize_text_params_object(&stored, 512);
    let rewritten =
        crate::panel::text_params_schema::write_text_params(stored.clone());
    let original_bytes = serde_json::to_string(&Value::Object(stored)).expect("serialize");
    assert_eq!(
        serde_json::to_string(&normalized).ok().as_deref(),
        Some(original_bytes.as_str()),
        "loading must not rewrite an already-current payload"
    );
    assert_eq!(
        serde_json::to_string(&rewritten).ok().as_deref(),
        Some(original_bytes.as_str()),
        "saving must not rewrite an already-current payload"
    );
}

/// Skipping defaults must actually SHRINK the payload — the whole point of the schema.
/// Measured against the full schema-1 shape the panel used to write.
#[test]
fn conversion_shrinks_a_real_profile_payload() {
    let legacy_size = serde_json::to_string(&legacy_profile_fixture())
        .expect("serialize")
        .len();
    let converted = converted_params(legacy_profile_fixture());
    let converted_size = serde_json::to_string(&Value::Object(converted))
        .expect("serialize")
        .len();
    assert!(
        converted_size * 3 < legacy_size,
        "schema 2 must be far smaller: {converted_size} vs {legacy_size} bytes"
    );
}

/// A realistic schema-1 `text_params` blob (an all-defaults profile as the panel wrote
/// them before schema 2), used for the size measurement above.
fn legacy_profile_fixture() -> Value {
    json!({
        "align": "center",
        "allow_moderate_trees": false,
        "drawn_lines_layout": {
            "color_tolerance": 16,
            "continuation_alpha": 64,
            "letter_spacing_mul": 1.0,
            "letter_spacing_px": 0.0,
            "normal_offset_px": 0.0,
            "start_alpha": 192,
            "static_rotation_rad": 0.0,
            "use_tangent_rotation": true
        },
        "enable_inline_style_tags": false,
        "font_label": "real",
        "font_path": "/fonts/real.ttf",
        "font_original_name": "Real Family",
        "font_size_px": 24.0,
        "force_bold": false,
        "force_italic": false,
        "formula_layout": {
            "letter_spacing_mul": 1.0,
            "letter_spacing_px": 0.0,
            "normal_offset_px": 0.0,
            "offset_x_px": 0.0,
            "offset_y_px": 0.0,
            "rotation_expr": "0",
            "scale_x": 1.0,
            "scale_y": 1.0,
            "t_end": 1.0,
            "t_start": 0.0,
            "use_tangent_rotation": false,
            "vars": [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            "x_expr": "t * w",
            "y_expr": "0"
        },
        "glyph_height": "100.00%",
        "glyph_width": "100.00%",
        "hanging_punctuation": true,
        "kerning": "0.00%",
        "kerning_mode": "auto",
        "line_spacing": "0.00%",
        "new_line_after_sentence": false,
        "selected_face_index": 0,
        "shape_layout": {
            "amplitude_px": 80.0,
            "frequency": 1.0,
            "height_px": 80.0,
            "kind": "arc",
            "length_px": 320.0,
            "orientation": "horizontal",
            "width_px": 320.0
        },
        "shape_min_width_percent": 50.0,
        "shape_variant": 5,
        "text": "Текст будет выглядеть так",
        "text_color": [0, 0, 0, 255],
        "text_layout_mode": "normal",
        "text_line_mode": "horizontal",
        "text_shape": "free",
        "text_wrap_mode": "aggressive",
        "trim_extra_spaces": true,
        "uppercase_text": false,
        "vector_lines_layout": {
            "height_px": 1,
            "letter_spacing_mul": 1.0,
            "letter_spacing_px": 0.0,
            "lines": [],
            "normal_offset_px": 0.0,
            "static_rotation_rad": 0.0,
            "use_tangent_rotation": true,
            "width_px": 1
        },
        "vertical_line_direction": "right_to_left",
        "width_px": 300
    })
}


// ---------------------------------------------------------------------------
// Adversarial-review findings on phase 3 (see
// `dev-docs/font_identity_postscript_plan.md`). Each test below reproduces one
// reported defect and fails on the code as it was reported.
// ---------------------------------------------------------------------------

/// FINDING 1 (data loss). `normalize_text_params_object` rebuilds `text_params` from a
/// WHITELIST, so any stored key missing from both halves of it (the `json!` literal and
/// the verbatim pass-through list) is destroyed on load. Four live, panel-read parameters
/// were missing — and since the schema-1 -> schema-2 conversion runs on the normalizer's
/// OUTPUT, the loss became permanent the moment the converted payload was written back.
///
/// This is the scenario from the review: an old overlay with a rotated block, a 40 %
/// line placement bound to the line box and anti-aliasing switched off.
#[test]
fn normalization_keeps_rotation_line_placement_and_anti_aliasing() {
    let legacy = json!({
        "text": "x",
        "font_label": "real",
        "global_rotation_deg": 25.0,
        "line_placement_percent": 40.0,
        "line_placement_reference": "line_box",
        "anti_aliasing": "none",
    });
    let normalized = normalize_text_params_object(legacy.as_object().expect("object"), 512);
    let params = normalized.as_object().expect("normalized object");
    assert_eq!(
        params.get("global_rotation_deg").and_then(value_as_f32),
        Some(25.0),
        "a rotated text block must not silently unrotate on load"
    );
    assert_eq!(
        params.get("line_placement_percent").and_then(value_as_f32),
        Some(40.0)
    );
    assert_eq!(
        params.get("line_placement_reference").and_then(Value::as_str),
        Some("line_box")
    );
    assert_eq!(
        params.get("anti_aliasing").and_then(Value::as_str),
        Some("none")
    );

    // And the conversion that follows on the SAME object keeps them, so the value written
    // back is the stored one and not a default.
    let converted = converted_params(normalized);
    let after = text_render_params_from_render_data(&json!({ "text_params": converted }))
        .expect("converted params");
    assert_eq!(after.global_rotation_deg, 25.0);
    assert_eq!(after.line_placement_percent, 40.0);
    assert_eq!(
        after.line_placement_reference,
        crate::render_next::types::LinePlacementReference::LineBox
    );
    assert_eq!(after.anti_aliasing, AntiAliasingMode::None);
}

/// FINDING 1, generalized: the normalizer's whitelist must cover the WHOLE schema-2 key
/// set. A key that exists in the frozen default set but in neither half of the whitelist
/// is a stored value with no way home.
#[test]
fn normalization_preserves_every_schema_two_key() {
    use crate::panel::text_params_schema;

    // A schema-1 payload carrying every key schema 2 knows about (values are irrelevant
    // here — presence after normalization is what is at stake).
    let mut legacy = text_params_schema::frozen_v2_defaults().clone();
    legacy.insert("font_label".to_string(), json!("real"));
    let normalized = normalize_text_params_object(&legacy, 512);
    let params = normalized.as_object().expect("normalized object");
    let missing: Vec<&str> = text_params_schema::frozen_v2_defaults()
        .keys()
        .map(String::as_str)
        .filter(|key| !params.contains_key(*key))
        .collect();
    assert!(
        missing.is_empty(),
        "these stored parameters are destroyed by the load-time normalization: {missing:?}"
    );
}

/// FINDING 2 (data loss). The conversion resolves by NAME only. A stored `font_path` whose
/// file has since been REPLACED by another font must not be taken as proof of identity:
/// converting on that evidence would write the new font's identity into `font` and delete
/// every legacy key, destroying the only record of the font the text was really set in.
#[test]
fn conversion_never_takes_a_path_match_as_proof_of_identity() {
    let legacy = json!({
        "text": "x",
        "font_path": "/fonts/dialogue.ttf",
        "font_original_name": "OldDialogue",
    });
    match upgrade_with(legacy.clone(), &stub_replaced_file_resolver) {
        TextParamsUpgrade::PathOnlyFont {
            legacy_name,
            path_identity,
        } => {
            assert_eq!(legacy_name.as_deref(), Some("OldDialogue"));
            assert_eq!(
                path_identity, "NewDisplay",
                "the report names the font that now occupies the path"
            );
        }
        other => panic!("a path-only match must NOT be converted, got {other:?}"),
    }
    // The payload it was handed is untouched: the legacy keys survive verbatim.
    assert_eq!(
        legacy.get("font_original_name").and_then(Value::as_str),
        Some("OldDialogue")
    );
    assert_eq!(
        legacy.get("font_path").and_then(Value::as_str),
        Some("/fonts/dialogue.ttf")
    );
}

/// FINDING 2, at the layer level: the per-frame pass leaves such an overlay's stored
/// payload alone, records it as needing attention, and owes no write.
#[test]
fn the_conversion_pass_leaves_a_path_only_match_verbatim() {
    let stored = json!({
        "text_params": {
            "text": "x",
            "font_path": "/fonts/dialogue.ttf",
            "font_original_name": "OldDialogue",
        }
    });
    let mut layer = TypingTextOverlayLayer::default();
    layer.overlays.push(text_runtime_from_doc_node(
        "ov",
        0,
        OverlayPlacement::at([10.0, 20.0]),
        false,
        Some(stored.clone()),
        [4, 3],
        vec![0u8; 4 * 3 * 4],
    ));
    layer.convert_legacy_text_params_to_v2(&stub_replaced_file_resolver);
    assert_eq!(
        layer.overlays[0].render_data_json.as_ref(),
        Some(&stored),
        "the stored payload keeps its legacy keys byte for byte"
    );
    assert!(
        layer.legacy_text_params_unresolved.contains("ov"),
        "the layer is flagged so the report is not repeated every frame"
    );
    assert!(
        !layer.placement_save_dirty,
        "nothing was converted, so nothing is owed a write"
    );
}

/// FINDING 3. The legacy name chain is a list of CANDIDATES: stopping at the first
/// non-empty entry stranded a document whose family name is obsolete but whose label is
/// still installed, leaving it schema-1 forever.
#[test]
fn conversion_walks_the_whole_legacy_name_chain() {
    let params = converted_params(json!({
        "text": "x",
        // Not installed — the historical FIRST link of the chain.
        "font_original_name": "Obsolete Family Name",
        // Installed — the second link must still be tried.
        "font_label": "real",
    }));
    assert_eq!(
        params.get("font").and_then(Value::as_str),
        Some("Real-Regular"),
        "an unresolvable first candidate must not abort the chain"
    );
    for legacy_key in ["font_path", "font_label", "font_original_name", "font_family"] {
        assert!(!params.contains_key(legacy_key));
    }
}

/// FINDING 5 (silent geometry change). The conversion folds the legacy `*_px`/`*_percent`
/// pairs into their token key and then DROPS the pair, so the token is the only surviving
/// copy: rounding it to two decimals changes the layout irreversibly.
#[test]
fn conversion_does_not_round_away_stored_geometry() {
    let legacy = json!({
        "text": "x",
        "font_label": "real",
        "line_spacing_px": 1.2345_f64,
        "kerning_percent": 0.006_f64,
        "glyph_height_percent": 100.125_f64,
    });
    let before = text_render_params_from_render_data(&json!({ "text_params": legacy.clone() }))
        .expect("legacy params");
    let converted = converted_params(legacy);
    let after = text_render_params_from_render_data(&json!({ "text_params": converted.clone() }))
        .expect("converted params");
    assert_eq!(
        before.line_spacing_px, after.line_spacing_px,
        "stored px line spacing must survive the fold exactly"
    );
    assert_eq!(before.kerning_percent, after.kerning_percent);
    assert_eq!(before.glyph_height_percent, after.glyph_height_percent);
    // The canonical two-decimal spelling is kept wherever it is exact, so payloads that
    // need no extra precision stay comparable to the frozen schema defaults.
    let all_defaults = converted_params(json!({
        "text": "x",
        "font_label": "real",
        "line_spacing_percent": 50.0,
    }));
    assert_eq!(
        all_defaults.get("line_spacing").and_then(Value::as_str),
        Some("50.00%")
    );
}

/// FINDING 6. The honest form of the byte-level no-op guarantee (plan risk 1): a project
/// already written in schema 2 is loaded from `layers.json` through the real reader,
/// projected into the tab, offered to the conversion pass, and flushed back through the
/// real writer — and the file must come out byte for byte identical.
///
/// The previous test only compared the output of two pure functions on an in-memory map:
/// it never touched a document, so it could not observe the reader, the writer, key
/// order, float spelling, or the outer `render_data` shape (`schema_version` / an empty
/// `effects` array) at all.
#[test]
fn loading_and_re_saving_an_already_schema_two_project_is_a_byte_level_no_op() {
    use ms_models::layer_model::layer_doc::LayerDoc;
    use ms_models::layer_model::persist;
    use crate::panel::text_params_schema;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    let dir = std::env::temp_dir().join(format!("typ_v2_noop_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Exactly what the panel writes today: schema-2 `text_params` (defaults skipped) and
    // an outer object with no `effects` key, since the effect list is empty.
    let mut params = text_params_schema::frozen_v2_defaults().clone();
    params.insert("font".to_string(), json!("Real-Regular"));
    params.insert("text".to_string(), json!("Привет"));
    params.insert("font_size_px".to_string(), json!(33.5));
    params.insert("uppercase_text".to_string(), json!(true));
    let render_data = json!({ "text_params": text_params_schema::write_text_params(params) });

    let img = ColorImage::filled([4, 3], Color32::GREEN);
    let file = persist::write_text_image(&dir, 0, "ta", &img).unwrap();
    let payload = persist::TextPayloadOut {
        uid: "ta".into(),
        name: "ta".into(),
        z: 1,
        layer_idx: 0,
        pinned: true,
        visible: true,
        opacity: 1.0,
        group_uid: None,
        pinned_by_group: false,
        payload_uid: "ta".into(),
        render_data: render_data.clone(),
        is_image: false,
        transform: ms_models::layer_model::manifest::TransformRec {
            cx: 10.0,
            cy: 20.0,
            rotation: 0.25,
            scale: 1.0,
        },
        deform: None,
        rendered_file: Some(file),
        mask_clip: None,
        text_centers: None,
        centering_frame: None,
    };
    persist::write_page_text_payload(&dir, None, 0, &[payload]).unwrap();
    let before = std::fs::read(dir.join("layers.json")).expect("layers.json written");

    // LOAD, exactly as the app does: doc read -> tab projection.
    let mut page_sizes: HashMap<usize, [usize; 2]> = HashMap::new();
    page_sizes.insert(0, [100, 100]);
    let mut doc = LayerDoc::new();
    doc.ensure_page_loaded(0, &dir, None, None, &page_sizes)
        .unwrap();
    let doc = Arc::new(Mutex::new(doc));
    let mut layer = TypingTextOverlayLayer::default();
    layer.set_layer_doc(Arc::clone(&doc));
    {
        let guard = doc.lock().unwrap();
        layer.sync_from_doc(0, &guard);
    }
    assert_eq!(layer.overlays.len(), 1, "the text node is projected");
    assert_eq!(
        layer.overlays[0].render_data_json.as_ref(),
        Some(&render_data),
        "the stored payload reaches the runtime verbatim"
    );

    // The per-frame conversion pass must recognize it as current and owe no write.
    layer.convert_legacy_text_params_to_v2(&stub_legacy_resolver);
    assert!(
        !layer.placement_save_dirty,
        "opening an already-converted project must not schedule a save"
    );

    // SAVE through the real writer.
    doc.lock().unwrap().flush_page_text(0, &dir, None).unwrap();
    let after = std::fs::read(dir.join("layers.json")).expect("layers.json re-written");
    assert_eq!(
        String::from_utf8_lossy(&after),
        String::from_utf8_lossy(&before),
        "loading and re-saving an already-schema-2 project must not change one byte"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// FINDING 7. `route_to_doc` marked the document changed and reported success even when
/// its closure did nothing, so a conversion targeting a uid that is not on the doc page
/// bumped the doc version and left the layer owing a write with nothing to write.
#[test]
fn a_doc_edit_that_changes_nothing_marks_nothing() {
    use ms_models::layer_model::layer_doc::{DecodedPagePayload, LayerDoc};
    use std::sync::{Arc, Mutex};

    let doc = Arc::new(Mutex::new(LayerDoc::new()));
    // Page 0 is resident but EMPTY: the runtime overlay below has no node in the doc.
    doc.lock().unwrap().insert_decoded_page(
        0,
        DecodedPagePayload {
            nodes: Vec::new(),
            groups: Vec::new(),
        },
    );
    let mut layer = TypingTextOverlayLayer::default();
    layer.set_layer_doc(Arc::clone(&doc));

    let version_before = doc.lock().unwrap().version();
    assert!(
        !layer.route_to_doc_reporting(0, |_doc| false),
        "an edit that reports no change is not a doc write"
    );
    assert_eq!(
        doc.lock().unwrap().version(),
        version_before,
        "a no-op edit must not bump the document version"
    );

    // The real path: a resident-but-nodeless page cannot receive the converted payload.
    layer.overlays.push(text_runtime_from_doc_node(
        "ghost",
        0,
        OverlayPlacement::at([10.0, 20.0]),
        false,
        Some(json!({ "text_params": { "text": "x", "font_label": "real" } })),
        [4, 3],
        vec![0u8; 4 * 3 * 4],
    ));
    layer.convert_legacy_text_params_to_v2(&stub_legacy_resolver);
    assert_eq!(
        layer.overlays[0]
            .render_data_json
            .as_ref()
            .and_then(|rd| rd.get("text_params"))
            .and_then(|p| p.get("schema")),
        Some(&json!(2)),
        "the runtime is still converted in memory"
    );
    assert_eq!(
        doc.lock().unwrap().version(),
        version_before,
        "but a payload no doc node accepted changes nothing in the document"
    );
    assert!(
        !layer.placement_save_dirty,
        "and therefore owes no write"
    );
}

// ---------------------------------------------------------------------------
// Layer move primitive (`tab/move_layer.rs` + its pure math in `mesh_geometry.rs`).
// ---------------------------------------------------------------------------

#[test]
fn move_from_base_is_idempotent_at_page_edge() {
    // Applying the SAME total delta to the SAME base twice must produce identical geometry, even
    // when the delta is far past the page bound. This is what makes a held arrow (and a pointer
    // parked at the edge) safe: the old `mesh.translate` clamped per point and squashed the mesh a
    // little more on every application.
    let page_size = [100usize, 100usize];
    let base = TypingOverlayDeformMesh::new(
        2,
        2,
        vec![[10.0f32, 10.0], [30.0, 10.0], [10.0, 40.0], [30.0, 40.0]],
        page_size,
    )
    .expect("2x2 mesh with 4 points is valid");

    let (first, applied_first) = moved_mesh_from_base(&base, [1000.0, 1000.0], page_size, false);
    let (second, applied_second) = moved_mesh_from_base(&base, [1000.0, 1000.0], page_size, false);
    assert_eq!(
        first.points_px, second.points_px,
        "re-applying the same delta to the same base is idempotent"
    );
    assert_eq!(applied_first, applied_second, "and reports the same applied delta");

    // Every inter-point offset is unchanged: the mesh translated rigidly, it did not deform.
    for (idx, (after, before)) in first.points_px.iter().zip(base.points_px.iter()).enumerate() {
        let expected = [before[0] + applied_first[0], before[1] + applied_first[1]];
        assert!(
            (after[0] - expected[0]).abs() <= 1e-3 && (after[1] - expected[1]).abs() <= 1e-3,
            "point {idx} shifted by the shared delta: {after:?} vs {expected:?}"
        );
    }
    // And it stopped exactly at the page's overlay bound instead of piling up on it.
    let bounds = deform_mesh_bounds_px(&first);
    let max = overlay_uv_max() * 100.0;
    assert!(
        (bounds.right() - max).abs() <= 1e-3 && (bounds.bottom() - max).abs() <= 1e-3,
        "box rests on the overlay bound: {bounds:?}"
    );
}

#[test]
fn moved_center_from_base_clamps_to_overlay_bounds() {
    // An affine layer may hang off the page but not beyond ±0.9 of a page side (`clamp_page_point`),
    // and the move primitive must not widen or narrow that boundary policy.
    let page_size = [200usize, 100usize];
    let far = moved_center_from_base([50.0, 50.0], [10_000.0, 10_000.0], page_size, false);
    assert!(
        (far[0] - overlay_uv_max() * 200.0).abs() <= 1e-3
            && (far[1] - overlay_uv_max() * 100.0).abs() <= 1e-3,
        "huge positive delta lands on the max bound: {far:?}"
    );
    let near = moved_center_from_base([50.0, 50.0], [-10_000.0, -10_000.0], page_size, false);
    assert!(
        (near[0] - overlay_uv_min() * 200.0).abs() <= 1e-3
            && (near[1] - overlay_uv_min() * 100.0).abs() <= 1e-3,
        "huge negative delta lands on the min bound: {near:?}"
    );
    // A delta that stays inside is applied verbatim.
    assert_eq!(
        moved_center_from_base([50.0, 50.0], [1.5, -2.5], page_size, false),
        [51.5, 47.5]
    );
}

#[test]
fn snapped_move_base_rounds_center_once() {
    let page_size = [100usize, 100usize];
    // Affine base: strict pixel movement rounds the center to whole pixels...
    assert_eq!(
        snapped_move_center_base([10.4, 20.6], true, page_size),
        [10.0, 21.0]
    );
    // ...and is the identity when the setting is off.
    assert_eq!(
        snapped_move_center_base([10.4, 20.6], false, page_size),
        [10.4, 20.6]
    );

    // Mesh base: shifts RIGIDLY by the centroid's rounding delta, preserving the shape.
    let mesh = TypingOverlayDeformMesh::new(
        2,
        2,
        vec![[10.4f32, 20.6], [30.4, 20.6], [10.4, 40.6], [30.4, 40.6]],
        page_size,
    )
    .expect("2x2 mesh with 4 points is valid");
    let centroid = deform_mesh_centroid_px(&mesh);
    let expected_shift = [
        centroid[0].round() - centroid[0],
        centroid[1].round() - centroid[1],
    ];
    let snapped = snapped_move_mesh_base(&mesh, true, page_size);
    for (idx, (after, before)) in snapped.points_px.iter().zip(mesh.points_px.iter()).enumerate() {
        let expected = [before[0] + expected_shift[0], before[1] + expected_shift[1]];
        assert!(
            (after[0] - expected[0]).abs() <= 1e-3 && (after[1] - expected[1]).abs() <= 1e-3,
            "mesh point {idx} shifted rigidly by the rounding delta: {after:?} vs {expected:?}"
        );
    }
    let snapped_centroid = deform_mesh_centroid_px(&snapped);
    assert!(
        (snapped_centroid[0] - snapped_centroid[0].round()).abs() <= 1e-3
            && (snapped_centroid[1] - snapped_centroid[1].round()).abs() <= 1e-3,
        "the snapped mesh centroid is on whole pixels: {snapped_centroid:?}"
    );
    // Strict off is the identity for a mesh too.
    assert_eq!(
        snapped_move_mesh_base(&mesh, false, page_size).points_px,
        mesh.points_px
    );
}

#[test]
fn layer_move_settles_rules() {
    use move_layer::layer_move_settles;
    // A pointer gesture ends with the button, and ignores the arrow keys entirely.
    assert!(!layer_move_settles(TypingLayerMoveSource::Pointer, true, false));
    assert!(!layer_move_settles(TypingLayerMoveSource::Pointer, true, true));
    assert!(layer_move_settles(TypingLayerMoveSource::Pointer, false, true));
    assert!(layer_move_settles(TypingLayerMoveSource::Pointer, false, false));
    // A keyboard gesture ends on the first frame with no arrow HELD, and ignores the pointer.
    assert!(!layer_move_settles(TypingLayerMoveSource::Keyboard, false, true));
    assert!(!layer_move_settles(TypingLayerMoveSource::Keyboard, true, true));
    assert!(layer_move_settles(TypingLayerMoveSource::Keyboard, true, false));
    assert!(layer_move_settles(TypingLayerMoveSource::Keyboard, false, false));
}

#[test]
fn move_session_snap_defers_to_first_displacement() {
    use move_layer::snap_move_base_on_first_displacement;
    let page_size = [100usize, 100usize];
    let mut base = TypingLayerMoveBase::Center([10.4, 20.6]);
    let mut snap_applied = false;

    // A press with no movement (a bare click): nothing snaps, nothing is marked as snapped.
    assert!(!snap_move_base_on_first_displacement(
        &mut base,
        snap_applied,
        [0.0, 0.0],
        true,
        page_size
    ));
    assert!(!snap_applied);
    match &base {
        TypingLayerMoveBase::Center(center) => assert_eq!(*center, [10.4, 20.6]),
        TypingLayerMoveBase::Mesh { .. } | TypingLayerMoveBase::Surface { .. } => panic!("base kind must not change"),
    }

    // The first real displacement snaps the base exactly once.
    assert!(snap_move_base_on_first_displacement(
        &mut base,
        snap_applied,
        [3.0, 0.0],
        true,
        page_size
    ));
    snap_applied = true;
    match &base {
        TypingLayerMoveBase::Center(center) => assert_eq!(*center, [10.0, 21.0]),
        TypingLayerMoveBase::Mesh { .. } | TypingLayerMoveBase::Surface { .. } => panic!("base kind must not change"),
    }

    // Later frames of the SAME gesture never re-snap, so the base stays the fixed origin the total
    // delta is measured from (re-snapping would drift the layer by a fraction of a pixel per frame).
    assert!(!snap_move_base_on_first_displacement(
        &mut base,
        snap_applied,
        [7.5, -2.5],
        true,
        page_size
    ));
    match &base {
        TypingLayerMoveBase::Center(center) => assert_eq!(*center, [10.0, 21.0]),
        TypingLayerMoveBase::Mesh { .. } | TypingLayerMoveBase::Surface { .. } => panic!("base kind must not change"),
    }
}

#[test]
fn arrow_nudge_step_px_combines_plain_and_shift() {
    // Order is [left, right, up, down]; SHIFT steps 5 px. egui reports the plain and SHIFT
    // combinations separately, so a frame can carry both and they must ADD.
    const NONE: [bool; 4] = [false; 4];
    assert_eq!(arrow_nudge_step_px(NONE, NONE), [0.0, 0.0]);

    // right + shift-right = 1 + 5.
    assert_eq!(
        arrow_nudge_step_px([false, true, false, false], [false, true, false, false]),
        [6.0, 0.0]
    );
    // up (-1) + shift-down (+5) = +4 on the y axis.
    assert_eq!(
        arrow_nudge_step_px([false, false, true, false], [false, false, false, true]),
        [0.0, 4.0]
    );
    // Opposite directions cancel on each axis.
    assert_eq!(arrow_nudge_step_px([true, true, true, true], NONE), [0.0, 0.0]);
    assert_eq!(arrow_nudge_step_px(NONE, [true, true, true, true]), [0.0, 0.0]);
    // A plain step is exactly one page pixel, in the screen sense (right/down positive).
    assert_eq!(arrow_nudge_step_px([true, false, true, false], NONE), [-1.0, -1.0]);
    assert_eq!(arrow_nudge_step_px(NONE, [true, false, true, false]), [-5.0, -5.0]);
}

#[test]
fn tab_leave_flush_settles_an_open_move_and_reports_it_as_pending() {
    // Defect: `settle_layer_move` is the only place a move marks the layer dirty, and it is driven
    // from `TypingTabState::draw` — which stops the instant the user leaves the tab or closes the
    // app. A gesture still open at that moment must not vanish: the flush point settles it FIRST,
    // and until it does, `has_unsettled_layer_move` reports it as owed work.
    let mut layer = TypingTextOverlayLayer {
        overlays: vec![text_runtime_from_doc_node(
            "t0",
            0,
            OverlayPlacement::at([10.0, 20.0]),
            false,
            None,
            [4, 3],
            vec![0u8; 4 * 3 * 4],
        )],
        ..Default::default()
    };
    assert!(!layer.has_unsettled_layer_move());
    assert!(!layer.has_pending_placement_save());

    // A gesture that has actually moved the layer, still open (pointer/arrow held).
    layer.move_session = Some(TypingLayerMoveSession {
        target: TypingLayerMoveTarget::Overlay(0),
        page_idx: 0,
        source: TypingLayerMoveSource::Keyboard,
        base: TypingLayerMoveBase::Center([10.0, 20.0]),
        page_size_px: [100, 100],
        pointer_start_scene: None,
        delta_page_px: [20.0, 0.0],
        snap_applied: true,
        strict_pixel_movement: false,
        has_changes: true,
        undo_before: None,
    });
    assert!(
        layer.has_unsettled_layer_move(),
        "an open gesture with changes is owed work"
    );

    // The tab-leave / exit flush settles it before deciding whether anything is owed.
    layer.flush_text_layers_if_dirty(TypingSaveFlushReason::TabLeave);
    assert!(
        layer.move_session.is_none(),
        "the flush point consumed the open gesture"
    );
    assert!(
        layer.placement_save_dirty,
        "settling marked the moved text layer dirty; the flush then had something to write \
         (it stays dirty here because this bare test layer has no layers dir wired)"
    );
}

#[test]
fn discard_drops_an_open_move_without_marking_anything() {
    // The DISCARD path throws unwritten edits away and deletes the staging dir, so it must DROP an
    // open gesture rather than settle it — settling would re-mark the layer dirty (and, for a
    // raster, enqueue a page save that re-creates the dir through the saver's sync fallback).
    let mut layer = TypingTextOverlayLayer {
        overlays: vec![text_runtime_from_doc_node(
            "t0",
            0,
            OverlayPlacement::at([10.0, 20.0]),
            false,
            None,
            [4, 3],
            vec![0u8; 4 * 3 * 4],
        )],
        ..Default::default()
    };
    layer.move_session = Some(TypingLayerMoveSession {
        target: TypingLayerMoveTarget::Overlay(0),
        page_idx: 0,
        source: TypingLayerMoveSource::Pointer,
        base: TypingLayerMoveBase::Center([10.0, 20.0]),
        page_size_px: [100, 100],
        pointer_start_scene: Some(Pos2::ZERO),
        delta_page_px: [20.0, 0.0],
        snap_applied: true,
        strict_pixel_movement: false,
        has_changes: true,
        undo_before: None,
    });

    layer.discard_pending_placement_save();
    assert!(layer.move_session.is_none(), "discard drops the gesture");
    assert!(
        !layer.placement_save_dirty && !layer.has_unsettled_layer_move(),
        "and leaves nothing behind that could re-dispatch the discarded write"
    );
}

#[test]
fn reproject_reapplies_an_open_raster_move() {
    // Defect: a gesture's geometry only reaches the document on settle, so a reprojection triggered
    // by another tab restored the PRE-gesture geometry and the settle then persisted the reverted
    // state. A keyboard nudge could not self-heal at all (no further pointer motion to recompute
    // from). Re-applying `base + delta` after the rebuild fixes it and is idempotent.
    use ms_models::layer_model::layer_doc::LayerDoc;
    use ms_models::layer_model::persist;
    use std::collections::HashMap;

    let dir = std::env::temp_dir().join(format!("typ_reapply_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let start = ms_models::layer_model::manifest::TransformRec {
        cx: 10.0,
        cy: 20.0,
        rotation: 0.0,
        scale: 1.0,
    };
    persist::add_page_raster(
        &dir,
        None,
        &persist::PageRasterSpec {
            page_idx: 0,
            uid: "r0",
            name: "R",
            visible: true,
            opacity: 1.0,
            transform: start,
            image: &ColorImage::filled([2, 2], Color32::WHITE),
        },
    )
    .unwrap();

    let mut doc = LayerDoc::new();
    let mut page_sizes: HashMap<usize, [usize; 2]> = HashMap::new();
    page_sizes.insert(0, [100, 100]);
    doc.ensure_page_loaded(0, &dir, None, None, &page_sizes).unwrap();

    let mut layer = TypingTextOverlayLayer::default();
    layer.sync_from_doc(0, &doc);

    // An arrow nudge of +20 px that has NOT settled yet: the live projection carries it, the
    // document still holds the original transform.
    layer.move_session = Some(TypingLayerMoveSession {
        target: TypingLayerMoveTarget::Raster(0),
        page_idx: 0,
        source: TypingLayerMoveSource::Keyboard,
        base: TypingLayerMoveBase::Center([start.cx, start.cy]),
        page_size_px: [100, 100],
        pointer_start_scene: None,
        delta_page_px: [20.0, 0.0],
        snap_applied: true,
        strict_pixel_movement: false,
        has_changes: true,
        undo_before: None,
    });
    layer.raster_layers_by_page.get_mut(&0).unwrap()[0]
        .transform
        .cx = start.cx + 20.0;

    // Another tab edits the page -> reprojection rebuilds this page from the document.
    layer.sync_from_doc(0, &doc);

    assert!(
        (layer.raster_layers_by_page[&0][0].transform.cx - (start.cx + 20.0)).abs() <= 1e-3,
        "the open gesture is re-applied on top of the reprojection instead of being reverted"
    );
    assert!(
        layer.move_session.is_some(),
        "and the gesture stays open so the user can keep nudging"
    );

    // Idempotent: a second reprojection changes nothing further.
    layer.sync_from_doc(0, &doc);
    assert!(
        (layer.raster_layers_by_page[&0][0].transform.cx - (start.cx + 20.0)).abs() <= 1e-3,
        "re-applying the same base+delta is idempotent"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn deferred_raster_persist_reports_an_unscheduled_write() {
    // Defect: the deferred persists returned silently when the tab was not wired to a chapter, while
    // `settle_layer_move` had already consumed the gesture — the move was gone with no trace. They
    // now REPORT it so the settle can log the loss instead of closing the gesture as successful.
    let transform = ms_models::layer_model::manifest::TransformRec {
        cx: 1.0,
        cy: 2.0,
        rotation: 0.0,
        scale: 1.0,
    };
    // No layers dir and no document: nothing can be scheduled.
    let mut bare = TypingTextOverlayLayer::default();
    assert_eq!(
        bare.persist_raster_transform_deferred(0, "r0", transform),
        RasterPersistDispatch::NotEnqueued(RasterPersistFailure::NotWired)
    );
    assert_eq!(
        bare.persist_raster_deform_deferred(0, "r0", transform, None),
        RasterPersistDispatch::NotEnqueued(RasterPersistFailure::NotWired)
    );

    // A layers dir but still no shared document: the geometry reaches nothing that writes.
    let mut dir_only = TypingTextOverlayLayer {
        layers_primary_dir: Some(std::env::temp_dir().join("typ_persist_report_never_written")),
        ..Default::default()
    };
    assert_eq!(
        dir_only.persist_raster_transform_deferred(0, "r0", transform),
        RasterPersistDispatch::NotEnqueued(RasterPersistFailure::NotWired)
    );
}

#[test]
fn strict_pixel_move_snaps_after_the_page_clamp() {
    // Defect: only the session BASE was snapped, so a layer driven into the page bound came to rest
    // on the clamp's fractional coordinate (±0.9 * side). The snap must run AFTER the clamp.
    let page_size = [101usize, 101usize];
    // Far past the bound: the clamp lands on 1.9 * 101 = 191.9, which must then round to 192... but
    // rounding away from the feasible range is re-clamped, so the bound itself wins.
    let at_bound = moved_center_from_base([50.0, 50.0], [10_000.0, 0.0], page_size, true);
    assert!(
        (at_bound[0] - overlay_uv_max() * 101.0).abs() <= 1e-3,
        "at the bound the feasible (fractional) position wins over the pixel grid: {at_bound:?}"
    );
    // Inside the page the result is always on the grid, even from a fractional base.
    let inside = moved_center_from_base([10.4, 20.6], [5.0, 5.0], page_size, true);
    assert_eq!(inside, [15.0, 26.0]);
    // A mesh snaps its centroid the same way, rigidly.
    let mesh = TypingOverlayDeformMesh::new(
        2,
        2,
        vec![[10.4f32, 20.6], [30.4, 20.6], [10.4, 40.6], [30.4, 40.6]],
        page_size,
    )
    .expect("2x2 mesh with 4 points is valid");
    let (moved, applied) = moved_mesh_from_base(&mesh, [5.0, 5.0], page_size, true);
    let centroid = deform_mesh_centroid_px(&moved);
    assert!(
        (centroid[0] - centroid[0].round()).abs() <= 1e-3
            && (centroid[1] - centroid[1].round()).abs() <= 1e-3,
        "the moved mesh centroid lands on whole pixels: {centroid:?}"
    );
    // The reported applied delta covers BOTH the move and the snap, so a paired affine center that
    // follows it stays locked to the mesh.
    let before = deform_mesh_centroid_px(&mesh);
    assert!(
        (applied[0] - (centroid[0] - before[0])).abs() <= 1e-3
            && (applied[1] - (centroid[1] - before[1])).abs() <= 1e-3,
        "applied delta accounts for the post-clamp snap: {applied:?}"
    );
}

#[test]
fn whole_document_flush_settles_an_open_move() {
    // `StudioApp`'s page operations and save-to-project call `flush_text_layers` DIRECTLY, not
    // `flush_text_layers_if_dirty`. Both are points of no return (a page op reloads the project; a
    // save merges staging and deletes it), so the settle has to live in `flush_text_layers` itself —
    // settling only in the `_if_dirty` wrapper left both able to reload or merge over an unsettled
    // gesture, whose raster half exists nowhere but the runtime projection.
    let mut layer = TypingTextOverlayLayer {
        overlays: vec![text_runtime_from_doc_node(
            "t0",
            0,
            OverlayPlacement::at([10.0, 20.0]),
            false,
            None,
            [4, 3],
            vec![0u8; 4 * 3 * 4],
        )],
        ..Default::default()
    };
    layer.move_session = Some(TypingLayerMoveSession {
        target: TypingLayerMoveTarget::Overlay(0),
        page_idx: 0,
        source: TypingLayerMoveSource::Keyboard,
        base: TypingLayerMoveBase::Center([10.0, 20.0]),
        page_size_px: [100, 100],
        pointer_start_scene: None,
        delta_page_px: [20.0, 0.0],
        snap_applied: true,
        strict_pixel_movement: false,
        has_changes: true,
        undo_before: None,
    });

    // The flush itself cannot run on this bare layer (no layers dir), which is precisely the case
    // `studio.rs` treats as ABORT — but the settle must have happened before that decision.
    let outcome = layer.flush_text_layers();
    assert!(
        matches!(outcome, Err(TypingTextFlushError::NoLayersDir)),
        "a bare layer still reports the flush as unrunnable"
    );
    assert!(
        layer.move_session.is_none(),
        "the whole-document flush settled the open gesture first"
    );
    assert!(
        layer.placement_save_dirty,
        "and the settle marked the moved layer dirty, so the abort path sees work is owed"
    );
}

#[test]
fn deferred_raster_persist_is_not_enqueued_when_the_document_rejects_it() {
    // `enqueue_page_save` returns `Ok(())` even for a page the document does not hold, so reporting
    // `Enqueued` without checking `route_to_doc` was a false positive: the settle retired the
    // gesture and the moved geometry was in no save snapshot.
    use ms_models::layer_model::layer_doc::LayerDoc;
    use ms_models::layer_model::persist;
    use std::collections::HashMap;

    let dir = std::env::temp_dir().join(format!("typ_route_reject_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let transform = ms_models::layer_model::manifest::TransformRec {
        cx: 1.0,
        cy: 2.0,
        rotation: 0.0,
        scale: 1.0,
    };
    persist::add_page_raster(
        &dir,
        None,
        &persist::PageRasterSpec {
            page_idx: 0,
            uid: "r0",
            name: "R",
            visible: true,
            opacity: 1.0,
            transform,
            image: &ColorImage::filled([2, 2], Color32::WHITE),
        },
    )
    .unwrap();
    let mut doc = LayerDoc::new();
    let mut page_sizes: HashMap<usize, [usize; 2]> = HashMap::new();
    page_sizes.insert(0, [100, 100]);
    doc.ensure_page_loaded(0, &dir, None, None, &page_sizes).unwrap();
    let doc = Arc::new(Mutex::new(doc));
    let mut layer = TypingTextOverlayLayer {
        layers_primary_dir: Some(dir.clone()),
        layer_doc: Some(Arc::clone(&doc)),
        ..Default::default()
    };

    // Page 0 IS resident: a normal write is scheduled.
    assert_eq!(
        layer.persist_raster_transform_deferred(0, "r0", transform),
        RasterPersistDispatch::Enqueued
    );
    // Page 7 is NOT resident in the document, so nothing meaningful can be written for it — even
    // though `enqueue_page_save` would happily return `Ok(())`.
    assert_eq!(
        layer.persist_raster_transform_deferred(7, "r0", transform),
        RasterPersistDispatch::NotEnqueued(RasterPersistFailure::NotWired),
        "a document that did not accept the change must not be reported as a scheduled write"
    );
    assert!(
        !layer.raster_save_retry_pages.contains(&7),
        "a structural rejection is NOT queued for retry (it would reproduce forever)"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failed_raster_write_is_queued_and_retried_at_the_next_flush_point() {
    // `enqueue_page_save` falls back to a SYNCHRONOUS `flush_page` when no background saver runs, and
    // that can fail transiently (locked file, antivirus, a momentary permission error). Such a write
    // must not be swallowed with the gesture: it is queued and retried at flush points — never per
    // frame, so a permanently failing write cannot spin.
    use ms_models::layer_model::layer_doc::LayerDoc;
    use ms_models::layer_model::persist;
    use std::collections::HashMap;

    let root = std::env::temp_dir().join(format!("typ_retry_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let good = root.join("layers");
    let transform = ms_models::layer_model::manifest::TransformRec {
        cx: 1.0,
        cy: 2.0,
        rotation: 0.0,
        scale: 1.0,
    };
    persist::add_page_raster(
        &good,
        None,
        &persist::PageRasterSpec {
            page_idx: 0,
            uid: "r0",
            name: "R",
            visible: true,
            opacity: 1.0,
            transform,
            image: &ColorImage::filled([2, 2], Color32::WHITE),
        },
    )
    .unwrap();
    let mut doc = LayerDoc::new();
    let mut page_sizes: HashMap<usize, [usize; 2]> = HashMap::new();
    page_sizes.insert(0, [100, 100]);
    doc.ensure_page_loaded(0, &good, None, None, &page_sizes).unwrap();
    let doc = Arc::new(Mutex::new(doc));

    // An UNWRITABLE layers dir: its parent is a regular file, so creating it always fails.
    let blocker = root.join("blocker");
    std::fs::write(&blocker, b"not a directory").unwrap();
    let unwritable = blocker.join("layers");

    let mut layer = TypingTextOverlayLayer {
        layers_primary_dir: Some(unwritable),
        layer_doc: Some(Arc::clone(&doc)),
        ..Default::default()
    };
    let moved = ms_models::layer_model::manifest::TransformRec {
        cx: 40.0,
        ..transform
    };
    assert_eq!(
        layer.persist_raster_transform_deferred(0, "r0", moved),
        RasterPersistDispatch::NotEnqueued(RasterPersistFailure::WriteFailed),
        "an I/O failure is reported as a FAILED write, not as a structural one"
    );
    assert!(
        layer.raster_save_retry_pages.contains(&0),
        "and the page is queued for a retry"
    );
    assert!(
        layer.pending_status_error.is_some(),
        "a write failure is surfaced to the user, not only logged"
    );

    // The condition clears (the real dir is reachable again) and the next flush point drains it.
    layer.layers_primary_dir = Some(good.clone());
    layer.retry_failed_raster_page_saves();
    assert!(
        layer.raster_save_retry_pages.is_empty(),
        "a successful retry drops the page from the queue"
    );
    let reloaded = persist::load_page_rasters(&good, None, 0).unwrap();
    assert!(
        (reloaded.layers[0].transform.cx - 40.0).abs() <= 1e-6,
        "and the geometry the failed write carried is on disk"
    );

    // A queue that can never drain (the tab is no longer wired) is dropped instead of carried.
    layer.raster_save_retry_pages.insert(3);
    layer.layer_doc = None;
    layer.retry_failed_raster_page_saves();
    assert!(
        layer.raster_save_retry_pages.is_empty(),
        "an unwirable queue is dropped, so nothing accumulates for the rest of the session"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_default_dock_layout_groups_the_typing_tabs_into_two_columns() {
    let layout = typing_default_dock_layout();
    assert_eq!(layout.validate(), Ok(()));
    assert_eq!(layout.panels().len(), 9);
    // «Слой трансформации» closes the left column, under the layout editor (never shown together).
    let transform_layer = layout.panel(PanelId::new(8)).expect("the transformation-layer panel exists");
    assert_eq!(transform_layer.tabs, vec![TYPING_TRANSFORM_LAYER_TAB]);
    assert_eq!(transform_layer.anchor, PanelAnchor::Panel { target: PanelId::new(6), edge: DockEdge::Bottom, align: 0.0 });
    assert_eq!(transform_layer.size_override, None);

    // The canvas' own «Лента» tab heads the left column, where the canvas controls
    // panel used to float. It is content-sized: four rows need no pinned height.
    let ribbon = layout
        .panel(PanelId::new(0))
        .expect("the ribbon panel exists");
    assert_eq!(ribbon.tabs, vec![CANVAS_RIBBON_TAB]);
    assert_eq!(
        ribbon.anchor,
        PanelAnchor::ViewportEdge {
            edge: DockEdge::Left,
            along: 0.0,
        }
    );
    assert_eq!(ribbon.size_override, None);

    let preview = layout
        .panel(PanelId::new(1))
        .expect("the preview panel exists");
    assert_eq!(preview.tabs, vec![TYPING_PREVIEW_TAB]);
    // Hanging off «Лента» reproduces the pre-migration arrangement, where the preview
    // hung off the canvas controls panel that «Лента» replaced. The align is the
    // hand-tuned offset, not zero — see `TYPING_DEFAULT_PREVIEW_ALIGN`.
    assert_eq!(
        preview.anchor,
        PanelAnchor::Panel {
            target: PanelId::new(0),
            edge: DockEdge::Bottom,
            align: TYPING_DEFAULT_PREVIEW_ALIGN,
        }
    );
    assert_eq!(
        preview.size_override,
        Some(TYPING_DEFAULT_PREVIEW_PANEL_SIZE_PX)
    );

    let params = layout
        .panel(PanelId::new(2))
        .expect("the parameters panel exists");
    assert_eq!(params.tabs, vec![TYPING_PARAMS_TAB, TYPING_EFFECTS_TAB]);
    assert_eq!(params.active_tab, TYPING_PARAMS_TAB);
    assert_eq!(
        params.anchor,
        PanelAnchor::ViewportEdge {
            edge: DockEdge::Right,
            along: TYPING_DEFAULT_PARAMS_ALONG,
        }
    );
    assert_eq!(
        params.size_override,
        Some(TYPING_DEFAULT_PARAMS_PANEL_SIZE_PX)
    );

    let actions = layout
        .panel(PanelId::new(3))
        .expect("the actions panel exists");
    assert_eq!(actions.tabs, vec![TYPING_ACTIONS_TAB, TYPING_LAYERS_TAB]);
    assert_eq!(actions.active_tab, TYPING_ACTIONS_TAB);
    // Hanging off the preview panel is what makes «Действия/Слои» rise into the
    // preview's place once the preview tab is hidden in edit mode.
    assert_eq!(
        actions.anchor,
        PanelAnchor::Panel {
            target: PanelId::new(1),
            edge: DockEdge::Bottom,
            align: 0.0,
        }
    );
    assert_eq!(
        actions.size_override,
        Some(TYPING_DEFAULT_ACTIONS_PANEL_SIZE_PX)
    );
    assert_eq!(
        actions.size_override.map(|size| size.x),
        preview.size_override.map(|size| size.x),
        "the left column is ONE column: the preview and the panel under it share a width"
    );

    // The three conditional panels continue the two columns instead of sharing an
    // anchor with an existing panel: identical target+edge+align would lay them out
    // on top of each other.
    let mask = layout.panel(PanelId::new(4)).expect("the mask panel exists");
    assert_eq!(mask.tabs, vec![TYPING_MASK_TAB]);
    assert_eq!(
        mask.anchor,
        PanelAnchor::Panel {
            target: PanelId::new(2),
            edge: DockEdge::Bottom,
            align: 0.0,
        }
    );
    let deform = layout
        .panel(PanelId::new(5))
        .expect("the deformation panel exists");
    assert_eq!(deform.tabs, vec![TYPING_DEFORM_TAB]);
    assert_eq!(
        deform.anchor,
        PanelAnchor::Panel {
            target: PanelId::new(3),
            edge: DockEdge::Bottom,
            align: 0.0,
        }
    );
    let layout_editor = layout
        .panel(PanelId::new(6))
        .expect("the layout-editor panel exists");
    assert_eq!(layout_editor.tabs, vec![TYPING_LAYOUT_EDITOR_TAB]);
    assert_eq!(
        layout_editor.anchor,
        PanelAnchor::Panel {
            target: PanelId::new(5),
            edge: DockEdge::Bottom,
            align: 0.0,
        }
    );

    // «Гибридный шрифт» continues the right-hand column under «Маска»; with the mask
    // editor closed it inherits the mask panel's anchor and sits under «Параметры».
    let hybrid_font = layout
        .panel(PanelId::new(7))
        .expect("the hybrid-font panel exists");
    assert_eq!(hybrid_font.tabs, vec![TYPING_HYBRID_FONT_TAB]);
    assert_eq!(
        hybrid_font.anchor,
        PanelAnchor::Panel {
            target: PanelId::new(4),
            edge: DockEdge::Bottom,
            align: 0.0,
        }
    );

    // The conditional panels follow their content instead of a pinned size: they
    // are the ones that give way when the column does not fit the dock area.
    for id in [PanelId::new(4), PanelId::new(5), PanelId::new(6), PanelId::new(7), PanelId::new(8)] {
        let panel = layout.panel(id).expect("a conditional panel exists");
        assert_eq!(panel.size_override, None, "{id} must stay content-sized");
    }

    // A pinned size must clear what the panel's own tabs declare as their minimum,
    // or the very first solve would shrink the default arrangement.
    for (size, min) in [
        (
            TYPING_DEFAULT_PREVIEW_PANEL_SIZE_PX,
            TYPING_PREVIEW_TAB_MIN_SIZE_PX,
        ),
        (
            TYPING_DEFAULT_PARAMS_PANEL_SIZE_PX,
            TYPING_PARAMS_TAB_MIN_SIZE_PX,
        ),
        (
            TYPING_DEFAULT_ACTIONS_PANEL_SIZE_PX,
            TYPING_ACTIONS_TAB_MIN_SIZE_PX,
        ),
    ] {
        assert!(
            size.x >= min.x.max(ms_widgets::panel_dock::PANEL_MIN_WIDTH)
                && size.y >= min.y,
            "the pinned {size:?} is below the declared minimum {min:?}"
        );
    }

    // Every declared tab has exactly one home, so the dock never has to invent a
    // panel of its own for the typing tab — and the default layout doubles as the
    // dictionary the persistence layer resolves stored tab keys against, so a tab
    // missing here would be dropped from the user's arrangement on every load.
    for tab in [
        CANVAS_RIBBON_TAB,
        TYPING_PREVIEW_TAB,
        TYPING_PARAMS_TAB,
        TYPING_EFFECTS_TAB,
        TYPING_ACTIONS_TAB,
        TYPING_LAYERS_TAB,
        TYPING_MASK_TAB,
        TYPING_DEFORM_TAB,
        TYPING_LAYOUT_EDITOR_TAB,
        TYPING_HYBRID_FONT_TAB,
    ] {
        assert!(layout.panel_of_tab(tab).is_some(), "{tab} has no panel");
    }
}

/// The layout must not merely be well-formed — it must PLACE the panels apart. A
/// panel that becomes visible on top of another one is the defect this test exists
/// for, and it is what "разведены якорями" means in practice.
///
/// Two frames are checked: the worst case, where EVERY conditional tab («Маска»,
/// «Режим деформации», «Редактирование раскладки», «Гибридный шрифт») is visible at once — more than
/// the runtime ever shows together — and the ordinary frame where a conditional
/// panel drops out of the chain and its dependants inherit its anchor
/// (`panel_dock::frame_layout`, built on `DockLayout::remove_panel`).
#[test]
fn the_default_dock_layout_places_every_panel_clear_of_the_others() {
    use ms_canvas::{CANVAS_RIBBON_TAB_INITIAL_SIZE_PX, CANVAS_RIBBON_TAB_MIN_SIZE_PX};
    use ms_widgets::panel_dock::{DOCK_GAP, PanelChrome, PanelSizes, SolvedLayout, solve};

    let area = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1600.0, 1000.0));
    // What each panel's tabs contribute. The three panels the default pins carry a
    // `size_override`, so the solver uses that instead; the conditional ones are
    // content-sized and these are the sizes they start at.
    let sizes: PanelSizes = [
        (PanelId::new(0), CANVAS_RIBBON_TAB_INITIAL_SIZE_PX),
        (PanelId::new(1), TYPING_PREVIEW_TAB_MIN_SIZE_PX),
        (PanelId::new(2), TYPING_PARAMS_TAB_INITIAL_SIZE_PX),
        (PanelId::new(3), TYPING_ACTIONS_TAB_INITIAL_SIZE_PX),
        (PanelId::new(4), TYPING_MASK_TAB_INITIAL_SIZE_PX),
        (PanelId::new(5), TYPING_DEFORM_TAB_INITIAL_SIZE_PX),
        (PanelId::new(6), TYPING_LAYOUT_EDITOR_TAB_INITIAL_SIZE_PX),
        (PanelId::new(7), TYPING_HYBRID_FONT_TAB_INITIAL_SIZE_PX),
        (PanelId::new(8), TYPING_TRANSFORM_LAYER_TAB_INITIAL_SIZE_PX),
    ]
    .into_iter()
    .collect();
    let mins: PanelSizes = [
        (PanelId::new(0), CANVAS_RIBBON_TAB_MIN_SIZE_PX),
        (PanelId::new(1), TYPING_PREVIEW_TAB_MIN_SIZE_PX),
        (PanelId::new(2), TYPING_PARAMS_TAB_MIN_SIZE_PX),
        (PanelId::new(3), TYPING_ACTIONS_TAB_MIN_SIZE_PX),
        (PanelId::new(4), TYPING_MASK_TAB_MIN_SIZE_PX),
        (PanelId::new(5), TYPING_DEFORM_TAB_MIN_SIZE_PX),
        (PanelId::new(6), TYPING_LAYOUT_EDITOR_TAB_MIN_SIZE_PX),
        (PanelId::new(7), TYPING_HYBRID_FONT_TAB_MIN_SIZE_PX),
        (PanelId::new(8), TYPING_TRANSFORM_LAYER_TAB_MIN_SIZE_PX),
    ]
    .into_iter()
    .collect();
    let solve_default = |layout: &DockLayout| {
        solve(
            layout,
            HostId::MainWindow,
            area,
            &sizes,
            &mins,
            PanelChrome::default(),
        )
    };
    let assert_pairwise_disjoint = |solved: &SolvedLayout, frame: &str| {
        let placed: Vec<(PanelId, Rect)> = solved.iter().map(|(id, p)| (id, p.rect)).collect();
        for (i, (left_id, left)) in placed.iter().enumerate() {
            for (right_id, right) in placed.iter().skip(i + 1) {
                assert!(
                    !left.intersect(*right).is_positive(),
                    "{frame}: panels {left_id} and {right_id} overlap: {left:?} vs {right:?}"
                );
            }
        }
    };

    let layout = typing_default_dock_layout();
    let solved = solve_default(&layout);
    assert_eq!(solved.len(), 9, "every panel of the layout is placed");
    assert_pairwise_disjoint(&solved, "every tab visible");
    // On a dock area of a typical maximized window the whole arrangement — pinned
    // sizes included — still fits, so nothing is pushed off screen or shrunk on the
    // very first frame.
    for (id, panel) in solved.iter() {
        assert!(
            area.contains_rect(panel.rect),
            "panel {id} leaves the dock area: {:?} in {area:?}",
            panel.rect
        );
    }

    let rect = |id: u32| {
        solved
            .get(PanelId::new(id))
            .expect("a panel of the default layout is solved")
            .rect
    };
    // The left column, top to bottom: ribbon, preview, actions/layers, deform, layout
    // editor — every neighbour exactly one `DOCK_GAP` apart.
    for (upper, lower) in [(0, 1), (1, 3), (3, 5), (5, 6)] {
        let (above, below) = (rect(upper), rect(lower));
        assert!(
            (below.top() - above.bottom() - DOCK_GAP).abs() <= 0.5,
            "panel {lower} must sit one gap under panel {upper}: {above:?} vs {below:?}"
        );
    }
    // Everything BELOW the preview shares the preview's left edge, so the column reads
    // as one column from there down.
    for (upper, lower) in [(1, 3), (3, 5), (5, 6)] {
        let (above, below) = (rect(upper), rect(lower));
        assert!(
            (below.left() - above.left()).abs() <= 0.5,
            "panel {lower} must line up with panel {upper}: {above:?} vs {below:?}"
        );
    }
    // The preview alone is NOT flush with «Лента» above it: the default transcribes the
    // hand-tuned arrangement, where it sits a few points to the right
    // (`TYPING_DEFAULT_PREVIEW_ALIGN`). Pinned as an inequality rather than an exact
    // offset because the align is a FRACTION of the shared side, so the point value
    // follows the ribbon's content width.
    let (ribbon_rect, preview_rect) = (rect(0), rect(1));
    let preview_offset = preview_rect.left() - ribbon_rect.left();
    assert!(
        preview_offset > 0.5 && preview_offset < DOCK_GAP,
        "the preview must sit slightly right of «Лента», within a gap: offset {preview_offset}"
    );
    // The whole left column starts at the area's left edge, one `DOCK_GAP` in — the
    // `ViewportEdge` anchor the ribbon carries.
    assert!((rect(0).left() - (area.left() + DOCK_GAP)).abs() <= 0.5);
    // The right column: «Маска» one gap under «Параметры»/«Эффекты», which sits at
    // the area's right edge (a `ViewportEdge` anchor is inset by one `DOCK_GAP`).
    let (params, mask) = (rect(2), rect(4));
    assert!((mask.top() - params.bottom() - DOCK_GAP).abs() <= 0.5);
    assert!((params.right() - (area.right() - DOCK_GAP)).abs() <= 0.5);
    // …and the two columns do not meet.
    assert!(rect(3).right() < params.left());

    // An ordinary frame: «Режим деформации» is not shown, so its panel leaves the
    // chain and «Редактирование раскладки» inherits its anchor — the column has to
    // close over the hole instead of stacking two panels under «Действия».
    let mut without_deform = typing_default_dock_layout();
    without_deform
        .remove_panel(PanelId::new(5))
        .expect("the deformation panel is part of the default layout");
    let solved = solve_default(&without_deform);
    assert_eq!(solved.len(), 8);
    assert_pairwise_disjoint(&solved, "deformation hidden");
    let actions = solved
        .get(PanelId::new(3))
        .expect("the actions panel is solved")
        .rect;
    let layout_editor = solved
        .get(PanelId::new(6))
        .expect("the layout-editor panel is solved")
        .rect;
    assert!(
        (layout_editor.top() - actions.bottom() - DOCK_GAP).abs() <= 0.5,
        "the layout editor must rise into the hidden panel's place: \
         {actions:?} vs {layout_editor:?}"
    );

    // A dock area too small for the whole worst case: the shrink drains the
    // content-sized panels first and the panels stay apart even when the chain
    // cannot fit at its floors.
    let cramped = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(900.0, 620.0));
    let solved = solve(
        &layout,
        HostId::MainWindow,
        cramped,
        &sizes,
        &mins,
        PanelChrome::default(),
    );
    assert_eq!(solved.len(), 9);
    assert_pairwise_disjoint(&solved, "cramped dock area");
}

/// The conditional tabs and the one coupling between two of them («Слои» steps
/// aside for the layout editor), pinned as a pure rule set.
#[test]
fn the_conditional_dock_tabs_follow_their_modes() {
    let idle = TypingDockTabVisibility::resolve(false, false, false, false, false);
    assert_eq!(
        idle,
        TypingDockTabVisibility {
            preview: false,
            layers: true,
            mask: false,
            deform: false,
            layout_editor: false,
            transform_layer: false,
        }
    );

    let creating = TypingDockTabVisibility::resolve(true, false, false, false, false);
    assert!(creating.preview && creating.layers);

    let masking = TypingDockTabVisibility::resolve(false, true, false, false, false);
    assert!(masking.mask);
    assert!(!masking.deform && !masking.layout_editor);

    let deforming = TypingDockTabVisibility::resolve(false, false, true, false, false);
    assert!(deforming.deform);
    assert!(deforming.layers, "the layer list stays available while deforming");

    // The layout editor owns the canvas: its own tab appears and the layer list,
    // whose body is a no-op then, steps aside.
    let editing_layout = TypingDockTabVisibility::resolve(false, false, false, true, false);
    assert!(editing_layout.layout_editor);
    assert!(!editing_layout.layers);

    // A selected transformation layer in the edit mode shows its own tab, but never while the mask
    // or the layout editor owns the canvas.
    let transform_layer = TypingDockTabVisibility::resolve(false, false, false, false, true);
    assert!(transform_layer.transform_layer && transform_layer.layers);
    assert!(!TypingDockTabVisibility::resolve(false, true, false, false, true).transform_layer);
    assert!(!TypingDockTabVisibility::resolve(false, false, false, true, true).transform_layer);
}

/// The Editing/Preview switch inside the layout-editor tab is a MODE switch, not a
/// tab switch — which is why it stayed inside the tab BODY instead of becoming two
/// dock tabs. The two directions are not symmetric: entering Editing only flips the
/// mode, while entering Preview additionally re-renders the edited layer (here: the
/// defensive branch of that re-render, which closes an editor bound to a layer that
/// no longer exists). A tab header can express neither.
#[test]
fn the_layout_editor_mode_switch_keeps_its_two_sided_behaviour() {
    let ctx = egui::Context::default();
    let mut layer = TypingTextOverlayLayer {
        layout_editor: Some(TypingLayoutEditorState {
            overlay_idx: 0,
            page_idx: 0,
            frame_page_rect: Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(100.0, 50.0)),
            mode: TypingLayoutEditorMode::Preview,
            active_line_idx: 0,
            lines: Vec::new(),
            frame_drag: None,
            line_drag: None,
            preview_opacity: 0.5,
        }),
        ..TypingTextOverlayLayer::default()
    };
    assert!(!layer.layout_editor_editing_active());

    // Editing: mode only, no side effect on the editor's lifetime.
    layer.enter_layout_editor_editing();
    assert_eq!(
        layer.layout_editor.as_ref().map(|editor| editor.mode),
        Some(TypingLayoutEditorMode::Editing)
    );
    assert!(layer.layout_editor_editing_active());

    // Preview: re-renders the edited layer. This editor points at an overlay that
    // does not exist, so the re-render's guard closes it — an effect the switch has
    // and a tab header could not.
    layer.enter_layout_editor_preview(&ctx);
    assert!(
        layer.layout_editor.is_none(),
        "entering Preview runs the re-render, which drops an editor without a layer"
    );
}

// ---------------------------------------------------------------------------
// Export: file-name sanitizing, chapter base name, route resolution and the
// re-pagination pass that feeds the PNG / PDF sinks.
// ---------------------------------------------------------------------------

/// Builds a synthetic composed page whose every pixel encodes its ABSOLUTE row index inside
/// the ribbon, so a slice's content can be traced back to the rows it should have come from.
fn composed_ribbon_page(width_px: u32, height_px: u32, first_ribbon_row: u32) -> TypingComposedPage {
    let mut rgba = Vec::new();
    for row in 0..height_px {
        let value = u8::try_from(first_ribbon_row + row).unwrap();
        for _ in 0..width_px {
            rgba.extend_from_slice(&[value, value, value, 255]);
        }
    }
    TypingComposedPage { rgba, width_px, height_px }
}

/// A desktop-shaped folder destination at `dir` (the `ms_platform` test door).
fn folder_destination(dir: PathBuf) -> TypingExportDestination {
    TypingExportDestination::Folder(ms_platform::file_dialog::FolderTarget::for_test(dir))
}

/// A desktop-shaped PDF destination at `file` (the `ms_platform` test door).
fn pdf_destination(file: PathBuf) -> TypingExportDestination {
    TypingExportDestination::PdfFile(ms_platform::file_dialog::SaveTarget::for_test(file))
}

/// Builds an export request; every test below varies only the three fields it cares about.
fn export_request(destination: TypingExportDestination, format: TypingExportFormat, repaginate_enabled: bool) -> TypingExportRequest {
    let repaginate = crate::export_repaginate::TypingRepaginateSettings { enabled: repaginate_enabled, ..Default::default() };
    TypingExportRequest { destination, format, repaginate, output_base_name: "Тайтл 1".to_string(), bundle_custom_fonts: false, custom_fonts: None }
}

#[test]
fn sanitize_file_name_keeps_cyrillic_and_replaces_forbidden_characters() {
    // A Cyrillic title must survive verbatim — it is the normal case here, not an edge case.
    assert_eq!(sanitize_file_name_component("Башня Бога 01"), "Башня Бога 01");
    // Every character Windows forbids becomes `_`; the rest of the name is untouched.
    assert_eq!(sanitize_file_name_component(r#"a<b>c:d"e/f\g|h?i*j"#), "a_b_c_d_e_f_g_h_i_j");
    // Control characters are replaced rather than turned into whitespace, and runs of real
    // whitespace collapse to a single space.
    assert_eq!(sanitize_file_name_component("гл\t1   часть\n2"), "гл_1 часть_2");
    // Allowed punctuation stays.
    assert_eq!(sanitize_file_name_component("Title (v2) - part_1.5"), "Title (v2) - part_1.5");
    // Nothing usable left => empty, which callers must handle (never an invented name).
    assert_eq!(sanitize_file_name_component("   "), "");
    assert_eq!(sanitize_file_name_component(""), "");
}

#[test]
fn sanitize_file_name_trims_dots_and_guards_reserved_device_names() {
    // Windows silently drops a trailing dot, so it is trimmed here instead of surprising later.
    assert_eq!(sanitize_file_name_component("  ..Глава 7..  "), "Глава 7");
    // Reserved device names cannot be file names on Windows even with an extension.
    assert_eq!(sanitize_file_name_component("CON"), "CON_");
    assert_eq!(sanitize_file_name_component("nul"), "nul_");
    assert_eq!(sanitize_file_name_component("com4"), "com4_");
    assert_eq!(sanitize_file_name_component("LPT9.part"), "LPT9.part_");
    // Names that merely start like a device are not reserved.
    assert_eq!(sanitize_file_name_component("COM10"), "COM10");
    assert_eq!(sanitize_file_name_component("CONTENT"), "CONTENT");
}

#[test]
fn export_base_name_joins_title_and_chapter_and_degrades_to_empty() {
    let base = export_base_name_from_dirs(Path::new("/projects/Башня Бога"), Path::new("/projects/Башня Бога/Глава 12"));
    assert_eq!(base, "Башня Бога Глава 12");
    // A half that sanitizes to nothing is dropped instead of leaving a stray separator.
    assert_eq!(export_base_name_from_dirs(Path::new("/projects/..."), Path::new("/projects/.../Глава 12")), "Глава 12");
    assert_eq!(export_base_name_from_dirs(Path::new("/projects/Башня Бога"), Path::new("/")), "Башня Бога");
    // Nothing usable at all: the empty base is a supported input downstream (pages are then
    // numbered without a name), so it must NOT be replaced by a made-up one.
    assert_eq!(export_base_name_from_dirs(Path::new("/"), Path::new("/")), "");
}

#[test]
fn export_route_matches_format_to_destination() {
    let folder = || folder_destination(PathBuf::from("/out/chapter"));
    let file = || pdf_destination(PathBuf::from("/out/chapter.pdf"));

    assert_eq!(
        resolve_export_route(&export_request(folder(), TypingExportFormat::Png, false)).unwrap(),
        TypingExportRoute::StreamedFiles { dir: PathBuf::from("/out/chapter") }
    );
    assert_eq!(
        resolve_export_route(&export_request(folder(), TypingExportFormat::Psd, false)).unwrap(),
        TypingExportRoute::StreamedFiles { dir: PathBuf::from("/out/chapter") }
    );
    assert_eq!(
        resolve_export_route(&export_request(folder(), TypingExportFormat::Png, true)).unwrap(),
        TypingExportRoute::RepaginatedPng { dir: PathBuf::from("/out/chapter") }
    );
    assert_eq!(
        resolve_export_route(&export_request(file(), TypingExportFormat::Pdf, true)).unwrap(),
        TypingExportRoute::Pdf { file: PathBuf::from("/out/chapter.pdf") }
    );

    // Both mismatch directions are rejected instead of being reinterpreted: a PDF cannot be
    // written into a folder of per-page files, and a per-page format cannot target one file.
    assert!(resolve_export_route(&export_request(folder(), TypingExportFormat::Pdf, false)).is_err());
    assert!(resolve_export_route(&export_request(file(), TypingExportFormat::Png, false)).is_err());
    assert!(resolve_export_route(&export_request(file(), TypingExportFormat::Psd, false)).is_err());
}

#[test]
fn export_route_rejects_psd_combined_with_repagination() {
    // A re-sliced page is no longer the page whose layer stack a PSD carries, so the flag is
    // reported as an error rather than silently ignored (the panel also hides the section).
    let request = export_request(folder_destination(PathBuf::from("/out/chapter")), TypingExportFormat::Psd, true);
    assert!(resolve_export_route(&request).is_err());
}

#[test]
fn repaginated_export_slices_same_width_ribbons_and_writes_numbered_pages() {
    use crate::export_repaginate::{TypingRepaginateMode, TypingRepaginateSettings};

    let dir = std::env::temp_dir().join(format!("typ_repaginate_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Two ribbons: pages 0 and 1 are 4 px wide (6 + 5 = 11 rows), page 2 is 3 px wide (7 rows),
    // so the width change must start a new ribbon instead of stitching all three.
    let pages = [composed_ribbon_page(4, 6, 0), composed_ribbon_page(4, 5, 6), composed_ribbon_page(3, 7, 0)];
    let settings = TypingRepaginateSettings { enabled: true, mode: TypingRepaginateMode::FixedHeight, fixed_height_px: 4, ..Default::default() };

    // The run plans its output page count up front (it selects the file-name padding):
    // 11 rows -> 4 + 4 + 3, then 7 rows -> 4 + 3.
    let sizes: Vec<(u32, u32)> = pages.iter().map(|page| (page.width_px, page.height_px)).collect();
    let total_output = repaginated_output_page_count(&sizes, &settings).unwrap();
    assert_eq!(total_output, 5);

    let mut sink = TypingCollectedSink::RepaginatedPng { dir: dir.clone(), base: "Тайтл 1".to_string(), total_output, written: 0 };
    let mut stage = TypingRibbonStage::new(settings);
    for page in &pages {
        stage.push_page(page, &mut sink).unwrap();
    }
    stage.finish(&mut sink).unwrap();
    // The plan and the actual run must agree, or the file names would have been padded wrong.
    assert_eq!(sink.finish().unwrap(), total_output);

    let read_page = |number: usize| image::open(dir.join(format!("Тайтл 1 {number:03}.png"))).unwrap().to_rgba8();
    // Per-page dimensions: full-height pages, and a SHORTER (never padded) tail per ribbon.
    let expected = [(4u32, 4u32), (4, 4), (4, 3), (3, 4), (3, 3)];
    for (index, (width, height)) in expected.iter().enumerate() {
        let image = read_page(index + 1);
        assert_eq!((image.width(), image.height()), (*width, *height), "output page {}", index + 1);
    }
    // The second output page starts at the ribbon's absolute row 4 and crosses into the SECOND
    // source page at its own row 2 (absolute row 6) — the stitch re-pagination exists for.
    let second = read_page(2);
    assert_eq!(second.get_pixel(0, 0).0, [4, 4, 4, 255]);
    assert_eq!(second.get_pixel(3, 2).0, [6, 6, 6, 255]);
    // The second ribbon restarts at its own row 0, proving the width change cut the ribbon.
    assert_eq!(read_page(4).get_pixel(0, 0).0, [0, 0, 0, 255]);
    assert_eq!(read_page(5).get_pixel(2, 2).0, [6, 6, 6, 255]);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Writes a solid-colour source page and returns a job that composes it unchanged (no клин,
/// no rasters, no overlays), so an end-to-end export test exercises the PIPELINE rather than
/// the compositor.
fn plain_export_job(dir: &Path, page_idx: usize, width_px: u32, height_px: u32, output_path: Option<PathBuf>, export_format: TypingExportFormat) -> TypingExportPageJob {
    let page_path = dir.join(format!("src_{page_idx}.png"));
    let value = u8::try_from(page_idx).unwrap();
    let pixels = vec![value; (width_px * height_px * 4) as usize];
    image::save_buffer(&page_path, &pixels, width_px, height_px, image::ColorType::Rgba8).unwrap();
    TypingExportPageJob {
        page_idx,
        page_path,
        output_path,
        clean_paths: None,
        clean_overlay_rgba: None,
        overlays: Vec::new(),
        rasters: Vec::new(),
        bands: Vec::new(),
        groups: Vec::new(),
        mask: None,
        export_format,
        layers_primary_dir: None,
        layers_fallback_dir: None,
        font_post_script_names: Default::default(),
    }
}

#[test]
fn a_collecting_export_run_drains_its_window_and_writes_every_output_page() {
    use crate::export_repaginate::{TypingRepaginateMode, TypingRepaginateSettings};

    // End-to-end through the real worker pool: this is what would hang if the sliding window
    // gate (`TypingComposeWindow`) could deadlock, and what would mis-order pages if the
    // reorder buffer were wrong. More pages than the window admits, on purpose.
    let dir = std::env::temp_dir().join(format!("typ_collect_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&dir).unwrap();

    let source_pages = 24usize;
    let jobs: Vec<TypingExportPageJob> = (0..source_pages)
        .map(|page_idx| {
            // A width change halfway through must start a second ribbon.
            let width_px = if page_idx < 12 { 8 } else { 6 };
            plain_export_job(&dir, page_idx, width_px, 5, None, TypingExportFormat::Png)
        })
        .collect();
    let request = TypingExportRequest {
        destination: folder_destination(out_dir.clone()),
        format: TypingExportFormat::Png,
        repaginate: TypingRepaginateSettings { enabled: true, mode: TypingRepaginateMode::FixedHeight, fixed_height_px: 10, ..Default::default() },
        output_base_name: "Тайтл 1".to_string(),
        bundle_custom_fonts: false,
        custom_fonts: None,
    };
    let (tx, rx) = mpsc::channel::<TypingExportEvent>();
    let result = export_typing_pages(jobs, request, None, tx).unwrap();

    // Progress stays counted in SOURCE pages, so it ends at the page count, not the file count.
    let progress: Vec<usize> = rx
        .into_iter()
        .map(|event| match event {
            TypingExportEvent::Progress { done, .. } => done,
            TypingExportEvent::Finished(_) => 0,
        })
        .collect();
    assert_eq!(progress, (1..=source_pages).collect::<Vec<_>>(), "one in-order progress event per source page");
    assert_eq!((result.exported, result.total), (source_pages, source_pages));

    // Each ribbon is 12 pages x 5 rows = 60 rows, cut into 6 pages of 10 rows: 12 files.
    let mut written: Vec<String> = std::fs::read_dir(&out_dir).unwrap().map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned()).collect();
    written.sort();
    assert_eq!(written.len(), 12);
    assert_eq!(written.first().map(String::as_str), Some("Тайтл 1 001.png"));
    assert_eq!(written.last().map(String::as_str), Some("Тайтл 1 012.png"));
    // Page 7 is the first page of the SECOND ribbon, so it carries the new width.
    let seventh = image::open(out_dir.join("Тайтл 1 007.png")).unwrap().to_rgba8();
    assert_eq!((seventh.width(), seventh.height()), (6, 10));
    // Ordering: the first output page starts with source page 0's fill value, and the second
    // one starts with source page 2's (each source page is 5 rows, each output page 10).
    let first = image::open(out_dir.join("Тайтл 1 001.png")).unwrap().to_rgba8();
    assert_eq!(first.get_pixel(0, 0).0, [0, 0, 0, 0]);
    let second = image::open(out_dir.join("Тайтл 1 002.png")).unwrap().to_rgba8();
    assert_eq!(second.get_pixel(0, 0).0, [2, 2, 2, 2]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_pdf_export_run_writes_one_document_and_rejects_a_folder_destination() {
    let dir = std::env::temp_dir().join(format!("typ_pdf_export_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pdf_path = dir.join("nested").join("Тайтл 1 Глава 1.pdf");

    let jobs: Vec<TypingExportPageJob> = (0..3).map(|page_idx| plain_export_job(&dir, page_idx, 7, 4, None, TypingExportFormat::Pdf)).collect();
    let request = TypingExportRequest {
        destination: pdf_destination(pdf_path.clone()),
        format: TypingExportFormat::Pdf,
        repaginate: crate::export_repaginate::TypingRepaginateSettings::default(),
        output_base_name: "Тайтл 1 Глава 1".to_string(),
        bundle_custom_fonts: false,
        custom_fonts: None,
    };
    let (tx, _rx) = mpsc::channel::<TypingExportEvent>();
    let result = export_typing_pages(jobs, request, None, tx).unwrap();
    assert_eq!((result.exported, result.total), (3, 3));
    // The result names the picked file, never the write path (a staging path on Android).
    assert_eq!(result.destination_name, "Тайтл 1 Глава 1.pdf");
    // The parent directory is created by the run, and the document is written once, whole.
    let bytes = std::fs::read(&pdf_path).unwrap();
    assert!(bytes.starts_with(b"%PDF-"), "a PDF document was written");

    // The same jobs with a FOLDER destination are a routing error, not a guess.
    let jobs: Vec<TypingExportPageJob> = (0..3).map(|page_idx| plain_export_job(&dir, page_idx, 7, 4, None, TypingExportFormat::Pdf)).collect();
    let bad_request = TypingExportRequest {
        destination: folder_destination(dir.join("out")),
        format: TypingExportFormat::Pdf,
        repaginate: crate::export_repaginate::TypingRepaginateSettings::default(),
        output_base_name: String::new(),
        bundle_custom_fonts: false,
        custom_fonts: None,
    };
    let (tx, _rx) = mpsc::channel::<TypingExportEvent>();
    assert!(export_typing_pages(jobs, bad_request, None, tx).is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

/// Marker in a source page's file name that makes [`compose_panicking_on_marked_page`] unwind on
/// it. A `TypingComposeFn` is a bare `fn` pointer and captures nothing, so WHICH page explodes is
/// carried by the job itself.
const EXPORT_PANIC_PAGE_MARKER: &str = "boom_";

/// Composition that really UNWINDS on the marked page and delegates every other page to the
/// production composer.
///
/// A panic is the ONE worker failure no `Result` can express — the real composer turns every
/// anticipated failure into an `Err`, so it cannot be provoked from job data. Hence this stand-in,
/// injected through the collecting pipeline's `TypingComposeFn` seam.
fn compose_panicking_on_marked_page(job: &TypingExportPageJob) -> Result<TypingComposedPage, String> {
    let marked = job.page_path.file_name().is_some_and(|name| name.to_string_lossy().starts_with(EXPORT_PANIC_PAGE_MARKER));
    assert!(!marked, "deliberate test panic while composing an export page");
    compose_typing_export_page(job)
}

/// Number of source pages a panicking-worker run uses: MORE than the compose window admits, so
/// the surviving workers are genuinely blocked on the gate when one of them dies — which is the
/// half of the defect that hangs rather than merely truncating.
///
/// The window comes from its owner (`compose_window_pages`) instead of being restated here. The
/// cap keeps `plain_export_job`'s `u8` page fill value in range; a machine with more than ~120
/// cores would fall back to a run the workers never block in, where the defect still shows up as
/// a truncated document rather than a hang.
fn panic_run_page_count() -> usize {
    compose_window_pages(export_worker_count(usize::MAX)).saturating_add(8).min(250)
}

/// Builds `pages` trivial PDF export jobs whose composition is otherwise unremarkable, marking the
/// job at `exploding_page_idx` so that [`compose_panicking_on_marked_page`] unwinds on it.
fn exploding_export_jobs(dir: &Path, pages: usize, exploding_page_idx: usize) -> Vec<TypingExportPageJob> {
    (0..pages)
        .map(|page_idx| {
            let mut job = plain_export_job(dir, page_idx, 6, 4, None, TypingExportFormat::Pdf);
            if page_idx == exploding_page_idx {
                let marked = dir.join(format!("{EXPORT_PANIC_PAGE_MARKER}{page_idx}.png"));
                std::fs::rename(&job.page_path, &marked).unwrap();
                job.page_path = marked;
            }
            job
        })
        .collect()
}

/// Runs the collecting pipeline into a PDF on its own thread and gives up after `deadline`.
///
/// The deadline is the point: the defect this guards against is a HANG (a worker that panics
/// without reporting its ordinal leaves the others blocked on the compose window forever, so the
/// consumer's channel never closes), and a hanging assertion would wedge the whole suite instead
/// of failing it.
fn collecting_pdf_run_with_deadline(jobs: Vec<TypingExportPageJob>, pdf_path: &Path, compose: fn(&TypingExportPageJob) -> Result<TypingComposedPage, String>, deadline: std::time::Duration) -> Result<TypingExportResult, String> {
    let sink = TypingCollectedSink::Pdf { file: pdf_path.to_path_buf(), builder: crate::pdf_export::TypingPdfBuilder::new() };
    let destination_name = pdf_path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    // `progress_rx` is kept alive for the whole run: the pipeline tolerates a closed progress
    // channel, but these tests are about the worker pool, not about that tolerance.
    let (progress_tx, progress_rx) = mpsc::channel::<TypingExportEvent>();
    let (done_tx, done_rx) = mpsc::channel::<Result<TypingExportResult, String>>();
    let worker = thread::spawn(move || {
        let outcome = export_typing_pages_collected(jobs, sink, None, None, destination_name, progress_tx, compose);
        // The only receiver is `done_rx` below; a send failure would mean the test already gave
        // up on the deadline, and there is nobody left to hand the outcome to.
        let _ = done_tx.send(outcome);
    });
    let outcome = done_rx.recv_timeout(deadline).expect("the collecting export must terminate instead of hanging on its compose window");
    worker.join().expect("the export thread itself must not panic");
    drop(progress_rx);
    outcome
}

#[test]
fn a_panicking_compose_worker_ends_the_collecting_run_with_an_error_instead_of_hanging() {
    // Without the `TypingComposeReport` drop guard this HANGS: the panicking worker sends nothing
    // for its ordinal, so the consumer never advances past it, the surviving workers stay blocked
    // in `TypingComposeWindow` holding their `tx` clones, and the consumer's `for message in rx`
    // never ends. The deadline turns that hang into a failure instead of a wedged suite.
    let dir = std::env::temp_dir().join(format!("typ_panic_mid_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pdf_path = dir.join("out.pdf");

    // Page 2 explodes early, while the window still holds the run's tail back.
    let jobs = exploding_export_jobs(&dir, panic_run_page_count(), 2);
    let outcome = collecting_pdf_run_with_deadline(jobs, &pdf_path, compose_panicking_on_marked_page, std::time::Duration::from_secs(120));

    // A lost page is a failure, never a quietly shorter document.
    assert!(outcome.is_err(), "a panicking worker must be reported as an export error, not as a success");
    assert!(!pdf_path.exists(), "no document may be written for a run that lost a page");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_panicking_compose_worker_on_the_last_page_writes_no_document() {
    // The partial-document half of the same hole: every page but the last one has already been fed
    // to the PDF builder when the panic happens, so a run that did not notice would serialize a
    // document silently missing its final page.
    let dir = std::env::temp_dir().join(format!("typ_panic_tail_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pdf_path = dir.join("nested").join("out.pdf");
    std::fs::create_dir_all(pdf_path.parent().unwrap()).unwrap();

    let pages = panic_run_page_count();
    let jobs = exploding_export_jobs(&dir, pages, pages - 1);
    let outcome = collecting_pdf_run_with_deadline(jobs, &pdf_path, compose_panicking_on_marked_page, std::time::Duration::from_secs(120));

    assert!(outcome.is_err(), "a panicking worker must be reported as an export error, not as a success");
    assert!(!pdf_path.exists(), "the sink is never finished for a failed run, so no file is left behind");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Writes one committed TEXT node `uid` (pinned, at band `z`) on `page` into `dir`, with its rendered PNG.
fn write_committed_text_node(dir: &std::path::Path, page: usize, uid: &str, z: u32) {
    use ms_models::layer_model::persist;
    std::fs::create_dir_all(dir).unwrap();
    let file = persist::write_text_image(dir, page, uid, &ColorImage::filled([2, 2], Color32::GREEN)).unwrap();
    let out = persist::TextPayloadOut {
        uid: uid.into(),
        name: uid.into(),
        z,
        layer_idx: 0,
        pinned: true,
        visible: true,
        opacity: 1.0,
        group_uid: None,
        pinned_by_group: false,
        payload_uid: uid.into(),
        render_data: json!({ "text": uid }),
        is_image: false,
        transform: ms_models::layer_model::manifest::TransformRec { cx: 1.0, cy: 1.0, rotation: 0.0, scale: 1.0 },
        deform: None,
        rendered_file: Some(file),
        mask_clip: None,
        text_centers: None,
        centering_frame: None,
    };
    persist::write_page_text_payload(dir, None, page, &[out]).unwrap();
}

/// What creating raster `img1` on committed page 3 (one text `t3` at band `text_z`) leaves behind: the
/// staged manifest (as JSON), the staged PNGs, and the committed text count after the save-to-project
/// merge. `doc_first` drives the typing tab's doc-first create (`add_created_raster_to_doc` through a
/// real background saver + barrier); otherwise the historical path (synchronous pre-flush of the page
/// text, `persist::add_page_raster`, doc reload). `delete_text` first deletes `t3` in the doc only.
fn typing_raster_create_outcome(root: &std::path::Path, doc_first: bool, delete_text: bool, text_z: u32) -> (serde_json::Value, Vec<(String, Vec<u8>)>, usize) {
    use ms_models::layer_model::layer_doc::LayerDoc;
    use ms_models::layer_model::persist;

    remove_fixture_dir(root);
    let committed = root.join("ch").join("layers");
    let unsaved = root.join("ch_unsaved").join("layers");
    write_committed_text_node(&committed, 3, "t3", text_z);
    let sizes: HashMap<usize, [usize; 2]> = (0..=3).map(|p| (p, [2, 2])).collect();
    let pic = ColorImage::filled([2, 2], Color32::BLUE);
    let transform = ms_models::layer_model::manifest::TransformRec { cx: 1.0, cy: 1.0, rotation: 0.0, scale: 1.0 };
    let mut doc = LayerDoc::new();
    doc.ensure_page_loaded(3, &unsaved, Some(&committed), None, &sizes).unwrap();
    if delete_text {
        assert!(doc.remove_node(3, "t3"));
    }
    let doc = if doc_first {
        doc.enable_background_saver(None);
        let mut layer = TypingTextOverlayLayer {
            layers_primary_dir: Some(unsaved.clone()),
            layers_fallback_dir: Some(committed.clone()),
            page_sizes_px: sizes.clone(),
            ..Default::default()
        };
        layer.sync_from_doc(3, &doc);
        let doc = Arc::new(Mutex::new(doc));
        layer.set_layer_doc(doc.clone());
        layer.add_created_raster_to_doc(3, "img1", "Картинка".to_string(), transform, pic).unwrap();
        assert_eq!(
            (layer.selected_raster_page, layer.pending_select_raster_uid.clone()),
            (Some(3), None),
            "the new raster is selected by the projection that follows the doc add"
        );
        let selected_uid = layer
            .selected_raster_idx
            .and_then(|idx| layer.raster_layers_by_page.get(&3).and_then(|ls| ls.get(idx)))
            .map(|l| l.uid.clone());
        assert_eq!(selected_uid.as_deref(), Some("img1"));
        let handle = doc.lock().unwrap().saver_handle().expect("saver");
        assert!(handle.barrier_blocking().is_empty(), "the saver wrote every queued job");
        let mut guard = doc.lock().unwrap();
        guard.poll_save_acks();
        assert!(!guard.has_pending_saves(), "every job of the create was acknowledged");
        // On-disk Z equals the doc Z for every node (the alignment the create enqueues).
        let disk: HashMap<String, u32> = ms_models::layer_model::compat::read_manifest(&unsaved.join("layers.json"))
            .unwrap()
            .unwrap()
            .page(3)
            .unwrap()
            .tree
            .iter()
            .map(|r| (r.uid.clone(), r.z))
            .collect();
        for node in &guard.page(3).unwrap().nodes {
            assert_eq!(disk.get(&node.uid), Some(&node.z), "disk z == doc z for {}", node.uid);
        }
        drop(guard);
        drop(layer);
        match Arc::try_unwrap(doc) {
            Ok(mutex) => mutex.into_inner().unwrap(),
            Err(_) => panic!("the test layer still shares the doc"),
        }
    } else {
        // The historical `flush_target_page_text_to_staging`: reconcile the tab's overlay state into
        // the doc (the tab materializes a runtime per doc text), then flush the page text synchronously.
        let mut layer = TypingTextOverlayLayer {
            layers_primary_dir: Some(unsaved.clone()),
            layers_fallback_dir: Some(committed.clone()),
            page_sizes_px: sizes.clone(),
            ..Default::default()
        };
        layer.sync_from_doc(3, &doc);
        let shared = Arc::new(Mutex::new(doc));
        layer.set_layer_doc(shared.clone());
        let _: std::collections::BTreeSet<usize> = layer.sync_overlay_state_into_doc();
        drop(layer);
        let mut doc = match Arc::try_unwrap(shared) {
            Ok(mutex) => mutex.into_inner().unwrap(),
            Err(_) => panic!("the test layer still shares the doc"),
        };
        doc.flush_page_text(3, &unsaved, Some(&committed)).unwrap();
        persist::add_page_raster(&unsaved, Some(&committed), &persist::PageRasterSpec { page_idx: 3, uid: "img1", name: "Картинка", visible: true, opacity: 1.0, transform, image: &pic }).unwrap();
        doc.evict_page(3);
        doc.ensure_page_loaded(3, &unsaved, Some(&committed), None, &sizes).unwrap();
        doc
    };
    let mut doc = doc;
    // Save-to-project's text flush, then the merge.
    doc.flush_page_text(3, &unsaved, Some(&committed)).unwrap();
    doc.shutdown_saver();
    let manifest = ms_models::layer_model::compat::read_manifest(&unsaved.join("layers.json")).unwrap().unwrap();
    let mut pngs: Vec<(String, Vec<u8>)> = std::fs::read_dir(&unsaved)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "png"))
        .map(|p| (p.file_name().unwrap().to_string_lossy().into_owned(), std::fs::read(&p).unwrap()))
        .collect();
    pngs.sort();
    let owned: std::collections::HashSet<usize> = [3].into_iter().collect();
    persist::merge_unsaved_layers_into_committed(&committed, &unsaved, &owned).unwrap();
    let committed_texts = persist::load_page_text_nodes(&committed, None, 3).unwrap().len();
    (serde_json::to_value(&manifest).unwrap(), pngs, committed_texts)
}

/// Bottom-to-top `(uid, kind)` of page 3 in a staged manifest JSON.
fn staged_page3_order(manifest: &serde_json::Value) -> Vec<(String, String)> {
    let page = manifest["pages"].as_array().unwrap().iter().find(|p| p["img_idx"] == 3).expect("page 3 staged");
    let mut tree: Vec<(u64, String, String)> = page["tree"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["z"].as_u64().unwrap(), r["uid"].as_str().unwrap().to_string(), r["kind"].to_string()))
        .collect();
    tree.sort();
    tree.into_iter().map(|(_, uid, kind)| (uid, kind)).collect()
}

#[test]
fn doc_first_raster_create_writes_what_add_page_raster_wrote() {
    // A2-TY: raster creation no longer writes staging on a worker and evicts the doc page to re-read
    // it; it adds the node to the doc and enqueues the page save. The staged bytes must match the
    // historical path on a typeset page (text kept) and on a page whose last text was deleted in the
    // session (deletion stays durable — no resurrection from the committed seed).
    let base = std::env::temp_dir().join(format!("typ_docfirst_create_{}", std::process::id()));
    for delete_text in [false, true] {
        let (old_manifest, old_pngs, old_texts) = typing_raster_create_outcome(&base.join("old"), false, delete_text, 0);
        let (new_manifest, new_pngs, new_texts) = typing_raster_create_outcome(&base.join("new"), true, delete_text, 0);
        assert_eq!(old_manifest, new_manifest, "delete_text={delete_text}: identical staged manifest");
        assert_eq!(old_pngs, new_pngs, "delete_text={delete_text}: identical staged PNGs");
        let expected_texts = usize::from(!delete_text);
        assert_eq!((old_texts, new_texts), (expected_texts, expected_texts), "delete_text={delete_text}: committed text count after the merge");
    }
    remove_fixture_dir(&base);
}

#[test]
fn doc_first_raster_create_aligns_disk_z_with_the_doc_when_a_deleted_text_is_still_on_disk() {
    // REGRESSION GUARD for the Z divergence of doc-first creation: the saver writes rasters before text,
    // so a new raster's disk Z is placed above a text the doc already deleted (still seeded on disk at
    // that moment) — Z 2 on disk vs 0 in the doc. A text created later takes its Z from the doc and
    // would sort below the raster after a reload. The create therefore enqueues the doc's band order,
    // making disk Z == doc Z (asserted inside the outcome helper) and matching the historical bytes.
    let base = std::env::temp_dir().join(format!("typ_docfirst_z_{}", std::process::id()));
    let (old_manifest, old_pngs, old_texts) = typing_raster_create_outcome(&base.join("old"), false, true, 1);
    let (new_manifest, new_pngs, new_texts) = typing_raster_create_outcome(&base.join("new"), true, true, 1);
    assert_eq!(old_manifest, new_manifest, "deleted-last-text page: identical staged manifest, raster at z 0");
    assert_eq!(old_pngs, new_pngs);
    assert_eq!((old_texts, new_texts), (0, 0), "the deleted text is not resurrected");

    // A typeset page whose text sits at a non-zero Z: same bottom-to-top order; the doc-first path
    // renumbers the page to the doc's order (like a ▲▼ reorder), so only the absolute Z may differ.
    let (old_manifest, _, old_texts) = typing_raster_create_outcome(&base.join("old"), false, false, 1);
    let (new_manifest, _, new_texts) = typing_raster_create_outcome(&base.join("new"), true, false, 1);
    assert_eq!(staged_page3_order(&old_manifest), staged_page3_order(&new_manifest));
    assert_eq!((old_texts, new_texts), (1, 1));
    remove_fixture_dir(&base);
}

#[test]
fn raster_delete_is_enqueued_and_removed_on_disk_after_the_barrier() {
    use ms_models::layer_model::layer_doc::LayerDoc;
    use ms_models::layer_model::persist;

    let dir = std::env::temp_dir().join(format!("typ_enqueue_delete_{}", std::process::id()));
    remove_fixture_dir(&dir);
    let tf = ms_models::layer_model::manifest::TransformRec { cx: 1.0, cy: 1.0, rotation: 0.0, scale: 1.0 };
    let pic = ColorImage::filled([2, 2], Color32::WHITE);
    persist::add_page_raster(&dir, None, &persist::PageRasterSpec { page_idx: 0, uid: "r0", name: "Bottom", visible: true, opacity: 1.0, transform: tf, image: &pic }).unwrap();
    persist::add_page_raster(&dir, None, &persist::PageRasterSpec { page_idx: 0, uid: "r1", name: "Top", visible: true, opacity: 1.0, transform: tf, image: &pic }).unwrap();
    let sizes: HashMap<usize, [usize; 2]> = [(0, [100, 100])].into_iter().collect();
    let mut doc = LayerDoc::new();
    doc.ensure_page_loaded(0, &dir, None, None, &sizes).unwrap();
    doc.enable_background_saver(None);
    let mut layer = TypingTextOverlayLayer {
        layers_primary_dir: Some(dir.clone()),
        page_sizes_px: sizes,
        ..Default::default()
    };
    layer.sync_from_doc(0, &doc);
    let doc = Arc::new(Mutex::new(doc));
    layer.set_layer_doc(doc.clone());
    let idx = layer.raster_layers_by_page[&0].iter().position(|l| l.uid == "r0").unwrap();

    layer.remove_raster(0, idx);
    assert!(doc.lock().unwrap().page_has_pending_save(0), "the deletion was enqueued, not written inline");
    let handle = doc.lock().unwrap().saver_handle().expect("saver");
    assert!(handle.barrier_blocking().is_empty());
    doc.lock().unwrap().poll_save_acks();
    let on_disk: Vec<String> = persist::load_page_rasters(&dir, None, 0).unwrap().layers.into_iter().map(|l| l.uid).collect();
    assert_eq!(on_disk, vec!["r1".to_string()], "the deleted raster is gone from disk after the barrier");
    assert!(!dir.join(persist::base_file_name(0, "r0")).exists(), "and its PNG was pruned");
    doc.lock().unwrap().shutdown_saver();
    remove_fixture_dir(&dir);
}

#[test]
fn a_band_move_enqueues_a_structural_job_and_mirrors_order_and_pins_into_the_doc() {
    let dir = std::env::temp_dir().join(format!("typ_enqueue_band_{}", std::process::id()));
    let (mut layer, doc) = layer_with_doc_text_nodes(&dir, &["ta", "tb"]);
    doc.lock().unwrap().enable_background_saver(None);
    let ta = layer.overlays.iter().position(|o| o.uid == "ta").unwrap();

    layer.move_overlay_in_unified_z(0, ta, true);
    {
        let guard = doc.lock().unwrap();
        assert!(guard.page_has_pending_save(0), "the band order is a queued save job");
        let order: Vec<&str> = guard.page(0).unwrap().nodes.iter().map(|n| n.uid.as_str()).collect();
        assert_eq!(order, vec!["tb", "ta"], "the doc took the new order immediately");
        assert!(guard.page(0).unwrap().nodes.iter().all(|n| n.text_pinned), "the doc mirrors the pins the band order writes");
    }
    let handle = doc.lock().unwrap().saver_handle().expect("saver");
    assert!(handle.barrier_blocking().is_empty());
    let mut guard = doc.lock().unwrap();
    guard.poll_save_acks();
    assert!(!guard.has_pending_saves());
    guard.shutdown_saver();
    drop(guard);
    let bands = ms_models::layer_model::persist::load_page_bands(&dir, None, 0);
    let mut sorted: Vec<&ms_models::layer_model::ordering::Band> = bands.iter().collect();
    sorted.sort_by_key(|b| b.z());
    let uids: Vec<String> = sorted
        .iter()
        .filter_map(|b| match b {
            ms_models::layer_model::ordering::Band::PinnedText { uid, .. }
            | ms_models::layer_model::ordering::Band::Raster { uid, .. } => Some(uid.clone()),
            ms_models::layer_model::ordering::Band::TextGroup { .. } | ms_models::layer_model::ordering::Band::Surface { .. } => None,
        })
        .collect();
    assert_eq!(uids, vec!["tb".to_string(), "ta".to_string()], "the saver wrote the order");
    remove_fixture_dir(&dir);
}

#[test]
fn a_text_node_created_by_the_typing_tab_is_pinned_for_the_ps_editor() {
    // The PS editor reads text pin meta from the doc; the text writer always emits text pinned, so a
    // text node the typing tab creates (here via the create path a duplicate shares) must carry
    // `text_pinned = true, text_pinned_by_group = false`, or PS would draw it unpinned (on top).
    let dir = std::env::temp_dir().join(format!("typ_new_text_pinned_{}", std::process::id()));
    let (mut layer, doc) = layer_with_doc_text_nodes(&dir, &["ta"]);
    let new_idx = layer.duplicate_overlay(0).expect("a text overlay duplicates");
    let copy_uid = layer.overlays[new_idx].uid.clone();
    let guard = doc.lock().unwrap();
    let node = guard.page(0).unwrap().nodes.iter().find(|n| n.uid == copy_uid).expect("the copy is a doc node");
    assert!(node.text_pinned && !node.text_pinned_by_group);
    drop(guard);
    remove_fixture_dir(&dir);
}

/// The export's клин disk fallback resolves exactly like the overlay loader (staged over
/// committed, a size-mismatched effective file is skipped) and never writes the decode back into
/// the clean model — a write-back would mark the page save-dirty and let the autosave overwrite
/// the staged клин.
#[test]
fn export_clean_fallback_follows_loader_scope_and_leaves_model_untouched() {
    let dir = std::env::temp_dir().join(format!("typ_export_clean_scope_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let committed_dir = dir.join("clean_layers");
    let staged_dir = dir.join("_unsaved").join("clean_layers");
    std::fs::create_dir_all(&committed_dir).unwrap();
    std::fs::create_dir_all(&staged_dir).unwrap();
    let page = dir.join("001.png");
    let save = |path: &Path, size: u32, rgba: [u8; 4]| {
        image::RgbaImage::from_pixel(size, size, image::Rgba(rgba)).save(path).unwrap();
    };
    save(&page, 4, [0, 0, 0, 255]);
    let clean_paths = ms_models::clean_assign::PageCleanPaths {
        committed: committed_dir.join("001.png"),
        staged: staged_dir.join("001.png"),
    };
    let job = || TypingExportPageJob {
        page_idx: 0,
        page_path: page.clone(),
        output_path: None,
        clean_paths: Some(clean_paths.clone()),
        clean_overlay_rgba: None,
        overlays: Vec::new(),
        rasters: Vec::new(),
        bands: Vec::new(),
        groups: Vec::new(),
        mask: None,
        export_format: TypingExportFormat::Png,
        layers_primary_dir: None,
        layers_fallback_dir: None,
        font_post_script_names: Default::default(),
    };
    let model = Arc::new(Mutex::new(CleanOverlaysModel::new_from_pages(std::slice::from_ref(&page))));
    let export_clean = || {
        let mut jobs = [job()];
        prepare_export_clean_overlay_snapshots(&mut jobs, Some(Arc::clone(&model))).unwrap();
        jobs[0].clean_overlay_rgba.as_ref().map(|image| image.get_pixel(0, 0).0)
    };

    // No clean anywhere: nothing exported.
    assert_eq!(export_clean(), None);
    // Committed only: exported.
    save(&clean_paths.committed, 4, [0, 0, 255, 255]);
    assert_eq!(export_clean(), Some([0, 0, 255, 255]));
    // A fitting staged file shadows the committed one.
    save(&clean_paths.staged, 4, [255, 0, 0, 255]);
    assert_eq!(export_clean(), Some([255, 0, 0, 255]));
    // A mismatched staged file shadows too, and is skipped: the committed clean is NOT resurrected.
    save(&clean_paths.staged, 5, [255, 0, 0, 255]);
    assert_eq!(export_clean(), None);

    let locked = model.lock().unwrap();
    assert!(locked.overlay_rgba(0).is_none(), "the export must not write a disk decode into the model");
    assert!(locked.is_overlay_virtual_absent(0), "the page must not become save-dirty");
    drop(locked);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Folding several raster-menu instances of one frame keeps every chosen action: a later choice
/// replaces an earlier one of the same kind, an unchosen kind leaves the earlier value in place.
#[test]
fn raster_menu_actions_absorb_keeps_earlier_choices_and_lets_later_ones_win() {
    use super::selection_rasters::RasterMenuActions;
    let mut frame = RasterMenuActions::default();
    frame.absorb(RasterMenuActions { toggle_mask_clip: Some(1), move_z: Some((1, true)), ..RasterMenuActions::default() });
    frame.absorb(RasterMenuActions::default());
    frame.absorb(RasterMenuActions { exit_transform: true, move_z: Some((2, false)), delete: Some(2), ..RasterMenuActions::default() });
    assert_eq!(
        frame,
        RasterMenuActions {
            toggle_warp: None,
            enter_transform: None,
            exit_transform: true,
            reset_transform: None,
            toggle_mask_clip: Some(1),
            move_z: Some((2, false)),
            delete: Some(2),
        }
    );
}

/// B4: export composites a stored mesh at its STORED density. A 33×33 mesh is rasterized cell by
/// cell, so the overlay texel at layer parameter `(tu, tv)` lands on the page at the shared owner's
/// sample of that grid (`MeshGrid::sample`): the overlay's left half (red) and right half (blue)
/// appear where the owner places them, and nothing is painted outside the mesh.
#[test]
fn export_composites_a_dense_mesh_at_the_owner_sampled_geometry() {
    let page = [400usize, 300];
    let (cols, rows) = (33usize, 33usize);
    let mesh = TypingOverlayDeformMesh::new(cols, rows, bowed_grid_points(cols, rows, [40.0, 30.0], [300.0, 200.0]), page)
        .expect("valid 33x33");
    let overlay_size = [16usize, 16];
    let mut overlay = Vec::with_capacity(overlay_size[0] * overlay_size[1] * 4);
    for _y in 0..overlay_size[1] {
        for x in 0..overlay_size[0] {
            overlay.extend_from_slice(if x < overlay_size[0] / 2 { &[255, 0, 0, 255] } else { &[0, 0, 255, 255] });
        }
    }
    let mut base = vec![0u8; page[0] * page[1] * 4];
    composite_overlay_mesh_over_page(&mut base, page, &overlay, overlay_size, &mesh);

    let grid = ms_models::layer_model::geometry::MeshGrid::new(cols, rows, &mesh.points_px).expect("valid 33x33");
    let pixel_at = |p: [f32; 2]| {
        // Sample points lie well inside the page, so the floor is a valid non-negative index.
        let (x, y) = (p[0].floor() as usize, p[1].floor() as usize);
        let idx = (y * page[0] + x) * 4;
        [base[idx], base[idx + 1], base[idx + 2], base[idx + 3]]
    };
    for (tu, tv) in [(0.2_f32, 0.3_f32), (0.1, 0.8), (0.35, 0.5)] {
        assert_eq!(pixel_at(grid.sample(tu, tv)), [255, 0, 0, 255], "left half at ({tu}, {tv})");
    }
    for (tu, tv) in [(0.8_f32, 0.3_f32), (0.9, 0.85), (0.65, 0.5)] {
        assert_eq!(pixel_at(grid.sample(tu, tv)), [0, 0, 255, 255], "right half at ({tu}, {tv})");
    }
    // Above the bowed top edge's middle, and outside the box: untouched.
    let top_mid = grid.sample(0.5, 0.0);
    assert_eq!(pixel_at([top_mid[0], top_mid[1] - 20.0])[3], 0, "above the bowed top edge");
    assert_eq!(pixel_at([10.0, 10.0])[3], 0, "outside the mesh");
}

// --- Layer undo / redo on the shared `LayerDoc` history (`tab/undo.rs`) ---------------------------

/// A 100×100 page drawn at zoom 1 from the scene origin (page px == scene px).
pub(in crate::tab) fn undo_test_view() -> PageView {
    PageView { page_idx: 0, image_rect: Rect::from_min_size(Pos2::ZERO, egui::vec2(100.0, 100.0)), zoom: 1.0 }
}

/// Polls the placement-save worker a structural edit dispatched until it lands (bounded): an undo is
/// refused while a text save is in flight, exactly as on the GUI thread.
fn wait_for_placement_save(layer: &mut TypingTextOverlayLayer) {
    let ctx = egui::Context::default();
    for _ in 0..1000 {
        if layer.save_rx.is_none() {
            return;
        }
        layer.poll_save_jobs(&ctx);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("the placement save did not land within 5 s");
}

/// The runtime index of the overlay `uid` on page 0.
pub(in crate::tab) fn overlay_idx_of(layer: &TypingTextOverlayLayer, uid: &str) -> usize {
    layer.overlays.iter().position(|o| o.uid == uid && o.page_idx == 0).expect("the overlay runtime")
}

#[test]
fn a_nudge_session_is_one_undo_step_and_undo_restores_runtime_and_doc() {
    let dir = std::env::temp_dir().join(format!("typ_undo_nudge_{}", std::process::id()));
    let (mut layer, doc) = layer_with_doc_text_nodes(&dir, &["ta"]);
    let idx = overlay_idx_of(&layer, "ta");
    let start = layer.overlays[idx].center_page_px;
    layer.selected_overlay_idx = Some(idx);

    // Two key presses of ONE held arrow: one keyboard move session.
    assert!(layer.nudge_selected_layer([1.0, 0.0], undo_test_view(), false));
    assert!(layer.nudge_selected_layer([1.0, 0.0], undo_test_view(), false));
    let moved = [start[0] + 2.0, start[1]];
    assert_eq!(layer.overlays[idx].center_page_px, moved);
    assert!(!layer.undo_layer_edit(undo::UndoDirection::Undo), "the gate refuses while the move session is open");
    assert_eq!(layer.overlays[idx].center_page_px, moved, "a refused undo changes nothing");

    layer.settle_layer_move();
    assert_eq!(doc_center(&doc, "ta"), moved, "the settle pushed the geometry into the doc at once");

    assert!(layer.undo_layer_edit(undo::UndoDirection::Undo));
    assert_eq!(layer.overlays[idx].center_page_px, start, "the runtime is back at the session base");
    assert_eq!(doc_center(&doc, "ta"), start, "and so is the doc");
    assert!(!doc.lock().unwrap().can_undo(), "the whole nudge sequence was ONE step");
    assert!(layer.page_projection_current(0), "the undo re-projected the page");

    assert!(layer.undo_layer_edit(undo::UndoDirection::Redo));
    assert_eq!(layer.overlays[idx].center_page_px, moved);
    assert_eq!(doc_center(&doc, "ta"), moved);

    remove_fixture_dir(&dir);
}

#[test]
fn a_pointer_move_undo_restores_the_pre_gesture_geometry() {
    let dir = std::env::temp_dir().join(format!("typ_undo_pointer_{}", std::process::id()));
    let (mut layer, doc) = layer_with_doc_text_nodes(&dir, &["ta"]);
    let idx = overlay_idx_of(&layer, "ta");
    let start = layer.overlays[idx].center_page_px;
    assert!(layer.begin_layer_move(TypingLayerMoveTarget::Overlay(idx), 0, TypingLayerMoveSource::Pointer, Some(Pos2::new(10.0, 20.0)), undo_test_view()));
    layer.drive_pointer_layer_move(TypingLayerMoveTarget::Overlay(idx), 0, Pos2::new(30.0, 35.0), undo_test_view(), true);
    layer.settle_layer_move();
    let moved = layer.overlays[idx].center_page_px;
    assert_ne!(moved, start, "fixture: the drag moved the layer");
    assert_eq!(doc_center(&doc, "ta"), moved);

    assert!(layer.undo_layer_edit(undo::UndoDirection::Undo));
    assert_eq!(layer.overlays[idx].center_page_px, start);
    assert_eq!(doc_center(&doc, "ta"), start);
    assert!(!layer.undo_layer_edit(undo::UndoDirection::Undo), "nothing left to undo");

    remove_fixture_dir(&dir);
}

#[test]
fn the_eye_toggle_is_undoable() {
    let dir = std::env::temp_dir().join(format!("typ_undo_eye_{}", std::process::id()));
    let (mut layer, doc) = layer_with_doc_text_nodes(&dir, &["ta"]);
    let idx = overlay_idx_of(&layer, "ta");
    assert!(layer.toggle_overlay_visibility(0, idx));
    assert!(!layer.overlays[idx].visible);

    assert!(layer.undo_layer_edit(undo::UndoDirection::Undo));
    assert!(layer.overlays[idx].visible, "the runtime shows the layer again");
    assert_eq!(doc.lock().unwrap().node(0, "ta").map(|n| n.visible), Some(true), "the doc node is visible again");

    remove_fixture_dir(&dir);
}

#[test]
fn a_unified_z_move_is_undoable() {
    let dir = std::env::temp_dir().join(format!("typ_undo_z_{}", std::process::id()));
    // Seeded bottom-to-top: "ta" under "tb".
    let (mut layer, _doc) = layer_with_doc_text_nodes(&dir, &["ta", "tb"]);
    let ta = overlay_idx_of(&layer, "ta");
    layer.move_overlay_in_unified_z(0, ta, true);
    assert!(layer.overlay_band_z(0, "ta", 0) > layer.overlay_band_z(0, "tb", 0), "fixture: ta was raised above tb");

    assert!(layer.undo_layer_edit(undo::UndoDirection::Undo));
    assert!(layer.overlay_band_z(0, "ta", 0) < layer.overlay_band_z(0, "tb", 0), "the undo puts ta back under tb");

    remove_fixture_dir(&dir);
}

#[test]
fn undoing_a_delete_rematerializes_the_overlay_with_its_texture() {
    let dir = std::env::temp_dir().join(format!("typ_undo_delete_{}", std::process::id()));
    let (mut layer, doc) = layer_with_doc_text_nodes(&dir, &["ta", "tb"]);
    let ta = overlay_idx_of(&layer, "ta");
    let pixels = layer.overlays[ta].source_rgba.clone();
    layer.remove_overlay(ta);
    assert!(layer.overlays.iter().all(|o| o.uid != "ta"));
    assert!(doc.lock().unwrap().node(0, "ta").is_none());
    assert!(!layer.undo_layer_edit(undo::UndoDirection::Undo), "the delete's eager save is still in flight: refused");
    wait_for_placement_save(&mut layer);

    assert!(layer.undo_layer_edit(undo::UndoDirection::Undo));
    let back = overlay_idx_of(&layer, "ta");
    assert_eq!(layer.overlays[back].source_rgba, pixels, "the runtime carries the deleted layer's pixels");
    assert!(layer.overlays[back].display_texture_stale && layer.pending_upload_set.contains(&back), "its texture is queued for upload");
    assert!(doc.lock().unwrap().node(0, "ta").is_some(), "the doc node is back");
    assert!(layer.overlay_band_z(0, "ta", 0) < layer.overlay_band_z(0, "tb", 0), "at its old Z");

    // Redo deletes it again, runtime included (a re-projection never drops runtimes by itself).
    assert!(layer.undo_layer_edit(undo::UndoDirection::Redo));
    assert!(layer.overlays.iter().all(|o| o.uid != "ta"));
    assert!(doc.lock().unwrap().node(0, "ta").is_none());

    remove_fixture_dir(&dir);
}

#[test]
fn a_stale_projection_never_writes_placement_into_the_doc() {
    // ARCHITECTURE §12: the runtime writes placement into the doc only while its projection of the
    // page is current; otherwise the doc wins and the page is re-projected first.
    let dir = std::env::temp_dir().join(format!("typ_undo_stale_{}", std::process::id()));
    let (mut layer, doc) = layer_with_doc_text_nodes(&dir, &["ta", "tb"]);
    let ta = overlay_idx_of(&layer, "ta");
    let doc_wins = ms_models::layer_model::manifest::TransformRec { cx: 70.0, cy: 70.0, rotation: 0.0, scale: 1.0 };
    // A doc edit behind the runtime's back (the PS tab, or an undo): the page revision moves.
    doc.lock().unwrap().set_transform(0, "ta", doc_wins);
    assert!(!layer.page_projection_current(0), "fixture: the projection is stale");
    // The runtime still holds older geometry it would otherwise push.
    layer.overlays[ta].center_page_px = [5.0, 5.0];

    layer.sync_overlay_state_into_doc();
    assert_eq!(doc_center(&doc, "ta"), [70.0, 70.0], "the deferred placement sync skipped the stale page");

    // The doc funnel re-projects first, so a structural edit of ANOTHER layer neither writes the stale
    // geometry nor leaves the runtime showing it.
    let tb = overlay_idx_of(&layer, "tb");
    assert!(layer.toggle_overlay_visibility(0, tb));
    assert_eq!(doc_center(&doc, "ta"), [70.0, 70.0], "the funnel's reconcile did not overwrite the doc");
    assert_eq!(layer.overlays[ta].center_page_px, [70.0, 70.0], "the runtime was re-projected from the doc");
    assert!(layer.page_projection_current(0));

    remove_fixture_dir(&dir);
}

#[test]
fn the_undo_gate_refuses_while_an_edit_is_in_flight() {
    let mut layer = TypingTextOverlayLayer::default();
    assert_eq!(layer.undo_blocker(), None);
    layer.move_session = Some(TypingLayerMoveSession {
        target: TypingLayerMoveTarget::Overlay(0),
        page_idx: 0,
        source: TypingLayerMoveSource::Pointer,
        base: TypingLayerMoveBase::Center([0.0, 0.0]),
        page_size_px: [100, 100],
        pointer_start_scene: Some(Pos2::ZERO),
        delta_page_px: [0.0, 0.0],
        snap_applied: false,
        strict_pixel_movement: false,
        has_changes: false,
        undo_before: None,
    });
    assert!(layer.undo_blocker().is_some());
    assert!(!layer.undo_layer_edit(undo::UndoDirection::Undo));
    layer.move_session = None;
    let (_tx, rx) = mpsc::channel::<Result<(), String>>();
    layer.save_rx = Some(rx);
    assert!(layer.undo_blocker().is_some(), "an in-flight text save blocks too");
    assert!(!layer.undo_layer_edit(undo::UndoDirection::Redo));
}

#[test]
fn every_undo_kind_has_a_localized_label() {
    use ms_models::layer_model::history::LayerEditKind;
    let _locale = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().expect("locale lock");
    ms_i18n::set_locale(&ms_i18n::LocaleTag::english()).expect("embedded English catalog installs");
    let kinds = [
        LayerEditKind::Geometry,
        LayerEditKind::Visibility,
        LayerEditKind::Opacity,
        LayerEditKind::MaskClip,
        LayerEditKind::GroupVisibility,
        LayerEditKind::GroupOpacity,
        LayerEditKind::ZOrder,
        LayerEditKind::AddLayer,
        LayerEditKind::DeleteLayer,
        LayerEditKind::RasterPixels,
        LayerEditKind::SurfaceParams,
    ];
    for kind in kinds {
        let label = undo::layer_edit_kind_label(kind);
        assert!(!label.starts_with("typing."), "{kind:?} has a catalog entry, got {label}");
    }
}

#[test]
fn a_raster_wheel_gesture_is_recorded_only_while_its_projection_is_current() {
    use ms_models::layer_model::manifest::TransformRec;
    let doc = Arc::new(Mutex::new(doc_with_grouped_raster_and_texts()));
    let mut layer = TypingTextOverlayLayer::default();
    layer.sync_from_doc(0, &doc.lock().unwrap());
    layer.set_layer_doc(Arc::clone(&doc));
    let r_idx = layer.raster_layers_by_page[&0].iter().position(|l| l.uid == "r").expect("raster r");
    layer.select_raster(0, r_idx);
    let rotated = TransformRec { cx: 1.0, cy: 1.0, rotation: 0.5, scale: 1.0 };

    // A notch through the doc funnel keeps the projection current: the gesture is recorded.
    layer.note_wheel_geometry_change(0.0);
    assert!(layer.route_to_doc(0, |d| d.set_transform(0, "r", rotated)));
    layer.settle_geometry_stream();
    assert!(doc.lock().unwrap().can_undo(), "a current gesture is one step");

    // Another tab edits the same raster after the notch: the page is stale, the doc's newer step wins
    // and the gesture is dropped instead of being recorded out of order.
    let mut fresh = TypingTextOverlayLayer::default();
    let doc2 = Arc::new(Mutex::new(doc_with_grouped_raster_and_texts()));
    fresh.sync_from_doc(0, &doc2.lock().unwrap());
    fresh.set_layer_doc(Arc::clone(&doc2));
    fresh.select_raster(0, r_idx);
    fresh.note_wheel_geometry_change(0.0);
    assert!(fresh.route_to_doc(0, |d| d.set_transform(0, "r", rotated)));
    doc2.lock().unwrap().set_transform(0, "r", TransformRec { cx: 9.0, cy: 9.0, rotation: 0.5, scale: 1.0 });
    fresh.settle_geometry_stream();
    assert!(!doc2.lock().unwrap().can_undo(), "a stale gesture is not recorded");
}

#[test]
fn leaving_the_tab_records_an_open_wheel_gesture() {
    let dir = std::env::temp_dir().join(format!("typ_undo_wheel_leave_{}", std::process::id()));
    let (mut layer, doc) = layer_with_doc_text_nodes(&dir, &["ta"]);
    let idx = overlay_idx_of(&layer, "ta");
    layer.selected_overlay_idx = Some(idx);
    layer.note_wheel_geometry_change(0.0);
    // The notch: runtime-only, as `rotate_selected_overlay_by_wheel` leaves it.
    layer.overlays[idx].angle_deg = 10.0;
    layer.mark_placement_save_dirty();

    layer.flush_text_layers_if_dirty(TypingSaveFlushReason::TabLeave);
    let guard = doc.lock().unwrap();
    assert!(guard.can_undo(), "the wheel gesture became one step at tab leave");
    let rotation = guard.node(0, "ta").map(|n| n.transform.rotation).expect("ta node");
    assert!((rotation - 10.0_f32.to_radians()).abs() < 1e-6, "and its geometry reached the doc");
    drop(guard);

    remove_fixture_dir(&dir);
}

#[test]
fn a_deleted_overlay_comes_back_with_its_unsaved_placement() {
    // The delete snapshot is taken after the doc funnel reconciled the runtime's not-yet-pushed
    // placement (a visibility-limit clamp lives only in the runtime until the deferred save).
    let dir = std::env::temp_dir().join(format!("typ_undo_delete_unsaved_{}", std::process::id()));
    let (mut layer, doc) = layer_with_doc_text_nodes(&dir, &["ta"]);
    let idx = overlay_idx_of(&layer, "ta");
    layer.overlays[idx].center_page_px = [33.0, 44.0];
    layer.mark_placement_save_dirty();
    layer.remove_overlay(idx);
    wait_for_placement_save(&mut layer);

    assert!(layer.undo_layer_edit(undo::UndoDirection::Undo));
    let back = overlay_idx_of(&layer, "ta");
    assert_eq!(layer.overlays[back].center_page_px, [33.0, 44.0], "the runtime is back where the user saw it");
    assert_eq!(doc_center(&doc, "ta"), [33.0, 44.0]);

    remove_fixture_dir(&dir);
}
