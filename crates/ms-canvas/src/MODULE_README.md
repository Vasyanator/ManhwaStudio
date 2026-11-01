# Module: crates/ms-canvas/src (crate `ms-canvas`)

## Purpose
This directory implements the shared egui canvas used by translation, cleaning, and typing.
It owns page layout, viewport navigation, bubble editing, and the runtime layer for clean
overlay display and editing. Tabs customize behavior through hooks instead of owning separate
canvas interaction code.

## Architecture
`CanvasView` is the facade used by tabs. The canvas keeps tab-specific behavior behind
`CanvasHooks`, while shared page, bubble, overlay, and settings runtime state lives in
submodules. Expensive clean-overlay tiling and settings writes run through background
workers; GPU texture upload is throttled on the GUI thread. Clean-overlay GPU tile caches
report memory snapshots and can be evicted under memory pressure; CPU overlay images stay
owned by the model/runtime so edits and export payloads remain intact.

Bubble editing is split between runtime state and UI layers. `bubble_runtime.rs` owns pending
upserts/deletes, shared-model sync, undo/redo snapshots, clipboard flows, and failed-write
preservation. Bubbles have a domain class (`BubbleClass::Text` / `Image` / `Hint`, persisted as the
`bubble_class` wire token); text bubbles may render as aside/on-top/default, while image and hint
bubbles always use the aside layout path. `bubble_aside_ui.rs`
and `bubble_on_top_ui.rs` only handle layout, hit rectangles, focus, drag, and resize widgets.

A hint bubble (`BubbleClass::Hint`) is a one-line author note anchored to a page point, meant for
injection into the composed translation prompt. It reuses the ordinary aside text-bubble geometry
(anchor, link line, resizable rect) verbatim; its single line lives in `Bubble.text`. It owns one
`extra` key, `hint_show_outside_translation` (bool, absent == false), mirrored onto
`RuntimeBubble::hint_show_outside` by `upsert_runtime_from_bubble` and by `patch_bubble_extra_fields`
(the latter is required: patching advances the model revision, so the model→runtime sync would not
re-apply it and the next positional flush would write the stale runtime value back). Creation goes
`create_hint_bubble_at_pointer_shortcut` → `create_bubble_at` → `promote_bubble_to_hint`, which seeds
the flag from the user-level `CanvasState::hint_show_outside_default`.

CONVERTING an existing bubble goes through `lib.rs::set_bubble_class_for_bid`, which owns the whole
class-owned normalization (the bubbles side panel only calls it and mirrors the result into its own
editor buffer). Entering `Hint` pins `bubble_type = Aside`, seeds `hint_show_outside` from the same
user-level default, and folds the two text fields into the hint's single line: a blank `text` takes
over `original_text`, while a non-empty `text` deliberately LEAVES the original in place rather than
destroying user-typed text (no hint code path reads it, and converting back to `Text` restores it).
Leaving `Hint` clears the runtime flag, and `flush_bubble_upserts_to_model` REMOVES
`extra["hint_show_outside_translation"]` whenever the class is not `Hint` — the key is class-owned,
so a hint → text → hint round trip re-seeds from the current default instead of resurrecting a stale
per-bubble value.

Editable hint card anatomy (`bubble_aside_ui.rs`): no header, no ORIGINAL field, one SINGLE-LINE
`SpellcheckedTextEdit::singleline` bound to `Bubble.text` (id salt `("aside_hint", bid)`), an action
row with the delete button only, then the tab-owned footer. It registers in the same per-frame machinery as
the ordinary fields (`note_focused_bubble_text_input` under `BubbleTextField::Translation`, since the
hint line lives in the same buffer the translation field edits, plus `schedule_text_upsert` /
`commit_text_upsert_now`). `AsideBubbleVisibleGroups` therefore carries SEPARATE
`show_translate_action` / `show_delete_action` flags — a hint keeps delete and drops translate — and a
`show_hint_text` flag. `aside_body_mode` pins hints (like image bubbles) to `Full`, so the compact
modes never reshape them, and `estimate_aside_body_height` has a matching hint branch: a shape change
that is not mirrored there makes the packer reserve a wrong slot height for a frame. A read-only hint
(shown in cleaning/typing because its checkbox is on) uses the ordinary read-only label path.

An image bubble is a *group* of text areas (`RuntimeBubble.text_areas`, persisted via
`extra["text_areas"]`; see `parse_image_text_areas` / `serialize_image_text_areas` in `helpers.rs`).
The red `rect_coords` is the single image-area rectangle: drawn red, movable, and resizable via 8
handles; it is not a text area. For page-crop bubbles it is the crop region — `crop_rect` is kept
equal to `rect_coords` on save and `helpers::image_area_rect_from_bubble` resolves the crop region
as the image area, so the canvas owns the only red rect (the translation tab draws no separate crop
overlay). Every text area (including area 0) is an independent image-space sub-box clamped inside
`rect_coords`, with its own anchor (inside its rect), text, resize handles, and palette color
(`image_area_palette`, a reverse rainbow from blue). The bubble side comes from
`image_bubble_side_from_areas` (sign of `Σ(anchor_u − 0.5)`). Editable, one card holds the preview,
one framed row block per area (`Оригинал`/`Описание`/`Перевод`), an "add area" button, then the
action row; each area draws its own colored rect, anchor point, and link line (aimed at that block's
center). The aside column is built from `AsideItem`s, not raw bubble ids: a read-only image bubble
splits into one `AsideItem` per area, each rendered as an ordinary text-only aside card placed by
its own anchor side. Drag routing (`AsideDragTarget`): a row block moves only its area; the card body
outside blocks, or empty space inside the red rect, moves the red rect (areas + anchors follow); an
area rect on the page moves that area; an anchor point moves only inside its own area.

