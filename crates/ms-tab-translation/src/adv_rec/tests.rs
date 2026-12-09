/*
File: crates/ms-tab-translation/src/adv_rec/tests.rs

Purpose:
Tests of the advanced-recognition preview: characterization of the CPU preview (rotated size,
brush-stroke pixels) recorded on the single-texture code, and the GPU contract of the tiled
preview (no tile above the backend limit, partial overlay re-upload) against a windowless
`egui::Context`.
*/

use super::*;

/// FNV-1a over the RGBA bytes of `image`.
fn pixels_hash(image: &ColorImage) -> u64 {
    image.pixels.iter().flat_map(|px| px.to_array()).fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// A deterministic, non-uniform opaque test crop.
fn probe_image(size: [usize; 2]) -> ColorImage {
    let pixels = (0..size[0] * size[1])
        .map(|index| {
            let (x, y) = (index % size[0], index / size[0]);
            Color32::from_rgb(u8::try_from(x % 251).unwrap_or(0), u8::try_from(y % 241).unwrap_or(0), u8::try_from((x + y) % 239).unwrap_or(0))
        })
        .collect();
    ColorImage::new(size, pixels)
}

/// A session over `image` with the brush on (hardness 0.5), as the loader would open it.
fn probe_session(image: ColorImage) -> AdvancedRecognitionSession {
    let mut session = AdvancedRecognitionSession::new(AdvancedRecognitionSelection { page_idx: 0, uv_rect: [0.0, 0.0, 1.0, 1.0] }, image, 1);
    session.brush_enabled = true;
    session.brush_hardness = 0.5;
    session
}

/// Paints a two-segment stroke through preview pixels, the preview shown 1:1 at the origin.
fn probe_stroke(session: &mut AdvancedRecognitionSession) {
    session.brush.set_radius_px(6);
    let [w, h] = session.preview_base_image.size;
    let image_rect = Rect::from_min_size(Pos2::ZERO, egui::vec2(w as f32, h as f32));
    for (x, y) in [(20.0, 40.0), (34.0, 120.0), (30.0, 200.0)] {
        paint_adv_rec_brush_to(session, Pos2::new(x, y), image_rect, false);
    }
}

/// Recorded on the single-texture code: a 40x20000 selection rotated 30 degrees previews at
/// 10035x17341 (above a 16384 backend limit, the crash this tiling removes).
#[test]
fn characterization_rotated_preview_size() {
    let mut session = probe_session(probe_image([40, 20000]));
    assert!(session.set_rotation_degrees(30.0));
    assert_eq!(session.preview_base_image.size, [10035, 17341]);
    assert_eq!(pixels_hash(&session.preview_base_image), 8_362_823_871_918_556_289);
}

/// Recorded on the single-texture code: the preview / working overlay pixels after a stroke, at
/// rotation 0 and 30 degrees.
#[test]
fn characterization_brush_stroke_pixels() {
    let expected = [(0.0, [64, 300], 5_645_938_880_443_220_743, 5_645_938_880_443_220_743), (30.0, [206, 292], 11_918_703_003_486_781_605, 9_270_256_963_969_323_813)];
    for (rotation, size, preview_hash, working_hash) in expected {
        let mut session = probe_session(probe_image([64, 300]));
        session.set_rotation_degrees(rotation);
        probe_stroke(&mut session);
        assert_eq!(session.preview_overlay_image.size, size, "rotation {rotation}");
        assert_eq!(pixels_hash(&session.preview_overlay_image), preview_hash, "rotation {rotation}");
        assert_eq!(pixels_hash(&session.working_overlay_image), working_hash, "rotation {rotation}");
    }
}

/// Every preview overlay pixel a stroke segment changes lies inside the region queued for upload
/// (the partial re-upload never misses a changed pixel), at several rotations.
#[test]
fn stroke_dirty_region_covers_every_changed_preview_pixel() {
    for rotation in [0.0, 17.0, 30.0, 90.0, -135.0] {
        let mut session = probe_session(probe_image([64, 300]));
        session.set_rotation_degrees(rotation);
        session.brush.set_radius_px(6);
        let [w, h] = session.preview_base_image.size;
        let image_rect = Rect::from_min_size(Pos2::ZERO, egui::vec2(w as f32, h as f32));
        // Around the centre, which maps inside the source at every rotation.
        let (cx, cy) = (w as f32 * 0.5, h as f32 * 0.5);
        let points = [(cx - 9.0, cy - 20.0), (cx + 7.0, cy), (cx - 3.0, cy + 25.0)];
        let mut changed_any = false;
        for (x, y) in points {
            session.overlay_dirty = AdvRecOverlayDirty::Clean;
            let before = session.preview_overlay_image.clone();
            paint_adv_rec_brush_to(&mut session, Pos2::new(x, y), image_rect, false);
            let AdvRecOverlayDirty::Region(region) = session.overlay_dirty else {
                panic!("rotation {rotation}: a stroke queued {:?}", session.overlay_dirty);
            };
            let [max_x, max_y] = region.max_exclusive();
            assert!(max_x <= w && max_y <= h, "rotation {rotation}: region {region:?} outside {w}x{h}");
            for (index, (old, new)) in before.pixels.iter().zip(&session.preview_overlay_image.pixels).enumerate() {
                if old != new {
                    changed_any = true;
                    let (x, y) = (index % w, index / w);
                    assert!(x >= region.x && x < max_x && y >= region.y && y < max_y, "rotation {rotation}: pixel ({x}, {y}) changed outside {region:?}");
                }
            }
        }
        assert!(changed_any, "rotation {rotation}: the stroke painted nothing");
    }
}

/// One whole-or-partial upload of a frame: texture, patch position (`None` = whole), size.
type Upload = (egui::TextureId, Option<[usize; 2]>, [usize; 2]);

/// A frame's output whose texture deltas are discarded (no renderer applies them).
struct Frame(egui::FullOutput);

impl Drop for Frame {
    fn drop(&mut self) {
        self.0.textures_delta.clear();
    }
}

impl Frame {
    /// The frame's uploads, egui's font atlas excluded.
    fn uploads(&self) -> Vec<Upload> {
        let mut out: Vec<Upload> = self
            .0
            .textures_delta
            .set
            .iter()
            .filter(|(id, _)| **id != egui::TextureId::default())
            .flat_map(|(id, deltas)| deltas.iter().map(move |delta| (*id, delta.pos, delta.image.size())))
            .collect();
        out.sort_by_key(|(id, pos, _)| (*id, *pos));
        out
    }

    /// Texture ids of the frame's textured meshes, font atlas excluded.
    fn drawn_textures(&self) -> Vec<egui::TextureId> {
        self.0
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Mesh(mesh) if mesh.texture_id != egui::TextureId::default() => Some(mesh.texture_id),
                _ => None,
            })
            .collect()
    }
}

