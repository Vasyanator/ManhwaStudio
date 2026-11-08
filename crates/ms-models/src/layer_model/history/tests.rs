/*
File: crates/ms-models/src/layer_model/history/tests.rs

Purpose:
Unit tests of the layer history: every `LayerEditOp` variant's apply / inverse round trip on an
in-memory doc (one page-revision bump per apply), the undo / redo driver (redo truncation, skipping
orphaned entries, pruning a page after a failed step, eviction pruning, weight accounting) and the
page persistence of an undo step against an on-disk staging directory.

Notes:
In-memory fixtures need no disk. The persistence tests write only under a unique
`std::env::temp_dir()` directory that each test removes.
*/

use std::path::{Path, PathBuf};
use std::sync::Arc;

use eframe::egui::{Color32, ColorImage};
use ms_actions::{ApplyDirection, RasterDiff, ReversibleAction};
use ms_text_render::types::RenderedTextExtraInfo;

use super::{GroupMetaValue, LayerEditError, LayerEditKind, LayerEditOp, LifecycleDir, NodeGeometry, PagePersist, ZSlot};
use crate::layer_model::layer_doc::{DecodedPagePayload, LayerDoc, LayerNode, NodeBody, NodeKind};
use crate::layer_model::manifest::{DeformRec, TransformRec};
use crate::layer_model::ordering::Band;
use crate::layer_model::persist::{self, GroupMeta};

fn tf(cx: f32, cy: f32) -> TransformRec {
    TransformRec { cx, cy, rotation: 0.0, scale: 1.0 }
}

fn raster(uid: &str, z: u32, color: Color32) -> LayerNode {
    LayerNode {
        uid: uid.into(),
        name: uid.into(),
        kind: NodeKind::Raster,
        z,
        visible: true,
        opacity: 1.0,
        group_uid: None,
        text_layer_idx: None,
        text_pinned: false,
        text_pinned_by_group: false,
        transform: tf(1.0, 1.0),
        deform: None,
        generation: 0,
        pixels_dirty: false,
        surface_binding: None,
        body: NodeBody::Raster {
            base_image: ColorImage::filled([4, 4], color),
            display_image: ColorImage::filled([4, 4], color),
            effects: Vec::new(),
            base_file: persist::base_file_name(0, uid),
            mask_clip: None,
        },
    }
}

fn text(uid: &str, z: u32) -> LayerNode {
    LayerNode {
        uid: uid.into(),
        name: uid.into(),
        kind: NodeKind::Text,
        z,
        visible: true,
        opacity: 1.0,
        group_uid: None,
        text_layer_idx: Some(0),
        text_pinned: true,
        text_pinned_by_group: false,
        transform: tf(2.0, 2.0),
        deform: None,
        generation: 0,
        pixels_dirty: false,
        surface_binding: None,
        body: NodeBody::Text {
            render_data: serde_json::json!({"text": "x"}),
            image: ColorImage::filled([3, 3], Color32::WHITE),
            is_image: false,
            payload_uid: uid.into(),
            mask_clip: None,
            extra_centers: RenderedTextExtraInfo::default(),
            centering_frame: None,
        },
    }
}

/// A doc with pages 0 and 1 resident, each holding raster `r0` (z 0), text `t0` (z 1), raster `r1`
/// (z 2) and group `g0`.
fn fixture_doc() -> LayerDoc {
    let mut doc = LayerDoc::new();
    for page in 0..2 {
        doc.insert_decoded_page(
            page,
            DecodedPagePayload {
                nodes: vec![raster("r0", 0, Color32::RED), text("t0", 1), raster("r1", 2, Color32::BLUE)],
                groups: vec![GroupMeta { uid: "g0".into(), name: "G".into(), visible: true, opacity: 1.0, collapsed: false }],
            },
        );
    }
    doc
}

fn node<'a>(doc: &'a LayerDoc, page: usize, uid: &str) -> &'a LayerNode {
    doc.page(page)
        .and_then(|p| p.nodes.iter().find(|n| n.uid == uid))
        .unwrap_or_else(|| panic!("node {uid} on page {page}"))
}

