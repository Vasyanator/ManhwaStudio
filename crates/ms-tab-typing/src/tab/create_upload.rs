/*
File: tab/create_upload.rs

Purpose:
Text/image overlay creation UI and GPU texture upload plumbing for the typing
tab. Covers the create rectangle, the inline text editor, dispatching the
create-overlay/create-raster render workers, transient status hints, runtime
overlay insertion into the doc, raster clip preparation (page mask and transformation-layer
outline), and the per-overlay texture upload/dirty-tracking helpers on `TypingTextOverlayLayer`
(the upload applies the same two clips; a layer with nothing left inside them shows empty; the
«Векторный» page-vector products are re-clipped with it, `upload_surface_vector_textures`).

Input: the create rectangle is the canvas-wide gesture `typing.create_rect` (default LMB drag
under the `typing.create_mode` modifier, Shift; or a finger long-press drag). The router claims
it at the press and the canvas raises its own capture area while it is armed, so no layer widget
under the pointer reacts; this file only follows the claim (`step_create_selection`): it starts
on a page, follows the pointer / finger, commits on release (a release of the modifier
mid-drag commits too) and drops on a cancel. A click or a finger tap outside the open create
editor commits it (`create_editor_commit_requested`): the click is egui's
`Response::clicked_elsewhere` of the editor area — widget semantics, any button, not a binding.

Status toasts: the create error / warning live `TEXT_EDITOR_STATUS_ERROR_SECONDS` of drawn time.
`expire_create_statuses` (start of every typing frame) arms and drops them, and the frame end
sleeps until the next deadline (`timed_status_repaint_delay`) instead of repainting continuously;
a toast raised by an off-draw poll starts its time on the next drawn frame.

Notes:
Extracted verbatim from `tab.rs`. Methods are `pub(super)` so `tab.rs` and sibling
submodules of `tab` can use them. `use super::*;` pulls in the parent module's
types and imports. Struct/enum definitions and the rest of the big
`impl TypingTextOverlayLayer` block remain in `tab.rs`; these methods reach the
private items that stay there as descendants of module `tab`.

The on-canvas editor's own-typeface font is obtained in TWO steps on purpose:
`request_editor_font` spawns the `FontProvider::resolve` (a provider cache miss is an
`fs::read`, which must never run on the GUI thread) and `poll_editor_font_request` —
driven once per frame from `draw_text_editor`, before its "no editor open" early
return — registers the arrived bytes with egui, which does need the GUI thread. The
field draws in the default UI font meanwhile.

The egui family those bytes are registered under is DERIVED from the resolved
content by `editor_font_family_name`; nothing here mints a name from a counter (see
that function for why a counter is a defect in this position).

The SIZE the field draws at is not the panel's size either: the panel names a size in
SOURCE pixels, the field lives in screen pixels, so the field scales it by its own
screen-per-source factor (`TypingCreateTextEditor::display_font_size_px`). Display only —
the render keeps taking the panel's unscaled size.

More contracts:
- Mesh DENSITY is an edit-mode property: a stored mesh of any valid density (`cols, rows >= 2`) is
  loaded, drawn, mask-clipped, flattened and exported at its stored density through the shared
  `MeshGrid` sampler. Only entering a TEXT overlay's own transform mode (`ensure_overlay_deform_mesh`)
  resamples it to the edit grid (`ms_models::layer_model::geometry::DEFORM_EDIT_GRID`, 13x13) via
  `normalize_deform_mesh_resolution`; a raster's perspective mode edits its stored corners at the stored
  density. Perspective, bend, frame, grid and brush tools all edit that one page-space mesh; none stores
  its own persistent parameters.
- Raster mask clip (`prepare_raster_mask_clips`, `mask_layer::clip_overlay_color_image_in_place`) clips
  straight into the raster's previous clipped `ColorImage` (reused while its size holds; a move only
  marks it `clip_stale`; no straight-RGBA round trip), because this path runs every frame a mask-clipped
  raster moves; the same pass applies a bound raster's transformation-layer outline clip and re-uploads.
- Overlay texture upload runs only on the GUI thread, within the per-frame count and byte budgets.
- `draw_text_editor` offers the field's text to `ui_fonts::ensure_covers` (rare scripts would otherwise
  render as tofu in the UI font chain).
- `editor_font_family_name(identity, content id, face)` is a pure hash of its key: a project reload
  rebuilds `StudioApp` inside the SAME `egui::Context`, and `Context::add_font` keeps the FIRST
  registration of a name without comparing bytes, so a counter would re-issue a name the context
  already holds foreign bytes for. `widgets::font_preview::combo_font_family_name` is the same pattern
  for the panel combos (a distinct prefix: the two content discriminants are different quantities).
*/

use super::*;
use ms_input::{Button, ClaimedGesture, GesturePhase, ReleasePolicy};

/// Deterministic egui family name for the on-canvas create editor's own-typeface font of
/// `(font_identity, content_id, face_index)`.
///
/// Depends ONLY on those three values — the very key the registration is memoized by — so the
/// same font always names the same family, and fonts differing in any of them get different
/// names up to a 64-bit hash collision (the bound `combo_font_family_name` accepts as well).
///
/// # Invariant
/// The name may NOT depend on any counter or handle that lives shorter than the `egui::Context`.
/// `Context::add_font` resolves a name collision in favour of the FIRST registrant and never
/// compares bytes (egui-0.35.0/src/context.rs:2066-2074), while a project reload (a structural
/// page-manager operation, «Перезагрузить проект») rebuilds the whole `StudioApp` — and with it
/// this layer — INSIDE THE SAME context (the main window, `src/shell/`). A per-instance sequence
/// number therefore re-issues a name the context already holds foreign bytes for, and the editor
/// silently draws the previous session's typeface.
///
/// # Why this is not `widgets::font_preview::combo_font_family_name`
/// The two namespaces must stay disjoint (hence the distinct prefix) because their CONTENT
/// discriminants are different quantities for the same font: here it is `FontContent::content_id`
/// (a `DefaultHasher` over the served bytes — `font_provider::font_content_id` in the
/// `ms-text-render` crate), while the combo uses `FontEntry::content_hash` (the first 8 bytes
/// of the file's SHA-256). Folding
/// both into one name would either give one font two names or — worse — let two different fonts
/// meet on one name.
#[must_use]
fn editor_font_family_name(font_identity: &str, content_id: u64, face_index: usize) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    font_identity.hash(&mut hasher);
    content_id.hash(&mut hasher);
    face_index.hash(&mut hasher);
    format!("typing-editor-font-{:016x}", hasher.finish())
}

/// One frame of the create rectangle in `slot` from this frame's claim of `typing.create_rect` on
/// the canvas (`claim`; `None` when the canvas has no such claim). A claim that starts off every
/// page (`on_page(origin)` is `false`) starts nothing, like the old Shift+drag refusal; a running
/// selection follows `current`; `Finished(Commit)` (button / finger released, or the create
/// modifier released mid-drag) returns the finished selection to commit; `Finished(Cancel)` (second
/// finger, focus loss) and a vanished claim drop it.
fn step_create_selection(
    slot: &mut Option<TypingCreateSelection>,
    claim: Option<&ClaimedGesture>,
    on_page: impl Fn(Pos2) -> bool,
) -> Option<TypingCreateSelection> {
    let Some(claim) = claim else {
        *slot = None;
        return None;
    };
    match claim.phase {
        GesturePhase::Started => {
            *slot = on_page(claim.origin).then_some(TypingCreateSelection { start: claim.origin, current: claim.current });
            None
        }
        GesturePhase::Active => {
            if let Some(selection) = slot.as_mut() {
                selection.current = claim.current;
            }
            None
        }
        GesturePhase::Finished(ReleasePolicy::Commit) => slot.take().map(|mut selection| {
            selection.current = claim.current;
            selection
        }),
        GesturePhase::Finished(ReleasePolicy::Cancel) => {
            *slot = None;
            None
        }
    }
}

/// Whether the open create editor commits this frame: a primary click (`clicked_outside`, already
/// tested against the editor) or a finger tap (`tap`, `CanvasView::touch_tap`) outside
/// `editor_rect`. The tap stands in for the click a claimed finger never produces; a tap inside
/// the editor is not reachable anyway (the editor is an `Area`, the router never claims under it),
/// and is rejected here too.
fn create_editor_commit_requested(clicked_outside: bool, tap: Option<Pos2>, editor_rect: Rect) -> bool {
    clicked_outside || tap.is_some_and(|pos| !editor_rect.contains(pos))
}

/// Hide deadline of a timed status whose display time has not started yet: it was raised while
/// the tab was not drawn, and [`expire_timed_status`] arms it on the first drawn frame.
const STATUS_DEADLINE_UNARMED: f64 = f64::INFINITY;

/// One frame of a timed status `(message, hide_at)` at frame time `now_s`: an unarmed deadline
/// ([`STATUS_DEADLINE_UNARMED`], or any other non-finite value) becomes `now_s + ttl_s`, and a status whose deadline has passed
/// is dropped.
fn expire_timed_status(slot: &mut Option<(String, f64)>, now_s: f64, ttl_s: f64) {
    if let Some((_, hide_at)) = slot.as_mut()
        && !hide_at.is_finite()
    {
        *hide_at = now_s + ttl_s;
    }
    if slot.as_ref().is_some_and(|(_, hide_at)| now_s >= *hide_at) {
        *slot = None;
    }
}