/// Draws the window contents of `session` for one frame, the backend limited to `max_side`.
fn draw_frame(ctx: &egui::Context, session: &mut AdvancedRecognitionSession, max_side: usize) -> Frame {
    let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(3000.0, 3000.0));
    let input = egui::RawInput { screen_rect: Some(screen), max_texture_side: Some(max_side), ..Default::default() };
    let labels = TranslationInputLabels::default();
    Frame(ctx.run_ui(input, |ui| {
        let mut close = false;
        draw_adv_rec_window_contents(ui, session, &mut close, None, &labels);
    }))
}

/// A 600x900 selection fits one 1024 texture, but rotated 45 degrees its preview is 1061x1061:
/// the tiled preview uploads only tiles within the backend limit (1024, the lowest a headless
/// context accepts; the owner's tests cover smaller limits) and draws them.
#[test]
fn rotated_preview_above_the_limit_uploads_tiles_within_it() {
    let ctx = egui::Context::default();
    let mut session = probe_session(probe_image([600, 900]));
    session.set_rotation_degrees(45.0);
    let [w, h] = session.preview_base_image.size;
    assert!(w > 1024 && h > 1024, "the probe must exceed the limit, got {w}x{h}");
    let frame = draw_frame(&ctx, &mut session, 1024);
    let uploads = frame.uploads();
    // Base and overlay: four whole tiles each.
    assert_eq!(uploads.len(), 8, "{uploads:?}");
    for (id, pos, size) in &uploads {
        assert!(pos.is_none(), "{id:?}: the first upload is whole");
        assert!(size[0] <= 1024 && size[1] <= 1024, "{id:?}: tile {size:?} above the limit");
    }
    let uploaded: Vec<egui::TextureId> = uploads.iter().map(|(id, _, _)| *id).collect();
    let drawn = frame.drawn_textures();
    assert!(!drawn.is_empty(), "the preview draws its visible tiles");
    assert!(drawn.iter().all(|id| uploaded.contains(id)), "only preview tiles are drawn: {drawn:?}");
    assert!(!session.base_tiles.is_failed() && !session.overlay_tiles.is_failed());
}