/// Applies `op` then its inverse, asserting each apply bumps page `page` exactly once (by the
/// document version, which advances by one per bump) and leaves page 1 untouched.
fn round_trip(doc: &mut LayerDoc, mut op: LayerEditOp, check_after: impl Fn(&LayerDoc), check_before: impl Fn(&LayerDoc)) {
    let page = op.page();
    let other = doc.page_revision(1 - page);
    let v0 = doc.version();
    op.apply(doc).expect("forward apply");
    assert_eq!(doc.version(), v0 + 1, "forward apply bumps once");
    assert_eq!(doc.page_revision(page), doc.version());
    check_after(doc);
    let mut inverse = op.inverse();
    inverse.apply(doc).expect("inverse apply");
    assert_eq!(doc.version(), v0 + 2, "inverse apply bumps once");
    check_before(doc);
    assert_eq!(doc.page_revision(1 - page), other, "the other page is untouched");
}

fn mesh() -> DeformRec {
    DeformRec { cols: 2, rows: 2, points_px: vec![[0.0, 0.0], [4.0, 0.0], [0.0, 4.0], [4.0, 4.0]] }
}

#[test]
fn geometry_round_trip_moves_transform_and_mesh_together() {
    let mut doc = fixture_doc();
    let before = doc.node_geometry(0, "r0").expect("geometry");
    let op = LayerEditOp::Geometry { page: 0, uid: "r0".into(), before, after: NodeGeometry::new(tf(9.0, 8.0), Some(mesh())) };
    round_trip(
        &mut doc,
        op,
        |d| {
            let n = node(d, 0, "r0");
            assert!((n.transform.cx - 9.0).abs() < f32::EPSILON && n.deform.is_some());
        },
        |d| {
            let n = node(d, 0, "r0");
            assert!((n.transform.cx - 1.0).abs() < f32::EPSILON && n.deform.is_none());
        },
    );
}

#[test]
fn set_node_geometry_returns_the_replaced_placement_and_refuses_missing_targets() {
    let mut doc = fixture_doc();
    let replaced = doc.set_node_geometry(0, "t0", NodeGeometry::new(tf(5.0, 5.0), Some(mesh()))).expect("set");
    assert!((replaced.transform.cx - 2.0).abs() < f32::EPSILON && replaced.deform.is_none());
    let v = doc.version();
    assert!(matches!(doc.set_node_geometry(0, "nope", NodeGeometry::new(tf(0.0, 0.0), None)), Err(LayerEditError::TargetGone { .. })));
    assert!(matches!(doc.set_node_geometry(7, "t0", NodeGeometry::new(tf(0.0, 0.0), None)), Err(LayerEditError::NotResident { page: 7 })));
    assert_eq!(doc.version(), v, "a refused set changes nothing");
}

#[test]
fn visibility_opacity_round_trips() {
    let mut doc = fixture_doc();
    round_trip(
        &mut doc,
        LayerEditOp::Visibility { page: 0, uid: "t0".into(), before: true, after: false },
        |d| assert!(!node(d, 0, "t0").visible),
        |d| assert!(node(d, 0, "t0").visible),
    );
    round_trip(
        &mut doc,
        LayerEditOp::Opacity { page: 1, uid: "r1".into(), before: 1.0, after: 0.25 },
        |d| assert!((node(d, 1, "r1").opacity - 0.25).abs() < f32::EPSILON),
        |d| assert!((node(d, 1, "r1").opacity - 1.0).abs() < f32::EPSILON),
    );
}

#[test]
fn mask_clip_round_trips_on_both_kinds_and_bumps_generation() {
    let mut doc = fixture_doc();
    for uid in ["r0", "t0"] {
        let gen0 = node(&doc, 0, uid).generation;
        round_trip(
            &mut doc,
            LayerEditOp::MaskClip { page: 0, uid: uid.into(), before: None, after: Some(true) },
            |d| {
                let clip = match &node(d, 0, uid).body {
                    NodeBody::Raster { mask_clip, .. } | NodeBody::Text { mask_clip, .. } => *mask_clip,
                    NodeBody::Surface(_) => panic!("{uid} is not a surface"),
                };
                assert_eq!(clip, Some(true));
            },
            |d| {
                let clip = match &node(d, 0, uid).body {
                    NodeBody::Raster { mask_clip, .. } | NodeBody::Text { mask_clip, .. } => *mask_clip,
                    NodeBody::Surface(_) => panic!("{uid} is not a surface"),
                };
                assert_eq!(clip, None);
            },
        );
        assert_eq!(node(&doc, 0, uid).generation, gen0 + 2, "each apply re-clips");
    }
}