/// How long the GUI may sleep before the earliest of `hide_at_s` (timed-status deadlines, in
/// egui input time) needs a frame to take its status down; `None` when no status is shown.
///
/// An UNARMED deadline ([`STATUS_DEADLINE_UNARMED`]: raised off-draw after this frame's
/// expiry pass, yet possibly already painted) and a deadline already reached both yield a zero
/// delay: the next frame's expiry pass arms or drops them, so neither repeats.
#[must_use]
pub(super) fn timed_status_repaint_delay(now_s: f64, hide_at_s: impl IntoIterator<Item = f64>) -> Option<std::time::Duration> {
    let mut earliest: Option<f64> = None;
    for hide_at in hide_at_s {
        if !hide_at.is_finite() {
            return Some(std::time::Duration::ZERO);
        }
        earliest = Some(earliest.map_or(hide_at, |earliest| earliest.min(hide_at)));
    }
    std::time::Duration::try_from_secs_f64((earliest? - now_s).max(0.0)).ok()
}

impl TypingCreateTextEditor {
    /// Font size the FIELD is drawn at: the panel's size scaled to this editor's view of the
    /// page, so the glyphs being typed are already the size the render will put in this box.
    ///
    /// `font_size_px` is in SOURCE pixels — the unit the renderer works in — while the field is
    /// laid out in screen pixels, so drawing it unscaled makes the text change size the moment
    /// the render replaces it. `scene_rect.width() / width_px` is this editor's
    /// screen-pixels-per-source-pixel: the canvas zoom, but taken from the very two numbers the
    /// box and the render width were built from, so it cannot disagree with either — it stays
    /// right even for a page whose clean overlay is not the size the page is drawn at, where the
    /// raw canvas zoom would be off.
    ///
    /// The factor is FROZEN with the box. `scene_rect` is captured once when the editor opens and
    /// does not follow a later pan or zoom, so a live factor would grow the text inside a box that
    /// stayed put.
    ///
    /// Display only: nothing here reaches the renderer, which keeps taking the panel's unscaled
    /// `font_size_px`.
    fn display_font_size_px(&self) -> f32 {
        // `width_px` is an image width and at least 1 (`selection_width_in_source_px`), so it is
        // far inside f32's exactly-representable integer range and the division stays finite.
        let screen_px_per_source_px = self.scene_rect.width() / self.width_px as f32;
        // `f32::max` also returns the bound for a NaN input, so degenerate geometry can never
        // hand egui a zero or NaN font size to lay a row out with.
        (self.font_size_px * screen_px_per_source_px).max(MIN_EDITOR_DISPLAY_FONT_SIZE_PX)
    }
}

impl TypingTextOverlayLayer {
    /// Draws the create UI of this frame: the create rectangle (`input`'s claim of
    /// `typing.create_rect`), the inline editor, the in-flight hint and the status toasts. A finger
    /// moving a layer arrives on the separate region-drag channel (`touch_layers.rs`), never here.
    pub(super) fn draw_create_overlay_ui(
        &mut self,
        ctx: &egui::Context,
        canvas_rect: Rect,
        canvas: &CanvasView,
        project: &ProjectData,
        top_panel: &TypingTopPanelState,
        input: &InputFrame,
    ) {
        // The status toasts expire in `expire_create_statuses`, run at the start of every typing
        // frame: this method is skipped while the mask panel or the layout editor is up.
        self.drive_create_selection(ctx, canvas, project, top_panel, input);
        self.draw_active_create_selection(ctx);
        self.draw_text_editor(ctx, project, top_panel, canvas.touch_tap());
        self.draw_render_inflight_hint(ctx);
        self.draw_status_error(ctx, canvas_rect);
        self.draw_status_warning(ctx, canvas_rect);
    }

    /// Whether a new create selection may start now (nothing loading, no editor open and no
    /// create / raster job in flight) — published as the `typing.create_available` context, which
    /// `typing.create_rect` requires, so neither the mouse nor a finger arms it otherwise.
    pub(super) fn touch_create_selection_available(&self) -> bool {
        self.loading_rx.is_none()
            && self.create_editor.is_none()
            && self.create_render_state.is_none()
            && self.create_raster_state.is_none()
            && self.raster_effects_state.is_none()
    }

    /// Follows this frame's claim of `typing.create_rect` on the canvas (mouse or finger, see
    /// `step_create_selection`) and commits a finished rectangle through `finish_create_selection`.
    fn drive_create_selection(
        &mut self,
        ctx: &egui::Context,
        canvas: &CanvasView,
        project: &ProjectData,
        top_panel: &TypingTopPanelState,
        input: &InputFrame,
    ) {
        let claim = input.claimed(canvas.view_id()).filter(|claim| claim.action == input::CREATE_RECT);
        if claim.is_some_and(|claim| claim.phase == GesturePhase::Started) {
            ms_log::trace_log!(
                cat::INPUT,
                "typing create_rect claim touch={}",
                claim.is_some_and(|claim| matches!(claim.button, Button::Touch(_)))
            );
        }
        if let Some(finished) = step_create_selection(&mut self.create_selection, claim, |origin| contains_any_page(canvas, project, origin)) {
            self.finish_create_selection(ctx, canvas, project, top_panel, finished);
        }
    }

    /// Commits a finished create drag (mouse release, modifier release or finger lift): a rect of
    /// at least `TEXT_CREATE_SELECTION_MIN_SIDE_PX` per side opens the on-canvas text editor.
    fn finish_create_selection(
        &mut self,
        ctx: &egui::Context,
        canvas: &CanvasView,
        project: &ProjectData,
        top_panel: &TypingTopPanelState,
        selection: TypingCreateSelection,
    ) {
        let rect = selection.rect();
        if rect.width() >= TEXT_CREATE_SELECTION_MIN_SIDE_PX
            && rect.height() >= TEXT_CREATE_SELECTION_MIN_SIDE_PX
        {
            self.open_text_editor_for_selection(ctx, canvas, project, top_panel, rect);
        }
    }