/// After the first upload, a brush stroke re-uploads only the changed pixels, in place
/// (`set_partial` into the resident tiles), never a whole tile; a frame without edits uploads
/// nothing; a rotation re-uploads everything.
#[test]
fn brush_stroke_reuploads_the_overlay_partially() {
    let ctx = egui::Context::default();
    let mut session = probe_session(probe_image([1500, 1100]));
    let first = draw_frame(&ctx, &mut session, 2048);
    let first_ids: Vec<egui::TextureId> = first.uploads().iter().map(|(id, _, _)| *id).collect();
    // 1500x1100 at 1024: four tiles for the base, four for the overlay.
    assert_eq!(first_ids.len(), 8);
    drop(first);
    assert!(draw_frame(&ctx, &mut session, 2048).uploads().is_empty(), "an unchanged preview uploads nothing");

    session.brush.set_radius_px(5);
    let image_rect = Rect::from_min_size(Pos2::ZERO, egui::vec2(1500.0, 1100.0));
    paint_adv_rec_brush_to(&mut session, Pos2::new(1022.0, 300.0), image_rect, false);
    let stroke = draw_frame(&ctx, &mut session, 2048);
    let uploads = stroke.uploads();
    // The dab straddles the x = 1024 tile border: one partial upload into each of the two tiles.
    assert_eq!(uploads.len(), 2, "{uploads:?}");
    for (id, pos, size) in &uploads {
        assert!(pos.is_some(), "{id:?}: a stroke patches in place");
        assert!(first_ids.contains(id), "{id:?}: the patch lands in a resident tile");
        assert!(size[0] <= 16 && size[1] <= 16, "{id:?}: patch {size:?} is larger than the dab footprint");
    }
    drop(stroke);

    session.set_rotation_degrees(10.0);
    let rotated = draw_frame(&ctx, &mut session, 2048).uploads();
    assert!(rotated.iter().all(|(_, pos, _)| pos.is_none()), "a rotation re-uploads whole tiles");
    assert!(rotated.len() >= 8, "{rotated:?}");
}

/// A refused overlay patch (here an overlay whose size no longer matches its tiles) is not a
/// panic: the overlay is latched failed by the owner (its tiles dropped), and the preview draws
/// and uploads nothing in that frame. The base keeps its resident tiles (the owner latches per
/// image), but is not drawn while the overlay is failed.
#[test]
fn refused_patch_stops_drawing_without_panic() {
    let ctx = egui::Context::default();
    let mut session = probe_session(probe_image([300, 200]));
    drop(draw_frame(&ctx, &mut session, 2048));
    session.preview_overlay_image = ColorImage::filled([10, 10], Color32::TRANSPARENT);
    session.overlay_dirty = AdvRecOverlayDirty::Region(PxRect::new(0, 0, 4, 4));
    let failed = draw_frame(&ctx, &mut session, 2048);
    assert!(session.overlay_tiles.is_failed());
    assert!(!session.base_tiles.is_failed());
    assert!(failed.drawn_textures().is_empty(), "nothing is drawn after a failure");
    assert!(failed.uploads().is_empty(), "nothing is uploaded after a failure");
    assert_eq!(session.base_tiles.size(), Some([300, 200]));
    assert_eq!(session.overlay_tiles.size(), None);
}