#[test]
fn group_meta_round_trips_and_a_gone_group_is_target_gone() {
    let mut doc = fixture_doc();
    let on = GroupMetaValue { visible: true, opacity: 1.0 };
    let off = GroupMetaValue { visible: false, opacity: 1.0 };
    let op = LayerEditOp::GroupMeta { page: 0, group_uid: "g0".into(), before: on, after: off };
    assert_eq!(op.kind(), LayerEditKind::GroupVisibility);
    round_trip(
        &mut doc,
        op,
        |d| assert!(!d.page(0).expect("page").groups[0].visible),
        |d| assert!(d.page(0).expect("page").groups[0].visible),
    );
    let mut gone = LayerEditOp::GroupMeta { page: 0, group_uid: "gone".into(), before: on, after: off };
    assert!(matches!(gone.apply(&mut doc), Err(LayerEditError::TargetGone { .. })));
}

#[test]
fn z_order_restores_exact_z_values() {
    let mut doc = fixture_doc();
    let before = doc.z_order_snapshot(0).expect("snapshot");
    let after = vec![
        ZSlot { uid: "r1".into(), z: 0 },
        ZSlot { uid: "r0".into(), z: 4 },
        ZSlot { uid: "t0".into(), z: 9 },
    ];
    round_trip(
        &mut doc,
        LayerEditOp::ZOrder { page: 0, before: before.clone(), after },
        |d| {
            let order: Vec<(&str, u32)> = d.page(0).expect("page").nodes.iter().map(|n| (n.uid.as_str(), n.z)).collect();
            assert_eq!(order, [("r1", 0), ("r0", 4), ("t0", 9)]);
        },
        |d| assert_eq!(d.z_order_snapshot(0).expect("snapshot"), before),
    );
}

#[test]
fn z_order_ranks_an_unlisted_node_above_and_refuses_a_missing_one() {
    let mut doc = fixture_doc();
    assert!(doc.add_node_at_z(0, raster("late", 5, Color32::GREEN), 1_000));
    let mut op = LayerEditOp::ZOrder {
        page: 0,
        before: Vec::new(),
        after: vec![ZSlot { uid: "r0".into(), z: 0 }, ZSlot { uid: "t0".into(), z: 1 }, ZSlot { uid: "r1".into(), z: 2 }],
    };
    op.apply(&mut doc).expect("apply");
    assert_eq!(node(&doc, 0, "late").z, 3, "unlisted node re-ranked just above the listed ones");
    let mut missing = LayerEditOp::ZOrder { page: 0, before: Vec::new(), after: vec![ZSlot { uid: "nope".into(), z: 0 }] };
    let v = doc.version();
    assert!(matches!(missing.apply(&mut doc), Err(LayerEditError::TargetGone { .. })));
    assert_eq!(doc.version(), v);
}

#[test]
fn lifecycle_removes_and_re_adds_at_the_recorded_z() {
    let mut doc = fixture_doc();
    let snapshot = doc.node_snapshot(0, "t0").expect("snapshot");
    let gen0 = snapshot.generation;
    // A recorded DELETE: the live removal already happened.
    assert!(doc.remove_node(0, "t0"));
    let op = LayerEditOp::node_lifecycle(0, snapshot, LifecycleDir::Removed);
    assert_eq!(op.kind(), LayerEditKind::DeleteLayer);
    let mut undo = op.inverse();
    let v = doc.version();
    undo.apply(&mut doc).expect("re-add");
    assert_eq!(doc.version(), v + 1, "a re-add bumps once");
    let back = node(&doc, 0, "t0");
    assert_eq!(back.z, 1);
    assert!(back.pixels_dirty, "a re-added node rewrites its PNG");
    assert_eq!(back.generation, gen0 + 1, "a re-added node gets a fresh generation");
    // Re-adding again collides with the node now present.
    assert!(matches!(undo.apply(&mut doc), Err(LayerEditError::Conflict { .. })));
    let mut redo = op.clone();
    redo.apply(&mut doc).expect("remove again");
    assert!(doc.page(0).expect("page").nodes.iter().all(|n| n.uid != "t0"));
    assert!(matches!(redo.apply(&mut doc), Err(LayerEditError::TargetGone { .. })));
}

