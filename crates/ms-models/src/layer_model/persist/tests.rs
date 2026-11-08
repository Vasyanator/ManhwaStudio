/*
File: models/layer_model/persist/tests.rs

Purpose:
Unit tests of the layer persistence: raster / text / structural writers and loaders, `ManifestTxn`
atomicity and elision, staging fallback and the project merge. Moved verbatim from the former
single-file `persist.rs`.
*/

use super::*;
use super::png::write_png;
use crate::layer_model::manifest::{
    CenteringFrameRec, DeformRec, LAYERS_SCHEMA_VERSION, LayerKindRec, TextCentersRec, TransformRec,
};
use eframe::egui::Color32;
use std::fs;

fn img(size: [usize; 2], c: Color32) -> ColorImage {
    ColorImage::filled(size, c)
}

/// Minimal `TextPayloadOut` for test setup (the production text writer is `write_page_text_payload`).
fn text_payload_out(uid: &str, z: u32, layer_idx: u32, pinned: bool) -> TextPayloadOut {
    TextPayloadOut {
        uid: uid.into(),
        name: uid.into(),
        z,
        layer_idx,
        pinned,
        visible: true,
        opacity: 1.0,
        group_uid: None,
        pinned_by_group: false,
        payload_uid: uid.into(),
        render_data: serde_json::Value::Null,
        is_image: false,
        transform: TransformRec {
            cx: 0.0,
            cy: 0.0,
            rotation: 0.0,
            scale: 1.0,
        },
        deform: None,
        rendered_file: None,
        mask_clip: None,
        text_centers: None,
        centering_frame: None,
    }
}