    pub(super) fn draw_active_create_selection(&self, ctx: &egui::Context) {
        let Some(selection) = self.create_selection else {
            return;
        };
        let rect = selection.rect();
        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::new("typing_text_shift_selection_painter"),
        ));
        painter.rect_filled(rect, 0.0, Color32::from_rgba_unmultiplied(245, 210, 60, 52));
        painter.rect_stroke(
            rect,
            0.0,
            Stroke::new(2.0, Color32::from_rgb(245, 210, 60)),
            egui::StrokeKind::Outside,
        );
    }

    pub(super) fn open_text_editor_for_selection(
        &mut self,
        ctx: &egui::Context,
        canvas: &CanvasView,
        project: &ProjectData,
        top_panel: &TypingTopPanelState,
        scene_selection_rect: Rect,
    ) {
        let Some((page_idx, page_rect, scene_rect)) =
            resolve_selection_to_page(canvas, project, scene_selection_rect)
        else {
            self.set_create_error(ctx, t!("typing.create.selection_must_cross_page_error"));
            return;
        };

        let width_px = selection_width_in_source_px(canvas, page_idx, page_rect, scene_rect);
        if width_px == 0 {
            self.set_create_error(ctx, t!("typing.create.selection_width_error"));
            return;
        }

        let center_page_px = selection_center_page_px(page_rect, scene_rect, canvas.zoom());
        let seed_text =
            pick_bubble_text_for_selection(&project.bubbles, page_idx, scene_rect, page_rect)
                .unwrap_or_default();

        let mut font_size_px = 24.0;
        if let Some(spec) = top_panel.create_editor_font_spec() {
            font_size_px = spec.ui_font_size_px.clamp(8.0, 128.0);
            self.request_editor_font(&spec, top_panel.font_provider());
        }

        self.create_editor = Some(TypingCreateTextEditor {
            page_idx,
            scene_rect,
            center_page_px,
            width_px,
            text: seed_text,
            // Filled in by `poll_editor_font_request` as soon as the background resolve
            // lands; until then the field draws in the default UI font.
            font_family: None,
            font_size_px,
            needs_focus: true,
            window_focused_last_frame: ctx.input(|input| input.viewport().focused.unwrap_or(true)),
        });
        self.create_status_error = None;
    }

    /// Starts a BACKGROUND resolve of the font the on-canvas create editor should draw in.
    ///
    /// The bytes come from `fonts` — the panel's `FontProvider`, i.e. the SAME resolution
    /// the renderer performs for that identity — so the editor cannot preview a different
    /// file than the one the render will use, and nothing about it is keyed by a path.
    /// A provider cache MISS reads the font file, which is why this never happens inline:
    /// the GUI thread must not do file I/O (`CLAUDE.md` §5). The editor draws in the
    /// default UI font until [`Self::poll_editor_font_request`] picks the result up; a
    /// previous in-flight request is dropped, so the newest selection wins.
    pub(super) fn request_editor_font(
        &mut self,
        spec: &TypingEditorFontSpec,
        fonts: Arc<dyn FontProvider>,
    ) {
        let font_identity = spec.font_identity.clone();
        let face_index = spec.face_index;
        let (tx, rx) = mpsc::channel::<Option<FontContent>>();
        let worker_identity = font_identity.clone();
        let spawn_result = thread::Builder::new()
            .name("typing-editor-font-resolve".to_string())
            .spawn(move || {
                // A failed send just means the editor was closed or superseded before the
                // bytes arrived; the provider keeps them cached either way.
                let _ = tx.send(fonts.resolve(&worker_identity));
            });
        match spawn_result {
            Ok(_handle) => {
                self.editor_font_request = Some(TypingEditorFontRequest {
                    font_identity,
                    face_index,
                    rx,
                });
            }
            Err(err) => {
                // The editor still works — it simply shows the default UI font — but the
                // reason must be diagnosable rather than silent.
                self.editor_font_request = None;
                ms_log::runtime_log::log_error(format!(
                    "typing: failed to spawn the on-canvas editor font resolver; the text \
                     field falls back to the interface font. Font: {} Error: {err}",
                    spec.font_identity
                ));
            }
        }
    }

    /// Picks up a finished [`Self::request_editor_font`] without blocking and registers the
    /// bytes with egui (which must happen on the GUI thread, where the `Context` lives).
    ///
    /// The family the bytes go under is `editor_font_family_name(identity, content id, face
    /// index)` — the SAME key the registration is memoized by, and a pure function of it, so a
    /// layer rebuilt by a project reload inside the same `egui::Context` re-derives the name
    /// instead of re-issuing a stale one (see that function's invariant). The content id is
    /// what the provider reported for the bytes it actually served, so a font file replaced
    /// under the same PostScript name gets its own family instead of being drawn forever from
    /// the snapshot egui already holds.
    ///
    /// The bytes are handed to egui at most once per key and per app instance; a repeat under an
    /// existing name is a no-op in egui anyway. An identity that did not resolve leaves the
    /// editor on the default UI font. Call once per frame, including on frames with no open
    /// editor, so a late result is not stranded in the channel.
    pub(super) fn poll_editor_font_request(&mut self, ctx: &egui::Context) {
        let Some(request) = self.editor_font_request.as_ref() else {
            return;
        };
        let content = match request.rx.try_recv() {
            Ok(content) => content,
            Err(TryRecvError::Empty) => {
                // The result arrives on a worker thread, which schedules no frame of its
                // own: without this the editor would keep the fallback font until the user
                // happened to move the mouse or type.
                ctx.request_repaint();
                return;
            }
            Err(TryRecvError::Disconnected) => {
                self.editor_font_request = None;
                return;
            }
        };
        let Some(request) = self.editor_font_request.take() else {
            return;
        };
        let Some(content) = content else {
            return;
        };

        let cache_key = (
            request.font_identity,
            content.content_id,
            request.face_index,
        );
        // Derived from the key, never minted: the name has to survive this layer's lifetime,
        // which the egui `Context` outlives (`editor_font_family_name`).
        let font_name = editor_font_family_name(&cache_key.0, cache_key.1, cache_key.2);
        if self.editor_font_cache.insert(cache_key) {
            // First time THIS instance hands these bytes over. egui owns the bytes it renders
            // from, so the shared buffer is copied once per registration (never per frame).
            // A repeat after a reload would be harmless — `add_font` keeps the existing
            // registration and one key always stands for one set of bytes — the memo only
            // spares the copy.
            let font_bytes = content.data.as_ref().as_ref().to_vec();
            let mut font_data = egui::FontData::from_owned(font_bytes);
            font_data.index = u32::try_from(request.face_index).unwrap_or(0);
            ctx.add_font(egui::epaint::text::FontInsert::new(
                font_name.as_str(),
                font_data,
                vec![egui::epaint::text::InsertFontFamily {
                    family: egui::FontFamily::Name(font_name.clone().into()),
                    priority: egui::epaint::text::FontPriority::Highest,
                }],
            ));
        }
        if let Some(editor) = self.create_editor.as_mut() {
            editor.font_family = Some(egui::FontFamily::Name(font_name.into()));
        }
    }

    /// Draws the open on-canvas create editor and commits it (starts its render) on a primary
    /// click or a finger tap (`touch_tap`, this frame's `CanvasView::touch_tap`) outside it.
    pub(super) fn draw_text_editor(
        &mut self,
        ctx: &egui::Context,
        project: &ProjectData,
        top_panel: &TypingTopPanelState,
        touch_tap: Option<Pos2>,
    ) {
        // Runs before the early return: the resolve must be able to finish (and its family
        // to be cached) even on a frame where the editor has already been closed.
        self.poll_editor_font_request(ctx);
        if self.create_editor.is_none() {
            return;
        }

        let (editor_rect, clicked_outside) = {
            let editor = self.create_editor.as_mut().expect("checked above");
            let desired_rect = Rect::from_min_size(
                editor.scene_rect.min,
                egui::vec2(
                    editor.scene_rect.width().max(TEXT_EDITOR_MIN_WIDTH_PX),
                    editor.scene_rect.height().max(TEXT_EDITOR_MIN_HEIGHT_PX),
                ),
            );
            let text_edit_id = Id::new((
                "typing_text_editor_input",
                editor.page_idx,
                editor.scene_rect.min.x.to_bits(),
                editor.scene_rect.min.y.to_bits(),
            ));
            let area_response = egui::Area::new(Id::new((
                "typing_text_editor_area",
                editor.page_idx,
                editor.scene_rect.min.x.to_bits(),
                editor.scene_rect.min.y.to_bits(),
            )))
            .order(egui::Order::Foreground)
            .fixed_pos(desired_rect.min)
            .show(ctx, |ui| {
                ui.set_min_size(desired_rect.size());
                ui.set_max_size(desired_rect.size());
                egui::Frame::popup(ui.style())
                    .stroke(Stroke::new(1.0, Color32::from_rgb(235, 200, 85)))
                    .show(ui, |ui| {
                        ui.set_min_size(desired_rect.size());
                        let family = editor
                            .font_family
                            .clone()
                            .filter(|family| is_font_family_bound(ctx, family))
                            .unwrap_or(egui::FontFamily::Proportional);
                        // Read before the field takes `editor.text` mutably.
                        let font_size_px = editor.display_font_size_px();
                        // The overlay-creation field is where a rare script normally
                        // enters the app, and when the selected font is not (yet) bound
                        // it is drawn with `Proportional`, which carries only the `core`
                        // chain. Arm the extended tier from the assembled buffer so the
                        // field does not show tofu for text the page renders correctly.
                        // Cheap and idempotent — see `ui_fonts::ensure_covers`.
                        ms_widgets::ui_fonts::ensure_covers(ctx, &editor.text);
                        let edit = egui::TextEdit::multiline(&mut editor.text)
                            .id(text_edit_id)
                            .font(egui::FontId::new(font_size_px, family))
                            .desired_width(f32::INFINITY)
                            .desired_rows(1)
                            .lock_focus(true)
                            .frame(egui::Frame::NONE);
                        let output = edit.show(ui);
                        let viewport_focused =
                            ctx.input(|input| input.viewport().focused.unwrap_or(true));
                        let clicked_inside_editor = ctx.input(|input| {
                            input.pointer.primary_clicked()
                                && input
                                    .pointer
                                    .interact_pos()
                                    .is_some_and(|pos| desired_rect.contains(pos))
                        });
                        if editor.needs_focus
                            || (viewport_focused && !editor.window_focused_last_frame)
                            || (clicked_inside_editor && !output.response.has_focus())
                        {
                            output.response.request_focus();
                            editor.needs_focus = false;
                            // The field was laid out unfocused this frame; nothing else schedules
                            // the frame that shows the caret (and starts its blink frames).
                            ctx.request_repaint();
                        }
                        editor.window_focused_last_frame = viewport_focused;
                    });
            });
            (area_response.response.rect, area_response.response.clicked_elsewhere())
        };

        // Widget semantics, not a binding: a click anywhere outside the editor area commits it.
        if create_editor_commit_requested(clicked_outside, touch_tap, editor_rect)
            && let Some(finished_editor) = self.create_editor.take()
        {
            self.start_create_overlay_render(ctx, project, top_panel, finished_editor);
        }
    }

    pub(super) fn start_create_overlay_render(
        &mut self,
        ctx: &egui::Context,
        project: &ProjectData,
        top_panel: &TypingTopPanelState,
        editor: TypingCreateTextEditor,
    ) {
        if editor.text.trim().is_empty() {
            self.create_status_error = None;
            return;
        }

        let (render_params, render_data_json) =
            match top_panel.build_create_text_render_bundle(editor.text.clone(), editor.width_px) {
                Ok(bundle) => bundle,
                Err(err) => {
                    self.set_create_error(ctx, err);
                    return;
                }
            };

        let request = TypingCreateOverlayRequest {
            text_images_dir: project.paths.unsaved_layers_dir.clone(),
            page_idx: editor.page_idx,
            center_page_px: editor.center_page_px,
            render_params,
            render_data_json,
            font_provider: Arc::clone(&self.font_provider),
        };
        ms_log::trace_log!(
            cat::SYNC,
            "create_overlay_render dispatch page={} center=({:.1},{:.1}) width_px={}",
            editor.page_idx,
            editor.center_page_px[0],
            editor.center_page_px[1],
            editor.width_px
        );
        let (tx, rx) = mpsc::channel::<Result<TypingOverlayDecoded, String>>();
        thread::spawn(move || {
            let result = render_and_store_created_overlay(request);
            // A closed channel means the tab was dropped (tab reset / app closing) while this ran;
            // a failure would then reach nobody, so it is logged here instead of being lost.
            if let Err(std::sync::mpsc::SendError(Err(err))) = tx.send(result) {
                ms_log::runtime_log::log_warn(format!("typing: created text layer render/store failed after its tab was dropped: {err}"));
            }
        });
        self.create_render_state = Some(TypingCreateRenderState {
            rx,
            scene_rect: Some(editor.scene_rect),
        });
        self.create_status_error = None;
    }

    pub(super) fn request_create_image_overlay(
        &mut self,
        ctx: &egui::Context,
        project: &ProjectData,
        page_idx: usize,
        center_page_px: [f32; 2],
        request: TypingCreateImageRequest,
    ) {
        if self.loading_rx.is_some()
            || self.create_render_state.is_some()
            || self.create_raster_state.is_some()
            || self.raster_effects_state.is_some()
            || self.create_raster_state.is_some()
        {
            self.set_create_error(ctx, t!("typing.create.wait_current_operation_error"));
            return;
        }
        if project.pages.is_empty() {
            self.set_create_error(ctx, t!("typing.create.no_pages_error"));
            return;
        }
        let target_page_idx = page_idx.min(project.pages.len().saturating_sub(1));
        let source = match request {
            TypingCreateImageRequest::FromClipboard => TypingCreateImageSource::Clipboard,
            TypingCreateImageRequest::FromFile(path) => TypingCreateImageSource::File(path),
        };
        // External images become RASTER layers (in layers.json), not text/image overlays, so they are
        // first-class in both the typing and PS editor tabs. DOC-FIRST: the worker only decodes; the
        // poll (`poll_create_raster_jobs`) adds the node to the shared doc and ENQUEUES the page save,
        // whose text half writes the doc's CURRENT text in the same manifest transaction — so a page
        // whose last text was deleted this session stays deleted (the anti-resurrection guarantee the
        // former synchronous pre-flush of the page text provided). Only without a shared doc does the
        // worker persist the raster itself (`persist::add_page_raster`).
        let disk_target = if self.layer_doc.is_some() && self.layers_primary_dir.is_some() {
            None
        } else {
            Some(TypingCreateRasterDiskTarget {
                layers_dir: project.paths.unsaved_layers_dir.clone(),
                fallback_dir: Some(project.paths.layers_dir.clone()),
            })
        };
        let create_request = TypingCreateRasterRequest {
            disk_target,
            page_idx: target_page_idx,
            center_page_px,
            source,
        };
        let (tx, rx) = mpsc::channel::<Result<TypingCreatedRaster, String>>();
        thread::spawn(move || {
            // A closed channel means the tab was dropped (tab reset / app closing) while this ran;
            // a failure would then reach nobody, so it is logged here instead of being lost.
            if let Err(std::sync::mpsc::SendError(Err(err))) = tx.send(render_and_store_created_raster(create_request)) {
                ms_log::runtime_log::log_warn(format!("typing: created raster layer render/store failed after its tab was dropped: {err}"));
            }
        });
        self.create_raster_state = Some(TypingCreateRasterState { rx });
        self.create_status_error = None;
    }

    pub(super) fn draw_render_inflight_hint(&self, ctx: &egui::Context) {
        let Some(state) = self.create_render_state.as_ref() else {
            return;
        };
        let Some(scene_rect) = state.scene_rect else {
            return;
        };
        let hint_pos = scene_rect.center() - egui::vec2(76.0, 18.0);
        egui::Area::new("typing_text_editor_render_hint".into())
            .order(egui::Order::Foreground)
            .fixed_pos(hint_pos)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(t!("typing.create.rendering_text_hint"));
                    });
                });
            });
    }

    pub(super) fn draw_status_error(&self, ctx: &egui::Context, canvas_rect: Rect) {
        let Some((message, _)) = self.create_status_error.as_ref() else {
            return;
        };
        egui::Area::new("typing_text_editor_error".into())
            .order(egui::Order::Foreground)
            .fixed_pos(canvas_rect.center_top() + egui::vec2(-220.0, 16.0))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style())
                    .stroke(Stroke::new(1.0, ms_theme::status::ERROR))
                    .show(ui, |ui| {
                        ui.colored_label(ms_theme::status::ERROR, message);
                    });
            });
    }

    pub(super) fn draw_status_warning(&self, ctx: &egui::Context, canvas_rect: Rect) {
        let Some((message, _)) = self.create_status_warning.as_ref() else {
            return;
        };
        egui::Area::new("typing_text_editor_warning".into())
            .order(egui::Order::Foreground)
            .fixed_pos(canvas_rect.center_top() + egui::vec2(-220.0, 52.0))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style())
                    .stroke(Stroke::new(1.0, ms_theme::status::WARNING))
                    .show(ui, |ui| {
                        ui.colored_label(ms_theme::status::WARNING, message);
                    });
            });
    }

    /// Shows `message` as the create error toast for `TEXT_EDITOR_STATUS_ERROR_SECONDS` of DRAWN
    /// time: raised off-draw (`polling_off_draw`, the background poll of an inactive tab), its timer
    /// starts on the first typing frame instead, so the user still gets to see it.
    pub(super) fn set_create_error(&mut self, ctx: &egui::Context, message: impl Into<String>) {
        let hide_at = self.new_create_status_deadline(ctx);
        self.create_status_error = Some((message.into(), hide_at));
    }

    /// The warning twin of [`Self::set_create_error`] (same display time and off-draw rule).
    pub(super) fn set_create_warning(&mut self, ctx: &egui::Context, message: impl Into<String>) {
        let hide_at = self.new_create_status_deadline(ctx);
        self.create_status_warning = Some((message.into(), hide_at));
    }

    /// Hide deadline of a create status raised now: `now + TEXT_EDITOR_STATUS_ERROR_SECONDS`, or
    /// [`STATUS_DEADLINE_UNARMED`] while the tab is polled off-draw.
    fn new_create_status_deadline(&self, ctx: &egui::Context) -> f64 {
        if self.polling_off_draw {
            STATUS_DEADLINE_UNARMED
        } else {
            ctx.input(|i| i.time) + TEXT_EDITOR_STATUS_ERROR_SECONDS
        }
    }

    /// Arms and expires the create status toasts at frame time `now_s` (`expire_timed_status`).
    /// Run once at the START of every typing frame, before anything draws them, so an expired
    /// toast is never painted and the delay `create_status_repaint_delay` reports afterwards is
    /// always in the future (a zero delay with no expiry would re-wake the GUI forever).
    pub(super) fn expire_create_statuses(&mut self, now_s: f64) {
        expire_timed_status(&mut self.create_status_error, now_s, TEXT_EDITOR_STATUS_ERROR_SECONDS);
        expire_timed_status(&mut self.create_status_warning, now_s, TEXT_EDITOR_STATUS_ERROR_SECONDS);
    }

    /// Hide deadlines of the shown create status toasts, for `timed_status_repaint_delay`.
    pub(super) fn create_status_deadlines(&self) -> impl Iterator<Item = f64> + '_ {
        [self.create_status_error.as_ref(), self.create_status_warning.as_ref()]
            .into_iter()
            .flatten()
            .map(|(_, hide_at)| *hide_at)
    }

    pub(super) fn insert_runtime_overlay(&mut self, decoded: TypingOverlayDecoded) {
        let idx = self.overlays.len();
        // Build the doc Text node for a TEXT overlay (the doc is the source of truth, so it joins the
        // unified Z stack and re-projects like the rest). Image overlays remain local-only → no node.
        //
        // CRITICAL ordering: build the node here, but ADD it to the doc only AFTER the runtime is pushed
        // into `self.overlays` (below). `route_to_doc` reprojects via `sync_from_doc`, whose CREATE/None
        // branch MATERIALIZES a runtime for any doc Text node that has no matching local runtime yet. If
        // we added the node before pushing the runtime, that branch would create a SECOND runtime for the
        // same uid — a duplicate text layer (one doc-backed, one orphaned). The duplicate is invisible at
        // create time (both render the same image, perfectly overlapping) but becomes visible on the
        // first advanced-form apply: `sync_from_doc` reconciles only the FIRST uid match, leaving the
        // other stuck on the pre-form render.
        let pending_text_node = if decoded.kind == TypingOverlayKind::Text
            && decoded.size_px[0] > 0
            && decoded.size_px[1] > 0
            && decoded.rgba.len() == decoded.size_px[0] * decoded.size_px[1] * 4
        {
            use ms_models::layer_model::layer_doc::{LayerNode, NodeBody, NodeKind};
            let page_idx = decoded.page_idx;
            let uid = decoded.uid.clone();
            let name = decoded
                .render_data_json
                .as_ref()
                .and_then(|v| v.get("text"))
                .and_then(Value::as_str)
                .map(|s| s.chars().take(40).collect::<String>())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| t!("typing.layers.text_row_label").to_string());
            let transform = ms_models::layer_model::manifest::TransformRec {
                cx: decoded.center_page_px[0],
                cy: decoded.center_page_px[1],
                rotation: decoded.angle_deg.to_radians(),
                scale: decoded.user_scale,
            };
            let deform = decoded.deform_mesh.as_ref().map(|m| {
                ms_models::layer_model::manifest::DeformRec {
                    cols: m.cols,
                    rows: m.rows,
                    points_px: m.points_px.clone(),
                }
            });
            let image =
                ColorImage::from_rgba_unmultiplied(decoded.size_px, decoded.rgba.as_slice());
            let render_data = decoded.render_data_json.clone().unwrap_or(Value::Null);
            let node = LayerNode {
                uid: uid.clone(),
                name,
                kind: NodeKind::Text,
                z: 0, // set on top by add_node
                visible: true,
                opacity: 1.0,
                group_uid: None,
                // The typing tab's «Группа текста N» axis — carried so the doc flush persists it.
                text_layer_idx: u32::try_from(decoded.layer_idx).ok(),
                // PS pin meta: the text writer always emits text pinned-with-explicit-Z, and the PS
                // editor reads its pin state from this node — an unpinned text would render there as
                // a TextGroup member drawn on top. So a new text is pinned, never group-owned.
                text_pinned: true,
                text_pinned_by_group: false,
                transform,
                deform,
                generation: 0,
                // A freshly rendered overlay: mark dirty so the doc flush writes its rendered PNG.
                pixels_dirty: true,
                // A new layer is unbound; binding happens at its placement (`set_layer_placement`).
                surface_binding: None,
                body: NodeBody::Text {
                    render_data,
                    image,
                    is_image: matches!(decoded.kind, TypingOverlayKind::Image),
                    payload_uid: uid,
                    // Carry the overlay's mask-clip flag so the v3 inline payload persists it.
                    mask_clip: Some(decoded.mask_clip_enabled),
                    // The centers measured for THESE pixels. The `route_to_doc` below re-projects
                    // this node onto the runtime pushed after it, so the doc must already carry them
                    // or the projection would hand the runtime empty centers.
                    extra_centers: decoded.extra.clone(),
                    // A freshly created overlay has no guide frame yet; the assist creates one lazily
                    // on the canvas and the placement sync pushes it here.
                    centering_frame: None,
                },
            };
            Some((page_idx, node))
        } else {
            None
        };
        self.overlays.push(TypingOverlayRuntime {
            uid: decoded.uid,
            kind: decoded.kind,
            page_idx: decoded.page_idx,
            center_page_px: decoded.center_page_px,
            mask_clip_enabled: decoded.mask_clip_enabled,
            layer_idx: decoded.layer_idx,
            // A new text is ungrouped and visible; `route_to_doc` below re-projects the node's values.
            group_uid: None,
            visible: true,
            user_scale: decoded.user_scale,
            angle_deg: decoded.angle_deg,
            deform_mesh: decoded.deform_mesh,
            // A new text is unbound; it binds at its first placement on a transformation layer.
            surface_binding: None,
            file_name: decoded.file_name,
            original_file_name: decoded.original_file_name,
            render_data_json: decoded.render_data_json,
            size_px: decoded.size_px,
            source_rgba: decoded.rgba,
            // Carry the freshly-created overlay's mean/median centers for the centering-assist
            // marker/binding (all-`None` unless assist requested them).
            extra: decoded.extra,
            centering_frame: None,
            texture: None,
            display_texture_stale: true,
            last_texture_used_frame: 0,
        });
        // Now that the runtime is in `self.overlays`, add the doc node. `route_to_doc`'s reproject finds
        // the runtime by uid and RECONCILES it (no duplicate materialized). See the ordering note above.
        if let Some((page_idx, node)) = pending_text_node {
            self.route_to_doc(page_idx, move |doc| {
                doc.add_node(page_idx, node);
            });
        }
        self.queue_overlay_texture_upload(idx);
        self.selected_overlay_idx = Some(idx);
        self.transform_mode_overlay_idx = None;
        self.drag_state = None;
    }

    /// Computes the clipped DISPLAY image of every raster with a clip — the page mask (mask clip on)
    /// and / or the outline of its transformation layer (warp-enabled binding) — whose clipped image
    /// is not yet cached, and drops its GPU texture so `draw_one_raster_layer` re-uploads the clipped
    /// version. Runs before the overlay upload (which already has the mask layer). Mirrors the overlay
    /// clip path (`clip_overlay_rgba_if_needed` with the layer's deform mesh as page-relative UV; an
    /// affine raster uses an identity quad mesh derived from its transform). A raster with nothing
    /// left inside its clips shows EMPTY.
    pub(super) fn prepare_raster_mask_clips(&mut self, mask_layer: &TypingMaskLayer) {
        let pages: Vec<usize> = self.raster_layers_by_page.keys().copied().collect();
        for page_idx in pages {
            // The outline coverage of each raster's transformation layer (cached per outline).
            let bindings: Vec<Option<ms_models::layer_model::manifest::SurfaceBindingRec>> = self
                .raster_layers_by_page
                .get(&page_idx)
                .map(|layers| layers.iter().map(|layer| layer.surface_binding.clone().filter(|_| layer.clipped_image.is_none() || layer.clip_stale)).collect())
                .unwrap_or_default();
            let coverages: Vec<_> = bindings.iter().map(|binding| self.surface_coverage_for(page_idx, binding.as_ref())).collect();
            let Some(layers) = self.raster_layers_by_page.get_mut(&page_idx) else {
                continue;
            };
            // A page without a painted mask clips nothing (scanned once per page, and only when a
            // raster asks for the mask clip).
            let mask_page_size = layers
                .iter()
                .any(|layer| layer.mask_clip_enabled)
                .then(|| mask_layer.page_mask_size(page_idx).filter(|_| mask_layer.page_mask_active(page_idx)))
                .flatten();
            for (layer, coverage) in layers.iter_mut().zip(coverages) {
                let mask_clip = layer.mask_clip_enabled && mask_page_size.is_some();
                let surface_clip = transform_layer::warp_active(layer.surface_binding.as_ref());
                if !mask_clip && !surface_clip {
                    layer.clipped_image = None;
                    layer.clip_stale = false;
                    continue;
                }
                if layer.clipped_image.is_some() && !layer.clip_stale {
                    continue; // already computed for this generation / geometry
                }
                layer.clip_stale = false;
                let [w, h] = layer.image.size;
                if w == 0 || h == 0 {
                    continue;
                }
                // Recompute INTO the previous clipped buffer when its size still matches: this runs
                // every frame a clipped raster moves, so it allocates only on a size change.
                let mut clipped = match layer.clipped_image.take() {
                    Some(mut previous) if previous.size == layer.image.size => {
                        previous.pixels.copy_from_slice(&layer.image.pixels);
                        previous
                    }
                    Some(_) | None => layer.image.clone(),
                };
                let mut applied = false;
                if let Some(coverage) = &coverage {
                    let mesh = ms_models::layer_model::geometry::effective_mesh(&layer.transform, layer.deform.as_ref(), layer.image.size);
                    applied |= transform_layer::clip::apply_coverage_to_color_image(&mut clipped, mesh.cols, mesh.rows, &mesh.points_px, coverage);
                }
                let Some(page_size) = mask_page_size.filter(|_| mask_clip) else {
                    if applied {
                        layer.clipped_image = Some(clipped);
                        layer.texture = None;
                    }
                    continue;
                };
                // Deform mesh in page-relative UV (the raster's mesh, or an identity quad for affine).
                let mesh = match &layer.deform {
                    Some(rec) => TypingOverlayDeformMesh::from_deform_rec(rec, page_size),
                    None => Some(default_deform_mesh_for_page(
                        [layer.transform.cx, layer.transform.cy],
                        layer.image.size,
                        layer.transform.scale,
                        layer.transform.rotation.to_degrees(),
                        page_size,
                    )),
                };
                let Some(mesh) = mesh else { continue };
                let points_uv: Vec<[f32; 2]> = mesh
                    .points_px
                    .iter()
                    .map(|&p| page_px_to_uv(p, page_size))
                    .collect();
                // Clip straight into the `ColorImage` above. This path runs EVERY frame a mask-clipped
                // raster is being moved, so a `ColorImage -> Vec<u8> -> ColorImage` chain (three full
                // W×H×4 buffers plus two per-pixel alpha conversions, tens of MB on a full-page raster
                // on the GUI thread) is avoided.
                applied |= mask_layer.clip_overlay_color_image_in_place(
                    page_idx,
                    &mut clipped,
                    mesh.cols,
                    mesh.rows,
                    &points_uv,
                );
                if applied {
                    layer.clipped_image = Some(clipped);
                    // Force re-upload with the clipped pixels.
                    layer.texture = None;
                }
            }
        }
    }

    pub(super) fn upload_pending_textures(
        &mut self,
        ctx: &egui::Context,
        mask_layer: &TypingMaskLayer,
    ) -> bool {
        self.prepare_raster_mask_clips(mask_layer);
        let mut uploaded_any = false;
        let mut uploaded_textures = 0usize;
        let mut uploaded_bytes = 0usize;

        while uploaded_textures < TEXT_OVERLAY_UPLOAD_TEXTURE_BUDGET_PER_FRAME
            && uploaded_bytes < TEXT_OVERLAY_UPLOAD_BYTES_BUDGET_PER_FRAME
        {
            let Some(idx) = self.pending_upload_indices.pop_front() else {
                break;
            };
            self.pending_upload_set.remove(&idx);
            // The outline clip of a warp-enabled transformation-layer binding (cached per outline).
            let binding = self.overlays.get(idx).and_then(|overlay| overlay.surface_binding.clone().map(|binding| (overlay.page_idx, binding)));
            let surface_coverage = binding.and_then(|(page_idx, binding)| self.surface_coverage_for(page_idx, Some(&binding)));
            let Some(overlay) = self.overlays.get_mut(idx) else {
                continue;
            };
            if overlay.texture.is_some() && !overlay.display_texture_stale {
                continue;
            }
            if overlay.source_rgba.is_empty() {
                continue;
            };
            if overlay.size_px[0] == 0 || overlay.size_px[1] == 0 {
                continue;
            }
            if overlay.source_rgba.len() != overlay.size_px[0] * overlay.size_px[1] * 4 {
                continue;
            }

            let mut display_rgba = if overlay.mask_clip_enabled {
                if let Some(page_size) = mask_layer.page_mask_size(overlay.page_idx) {
                    let deform_mesh = overlay_deform_mesh_for_page(overlay, page_size);
                    let deform_mesh_points_uv = deform_mesh
                        .points_px
                        .iter()
                        .map(|&point| page_px_to_uv(point, page_size))
                        .collect::<Vec<_>>();
                    mask_layer
                        .clip_overlay_rgba_if_needed(
                            overlay.page_idx,
                            overlay.size_px,
                            &overlay.source_rgba,
                            deform_mesh.cols,
                            deform_mesh.rows,
                            deform_mesh_points_uv.as_slice(),
                        )
                        .unwrap_or_else(|| overlay.source_rgba.clone())
                } else {
                    overlay.source_rgba.clone()
                }
            } else {
                overlay.source_rgba.clone()
            };
            // Composed with the mask clip: the layer shows only inside its transformation layer's
            // outline (empty when nothing of it is inside).
            if let (Some(coverage), Some(mesh)) = (surface_coverage, overlay.deform_mesh.as_ref()) {
                transform_layer::clip::apply_coverage_to_rgba(&mut display_rgba, overlay.size_px, mesh.cols, mesh.rows, &mesh.points_px, &coverage);
            }

            let image = egui::ColorImage::from_rgba_unmultiplied(
                [overlay.size_px[0], overlay.size_px[1]],
                &display_rgba,
            );
            if let Some(texture) = overlay.texture.as_mut() {
                texture.set(image, egui::TextureOptions::LINEAR);
            } else {
                let texture = ctx.load_texture(
                    format!(
                        "typing-text-overlay-{}-{}-{}",
                        overlay.page_idx, idx, overlay.file_name
                    ),
                    image,
                    egui::TextureOptions::LINEAR,
                );
                overlay.texture = Some(texture);
            }
            overlay.display_texture_stale = false;
            // Its «Векторный» product shows the same clips: re-clip it too.
            self.transform_layers.vector.mark_texture_stale(&overlay.uid);

            uploaded_any = true;
            uploaded_textures += 1;
            uploaded_bytes += display_rgba.len();
        }

        // The «Векторный» products share the frame's byte budget (their clip runs on this thread).
        let vector_bytes = self.upload_surface_vector_textures(ctx, mask_layer, TEXT_OVERLAY_UPLOAD_BYTES_BUDGET_PER_FRAME.saturating_sub(uploaded_bytes));
        uploaded_any |= vector_bytes > 0;
        if uploaded_any {
            ms_log::trace_log!(
                cat::RENDER,
                "upload_overlay_textures count={} bytes={} pending_remaining={}",
                uploaded_textures,
                uploaded_bytes,
                self.pending_upload_indices.len()
            );
        }
        uploaded_any
    }

    /// Prepares overlay `overlay_idx` for its own transform mode: seeds the default edit-grid mesh
    /// when it has none, else resamples a stored mesh of another density onto the edit grid
    /// (`normalize_deform_mesh_resolution`; the ONLY place an overlay's stored density changes), then
    /// re-syncs the overlay centre from the mesh. Returns `false` when the overlay is absent.
    pub(super) fn ensure_overlay_deform_mesh(&mut self, overlay_idx: usize, view: PageView) -> bool {
        let Some(overlay) = self.overlays.get_mut(overlay_idx) else {
            return false;
        };
        let page_size = view.page_size_px();
        if overlay.deform_mesh.is_none() {
            overlay.deform_mesh = Some(default_overlay_deform_mesh(overlay, view));
        } else if let Some(mesh) = overlay.deform_mesh.as_ref() {
            let normalized = normalize_deform_mesh_resolution(mesh, page_size);
            if &normalized != mesh {
                overlay.deform_mesh = Some(normalized);
            }
        }
        sync_overlay_center_from_deform_mesh(overlay, page_size);
        true
    }

    pub(super) fn queue_overlay_texture_upload(&mut self, idx: usize) {
        if idx >= self.overlays.len() {
            return;
        }
        if self.pending_upload_set.insert(idx) {
            self.pending_upload_indices.push_back(idx);
        }
    }

    pub(super) fn mark_overlay_pixels_dirty(&mut self, idx: usize) {
        if let Some(overlay) = self.overlays.get_mut(idx) {
            overlay.display_texture_stale = true;
        } else {
            return;
        }
        self.queue_overlay_texture_upload(idx);
    }

    /// A placement change of overlay `idx`: its texture is re-clipped when a clip follows its
    /// geometry (page mask, or the outline of a warp-enabled transformation-layer binding), at once
    /// or at the next flush when `defer_mask_refresh`.
    pub(super) fn mark_overlay_geometry_changed(&mut self, idx: usize, defer_mask_refresh: bool) {
        let clip_follows = self.overlay_clip_follows_geometry(idx);
        let should_refresh = if let Some(overlay) = self.overlays.get_mut(idx) {
            if !clip_follows {
                false
            } else {
                overlay.display_texture_stale = true;
                true
            }
        } else {
            return;
        };
        if should_refresh && !defer_mask_refresh {
            self.queue_overlay_texture_upload(idx);
        }
    }

    pub(super) fn flush_overlay_texture_if_stale(&mut self, idx: usize) {
        if self
            .overlays
            .get(idx)
            .is_some_and(|overlay| overlay.display_texture_stale)
        {
            self.queue_overlay_texture_upload(idx);
        }
    }

    pub(super) fn mark_page_texture_dirty(&mut self, page_idx: usize) {
        for idx in 0..self.overlays.len() {
            if self.overlays[idx].page_idx == page_idx && self.overlays[idx].mask_clip_enabled {
                self.mark_overlay_pixels_dirty(idx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    /// A finger tap on the canvas commits the create editor exactly like a mouse click outside
    /// it; a tap inside the editor, or no input at all, keeps it open.
    #[test]
    fn a_tap_outside_the_create_editor_commits_it_like_a_click() {
        let editor = Rect::from_min_size(Pos2::new(100.0, 100.0), egui::vec2(200.0, 80.0));
        assert!(create_editor_commit_requested(false, Some(Pos2::new(20.0, 20.0)), editor));
        assert!(create_editor_commit_requested(true, None, editor));
        assert!(!create_editor_commit_requested(false, Some(Pos2::new(150.0, 120.0)), editor));
        assert!(!create_editor_commit_requested(false, None, editor));
    }

    /// Test `FontProvider` that can be made to BLOCK inside `resolve`, so a test can prove
    /// the call does not happen on the calling (GUI) thread.
    ///
    /// `finished` flips only after `resolve` returns, and `gate` is what holds it: while
    /// nothing has been sent on the gate's sender, `resolve` cannot complete.
    struct GatedFontProvider {
        gate: Mutex<Receiver<()>>,
        finished: Arc<AtomicBool>,
        content_id: u64,
    }

    impl FontProvider for GatedFontProvider {
        fn resolve(&self, name: &str) -> Option<FontContent> {
            // A poisoned lock cannot happen here (the test never panics while holding it),
            // and recovering keeps the test failure readable instead of a second panic.
            let gate = match self.gate.lock() {
                Ok(gate) => gate,
                Err(poisoned) => poisoned.into_inner(),
            };
            let _ = gate.recv();
            self.finished.store(true, Ordering::SeqCst);
            Some(FontContent {
                name: name.to_string(),
                original_name: name.to_string(),
                data: Arc::new(Vec::new()),
                face_index: 0,
                content_id: self.content_id,
                custom_kerning: None,
            })
        }
    }

    /// Provider that answers immediately with a fixed content id, for the cache-key tests.
    struct FixedFontProvider {
        content_id: u64,
    }

    impl FontProvider for FixedFontProvider {
        fn resolve(&self, name: &str) -> Option<FontContent> {
            Some(FontContent {
                name: name.to_string(),
                original_name: name.to_string(),
                data: Arc::new(Vec::new()),
                face_index: 0,
                content_id: self.content_id,
                custom_kerning: None,
            })
        }
    }

    fn spec(identity: &str) -> TypingEditorFontSpec {
        TypingEditorFontSpec {
            font_identity: identity.to_string(),
            face_index: 0,
            ui_font_size_px: 24.0,
        }
    }

    /// Minimal OPEN create-editor, so a test can observe the family the poll installs on the
    /// text field (the poll only writes it when an editor is open).
    fn open_editor_stub() -> TypingCreateTextEditor {
        TypingCreateTextEditor {
            page_idx: 0,
            scene_rect: Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(100.0, 50.0)),
            center_page_px: [0.0, 0.0],
            width_px: 100,
            text: String::new(),
            font_family: None,
            font_size_px: 24.0,
            needs_focus: false,
            window_focused_last_frame: true,
        }
    }

    /// A layer whose create editor is OPEN — the state in which `poll_editor_font_request`
    /// installs the resolved family on the text field.
    fn layer_with_open_editor() -> TypingTextOverlayLayer {
        TypingTextOverlayLayer {
            create_editor: Some(open_editor_stub()),
            ..TypingTextOverlayLayer::default()
        }
    }

    /// The family the OPEN create editor's text field is currently set to draw in.
    fn editor_family_of(layer: &TypingTextOverlayLayer) -> egui::FontFamily {
        layer
            .create_editor
            .as_ref()
            .and_then(|editor| editor.font_family.clone())
            .expect("the resolved font must reach the open editor's text field")
    }

    /// Polls until the request has been consumed, without blocking forever if it never is.
    fn poll_until_settled(layer: &mut TypingTextOverlayLayer, ctx: &egui::Context) -> bool {
        for _ in 0..2000 {
            layer.poll_editor_font_request(ctx);
            if layer.editor_font_request.is_none() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        false
    }

    /// Obtaining the editor font's BYTES is `fs::read` on a provider cache miss, so it must
    /// never run on the GUI thread (`CLAUDE.md` §5). `request_editor_font` therefore only
    /// dispatches: with the provider held inside `resolve`, the call still returns and the
    /// poll reports nothing yet — proof the read is not inline.
    #[test]
    fn requesting_the_editor_font_does_not_resolve_on_the_calling_thread() {
        let ctx = egui::Context::default();
        let (release, gate) = mpsc::channel::<()>();
        let finished = Arc::new(AtomicBool::new(false));
        let provider = Arc::new(GatedFontProvider {
            gate: Mutex::new(gate),
            finished: Arc::clone(&finished),
            content_id: 7,
        });

        let mut layer = TypingTextOverlayLayer::default();
        layer.request_editor_font(&spec("Alpha-Regular"), provider);
        assert!(
            !finished.load(Ordering::SeqCst),
            "the resolve must not have run on the calling thread"
        );
        layer.poll_editor_font_request(&ctx);
        assert!(
            layer.editor_font_request.is_some(),
            "an unfinished resolve must leave the request in flight, not block the caller"
        );
        assert!(
            layer.editor_font_cache.is_empty(),
            "nothing may be registered before the bytes arrive"
        );

        release.send(()).expect("the worker holds the receiver");
        assert!(poll_until_settled(&mut layer, &ctx), "the result must land");
        assert_eq!(
            layer.editor_font_cache.len(),
            1,
            "the resolved font's bytes are handed to egui exactly once, on the GUI thread"
        );
    }

    /// The editor's egui registration is keyed by the CONTENT the provider served, not by
    /// `(identity, face)` alone: a font file replaced under the same PostScript name used to
    /// keep the first registration forever, so the editor drew the old typeface while the
    /// renderer drew the new one.
    #[test]
    fn the_editor_font_cache_is_keyed_by_the_resolved_content() {
        let ctx = egui::Context::default();
        let mut layer = layer_with_open_editor();

        layer.request_editor_font(&spec("Alpha-Regular"), Arc::new(FixedFontProvider { content_id: 1 }));
        assert!(poll_until_settled(&mut layer, &ctx));
        let first_key = ("Alpha-Regular".to_string(), 1_u64, 0_usize);
        assert_eq!(layer.editor_font_cache.len(), 1);
        assert!(layer.editor_font_cache.contains(&first_key));
        let after_first = editor_family_of(&layer);

        // Same identity, same bytes: the existing family is reused (egui `add_font` never
        // evicts, so a re-registration per open would leak atlases).
        layer.request_editor_font(&spec("Alpha-Regular"), Arc::new(FixedFontProvider { content_id: 1 }));
        assert!(poll_until_settled(&mut layer, &ctx));
        assert_eq!(
            layer.editor_font_cache.len(),
            1,
            "unchanged bytes must not hand the bytes over a second time"
        );
        assert_eq!(
            editor_family_of(&layer),
            after_first,
            "unchanged bytes must keep the editor on the same family"
        );

        // Same identity, DIFFERENT bytes: a fresh family, so the editor shows the new file.
        layer.request_editor_font(&spec("Alpha-Regular"), Arc::new(FixedFontProvider { content_id: 2 }));
        assert!(poll_until_settled(&mut layer, &ctx));
        assert_eq!(
            layer.editor_font_cache.len(),
            2,
            "replaced bytes behind one identity must register a new family"
        );
        assert!(
            layer.editor_font_cache.contains(&first_key),
            "the previous registration is still live in this egui context"
        );
        assert_ne!(
            editor_family_of(&layer),
            after_first,
            "replaced bytes must move the editor onto the new family"
        );
    }

    /// An identity the provider cannot resolve leaves the editor on the default UI font and
    /// registers nothing — the request is still consumed, so it cannot leak.
    #[test]
    fn an_unresolvable_editor_font_registers_nothing() {
        struct EmptyProvider;
        impl FontProvider for EmptyProvider {
            fn resolve(&self, _name: &str) -> Option<FontContent> {
                None
            }
        }

        let ctx = egui::Context::default();
        let mut layer = layer_with_open_editor();
        layer.request_editor_font(&spec("Ghost-Regular"), Arc::new(EmptyProvider));
        assert!(poll_until_settled(&mut layer, &ctx));
        assert!(layer.editor_font_cache.is_empty());
        assert!(
            layer
                .create_editor
                .as_ref()
                .is_some_and(|editor| editor.font_family.is_none()),
            "an unresolvable identity must leave the field on the default UI font"
        );
    }

    /// REGRESSION: a project reload (a structural page-manager operation, «Перезагрузить
    /// проект») rebuilds the whole `StudioApp` — and with it this layer — inside the SAME
    /// `egui::Context`. While the family name was a per-instance sequence number, the rebuilt
    /// layer re-issued `typing-editor-font-1`, `Context::add_font` kept the bytes registered
    /// under that name in the previous life of the app (it never compares bytes), and the editor
    /// drew a FOREIGN typeface. Two layers over one context must therefore never name two
    /// different fonts alike.
    #[test]
    fn two_layers_over_one_context_do_not_share_a_family_name() {
        let ctx = egui::Context::default();

        let mut before_reload = layer_with_open_editor();
        before_reload.request_editor_font(
            &spec("Alpha-Regular"),
            Arc::new(FixedFontProvider { content_id: 1 }),
        );
        assert!(poll_until_settled(&mut before_reload, &ctx));
        let first_family = editor_family_of(&before_reload);

        // The reload: a brand-new layer (empty memo, no counter) over the SAME context.
        let mut after_reload = layer_with_open_editor();
        after_reload.request_editor_font(
            &spec("Beta-Regular"),
            Arc::new(FixedFontProvider { content_id: 2 }),
        );
        assert!(poll_until_settled(&mut after_reload, &ctx));
        let second_family = editor_family_of(&after_reload);

        assert_ne!(
            first_family, second_family,
            "a rebuilt layer must not name a different font the way the previous one named its own"
        );

        // …and the same font asked for again after the reload keeps its family, so the bytes
        // already in the context are the right ones to reuse.
        let mut same_font_again = layer_with_open_editor();
        same_font_again.request_editor_font(
            &spec("Alpha-Regular"),
            Arc::new(FixedFontProvider { content_id: 1 }),
        );
        assert!(poll_until_settled(&mut same_font_again, &ctx));
        assert_eq!(
            editor_family_of(&same_font_again),
            first_family,
            "one font must keep one family name across instances of the layer"
        );
    }

    /// The family name is a PURE function of `(identity, content id, face index)`: equal inputs
    /// name one family, and any changed input names another. Its namespace is also disjoint from
    /// the panel combo's, whose content discriminant is a different quantity for the same font.
    #[test]
    fn the_editor_font_family_name_is_a_pure_function_of_its_key() {
        let base = editor_font_family_name("Alpha-Regular", 1, 0);
        assert_eq!(base, editor_font_family_name("Alpha-Regular", 1, 0));
        assert_ne!(base, editor_font_family_name("Beta-Regular", 1, 0));
        assert_ne!(base, editor_font_family_name("Alpha-Regular", 2, 0));
        assert_ne!(base, editor_font_family_name("Alpha-Regular", 1, 1));
        assert!(
            base.starts_with("typing-editor-font-"),
            "the prefix is what keeps the editor's namespace apart: {base}"
        );
        assert_ne!(
            base,
            ms_widgets::combo_font_family_name("Alpha-Regular", 1, 0),
            "the panel combo's names must not meet the editor's"
        );
    }

    /// An editor whose box is `scene_width_px` wide on screen for `width_px` rendered source
    /// pixels, typed in a `font_size_px` (source) font.
    fn editor_with_scale(
        scene_width_px: f32,
        width_px: u32,
        font_size_px: f32,
    ) -> TypingCreateTextEditor {
        TypingCreateTextEditor {
            scene_rect: Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(scene_width_px, 50.0),
            ),
            width_px,
            font_size_px,
            ..open_editor_stub()
        }
    }

    /// The field must show the size the RENDER will produce in that same box: the panel names a
    /// size in source pixels, the box is screen pixels, so the drawn size carries the editor's
    /// screen-per-source factor. Without it the glyphs jump the moment the render lands.
    #[test]
    fn the_field_font_size_carries_the_editor_screen_to_source_scale() {
        // 200 screen px showing 100 source px — the page is drawn at 2x.
        let zoomed_in = editor_with_scale(200.0, 100, 24.0);
        assert!(
            (zoomed_in.display_font_size_px() - 48.0).abs() < 1e-4,
            "at 2x the field must draw the panel's 24 source px as 48 screen px, got {}",
            zoomed_in.display_font_size_px()
        );

        let zoomed_out = editor_with_scale(50.0, 100, 24.0);
        assert!(
            (zoomed_out.display_font_size_px() - 12.0).abs() < 1e-4,
            "at 0.5x the same font must draw at 12 screen px, got {}",
            zoomed_out.display_font_size_px()
        );

        // 1:1 is the case the field used to assume unconditionally.
        let unzoomed = editor_with_scale(100.0, 100, 24.0);
        assert!(
            (unzoomed.display_font_size_px() - 24.0).abs() < 1e-4,
            "at 1x the panel's size must reach the field untouched, got {}",
            unzoomed.display_font_size_px()
        );

        // The scale is the BOX's, not a constant: a wider render behind the same box shrinks it.
        let wide_render = editor_with_scale(100.0, 400, 24.0);
        assert!(
            (wide_render.display_font_size_px() - 6.0).abs() < 1e-4,
            "the factor is scene width over rendered width, got {}",
            wide_render.display_font_size_px()
        );
    }

    /// The scaling may never hand egui a size it cannot lay a row out with, however degenerate the
    /// selection geometry is. The floor is a guard, not a readability policy — see
    /// `MIN_EDITOR_DISPLAY_FONT_SIZE_PX`.
    #[test]
    fn a_degenerate_editor_box_cannot_produce_a_zero_font_size() {
        let degenerate = editor_with_scale(0.001, 100_000, 8.0);
        let size = degenerate.display_font_size_px();
        assert!(
            size >= MIN_EDITOR_DISPLAY_FONT_SIZE_PX,
            "a vanishing box must still yield a layout-able size, got {size}"
        );
        assert!(size.is_finite(), "the drawn size must never be NaN or infinite");
    }

    /// A claim of `typing.create_rect` that starts on a page drives the rectangle (mouse or finger
    /// alike) and commits its rect on release; an off-page start, a cancel and a vanished claim
    /// open nothing.
    #[test]
    fn the_create_claim_starts_on_a_page_and_commits_its_rect_on_release() {
        let origin = egui::pos2(20.0, 30.0);
        let claim = |phase: GesturePhase, current: Pos2| ClaimedGesture {
            action: input::CREATE_RECT,
            target: ms_input::view::SURFACE,
            view: ms_input::ViewId(egui::Id::new("typing_test_view")),
            phase,
            origin,
            current,
            params: Vec::new(),
            button: Button::Touch(ms_input::TouchSource::LongPressDrag),
            kind: ms_input::GestureKind::Drag,
        };
        let on_page = |_: Pos2| true;
        let mut slot: Option<TypingCreateSelection> = None;
        assert!(step_create_selection(&mut slot, Some(&claim(GesturePhase::Started, origin)), |_| false).is_none());
        assert!(slot.is_none(), "an off-page press starts nothing");

        assert!(step_create_selection(&mut slot, Some(&claim(GesturePhase::Started, origin)), on_page).is_none());
        assert!(step_create_selection(&mut slot, Some(&claim(GesturePhase::Active, egui::pos2(90.0, 35.0))), on_page).is_none());
        assert_eq!(slot.map(|selection| selection.current), Some(egui::pos2(90.0, 35.0)));
        let finished = step_create_selection(&mut slot, Some(&claim(GesturePhase::Finished(ReleasePolicy::Commit), egui::pos2(120.0, 140.0))), on_page)
            .expect("a release commits");
        assert_eq!(finished.rect(), Rect::from_two_pos(origin, egui::pos2(120.0, 140.0)));
        assert!(slot.is_none());

        // A cancel (second finger, focus loss) drops it without opening an editor.
        step_create_selection(&mut slot, Some(&claim(GesturePhase::Started, origin)), on_page);
        assert!(step_create_selection(&mut slot, Some(&claim(GesturePhase::Finished(ReleasePolicy::Cancel), origin)), on_page).is_none());
        assert!(slot.is_none());
        // A claim that vanished (another gesture took the view) drops a stale selection.
        step_create_selection(&mut slot, Some(&claim(GesturePhase::Started, origin)), on_page);
        assert!(step_create_selection(&mut slot, None, on_page).is_none());
        assert!(slot.is_none());
    }

    /// A shown status lives exactly its display time: kept before the deadline, dropped at it.
    #[test]
    fn a_timed_status_expires_at_its_deadline() {
        let mut slot = Some(("boom".to_string(), 14.0));
        expire_timed_status(&mut slot, 13.9, 4.0);
        assert!(slot.is_some(), "still inside its display time");
        expire_timed_status(&mut slot, 14.0, 4.0);
        assert!(slot.is_none(), "dropped once the deadline is reached");
        let mut empty: Option<(String, f64)> = None;
        expire_timed_status(&mut empty, 100.0, 4.0);
        assert!(empty.is_none());
    }

    /// A status raised off-draw is unarmed until the first drawn frame, which starts its full
    /// display time — it is never dropped unseen, however long the tab stayed hidden.
    #[test]
    fn an_unarmed_status_starts_its_display_time_on_the_first_drawn_frame() {
        let mut slot = Some(("raised while hidden".to_string(), STATUS_DEADLINE_UNARMED));
        expire_timed_status(&mut slot, 500.0, 4.0);
        assert_eq!(slot.as_ref().map(|(_, hide_at)| *hide_at), Some(504.0));
        expire_timed_status(&mut slot, 503.0, 4.0);
        assert!(slot.is_some());
        expire_timed_status(&mut slot, 504.0, 4.0);
        assert!(slot.is_none());
    }

    /// The wake-up delay is the time to the EARLIEST deadline; no status asks for no wake-up, an
    /// unarmed one asks for the next frame (which arms it), and a passed deadline never yields a
    /// negative delay.
    #[test]
    fn the_status_repaint_delay_targets_the_earliest_deadline() {
        use std::time::Duration;
        assert_eq!(timed_status_repaint_delay(10.0, []), None);
        assert_eq!(timed_status_repaint_delay(10.0, [14.0, 12.5]), Some(Duration::from_millis(2500)));
        assert_eq!(timed_status_repaint_delay(10.0, [14.0, STATUS_DEADLINE_UNARMED]), Some(Duration::ZERO));
        assert_eq!(timed_status_repaint_delay(10.0, [9.0]), Some(Duration::ZERO));
    }

    /// A create error that a BACKGROUND poll (typing tab not drawn) applies is not timed out
    /// unseen: its display time starts on the first drawn frame.
    #[test]
    fn a_create_error_applied_by_the_background_poll_waits_for_a_draw() {
        let ctx = egui::Context::default();
        let mut layer = TypingTextOverlayLayer::default();
        let (tx, rx) = mpsc::channel::<Result<TypingOverlayDecoded, String>>();
        layer.create_render_state = Some(TypingCreateRenderState { rx, scene_rect: None });
        assert!(layer.poll_doc_jobs_in_background(&ctx), "a silent create render is still in flight");
        tx.send(Err("render failed".to_string())).expect("the receiver is alive");
        assert!(!layer.poll_doc_jobs_in_background(&ctx), "the result was applied");
        assert!(!layer.polling_off_draw, "the off-draw flag never outlives the poll");
        assert_eq!(layer.create_status_error.as_ref().map(|(_, hide_at)| *hide_at), Some(STATUS_DEADLINE_UNARMED));
        layer.expire_create_statuses(50.0);
        assert_eq!(
            layer.create_status_error.as_ref().map(|(_, hide_at)| *hide_at),
            Some(50.0 + TEXT_EDITOR_STATUS_ERROR_SECONDS)
        );
    }

    /// A layer holding `mesh` on a page of `page_size`, plus that page's view at zoom 1.
    fn layer_with_mesh(mesh: TypingOverlayDeformMesh, page_size: [usize; 2]) -> (TypingTextOverlayLayer, PageView) {
        let mut layer = TypingTextOverlayLayer::default();
        let placement = OverlayPlacement {
            center_page_px: [190.0, 130.0],
            scale: 1.0,
            rotation_deg: 0.0,
            deform_mesh: Some(mesh),
            mask_clip_enabled: false,
            layer_idx: 0,
        };
        layer.overlays.push(text_runtime_from_doc_node("u", 0, placement, false, None, [4, 4], vec![255; 4 * 4 * 4]));
        // Page sides are small integers, exact in f32.
        let side = egui::vec2(page_size[0] as f32, page_size[1] as f32);
        (layer, PageView { page_idx: 0, image_rect: Rect::from_min_size(Pos2::ZERO, side), zoom: 1.0 })
    }

    /// Entering the layer's own transform mode is where density is normalized (B4): a stored 5×5
    /// mesh becomes the 13×13 edit grid sampled from it through the shared sampler, while a mesh
    /// already at the edit density enters untouched.
    #[test]
    fn entering_transform_mode_resamples_a_stored_mesh_to_the_edit_grid() {
        let page = [400usize, 300];
        let coarse = TypingOverlayDeformMesh::new(5, 5, bowed_grid_points(5, 5, [40.0, 30.0], [300.0, 200.0]), page)
            .expect("valid 5x5");
        let (mut layer, view) = layer_with_mesh(coarse.clone(), page);
        assert!(layer.ensure_overlay_deform_mesh(0, view));
        let entered = layer.overlays[0].deform_mesh.clone().expect("the overlay keeps a mesh");
        assert_eq!([entered.cols, entered.rows], DEFORM_EDIT_GRID);
        let grid = ms_models::layer_model::geometry::MeshGrid::new(5, 5, &coarse.points_px).expect("valid 5x5");
        let last = [DEFORM_EDIT_GRID[0] - 1, DEFORM_EDIT_GRID[1] - 1];
        for (col, row) in [(0, 0), (last[0], 0), (last[0], last[1]), (0, last[1]), (6, 6), (3, 9)] {
            let want = grid.sample(col as f32 / last[0] as f32, row as f32 / last[1] as f32);
            let got = entered.point(col, row);
            assert!((got[0] - want[0]).abs() < 1e-3 && (got[1] - want[1]).abs() < 1e-3, "({col}, {row}): {got:?} vs {want:?}");
        }

        let edit = TypingOverlayDeformMesh::new(13, 13, bowed_grid_points(13, 13, [40.0, 30.0], [300.0, 200.0]), page)
            .expect("valid 13x13");
        let (mut layer, view) = layer_with_mesh(edit.clone(), page);
        assert!(layer.ensure_overlay_deform_mesh(0, view));
        assert_eq!(layer.overlays[0].deform_mesh.as_ref(), Some(&edit), "an edit-grid mesh enters unchanged");
    }
}