/// A re-add whose recorded Z was taken by an unrecorded add re-ranks the squatter (and everything
/// above it) one step up instead of failing, in one revision bump.
#[test]
fn lifecycle_re_add_re_ranks_a_taken_z() {
    let mut doc = fixture_doc();
    let snapshot = doc.node_snapshot(0, "r0").expect("snapshot");
    assert!(doc.remove_node(0, "r0"));
    assert!(doc.add_node_at_z(0, raster("squatter", 0, Color32::GREEN), 0));
    let above: Vec<(String, u32)> =
        doc.page(0).expect("page").nodes.iter().filter(|n| n.uid != "squatter").map(|n| (n.uid.clone(), n.z)).collect();
    let mut undo = LayerEditOp::node_lifecycle(0, snapshot, LifecycleDir::Removed).inverse();
    let v = doc.version();
    undo.apply(&mut doc).expect("the re-add re-ranks instead of refusing");
    assert_eq!(doc.version(), v + 1, "one bump for the shift and the insert");
    assert_eq!(node(&doc, 0, "r0").z, 0, "the re-added node takes its recorded Z");
    assert_eq!(node(&doc, 0, "squatter").z, 1, "the squatter moved one step up");
    for (uid, z) in above {
        assert_eq!(node(&doc, 0, &uid).z, z + 1, "{uid} above the slot moved up too");
    }
    let zs: Vec<u32> = doc.page(0).expect("page").nodes.iter().map(|n| n.z).collect();
    assert!(zs.windows(2).all(|w| w[0] < w[1]), "Z stays unique and sorted: {zs:?}");
}

/// The history clock stamps every recorded entry; a step keeps its stamp on both stacks.
#[test]
fn entries_carry_their_record_stamp_across_undo_and_redo() {
    let mut doc = fixture_doc();
    assert_eq!(doc.history_clock(), 0);
    doc.record_edit(LayerEditOp::Visibility { page: 0, uid: "r0".into(), before: true, after: false });
    doc.record_edit(LayerEditOp::Opacity { page: 0, uid: "r0".into(), before: 1.0, after: 0.5 });
    assert_eq!(doc.history_clock(), 2);
    assert_eq!(doc.peek_undo_seq(), Some(2));
    assert_eq!(doc.peek_undo_kind(), Some(LayerEditKind::Opacity));
    let scratch = Scratch::new("clock");
    doc.undo(scratch.path(), None).expect("undo").expect("a step");
    assert_eq!(doc.peek_undo_seq(), Some(1));
    assert_eq!(doc.peek_redo_seq(), Some(2), "the undone entry keeps its stamp");
    assert_eq!(doc.peek_redo_kind(), Some(LayerEditKind::Opacity));
    assert_eq!(doc.history_clock(), 2, "an undo does not advance the clock");
}

/// A forward diff that paints pixel 0 of `r0`'s 4×4 base (red -> green).
fn paint_diff() -> RasterDiff {
    let before = ColorImage::filled([4, 4], Color32::RED);
    let mut after = before.clone();
    after.pixels[0] = Color32::GREEN;
    RasterDiff::from_rgba(before.as_raw(), after.as_raw(), [4, 4], 2).expect("diff")
}

#[test]
fn raster_pixels_undo_restores_bytes_and_bumps_generation() {
    let mut doc = fixture_doc();
    let diff = Arc::new(paint_diff());
    let gen0 = node(&doc, 0, "r0").generation;
    round_trip(
        &mut doc,
        LayerEditOp::RasterPixels { page: 0, uid: "r0".into(), diff, dir: ApplyDirection::Forward },
        |d| {
            let NodeBody::Raster { base_image, display_image, .. } = &node(d, 0, "r0").body else {
                panic!("raster");
            };
            assert_eq!(base_image.pixels[0], Color32::GREEN);
            assert_eq!(display_image.pixels[0], Color32::GREEN, "display mirrors base");
        },
        |d| {
            let NodeBody::Raster { base_image, display_image, .. } = &node(d, 0, "r0").body else {
                panic!("raster");
            };
            assert!(base_image.pixels.iter().all(|p| *p == Color32::RED));
            assert!(display_image.pixels.iter().all(|p| *p == Color32::RED));
        },
    );
    let n = node(&doc, 0, "r0");
    assert_eq!(n.generation, gen0 + 2);
    assert!(n.pixels_dirty);
    assert!(doc.page_has_pending_save(0), "a pixel apply advances the raster dirty epoch");
}