#[test]
fn round_trips_raster_layers() {
    let dir = std::env::temp_dir().join(format!("ml_layers_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);

    let red = img([4, 3], Color32::from_rgba_unmultiplied(200, 10, 10, 255));
    let blue = img([2, 2], Color32::from_rgba_unmultiplied(0, 0, 255, 128));
    let outs = vec![
        RasterLayerOut {
            uid: "uid-a".into(),
            name: "Слой 1".into(),
            visible: true,
            opacity: 1.0,
            transform: TransformRec {
                cx: 2.0,
                cy: 1.5,
                rotation: 0.0,
                scale: 1.0,
            },
            deform: None,
            group_uid: Some("grp-1".into()),
            image: Some(&red),
            image_size: red.size,
            pixels_dirty: true,
            mask_clip: None,
        },
        RasterLayerOut {
            uid: "uid-b".into(),
            name: "Слой 2".into(),
            visible: false,
            opacity: 0.5,
            transform: TransformRec {
                cx: 10.0,
                cy: 20.0,
                rotation: 0.25,
                scale: 2.0,
            },
            deform: None,
            group_uid: None,
            image: Some(&blue),
            image_size: blue.size,
            pixels_dirty: true,
            mask_clip: None,
        },
    ];
    let groups = vec![GroupMeta {
        uid: "grp-1".into(),
        name: "Группа".into(),
        visible: false,
        opacity: 0.25,
        collapsed: false,
    }];
    save_page_rasters(&dir, 0, &outs, &groups, &[]).unwrap();

    let loaded = load_page_rasters(&dir, None, 0).unwrap();
    assert_eq!(loaded.layers.len(), 2);
    assert_eq!(loaded.layers[0].uid, "uid-a");
    assert_eq!(loaded.layers[0].group_uid.as_deref(), Some("grp-1"));
    assert_eq!(loaded.layers[0].image.size, [4, 3]);
    assert_eq!(loaded.layers[1].uid, "uid-b");
    assert!(loaded.layers[1].group_uid.is_none());
    assert!(!loaded.layers[1].visible);
    assert!((loaded.layers[1].opacity - 0.5).abs() < 1e-6);
    assert!((loaded.layers[1].transform.scale - 2.0).abs() < 1e-6);
    assert_eq!(loaded.groups.len(), 1);
    assert_eq!(loaded.groups[0].uid, "grp-1");
    assert!(!loaded.groups[0].visible);
    assert!((loaded.groups[0].opacity - 0.25).abs() < 1e-6);

    // Explicitly removing all layers and groups prunes the page and its PNGs. (An empty `layers`
    // with no `removed_uids` would PRESERVE the rasters as unowned — deletions must be explicit.)
    save_page_rasters(
        &dir,
        0,
        &[],
        &[],
        &["uid-a".to_string(), "uid-b".to_string()],
    )
    .unwrap();
    assert!(load_page_rasters(&dir, None, 0).unwrap().layers.is_empty());
    let pngs = fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".png"))
        .count();
    assert_eq!(pngs, 0, "orphan PNGs should be pruned");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn round_trips_raster_deform_mesh() {
    let dir = std::env::temp_dir().join(format!("ml_deform_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);

    let red = img([4, 3], Color32::from_rgba_unmultiplied(200, 10, 10, 255));
    // A 2x2 mesh skewed off the affine quad: the loader must preserve these exact points.
    let mesh = DeformRec {
        cols: 2,
        rows: 2,
        points_px: vec![[1.0, 2.0], [30.0, 3.0], [2.0, 40.0], [33.0, 44.0]],
    };
    let outs = vec![RasterLayerOut {
        uid: "uid-deform".into(),
        name: "Деформ".into(),
        visible: true,
        opacity: 1.0,
        transform: TransformRec {
            cx: 2.0,
            cy: 1.5,
            rotation: 0.0,
            scale: 1.0,
        },
        deform: Some(mesh.clone()),
        group_uid: None,
        image: Some(&red),
        image_size: red.size,
        pixels_dirty: true,
        mask_clip: None,
    }];
    save_page_rasters(&dir, 0, &outs, &[], &[]).unwrap();

    let loaded = load_page_rasters(&dir, None, 0).unwrap();
    assert_eq!(loaded.layers.len(), 1);
    let got = loaded.layers[0]
        .deform
        .as_ref()
        .expect("deform round-trips");
    assert_eq!(got.cols, 2);
    assert_eq!(got.rows, 2);
    assert_eq!(got.points_px, mesh.points_px);

    // A raster with no deform must still load as None (no spurious mesh).
    let blue = img([2, 2], Color32::from_rgba_unmultiplied(0, 0, 255, 255));
    save_page_rasters(
        &dir,
        0,
        &[RasterLayerOut {
            uid: "uid-deform".into(),
            name: "Деформ".into(),
            visible: true,
            opacity: 1.0,
            transform: TransformRec {
                cx: 1.0,
                cy: 1.0,
                rotation: 0.0,
                scale: 1.0,
            },
            deform: None,
            group_uid: None,
            image: Some(&blue),
            image_size: blue.size,
            pixels_dirty: true,
            mask_clip: None,
        }],
        &[],
        &[],
    )
    .unwrap();
    let loaded = load_page_rasters(&dir, None, 0).unwrap();
    assert!(
        loaded.layers[0].deform.is_none(),
        "cleared deform stays None"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn raster_mask_clip_round_trips_and_is_preserved_for_non_owning_writers() {
    let dir = std::env::temp_dir().join(format!("ml_raster_clip_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let pic = img([2, 2], Color32::WHITE);

    // Save a raster with mask_clip = Some(true): it must round-trip.
    save_page_rasters(
        &dir,
        0,
        &[RasterLayerOut {
            uid: "r".into(),
            name: "R".into(),
            visible: true,
            opacity: 1.0,
            transform: TransformRec {
                cx: 1.0,
                cy: 1.0,
                rotation: 0.0,
                scale: 1.0,
            },
            deform: None,
            group_uid: None,
            image: Some(&pic),
            image_size: pic.size,
            pixels_dirty: true,
            mask_clip: Some(true),
        }],
        &[],
        &[],
    )
    .unwrap();
    let loaded = load_page_rasters(&dir, None, 0).unwrap();
    assert_eq!(
        loaded.layers[0].mask_clip,
        Some(true),
        "mask_clip round-trips"
    );

    // A NON-owning writer (mask_clip: None, e.g. PS) must PRESERVE the on-disk Some(true).
    save_page_rasters(
        &dir,
        0,
        &[RasterLayerOut {
            uid: "r".into(),
            name: "R".into(),
            visible: true,
            opacity: 1.0,
            transform: TransformRec {
                cx: 9.0,
                cy: 9.0,
                rotation: 0.0,
                scale: 1.0,
            },
            deform: None,
            group_uid: None,
            image: Some(&pic),
            image_size: pic.size,
            pixels_dirty: false,
            mask_clip: None,
        }],
        &[],
        &[],
    )
    .unwrap();
    let loaded = load_page_rasters(&dir, None, 0).unwrap();
    assert_eq!(
        loaded.layers[0].mask_clip,
        Some(true),
        "None-writer preserved the on-disk clip"
    );

    // An OWNING writer can clear it to Some(false).
    save_page_rasters(
        &dir,
        0,
        &[RasterLayerOut {
            uid: "r".into(),
            name: "R".into(),
            visible: true,
            opacity: 1.0,
            transform: TransformRec {
                cx: 9.0,
                cy: 9.0,
                rotation: 0.0,
                scale: 1.0,
            },
            deform: None,
            group_uid: None,
            image: Some(&pic),
            image_size: pic.size,
            pixels_dirty: false,
            mask_clip: Some(false),
        }],
        &[],
        &[],
    )
    .unwrap();
    let loaded = load_page_rasters(&dir, None, 0).unwrap();
    assert_eq!(
        loaded.layers[0].mask_clip,
        Some(false),
        "owning writer set it off"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn raster_and_text_nodes_coexist_without_clobbering() {
    let dir = std::env::temp_dir().join(format!("ml_coexist_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);

    let img = img([3, 3], Color32::WHITE);
    let raster = || RasterLayerOut {
        uid: "r1".into(),
        name: "R".into(),
        visible: true,
        opacity: 1.0,
        transform: TransformRec {
            cx: 1.5,
            cy: 1.5,
            rotation: 0.0,
            scale: 1.0,
        },
        deform: None,
        group_uid: None,
        image: Some(&img),
        image_size: img.size,
        pixels_dirty: true,
        mask_clip: None,
    };
    save_page_rasters(&dir, 0, &[raster()], &[], &[]).unwrap();

    // Writing text nodes (the production inline writer) preserves the raster node.
    let mut t1 = text_payload_out("t1", 5, 0, false);
    t1.payload_uid = "ov-1".into();
    write_page_text_payload(&dir, None, 0, &[t1]).unwrap();
    assert_eq!(load_page_rasters(&dir, None, 0).unwrap().layers.len(), 1);
    let texts = load_page_text_nodes(&dir, None, 0).unwrap();
    assert_eq!(texts.len(), 1);
    assert_eq!(texts[0].payload_uid, "ov-1");

    // Re-saving rasters preserves the text node...
    save_page_rasters(&dir, 0, &[raster()], &[], &[]).unwrap();
    assert_eq!(load_page_text_nodes(&dir, None, 0).unwrap().len(), 1);

    // ...and clearing text nodes preserves the raster.
    write_page_text_payload(&dir, None, 0, &[]).unwrap();
    assert_eq!(load_page_text_nodes(&dir, None, 0).unwrap().len(), 0);
    assert_eq!(load_page_rasters(&dir, None, 0).unwrap().layers.len(), 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn write_page_text_payload_round_trips_inline_and_preserves_raster() {
    let dir = std::env::temp_dir().join(format!("ml_textpayload_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);

    // Seed a raster on the page; the text payload write must not drop it.
    let pic = img([3, 3], Color32::WHITE);
    save_page_rasters(
        &dir,
        0,
        &[RasterLayerOut {
            uid: "r1".into(),
            name: "R".into(),
            visible: true,
            opacity: 1.0,
            transform: TransformRec {
                cx: 1.5,
                cy: 1.5,
                rotation: 0.0,
                scale: 1.0,
            },
            deform: None,
            group_uid: None,
            image: Some(&pic),
            image_size: pic.size,
            pixels_dirty: true,
            mask_clip: None,
        }],
        &[],
        &[],
    )
    .unwrap();

    let mesh = DeformRec {
        cols: 2,
        rows: 2,
        points_px: vec![[0.0, 0.0], [5.0, 1.0], [1.0, 6.0], [7.0, 8.0]],
    };
    write_page_text_payload(
        &dir,
        None,
        0,
        &[TextPayloadOut {
            uid: "t1".into(),
            name: "T".into(),
            z: 9,
            layer_idx: 2,
            pinned: true,
            visible: false,
            opacity: 0.6,
            group_uid: None,
            pinned_by_group: false,
            payload_uid: "t1".into(),
            render_data: serde_json::json!({ "text": "Hi" }),
            is_image: false,
            transform: TransformRec {
                cx: 12.0,
                cy: 34.0,
                rotation: 0.4,
                scale: 2.0,
            },
            deform: Some(mesh.clone()),
            rendered_file: Some("ps_p0000_t1_text.png".into()),
            mask_clip: Some(true),
            text_centers: Some(TextCentersRec {
                mean: Some([3.5, 4.5]),
                median: Some([5.25, 6.75]),
            }),
            centering_frame: Some(CenteringFrameRec {
                cx: 12.0,
                cy: 34.0,
                half_w: 40.0,
                half_h: 25.0,
            }),
        }],
    )
    .unwrap();

    // Raster survives.
    assert_eq!(
        load_page_rasters(&dir, None, 0).unwrap().layers.len(),
        1,
        "raster preserved"
    );

    // Text node reloads with full inline payload.
    let texts = load_page_text_nodes(&dir, None, 0).unwrap();
    assert_eq!(texts.len(), 1);
    let t = &texts[0];
    assert_eq!(t.uid, "t1");
    assert!(t.pinned, "pin persisted");
    assert!(!t.visible);
    assert!((t.opacity - 0.6).abs() < 1e-6);
    let inline = t.inline.as_ref().expect("inline payload present");
    assert_eq!(inline.render_data["text"], "Hi");
    assert_eq!(
        inline.rendered_file.as_deref(),
        Some("ps_p0000_t1_text.png")
    );
    assert_eq!(inline.mask_clip, Some(true));
    let tr = inline.transform.expect("inline transform");
    assert!((tr.cx - 12.0).abs() < 1e-4);
    assert!(
        (tr.rotation - 0.4).abs() < 1e-5,
        "rotation stored as radians, no deg conversion"
    );
    assert_eq!(inline.deform.as_ref().unwrap().points_px, mesh.points_px);
    // Schema v4 centering-assist state.
    let centers = inline.text_centers.expect("centers round-trip");
    assert_eq!(centers.mean, Some([3.5, 4.5]));
    assert_eq!(centers.median, Some([5.25, 6.75]));
    let frame = inline.centering_frame.expect("centering frame round-trips");
    assert!((frame.cx - 12.0).abs() < 1e-4);
    assert!((frame.cy - 34.0).abs() < 1e-4);
    assert!((frame.half_w - 40.0).abs() < 1e-4);
    assert!((frame.half_h - 25.0).abs() < 1e-4);

    // A second write that drops the text node preserves the raster (kind-filter both ways).
    write_page_text_payload(&dir, None, 0, &[]).unwrap();
    assert_eq!(
        load_page_text_nodes(&dir, None, 0).unwrap().len(),
        0,
        "text node cleared"
    );
    assert_eq!(
        load_page_rasters(&dir, None, 0).unwrap().layers.len(),
        1,
        "raster still preserved"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn text_payload_image_marker_round_trips_and_text_omits_json_key() {
    let dir = std::env::temp_dir().join(format!("ml_text_image_marker_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);

    let mut image_payload = text_payload_out("image", 0, 0, false);
    image_payload.is_image = true;
    write_page_text_payload(&dir, None, 0, &[image_payload]).unwrap();
    let image_manifest = read_manifest(&dir.join(MANIFEST_FILE))
        .unwrap()
        .expect("image manifest was written");
    assert_eq!(
        image_manifest.pages[0].tree[0].overlay_is_image,
        Some(true),
        "image marker survives manifest decode"
    );
    let image_nodes = load_page_text_nodes(&dir, None, 0).unwrap();
    assert_eq!(
        image_nodes[0].inline.as_ref().map(|inline| inline.is_image),
        Some(true),
        "decoded image payload: {:?}",
        image_nodes[0].inline
    );

    let text_payload = text_payload_out("text", 0, 0, false);
    write_page_text_payload(&dir, None, 0, &[text_payload]).unwrap();
    let manifest = read_manifest(&dir.join(MANIFEST_FILE))
        .unwrap()
        .expect("manifest was written");
    let text_record = manifest
        .page(0)
        .and_then(|page| page.tree.iter().find(|record| record.uid == "text"))
        .expect("text record was written");
    assert_eq!(
        text_record.overlay_is_image, None,
        "text omits the additive JSON key"
    );
    let text_nodes = load_page_text_nodes(&dir, None, 0).unwrap();
    assert!(
        !text_nodes[0]
            .inline
            .as_ref()
            .is_some_and(|inline| inline.is_image)
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn centering_state_omits_json_keys_when_absent_and_normalizes_an_empty_measurement() {
    // Mirrors `text_payload_image_marker_round_trips_and_text_omits_json_key` for the two schema-v4
    // fields: an absent value must not appear in `layers.json` at all (the `skip_serializing_if`
    // contract), and a measurement that produced NEITHER center must be normalized to absent rather
    // than written as an empty object — otherwise "measured nothing" and "never measured" would be
    // two distinguishable on-disk states for the same runtime meaning.
    let dir = std::env::temp_dir().join(format!("ml_centering_omit_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);

    let mut empty_measurement = text_payload_out("t", 0, 0, false);
    // A null `render_data` reads back as "no inline payload" (see `load_page_text_nodes`), so give
    // the node real params — this test is about the two centering fields, not the inline gate.
    empty_measurement.render_data = serde_json::json!({ "text": "hi" });
    empty_measurement.text_centers = Some(TextCentersRec {
        mean: None,
        median: None,
    });
    write_page_text_payload(&dir, None, 0, &[empty_measurement]).unwrap();

    let raw = fs::read_to_string(dir.join(MANIFEST_FILE)).expect("manifest written");
    assert!(
        !raw.contains("text_centers"),
        "an all-None measurement must omit the key entirely: {raw}"
    );
    assert!(
        !raw.contains("centering_frame"),
        "an absent frame must omit the key entirely: {raw}"
    );

    let manifest = read_manifest(&dir.join(MANIFEST_FILE))
        .unwrap()
        .expect("manifest reads back");
    let rec = manifest
        .page(0)
        .and_then(|page| page.tree.iter().find(|r| r.uid == "t"))
        .expect("text record written");
    assert!(rec.text_centers.is_none());
    assert!(rec.centering_frame.is_none());

    let nodes = load_page_text_nodes(&dir, None, 0).unwrap();
    let inline = nodes[0].inline.as_ref().expect("inline payload");
    assert!(inline.text_centers.is_none(), "decoded as never-measured");
    assert!(inline.centering_frame.is_none());

    // A HALF measurement (only one center) is real data and MUST be written.
    let mut half = text_payload_out("t", 0, 0, false);
    half.render_data = serde_json::json!({ "text": "hi" });
    half.text_centers = Some(TextCentersRec {
        mean: None,
        median: Some([1.5, 2.5]),
    });
    write_page_text_payload(&dir, None, 0, &[half]).unwrap();
    let nodes = load_page_text_nodes(&dir, None, 0).unwrap();
    let centers = nodes[0]
        .inline
        .as_ref()
        .and_then(|inline| inline.text_centers)
        .expect("a half measurement is kept");
    assert_eq!(centers.mean, None, "the unmeasured half stays absent");
    assert_eq!(centers.median, Some([1.5, 2.5]));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn band_order_reassigns_z_and_pins_text() {
    use crate::layer_model::ordering::Band;
    let dir = std::env::temp_dir().join(format!("ml_band_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);

    let img = img([2, 2], Color32::WHITE);
    save_page_rasters(
        &dir,
        0,
        &[RasterLayerOut {
            uid: "r1".into(),
            name: "R".into(),
            visible: true,
            opacity: 1.0,
            transform: TransformRec {
                cx: 1.0,
                cy: 1.0,
                rotation: 0.0,
                scale: 1.0,
            },
            deform: None,
            group_uid: None,
            image: Some(&img),
            image_size: img.size,
            pixels_dirty: true,
            mask_clip: None,
        }],
        &[],
        &[],
    )
    .unwrap();
    // FULLY-MANUAL UNIFIED Z: a written text is ALWAYS pinned-with-explicit-Z (no auto-Y TextGroup),
    // so `page_bands` emits a `PinnedText` band — interleaved with the raster like any other band.
    write_page_text_payload(&dir, None, 0, &[text_payload_out("t1", 0, 0, false)]).unwrap();
    let texts = load_page_text_nodes(&dir, None, 0).unwrap();
    assert!(
        texts[0].pinned,
        "text is pinned-with-explicit-Z (no text group)"
    );
    let bands = load_page_bands(&dir, None, 0);
    assert_eq!(
        bands.len(),
        2,
        "raster + pinned-text bands, no TextGroup band"
    );
    assert!(
        !bands.iter().any(|b| matches!(b, Band::TextGroup { .. })),
        "no TextGroup band is ever produced"
    );

    // Put the text BELOW the raster.
    save_page_band_order(
        &dir,
        0,
        &[
            BandRef::PinnedText("t1".into()),
            BandRef::Raster("r1".into()),
        ],
    )
    .unwrap();
    let bands = load_page_bands(&dir, None, 0);
    assert!(
        matches!(&bands[0], Band::PinnedText { uid, .. } if uid == "t1"),
        "text below raster"
    );
    assert!(matches!(&bands[1], Band::Raster { uid, .. } if uid == "r1"));

    // Move the text back ABOVE the raster.
    save_page_band_order(
        &dir,
        0,
        &[
            BandRef::Raster("r1".into()),
            BandRef::PinnedText("t1".into()),
        ],
    )
    .unwrap();
    let texts = load_page_text_nodes(&dir, None, 0).unwrap();
    assert_eq!(texts.len(), 1);
    assert!(texts[0].pinned, "text stays pinned");
    let bands = load_page_bands(&dir, None, 0);
    assert!(matches!(bands.first(), Some(Band::Raster { uid, .. }) if uid == "r1"));
    assert!(matches!(bands.last(), Some(Band::PinnedText { uid, .. }) if uid == "t1"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn single_text_move_in_unified_z_round_trips() {
    // PART 1/2: moving ONE text up/down one step in the unified band-Z round-trips on disk, and the
    // order both tabs read back (`load_page_bands`) reflects exactly the move — text and raster share
    // one Z axis, every text is its own band.
    use crate::layer_model::ordering::Band;
    let dir = std::env::temp_dir().join(format!("ml_textmove_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let pic = img([2, 2], Color32::WHITE);
    save_page_rasters(
        &dir,
        0,
        &[RasterLayerOut {
            uid: "r0".into(),
            name: "R".into(),
            visible: true,
            opacity: 1.0,
            transform: TransformRec {
                cx: 1.0,
                cy: 1.0,
                rotation: 0.0,
                scale: 1.0,
            },
            deform: None,
            group_uid: None,
            image: Some(&pic),
            image_size: pic.size,
            pixels_dirty: true,
            mask_clip: None,
        }],
        &[],
        &[],
    )
    .unwrap();
    // Two texts written (both pinned now); seed the order r0, t0, t1 (bottom-to-top).
    write_page_text_payload(
        &dir,
        None,
        0,
        &[
            text_payload_out("t0", 0, 0, false),
            text_payload_out("t1", 0, 0, false),
        ],
    )
    .unwrap();
    save_page_band_order(
        &dir,
        0,
        &[
            BandRef::Raster("r0".into()),
            BandRef::PinnedText("t0".into()),
            BandRef::PinnedText("t1".into()),
        ],
    )
    .unwrap();
    let band_uids = |bands: &[Band]| -> Vec<String> {
        bands
            .iter()
            .map(|b| match b {
                Band::Raster { uid, .. } | Band::PinnedText { uid, .. } | Band::Surface { uid, .. } => uid.clone(),
                Band::TextGroup { layer_idx, .. } => format!("group{layer_idx}"),
            })
            .collect()
    };
    assert_eq!(
        band_uids(&load_page_bands(&dir, None, 0)),
        vec!["r0", "t0", "t1"]
    );

    // Move t0 UP one step (swap with t1): order becomes r0, t1, t0.
    save_page_band_order(
        &dir,
        0,
        &[
            BandRef::Raster("r0".into()),
            BandRef::PinnedText("t1".into()),
            BandRef::PinnedText("t0".into()),
        ],
    )
    .unwrap();
    assert_eq!(
        band_uids(&load_page_bands(&dir, None, 0)),
        vec!["r0", "t1", "t0"],
        "single text moved up"
    );

    // A subsequent text flush PRESERVES the reordered Z (merge_preserved_text_fields keeps pinned Z).
    write_page_text_payload(
        &dir,
        None,
        0,
        &[
            text_payload_out("t0", 0, 0, false),
            text_payload_out("t1", 0, 0, false),
        ],
    )
    .unwrap();
    assert_eq!(
        band_uids(&load_page_bands(&dir, None, 0)),
        vec!["r0", "t1", "t0"],
        "reorder survives a text flush"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn merge_unsaved_layers_preserves_committed_only_pages() {
    // Bug B (ВВД/13 truncation) regression: the committed `layers.json` has MORE pages than the
    // unsaved staging one (the eager migration wrote all pages to committed; the doc session only
    // touched some). The save-to-project merge must KEEP every committed-only page and apply the
    // unsaved edits — NOT file-overwrite committed with the smaller unsaved manifest.
    let root = std::env::temp_dir().join(format!("ml_merge_layers_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let committed = root.join("layers");
    let unsaved = root.join("layers_unsaved");
    let pic = img([2, 2], Color32::WHITE);
    let raster = |uid: &str| RasterLayerOut {
        uid: uid.into(),
        name: uid.into(),
        visible: true,
        opacity: 1.0,
        transform: TransformRec {
            cx: 1.0,
            cy: 1.0,
            rotation: 0.0,
            scale: 1.0,
        },
        deform: None,
        group_uid: None,
        image: Some(&pic),
        image_size: pic.size,
        pixels_dirty: true,
        mask_clip: None,
    };
    // COMMITTED: rasters on pages 0..5 (like the migration writing every page).
    for p in 0..5 {
        save_page_rasters(&committed, p, &[raster(&format!("c{p}"))], &[], &[]).unwrap();
    }
    // UNSAVED: only page 0 visited/edited (a NEW raster).
    save_page_rasters(&unsaved, 0, &[raster("edited0")], &[], &[]).unwrap();

    let owned: HashSet<usize> = [0].into_iter().collect();
    let wrote = merge_unsaved_layers_into_committed(&committed, &unsaved, &owned).unwrap();
    assert!(wrote);

    let m = read_manifest(&committed.join("layers.json"))
        .unwrap()
        .unwrap();
    let mut pages: Vec<usize> = m.pages.iter().map(|p| p.img_idx).collect();
    pages.sort_unstable();
    assert_eq!(
        pages,
        vec![0, 1, 2, 3, 4],
        "all committed pages survive (no truncation)"
    );
    // Page 0 reflects the unsaved edit (its raster set replaced the committed page).
    let p0 = m.page(0).unwrap();
    assert!(
        p0.tree.iter().any(|r| r.uid == "edited0"),
        "page 0 got the unsaved edit"
    );
    assert!(
        !p0.tree.iter().any(|r| r.uid == "c0"),
        "page 0 = the unsaved version (committed replaced)"
    );
    // Pages 1..5 keep their committed-only rasters.
    for p in 1..5 {
        assert!(
            m.page(p)
                .unwrap()
                .tree
                .iter()
                .any(|r| r.uid == format!("c{p}")),
            "committed-only page {p} preserved"
        );
    }

    // No unsaved manifest → no-op (committed untouched).
    let empty_unsaved = root.join("empty");
    assert!(!merge_unsaved_layers_into_committed(&committed, &empty_unsaved, &owned).unwrap());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn merge_preserves_committed_text_on_unowned_raster_only_edit() {
    // DROP TRAP (HIGH data loss): a committed page has TEXT + a raster. The session edits only the
    // RASTER on it (e.g. a PS band reorder) WITHOUT ever loading that page's text into the doc, so
    // staging has the raster but NO text. With ownership, the merge must PRESERVE the committed text
    // (the page is NOT in `owned_text_pages`) — not drop it.
    let root = std::env::temp_dir().join(format!("ml_merge_droptrap_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let committed = root.join("layers");
    let unsaved = root.join("layers_unsaved");
    let pic = img([2, 2], Color32::WHITE);
    let raster = |uid: &str| RasterLayerOut {
        uid: uid.into(),
        name: uid.into(),
        visible: true,
        opacity: 1.0,
        transform: TransformRec {
            cx: 1.0,
            cy: 1.0,
            rotation: 0.0,
            scale: 1.0,
        },
        deform: None,
        group_uid: None,
        image: Some(&pic),
        image_size: pic.size,
        pixels_dirty: true,
        mask_clip: None,
    };
    // COMMITTED page 0: a raster + a text overlay.
    save_page_rasters(&committed, 0, &[raster("r0")], &[], &[]).unwrap();
    write_page_text_payload(&committed, None, 0, &[text_payload_out("t0", 0, 0, false)])
        .unwrap();
    assert_eq!(load_page_text_nodes(&committed, None, 0).unwrap().len(), 1);

    // UNSAVED page 0: only a raster edit (no text — the page's text was never loaded into the doc).
    save_page_rasters(&unsaved, 0, &[raster("r0_moved")], &[], &[]).unwrap();

    // Page 0 is NOT owned (text not loaded this session).
    let owned: HashSet<usize> = HashSet::new();
    merge_unsaved_layers_into_committed(&committed, &unsaved, &owned).unwrap();

    // The committed text SURVIVES; the raster edit applied.
    let texts = load_page_text_nodes(&committed, None, 0).unwrap();
    assert_eq!(
        texts.len(),
        1,
        "committed text preserved on an unowned raster-only edit"
    );
    assert_eq!(texts[0].uid, "t0");
    let m = read_manifest(&committed.join("layers.json"))
        .unwrap()
        .unwrap();
    assert!(
        m.page(0).unwrap().tree.iter().any(|r| r.uid == "r0_moved"),
        "raster edit applied"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn unowned_page_with_empty_committed_text_drops_stale_unsaved_text() -> Result<(), String> {
    // The committed page legitimately has no text, while an interrupted earlier staging save left
    // stale text behind. Because this session does not own text, the authoritative empty committed
    // set must remove the stale node without affecting the unsaved raster edit.
    let root = std::env::temp_dir().join(format!("ml_merge_empty_text_{}", std::process::id()));
    if root.exists() {
        fs::remove_dir_all(&root).map_err(|e| format!("remove {}: {e}", root.display()))?;
    }
    let committed = root.join("layers");
    let unsaved = root.join("layers_unsaved");
    let pic = img([2, 2], Color32::WHITE);
    let raster = |uid: &str| RasterLayerOut {
        uid: uid.into(),
        name: uid.into(),
        visible: true,
        opacity: 1.0,
        transform: TransformRec {
            cx: 1.0,
            cy: 1.0,
            rotation: 0.0,
            scale: 1.0,
        },
        deform: None,
        group_uid: None,
        image: Some(&pic),
        image_size: pic.size,
        pixels_dirty: true,
        mask_clip: None,
    };

    save_page_rasters(&committed, 0, &[raster("committed_raster")], &[], &[])?;
    save_page_rasters(&unsaved, 0, &[raster("unsaved_raster")], &[], &[])?;
    write_page_text_payload(
        &unsaved,
        None,
        0,
        &[text_payload_out("stale_text", 0, 0, false)],
    )?;

    let owned: HashSet<usize> = HashSet::new();
    merge_unsaved_layers_into_committed(&committed, &unsaved, &owned)?;

    let merged = read_manifest(&committed.join("layers.json"))?
        .ok_or_else(|| "merged manifest is missing".to_owned())?;
    let page = merged
        .page(0)
        .ok_or_else(|| "merged page 0 is missing".to_owned())?;
    assert!(
        page.tree
            .iter()
            .all(|record| record.kind != LayerKindRec::Text),
        "stale unowned text must not resurrect a committed deletion"
    );
    assert!(
        page.tree
            .iter()
            .any(|record| record.uid == "unsaved_raster"),
        "the unsaved raster edit remains intact"
    );

    fs::remove_dir_all(&root).map_err(|e| format!("remove {}: {e}", root.display()))?;
    Ok(())
}

#[test]
fn merge_does_not_resurrect_deleted_text_on_owned_page() {
    // RESURRECTION TRAP: the session LOADED page 0's text (owned), the user DELETED a text overlay
    // (staging page 0 has the raster but NOT that text). The merge must NOT bring it back — for an
    // OWNED page the unsaved text (incl. deletions) is authoritative.
    let root = std::env::temp_dir().join(format!("ml_merge_resurrect_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let committed = root.join("layers");
    let unsaved = root.join("layers_unsaved");
    let pic = img([2, 2], Color32::WHITE);
    let raster = |uid: &str| RasterLayerOut {
        uid: uid.into(),
        name: uid.into(),
        visible: true,
        opacity: 1.0,
        transform: TransformRec {
            cx: 1.0,
            cy: 1.0,
            rotation: 0.0,
            scale: 1.0,
        },
        deform: None,
        group_uid: None,
        image: Some(&pic),
        image_size: pic.size,
        pixels_dirty: true,
        mask_clip: None,
    };
    // COMMITTED page 0: a raster + TWO text overlays.
    save_page_rasters(&committed, 0, &[raster("r0")], &[], &[]).unwrap();
    write_page_text_payload(
        &committed,
        None,
        0,
        &[
            text_payload_out("keep", 0, 0, false),
            text_payload_out("deleted", 1, 0, false),
        ],
    )
    .unwrap();
    assert_eq!(load_page_text_nodes(&committed, None, 0).unwrap().len(), 2);

    // UNSAVED page 0: the session kept "keep" but DELETED "deleted" (only "keep" flushed).
    save_page_rasters(&unsaved, 0, &[raster("r0")], &[], &[]).unwrap();
    write_page_text_payload(&unsaved, None, 0, &[text_payload_out("keep", 0, 0, false)])
        .unwrap();

    // Page 0 IS owned (its text was loaded this session).
    let owned: HashSet<usize> = [0].into_iter().collect();
    merge_unsaved_layers_into_committed(&committed, &unsaved, &owned).unwrap();

    // The deleted text stays DELETED; "keep" survives.
    let texts = load_page_text_nodes(&committed, None, 0).unwrap();
    let uids: std::collections::HashSet<&str> = texts.iter().map(|n| n.uid.as_str()).collect();
    assert!(uids.contains("keep"), "kept text survives");
    assert!(
        !uids.contains("deleted"),
        "deleted text NOT resurrected on an owned page"
    );
    assert_eq!(texts.len(), 1);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn real_pipeline_committed_only_page_text_survives_after_staging_another_page() {
    // FIX 1 end-to-end (HIGH data loss): drive the REAL doc pipeline, not a hand-built owned set.
    //
    // 1. COMMITTED has text on pages 0 AND 8. UNSAVED stages page 0 only → the staging `layers.json`
    //    EXISTS but has NO page 8. Pre-fix, `load_page_text_nodes` fell back to committed ONLY when the
    //    staging file was absent (file-level), so opening page 8 loaded ZERO text into the doc.
    // 2. `ensure_page_loaded(8)` (primary=unsaved, fallback=committed) MUST load page 8's committed
    //    text (per-page fallback). Pre-fix this returned empty → the gap.
    // 3. A PS raster edit on page 8 → `flush_page` + `flush_page_text` stage page 8 (now owned).
    // 4. The save merge with the REAL computed owned set whole-page-replaces page 8 — and because the
    //    doc actually loaded the committed text, the staged page 8 still carries it → it SURVIVES.
    use crate::layer_model::layer_doc::LayerDoc;

    let root = std::env::temp_dir().join(format!("ml_realpipe_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let committed = root.join("layers");
    let unsaved = root.join("layers_unsaved");
    let pic = img([2, 2], Color32::WHITE);
    let raster = |uid: &str| RasterLayerOut {
        uid: uid.into(),
        name: uid.into(),
        visible: true,
        opacity: 1.0,
        transform: TransformRec {
            cx: 1.0,
            cy: 1.0,
            rotation: 0.0,
            scale: 1.0,
        },
        deform: None,
        group_uid: None,
        image: Some(&pic),
        image_size: pic.size,
        pixels_dirty: true,
        mask_clip: None,
    };

    // A text payload whose rendered PNG actually exists on disk, so `ensure_page_loaded` builds the
    // inline text node (the loader skips a text node with no rendered image).
    let text_with_png = |dir: &Path, uid: &str, page: usize| -> TextPayloadOut {
        let file = rendered_file_name(page, uid);
        write_png(&dir.join(&file), &img([2, 2], Color32::GREEN)).unwrap();
        let mut out = text_payload_out(uid, 1, 0, false);
        out.rendered_file = Some(file);
        out.render_data = serde_json::json!({ "text": uid });
        out
    };

    // COMMITTED: raster + text on page 0 and page 8.
    save_page_rasters(&committed, 0, &[raster("c0")], &[], &[]).unwrap();
    let t0 = text_with_png(&committed, "t0", 0);
    write_page_text_payload(&committed, None, 0, &[t0]).unwrap();
    save_page_rasters(&committed, 8, &[raster("c8")], &[], &[]).unwrap();
    let t8 = text_with_png(&committed, "t8", 8);
    write_page_text_payload(&committed, None, 8, &[t8]).unwrap();

    // Sanity: committed page 8 has a self-sufficient inline text node with a rendered PNG.
    {
        let seed = load_page_text_nodes(&committed, None, 8).unwrap();
        assert_eq!(seed.len(), 1, "seed: committed page 8 has one text node");
        assert!(
            seed[0]
                .inline
                .as_ref()
                .and_then(|i| i.rendered_file.as_ref())
                .is_some(),
            "seed: inline rendered_file present"
        );
    }

    // STAGE page 0 this session → the unsaved manifest now EXISTS but contains only page 0.
    save_page_rasters(&unsaved, 0, &[raster("c0")], &[], &[]).unwrap();
    assert!(
        read_manifest(&unsaved.join("layers.json"))
            .unwrap()
            .unwrap()
            .page(8)
            .is_none(),
        "precondition: staging manifest has no page 8"
    );

    // Page sizes for the chapter (full map required by ensure_page_loaded's ribbon migration).
    let mut page_sizes: HashMap<usize, [usize; 2]> = HashMap::new();
    for p in 0..=8 {
        page_sizes.insert(p, [2, 2]);
    }

    // OPEN committed-only page 8 through the real loader: primary=unsaved, fallback=committed.
    let mut doc = LayerDoc::new();
    doc.ensure_page_loaded(8, &unsaved, Some(committed.as_path()), None, &page_sizes)
        .unwrap();
    let loaded_text = doc
        .page(8)
        .expect("page 8 resident")
        .nodes
        .iter()
        .filter(|n| {
            matches!(
                n.kind,
                crate::layer_model::layer_doc::NodeKind::Text
            )
        })
        .count();
    assert_eq!(
        loaded_text, 1,
        "per-page fallback loaded page 8's COMMITTED text into the doc"
    );

    // PS raster edit on page 8, then stage it through the real flush path (rasters + text).
    doc.set_raster_pixels(
        8,
        "c8",
        img([2, 2], Color32::BLACK),
        img([2, 2], Color32::BLACK),
        Vec::new(),
        true,
    );
    doc.flush_page(8, &unsaved, Some(committed.as_path()))
        .unwrap();
    doc.flush_page_text(8, &unsaved, Some(committed.as_path()))
        .unwrap();

    // The REAL owned set: every resident page that flushed text Ok (page 8 was loaded + flushed).
    let mut owned: HashSet<usize> = HashSet::new();
    for p in doc.resident_pages() {
        if doc
            .flush_page_text(p, &unsaved, Some(committed.as_path()))
            .is_ok()
        {
            owned.insert(p);
        }
    }
    assert!(
        owned.contains(&8),
        "page 8 is owned (its text was loaded + flushed this session)"
    );

    // Save-to-project merge with the REAL owned set.
    merge_unsaved_layers_into_committed(&committed, &unsaved, &owned).unwrap();

    // Committed page 8's text SURVIVES (no data loss); page 0's text is intact too.
    let final_t8 = load_page_text_nodes(&committed, None, 8).unwrap();
    assert_eq!(
        final_t8.len(),
        1,
        "committed page 8 text survives the save (FIX 1)"
    );
    assert_eq!(final_t8[0].uid, "t8");
    assert_eq!(
        load_page_text_nodes(&committed, None, 0).unwrap().len(),
        1,
        "page 0 text intact"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn add_page_raster_on_typeset_page_preserves_committed_text_through_save() {
    // ITEM A (data-loss): creating an image/raster on a page that already has committed TEXT must NOT
    // drop that text on save-to-project. The create worker stages the raster via `add_page_raster`
    // on the (previously absent-from-staging) page; pre-fix it staged a TEXT-LESS page, so the doc
    // reload saw text=0 and the owned-page merge dropped the committed text. The fallback-seed keeps
    // the committed text on the staged page. Drives the REAL pipeline (stage → doc reload → flush →
    // merge with the real owned set).
    use crate::layer_model::layer_doc::LayerDoc;

    let root = std::env::temp_dir().join(format!("ml_addraster_text_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let committed = root.join("layers");
    let unsaved = root.join("layers_unsaved");

    let text_with_png = |dir: &Path, uid: &str, page: usize| -> TextPayloadOut {
        fs::create_dir_all(dir).unwrap();
        let file = rendered_file_name(page, uid);
        write_png(&dir.join(&file), &img([2, 2], Color32::GREEN)).unwrap();
        let mut out = text_payload_out(uid, 1, 0, false);
        out.rendered_file = Some(file);
        out.render_data = serde_json::json!({ "text": uid });
        out
    };

    // COMMITTED page 3: a TYPESET page (one text), NO staging yet.
    let t3 = text_with_png(&committed, "t3", 3);
    write_page_text_payload(&committed, None, 3, &[t3]).unwrap();
    assert_eq!(
        load_page_text_nodes(&committed, None, 3).unwrap().len(),
        1,
        "seed: committed text"
    );

    // CREATE an image on page 3 → stage a raster into the (absent) unsaved page, seeding from
    // committed (the production create path: `add_page_raster(unsaved, Some(committed), ...)`).
    add_page_raster(
        &unsaved,
        Some(committed.as_path()),
        &PageRasterSpec {
            page_idx: 3,
            uid: "img1",
            name: "Картинка",
            visible: true,
            opacity: 1.0,
            transform: TransformRec {
                cx: 1.0,
                cy: 1.0,
                rotation: 0.0,
                scale: 1.0,
            },
            image: &img([2, 2], Color32::BLUE),
        },
    )
    .unwrap();
    // The staged page now carries BOTH the new raster AND the committed text.
    assert!(
        read_manifest(&unsaved.join("layers.json"))
            .unwrap()
            .unwrap()
            .page(3)
            .is_some(),
        "page 3 staged"
    );
    assert_eq!(
        load_page_text_nodes(&unsaved, None, 3).unwrap().len(),
        1,
        "staged page keeps the committed text (fallback seed)"
    );

    // Reload page 3 through the doc (primary=unsaved, fallback=committed) and flush — the real path
    // `invalidate_raster_cache_for_page` + reload + save trigger.
    let mut page_sizes: HashMap<usize, [usize; 2]> = HashMap::new();
    for p in 0..=3 {
        page_sizes.insert(p, [2, 2]);
    }
    let mut doc = LayerDoc::new();
    doc.ensure_page_loaded(3, &unsaved, Some(committed.as_path()), None, &page_sizes)
        .unwrap();
    assert_eq!(
        doc.page(3)
            .unwrap()
            .nodes
            .iter()
            .filter(|n| n.is_text())
            .count(),
        1,
        "doc reload sees the committed text (NOT zero)"
    );
    let mut owned: HashSet<usize> = HashSet::new();
    for p in doc.resident_pages() {
        if doc
            .flush_page_text(p, &unsaved, Some(committed.as_path()))
            .is_ok()
        {
            owned.insert(p);
        }
    }

    // Save-to-project merge: committed text SURVIVES.
    merge_unsaved_layers_into_committed(&committed, &unsaved, &owned).unwrap();
    assert_eq!(
        load_page_text_nodes(&committed, None, 3).unwrap().len(),
        1,
        "committed text survives creating an image on a typeset page (ITEM A)"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn add_page_raster_does_not_resurrect_a_doc_deleted_last_text() {
    // ITEM A follow-up (HIGH resurrection): the drop-fix seeds an unstaged page from COMMITTED, which
    // is STALE w.r.t. an in-session deletion of the page's LAST text (that empty page was never
    // staged). Creating an image then re-seeded the deleted text → resurrection. The fix flushes the
    // target page's CURRENT doc text to staging (PRESENT-but-EMPTY for a deleted-last-text page)
    // BEFORE `add_page_raster`, so `ensure_page_staged` sees the page present and does NOT seed stale
    // committed text. Drives the real pipeline: commit text → load → delete → pre-flush → create
    // raster → merge → text stays deleted.
    use crate::layer_model::layer_doc::LayerDoc;

    let root =
        std::env::temp_dir().join(format!("ml_addraster_resurrect_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let committed = root.join("layers");
    let unsaved = root.join("layers_unsaved");

    let text_with_png = |dir: &Path, uid: &str, page: usize| -> TextPayloadOut {
        fs::create_dir_all(dir).unwrap();
        let file = rendered_file_name(page, uid);
        write_png(&dir.join(&file), &img([2, 2], Color32::GREEN)).unwrap();
        let mut out = text_payload_out(uid, 1, 0, false);
        out.rendered_file = Some(file);
        out.render_data = serde_json::json!({ "text": uid });
        out
    };

    // COMMITTED page 3: a TEXT-ONLY page (one text), NO staging yet.
    let t3 = text_with_png(&committed, "t3", 3);
    write_page_text_payload(&committed, None, 3, &[t3]).unwrap();
    assert_eq!(
        load_page_text_nodes(&committed, None, 3).unwrap().len(),
        1,
        "seed: committed text"
    );

    let mut page_sizes: HashMap<usize, [usize; 2]> = HashMap::new();
    for p in 0..=3 {
        page_sizes.insert(p, [2, 2]);
    }

    // Session: load page 3 into the doc, then DELETE its last text (doc only — the empty page is not
    // staged by the placement-save, mirroring `spawn_overlay_placement_save`'s `pages_with_text`).
    let mut doc = LayerDoc::new();
    doc.ensure_page_loaded(3, &unsaved, Some(committed.as_path()), None, &page_sizes)
        .unwrap();
    assert!(doc.remove_node(3, "t3"));
    assert_eq!(
        doc.page(3)
            .unwrap()
            .nodes
            .iter()
            .filter(|n| n.is_text())
            .count(),
        0,
        "text deleted in doc"
    );
    assert!(
        read_manifest(&unsaved.join("layers.json"))
            .ok()
            .flatten()
            .is_none(),
        "precondition: nothing staged yet (the empty page was skipped by the placement-save)"
    );

    // THE FIX: flush the target page's CURRENT doc text to staging before creating the raster. For a
    // deleted-last-text page this writes it PRESENT-but-EMPTY (`flush_target_page_text_to_staging`).
    doc.flush_page_text(3, &unsaved, Some(committed.as_path()))
        .unwrap();
    assert!(
        read_manifest(&unsaved.join("layers.json"))
            .unwrap()
            .unwrap()
            .page(3)
            .is_some(),
        "page 3 now staged present-but-empty (deletion durable)"
    );
    assert_eq!(
        load_page_text_nodes(&unsaved, None, 3).unwrap().len(),
        0,
        "staged page has no text"
    );

    // CREATE an image on page 3 → `add_page_raster` seeds from committed only if the page is ABSENT;
    // it is now PRESENT (empty) → no stale seed → no resurrection.
    add_page_raster(
        &unsaved,
        Some(committed.as_path()),
        &PageRasterSpec {
            page_idx: 3,
            uid: "img1",
            name: "Картинка",
            visible: true,
            opacity: 1.0,
            transform: TransformRec {
                cx: 1.0,
                cy: 1.0,
                rotation: 0.0,
                scale: 1.0,
            },
            image: &img([2, 2], Color32::BLUE),
        },
    )
    .unwrap();
    assert_eq!(
        load_page_text_nodes(&unsaved, None, 3).unwrap().len(),
        0,
        "staged page still has NO text after add_page_raster (deletion not resurrected)"
    );

    // Reload + flush + save-to-project merge with the real owned set.
    doc.evict_page(3);
    doc.ensure_page_loaded(3, &unsaved, Some(committed.as_path()), None, &page_sizes)
        .unwrap();
    let mut owned: HashSet<usize> = HashSet::new();
    for p in doc.resident_pages() {
        if doc
            .flush_page_text(p, &unsaved, Some(committed.as_path()))
            .is_ok()
        {
            owned.insert(p);
        }
    }
    merge_unsaved_layers_into_committed(&committed, &unsaved, &owned).unwrap();
    assert_eq!(
        load_page_text_nodes(&committed, None, 3).unwrap().len(),
        0,
        "deleted text stays deleted through an image-create + save (NO resurrection)"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn committed_rasters_survive_a_text_only_flush_after_reopen() {
    // DATA LOSS the user hit: a page with committed RASTERS (e.g. an image cut into pieces, with
    // non-destructive effects) + committed TEXT. The chapter is RE-OPENED in a fresh session, so the
    // `_unsaved` staging dir was removed by the previous save. Saving again runs `flush_text_layers`
    // → `flush_page_text` (text ONLY — no full `flush_page` re-stages the rasters on this path), then
    // the owned-page merge whole-page-replaces the committed page with the staged one.
    //
    // Pre-fix: `write_page_text_payload` preserved rasters by reading ONLY the (empty) staging
    // manifest, so it staged a TEXT-ONLY page → the owned merge dropped the committed rasters. The
    // user saw "both raster layers disappear" on the SECOND save/close/open cycle.
    //
    // With the fallback-seed in `write_page_text_payload`, the absent staging page is seeded from
    // committed first, so the staged page carries the committed rasters (+ effects) → they SURVIVE.
    use crate::layer_model::layer_doc::LayerDoc;

    let root = std::env::temp_dir().join(format!("ml_raster_reopen_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let committed = root.join("layers");
    let unsaved = root.join("layers_unsaved");

    let pic = img([2, 2], Color32::WHITE);
    let raster = |uid: &str| RasterLayerOut {
        uid: uid.into(),
        name: uid.into(),
        visible: true,
        opacity: 1.0,
        transform: TransformRec {
            cx: 1.0,
            cy: 1.0,
            rotation: 0.0,
            scale: 1.0,
        },
        deform: None,
        group_uid: None,
        image: Some(&pic),
        image_size: pic.size,
        pixels_dirty: true,
        mask_clip: None,
    };
    let text_with_png = |dir: &Path, uid: &str, page: usize| -> TextPayloadOut {
        fs::create_dir_all(dir).unwrap();
        let file = rendered_file_name(page, uid);
        write_png(&dir.join(&file), &img([2, 2], Color32::GREEN)).unwrap();
        let mut out = text_payload_out(uid, 5, 0, false);
        out.rendered_file = Some(file);
        out.render_data = serde_json::json!({ "text": uid });
        out
    };

    // COMMITTED page 3 (the state after the FIRST successful save + reopen): two rasters, one with a
    // non-destructive effect, plus a text overlay. NO staging dir yet (it was removed on last save).
    save_page_rasters(
        &committed,
        3,
        &[raster("piece1"), raster("piece2")],
        &[],
        &[],
    )
    .unwrap();
    // Give piece1 a reversible effect (rendered PNG + chain), as the user did.
    update_raster_effects(
        &committed,
        3,
        "piece1",
        &[serde_json::json!({ "type": "stroke", "width": 2.0, "color": [0, 0, 0, 255] })],
        Some(&img([2, 2], Color32::BLACK)),
        None,
    )
    .unwrap();
    let t3 = text_with_png(&committed, "t3", 3);
    write_page_text_payload(&committed, None, 3, &[t3]).unwrap();

    // Sanity: committed page 3 has two rasters (one effected) + one text.
    assert_eq!(
        load_page_rasters(&committed, None, 3).unwrap().layers.len(),
        2,
        "seed: 2 rasters"
    );
    assert_eq!(
        load_page_text_nodes(&committed, None, 3).unwrap().len(),
        1,
        "seed: 1 text"
    );
    assert!(
        !read_manifest(&committed.join("layers.json"))
            .unwrap()
            .unwrap()
            .page(3)
            .unwrap()
            .tree
            .iter()
            .find(|r| r.uid == "piece1")
            .unwrap()
            .effects
            .is_empty(),
        "seed: piece1 carries its effect chain"
    );

    // REOPEN: fresh session, staging dir absent. The doc loads page 3 from committed.
    let mut page_sizes: HashMap<usize, [usize; 2]> = HashMap::new();
    for p in 0..=3 {
        page_sizes.insert(p, [2, 2]);
    }
    let mut doc = LayerDoc::new();
    doc.ensure_page_loaded(3, &unsaved, Some(committed.as_path()), None, &page_sizes)
        .unwrap();
    assert_eq!(
        doc.page(3)
            .unwrap()
            .nodes
            .iter()
            .filter(|n| n.is_raster())
            .count(),
        2,
        "doc reload sees both committed rasters"
    );

    // SAVE AGAIN: only the TEXT path runs (the real `flush_text_layers` → `flush_page_text`). NO full
    // `flush_page` re-stages the rasters here.
    let mut owned: HashSet<usize> = HashSet::new();
    for p in doc.resident_pages() {
        if doc
            .flush_page_text(p, &unsaved, Some(committed.as_path()))
            .is_ok()
        {
            owned.insert(p);
        }
    }
    // The staged page must carry the rasters seeded from committed (the fix); pre-fix it had none.
    assert_eq!(
        load_page_rasters(&unsaved, Some(committed.as_path()), 3)
            .unwrap()
            .layers
            .len(),
        2,
        "staged page keeps the committed rasters (fallback seed)"
    );

    // Save-to-project merge with the real owned set.
    merge_unsaved_layers_into_committed(&committed, &unsaved, &owned).unwrap();

    // CLOSE + OPEN again: committed page 3 still has BOTH rasters AND the text, effect intact.
    let final_rasters = load_page_rasters(&committed, None, 3).unwrap();
    assert_eq!(
        final_rasters.layers.len(),
        2,
        "both rasters survive the second save (the bug)"
    );
    assert_eq!(
        load_page_text_nodes(&committed, None, 3).unwrap().len(),
        1,
        "text intact"
    );
    assert!(
        !read_manifest(&committed.join("layers.json"))
            .unwrap()
            .unwrap()
            .page(3)
            .unwrap()
            .tree
            .iter()
            .find(|r| r.uid == "piece1")
            .unwrap()
            .effects
            .is_empty(),
        "piece1's effect chain survives too"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn real_pipeline_text_only_page_delete_is_not_resurrected() {
    // FIX 3 end-to-end (RESURRECTION, the symmetric bug the per-page fallback could re-introduce):
    // a TEXT-ONLY committed page (no rasters, no groups) has its last text deleted and saved. The
    // delete must STICK — not resurrect.
    //
    // Before this fix: `flush_page_text` → `write_page_text_payload([])` hit the `remove_page` branch
    // (empty tree + empty groups), so the page became ABSENT from the unsaved manifest. Then the
    // per-page loader fell back to COMMITTED (returning the deleted text) AND the owned-merge skipped
    // the absent page (committed preserved whole) → the deletion was undone.
    //
    // With the WRITE-keep-present fix: an emptied-but-previously-existing page stays PRESENT-but-EMPTY
    // in unsaved, so the owned-merge processes it and replaces committed text with the empty set.
    use crate::layer_model::layer_doc::LayerDoc;

    let root = std::env::temp_dir().join(format!("ml_textonly_del_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let committed = root.join("layers");
    let unsaved = root.join("layers_unsaved");

    // A text payload whose rendered PNG actually exists, so `ensure_page_loaded` builds the node.
    let text_with_png = |dir: &Path, uid: &str, page: usize| -> TextPayloadOut {
        fs::create_dir_all(dir).unwrap();
        let file = rendered_file_name(page, uid);
        write_png(&dir.join(&file), &img([2, 2], Color32::GREEN)).unwrap();
        let mut out = text_payload_out(uid, 1, 0, false);
        out.rendered_file = Some(file);
        out.render_data = serde_json::json!({ "text": uid });
        out
    };

    // COMMITTED page 3: TEXT-ONLY (one text, NO raster, NO groups).
    let t3 = text_with_png(&committed, "t3", 3);
    write_page_text_payload(&committed, None, 3, &[t3]).unwrap();
    assert_eq!(
        load_page_text_nodes(&committed, None, 3).unwrap().len(),
        1,
        "seed: committed text"
    );

    // Full chapter page-size map (ensure_page_loaded's ribbon migration needs it).
    let mut page_sizes: HashMap<usize, [usize; 2]> = HashMap::new();
    for p in 0..=3 {
        page_sizes.insert(p, [2, 2]);
    }

    // OPEN page 3 (primary=unsaved which has NOTHING yet, fallback=committed): loads the text.
    let mut doc = LayerDoc::new();
    doc.ensure_page_loaded(3, &unsaved, Some(committed.as_path()), None, &page_sizes)
        .unwrap();
    assert_eq!(
        doc.page(3)
            .unwrap()
            .nodes
            .iter()
            .filter(|n| n.is_text())
            .count(),
        1,
        "doc loaded the committed text"
    );

    // DELETE the text in the doc, then flush — exactly the real save path.
    assert!(doc.remove_node(3, "t3"));
    // Build the owned set the way `flush_text_layers` does: every resident page flushed Ok is owned.
    let mut owned: HashSet<usize> = HashSet::new();
    for p in doc.resident_pages() {
        if doc
            .flush_page_text(p, &unsaved, Some(committed.as_path()))
            .is_ok()
        {
            owned.insert(p);
        }
    }
    assert!(
        owned.contains(&3),
        "page 3 owned (text loaded + flushed this session)"
    );

    // The emptied page must remain PRESENT in the unsaved manifest (write-keep-present), so the merge
    // can honor the deletion — NOT absent (which would resurrect committed text).
    let staged = read_manifest(&unsaved.join("layers.json"))
        .unwrap()
        .unwrap();
    let staged_page = staged
        .page(3)
        .expect("emptied page stays present in unsaved (not removed)");
    assert!(
        staged_page
            .tree
            .iter()
            .all(|r| r.kind != LayerKindRec::Text),
        "staged page 3 carries no text (deletion honored)"
    );

    // Save-to-project merge with the REAL owned set.
    merge_unsaved_layers_into_committed(&committed, &unsaved, &owned).unwrap();

    // The deletion STICKS: committed page 3 now has zero text (NOT resurrected).
    assert_eq!(
        load_page_text_nodes(&committed, None, 3).unwrap().len(),
        0,
        "deleted text on a text-only page is NOT resurrected (FIX 3)"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn raster_unified_z_reorder_swaps_band_order() {
    // The typing raster ⬆/⬇ core: flatten bands → swap the target raster one step → save band order.
    use crate::layer_model::ordering::Band;
    let dir = std::env::temp_dir().join(format!("ml_raster_reorder_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let pic = img([2, 2], Color32::WHITE);
    let raster = |uid: &str| RasterLayerOut {
        uid: uid.into(),
        name: uid.into(),
        visible: true,
        opacity: 1.0,
        transform: TransformRec {
            cx: 1.0,
            cy: 1.0,
            rotation: 0.0,
            scale: 1.0,
        },
        deform: None,
        group_uid: None,
        image: Some(&pic),
        image_size: pic.size,
        pixels_dirty: true,
        mask_clip: None,
    };
    // Two rasters: r0 (bottom, z=0), r1 (top, z=1) by insertion.
    save_page_rasters(&dir, 0, &[raster("r0"), raster("r1")], &[], &[]).unwrap();
    let band_uids = |dir: &std::path::Path| -> Vec<String> {
        load_page_bands(dir, None, 0)
            .into_iter()
            .filter_map(|b| match b {
                Band::Raster { uid, .. } => Some(uid),
                _ => None,
            })
            .collect()
    };
    assert_eq!(
        band_uids(&dir),
        vec!["r0", "r1"],
        "initial bottom-to-top order"
    );

    // Move r0 UP one step (swap with r1): [r1, r0]. This is the order `move_node_in_unified_z`
    // computes and passes to `save_page_band_order`.
    save_page_band_order(
        &dir,
        0,
        &[BandRef::Raster("r1".into()), BandRef::Raster("r0".into())],
    )
    .unwrap();
    assert_eq!(band_uids(&dir), vec!["r1", "r0"], "r0 moved up past r1");

    // Move r0 back DOWN one step: [r0, r1].
    save_page_band_order(
        &dir,
        0,
        &[BandRef::Raster("r0".into()), BandRef::Raster("r1".into())],
    )
    .unwrap();
    assert_eq!(band_uids(&dir), vec!["r0", "r1"], "r0 moved back down");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn per_text_reorder_via_band_order_survives_inline_text_flush() {
    // The typing per-text ⬆/⬇ reorder writes a flattened band order (pin + Z) via
    // `save_page_band_order`; a SUBSEQUENT inline text flush (`write_page_text_payload`, the doc's
    // text writer) must PRESERVE that pin + Z — i.e. not clobber the reorder (`merge_preserved_text_fields`).
    use crate::layer_model::ordering::Band;
    let dir = std::env::temp_dir().join(format!("ml_pertext_reorder_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);

    // Two unpinned texts in the same group 0 (no raster needed).
    write_page_text_payload(
        &dir,
        None,
        0,
        &[
            text_payload_out("t_lo", 0, 0, false),
            text_payload_out("t_hi", 0, 0, false),
        ],
    )
    .unwrap();

    // Flatten the group into per-overlay pinned bands and put t_hi BELOW t_lo (reorder result).
    save_page_band_order(
        &dir,
        0,
        &[
            BandRef::PinnedText("t_hi".into()),
            BandRef::PinnedText("t_lo".into()),
        ],
    )
    .unwrap();

    // Both texts are now pinned; t_hi is the bottom band, t_lo the top.
    let bands = load_page_bands(&dir, None, 0);
    assert!(matches!(bands.first(), Some(Band::PinnedText { uid, .. }) if uid == "t_hi"));
    assert!(matches!(bands.last(), Some(Band::PinnedText { uid, .. }) if uid == "t_lo"));
    let texts = load_page_text_nodes(&dir, None, 0).unwrap();
    assert!(texts.iter().all(|t| t.pinned), "reorder pinned every text");

    // The typing tab now flushes the page's text inline (group_uid: None, the doc never carries the
    // disk pin). This MUST NOT clobber the pin/Z the reorder just wrote.
    let with_render = |uid: &str| {
        let mut n = text_payload_out(uid, 0, 0, false);
        n.render_data = serde_json::json!({ "text": uid });
        n
    };
    write_page_text_payload(&dir, None, 0, &[with_render("t_lo"), with_render("t_hi")])
        .unwrap();

    // Reorder preserved: still pinned, same band order, AND now self-sufficient inline.
    let bands = load_page_bands(&dir, None, 0);
    assert!(
        matches!(bands.first(), Some(Band::PinnedText { uid, .. }) if uid == "t_hi"),
        "t_hi still the bottom band after the inline flush (not clobbered)"
    );
    assert!(matches!(bands.last(), Some(Band::PinnedText { uid, .. }) if uid == "t_lo"));
    let texts = load_page_text_nodes(&dir, None, 0).unwrap();
    assert!(
        texts.iter().all(|t| t.pinned),
        "pin survived the inline flush"
    );
    // No text-group band lingers (all texts pinned out of the group).
    assert!(
        !bands.iter().any(|b| matches!(b, Band::TextGroup { .. })),
        "the flattened group leaves no TextGroup band"
    );
    // The flush made the nodes self-sufficient (inline payload present).
    assert!(
        texts.iter().all(|t| t.inline.is_some()),
        "inline payload written by the flush"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn grouping_edit_moves_raster_and_text_into_one_group() {
    use crate::layer_model::ordering::Band;
    let dir = std::env::temp_dir().join(format!("ml_group_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);

    let img = img([2, 2], Color32::WHITE);
    save_page_rasters(
        &dir,
        0,
        &[RasterLayerOut {
            uid: "r1".into(),
            name: "R".into(),
            visible: true,
            opacity: 1.0,
            transform: TransformRec {
                cx: 1.0,
                cy: 1.0,
                rotation: 0.0,
                scale: 1.0,
            },
            deform: None,
            group_uid: None,
            image: Some(&img),
            image_size: img.size,
            pixels_dirty: true,
            mask_clip: None,
        }],
        &[],
        &[],
    )
    .unwrap();
    write_page_text_payload(&dir, None, 0, &[text_payload_out("t1", 0, 0, false)]).unwrap();

    // Put both the raster and the text into one mixed group, contiguous, text pinned above.
    save_page_grouping(
        &dir,
        0,
        &GroupingEdit {
            new_groups: vec![GroupMeta {
                uid: "g1".into(),
                name: "Mixed".into(),
                visible: true,
                opacity: 1.0,
                collapsed: false,
            }],
            set_membership: vec![
                ("r1".into(), Some("g1".into())),
                ("t1".into(), Some("g1".into())),
            ],
            order: vec![
                BandRef::Raster("r1".into()),
                BandRef::PinnedText("t1".into()),
            ],
            pin_for_group: vec!["t1".into()],
            ..Default::default()
        },
    )
    .unwrap();

    let rasters = load_page_rasters(&dir, None, 0).unwrap();
    assert_eq!(rasters.groups.len(), 1, "group created");
    assert_eq!(rasters.layers[0].group_uid.as_deref(), Some("g1"));
    let texts = load_page_text_nodes(&dir, None, 0).unwrap();
    assert_eq!(
        texts[0].group_uid.as_deref(),
        Some("g1"),
        "text in same group"
    );
    assert!(
        texts[0].pinned && texts[0].pinned_by_group,
        "grouped text auto-pinned"
    );
    let bands = load_page_bands(&dir, None, 0);
    assert!(matches!(bands.first(), Some(Band::Raster { uid, .. }) if uid == "r1"));
    assert!(matches!(bands.last(), Some(Band::PinnedText { uid, .. }) if uid == "t1"));

    // A typing-side rewrite (the inline text flush, group_uid: None) must NOT drop PS membership/pin.
    // `pinned_by_group` is doc-owned (`LayerNode.text_pinned_by_group`, mirrored from every grouping
    // edit), so the doc's flush carries the grouped value and the writer takes it as given.
    let doc_flush = TextPayloadOut { pinned_by_group: true, ..text_payload_out("t1", 0, 0, false) };
    write_page_text_payload(&dir, None, 0, &[doc_flush]).unwrap();
    let texts = load_page_text_nodes(&dir, None, 0).unwrap();
    assert_eq!(
        texts[0].group_uid.as_deref(),
        Some("g1"),
        "membership survived typing save"
    );
    assert!(
        texts[0].pinned && texts[0].pinned_by_group,
        "pin survived typing save"
    );
    // The incoming flag is authoritative: a doc that says "not group-owned" is written as such.
    write_page_text_payload(&dir, None, 0, &[text_payload_out("t1", 0, 0, false)]).unwrap();
    assert!(!load_page_text_nodes(&dir, None, 0).unwrap()[0].pinned_by_group, "the doc-owned flag is written verbatim");

    // Ungroup the text: clears membership + group-owned pin.
    save_page_grouping(
        &dir,
        0,
        &GroupingEdit {
            set_membership: vec![("t1".into(), None)],
            unpin_for_group: vec!["t1".into()],
            order: vec![BandRef::Raster("r1".into()), BandRef::TextGroup(0)],
            ..Default::default()
        },
    )
    .unwrap();
    let texts = load_page_text_nodes(&dir, None, 0).unwrap();
    assert!(texts[0].group_uid.is_none(), "ungrouped");
    assert!(
        !texts[0].pinned && !texts[0].pinned_by_group,
        "unpinned back to page-Y order"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn targeted_raster_add_and_update_transform() {
    let dir = std::env::temp_dir().join(format!("ml_targeted_raster_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);

    // A pre-existing raster (e.g. from the PS editor) that must survive a targeted add.
    save_page_rasters(
        &dir,
        0,
        &[RasterLayerOut {
            uid: "ps".into(),
            name: "PS".into(),
            visible: true,
            opacity: 1.0,
            transform: TransformRec {
                cx: 0.0,
                cy: 0.0,
                rotation: 0.0,
                scale: 1.0,
            },
            deform: None,
            group_uid: None,
            image: Some(&img([2, 2], Color32::RED)),
            image_size: [2, 2],
            pixels_dirty: true,
            mask_clip: None,
        }],
        &[],
        &[],
    )
    .unwrap();

    // Add a new raster (as the typing tab would for an external image).
    let t0 = TransformRec {
        cx: 5.0,
        cy: 6.0,
        rotation: 0.0,
        scale: 1.0,
    };
    let file = add_page_raster(
        &dir,
        None,
        &PageRasterSpec {
            page_idx: 0,
            uid: "img",
            name: "Картинка",
            visible: true,
            opacity: 1.0,
            transform: t0,
            image: &img([3, 4], Color32::BLUE),
        },
    )
    .unwrap();
    assert!(file.contains("img"));
    let loaded = load_page_rasters(&dir, None, 0).unwrap();
    assert_eq!(loaded.layers.len(), 2, "both rasters present");
    let added = loaded.layers.iter().find(|l| l.uid == "img").unwrap();
    assert_eq!(added.image.size, [3, 4]);
    assert!((added.transform.cx - 5.0).abs() < 1e-6);
    // New raster is on top (higher z than the existing one) — it loads last.
    assert_eq!(loaded.layers.last().unwrap().uid, "img");

    // Move it (transform only, no PNG change).
    let t1 = TransformRec {
        cx: 50.0,
        cy: 60.0,
        rotation: 0.5,
        scale: 2.0,
    };
    update_raster_geometry(&dir, 0, "img", t1, None, None).unwrap();
    let loaded = load_page_rasters(&dir, None, 0).unwrap();
    let added = loaded.layers.iter().find(|l| l.uid == "img").unwrap();
    assert!(
        (added.transform.cx - 50.0).abs() < 1e-6 && (added.transform.scale - 2.0).abs() < 1e-6
    );
    assert_eq!(
        added.image.size,
        [3, 4],
        "transform update must not touch pixels"
    );

    // The PS raster is still intact through all of it.
    assert!(loaded.layers.iter().any(|l| l.uid == "ps"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn non_destructive_raster_effects_round_trip_and_preserve() {
    let dir = std::env::temp_dir().join(format!("ml_raster_fx_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);

    // A raster created with a base image (no effects yet).
    add_page_raster(
        &dir,
        None,
        &PageRasterSpec {
            page_idx: 0,
            uid: "r",
            name: "Pic",
            visible: true,
            opacity: 1.0,
            transform: TransformRec {
                cx: 1.0,
                cy: 1.0,
                rotation: 0.0,
                scale: 1.0,
            },
            image: &img([2, 2], Color32::RED),
        },
    )
    .unwrap();

    // Apply effects: write a rendered (larger) image; base is untouched.
    let effects = vec![serde_json::json!({"type":"shadow"})];
    update_raster_effects(
        &dir,
        0,
        "r",
        &effects,
        Some(&img([4, 4], Color32::BLUE)),
        None,
    )
    .unwrap();
    let loaded = load_page_rasters(&dir, None, 0).unwrap();
    let r = &loaded.layers[0];
    assert_eq!(r.image.size, [4, 4], "display is the rendered image");
    assert_eq!(r.base_file, "ps_p0000_r.png", "base file is the original");
    assert_eq!(r.effects.len(), 1, "effects chain stored");
    // The decoded base pixels are the pre-effects original, distinct from the rendered display,
    // so the effects stay reversible after a reload.
    assert_eq!(
        r.base_image.size,
        [2, 2],
        "base_image is the pre-effects original"
    );
    assert_ne!(
        r.base_image.size, r.image.size,
        "base_image is distinct from the rendered display when effects are present"
    );

    // A PS-style whole-page save of a NON-dirty raster must PRESERVE the effects + rendered file.
    save_page_rasters(
        &dir,
        0,
        &[RasterLayerOut {
            uid: "r".into(),
            name: "Pic".into(),
            visible: true,
            opacity: 1.0,
            transform: TransformRec {
                cx: 9.0,
                cy: 9.0,
                rotation: 0.0,
                scale: 1.0,
            },
            deform: None,
            group_uid: None,
            image: Some(&img([4, 4], Color32::BLUE)), // PS holds the display image
            image_size: [4, 4],
            pixels_dirty: false,
            mask_clip: None,
        }],
        &[],
        &[],
    )
    .unwrap();
    let loaded = load_page_rasters(&dir, None, 0).unwrap();
    let r = &loaded.layers[0];
    assert_eq!(r.effects.len(), 1, "effects survived a non-dirty PS save");
    assert_eq!(r.image.size, [4, 4], "still showing rendered");
    assert!(
        (r.transform.cx - 9.0).abs() < 1e-6,
        "transform update applied"
    );

    // Remove effects: rendered file dropped, display falls back to the base.
    update_raster_effects(&dir, 0, "r", &[], None, None).unwrap();
    let loaded = load_page_rasters(&dir, None, 0).unwrap();
    let r = &loaded.layers[0];
    assert!(r.effects.is_empty(), "effects cleared");
    assert_eq!(r.image.size, [2, 2], "display back to the original base");
    assert_eq!(
        r.base_image.size, r.image.size,
        "with no effects, base_image equals the display"
    );

    // A pixels-dirty PS save bakes: writes a new base from the display, drops effects.
    update_raster_effects(
        &dir,
        0,
        "r",
        &effects,
        Some(&img([4, 4], Color32::BLUE)),
        None,
    )
    .unwrap();
    save_page_rasters(
        &dir,
        0,
        &[RasterLayerOut {
            uid: "r".into(),
            name: "Pic".into(),
            visible: true,
            opacity: 1.0,
            transform: TransformRec {
                cx: 9.0,
                cy: 9.0,
                rotation: 0.0,
                scale: 1.0,
            },
            deform: None,
            group_uid: None,
            image: Some(&img([4, 4], Color32::GREEN)),
            image_size: [4, 4],
            pixels_dirty: true,
            mask_clip: None,
        }],
        &[],
        &[],
    )
    .unwrap();
    let loaded = load_page_rasters(&dir, None, 0).unwrap();
    let r = &loaded.layers[0];
    assert!(r.effects.is_empty(), "dirty save baked effects away");
    assert_eq!(r.image.size, [4, 4], "base is now the baked image");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ps_split_then_typing_effects_survive_a_clean_resave() {
    // Reproduces the reported bug end-to-end at the persist layer: paste an image (typing) → PS
    // cuts it into TWO rasters → return to typing and apply effects to both → save. The split
    // rasters are `pixels_dirty` from the cut, so PS writes their bases on the page-leave flush.
    // Once persisted, PS clears the dirty flag (`LayerStack::mark_rasters_persisted`), so the
    // SAVE-time flush re-saves them as CLEAN and must preserve the typing tab's effects + `_fx`
    // PNGs rather than rewriting the bases and dropping the chain.
    let dir = std::env::temp_dir().join(format!("ml_split_fx_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);

    let tf = |cx: f32| TransformRec {
        cx,
        cy: 1.0,
        rotation: 0.0,
        scale: 1.0,
    };
    let base_a = img([2, 2], Color32::RED);
    let base_b = img([2, 2], Color32::BLUE);

    // PS page-leave flush: both halves are freshly cut, so both arrive `pixels_dirty` and their
    // bases are written. `pixels_dirty` toggles between the two flushes; everything else matches.
    let outs = |dirty: bool| {
        [
            RasterLayerOut {
                uid: "a".into(),
                name: "a".into(),
                visible: true,
                opacity: 1.0,
                transform: tf(1.0),
                deform: None,
                group_uid: None,
                image: Some(&base_a),
                image_size: base_a.size,
                pixels_dirty: dirty,
                mask_clip: None,
            },
            RasterLayerOut {
                uid: "b".into(),
                name: "b".into(),
                visible: true,
                opacity: 1.0,
                transform: tf(5.0),
                deform: None,
                group_uid: None,
                image: Some(&base_b),
                image_size: base_b.size,
                pixels_dirty: dirty,
                mask_clip: None,
            },
        ]
    };
    save_page_rasters(&dir, 0, &outs(true), &[], &[]).unwrap();

    // Typing applies (slightly different) effects to each half — non-destructive `_fx` writes.
    let fx_a = vec![serde_json::json!({"type":"shadow"})];
    let fx_b = vec![serde_json::json!({"type":"glow"})];
    update_raster_effects(&dir, 0, "a", &fx_a, Some(&img([4, 4], Color32::RED)), None).unwrap();
    update_raster_effects(&dir, 0, "b", &fx_b, Some(&img([4, 4], Color32::BLUE)), None)
        .unwrap();

    // SAVE-time PS flush. The dirty flag was cleared after the first flush, so both halves are
    // CLEAN here (PS still holds their original cut pixels, not the `_fx` image).
    save_page_rasters(&dir, 0, &outs(false), &[], &[]).unwrap();

    // Both halves keep their effects, show the rendered image, and their `_fx` PNGs survive.
    let loaded = load_page_rasters(&dir, None, 0).unwrap();
    assert_eq!(loaded.layers.len(), 2, "both split halves persisted");
    for uid in ["a", "b"] {
        let r = loaded.layers.iter().find(|l| l.uid == uid).unwrap();
        assert_eq!(
            r.effects.len(),
            1,
            "{uid}: effects survived the save-time flush"
        );
        assert_eq!(
            r.image.size,
            [4, 4],
            "{uid}: display is the rendered (effected) image"
        );
        assert!(
            dir.join(rendered_file_name(0, uid)).is_file(),
            "{uid}: rendered _fx PNG kept through prune"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn whole_page_save_preserves_unowned_rasters_and_drops_only_removed() {
    // Reproduces the "effects vanished on save to project" bug: the typing tab adds an effected
    // raster, then a PS-style whole-page save runs with a STALE/empty stack (the raster is not in
    // `layers`). The unowned raster — and its non-destructive effects — must survive; only a raster
    // listed in `removed_uids` is dropped.
    let dir = std::env::temp_dir().join(format!("ml_unowned_raster_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);

    // Typing adds an external image as a raster and applies effects (rendered PNG written).
    add_page_raster(
        &dir,
        None,
        &PageRasterSpec {
            page_idx: 0,
            uid: "typing",
            name: "Картинка",
            visible: true,
            opacity: 1.0,
            transform: TransformRec {
                cx: 1.0,
                cy: 1.0,
                rotation: 0.0,
                scale: 1.0,
            },
            image: &img([2, 2], Color32::RED),
        },
    )
    .unwrap();
    let effects = vec![serde_json::json!({"type":"shadow"})];
    update_raster_effects(
        &dir,
        0,
        "typing",
        &effects,
        Some(&img([4, 4], Color32::BLUE)),
        None,
    )
    .unwrap();

    // PS flush on "save to project" with a stale stack that knows nothing about the raster.
    save_page_rasters(&dir, 0, &[], &[], &[]).unwrap();
    let loaded = load_page_rasters(&dir, None, 0).unwrap();
    assert_eq!(
        loaded.layers.len(),
        1,
        "unowned raster survived the whole-page save"
    );
    let r = &loaded.layers[0];
    assert_eq!(r.uid, "typing");
    assert_eq!(r.effects.len(), 1, "effects preserved");
    assert_eq!(
        r.image.size,
        [4, 4],
        "still showing the rendered (effected) image"
    );

    // The rendered PNG must also survive pruning so the display loads after a restart.
    assert!(
        dir.join(rendered_file_name(0, "typing")).is_file(),
        "rendered _fx PNG kept through prune"
    );

    // Now an explicit removal (PS deleted it) drops the node on the next save.
    save_page_rasters(&dir, 0, &[], &[], &["typing".to_string()]).unwrap();
    let loaded = load_page_rasters(&dir, None, 0).unwrap();
    assert!(
        loaded.layers.is_empty(),
        "explicitly removed raster dropped"
    );
    assert!(
        !dir.join(rendered_file_name(0, "typing")).is_file(),
        "rendered PNG pruned after removal"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn manifest_round_trips_at_current_version_and_newer_reads_best_effort() {
    // Anchors the contract the future `compat` layer must preserve: a manifest we write carries
    // the current schema_version, reads back through `read_manifest` unchanged (an identity pass
    // at the current version), and a manifest tagged with a NEWER schema_version still parses
    // best-effort rather than erroring. This is the behavior Phase 1 moves into `compat.rs`.
    let dir = std::env::temp_dir().join(format!("ml_schema_ver_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);

    let red = img([2, 2], Color32::RED);
    save_page_rasters(
        &dir,
        0,
        &[RasterLayerOut {
            uid: "r".into(),
            name: "R".into(),
            visible: true,
            opacity: 1.0,
            transform: TransformRec {
                cx: 1.0,
                cy: 1.0,
                rotation: 0.0,
                scale: 1.0,
            },
            deform: None,
            group_uid: None,
            image: Some(&red),
            image_size: red.size,
            pixels_dirty: true,
            mask_clip: None,
        }],
        &[],
        &[],
    )
    .unwrap();

    let path = dir.join(MANIFEST_FILE);

    // Written at the current version.
    let raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        raw["schema_version"].as_u64().unwrap() as u32,
        LAYERS_SCHEMA_VERSION
    );

    // `read_manifest` returns it unchanged at the current version (identity pass).
    let m = read_manifest(&path).unwrap().unwrap();
    assert_eq!(m.schema_version, LAYERS_SCHEMA_VERSION);
    assert_eq!(m.pages.len(), 1);
    assert_eq!(m.pages[0].tree.len(), 1);
    assert_eq!(m.pages[0].tree[0].uid, "r");

    // A manifest tagged with a NEWER schema_version still parses best-effort (no error).
    let mut bumped = m;
    bumped.schema_version = LAYERS_SCHEMA_VERSION + 1;
    write_manifest(&path, &bumped).unwrap();
    let reread = read_manifest(&path).unwrap().unwrap();
    assert_eq!(reread.schema_version, LAYERS_SCHEMA_VERSION + 1);
    assert_eq!(
        reread.pages[0].tree[0].uid, "r",
        "newer file read best-effort"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn targeted_update_seeds_committed_page_so_edit_persists_to_unsaved() {
    // Repro of "scale/effects edited in typing not seen by PS/export": after "save to project"
    // the unsaved dir is gone and the raster lives ONLY in committed. A targeted update on the
    // unsaved dir would find no page and silently no-op — so the edit never reaches disk. With the
    // committed dir as `fallback_dir`, the page is seeded into the unsaved manifest and the edit
    // persists.
    let pid = std::process::id();
    let committed = std::env::temp_dir().join(format!("ml_seed_committed_{pid}"));
    let unsaved = std::env::temp_dir().join(format!("ml_seed_unsaved_{pid}"));
    let unsaved_nofb = std::env::temp_dir().join(format!("ml_seed_unsaved_nofb_{pid}"));
    for d in [&committed, &unsaved, &unsaved_nofb] {
        let _ = fs::remove_dir_all(d);
    }

    // A raster that exists only in the committed manifest, at scale 1.0.
    add_page_raster(
        &committed,
        None,
        &PageRasterSpec {
            page_idx: 0,
            uid: "r",
            name: "R",
            visible: true,
            opacity: 1.0,
            transform: TransformRec {
                cx: 1.0,
                cy: 1.0,
                rotation: 0.0,
                scale: 1.0,
            },
            image: &img([2, 2], Color32::RED),
        },
    )
    .unwrap();

    // Typing edits scale → 1.5 via a targeted update on the (empty) unsaved dir, committed as fallback.
    update_raster_geometry(
        &unsaved,
        0,
        "r",
        TransformRec {
            cx: 1.0,
            cy: 1.0,
            rotation: 0.0,
            scale: 1.5,
        },
        None,
        Some(committed.as_path()),
    )
    .unwrap();
    let loaded = load_page_rasters(&unsaved, Some(&committed), 0).unwrap();
    assert_eq!(loaded.layers.len(), 1);
    assert!(
        (loaded.layers[0].transform.scale - 1.5).abs() < 1e-6,
        "scale edit persisted to unsaved via fallback seeding"
    );

    // Without a fallback the edit can't reach the committed-only page (the bug): the reader still
    // sees the original scale 1.0.
    update_raster_geometry(
        &unsaved_nofb,
        0,
        "r",
        TransformRec {
            cx: 1.0,
            cy: 1.0,
            rotation: 0.0,
            scale: 1.5,
        },
        None,
        None,
    )
    .unwrap();
    let loaded = load_page_rasters(&unsaved_nofb, Some(&committed), 0).unwrap();
    assert!(
        loaded
            .layers
            .iter()
            .all(|l| (l.transform.scale - 1.0).abs() < 1e-6),
        "no fallback → edit does not reach the committed raster"
    );

    for d in [&committed, &unsaved, &unsaved_nofb] {
        let _ = fs::remove_dir_all(d);
    }
}

/// A raster layer with `uid` for the save-merge fixtures below.
fn fixture_raster<'a>(uid: &str, pic: &'a ColorImage) -> RasterLayerOut<'a> {
    RasterLayerOut {
        uid: uid.into(),
        name: uid.into(),
        visible: true,
        opacity: 1.0,
        transform: TransformRec { cx: 1.0, cy: 1.0, rotation: 0.0, scale: 1.0 },
        deform: None,
        group_uid: None,
        image: Some(pic),
        image_size: pic.size,
        pixels_dirty: true,
        mask_clip: None,
    }
}

#[test]
fn write_manifest_bytes_match_the_historical_pretty_layout() {
    // Byte compatibility of the docstore-backed writer: 2-space pretty JSON in struct field
    // order, no trailing newline, and no temp file left next to it.
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(MANIFEST_FILE);
    let pic = img([2, 2], Color32::WHITE);
    save_page_rasters(tmp.path(), 0, &[fixture_raster("r0", &pic)], &[], &[]).unwrap();
    let manifest = read_manifest(&path).unwrap().unwrap();
    write_manifest(&path, &manifest).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), serde_json::to_string_pretty(&manifest).unwrap());
    let leftovers: Vec<String> = fs::read_dir(tmp.path())
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn save_merge_with_the_real_layer_merge_preserves_committed_only_pages() {
    // End to end over `ms_project::save_merge`: the staging manifest must NOT be byte-copied
    // over the committed one (that would truncate committed-only pages); the injected per-page
    // merge runs instead, bubbles are copied through the store, and the staging dir is removed.
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("ch");
    let unsaved = tmp.path().join("ch_unsaved");
    let committed_layers = project.join(ms_config::LAYERS_DIR);
    let unsaved_layers = unsaved.join(ms_config::LAYERS_DIR);
    let pic = img([2, 2], Color32::WHITE);
    for p in 0..3 {
        save_page_rasters(&committed_layers, p, &[fixture_raster(&format!("c{p}"), &pic)], &[], &[]).unwrap();
    }
    save_page_rasters(&unsaved_layers, 0, &[fixture_raster("edited0", &pic)], &[], &[]).unwrap();
    fs::write(project.join(ms_config::BUBBLES_FILE), b"[]").unwrap();
    fs::write(unsaved.join(ms_config::BUBBLES_FILE), b"[\n  {\n    \"id\": 3\n  }\n]").unwrap();

    let owned: HashSet<usize> = [0].into_iter().collect();
    ms_project::save_merge::merge_unsaved_into_project(&unsaved, &project, |committed, staging| {
        merge_unsaved_layers_into_committed(committed, staging, &owned).map(|_wrote| ())
    })
    .unwrap();

    assert!(!unsaved.exists(), "staging removed");
    let merged = read_manifest(&committed_layers.join(MANIFEST_FILE)).unwrap().unwrap();
    let mut pages: Vec<usize> = merged.pages.iter().map(|p| p.img_idx).collect();
    pages.sort_unstable();
    assert_eq!(pages, vec![0, 1, 2], "committed-only pages preserved");
    assert!(merged.page(0).unwrap().tree.iter().any(|r| r.uid == "edited0"));
    assert!(merged.page(2).unwrap().tree.iter().any(|r| r.uid == "c2"));
    assert_eq!(fs::read(project.join(ms_config::BUBBLES_FILE)).unwrap(), b"[\n  {\n    \"id\": 3\n  }\n]");
    let leftovers: Vec<String> = [project.clone(), committed_layers.clone()]
        .iter()
        .flat_map(|dir| fs::read_dir(dir).unwrap())
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

/// Moves the document `doc` (currently JSON) into `format` (a no-op for JSON).
fn put_in_format(doc: &ms_docstore::DocRef, format: ms_docstore::DocFormat) {
    if format == ms_docstore::DocFormat::Db {
        ms_docstore::convert_document(doc, format, &ms_docstore::NoHook).unwrap();
    }
    assert!(doc.path_for(format).is_file(), "{} must exist", doc.path_for(format).display());
}

/// The other format than `format`.
fn other_format(format: ms_docstore::DocFormat) -> ms_docstore::DocFormat {
    match format {
        ms_docstore::DocFormat::Json => ms_docstore::DocFormat::Db,
        ms_docstore::DocFormat::Db => ms_docstore::DocFormat::Json,
    }
}

#[test]
fn save_merge_is_correct_for_every_committed_and_staging_format_pair() {
    // The staging and committed trees may hold the owned documents in different formats (a
    // converted chapter with a pre-conversion staging mirror, or the reverse). Whatever the
    // pair, the committed chapter must end up with exactly ONE file per document, in the
    // COMMITTED document's format, holding the merged content.
    use ms_docstore::DocFormat;
    use ms_page_ops::chapter_docs::{bubbles_doc, layers_doc};
    for committed_format in [DocFormat::Json, DocFormat::Db] {
        for staging_format in [DocFormat::Json, DocFormat::Db] {
            let tmp = tempfile::tempdir().unwrap();
            let project = tmp.path().join("ch");
            let unsaved = tmp.path().join("ch_unsaved");
            let committed_layers = project.join(ms_config::LAYERS_DIR);
            let unsaved_layers = unsaved.join(ms_config::LAYERS_DIR);
            let pic = img([2, 2], Color32::WHITE);
            for p in 0..3 {
                save_page_rasters(&committed_layers, p, &[fixture_raster(&format!("c{p}"), &pic)], &[], &[]).unwrap();
            }
            save_page_rasters(&unsaved_layers, 0, &[fixture_raster("edited0", &pic)], &[], &[]).unwrap();
            fs::write(project.join(ms_config::BUBBLES_FILE), b"[]").unwrap();
            fs::write(unsaved.join(ms_config::BUBBLES_FILE), b"[\n  {\n    \"id\": 3\n  }\n]").unwrap();
            for doc in [layers_doc(&project), bubbles_doc(&project)] {
                put_in_format(&doc, committed_format);
            }
            for doc in [layers_doc(&unsaved), bubbles_doc(&unsaved)] {
                put_in_format(&doc, staging_format);
            }

            let owned: HashSet<usize> = [0].into_iter().collect();
            ms_project::save_merge::merge_unsaved_into_project(&unsaved, &project, |committed, staging| {
                merge_unsaved_layers_into_committed(committed, staging, &owned).map(|_wrote| ())
            })
            .unwrap();

            let case = format!("committed {committed_format:?}, staging {staging_format:?}");
            assert!(!unsaved.exists(), "{case}: staging removed");
            for doc in [layers_doc(&project), bubbles_doc(&project)] {
                assert!(doc.path_for(committed_format).is_file(), "{case}: {} kept its format", doc.stem().display());
                assert!(!doc.path_for(other_format(committed_format)).exists(), "{case}: no second format of {}", doc.stem().display());
            }
            let merged = read_manifest(&committed_layers.join(MANIFEST_FILE)).unwrap().unwrap();
            let mut pages: Vec<usize> = merged.pages.iter().map(|p| p.img_idx).collect();
            pages.sort_unstable();
            assert_eq!(pages, vec![0, 1, 2], "{case}: committed-only pages preserved");
            assert!(merged.page(0).unwrap().tree.iter().any(|r| r.uid == "edited0"), "{case}");
            assert!(merged.page(2).unwrap().tree.iter().any(|r| r.uid == "c2"), "{case}");
            assert_eq!(ms_docstore::read_value(&bubbles_doc(&project)).unwrap(), Some(serde_json::json!([{"id": 3}])), "{case}");
            let leftovers: Vec<String> = [project.clone(), committed_layers.clone()]
                .iter()
                .flat_map(|dir| fs::read_dir(dir).unwrap())
                .filter_map(|e| e.ok()?.file_name().into_string().ok())
                .filter(|name| name.ends_with(".tmp") || name.ends_with("-journal"))
                .collect();
            assert!(leftovers.is_empty(), "{case}: {leftovers:?}");
        }
    }
}

#[test]
fn new_staging_documents_join_the_chapter_format() {
    // A staging manifest / bubbles document created in-session takes the chapter's format
    // (docstore rule B.3), not the process default: DB chapter -> `.db`, JSON chapter -> `.json`.
    use ms_docstore::DocFormat;
    use ms_page_ops::chapter_docs::{bubbles_doc, layers_doc};
    for chapter_format in [DocFormat::Json, DocFormat::Db] {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("ch");
        let unsaved = tmp.path().join("ch_unsaved");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join(ms_config::BUBBLES_FILE), b"[]").unwrap();
        put_in_format(&bubbles_doc(&project), chapter_format);

        let pic = img([2, 2], Color32::WHITE);
        save_page_rasters(&unsaved.join(ms_config::LAYERS_DIR), 0, &[fixture_raster("r0", &pic)], &[], &[]).unwrap();
        crate::bubbles_model::write_bubbles_snapshot_to(&unsaved.join(ms_config::BUBBLES_FILE), &[]).unwrap();
        for doc in [layers_doc(&unsaved), bubbles_doc(&unsaved)] {
            assert!(doc.path_for(chapter_format).is_file(), "{chapter_format:?}: {} created in the chapter format", doc.stem().display());
            assert!(!doc.path_for(other_format(chapter_format)).exists(), "{chapter_format:?}");
        }
    }
}

/// A raster-only save prunes only files the committed page no longer references: the page's live
/// `_text.png` renders share the `ps_p{page}_` prefix and must survive it, while a removed
/// raster's base PNG is pruned (after the manifest write).
#[test]
fn raster_save_prune_keeps_referenced_text_pngs() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    let raster = |uid: &str| RasterLayerOut {
        uid: uid.into(),
        name: uid.into(),
        visible: true,
        opacity: 1.0,
        transform: TransformRec { cx: 1.0, cy: 1.0, rotation: 0.0, scale: 1.0 },
        deform: None,
        group_uid: None,
        image: Some(&PNG_2X2),
        image_size: PNG_2X2.size,
        pixels_dirty: true,
        mask_clip: None,
    };
    save_page_rasters(dir, 0, &[raster("r1"), raster("r2")], &[], &[]).expect("rasters");
    let text_png = write_text_image(dir, 0, "t", &img([2, 2], Color32::WHITE)).expect("text png");
    let mut t = text_payload_out("t", 5, 0, false);
    t.rendered_file = Some(text_png.clone());
    write_page_text_payload(dir, None, 0, &[t]).expect("text");

    save_page_rasters(dir, 0, &[raster("r1")], &[], &["r2".to_string()]).expect("drop r2");
    assert!(dir.join(&text_png).is_file(), "a referenced text render must survive a raster save");
    assert!(dir.join(base_file_name(0, "r1")).is_file());
    assert!(!dir.join(base_file_name(0, "r2")).exists(), "the removed raster's PNG is pruned");
}

/// A committed chapter whose page 3 holds `rasters` and no text, plus a doc that loaded page 3 from
/// it (staging absent, as right after a reopen). Returns `(committed, unsaved, doc)`.
fn reopened_raster_only_page(root: &Path, rasters: &[&str]) -> (PathBuf, PathBuf, crate::layer_model::layer_doc::LayerDoc) {
    let committed = root.join("layers");
    let unsaved = root.join("layers_unsaved");
    let outs: Vec<RasterLayerOut> = rasters
        .iter()
        .map(|uid| RasterLayerOut {
            uid: (*uid).into(),
            name: (*uid).into(),
            visible: true,
            opacity: 1.0,
            transform: TransformRec { cx: 1.0, cy: 1.0, rotation: 0.0, scale: 1.0 },
            deform: None,
            group_uid: None,
            image: Some(&PNG_2X2),
            image_size: PNG_2X2.size,
            pixels_dirty: true,
            mask_clip: None,
        })
        .collect();
    save_page_rasters(&committed, 3, &outs, &[], &[]).expect("seed committed rasters");
    let page_sizes: HashMap<usize, [usize; 2]> = (0..=3).map(|p| (p, [2, 2])).collect();
    let mut doc = crate::layer_model::layer_doc::LayerDoc::new();
    doc.ensure_page_loaded(3, &unsaved, Some(committed.as_path()), None, &page_sizes).expect("load page 3");
    let loaded = doc.page(3).expect("resident").nodes.iter().filter(|n| n.is_raster()).count();
    assert_eq!(loaded, rasters.len(), "seed: the doc loaded every committed raster");
    (committed, unsaved, doc)
}

/// Raster uids of page 3 as the loader resolves it (`primary` first, per-page committed fallback).
fn page3_raster_uids(primary: &Path, fallback: Option<&Path>) -> Vec<String> {
    load_page_rasters(primary, fallback, 3).expect("load rasters").layers.into_iter().map(|l| l.uid).collect()
}

/// Deleting EVERY raster of a text-less page through the synchronous doc flush must persist: the
/// emptied page stays PRESENT-but-EMPTY in staging (it overrides committed), survives the text
/// write of the same flush, and the merge writes it into committed.
#[test]
fn deleting_every_raster_of_a_textless_page_persists_through_the_sync_flush() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (committed, unsaved, mut doc) = reopened_raster_only_page(tmp.path(), &["r1"]);

    assert!(doc.remove_node(3, "r1"));
    doc.flush_page_dropping_raster(3, &unsaved, Some(committed.as_path()), "r1").expect("flush");

    assert!(page3_raster_uids(&unsaved, Some(committed.as_path())).is_empty(), "staging view: the deleted raster must not fall back to committed");
    let owned: HashSet<usize> = [3].into_iter().collect();
    merge_unsaved_layers_into_committed(&committed, &unsaved, &owned).expect("merge");
    assert!(page3_raster_uids(&committed, None).is_empty(), "after save-to-project the deleted raster must not come back");
}

/// A text tombstone (text-only page whose last text was deleted, staged PRESENT-but-EMPTY) must
/// survive a later raster save that carries no rasters — e.g. the PS editor persisting that page
/// on leave. Removing the empty page would make the committed text resurrect.
#[test]
fn an_empty_raster_save_keeps_a_staged_text_tombstone() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let committed = tmp.path().join("layers");
    let unsaved = tmp.path().join("layers_unsaved");
    let file = write_text_image(&committed, 3, "t3", &img([2, 2], Color32::GREEN)).expect("text png");
    let mut t3 = text_payload_out("t3", 1, 0, false);
    t3.rendered_file = Some(file);
    write_page_text_payload(&committed, None, 3, &[t3]).expect("committed text");

    // Delete the last text: the text writer stages the page PRESENT-but-EMPTY.
    write_page_text_payload(&unsaved, Some(committed.as_path()), 3, &[]).expect("tombstone");
    assert!(load_page_text_nodes(&unsaved, Some(committed.as_path()), 3).expect("load").is_empty());

    // Both raster writers a PS page-leave can take: the sync free fn and the saver's transaction.
    save_page_rasters(&unsaved, 3, &[], &[], &[]).expect("empty raster save");
    assert!(load_page_text_nodes(&unsaved, Some(committed.as_path()), 3).expect("load").is_empty(), "sync raster save must keep the tombstone");
    let mut txn = ManifestTxn::begin(&unsaved).expect("txn");
    txn.save_page_rasters(3, &[], &[], &[], Some(committed.as_path())).expect("txn raster save");
    txn.commit().expect("commit");
    assert!(load_page_text_nodes(&unsaved, Some(committed.as_path()), 3).expect("load").is_empty(), "txn raster save must keep the tombstone");

    let owned: HashSet<usize> = [3].into_iter().collect();
    merge_unsaved_layers_into_committed(&committed, &unsaved, &owned).expect("merge");
    assert!(load_page_text_nodes(&committed, None, 3).expect("load").is_empty(), "the deleted text must not come back");
}

/// A raster-only save on a page staged nowhere yet seeds it from committed, so the committed TEXT of
/// that page stays visible in staging when the rasters are deleted (and a page with nothing to
/// change writes nothing).
#[test]
fn raster_save_with_fallback_seeds_committed_text_and_elides_a_no_op() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (committed, unsaved, _doc) = reopened_raster_only_page(tmp.path(), &["r1"]);
    let file = write_text_image(&committed, 3, "t3", &img([2, 2], Color32::GREEN)).expect("text png");
    let mut t3 = text_payload_out("t3", 9, 0, false);
    t3.rendered_file = Some(file);
    write_page_text_payload(&committed, None, 3, &[t3]).expect("committed text");

    // A save that owns nothing and removes nothing leaves staging untouched.
    let mut txn = ManifestTxn::begin(&unsaved).expect("txn");
    txn.save_page_rasters(3, &[], &[], &[], Some(committed.as_path())).expect("no-op save");
    assert!(!txn.is_dirty(), "a raster save that changes nothing must not stage the page");
    drop(txn);
    assert!(!unsaved.join(MANIFEST_FILE).exists());

    let mut txn = ManifestTxn::begin(&unsaved).expect("txn");
    txn.save_page_rasters(3, &[], &[], &["r1".to_string()], Some(committed.as_path())).expect("delete r1");
    txn.commit().expect("commit");
    assert!(page3_raster_uids(&unsaved, Some(committed.as_path())).is_empty(), "r1 deleted");
    assert_eq!(load_page_text_nodes(&unsaved, Some(committed.as_path()), 3).expect("load").len(), 1, "committed text stays visible in staging");
}

static PNG_2X2: std::sync::LazyLock<ColorImage> = std::sync::LazyLock::new(|| ColorImage::filled([2, 2], Color32::RED));

/// The structural transaction ops: without a fallback a page absent from the manifest is a no-op
/// (the free functions' historical contract); with the committed fallback a committed-only page is
/// seeded and the edit staged, while an edit that changes nothing stages nothing.
#[test]
fn structural_txn_ops_seed_a_committed_only_page_and_elide_a_no_op() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let committed = tmp.path().join("ch").join("layers");
    let staging = tmp.path().join("ch_unsaved").join("layers");
    fs::create_dir_all(&committed).expect("mkdir committed");
    fs::create_dir_all(&staging).expect("mkdir staging");
    let pic = img([2, 2], Color32::RED);
    save_page_rasters(&committed, 0, &[fixture_raster("a", &pic), fixture_raster("b", &pic)], &[], &[]).expect("seed committed");
    let order = |uids: [&str; 2]| uids.iter().map(|u| BandRef::Raster((*u).to_string())).collect::<Vec<_>>();
    let staged_uids = || load_page_rasters(&staging, Some(committed.as_path()), 0).expect("load").layers.into_iter().map(|l| l.uid).collect::<Vec<_>>();

    // Free function / no fallback: the page is absent from staging, so nothing is written.
    save_page_band_order(&staging, 0, &order(["b", "a"])).expect("free fn");
    assert!(!staging.join(MANIFEST_FILE).exists(), "absent page without fallback is a no-op");

    // Same order as committed, with fallback: seeded, unchanged, seed undone.
    let mut txn = ManifestTxn::begin(&staging).expect("txn");
    assert!(!txn.save_page_band_order(0, &order(["a", "b"]), Some(committed.as_path())).expect("no-op"));
    assert!(!txn.is_dirty(), "a no-op structural edit stages nothing");
    drop(txn);

    // A real reorder with fallback: seeded and staged.
    let mut txn = ManifestTxn::begin(&staging).expect("txn");
    assert!(txn.save_page_band_order(0, &order(["b", "a"]), Some(committed.as_path())).expect("reorder"));
    assert!(txn.commit().expect("commit"));
    assert_eq!(staged_uids(), vec!["b", "a"]);

    // A grouping edit on the now-staged page through the free function (no fallback needed).
    let edit = GroupingEdit {
        new_groups: vec![GroupMeta { uid: "g".into(), name: "G".into(), visible: true, opacity: 1.0, collapsed: false }],
        set_membership: vec![("a".into(), Some("g".into()))],
        ..GroupingEdit::default()
    };
    save_page_grouping(&staging, 0, &edit).expect("grouping");
    // The seeded page references the committed PNGs, so the load needs the committed fallback.
    let page = load_page_rasters(&staging, Some(committed.as_path()), 0).expect("load");
    assert_eq!(page.groups.iter().map(|g| g.uid.as_str()).collect::<Vec<_>>(), vec!["g"]);
    assert_eq!(page.layers.iter().find(|l| l.uid == "a").and_then(|l| l.group_uid.as_deref()), Some("g"));
}