The canvas owns a collapsible bottom-center keyboard-shortcut hint overlay, drawn centrally in
`scene.rs::draw_canvas_bottom_hint` right after the floating controls. Content is opt-in per tab:
the owning tab pushes `Option<CanvasBottomHint>` (label + key rows) every frame via
`set_bottom_hint`, and `None` hides it. Rows are FIXED, hand-authored, localized pairs (built by
the owning tab crate from `canvas.bottom_hint.*` `t!` keys: the Translation host's
`translation_hint_rows`, the typing tab's `typing_hint_rows`), NOT derived from the hotkey registry; rebuilding them per frame re-localizes on a runtime
language switch. A row may also carry an optional `CanvasHintHelp` (`CanvasHintRow::with_help`):
a circled "?" (`widgets::HelpHint`) whose hover tooltip shows text, an animation, or both, drawn
between the label and the keys. `scene.rs::draw_hint_rows_grid` switches to a three-column grid
(plus `min_col_width(0.0)`, since the default ~40pt minimum would inflate the 14pt icon column)
as soon as ANY row has help, and keeps the exact two-column layout otherwise; the same grid also
backs the shortcuts chip, whose rows must stay help-free because it renders inside a tooltip.
Only Translation and Typing set a hint; the Cleaning tab leaves `bottom_hint` at
`None`, so the overlay is not drawn there. The overlay is bottom-pinned just above the horizontal
scrollbar (or the inner viewport bottom when no bar is drawn) and never overlaps the bar. Collapsed
shows only an up-arrow toggle; expanded slides a popup panel up with the arrow riding above it.
`bottom_hint_collapsed` is the live user toggle: seeded once from `user_config` via
`set_bottom_hint_collapsed` at tab construction (default expanded) and read back with
`bottom_hint_collapsed()` for persistence — persisted only for Translation and Typing (Cleaning has
no hint). Per-tab content and config persistence live in the tabs, not here.
`scene.canvas_bottom_hint_rect` is a hole of the canvas' view and touch surfaces: no canvas zoom /
drag input under the hint.

The canvas also owns the floating Hangul jamo keyboard (`widgets::show_hangul_keyboard`), opened
from the ORIGINAL/TRANSLATION context menu of a text bubble. `BubbleMenuContext::field` carries
which field was right-clicked (`None` for the bubble-body menu) and gates that item; the item
returns the deferred `BubbleMenuCommand::OpenHangulKeyboard(BubbleTextField)`, applied in
`apply_bubble_menu_command` like every other state-mutating menu action.

The panel is DECOUPLED from its insertion field. Two independent pieces of state model this:
`bubble_runtime.hangul_keyboard: Option<HangulKeyboardState>` is "the panel is open" and holds ONLY
the widget's latch/mode/placement state; `bubble_runtime.hangul_target: Option<HangulInsertTarget>`
(bubble id, field, captured `TextEdit` id) is a STICKY pointer to the last bubble text field that
held keyboard focus. The target is NOT rebuilt every frame like `focused_text_input`: clicking a
panel button steals focus off the `TextEdit`, so a per-frame target would vanish the moment the
user acts. It persists until another insert-eligible field is focused, its bubble is removed, or the
project changes. `open_hangul_keyboard_session` no longer binds: it opens the panel, seeds the
target from the right-clicked field (resolving the `TextEdit` id from the per-frame
`bubble_text_edit_ids` registry, falling back to `focused_text_input`; opens with `None` target and
logs a warning if the field was not drawn this frame), and pre-latches the widget from the syllable
before the field's caret (`hangul_seed_at_caret`, char only — the range is discarded).

Replace-previous is now computed LIVE, so there is no stored range to go stale under an OCR/MT
rewrite (the old seed machinery is gone). `apply_hangul_keyboard_insert(target, insert,
replace_previous, …)` reads the CURRENT caret each time (from `focused_text_input` when it still
matches the target, else egui's stored cursor for `target.text_edit_id`, else end-of-text; clamped)
and turns it into the splice range via `hangul_insert_splice_range`: a non-empty selection is
replaced in both modes, a collapsed caret at `p` with `replace_previous && p > 0` targets the single
char before it (`(p-1)..p`), otherwise a plain insert at `p`. One `char`, not a grapheme cluster —
precomposed syllables and compat jamo are single scalars. The splice goes through
`helpers::splice_char_range` (always char↔byte conversion), then caret + focus are restored through
`target.text_edit_id`. The runtime write uses the same `schedule_text_upsert` +
`commit_text_upsert_now` pair as `apply_paste_text`, and additionally stages
`capture_bubble_history_before_mutation` first — which `apply_paste_text` does NOT do — so one
insert becomes one bubble-history entry. That entry is not what Ctrl+Z hits right after an insert:
the insert path deliberately restores focus to the `TextEdit` (the right UX), and the input router
never matches a key chord (`canvas.bubble.undo`) while a text edit has focus
(`Context::text_edit_focused`). So while the field is focused Ctrl+Z goes to egui's own `TextEdit`
undoer; the bubble-history entry is what applies once the field loses focus.

`lib.rs::draw_hangul_keyboard_panel` draws the panel after the scene pass as an `egui::Window` with
a literal id, owns closing through `Window::open`, and publishes its rect into
`scene.canvas_hangul_keyboard_rect`, a hole of the view surface like `canvas_bottom_hint_rect` —
without it the wheel over the panel would zoom the page underneath. The rect is published only on
the keep-open path: the router reads the surface the NEXT frame, so publishing it on the frame the
window is closed would swallow one further frame of Ctrl+wheel zoom over dead space. Each frame it resolves the CURRENT valid target: "valid" now means
DRAWN this frame, i.e. present in `bubble_text_edit_ids` — existence alone is not enough, because an
on-top ORIGINAL field after deselect or any bubble scrolled off-screen still has runtime text but no
live widget, and an insert there would splice off-screen at a stale caret whose focus restore no-ops.
A TRULY-gone target (its bubble/field no longer exists at all) is still evicted, but a target that was
merely not drawn this frame stays sticky and becomes valid again when the field scrolls back into view.
The registry also owns the field's current id, so the panel takes `text_edit_id` from it as the single
source of truth. When there is no valid target it draws a RED warning line
(`canvas.hangul_keyboard.no_target_warning`) above the keyboard and DROPS any insert — the panel stays
open (losing a target is not a reason to close; that is the whole point of unbinding). On a successful
Compose insert the panel clears the widget latches (via `HangulKeyboardState::clear`) — the widget no
longer self-clears on Insert, so a dropped insert keeps the composition, and a Direct-mode jamo insert
never clears the surviving latches. The panel has exactly two close paths — the user closing the window, and a project
switch — and TWO target-eviction points: `remove_runtime_bubble` clears `hangul_target` if it points
at the removed bubble (the panel stays open and shows the warning), and
`close_hangul_session_on_project_change` (called at the top of `sync_runtime_from_model_or_project`)
clears BOTH the panel and the target. The second is required because bubble ids are per-project: a
resync into another project updates colliding ids in place through `upsert_runtime_from_bubble` and
never reaches `remove_runtime_bubble`, so an open panel would silently retarget. Its signal is
`project.paths.bubbles_file`, which changes exactly on a project switch and never on an edit.

`note_focused_bubble_text_input` records THREE things per drawn field: the widget `Id` into the
per-frame `bubble_text_edit_ids` registry (unconditionally — a right-click does not focus an egui
`TextEdit`), and, only for the focused field, the caret into `focused_text_input` AND the sticky
`hangul_target`. The registry and `focused_text_input` are cleared at the top of each `draw`;
`hangul_target` is not (that is what makes it sticky). The widget id is always CAPTURED from
`response.id`, never reconstructed from a salt: of the four registered field flavours, three
(`aside_original`, `aside_translation`, `on_top_original`) derive an absolute `Id::new(salt)` through
`SpellcheckedTextEdit::id_salt`, while `on_top_text` uses a ui-scoped `make_persistent_id` that
cannot be reproduced outside its owning `Ui`. One captured id covers both derivations and cannot
silently drift when a salt is renamed.

KNOWN INCOMPLETE — the Hangul keyboard cannot type into an ImageBubble's per-area fields. The
keyboard is finished and wired for ordinary bubbles only. An ImageBubble's editable card draws three
fields per text area (`bubble_aside_ui.rs`, salts `aside_img_original` / `aside_img_description` /
`aside_img_translation`) that have NO `context_menu` and never call
`note_focused_bubble_text_input`, so they never enter `bubble_text_edit_ids` and can never become a
`hangul_target`. The consequence is worse than "the feature is unavailable there": `hangul_target` is
STICKY, so focusing an image-area field leaves the previously focused ordinary field as the target,
and if that field is still drawn this frame an Insert silently splices into IT — a field the user is
not typing in. Wiring the area fields requires three things, none of them local: (1) `BubbleTextField`
(`types.rs`) has only `Original` / `Translation` and no notion of an area index or of the description
field, so the field identity that keys `bubble_text_edit_ids`, `FocusedBubbleTextInput`,
`HangulInsertTarget` and `BubbleMenuCommand::OpenHangulKeyboard` must grow an area dimension, and
every match on it be revisited; (2) the three fields need the `context_menu` + focus-notification
calls their ordinary siblings have; (3) `apply_hangul_keyboard_insert` writes
`bubble.original_text` / `bubble.text` on the runtime bubble, but an area's text lives in the
per-frame `area_drafts` buffers committed by `apply_image_area_edits`, so the splice needs a second
write path (or the drafts need to be addressable outside the draw closure). Do not "fix" this by
widening the sticky target's validity — the misdirection above is the reason the target is validated
against the per-frame registry in the first place.

The canvas' own controls («Лента») are a DOCK TAB, not a panel of the canvas' own making. The
canvas owns the tab's identity and body — `CANVAS_RIBBON_TAB` (the literal `"canvas.ribbon"`),
`CanvasView::ribbon_tab_title` (the one lookup of `canvas.ribbon.tab_title`),
`CANVAS_RIBBON_TAB_MIN_SIZE_PX` / `CANVAS_RIBBON_TAB_INITIAL_SIZE_PX`, and
`scene.rs::draw_ribbon_tab_body` (page counter, zoom row, "show bubbles", bubble opacity) — while
the panel it lives in, its position, size and collapsed state belong to the panel dock and are
persisted per program tab. All three canvas tabs declare that one tab from
`CanvasHooks::draw_canvas_overlay_top_left`, i.e. still inside `CanvasView::draw` and therefore
BEFORE `publish_canvas_settings`, so an edit lands in the same frame it is made. `dock_area_rect`
is the shared rule for the area they hand the dock: `canvas_rect` minus
`CANVAS_DOCK_AREA_SCROLLBAR_RESERVE_PX` on the right, so no panel can sit on the vertical
scrollbar.

Its zoom row also carries the canvas-shortcuts hover chip (`canvas.shortcuts_hint.*`),
right-aligned via `egui::containers::Sides` in `draw_zoom_and_shortcuts_row`; the chip lists the
shared viewer actions (`view.*`: zoom, zoom keys, zoom drag, pan, scroll) as action title + CURRENT
binding label from the input registry (`input::CanvasLabels`, rebuilt on a registry revision or
locale change) and is hover-only, so it has no click and no persisted state. `Sides` stretches the row to the full available width, which is exactly what the
pre-dock `Area` could not afford (auto-sized, "available" was the whole screen, and the stretched
row fed its own width back in and grew the panel by one item-spacing per frame — hence the old
`controls_content_width` measurement). A dock body has a finite width, and the dock re-measures a
tab's HEIGHT only: `CollapsiblePanel` reports back the width it was GIVEN, never the drawn one, so
stretching cannot become a size request. When adding a row here, keep that asymmetry in mind — a
row's height is a request, its width is not, which is why the initial width is derived from the
widest row by hand (see the constant's own comment).

Clean overlays enter through `CleanOverlaysModel`. Normal canvas visibility uses the
model's shared visibility flag. A canvas may also set a local clean-overlay visibility
override for UI-only cases such as the typing tab; local overrides must not mutate the
shared model or change cleaning-tab visibility.

Overlay pixels reach a canvas through `OverlayRuntimeState::sync_from_model` (top of every `draw`):
it asks `CleanOverlaysModel::delta_since(synced_overlays_revision)` — non-destructive, so the
Cleaning and Typing canvases both receive every change — and `plan_overlay_sync` decides per changed
page under the same brief lock: re-fetch a cached page, keep a cached page whose model stamp
(`page_change_revision`) still equals the canvas's own last write (`own_write_stamps`; keeps
local-only stamp-preview pixels), or copy nothing for an uncached page (it loads lazily via
`ensure_overlay_for_page_size`). The canvas's own model writes go through
`overlay_runtime::write_own_change`, which records that stamp and advances
`synced_overlays_revision` past the write only when the canvas was fully synced before it; the
lazy load never advances it.

Viewport sync across translation, cleaning, and typing is explicit. `StudioApp` owns the
shared `CanvasViewportSnapshot`, publishes it only from the active canvas after that
canvas is drawn, and applies it only to the canvas being entered. Inactive canvases must
not be scrolled or re-anchored every frame.

The snapshot's horizontal position is strip-independent: `scroll_x_from_center` is the scroll
offset minus the centered offset (`max_scroll_offset_x_for_viewport / 2`) of the publishing
canvas, in screen points at the snapshot zoom; `scroll_y` stays a raw offset (row heights do not
depend on bubbles). Canvases of different tabs lay out strips of different widths (different aside
presence, hidden hints) and a page sits at `(strip - page) / 2` inside its strip, so a raw x would
put the page at a different screen x in each tab, while the offset from center keeps it (up to the
receiver's scroll-range clamp). The receiver's strip width is only known after `draw` rebuilt its
aside presence, so `apply_viewport_snapshot` queues a `PendingScrollOffset::FromCenter` request
that the scene pass resolves AFTER storing that frame's strip widths; every other deferred offset
(an applied focus) is `PendingScrollOffset::Absolute` in this canvas' own scroll-offset space.

`CanvasViewportSnapshot::laid_out` says whether the snapshot's scroll position means anything:
it mirrors `scene.scroll_inner_rect.is_some()`, which is `Some` only after a real scene pass. A
snapshot published by a canvas that was never drawn (the app seeds the shared snapshot from a
fresh `CanvasView`, and a project reload can hand it to another tab before any canvas has laid
out) carries a position derived from the initial zero offset, not a viewed one. `apply_viewport_snapshot` therefore
applies the ZOOM ONLY for such a snapshot and touches neither the scroll offset, nor the pending
zoom anchor / focus, nor the centering state: an unusable snapshot is not a navigation intent and
must not supersede a pending focus or pin the canvas to the left edge for its whole life.

`CanvasView::focus_page` is deferred navigation: it applies the zoom immediately and records
a `pending_focus` request that the draw pass resolves into a scroll offset once the target
page's world rect (and its center, when not passed explicitly) is known — so focusing a canvas
that has never been laid out (e.g. opening a page in a not-yet-visited tab from the page
manager) scrolls on its first frames instead of being silently dropped. Exactly one request is
pending at a time; a newer `focus_page` or `apply_viewport_snapshot` call replaces or drops it.

Source page geometry is separate from source page GPU residency. Scene layout and hit testing use
`PageImageInfo` dimensions supplied by `StudioApp`; `PageTexture` only represents optional tiled GPU
handles for source imagery. NEAREST source textures are materialized lazily while pixel inspection
is active and are dropped outside the active page window.

Pixel inspection has a single DPI-correct trigger: `device_pixels_per_source` (`zoom *
pixels_per_point`) compared against `PIXEL_INSPECTION_MIN_DEVICE_PX`, exposed as
`pixel_inspection_recommended`. The same notion drives NEAREST sampling for source tiles, the clean
overlay, and the cleaning text mask, plus the pixel grid, so a magnified source pixel looks identical
across layers. The grid is drawn in one late overlay pass (`draw_pixel_grid_overlay`), not in base
layers. Overlay and text-mask tile draws viewport-cull tiles against the visible clip rect.

The grid PAINTER itself lives in `pixel_grid.rs` and carries no threshold of its own: whether a grid
is wanted is the caller's policy. The canvas applies the threshold above in
`scene.rs::draw_pixel_grid_on_page` before delegating; the PS editor drives the same painter from a
manual checkbox (keeping the threshold only as a cost guard). Anything else that magnifies page
pixels must reuse `pixel_grid::draw_pixel_grid` rather than grow a second grid.

Directed zoom is anchored in content/world space and clamps the requested horizontal
scroll offset to the current scrollable range.

The scrollable strip (`canvas_row_screen_width_for_content`) is the widest of three demands:
the viewport, the content row (page image plus its aside gutters), and the widest PAGE image
grown by `RIBBON_SIDE_FREE_SPACE_FACTOR` (0.9) of its own width on each side. So the lateral
free space the ribbon can slide into is proportional to the page, not to the viewport — a narrow
webtoon ribbon and a wide manga page get the same freedom relative to their own width — while
the content term keeps a far aside column reachable and the viewport term guarantees that a
strip which already fits creates NO scroll range and is centered by the row inset alone (this is
what keeps zoomed-out content centered). A scroll range still appears before the visible strip
reaches viewport width (as soon as `2.8 * widest_page_screen_width > viewport_width`), so the
zoom anchor keeps its stable X range before the overflow point.

Two coordinate spaces meet here and must not be confused: CONTENT space (world * zoom) and
SCROLL-OFFSET space, which the `ScrollArea` measures from the strip's left edge. They differ by
`viewport_content_inset_x` (the content row is centered inside the strip). Every content-space
abscissa turned into a scroll offset passes through that inset and is clamped to
`[0, max_scroll_offset_x_for_viewport]` — both `scroll_offset_for_zoom_anchor` and
`try_apply_pending_focus` do so, which is what makes focusing the center of the widest page land
on exactly the centered offset.

Horizontal centering is a one-shot with a delayed latch (`HorizontalCenteringState`). Page sizes
arrive asynchronously, so the strip widths grow over the first frames; latching on the first
frame would center the canvas on the smallest geometry of the session and never correct it. The
canvas therefore keeps re-centering while the geometry is PROVISIONAL — some project page has
neither a resolvable size nor a `SourcePageLoadState::Failed` verdict — and latches for good as
soon as the geometry settles. It also latches immediately, and permanently, on any competing
intent: an offset read back that is not the one the canvas requested (a user scroll), a laid-out
snapshot restore, or an applied page focus.

The "user scroll" verdict is only valid against a frame in which the canvas actually requested an
offset, so two kinds of frame are skipped whole — one with an unusable viewport width (`<= 1.0`,
a collapsing dock layout or an unsized canvas rect) and a provisional one whose strip fits the
viewport (no scroll range to request). Both forget the pending request instead of latching:
comparing the next read-back against a request that was never made would misread egui's own clamp
as a user scroll and pin the ribbon to the left edge, which is precisely the failure being fixed.
The centering reads its viewport width from `scene.scroll_inner_rect` (falling back to
`canvas_rect` on the very first frame), the same source as the other two space mappings.

Strip-width compensation. The gutters are reserved only for pages with an aside-displayed bubble,
so the strip width also changes with the first / last aside bubble of the chapter, focus-mode
Aside selection, `show_bubbles`, `aside_second_column`, bubble width and `aside_scale_pct`. A page
sits at `(strip - page) / 2` and egui keeps the absolute offset, so without help every page would
move by half the change. The scene pass therefore keeps the previous pass' `StripLayoutStamp`
(strip screen width, zoom, viewport width) and, when ONLY the strip width changed, requests
`compensated_scroll_x`: the offset relative to the centered offset is preserved, clamped to the
new range (requesting the clamped value directly also avoids egui's one-frame late clamp). It is
the LAST candidate of the request chain (zoom anchor, pending scroll request, centering win) and
runs only while the centering is `Latched` and no page focus is pending: while `Live`, the
centering owns the offset and an unrecorded request would be misread as a user scroll. Zoom
changes and viewport resizes are deliberately not compensated here.

## Crate boundary
`ms-canvas` sits ABOVE `ms-models` / `ms-project` / `ms-widgets` and BELOW the tabs. The
`CanvasHooks` trait is DECLARED here and IMPLEMENTED by the tabs, so the dependency points down
only: this crate must never name `tabs`, `studio` or `launcher` (that would be a dependency cycle).
The binary re-exports the crate as `crate::canvas`.

What the tabs consume is therefore the crate's PUBLIC surface, not a `pub(crate)` one:
`ViewTransform`, `pixel_grid` (the PS editor paints the same grid from its own viewport),
`pixel_inspection_recommended_for`, `parse_image_text_areas` / `ImageTextArea`,
`save_canvas_settings_to_{user,project}_file`, `declare_ribbon_tab` / `dock_area_rect` and the
`CANVAS_RIBBON_TAB*` constants. Keep additions to that surface deliberate.

`CanvasHooks` (declared in `lib.rs`; every method has a no-op/`false`/empty default) is the ONLY
extension point for tab behaviour:

| Area | Methods |
|---|---|
| Page overlays | `draw_canvas_mask_overlay_on_page`, `draw_canvas_overlay_on_page`, `draw_canvas_overlay_top_left` (tab panels + panel dock) |
| Bubble cards | `has_bubble_header`, `build_bubble_header`, `readonly_aside_header_width_hint`, `build_bubble_footer`, `on_bubble_action`, `on_bubble_merge_refused` |
| Bubble visibility / status | `should_hide_on_top_bubble`, `should_hide_aside_bubble_line`, `bubble_status_style` |
| Page context menu | `draw_canvas_page_context_menu`, `suppress_canvas_page_context_menu`, `page_menu_create_bubble_shortcut` (the tab's create-bubble binding text; the canvas names no tab action) |
| Gestures / scrollbar | `on_page_click`, `canvas_scrollbar_marks` |

Bubble status borders: the rules live in `SharedCanvasSettings` (edited only in the studio settings
«Лента» pane), are evaluated by the GUI-free `ms_config::bubble_status` model and reach the canvas
through the tab's `bubble_status_style`; the border is painted by `ms_widgets::bubble_status`.

`canvas_defaults_agree_across_the_three_mirrors` lives at the bottom of `types.rs`, next to
`CanvasState::default` — the only one of the three canvas-default mirrors reachable from a crate
this high (the other two are in `ms-project` and `ms-models`, both below it). All three take their
13 layout fields from the `ms-project` layout table (`BASE_BUILTIN.factory()`); here the one
`CanvasLayout` -> `CanvasState` mapping is `CanvasState::with_layout` (`types.rs`), which both
`CanvasState::default` and `canvas_state_from_project` build on.

## Files and submodules
- `lib.rs`: public facade, hook trait, render orchestration, and synchronization with
  shared models.
- `scene.rs`: page strip layout, viewport interaction, page hit-testing, and the canvas' own
  viewport UI (`draw_ribbon_tab_body` — the «Лента» dock tab's body — and the bottom hint).
- `overlay_runtime.rs`: clean overlay CPU/GPU runtime state, background preparation, and
  local/shared visibility state.
- `bubble_runtime.rs`: runtime bubble state, model synchronization, undo/redo, and clipboard.
- `bubble_action.rs`: `BubbleSnapshotOp`, the `ms-actions` `ReversibleAction` behind bubble undo/redo
  (full before/after snapshots; see "Bubble undo/redo" below).
- `bubble_aside_ui.rs`: aside bubble column layout and interactions. Layout runs as
  `build_aside_desired_slots` (measure) -> `pack_aside_slots` (pure vertical packing) ->
  `draw_aside_slots`. `draw_aside_side` picks single- or two-column layout per side: with
  `CanvasState::aside_second_column` on and enough free span for both columns plus gaps to stay
  inside the viewport, a side splits into near/far columns. Distribution is near-priority
  (`split_near_priority`): isolated bubbles stay near, only overlapping clusters split alternately
  near/far. Columns are equal width (min width, hugging the ribbon, when stretching is off; up to
  max width when on). Far links stay roughly horizontal while the near column packs invisible spacers
  at far anchor heights so its cards spread and far links thread the gaps.
- `bubble_on_top_ui.rs`: on-page bubble widgets, focus controls, move, and resize handling.
- `bubble_merge.rs`: the bubble menu's "merge with previous / next": neighbour rule, text join, the
  menu section and the drain (see "Bubble merge" below).
- `bubble_index.rs`: the frame-scoped `id -> position in ProjectData::bubbles` index
  (`FrameBubbleIndex` on `CanvasView`, reset at the start and end of `draw`, built on first use)
  shared by the aside measure / draw passes and the on-top pass. Rebuilt per frame, never cached
  across frames (the bubbles `Arc` is mutated in place and its address can be reused);
  `BubblePositions::resolve` never returns a bubble with another id.
- `settings.rs`: canvas settings snapshots and persistence worker. Its `user_config.json` half writes
  through `config::update_user_config_file` (the serialized read-modify-write boundary), never a bare
  `fs::write`: this worker runs off the GUI thread and an unlocked read-modify-write here could drop
  the ORT SIGILL guard marker written concurrently under the same lock. Its title `settings.json`
  half goes through `ms_docstore::update` for the same reason: the mutator edits only the canvas
  keys (the `canvas` object plus the legacy mirrors and `composition.method`), so it cannot revert keys other writers (translation tab, spellcheck words) own.
  Scope split: the title half writes the whole per-title LAYOUT (`ms_project::CanvasLayout`, all
  `JSON_KEYS`) plus the marker `canvas.layout_per_title = true` (which makes the reader take the
  layout from the title alone) and a legacy root mirror of the display types and focus for older
  builds; the user half writes only the cross-title preferences (status rules, page cache, status
  display, hint default). The preset SELECTION (`canvas.layout_preset`) is not written here: the
  Settings pane's saver owns it.
  It also owns the pure conversions: `canvas_state_from_project` (project `CanvasSettings` ->
  `CanvasState`: legacy `bubble_type` resolution, enum normalization, no clamping),
  `shared_settings_from_state` (the one owner of the `CanvasState` -> `SharedCanvasSettings`
  mapping; `CanvasView::canvas_snapshot` delegates to it) and their composition
  `shared_canvas_settings_from_project`, the seed of `BubblesModel`'s canvas settings. Callers
  outside the crate use these instead of spelling either struct literal; a test pins the
  composition to the studio's former field-by-field seeding.
  `CanvasState::bubble_order_mode` (rule: `ms_project::bubble_order`) travels this path too, as a
  per-title parameter deliberately outside the 13-field layout set: no layout preset owns it and
  Settings has no control for it (the pane still republishes it unchanged in its whole snapshot).
  The Translation tab's Composition panel switches it inside the overlay hook. Its one key outside
  `canvas` is `composition.method`, the key titles already stored, so the project writer sets
  only that key of the `composition` object and the Translation tab's section writer never
  writes it. No `canvas.*` key or default exists: the defaults backfill runs before the settings
  reader and would flip `order` titles to `height`.
- `helpers.rs`: stateless geometry, image, and text helper functions.
- `pixel_grid.rs`: the ONE per-source-pixel inspection grid, shared with `tabs::ps_editor`
  (`pub(crate)` for that reason). `pixel_grid_spans` is pure geometry (clip-bounded, unit-tested);
  `draw_pixel_grid` emits one `Painter::line_segment` per line — never a polyline, which
  `tessellate_path` would blur. Gate-free by contract; see the file header.
- `types.rs`: passive DTOs and runtime payload types.
- `input.rs`: the canvas' side of the unified input system (`ms-input`): declarations, contexts,
  view id, chip label snapshot, gesture / menu helpers, the zoom laws. See "Input".
- `touch.rs`: the canvas side of finger gestures (`touch_owner_id`, surface publication with the
  tab's drag regions, applying `TouchNavigation`, the tap / long-press / region-drag hand-offs, the
  long-press feedback ring, `context_menu_open_pos`); see
  "Touch gestures".
- `view_transform.rs`: `ViewTransform` world<->screen affine map (`screen = world * scale + translation`).
  The `ScrollArea` allocates the page strip and owns scrolling; each page's authoritative screen
  `image_rect` and its `page_in_view` visibility come from this transform: `reserve_canvas_page_frame`
  establishes one per-frame transform from the first laid-out page (`scale == state.zoom`) and maps
  every page through `world_rect_to_screen`. A once-guarded equivalence check warns if the
  transform-derived rect drifts >0.5px from the allocated rect.
- `workers.rs`: background worker startup for overlay preparation, autosave, and settings.

## Input
The canvas reads NO key, modifier or wheel binding itself: the studio's `InputRouter::begin_frame`
decides everything before any tab draws (sole wheel exception: the capture-area wheel forwarding
below, which applies egui's own leftover scroll delta, never a binding), and `CanvasDrawParams::{input, input_registry}` hand the frame and
the registry to `draw` (`input_frame` holds the frame for the pass).
- **Declared here** (`input::declarations`, scope `Canvas`, registered once by the studio):
  commands `canvas.bubble.undo` (Ctrl+Z), `redo` (Ctrl+Shift+Z / Ctrl+Y), `duplicate` (Ctrl+D),
  all under `Context(canvas.editable)`; fixed read-only rows `canvas.bubble.{copy,cut,paste}` (the
  platform's clipboard chords: egui-winit turns them into `Event::Copy/Cut/Paste`, which
  `bubble_runtime.rs::capture_clipboard_events` still reads); gestures, LEFT button unless noted:
  `canvas.bubble.select` (click) / `menu` (RIGHT click) / `drag` on `canvas.bubble.body`,
  `canvas.bubble.move` on `.move_handle`, `move_rect` on `.rect`, `resize` on `.handle`,
  `canvas.image_area.{move_rect,move,move_anchor,resize}` on `canvas.image_rect` /
  `canvas.image_area` / `.anchor` / `.handle`, `canvas.page.click` (click) / `menu` (RIGHT click)
  on `canvas.page`. Drags and the page menu need `canvas.editable`; select, the bubble menu and the
  page click also serve read-only canvases.
- **Target priorities** (higher wins among hit candidates): bubble handle 90, image-area handle 85,
  image-area anchor 84, image area 83, image rect 82, move handle 80, bubble rect 75, bubble body
  60 (the on-top body AND the aside card: one gesture binds one target), page 10; `view.surface`
  0 is the view set's canvas-wide target. They replace the hand-written "skip the red rect over a
  handle / area / anchor" guards: a widget passes its candidates with hit flags to
  `InputFrame::gesture_for` (`CanvasView::drag_hit_among`).
- **Contexts the tab publishes** (`CanvasView::input_contexts`, forwarded by every canvas tab's
  `StudioTab::input_contexts`): `canvas.editable` while `editable`. The `view.*` set is not gated
  by any canvas context: every viewer (this canvas, the advanced-recognition window, the Cleaning
  editor window, each publishing its own surface) acts only on input focused on ITS view, and the
  zoom commands need a view focus (`Condition::ViewFocus`), so a tab without a viewer (PS editor)
  keeps those keys. A Typing layer rotates with Ctrl+wheel through its own Sub-scope axis, which
  shadows `view.zoom` while it is active.
- **Read from the frame** (`apply_input_frame`, before the scene pass): the history commands; the
  zoom commands at their focus (the pointer on this view, else this primary view's centre); the
  `view.zoom` axis at the pointer, one sample per source (`input::zoom_axis_factor`: ×1.1 per
  wheel notch, `exp(delta)` for a pinch); the `view.zoom_drag` claim of this view
  (`input::ZoomDrag`: followed only from its `Started` frame, horizontal movement,
  `input::zoom_drag_factor`, until the button or the zoom modifier is released); `view.pan`
  (`begin_canvas_frame`: `DragScroll::Always`); wheel scrolling is off while the zoom modifier is
  held over the view or a zoom drag runs.
- **View lock under a claim** (`claim_locks_view`): while any other claim runs on this view (a
  Cleaning stroke / selection / press action, a Translation OCR or crop rectangle, the Typing
  create rectangle — all in screen positions) the canvas applies no zoom (keys, axis, finger
  pinch: a pinch pans) and no wheel scrolling, so the page never moves under the gesture. One
  rule for every tab; no tab blocks the canvas itself.
- **Bubble widgets lock** (`bubble_widgets_locked`: a zoom drag runs or `view.pan` is held): every
  bubble widget, card, handle and image-area part senses hover only, so a Space+drag that starts
  on a bubble pans instead of moving it, and no handle resizes during a zoom drag.
- **View surface** (`publish_view_surface`, end of `draw`): `ViewId` content-named from the scroll
  salt (`input::view_id_for`), rect = the canvas rect, holes = the bottom hint, the Hangul window
  and the scrollbars (so no canvas-wide gesture arms over a scrollbar and it stays draggable with
  a Cleaning brush active), `capture_layer`, `primary`, and the touch owner.
- **Capture area** (`draw_capture_area`): a full-canvas `click_and_drag` `Area` raised only while
  `InputFrame::canvas_wide_armed(view)` and `view.pan` is NOT held (a Space+drag press must reach
  the `ScrollArea`), so the press the router claims reaches no widget. It is on `Order::Background` on purpose: above the central panel's
  root layer, below dock panels / popups / windows (they keep their clicks), and code that treats
  a non-background layer under the pointer as occlusion (Cleaning strokes, Typing deselect) still
  sees bare canvas.
- **Wheel under the capture area** (`scene::forward_wheel_hidden_by_capture_layer`, right after
  the scene `ScrollArea::show`): egui scrolls a `ScrollArea` by wheel only when the topmost layer
  under the pointer is its own, and the capture area is on top while raised AND one frame after
  it is lowered (egui counts last frame's areas as visible). Hover alone arms a plain canvas-wide
  drag (Cleaning Замазка / Штамп / Заплатка), held modes arm the others (Translation OCR / crop,
  Typing create, Cleaning select), so without help the plain wheel would not scroll there. When
  egui reports the capture layer as the top layer at the pointer and the canvas' wheel scrolling is
  not suppressed (`CanvasFrameParams::suppress_wheel_scroll`: claim lock, zoom modifier, zoom
  drag), the canvas replays egui 0.36.2's wheel branch on the stored `scroll_area::State`: same
  bounds and per-axis consumption, so the offset matches a bare `ScrollArea` exactly (pinned by
  the `scene` wheel tests). The delta it reads is already post-router (owned axes such as
  Shift+wheel brush size or R+wheel stamp rotation are zeroed) and folded by egui (Shift ->
  horizontal; a Ctrl wheel is zoom and leaves no delta). The trigger is egui's layer fact, not a
  copy of the raise rule. Known difference: a nested `ScrollArea` inside the scene under the
  pointer is not scrolled first, the canvas strip is (the canvas-wide gesture owns that spot).
- **Menus** open through the one canvas menu path (`ms_input::touch::context_menu_popup`) from the menu
  gestures or egui's long touch on a touch hole; a secondary click the menu binding does not own
  skips the popup for that frame (`CanvasView::bubble_menu_popup` / `page_menu_clicked`).
- **Widget-owned, not bindings**: the primary press that selects a bubble at once (on-top body,
  aside card, the `OnTopFocusMode::Aside` pre-pass), text editing in the bubble fields, the card
  drag refusal while any widget has keyboard focus, buttons (translate, delete, add area), the
  ribbon tab widgets, the scrollbars, the bottom-hint arrow and the Hangul keyboard.
- **No per-tab input adapters**: tab behaviour reaches the canvas only as declared actions, claims,
  contexts and `CanvasHooks`; the canvas exposes no zoom / scroll / drag blocking setters.
- **Touch alternatives**: the touch surface's `long_press_selection` is on exactly while the router
  would claim a long-press drag for a declared touch binding (`touch_selection_available`); the
  drag then reaches the tab as that claim.

## Touch gestures
The finger decision is owned by `ms_input::touch` (shell raw-input hook); the canvas is a
consumer and never reads `Event::Touch` or `multi_touch()` itself.
- **Owner id**: `CanvasView::touch_owner_id()` = `Id::new(("ms_canvas.touch_surface",
  scroll_area_id_salt))` — content-named, distinct per tab canvas. Tabs pass it to
  `ms_input::touch::publish_capture_layer` for their capture overlays.
- **Surface** (published last in `draw`): `scroll_inner_rect`, holes = on-top hit rects ∪ aside
  card hit rects (`scene.aside_card_hit_rects`, collected next to the card hit response) ∪ the
  scrollbar rects ∪ the bottom-hint rect ∪ the small bubble handles (`scene.handle_hit_rects`:
  rect resize handles, image-area resize handles and movable anchors, each grown by egui's
  `interact_radius`, collected next to their `ui.interact` through `note_touch_handle_hole`).
  Windows and dock panels are not holes: they are on non-background layers, which the router
  never claims on. The large image-bubble rects and text areas are NOT holes: a finger there pans.
  `long_press_selection` follows the router (see "Long-press selection").
- **Navigation** (`apply_input_frame`, after the zoom paths): `take_touch_output` runs every
  frame (it also schedules the long-press repaint). `apply_touch_navigation` captures
  `capture_pending_view_anchor(prev_centroid, centroid)` at the OLD zoom, then multiplies the zoom
  (clamped to `CANVAS_ZOOM_MIN..=CANVAS_ZOOM_MAX`); while a claim locks the view only the pan applies. A
  zoom anchor already recorded this frame wins and the finger delta of that frame is dropped. The
  wheel zoom anchor is the `prev == new` case of the same capture (pinned by
  `zoom_anchor_capture_matches_frozen_characterization`). The router's axis lock and the fling
  after a locked lift arrive as ordinary navigation frames (a fling frame has `touches == 0` and
  asks for the next frame itself), so the canvas has no kinetic state of its own.
- **Tap**: `touch_tap()` returns this frame's `TouchOutput::tap_at` (stored by `apply_input_frame`,
  valid from `draw`'s input step on). The canvas acts on no tap. A tab may use it only where a mouse
  click OUTSIDE something dismisses or commits it (the Typing create editor) and to select /
  deselect its own layers (the Typing text layers); bubble placement, aside selection,
  Translation line presses and Cleaning/PS tools stay mouse-only.
- **Long-press menu**: `scene.touch_long_press_at` reaches `handle_canvas_page_interactions`;
  `touch::context_menu_open_pos` picks the secondary-click position or, failing that, the
  long-press point inside the row, and both go through `canvas_context_menu_target_at` and the same
  gates (`zoom_drag_active`, `suppress_canvas_page_context_menu`). The
  menu is drawn with `ms_input::touch::context_menu_popup(response, long_press)` — never
  `response.context_menu`, which anchors at a hover position a finger does not have. The armed
  long-press draws a ring (`draw_touch_long_press_feedback`) while the finger is held.
- **Long-press selection**: the canvas page row has no selection drag of its own; every one lives
  in a tab (Translation OCR / image-crop rectangles, Typing create rectangle, Cleaning strokes and
  region tools) as a declared `Touch(LongPressDrag)` gesture binding on `view.surface`. The router
  claims the finger's drag for it (`InputFrame::claimed`, the same claim a mouse drag gives) and
  the canvas only publishes `long_press_selection` while such a binding would match.
- **Drag regions**: a tab with an object a finger drags WITHOUT a hold (Typing: the selected text
  layer) adds its outline every frame with `add_touch_drag_region(Vec<Pos2>)` (one-frame, drained
  by the surface publication into `TouchSurface::drag_regions`) and reads the finger's drag from
  `touch_region_drag()` — a channel of its own, never a long-press selection claim. The canvas does nothing with either.
- **Tab object menus**: `touch_long_press_at()` exposes the lift point. A tab that opens its own
  object's menu for a long-press answers `suppress_canvas_page_context_menu` for that press (the
  page menu runs BEFORE the top-left hook in the same frame, so it must decide from the armed
  point of earlier frames; Typing: `tab/touch_layers.rs`) and opens the object menu with
  `context_menu_popup(response, Some(point))`.

## Contracts and invariants
- Do not block the GUI thread with image decoding, disk I/O, long computation, or worker waits.
- Do not hold shared model locks while rendering, calling hooks, or doing heavy work.
- Keep page pixels, scene coordinates, screen coordinates, and UV coordinates explicit.
- Current page (`current_page_idx`, `scene.rs::CurrentPageTracker`) = the laid-out page under the
  viewport center line; center in a gap -> the page above; above the first page -> first page.
- Overlay buffers and masks must validate width, height, and buffer length before use.
- Shared visibility changes belong in `CleanOverlaysModel`; tab-local visibility must stay
  inside the specific `CanvasView`.
- `synced_overlays_revision` must never jump past a change the canvas has not applied: set it to
  `delta.revision` after applying a delta, or through `write_own_change` after an own write. A
  direct `= locked.revision()` hides foreign edits (PS editor, undo, the other canvas) forever.
- Canvas scroll areas need per-instance egui ids. Cross-tab viewport sync must go through
  `CanvasViewportSnapshot`, not shared egui `ScrollArea` memory.
- `CANVAS_RIBBON_TAB` (`lib.rs`) is the ONE definition of the controls tab's identity, and the
  canvas does NOT own the panel it is drawn in. The canvas also owns the tab's DECLARATION
  (`declare_ribbon_tab`), so the three call sites cannot drift. It owns no DEFAULT ARRANGEMENT:
  every canvas program tab declares tabs of its own, and a default layout is the dictionary its
  stored tab keys are resolved against, so each builds its own
  (`translation_default_dock_layout`, `cleaning_default_dock_layout`, `typing_default_dock_layout`)
  and all three give the ribbon panel the same id and left-edge anchor. A tab that wants to
  place other floating UI under that panel asks the DOCK for the rect
  (`PanelDockOutput::tab_rect(CANVAS_RIBBON_TAB)`), which answers for the MAIN window alone: it is
  `None` while the tab is hidden AND while the user keeps it in a detached sub-window, whose rect
  lives in that window's own coordinate frame. Both are "not on screen" and must not be
  approximated. The dock output only exists after the dock has run, so a surface drawn earlier in
  the same hook necessarily uses the PREVIOUS frame's rect (translation's two text-detector edit
  boxes do exactly that).
- The canvas never touches `PanelDockState`. It only CARRIES the app-owned borrow from
  `CanvasDrawParams::panel_dock` into `CanvasHooks::draw_canvas_overlay_top_left`, which is where
  every canvas program tab runs `PanelDock::begin … end`. Running the dock there — rather than
  after `CanvasView::draw` returns — is what keeps a «Лента» edit ahead of
  `publish_canvas_settings`. It decides NOTHING about z-order: within one `Order` egui keeps a
  persistent layer list and re-sorts it stably each pass, so creation order inside the frame is
  irrelevant; a layer rises only when `Area::begin` finds it was not visible last frame
  (`egui-docs/06-overlays.md` §1.1), and only within its own order. The canvas' capture area is on
  `Order::Background` (`input::capture_layer_for`), always below the dock's `Order::Foreground`
  panels, so raising it never takes a click meant for a panel.
- The canvas does NOT load fonts. Bubble text is drawn with the egui family named by
  `helpers::BUBBLE_TEXT_FONT_FAMILY_NAME`, which is an alias of
  `crate::ui_fonts::BUBBLE_TEXT_FAMILY_NAME`; the chain behind that family is installed once
  per window by `crate::ui_fonts` from `fonts/ui`. `helpers::bubble_text_font_id` still
  degrades to the default family when nothing is bound yet, so the canvas stays correct
  during the frames before the background font loader finishes.
- It does, however, TRIGGER the extended tier. The studio arms `fonts/ui/ext` instead of
  loading it, so `bubble_aside_ui.rs` / `bubble_on_top_ui.rs` offer every bubble string they
  are about to draw to `crate::ui_fonts::ensure_covers` (once per card, where the strings
  are already in hand); the first character the chain cannot draw starts the background
  install. The call is idempotent and returns on a single atomic load once the question is
  settled, so it stays on the per-frame path. Keep these call sites to the places that
  actually draw chapter text — the point is a real coverage question, not a broadcast.
- The page strip in `scene.rs` deliberately zeroes the ambient `item_spacing` while
  allocating page rows so screen tops stay linear in world space and the `ViewTransform`
  (`screen = world*scale + translation`) can reproduce them. Inter-page gaps come only from
  the explicit `edge_margin`/`page_spacing` settings, never from theme spacing. The spacing
  is restored before drawing aside/on-top bubbles, whose inner widgets inherit the ui style.
- `CanvasHooks` callbacks must stay lightweight and must not mutate shared models while canvas
  locks are held. Use typed canvas APIs or tab-owned worker/event channels for heavier work.
- Vertical-scrollbar marks are tab-owned. After `draw_canvas_scene` lays out the strip,
  `lib.rs::render_scrollbar_marks` asks the active tab via `CanvasHooks::canvas_scrollbar_marks`
  (default none) and paints the returned marks onto the native vertical bar with
  `widgets::paint_marks_on_bar`, then re-draws the handle on top so it stays visible. The
  `egui::ScrollArea::both` engine is untouched (both axes scroll natively). Tabs position marks in
  content space via `CanvasScrollbarContext::content_y` (`world_y * zoom` from
  `scene.page_world_rects`); the canvas owns geometry, the tab owns mark content. The hook runs
  every frame the bar exists, so a tab caches what it derives from the bubbles: the context gives
  it the cache keys — `bubbles_key()` (`HookBubblesKey`: the `ProjectData::bubbles` allocation, held
  and compared by `Arc::ptr_eq`, plus `hook_bubbles_revision`; a revision alone is not enough, the
  model can move before the studio hands the canvas the new `ProjectData`) and `page_layout_key()`
  (every page's world top and height) — and the zoom-independent `world_y` +
  `content_y_from_world`, so a zoom does not invalidate world-space positions. Marks themselves
  (`FnOnce` callbacks) are rebuilt per frame.
- Bubble persistence is routed through `BubblesModel` saver tasks; canvas runtime should keep
  unsaved runtime edits explicit until they are flushed to the model.
- The overlay autosave pass schedule is the project's `AutosaveGate` when one is passed to
  `spawn_overlay_autosave_thread(.., Some(gate))` (a pass when the gate epoch moves, checked on each
  ≤1 s control slice; the model's dirty set is the held state), else a fixed 30 s interval.
- The overlay autosave is driven by `OverlayAutosaveControl` (`workers.rs`): a pass is
  admitted and marked `writing` under the control lock, `pause_blocking()` waits out an in-flight pass
  and blocks new ones until its guard drops, `request_stop_now()` exits without writing (a cancelled
  pass restores its snapshots), `request_flush_and_stop()` runs one final pass then exits. The owner
  joins the thread before structural page operations, the discard delete, and teardown; no autosave
  writer may survive a page-index transaction or a staging delete. Never block on it from the GUI.
- Bubble undo/redo is delegated to the generic `ms-actions` engine
  (`bubble_runtime.rs::bubble_history: ActionHistory<BubbleSnapshotOp>`; the op lives in
  `bubble_action.rs`). It is a behavior-preserving FULL snapshot op, not a field-level patch:
  each op holds `Arc<Vec<Bubble>>` before/after snapshots and reverses by `BubblesModel::reset`.
  Mutation is observer-style — the call site mutates the model directly, then history is recorded.
  `capture_bubble_history_before_mutation` stages the pre-mutation snapshot + revision in
  `pending_history_before`; the next capture (or an undo/redo) finalizes it into a recorded op via
  `finalize_pending_history`, using the then-current state as the mutation's `after`. Recording is
  deduplicated by revision (monotonic, bumped per mutation): a staged snapshot whose revision still
  matches the current model produced no mutation and records nothing, so one gesture is one op. The
  engine enforces the `BUBBLE_HISTORY_LIMIT` cap and truncates the redo branch on a fresh record.
  `flush_bubble_upserts_to_model`
  debounces positional model writes while a continuous drag/resize gesture is active
  (`aside_drag_state` / `on_top_drag_state` / `active_rect_handle` / `active_area_handle`): the
  runtime bubble still follows the pointer each frame, but the model is written only on release,
  so one gesture yields exactly one undo entry and one model commit. Gesture-end handlers must
  re-insert the dragged id into `pending_upsert` so the final position commits. If the dragged
  widget stops being rendered mid-drag (its page scrolls fully off-screen) egui never delivers
  `drag_stopped()`, so the per-frame `lib.rs::commit_lingering_drag_gestures_on_pointer_up`
  fallback (run in `draw` after the scene pass, only when the primary pointer is up) is the
  data-loss guard: it routes aside/on-top drags through `finish_*_drag` and mirrors the rect/area
  handle `drag_stopped` paths (`pending_upsert.insert` + clear `active_*_handle`). It is the single
  source of truth for that commit and is skipped for a normally-finishing gesture, which already
  cleared its state before the fallback runs, so each gesture commits exactly once.
- `runtime_fingerprints` means "the model record this runtime already reflects". The history apply
  (`apply_bubbles_history_snapshot`) and the pull (`sync_runtime_from_bubbles`) skip a bubble whose
  fingerprint matches, so every direct model write of runtime state records the written fingerprint
  through `BubbleRuntimeState::note_model_write` (flush, paste, `extra` patches, MT results, a merge).
  A new write path that skips it brings the failure back: undo reverts the model, the runtime keeps
  the new text, and the next flush writes it back. Undo tests therefore assert the RUNTIME too.
- Bubble merge (`bubble_merge.rs`): an editable canvas' menu offers, for a `Text` bubble only, the
  nearest `Text` bubble before and after it. Other classes are skipped; pages are crossed. The order
  is `CanvasState::bubble_order_mode` through `ms_project::bubble_order` over the model's snapshot,
  which is the composition panel's order; unplaced records are not in it. The menu finds the two
  neighbours in one allocation-free scan per open frame that equals a stable sort. An item with no
  neighbour, a bubble not in the model yet, or a transient conflict (`merge_conflict`: a drag, a
  pending paste or delete on either bubble, one predicate shared with the drain) is disabled. Each of `text` / `original_text` joins on a new line,
  absorbed text first for "previous", last for "next", a blank side adding nothing. The kept bubble
  keeps its id, geometry, type and `extra`. It bypasses `pending_upsert` / `pending_delete` on
  purpose: the regular flush holds a focused bubble back (the menu selects it) while a delete is
  immediate, which would drop the absorbed text from the model and make two undo entries. The menu
  only queues `pending_merge`; `apply_pending_actions` drains it after the scene pass, because a
  card's write-back of its live text runs after its menu command, and before the delete stage. The
  drain re-validates everything (ids, classes, gesture, paste, delete); a refusal is logged, reported
  through `CanvasHooks::on_bubble_merge_refused` (the tab tells the user) and not retried. It flushes pending edits so
  typing keeps its own undo entry, takes ONE history capture and writes through one
  `BubblesModel::merge_into`, then tells the hooks `Delete` for the absorbed id. One undo restores
  both bubbles in the runtime and the model. The translation panel's card menu has no merge.
- Bubble text writes wait `TEXT_UPSERT_DEBOUNCE_SECS` in `pending_text_upsert` (promoted by the
  canvas draw), and the per-frame flush skips locally locked (focused / debounced / pasting)
  bubbles. A persistence point therefore calls `flush_all_bubble_edits_now` instead: it promotes
  every debounced text upsert and writes focused bubbles too (only a pending paste and an active
  drag still wait), with the same one-snapshot undo behaviour and no file I/O. It adopts the
  post-write model revision only when the canvas had pulled every earlier change, so a canvas
  flushed while hidden still pulls the other canvases' edits on its next draw. Canvases write whole
  bubble records without a conflict check (last writer wins), so the studio calls it on every
  canvas whose tab is not active, each frame (a no-op once clean), and on all three — the active
  one LAST — before save-to-project, a page op and the non-discard teardown; DISCARD never flushes.
  `flush_pending_bubble_upserts_now` stays the regular flush for tab-internal calls.
- A canvas whose tab is NOT drawn pulls the shared models only through
  `sync_shared_models_while_hidden(project)` (the pull `draw` does first: clean overlays, bubbles,
  canvas settings by revision, then the deferred remote updates). A tab calls it before applying
  background results through its hidden canvas, and only when the canvas was not drawn in the
  previous frame: it clears the stale per-draw focus marks first, because a bubble focused before
  the tab switch would otherwise keep deferring remote updates and a later whole-record upsert of
  it would carry stale fields over another tab's edit. The edits it is followed by are flushed by
  the studio's per-frame flush of inactive canvases above. It never scrolls or re-anchors.
  `has_pending_bubble_edits()` answers whether a canvas still holds such an unflushed edit (queued
  or debounced upsert of a held bubble, queued delete; `false` without a model): the studio's
  close-time dirty check reads it, because the model's unsaved flag cannot see those edits yet.
- `hook_bubbles_revision()` is a cheap `u64` fingerprint of the bubble set `hook_bubbles_snapshot`
  would build: it folds `BubblesModel::revision()` with the runtime-only set
  (`runtime_bubbles` count + `next_bubble_id`), so a runtime-only, not-yet-flushed bubble bumps it.
  Use it for equality gating between frames, not for ordering.
- `page_bubbles_bucketed(page)` buckets all runtime bubbles of a page into the four
  `(side, type)` aside/on-top columns in a single pass. It is the sole bubble-column scanner;
  consumers read the relevant `(side, type)` column from one bucketed result per page per pass
  instead of re-scanning runtime bubbles once per column.
- HIDDEN HINTS ARE GATED IN ONE PREDICATE: `bubble_runtime.rs::is_runtime_bubble_hidden(&rt)` is
  `class == Hint && !editable && !hint_show_outside`. `editable` is the tab discriminator
  (translation keeps it `true`; cleaning and typing set it `false`). "Hidden" means the bubble does
  not exist for this canvas: not bucketed, not drawn, not hit-testable, not focusable, and NOT
  COUNTED FOR LAYOUT. Any new scan over `runtime_bubbles` that feeds drawing, hit-testing, or
  layout must call the predicate — a scan that forgets it leaks the bubble's existence even without
  painting it. There are exactly three call sites today: `page_bubbles_bucketed` (covers both aside
  columns, both on-top columns, and `focus_candidate_at_scene_pos`), `lib.rs::refresh_page_aside_presence`
  (the aside-gutter reservation read by `scene.rs::canvas_row_width_for_page`; without it a page whose
  only aside bubble is a hidden hint would reserve an empty gutter), and
  `bubble_aside_ui.rs::aside_hit_test` (whose `mounted` flag stays `true` with stale card geometry
  when a shown hint is switched off, so the gate — not `mounted` — is what stops a click from being
  swallowed by an invisible card).
- Neither `BubbleClass::Image` nor `BubbleClass::Hint` is a display type. Both must not resolve
  through on-top display settings: `displayed_bubble_type_for_runtime` forces `BubbleType::Aside`
  and `set_bubble_class_for_bid` pins `bubble_type = Aside` when converting into either class.
  Class-specific metadata belongs in bubble `extra`.
- `bubble_fingerprint_with_hasher` must cover the domain class and every class-specific `extra` key
  the canvas renders or edits (`bubble_class`, `text_areas`, `description`,
  `hint_show_outside_translation`). A change invisible to the fingerprint does not propagate to
  other tabs.
- Per-bubble image caches on `CanvasView` (`image_bubble_meta_cache`,
  `image_bubble_preview_cache`, keyed by bubble id) must be evicted whenever a bubble is fully
  removed. `remove_runtime_bubble` is the single full-removal path and owns that eviction, so
  deleted ids never leak and a reused id cannot serve a stale fingerprint/preview.
- Source page GPU residency is verified manually for now because `egui::TextureHandle` creation
  and eviction require a live GUI context; pure tests should target memory-manager policy instead.
- Clean-overlay memory eviction may drop only reconstructable GPU texture pages (with their prepare
  work). It must not drop `overlay_images`, the prepare work of a pinned (visible) page being
  uploaded, or shared model state.
- Pending clean-overlay GPU work (prepare in flight, prepared tiles, dirty tiles) progresses only
  while its page is drawn (`draw_overlay_on_page`, in view with overlays enabled), so the canvas
  requests a repaint only for pages drawn THIS frame (`OverlayRuntimeState::drawn_pages`); off-screen
  or hidden work never keeps the GUI repainting.
- Render suppression is PER PAGE (`set_overlay_render_suppressed_pages`, set by a tool whose preview
  fully replaces a page's overlay) and suppresses only PAINTING: a suppressed page in view still
  goes through `draw_overlay_on_page` (uploads, `drawn_pages`, repaint while pending), and every
  other page keeps its overlay. A tool retires such a preview at the top of a frame by asking
  `overlay_page_settled(page)` (no pending GPU work, or the page was not processed by the last draw
  so waiting is pointless) and `overlay_page_generation(page)` (moves on every change of the page's
  CPU overlay — own edit, model sync, lazy load, drop; equal readings mean untouched pixels).
- "Settled" must mean "textures show `overlay_images`": a tile changed while a full prepare is
  pending is recorded in `overlay_prepare_superseded` and uploaded from the current pixels when the
  late prepare arrives (never its older snapshot), and a dirty tile the texture lacks requests a
  full prepare when none is pending (a half-built texture would otherwise stay dirty forever). That work is kept, not dropped
  (a finished prepare is reused when the page returns) and resumes on the page's next draw, from
  the current `overlay_images`, so an edit from another canvas or writer still shows. Its memory is
  bounded by eviction: a non-pinned page is reconstructable even with prepare work, its snapshot
  counts the prepared payload's bytes, and evicting it drops the texture together with its prepare
  state and dirty tiles (the next draw re-prepares the whole page). Only a pinned (visible) page's
  prepare in progress is protected.

## Editing map
- To change clean overlay visibility, upload, tiling, or editing runtime, edit
  `overlay_runtime.rs` and the facade methods in `lib.rs`.
- To change page layout, scrolling, zooming, or context menus, edit `scene.rs`.
- To change what the canvas declares, its targets / priorities, its contexts or the chip labels,
  edit `input.rs` (+ the studio golden test `input_registry_golden`); to change how a frame is
  applied (zoom, history commands, capture area, view surface), `lib.rs::apply_input_frame` /
  `draw_capture_area` / `publish_view_surface`.
- To change finger navigation, the touch surface and its holes, or the long-press feedback, edit
  `touch.rs` (the gesture rules themselves are `ms_input::touch`'s).
- To change what the «Лента» tab SHOWS, edit `scene.rs::draw_ribbon_tab_body`; to change how big it
  starts or how small it may get, edit the two `CANVAS_RIBBON_TAB_*_SIZE_PX` constants in `lib.rs`.
  Where the panel holding it sits by default is a per-program-tab decision, and all three tabs have
  their own builder (`translation_default_dock_layout`, `cleaning_default_dock_layout`,
  `typing_default_dock_layout`), because a default layout must name every tab its program tab
  declares. To change how the tab is DECLARED (title, size bounds, body), edit
  `lib.rs::declare_ribbon_tab`, which all three tabs call.
- To change source page GPU residency or NEAREST inspection behavior, edit `scene.rs`,
  `lib.rs`, and the source-page texture owner in `studio.rs`.
- To change how the pixel grid LOOKS or which lines it emits, edit `pixel_grid.rs` — it is shared
  with the PS editor, so a change there is visible in both. To change WHEN the canvas shows it,
  edit `scene.rs::draw_pixel_grid_on_page`; to change the threshold itself, edit
  `PIXEL_INSPECTION_MIN_DEVICE_PX` in `lib.rs`.
- To change bubble editing behavior, start in `bubble_runtime.rs` and the relevant
  bubble UI module.
- To change the merge rule, its menu section or its drain, edit `bubble_merge.rs`.
- To change hint-bubble behavior, edit `bubble_runtime.rs` (`create_hint_bubble_at_pointer_shortcut`,
  `promote_bubble_to_hint`, `is_runtime_bubble_hidden` and its three call sites, the write-back in
  `flush_bubble_upserts_to_model`), `helpers.rs::hint_show_outside_from_extra`, and
  `lib.rs::set_bubble_class_for_bid` (forced aside + class-owned normalization). For the CARD, edit `bubble_aside_ui.rs` (`aside_visible_groups`,
  `estimate_aside_body_height`, and the `show_hint_text` field in the card body) — the estimator and
  the card body must change together. The footer content is tab-owned
  (`tabs/translation/tab.rs::build_bubble_footer`). The default for new hints is a canvas setting
  (`CanvasState::hint_show_outside_default`, edited in `src/tabs/settings/canvas_ribbon.rs`).
- To change the Hangul keyboard wiring (panel open/close, the sticky insert target, live caret
  capture, the text splice), edit `bubble_runtime.rs` (`open_hangul_keyboard_session`,
  `apply_hangul_keyboard_insert`, `hangul_insert_splice_range`, the `hangul_target` eviction points);
  for the window itself, its default position, the no-target warning, or its input occlusion, edit
  `lib.rs::draw_hangul_keyboard_panel` and `scene.canvas_hangul_keyboard_rect`. The keyboard
  content is a general-purpose widget and lives in `crates/ms-widgets/src/hangul_keyboard.rs`.
- To change canvas hook contracts, public runtime DTOs, or persisted canvas settings, start in
  `types.rs`, `lib.rs`, and `settings.rs`.
- To change background preparation or settings-save threading, edit `workers.rs` and the caller
  runtime module that owns the channel.