#[test]
fn raster_pixels_refuses_a_text_node_and_a_size_mismatch_without_change() {
    let mut doc = fixture_doc();
    let diff = Arc::new(paint_diff());
    let v = doc.version();
    let mut on_text = LayerEditOp::RasterPixels { page: 0, uid: "t0".into(), diff, dir: ApplyDirection::Forward };
    assert!(matches!(on_text.apply(&mut doc), Err(LayerEditError::KindMismatch { .. })));
    let wrong = RasterDiff::from_rgba(&[0; 4], &[1; 4], [1, 1], 2).expect("diff");
    let mut sized = LayerEditOp::RasterPixels { page: 0, uid: "r0".into(), diff: Arc::new(wrong), dir: ApplyDirection::Forward };
    assert!(matches!(sized.apply(&mut doc), Err(LayerEditError::Raster { .. })));
    assert_eq!(doc.version(), v, "refused pixel ops change nothing");
}

/// A unique scratch directory under the system temp dir, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("ms_layer_history_{tag}_{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).expect("clear stale scratch");
        }
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if self.0.exists()
            && let Err(err) = std::fs::remove_dir_all(&self.0)
        {
            eprintln!("could not remove {}: {err}", self.0.display());
        }
    }
}

#[test]
fn record_edit_clears_redo_and_peeks_kinds() {
    let dir = Scratch::new("redo");
    let mut doc = fixture_doc();
    doc.set_visibility(0, "r0", false);
    doc.record_edit(LayerEditOp::Visibility { page: 0, uid: "r0".into(), before: true, after: false });
    assert_eq!(doc.peek_undo_kind(), Some(LayerEditKind::Visibility));
    let outcome = doc.undo(dir.path(), None).expect("undo").expect("a step");
    assert_eq!(outcome.page, 0);
    assert_eq!(outcome.persist, PagePersist::WholePage);
    assert!(node(&doc, 0, "r0").visible);
    assert!(doc.can_redo());
    assert_eq!(doc.peek_redo_kind(), Some(LayerEditKind::Visibility));
    doc.set_opacity(0, "r1", 0.5);
    doc.record_edit(LayerEditOp::Opacity { page: 0, uid: "r1".into(), before: 1.0, after: 0.5 });
    assert!(!doc.can_redo(), "a fresh edit truncates the redo branch");
}

#[test]
fn record_edit_drops_an_op_for_a_page_that_is_not_resident() {
    let mut doc = fixture_doc();
    doc.record_edit(LayerEditOp::Visibility { page: 5, uid: "r0".into(), before: true, after: false });
    assert!(!doc.can_undo());
}

#[test]
fn history_survives_a_page_switch_and_eviction_prunes_only_that_page() {
    let dir = Scratch::new("evict");
    let mut doc = fixture_doc();
    doc.record_edit(LayerEditOp::Visibility { page: 1, uid: "r0".into(), before: true, after: false });
    doc.record_edit(LayerEditOp::Visibility { page: 0, uid: "r0".into(), before: true, after: false });
    doc.record_edit(LayerEditOp::Opacity { page: 1, uid: "r1".into(), before: 1.0, after: 0.5 });
    doc.evict_page(1);
    let outcome = doc.undo(dir.path(), None).expect("undo").expect("a step");
    assert_eq!(outcome.page, 0, "page 1's entries left with the page");
    assert!(doc.undo(dir.path(), None).expect("undo").is_none());
}

#[test]
fn undo_skips_entries_whose_target_left_the_page() {
    let dir = Scratch::new("skip");
    let mut doc = fixture_doc();
    doc.record_edit(LayerEditOp::Visibility { page: 0, uid: "r0".into(), before: true, after: false });
    doc.record_edit(LayerEditOp::Visibility { page: 0, uid: "r1".into(), before: true, after: false });
    // Removed outside the history (e.g. a text deletion this phase does not record).
    assert!(doc.remove_node(0, "r1"));
    let outcome = doc.undo(dir.path(), None).expect("undo").expect("a step");
    assert_eq!(outcome.skipped, 1);
    assert_eq!(outcome.uids, ["r0"]);
}

#[test]
fn a_failed_step_prunes_its_page_and_keeps_the_others() {
    let dir = Scratch::new("prune");
    let mut doc = fixture_doc();
    doc.record_edit(LayerEditOp::Visibility { page: 1, uid: "r0".into(), before: true, after: false });
    doc.record_edit(LayerEditOp::Visibility { page: 0, uid: "r0".into(), before: true, after: false });
    let wrong = RasterDiff::from_rgba(&[0; 4], &[1; 4], [1, 1], 2).expect("diff");
    doc.record_edit(LayerEditOp::RasterPixels { page: 0, uid: "r0".into(), diff: Arc::new(wrong), dir: ApplyDirection::Forward });
    let err = doc.undo(dir.path(), None).expect_err("corrupt step");
    assert_eq!(err.page(), 0);
    let outcome = doc.undo(dir.path(), None).expect("undo").expect("a step");
    assert_eq!(outcome.page, 1, "page 0's remaining entry was pruned with it");
    assert!(!doc.can_undo());
}

#[test]
fn weight_tracks_pixel_and_lifecycle_payloads() {
    let mut doc = fixture_doc();
    let diff = Arc::new(paint_diff());
    let diff_bytes = diff.compressed_len();
    doc.record_edit(LayerEditOp::RasterPixels { page: 0, uid: "r0".into(), diff, dir: ApplyDirection::Forward });
    assert_eq!(doc.history.undo_weight(), diff_bytes);
    let snapshot = doc.node_snapshot(0, "r1").expect("snapshot");
    doc.record_edit(LayerEditOp::node_lifecycle(0, snapshot, LifecycleDir::Added));
    // Base + display, 4×4 each, 4 bytes per pixel.
    assert_eq!(doc.history.undo_weight(), diff_bytes + 2 * 16 * 4);
    doc.record_edit(LayerEditOp::Visibility { page: 0, uid: "r0".into(), before: true, after: false });
    assert_eq!(doc.history.undo_weight(), diff_bytes + 2 * 16 * 4, "field ops weigh nothing");
}

#[test]
fn label_ids_round_trip() {
    for kind in LayerEditKind::ALL {
        assert_eq!(LayerEditKind::from_label_id(kind.label_id()), Some(kind));
    }
    assert_eq!(LayerEditKind::from_label_id("brush"), None);
}

#[test]
fn undo_persistence_drops_and_restores_a_raster_on_disk() {
    let dir = Scratch::new("persist");
    let mut doc = LayerDoc::new();
    doc.insert_decoded_page(0, DecodedPagePayload { nodes: Vec::new(), groups: Vec::new() });
    let mut fresh = raster("r0", 0, Color32::RED);
    fresh.pixels_dirty = true;
    assert!(doc.add_node(0, fresh));
    doc.flush_page(0, dir.path(), None).expect("seed flush");
    let mut top = raster("r1", 0, Color32::BLUE);
    top.pixels_dirty = true;
    assert!(doc.add_node(0, top));
    doc.flush_page(0, dir.path(), None).expect("second flush");
    // A recorded DELETE of r0 (bottom), persisted like the live delete.
    let snapshot = doc.node_snapshot(0, "r0").expect("snapshot");
    assert!(doc.remove_node(0, "r0"));
    doc.flush_page_dropping_raster(0, dir.path(), None, "r0").expect("delete flush");
    doc.record_edit(LayerEditOp::node_lifecycle(0, snapshot, LifecycleDir::Removed));
    let rasters = |d: &Path| -> Vec<String> {
        persist::load_page_rasters(d, None, 0).expect("load").layers.into_iter().map(|l| l.uid).collect()
    };
    assert_eq!(rasters(dir.path()), ["r1"]);

    let undo = doc.undo(dir.path(), None).expect("undo").expect("a step");
    assert_eq!(undo.applied, LayerEditKind::AddLayer);
    assert_eq!(undo.persist, PagePersist::WholePageThenBandOrder);
    assert!(undo.persist_error.is_none());
    let bands = persist::load_page_bands(dir.path(), None, 0);
    let raster_z = |uid: &str| bands.iter().find_map(|b| match b {
        Band::Raster { uid: u, z } if u == uid => Some(*z),
        Band::Raster { .. } | Band::TextGroup { .. } | Band::PinnedText { .. } | Band::Surface { .. } => None,
    });
    let (Some(z0), Some(z1)) = (raster_z("r0"), raster_z("r1")) else {
        panic!("both rasters are on disk: {bands:?}");
    };
    assert!(z0 < z1, "the re-added raster is back BELOW r1 on disk: {bands:?}");

    let redo = doc.redo(dir.path(), None).expect("redo").expect("a step");
    assert_eq!(redo.persist, PagePersist::WholePageDroppingRaster("r0".into()));
    assert_eq!(rasters(dir.path()), ["r1"]);
}
