/*
File: crates/ms-tab-ps-editor/src/tests.rs

Purpose:
Unit tests of the crate root and its split-out children (`#[cfg(test)] mod tests;` in `lib.rs`):
overlay pointer gate, marquee dashing, compositing, dock defaults, layers-panel selection, band moves,
clean write-back, undo and the effects recenter math.

Notes:
Pure: no files, no GPU. Reaches crate items through `use super::*`.
*/

use super::*;
use crate::layers_panel::{group_row_is_selected, row_is_selected, selectable_row_order};
use crate::raster_effects::effects_recenter_offset;
use layers::LayerStack;
use std::collections::BTreeSet;

/// The canvas rect the overlay-gate tests position their pointer inside.
const OVERLAY_RECT: Rect = Rect {
    min: Pos2::new(0.0, 0.0),
    max: Pos2::new(100.0, 100.0),
};

/// The plain case: bare canvas, no gesture — the preview follows the cursor.
#[test]
fn the_overlay_follows_the_pointer_on_bare_canvas() {
    let p = Pos2::new(10.0, 10.0);
    assert_eq!(
        overlay_pointer(Some(p), OVERLAY_RECT, false, false),
        Some(p)
    );
}

/// The reported bug: hovering a floating dock panel with no gesture running must HIDE the tool
/// preview, not merely stop it from acting. `rect.contains` alone cannot do this — the canvas
/// is the full-area background, so a panel's pixels are inside the canvas rect.
#[test]
fn the_overlay_is_dropped_over_a_panel_when_no_gesture_runs() {
    let p = Pos2::new(10.0, 10.0);
    assert_eq!(
        overlay_pointer(Some(p), OVERLAY_RECT, true, false),
        None,
        "a preview must not be painted under a floating panel"
    );
}

/// The other half of the rule, and the reason the in-flight term is asked of the TOOL: a
/// gesture that legitimately started on bare canvas keeps its preview while it is dragged over
/// a panel, exactly as a pan started on bare canvas survives the crossing.
#[test]
fn a_gesture_in_flight_keeps_its_overlay_over_a_panel() {
    let p = Pos2::new(10.0, 10.0);
    assert_eq!(
        overlay_pointer(Some(p), OVERLAY_RECT, true, true),
        Some(p),
        "a preview dragged over a panel by a running gesture must stay visible"
    );
}

/// The occlusion gate is added to the rect filter, never substituted for it: a pointer outside
/// the program-tab area has nothing to preview, in flight or not.
#[test]
fn the_overlay_still_requires_the_pointer_inside_the_canvas_rect() {
    let outside = Pos2::new(200.0, 10.0);
    assert_eq!(
        overlay_pointer(Some(outside), OVERLAY_RECT, false, false),
        None
    );
    assert_eq!(
        overlay_pointer(Some(outside), OVERLAY_RECT, false, true),
        None
    );
    assert_eq!(overlay_pointer(None, OVERLAY_RECT, false, true), None);
}

/// The default arrangement is what the dock is handed on a first run AND the dictionary
/// `panel_dock::persist` resolves stored tab keys against, so it must be well-formed and must
/// name every tab this program tab can declare — a tab missing here would be dropped from the
/// user's stored arrangement on every load.
#[test]
fn the_default_dock_layout_places_the_seven_ps_editor_panels() {
    let layout = ps_editor_default_dock_layout();
    assert_eq!(layout.validate(), Ok(()));
    assert_eq!(layout.panels().len(), 7);

    let declared: BTreeSet<TabId> = layout
        .panels()
        .iter()
        .flat_map(|panel| panel.tabs.iter().copied())
        .collect();
    let expected: BTreeSet<TabId> = [
        PS_EDITOR_MAIN_TAB,
        PS_EDITOR_TOOLS_TAB,
        PS_EDITOR_ACTIVE_TOOL_TAB,
        PS_EDITOR_HOTKEYS_TAB,
        PS_EDITOR_LAYERS_TAB,
        PS_EDITOR_CORRECTION_TAB,
        // The active tool's own panel is normally hidden, but it is still DECLARED every frame,
        // so it must be named here: `panel_dock::persist` resolves stored tab keys against this
        // layout and would drop it from the user's arrangement on every load.
        PS_EDITOR_TOOL_PANEL_TAB,
    ]
    .into_iter()
    .collect();
    assert_eq!(
        declared, expected,
        "the default layout must name exactly the seven tabs the program tab declares"
    );
}

/// The two columns the doc comment promises: «PS редактор» roots the left chain at the viewport's
/// left edge, «Слои» roots the right one at its right edge, and each dependant hangs below its
/// own target. Anchors, not rects: the solver is what turns these into geometry.
#[test]
fn the_default_dock_layout_builds_two_columns() {
    let layout = ps_editor_default_dock_layout();
    let panel_of = |tab: TabId| {
        let id = layout
            .panel_of_tab(tab)
            .unwrap_or_else(|| panic!("{tab} has a panel"));
        layout
            .panel(id)
            .unwrap_or_else(|| panic!("{tab}'s panel exists"))
    };
    let main = panel_of(PS_EDITOR_MAIN_TAB);
    let layers = panel_of(PS_EDITOR_LAYERS_TAB);
    assert_eq!(
        main.anchor,
        PanelAnchor::ViewportEdge {
            edge: DockEdge::Left,
            along: 0.0
        }
    );
    assert_eq!(
        layers.anchor,
        PanelAnchor::ViewportEdge {
            edge: DockEdge::Right,
            along: 0.0
        }
    );
    assert_eq!(
        panel_of(PS_EDITOR_TOOLS_TAB).anchor,
        PanelAnchor::Panel {
            target: main.id,
            edge: DockEdge::Bottom,
            align: 0.0
        }
    );
    assert_eq!(
        panel_of(PS_EDITOR_ACTIVE_TOOL_TAB).anchor,
        PanelAnchor::Panel {
            target: panel_of(PS_EDITOR_TOOLS_TAB).id,
            edge: DockEdge::Bottom,
            align: 0.0
        }
    );
    assert_eq!(
        panel_of(PS_EDITOR_HOTKEYS_TAB).anchor,
        PanelAnchor::Panel {
            target: layers.id,
            edge: DockEdge::Bottom,
            align: 0.0
        }
    );
    // «Коррекция» hangs under «Горячие клавиши», not under «Слои»: sharing «Слои» + Bottom
    // with the hotkeys panel would solve both to one rect and bury this one.
    // The tool panel continues the LEFT chain under «Выбранный инструмент». Same sibling rule
    // as «Коррекция»: it must not share «Выбранный инструмент»'s own target and edge.
    assert_eq!(
        panel_of(PS_EDITOR_TOOL_PANEL_TAB).anchor,
        PanelAnchor::Panel {
            target: panel_of(PS_EDITOR_ACTIVE_TOOL_TAB).id,
            edge: DockEdge::Bottom,
            align: 0.0
        }
    );
    assert_eq!(
        panel_of(PS_EDITOR_CORRECTION_TAB).anchor,
        PanelAnchor::Panel {
            target: panel_of(PS_EDITOR_HOTKEYS_TAB).id,
            edge: DockEdge::Bottom,
            align: 0.0
        }
    );
}

/// The tab-level shortcut list is rendered as a two-column grid, so a blank half is an
/// authoring bug (a forgotten key) or a translation bug (an empty catalog value) and must not
/// reach the UI.
///
/// The reference catalog is installed first on purpose: `t!` falls back to the KEY text on a
/// miss, which is never empty, so without a real catalog an empty translation would slip past.
#[test]
fn the_common_hotkey_rows_are_well_formed() {
    let _guard = ms_config::locale_store::GLOBAL_LOCALE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tag = ms_i18n::LocaleTag::parse("en").expect("the `en` tag parses");
    ms_i18n::set_locale(&tag).expect("the embedded English catalog installs");

    let rows = ps_editor_common_hotkey_rows();
    assert!(
        !rows.is_empty(),
        "the tab has shortcuts, so the list is never empty"
    );
    for row in &rows {
        assert!(
            !row.action.trim().is_empty(),
            "a common hotkey row has an empty action (keys {:?})",
            row.keys
        );
        assert!(
            !row.keys.trim().is_empty(),
            "common hotkey row {:?} has empty keys",
            row.action
        );
    }
}

/// One visibility flag key together with the accessor of the field it must be read into.
type VisibilityKeyProbe = (&'static str, fn(&PsEditorPanelVisibility) -> bool);

/// One `entries()` row under test: its flag key, its menu caption, and the mutation that hides
/// that panel and no other.
type VisibilityRowProbe = (&'static str, &'static str, fn(&mut PsEditorPanelVisibility));

/// The five visibility flags default to "shown" when the dock has stored nothing, and each one
/// is read from its OWN key — a copy-paste slip between the five keys would otherwise show up
/// only as two panels that hide together.
///
/// The stored case has to go through a real `TabExtras` bag seeded with
/// [`PanelDockState::put_tab_extras`]: on a bare `PanelDockState` the MAIN tab has no bag at
/// all, so `read` leaves through its `let Some(..) else` branch and the five `extras.flag(..)`
/// lines — the thing being tested — never run. One key is turned off at a time, because with
/// all five flags equal any permutation of the keys looks identical.
#[test]
fn panel_visibility_defaults_to_all_shown_and_reads_each_key() {
    let layout_key = AppTab::PsEditor.key();

    // Nothing stored: no bag for the MAIN tab, so every panel falls back to shown.
    let state = PanelDockState::new();
    let visibility = PsEditorPanelVisibility::read(&state, layout_key);
    assert!(visibility.tools);
    assert!(visibility.active_tool);
    assert!(visibility.hotkeys);
    assert!(visibility.layers);
    assert!(visibility.correction);

    // Each flag key, with the field it must land in.
    let cases: [VisibilityKeyProbe; 5] = [
        (PS_EDITOR_FLAG_TOOLS_PANEL, |v| v.tools),
        (PS_EDITOR_FLAG_ACTIVE_TOOL_PANEL, |v| v.active_tool),
        (PS_EDITOR_FLAG_HOTKEYS_PANEL, |v| v.hotkeys),
        (PS_EDITOR_FLAG_LAYERS_PANEL, |v| v.layers),
        (PS_EDITOR_FLAG_CORRECTION_PANEL, |v| v.correction),
    ];
    for (key, field) in cases {
        let mut state = PanelDockState::new();
        let mut extras = TabExtras::default();
        extras.set_flag(
            key,
            !PS_EDITOR_PANEL_VISIBLE_DEFAULT,
            PS_EDITOR_PANEL_VISIBLE_DEFAULT,
        );
        state.put_tab_extras(layout_key, PS_EDITOR_MAIN_TAB, extras);

        let visibility = PsEditorPanelVisibility::read(&state, layout_key);
        assert!(
            !field(&visibility),
            "`{key}` must be read by its own field, not by another panel's"
        );
        let hidden = cases
            .iter()
            .filter(|(_, other)| !other(&visibility))
            .count();
        assert_eq!(hidden, 1, "`{key}` must hide exactly one panel — its own");
    }
}

/// `entries()` is the single owner of the (flag key, menu caption, field) triple: the «Панели…»
/// checkbox, the persisted flag and the panel that actually hides all come from ONE row. A
/// copy-paste swap between two rows would toggle the wrong panel and persist it under the wrong
/// key, so each field is probed on its own — with all four `true` any permutation looks alike.
///
/// The `TabId` leg of the pairing is deliberately absent here: `entries()` carries no `TabId`.
/// It lives on the `dock.tab(..).title(..).visible(..)` chains in `draw`, where the caption and
/// the visibility field sit on the same builder — which is exactly why the caption is asserted
/// here: a row whose caption belongs to another panel is the same defect seen from the menu.
///
/// The reference catalog is installed first on purpose: `t!` falls back to the KEY text on a
/// miss, so without a real catalog every caption would compare equal to its own key text.
#[test]
fn each_entries_row_pairs_its_own_key_caption_and_field() {
    let _guard = ms_config::locale_store::GLOBAL_LOCALE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tag = ms_i18n::LocaleTag::parse("en").expect("the `en` tag parses");
    ms_i18n::set_locale(&tag).expect("the embedded English catalog installs");

    let all_shown = PsEditorPanelVisibility {
        tools: true,
        active_tool: true,
        hotkeys: true,
        layers: true,
        correction: true,
    };
    let cases: [VisibilityRowProbe; 5] = [
        (PS_EDITOR_FLAG_TOOLS_PANEL, t!("ps_editor.tab.tools"), |v| {
            v.tools = false;
        }),
        (
            PS_EDITOR_FLAG_ACTIVE_TOOL_PANEL,
            t!("ps_editor.tab.active_tool"),
            |v| v.active_tool = false,
        ),
        (
            PS_EDITOR_FLAG_HOTKEYS_PANEL,
            t!("ps_editor.tab.hotkeys"),
            |v| v.hotkeys = false,
        ),
        (
            PS_EDITOR_FLAG_LAYERS_PANEL,
            t!("ps_editor.tab.layers"),
            |v| {
                v.layers = false;
            },
        ),
        (
            PS_EDITOR_FLAG_CORRECTION_PANEL,
            t!("ps_editor.tab.correction"),
            |v| {
                v.correction = false;
            },
        ),
    ];
    for (key, caption, hide) in cases {
        let mut visibility = all_shown;
        hide(&mut visibility);
        let hidden: Vec<(&'static str, &'static str)> = visibility
            .entries()
            .into_iter()
            .filter(|(_, _, value)| !**value)
            .map(|(row_key, row_caption, _)| (row_key, row_caption))
            .collect();
        assert_eq!(
            hidden,
            vec![(key, caption)],
            "hiding the panel of `{key}` must report exactly that key and its own caption"
        );
    }

    let mut visibility = all_shown;
    let keys: Vec<&'static str> = visibility
        .entries()
        .into_iter()
        .map(|(key, _, _)| key)
        .collect();
    assert_eq!(
        keys,
        vec![
            PS_EDITOR_FLAG_TOOLS_PANEL,
            PS_EDITOR_FLAG_ACTIVE_TOOL_PANEL,
            PS_EDITOR_FLAG_HOTKEYS_PANEL,
            PS_EDITOR_FLAG_LAYERS_PANEL,
            PS_EDITOR_FLAG_CORRECTION_PANEL,
        ],
        "the menu rows and the persisted keys are one list, in one order"
    );
}

fn filled(size: [usize; 2], color: Color32) -> ColorImage {
    ColorImage::filled(size, color)
}

/// Selection covering the inner pixels (1,1)..=(2,2) of a 4x4 page.
fn inner_selection() -> Selection {
    let mut sel = Selection::empty(4, 4);
    sel.set_rect(1, 1, 3, 3);
    sel
}

/// Collects every run `walk_dash_runs` emits for `path` at `dash`, with an unrestrictive budget.
fn collect_runs(path: &[Pos2], dash: f32) -> Vec<DashRun> {
    let mut runs = Vec::new();
    let emitted = walk_dash_runs(path, dash, 10_000, |r| runs.push(r));
    assert_eq!(
        emitted,
        runs.len(),
        "returned count must match the emitted runs"
    );
    runs
}

/// Asserts the runs tile `path` end to end without gaps or overlaps.
fn assert_contiguous(runs: &[DashRun], start: Pos2, end: Pos2) {
    let (Some(first), Some(last)) = (runs.first(), runs.last()) else {
        panic!("expected at least one run");
    };
    assert!(
        (first.from - start).length() < 1e-3,
        "first run must start at the path start"
    );
    for pair in runs.windows(2) {
        assert!(
            (pair[0].to - pair[1].from).length() < 1e-3,
            "runs must be contiguous: {:?} -> {:?}",
            pair[0],
            pair[1]
        );
    }
    assert!(
        (last.to - end).length() < 1e-3,
        "last run must end at the path end"
    );
}

#[test]
fn dash_phase_carries_across_short_staircase_segments() {
    // The case the arc-length rewrite exists for: a pixel-traced lasso outline is a staircase of
    // one-pixel steps, each far shorter than the dash period. Dashing every segment on its own
    // would restart the phase ten times and paint a solid line; here the phase accumulates, so
    // the colour flips only where 4px of ARC LENGTH have been walked.
    let path: Vec<Pos2> = (0u8..=10).map(|i| Pos2::new(f32::from(i), 0.0)).collect();
    let runs = collect_runs(&path, 4.0);
    // One run per segment (each segment is shorter than a dash, so none is subdivided).
    assert_eq!(
        runs.len(),
        10,
        "expected one run per unit segment, got {runs:?}"
    );
    assert_contiguous(&runs, Pos2::new(0.0, 0.0), Pos2::new(10.0, 0.0));
    // 4 black, 4 white, then the 2px tail of the next black dash.
    let expected = [
        true, true, true, true, false, false, false, false, true, true,
    ];
    let actual: Vec<bool> = runs.iter().map(|r| r.black).collect();
    assert_eq!(
        actual, expected,
        "dash colours must follow cumulative arc length"
    );
}

#[test]
fn one_long_segment_holds_several_dashes() {
    // The mirror case: a single collinear-merged edge (a rectangular selection is ~5 points)
    // must be subdivided into as many dashes as it is long.
    let path = [Pos2::new(0.0, 0.0), Pos2::new(20.0, 0.0)];
    let runs = collect_runs(&path, 4.0);
    assert_eq!(runs.len(), 5, "20px / 4px dash = 5 runs, got {runs:?}");
    assert_contiguous(&runs, path[0], path[1]);
    for (i, run) in runs.iter().enumerate() {
        let len = (run.to - run.from).length();
        assert!(
            (len - 4.0).abs() < 1e-3,
            "run {i} should be one dash long, got {len}"
        );
        assert_eq!(run.black, i % 2 == 0, "colours must alternate, run {i}");
    }
}

#[test]
fn path_shorter_than_one_dash_emits_a_single_black_run() {
    let path = [Pos2::new(0.0, 0.0), Pos2::new(1.0, 0.0)];
    let runs = collect_runs(&path, 4.0);
    assert_eq!(runs.len(), 1);
    assert!(runs[0].black, "the pattern starts black");
    assert_contiguous(&runs, path[0], path[1]);
}

#[test]
fn degenerate_dash_inputs_emit_nothing() {
    let path = [Pos2::new(0.0, 0.0), Pos2::new(20.0, 0.0)];
    // Fewer than two points, a non-positive/non-finite dash, or a zero budget: no runs, no panic.
    assert_eq!(walk_dash_runs(&path[..1], 4.0, 10, |_| {}), 0);
    assert_eq!(walk_dash_runs(&path, 0.0, 10, |_| {}), 0);
    assert_eq!(walk_dash_runs(&path, f32::NAN, 10, |_| {}), 0);
    assert_eq!(walk_dash_runs(&path, 4.0, 0, |_| {}), 0);
    // A zero-length path (all points coincide) produces nothing either.
    let collapsed = [
        Pos2::new(3.0, 3.0),
        Pos2::new(3.0, 3.0),
        Pos2::new(3.0, 3.0),
    ];
    assert_eq!(walk_dash_runs(&collapsed, 4.0, 10, |_| {}), 0);
}

#[test]
fn dash_run_budget_is_respected() {
    // 100px at a 1px dash would be 100 runs; the budget cuts the walk short instead.
    let path = [Pos2::new(0.0, 0.0), Pos2::new(100.0, 0.0)];
    let mut count = 0usize;
    let emitted = walk_dash_runs(&path, 1.0, 7, |_| count += 1);
    assert_eq!(emitted, 7);
    assert_eq!(count, 7);
}

#[test]
fn recenter_offset_zero_when_growth_is_symmetric() {
    // Base 10x10 grown to 14x14 with the content centered (origin = 2,2): the content center is
    // unchanged, so no recenter is needed regardless of transform.
    let t = LayerTransform {
        center: Vec2::new(5.0, 5.0),
        rotation: 0.0,
        scale: 1.0,
    };
    let off = effects_recenter_offset([14, 14], [2, 2], [10, 10], t);
    assert!(
        off.length() < 1e-4,
        "symmetric growth needs no recenter, got {off:?}"
    );
}

#[test]
fn recenter_offset_anchors_asymmetric_growth() {
    // Base 10x10 grown to 16x10 with the content at origin (0,0): the new center sits 3px right of
    // the base center, so the layer center must shift +3px in x (identity transform).
    let t = LayerTransform {
        center: Vec2::ZERO,
        rotation: 0.0,
        scale: 1.0,
    };
    let off = effects_recenter_offset([16, 10], [0, 0], [10, 10], t);
    assert!((off.x - 3.0).abs() < 1e-4, "x offset wrong: {off:?}");
    assert!(off.y.abs() < 1e-4, "y offset wrong: {off:?}");
}

#[test]
fn recenter_offset_applies_scale_then_rotation() {
    // Same +3px base-local x delta, but the base layer is scaled 2x and rotated 90°. Scale doubles
    // it to 6px, then a 90° rotation maps +x to +y (within float tolerance).
    let t = LayerTransform {
        center: Vec2::ZERO,
        rotation: std::f32::consts::FRAC_PI_2,
        scale: 2.0,
    };
    let off = effects_recenter_offset([16, 10], [0, 0], [10, 10], t);
    assert!(off.x.abs() < 1e-3, "x should be ~0 after 90° rot: {off:?}");
    assert!(
        (off.y - 6.0).abs() < 1e-3,
        "y should be ~6 (3*2 scaled, rotated): {off:?}"
    );
}

#[test]
fn over_composites_premultiplied() {
    assert_eq!(over(Color32::RED, Color32::TRANSPARENT), Color32::RED);
    assert_eq!(over(Color32::TRANSPARENT, Color32::GREEN), Color32::GREEN);
    // Opaque src fully replaces dst.
    assert_eq!(over(Color32::BLUE, Color32::RED), Color32::BLUE);
}

/// A layer opacity scales all four premultiplied channels, which is what makes
/// `scale_premultiplied` + `over` reproduce what the eyedropper's user actually sees.
#[test]
fn scale_premultiplied_dims_every_channel() {
    assert_eq!(scale_premultiplied(Color32::RED, 1.0), Color32::RED);
    assert_eq!(
        scale_premultiplied(Color32::RED, 0.5),
        Color32::from_rgba_premultiplied(128, 0, 0, 128)
    );
    assert_eq!(scale_premultiplied(Color32::RED, 0.0), Color32::TRANSPARENT);
}

/// One key press event, as the backend delivers it.
fn key_event(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

/// `[` and `Shift+[` must mean DIFFERENT things — the whole reason the frame's events are
/// scanned instead of `key_pressed`, which ignores modifiers entirely.
#[test]
fn bracket_keys_separate_size_from_hardness_by_shift() {
    let plain = collect_brush_key_actions(&[
        key_event(egui::Key::OpenBracket, egui::Modifiers::NONE),
        key_event(egui::Key::CloseBracket, egui::Modifiers::NONE),
    ]);
    assert_eq!(
        plain,
        vec![
            BrushKeyAction::DiameterStep { up: false },
            BrushKeyAction::DiameterStep { up: true }
        ]
    );
    let shifted = collect_brush_key_actions(&[
        key_event(egui::Key::OpenBracket, egui::Modifiers::SHIFT),
        key_event(egui::Key::CloseBracket, egui::Modifiers::SHIFT),
    ]);
    assert_eq!(
        shifted,
        vec![
            BrushKeyAction::HardnessStep { up: false },
            BrushKeyAction::HardnessStep { up: true }
        ]
    );
}

/// Digits set opacity, Shift+digits set flow, and `0` means 100 %.
#[test]
fn digit_keys_set_opacity_and_shifted_digits_set_flow() {
    let acts = collect_brush_key_actions(&[
        key_event(egui::Key::Num3, egui::Modifiers::NONE),
        key_event(egui::Key::Num0, egui::Modifiers::NONE),
        key_event(egui::Key::Num7, egui::Modifiers::SHIFT),
    ]);
    assert_eq!(
        acts,
        vec![
            BrushKeyAction::Opacity(0.3),
            BrushKeyAction::Opacity(1.0),
            BrushKeyAction::Flow(0.7),
        ]
    );
}

/// A brush key carrying Ctrl/Cmd or Alt belongs to someone else (Ctrl+D deselects, Alt is the
/// eyedropper) and must be ignored, and a key RELEASE must never act.
#[test]
fn brush_keys_ignore_other_modifiers_and_releases() {
    let ctrl = egui::Modifiers { command: true, ctrl: true, ..Default::default() };
    let alt = egui::Modifiers { alt: true, ..Default::default() };
    assert!(collect_brush_key_actions(&[key_event(egui::Key::Num1, ctrl)]).is_empty());
    assert!(collect_brush_key_actions(&[key_event(egui::Key::OpenBracket, alt)]).is_empty());
    let release = egui::Event::Key {
        key: egui::Key::CloseBracket,
        physical_key: None,
        pressed: false,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    assert!(collect_brush_key_actions(&[release]).is_empty());
}

/// The legacy `-` / `=` / `+` size keys stay wired, `+` with or without Shift.
#[test]
fn the_legacy_size_keys_still_scale_the_diameter() {
    let acts = collect_brush_key_actions(&[
        key_event(egui::Key::Minus, egui::Modifiers::NONE),
        key_event(egui::Key::Equals, egui::Modifiers::NONE),
        key_event(egui::Key::Plus, egui::Modifiers::SHIFT),
    ]);
    assert_eq!(
        acts,
        vec![
            BrushKeyAction::DiameterScale { down: true },
            BrushKeyAction::DiameterScale { down: false },
            BrushKeyAction::DiameterScale { down: false },
        ]
    );
}

#[test]
fn composite_to_page_blends_bottom_then_top() {
    let size = [2, 2];
    let mut stack = LayerStack::new(
        0,
        size,
        filled(size, Color32::TRANSPARENT),
        filled(size, Color32::TRANSPARENT),
    );
    let bottom = stack.add_raster_layer();
    stack.layer_mut(bottom).unwrap().image = filled(size, Color32::BLUE);
    let top = stack.add_raster_layer();
    {
        let img = &mut stack.layer_mut(top).unwrap().image;
        *img = filled(size, Color32::TRANSPARENT);
        img.pixels[0] = Color32::RED; // opaque only at (0,0)
    }
    let out = composite_to_page(
        &[stack.layer(bottom).unwrap(), stack.layer(top).unwrap()],
        size,
    );
    assert_eq!(
        out.pixels[0],
        Color32::RED,
        "top opaque pixel wins over bottom"
    );
    assert_eq!(
        out.pixels[1],
        Color32::BLUE,
        "bottom shows where top is transparent"
    );
}

#[test]
fn copy_builds_layer_from_selection_without_touching_sources() {
    let size = [4, 4];
    let mut stack = LayerStack::new(
        0,
        size,
        filled(size, Color32::RED),
        filled(size, Color32::TRANSPARENT),
    );
    let sel = inner_selection();
    let source_id = stack.layers()[0].id;

    clip_into_new_layer(&mut stack, &sel, ClipMode::Copy, &[source_id]);

    // A new raster layer is on top, cropped to the 2x2 selection bounds and centered on it.
    assert_eq!(stack.layers().len(), 3);
    let top = stack.layers().last().unwrap();
    assert_eq!(top.image.size, [2, 2]);
    assert!(top.image.pixels.iter().all(|&p| p == Color32::RED));
    assert_eq!(top.transform.center, egui::Vec2::new(2.0, 2.0));
    // The source is untouched (still page-sized red).
    assert_eq!(stack.layers()[0].image.size, [4, 4]);
    assert_eq!(stack.layers()[0].image.pixels[4 + 1], Color32::RED);
}

#[test]
fn cut_clears_mutable_layers_but_never_the_source() {
    let size = [4, 4];
    let mut stack = LayerStack::new(
        0,
        size,
        filled(size, Color32::RED),
        filled(size, Color32::GREEN),
    );
    let source_id = stack.layers()[0].id;
    let clean_id = stack.layers()[1].id;
    let sel = inner_selection();

    clip_into_new_layer(&mut stack, &sel, ClipMode::Cut, &[source_id, clean_id]);

    // Clean (mutable) is cleared inside the selection; source (immutable) is not.
    assert_eq!(
        stack.layer(clean_id).unwrap().image.pixels[4 + 1],
        Color32::TRANSPARENT
    );
    assert_eq!(
        stack.layer(source_id).unwrap().image.pixels[4 + 1],
        Color32::RED
    );
    // The new layer (2x2 crop) is the composite (green over red opaque = green).
    let top = stack.layers().last().unwrap();
    assert_eq!(top.image.size, [2, 2]);
    assert!(top.image.pixels.iter().all(|&p| p == Color32::GREEN));
    // Untouched pixels outside the selection stay put.
    assert_eq!(
        stack.layer(clean_id).unwrap().image.pixels[0],
        Color32::GREEN
    );
}

#[test]
fn touched_detection_skips_transparent_layers() {
    let size = [4, 4];
    let stack = LayerStack::new(
        0,
        size,
        filled(size, Color32::RED),
        filled(size, Color32::TRANSPARENT),
    );
    let sel = inner_selection();
    let bounds = sel.bounds().unwrap();
    assert!(layer_touches_selection(&stack.layers()[0], &sel, bounds));
    assert!(!layer_touches_selection(&stack.layers()[1], &sel, bounds));
}

#[test]
fn moved_layer_samples_from_its_transformed_position() {
    // A 2x2 opaque blue layer placed so its center sits at page (1,1) covers pixels (0,0)..(1,1).
    let size = [4, 4];
    let mut stack = LayerStack::new(
        0,
        size,
        filled(size, Color32::TRANSPARENT),
        filled(size, Color32::TRANSPARENT),
    );
    let transform = layers::LayerTransform {
        center: egui::Vec2::new(1.0, 1.0),
        rotation: 0.0,
        scale: 1.0,
    };
    let id =
        stack.add_raster_layer_image("blue".into(), filled([2, 2], Color32::BLUE), transform);

    // Page pixel (0,0) maps into the layer; (3,3) does not.
    assert_eq!(
        sample_layer_world(stack.layer(id).unwrap(), 0, 0),
        Color32::BLUE
    );
    assert_eq!(
        sample_layer_world(stack.layer(id).unwrap(), 3, 3),
        Color32::TRANSPARENT
    );
}

#[test]
fn raster_below_by_band_z_picks_visually_below_not_stack_neighbor() {
    // Stack (insertion) order is r_a, r_b, r_c, but the user reordered them so the band-Z order is
    // r_b (z=0, bottom), r_c (z=1), r_a (z=2, top). The list is in STACK order with each raster's
    // BAND z — the helper must use band-Z, not list position.
    let rasters = vec![
        ("r_a".to_string(), 2u32),
        ("r_b".to_string(), 0u32),
        ("r_c".to_string(), 1u32),
    ];

    // r_a is the top band (z=2): directly below it is r_c (z=1), NOT its stack neighbor r_b.
    assert_eq!(
        raster_below_by_band_z(&rasters, "r_a").as_deref(),
        Some("r_c")
    );
    // r_c (z=1): below is r_b (z=0).
    assert_eq!(
        raster_below_by_band_z(&rasters, "r_c").as_deref(),
        Some("r_b")
    );
    // r_b is the bottom band (z=0): nothing below.
    assert_eq!(raster_below_by_band_z(&rasters, "r_b"), None);
    // Unknown uid → None.
    assert_eq!(raster_below_by_band_z(&rasters, "nope"), None);
}

#[test]
fn merge_selection_uses_band_z_after_reorder_and_protects_base_layers() {
    // Integration: a stack with two rasters whose BAND-Z order is the REVERSE of their stack
    // insertion order. `raster_below_uid` / `is_mergeable` must follow band-Z (the visually-below
    // raster). `Клин` is the target below the bottom-most raster; `Исходник` never is, and
    // neither base layer is ever the UPPER participant.
    let size = [2, 2];
    let mut stack = LayerStack::new(
        0,
        size,
        filled(size, Color32::TRANSPARENT),
        filled(size, Color32::TRANSPARENT),
    );
    // Inserted first (lower stack index) but placed ON TOP by band-Z below.
    let first = stack.add_raster_layer();
    let second = stack.add_raster_layer();
    let first_uid = stack.layer(first).unwrap().uid.to_string();
    let second_uid = stack.layer(second).unwrap().uid.to_string();

    // Band-Z: `second` is the BOTTOM band (z=0), `first` is the TOP band (z=1) — reverse of stack.
    let ps = PsEditorTabState {
        bands: vec![
            Band::Raster {
                uid: second_uid.clone(),
                z: 0,
            },
            Band::Raster {
                uid: first_uid.clone(),
                z: 1,
            },
        ],
        stack: Some(stack),
        ..Default::default()
    };

    // `first` is visually on top (band z=1): directly below it is `second` (band z=0), NOT a base
    // layer and NOT its stack neighbour.
    assert_eq!(
        ps.raster_below_uid(first).as_deref(),
        Some(second_uid.as_str())
    );
    assert!(ps.is_mergeable(first), "top-by-band raster is mergeable");

    // `second` is the bottom-most raster by band-Z: below it is the `Клин` base layer, so it IS
    // mergeable — merging flattens it into the clean overlay.
    let stack_ref = ps.stack.as_ref().expect("stack resident");
    let clean_uid = stack_ref
        .layers()
        .iter()
        .find(|l| l.kind == LayerKind::Clean)
        .map(|l| l.uid.to_string())
        .expect("clean base layer present");
    let source_uid = stack_ref
        .layers()
        .iter()
        .find(|l| l.kind == LayerKind::Source)
        .map(|l| l.uid.to_string())
        .expect("source base layer present");
    assert_eq!(
        ps.raster_below_uid(second).as_deref(),
        Some(clean_uid.as_str()),
        "the bottom-most raster merges into Клин"
    );
    assert!(
        ps.is_mergeable(second),
        "bottom-by-band raster is mergeable into Клин"
    );

    // `Исходник` is never a merge candidate at all.
    let candidates = ps.merge_candidates_by_band_z();
    assert!(
        !candidates.iter().any(|(uid, _)| *uid == source_uid),
        "Исходник must never be a merge target"
    );
    let clean_z = candidates
        .iter()
        .find(|(uid, _)| *uid == clean_uid)
        .map(|(_, z)| *z)
        .expect("Клин is a merge candidate");
    assert!(
        candidates
            .iter()
            .filter(|(uid, _)| *uid != clean_uid)
            .all(|(_, z)| *z > clean_z),
        "Клин sits strictly below every raster on the band-Z axis"
    );

    // Neither base layer is ever the UPPER participant of a merge (they have no control strip,
    // and the query refuses them by construction).
    let base_ids: Vec<LayerId> = ps
        .stack
        .as_ref()
        .unwrap()
        .layers()
        .iter()
        .filter(|l| l.kind.is_base())
        .map(|l| l.id)
        .collect();
    assert_eq!(base_ids.len(), 2, "source + clean base layers present");
    for id in base_ids {
        assert!(!ps.is_mergeable(id), "a base layer is never merged away");
        assert_eq!(
            ps.raster_below_uid(id),
            None,
            "a base layer is never the upper participant"
        );
    }
}

#[test]
fn merge_candidates_keep_raster_order_and_reserve_the_bottom_slot_for_clean() {
    // The +1 shift that makes room for Клин at Z 0 must not disturb the rasters' relative order.
    let size = [2, 2];
    let mut stack = LayerStack::new(
        0,
        size,
        filled(size, Color32::TRANSPARENT),
        filled(size, Color32::TRANSPARENT),
    );
    let a = stack.add_raster_layer();
    let b = stack.add_raster_layer();
    let a_uid = stack.layer(a).expect("resident").uid.to_string();
    let b_uid = stack.layer(b).expect("resident").uid.to_string();
    let ps = PsEditorTabState {
        bands: vec![
            Band::Raster {
                uid: a_uid.clone(),
                z: 0,
            },
            Band::Raster {
                uid: b_uid.clone(),
                z: 1,
            },
        ],
        stack: Some(stack),
        ..Default::default()
    };
    let candidates = ps.merge_candidates_by_band_z();
    let z_of = |uid: &str| {
        candidates
            .iter()
            .find(|(u, _)| u == uid)
            .map(|(_, z)| *z)
            .expect("candidate present")
    };
    assert_eq!(z_of(&a_uid), 1, "band z 0 shifts to 1");
    assert_eq!(z_of(&b_uid), 2, "band z 1 shifts to 2");
    // `a` (the lower raster) is what `b` merges into; `a` in turn merges into Клин.
    assert_eq!(ps.raster_below_uid(b).as_deref(), Some(a_uid.as_str()));
    assert!(ps.raster_below_uid(a).is_some(), "Клин is below the bottom raster");
}

#[test]
fn raster_below_by_band_z_breaks_z_ties_toward_lower_stack_index() {
    // Two rasters share a band-Z (e.g. both fell back to the past-the-top fallback). The one
    // earlier in the list (lower stack index) is treated as below, matching `draw_composite`'s
    // stable raster tiebreak.
    let rasters = vec![
        ("low".to_string(), 5u32),  // earlier in the list
        ("high".to_string(), 5u32), // later in the list, same z
        ("top".to_string(), 9u32),
    ];
    // `top` (z=9) is above both; the nearest below is the tied pair — the earlier list entry wins.
    assert_eq!(
        raster_below_by_band_z(&rasters, "top").as_deref(),
        Some("low")
    );
    // Equal-Z peers are NOT below each other (strict `z <` only).
    assert_eq!(raster_below_by_band_z(&rasters, "low"), None);
    assert_eq!(raster_below_by_band_z(&rasters, "high"), None);
}

#[test]
fn an_empty_footprint_never_becomes_a_phantom_selection() {
    // "Select layer fully" on a layer whose footprint misses the page entirely: the mask stays
    // all-zero, and storing it as `Some` would block the brush behind an invisible marquee.
    let mut off_page = Selection::empty(4, 4);
    off_page.set_polygon(&[
        (-30.0, -30.0),
        (-10.0, -30.0),
        (-10.0, -10.0),
        (-30.0, -10.0),
    ]);
    assert!(!off_page.any(), "the fixture must select nothing");
    assert!(non_empty_selection(off_page).is_none());
}

#[test]
fn a_real_footprint_is_stored_as_is() {
    let sel = inner_selection();
    let stored = non_empty_selection(sel).expect("a non-empty mask must be kept");
    assert!(stored.contains(1, 1));
    assert!(!stored.contains(0, 0));
}

#[test]
fn dash_walker_skips_non_finite_segments() {
    // A broken `ViewTransform` can hand the walker an infinite point. It must not emit a single
    // run for that segment (an infinite length would otherwise exhaust the whole budget).
    let path = [
        Pos2::new(0.0, 0.0),
        Pos2::new(f32::INFINITY, 0.0),
        Pos2::new(10.0, 0.0),
    ];
    let mut runs = Vec::new();
    let emitted = walk_dash_runs(&path, 4.0, 10_000, |r| runs.push(r));
    assert_eq!(
        emitted, 0,
        "no run may be emitted from or into a non-finite point"
    );
    assert!(runs.is_empty());

    let nan_path = [Pos2::new(0.0, 0.0), Pos2::new(f32::NAN, f32::NAN)];
    assert_eq!(walk_dash_runs(&nan_path, 4.0, 10_000, |_| ()), 0);

    // A finite path around the bad segment still dashes normally.
    let good = [Pos2::new(0.0, 0.0), Pos2::new(12.0, 0.0)];
    assert_eq!(walk_dash_runs(&good, 4.0, 10_000, |_| ()), 3);
}

// ---------------------------------------------------------------------------------------
// `write_clean_region_to_model` — the ONE `Клин` write-back path (see its doc comment).
// ---------------------------------------------------------------------------------------

/// A 1-page clean-overlay model whose page 0 overlay is materialized at `size`.
///
/// `replace` adopts the size of the image it is given on a model that has none yet, which is
/// how these tests give the model a size that either matches or deliberately mismatches the
/// editor's page.
fn overlays_model_with_overlay(size: [usize; 2]) -> Arc<Mutex<CleanOverlaysModel>> {
    let mut model = CleanOverlaysModel::new_from_pages(&[std::path::PathBuf::from("p0.png")]);
    model.replace(0, &filled(size, Color32::TRANSPARENT));
    Arc::new(Mutex::new(model))
}

/// A tab state on page 0 with a `size` page and the given model bound, its `Клин` layer painted
/// `paint` over the whole page while `base_image` still holds transparent (the state a live
/// stroke leaves behind: `image` mutated, `base_image` pre-stroke, `pixels_dirty` set).
fn ps_with_painted_clean(
    size: [usize; 2],
    paint: Color32,
    model: Arc<Mutex<CleanOverlaysModel>>,
) -> (PsEditorTabState, LayerId) {
    let mut stack = LayerStack::new(
        0,
        size,
        filled(size, Color32::TRANSPARENT),
        filled(size, Color32::TRANSPARENT),
    );
    let clean_id = stack
        .layers()
        .iter()
        .find(|l| l.kind == LayerKind::Clean)
        .map(|l| l.id)
        .expect("clean base layer present");
    let clean = stack.layer_mut(clean_id).expect("clean layer resident");
    clean.image = filled(size, paint);
    clean.pixels_dirty = true;
    let ps = PsEditorTabState {
        stack: Some(stack),
        overlays_model: Some(model),
        active_page_idx: Some(0),
        ..Default::default()
    };
    (ps, clean_id)
}

/// The straight-RGBA pixel the model holds for page 0 at `(x, y)`.
fn model_pixel(model: &Arc<Mutex<CleanOverlaysModel>>, x: u32, y: u32) -> [u8; 4] {
    let locked = model.lock().expect("model lock");
    let rgba = locked.overlay_rgba(0).expect("overlay materialized");
    rgba.get_pixel(x, y).0
}

/// The happy path: the requested rect (and ONLY it) reaches the model, `base_image` is
/// re-established over that rect so the next undo reads the committed pixels, and
/// `pixels_dirty` is cleared because the shared model owns Clean persistence.
#[test]
fn clean_write_back_pushes_only_the_requested_rect_and_commits_local_state() {
    let size = [4, 4];
    let model = overlays_model_with_overlay(size);
    let (mut ps, clean_id) = ps_with_painted_clean(size, Color32::RED, Arc::clone(&model));

    assert!(ps.write_clean_region_to_model(0, 1, 1, 2, 2));

    // Inside the rect the model took the painted pixel; outside it is untouched.
    assert_eq!(model_pixel(&model, 1, 1), [255, 0, 0, 255]);
    assert_eq!(model_pixel(&model, 2, 2), [255, 0, 0, 255]);
    assert_eq!(model_pixel(&model, 0, 0), [0, 0, 0, 0]);
    assert_eq!(model_pixel(&model, 3, 3), [0, 0, 0, 0]);

    let clean = ps
        .stack
        .as_ref()
        .and_then(|s| s.layer(clean_id))
        .expect("clean layer resident");
    assert_eq!(
        clean.base_image.pixels[5], // (x=1, y=1) on a 4-wide page
        Color32::RED,
        "base_image must mirror image inside the committed rect"
    );
    assert_eq!(
        clean.base_image.pixels[0],
        Color32::TRANSPARENT,
        "base_image outside the rect is not touched"
    );
    assert!(!clean.pixels_dirty);
}

/// The rect is clamped into the page, and a rect entirely outside it is a no-op that commits
/// nothing — neither to the model nor to the layer's bookkeeping.
#[test]
fn clean_write_back_clamps_the_rect_and_refuses_one_outside_the_page() {
    let size = [4, 4];
    let model = overlays_model_with_overlay(size);
    let (mut ps, clean_id) = ps_with_painted_clean(size, Color32::RED, Arc::clone(&model));

    // Overhanging rect: clamped to (3,3)-(4,4), so exactly the corner pixel is written.
    assert!(ps.write_clean_region_to_model(0, 3, 3, 100, 100));
    assert_eq!(model_pixel(&model, 3, 3), [255, 0, 0, 255]);
    assert_eq!(model_pixel(&model, 2, 3), [0, 0, 0, 0]);

    // Wholly outside: nothing written, nothing committed.
    let (mut ps_out, clean_out) =
        ps_with_painted_clean(size, Color32::GREEN, overlays_model_with_overlay(size));
    assert!(!ps_out.write_clean_region_to_model(0, 4, 4, 2, 2));
    let clean = ps_out
        .stack
        .as_ref()
        .and_then(|s| s.layer(clean_out))
        .expect("clean layer resident");
    assert!(
        clean.pixels_dirty,
        "a refused write must not clear the dirty flag"
    );

    // The first tab's clamped write left its own layer committed.
    assert!(
        !ps.stack
            .as_ref()
            .and_then(|s| s.layer(clean_id))
            .expect("clean layer resident")
            .pixels_dirty
    );
}

/// A write for a page the resident stack is not on is refused outright — the crop would come
/// from the wrong page's pixels.
#[test]
fn clean_write_back_refuses_a_foreign_page_index() {
    let size = [4, 4];
    let model = overlays_model_with_overlay(size);
    let (mut ps, _) = ps_with_painted_clean(size, Color32::RED, Arc::clone(&model));
    assert!(!ps.write_clean_region_to_model(1, 0, 0, 4, 4));
    assert_eq!(model_pixel(&model, 0, 0), [0, 0, 0, 0]);
}

/// Revision adoption, half one: with no foreign edit in between, the tab adopts the revision its
/// own write produced, so `sync_view_from_canvas` does not reload the whole page after a stroke.
#[test]
fn clean_write_back_adopts_its_own_revision_when_nothing_foreign_happened() {
    let size = [4, 4];
    let model = overlays_model_with_overlay(size);
    let (mut ps, _) = ps_with_painted_clean(size, Color32::RED, Arc::clone(&model));
    // In sync with the model, as the last page load left us.
    let before = model.lock().expect("model lock").revision();
    ps.last_overlay_revision = before;

    assert!(ps.write_clean_region_to_model(0, 0, 0, 4, 4));

    let after = model.lock().expect("model lock").revision();
    assert!(after > before, "replace_region must bump the revision");
    assert_eq!(
        ps.last_overlay_revision, after,
        "our own bump must be adopted, or every stroke triggers a full page reload"
    );
}

/// Revision adoption, half two — the bug this guards: a background writer (the page manager's
/// clean-attach worker) bumped the revision while the tab was elsewhere. Adopting now would make
/// the tab equal to the model forever and the foreign edit would NEVER be loaded. The tab must
/// keep its stale revision so the next `sync_view_from_canvas` reloads and reconciles; its own
/// write is not lost by that, the model holds it.
#[test]
fn clean_write_back_keeps_a_stale_revision_when_a_foreign_edit_intervened() {
    let size = [4, 4];
    let model = overlays_model_with_overlay(size);
    let (mut ps, _) = ps_with_painted_clean(size, Color32::RED, Arc::clone(&model));
    // Last sync saw this revision...
    let synced = model.lock().expect("model lock").revision();
    ps.last_overlay_revision = synced;
    // ...then somebody else wrote to the model while the tab was not looking.
    model
        .lock()
        .expect("model lock")
        .replace(0, &filled(size, Color32::BLUE));
    let foreign = model.lock().expect("model lock").revision();
    assert!(foreign > synced);

    assert!(ps.write_clean_region_to_model(0, 0, 0, 4, 4));

    assert_eq!(
        ps.last_overlay_revision, synced,
        "a foreign bump must stay visible as a difference, so the page still reloads"
    );
    assert_ne!(
        ps.last_overlay_revision,
        model.lock().expect("model lock").revision()
    );
    // The write itself still reached the model — the reload restores it from there.
    assert_eq!(model_pixel(&model, 0, 0), [255, 0, 0, 255]);
}

/// A legacy overlay whose size disagrees with the editor's page must be REFUSED, not rescaled:
/// `replace_region` clamps to the model's size and scales the chunk into it, which would land a
/// brush stroke misaligned. `page_loader` answers the same mismatch with a transparent
/// page-sized `Клин`, so this state is reachable.
#[test]
fn clean_write_back_refuses_a_size_mismatched_overlay_instead_of_rescaling() {
    // The model remembers an 8x8 overlay; the editor page is 4x4.
    let model = overlays_model_with_overlay([8, 8]);
    let (mut ps, clean_id) =
        ps_with_painted_clean([4, 4], Color32::RED, Arc::clone(&model));
    ps.last_overlay_revision = model.lock().expect("model lock").revision();

    assert!(!ps.write_clean_region_to_model(0, 0, 0, 4, 4));

    // Nothing scaled into the model, and no local state was committed.
    assert_eq!(model_pixel(&model, 0, 0), [0, 0, 0, 0]);
    assert_eq!(model_pixel(&model, 7, 7), [0, 0, 0, 0]);
    assert!(
        ps.stack
            .as_ref()
            .and_then(|s| s.layer(clean_id))
            .expect("clean layer resident")
            .pixels_dirty,
        "a refused write leaves the layer uncommitted"
    );
}

/// Without a bound model there is nowhere to push to: the write fails and, crucially, leaves the
/// local bookkeeping uncommitted so the edit is not silently declared durable.
#[test]
fn clean_write_back_without_a_model_commits_nothing() {
    let size = [4, 4];
    let mut stack = LayerStack::new(
        0,
        size,
        filled(size, Color32::TRANSPARENT),
        filled(size, Color32::TRANSPARENT),
    );
    let clean_id = stack
        .layers()
        .iter()
        .find(|l| l.kind == LayerKind::Clean)
        .map(|l| l.id)
        .expect("clean base layer present");
    stack
        .layer_mut(clean_id)
        .expect("clean layer resident")
        .pixels_dirty = true;
    let mut ps = PsEditorTabState {
        stack: Some(stack),
        active_page_idx: Some(0),
        ..Default::default()
    };

    assert!(!ps.write_clean_region_to_model(0, 0, 0, 4, 4));
    assert!(
        ps.stack
            .as_ref()
            .and_then(|s| s.layer(clean_id))
            .expect("clean layer resident")
            .pixels_dirty
    );
}

// ---------------------------------------------------------------------------------------
// `page_footprint_rect` — the bound a merge-into-`Клин` write-back uses.
// ---------------------------------------------------------------------------------------

/// The contract that makes the bound safe: outside the upper layer's footprint the composite
/// reproduces the lower layer's pixels EXACTLY, so a write-back limited to that rect loses
/// nothing. Asserted against `composite_to_page` itself, not against the rect math alone.
#[test]
fn a_merge_changes_no_pixel_outside_the_upper_layers_footprint() {
    let size = [8, 8];
    let mut stack = LayerStack::new(
        0,
        size,
        filled(size, Color32::TRANSPARENT),
        filled(size, Color32::from_rgb(10, 20, 30)),
    );
    let upper_id = stack.add_raster_layer();
    {
        let upper = stack.layer_mut(upper_id).expect("raster resident");
        upper.image = filled([2, 2], Color32::RED);
        upper.base_image = upper.image.clone();
        // Placed over page pixels (1,1)..=(2,2).
        upper.transform = LayerTransform {
            center: Vec2::new(2.0, 2.0),
            rotation: 0.0,
            scale: 1.0,
        };
    }
    let layers = stack.layers();
    let below = layers
        .iter()
        .find(|l| l.kind == LayerKind::Clean)
        .expect("clean base layer present");
    let upper = layers
        .iter()
        .find(|l| l.id == upper_id)
        .expect("raster resident");
    let merged = composite_to_page(&[below, upper], size);
    let (fx, fy, fw, fh) = page_footprint_rect(upper, size).expect("footprint on the page");

    for y in 0..size[1] {
        for x in 0..size[0] {
            let inside = x >= fx && x < fx + fw && y >= fy && y < fy + fh;
            if !inside {
                assert_eq!(
                    merged.pixels[y * size[0] + x],
                    below.image.pixels[y * size[0] + x],
                    "pixel ({x},{y}) lies outside the footprint and must be unchanged"
                );
            }
        }
    }
    // And the bound is actually a bound, not the whole page.
    assert!(fw < size[0] && fh < size[1], "the footprint must be tight");
}

/// A layer dragged entirely off the page contributes nothing, so there is no rect to write.
#[test]
fn a_footprint_entirely_off_the_page_is_none() {
    let size = [8, 8];
    let mut stack = LayerStack::new(
        0,
        size,
        filled(size, Color32::TRANSPARENT),
        filled(size, Color32::TRANSPARENT),
    );
    let id = stack.add_raster_layer();
    let layer = stack.layer_mut(id).expect("raster resident");
    layer.image = filled([2, 2], Color32::RED);
    layer.transform = LayerTransform {
        center: Vec2::new(-50.0, -50.0),
        rotation: 0.0,
        scale: 1.0,
    };
    assert_eq!(page_footprint_rect(layer, size), None);
}

/// A degenerate transform must widen the bound to the whole page, never guess a smaller one:
/// losing merged pixels is worse than one expensive write.
#[test]
fn a_non_finite_footprint_falls_back_to_the_whole_page() {
    let size = [8, 8];
    let mut stack = LayerStack::new(
        0,
        size,
        filled(size, Color32::TRANSPARENT),
        filled(size, Color32::TRANSPARENT),
    );
    let id = stack.add_raster_layer();
    let layer = stack.layer_mut(id).expect("raster resident");
    layer.image = filled([2, 2], Color32::RED);
    layer.transform = LayerTransform {
        center: Vec2::new(f32::NAN, 0.0),
        rotation: 0.0,
        scale: 1.0,
    };
    assert_eq!(page_footprint_rect(layer, size), Some((0, 0, 8, 8)));
}

// ---------------------------------------------------------------------------------------
// The panel's ALWAYS-PRESENT active layer (`panel_primary`).
// ---------------------------------------------------------------------------------------

/// A stack with only the two base layers, plus the `Клин` layer's id.
fn base_stack_with_clean() -> (LayerStack, LayerId) {
    let size = [2, 2];
    let stack = LayerStack::new(
        0,
        size,
        filled(size, Color32::TRANSPARENT),
        filled(size, Color32::TRANSPARENT),
    );
    let clean = stack
        .layers()
        .iter()
        .find(|l| l.kind == LayerKind::Clean)
        .map(|l| l.id)
        .expect("the clean base layer is always present");
    (stack, clean)
}

/// (a) A base row must be representable as the primary row AND must read as selected from that
/// alone: a freshly loaded page seeds `panel_primary` while deliberately leaving
/// `panel_selection` empty, so a selection-only highlight rule would show nothing at all — which
/// is the reported bug.
#[test]
fn a_base_row_is_keyed_and_is_highlighted_by_being_the_primary_row() {
    let (stack, clean) = base_stack_with_clean();
    let ps = PsEditorTabState {
        stack: Some(stack),
        panel_primary: Some(RowSel::Base(clean)),
        ..Default::default()
    };

    let rows = ps.build_panel_rows();
    let base_sels: Vec<Option<RowSel>> = rows
        .iter()
        .filter_map(|r| match r {
            PanelRow::Leaf(l) if l.is_base => Some(l.sel.clone()),
            PanelRow::Leaf(_) | PanelRow::Group(_) => None,
        })
        .collect();
    assert!(
        base_sels.iter().all(Option::is_some),
        "a base leaf must carry a RowSel so it can become the primary row: {base_sels:?}"
    );
    assert!(
        base_sels.contains(&Some(RowSel::Base(clean))),
        "the Клин row must be keyed as RowSel::Base"
    );

    let empty = HashSet::new();
    assert!(
        row_is_selected(Some(&RowSel::Base(clean)), &empty, ps.panel_primary.as_ref()),
        "the primary row is highlighted even with an empty multi-selection"
    );
}

/// (b) The user-visible default: a page opens with `Клин` as the active row, not with the
/// «Выберите слой» hint. `poll_loader` clears `panel_primary` and then calls exactly this.
#[test]
fn a_loaded_page_makes_the_clean_base_layer_the_primary_row() {
    let (stack, clean) = base_stack_with_clean();
    let mut ps = PsEditorTabState {
        stack: Some(stack),
        // Exactly the state `poll_loader` leaves behind before it normalizes.
        panel_primary: None,
        ..Default::default()
    };

    ps.normalize_panel_primary();

    assert_eq!(ps.panel_primary, Some(RowSel::Base(clean)));
    assert_eq!(
        ps.stack
            .as_ref()
            .and_then(|s| s.layer(clean))
            .map(|l| l.kind),
        Some(LayerKind::Clean),
        "the seeded primary must be the Клин base layer, not Исходник"
    );
}

/// No page loaded ⇒ nothing to point at. The invariant is scoped to a resident page, and
/// asserting `Some` unconditionally would be wrong before the first load finishes.
#[test]
fn the_primary_row_stays_none_while_no_page_is_loaded() {
    let mut ps = PsEditorTabState::default();
    ps.normalize_panel_primary();
    assert_eq!(ps.panel_primary, None);
}

/// (c) Deleting the primary raster must re-point the primary at the stack's own fallback. Before
/// this, `panel_primary` kept naming the dead layer and the controls strip rendered NOTHING —
/// not even its hint — because `draw_active_controls` bails on an unresolvable id.
#[test]
fn deleting_the_primary_raster_repoints_the_primary_at_the_stack_fallback() {
    let (mut stack, clean) = base_stack_with_clean();
    let raster = stack.add_raster_layer();
    stack.set_active(raster);
    let mut ps = PsEditorTabState {
        stack: Some(stack),
        panel_primary: Some(RowSel::Raster(raster)),
        panel_selection: [RowSel::Raster(raster)].into_iter().collect(),
        panel_anchor: Some(RowSel::Raster(raster)),
        ..Default::default()
    };

    // The no-doc removal path (`apply_panel_actions`' fallback), which never reaches a projection.
    assert!(
        ps.stack
            .as_mut()
            .expect("page resident")
            .remove_layer(raster)
    );
    ps.normalize_panel_primary();

    assert_eq!(
        ps.panel_primary,
        Some(RowSel::Base(clean)),
        "the primary must fall back to Клин, never dangle on the deleted raster"
    );
    assert!(
        ps.panel_selection.is_empty(),
        "a row that no longer exists must leave the multi-selection too"
    );
    assert_eq!(ps.panel_anchor, None);
}

/// A still-valid primary is left exactly where it is: normalization repairs, it does not reset
/// the user's choice on every projection.
#[test]
fn a_valid_primary_row_survives_normalization() {
    let (mut stack, _clean) = base_stack_with_clean();
    let raster = stack.add_raster_layer();
    // The active layer is deliberately NOT the primary row, so a blind "follow active" would fail.
    stack.set_active(raster);
    let mut ps = PsEditorTabState {
        stack: Some(stack),
        panel_primary: Some(RowSel::Raster(raster)),
        ..Default::default()
    };
    ps.normalize_panel_primary();
    assert_eq!(ps.panel_primary, Some(RowSel::Raster(raster)));
}

/// A group the stack still holds but whose last member is gone renders NO row
/// (`tree::build_unified_tree` brackets a header around a run of member leaves), so a primary
/// left on it is dangling even though `group_by_uid` still resolves.
#[test]
fn a_group_emptied_of_its_last_member_is_treated_as_dangling() {
    let (mut stack, clean) = base_stack_with_clean();
    let raster = stack.add_raster_layer();
    let group = stack.add_group("g".to_string());
    stack.set_layer_group(raster, Some(group));
    let uid = stack
        .group(group)
        .expect("group just added")
        .uid
        .to_string();
    let mut ps = PsEditorTabState {
        stack: Some(stack),
        panel_primary: Some(RowSel::Group(uid.clone())),
        ..Default::default()
    };

    // While the group still owns the raster it is a real row and must be left alone.
    ps.normalize_panel_primary();
    assert_eq!(ps.panel_primary, Some(RowSel::Group(uid.clone())));

    // Deleting the last member leaves the group in the stack but removes its row.
    assert!(
        ps.stack
            .as_mut()
            .expect("page resident")
            .remove_layer(raster)
    );
    ps.normalize_panel_primary();
    assert_eq!(
        ps.panel_primary,
        Some(RowSel::Base(clean)),
        "an emptied group has no row, so the primary must fall back to the active layer"
    );
}

/// A `RowSel` whose id resolves to a layer of the WRONG kind is dangling too: it would drive
/// `draw_active_controls` into the raster arm — delete / merge / bake — for a base layer.
#[test]
fn a_base_id_wearing_the_raster_variant_is_treated_as_dangling() {
    let (stack, clean) = base_stack_with_clean();
    let mut ps = PsEditorTabState {
        stack: Some(stack),
        panel_primary: Some(RowSel::Raster(clean)),
        ..Default::default()
    };
    ps.normalize_panel_primary();
    assert_eq!(ps.panel_primary, Some(RowSel::Base(clean)));
}

/// (d) The structural lock, re-expressed after base rows became selectable: whatever the
/// modifiers, a base row is a SOLO primary and never enters `panel_selection` — which is the
/// only thing `apply_group_op` reads, so a base layer can never be grouped, ungrouped or
/// deleted with a group.
#[test]
fn a_base_row_can_never_join_a_multi_selection() {
    let (mut stack, clean) = base_stack_with_clean();
    let raster = stack.add_raster_layer();
    let mut ps = PsEditorTabState {
        stack: Some(stack),
        ..Default::default()
    };
    let order = vec![RowSel::Raster(raster)];

    for mods in [
        egui::Modifiers::default(),
        egui::Modifiers::COMMAND,
        egui::Modifiers::SHIFT,
    ] {
        // Seed a real multi-selection first, so "cleared" is an observable effect.
        ps.select_row(RowSel::Raster(raster), egui::Modifiers::default(), &order);
        assert!(!ps.panel_selection.is_empty());

        ps.select_row(RowSel::Base(clean), mods, &order);
        assert_eq!(ps.panel_primary, Some(RowSel::Base(clean)));
        assert!(
            ps.panel_selection.is_empty(),
            "a base row must not join the multi-selection (mods {mods:?})"
        );
        assert_eq!(ps.panel_anchor, None);
    }
}

/// The other half of that lock: base rows are absent from the Shift-range order, so a range
/// dragged over the bottom of the panel cannot sweep `Исходник`/`Клин` into the selection.
#[test]
fn the_shift_range_order_excludes_base_rows() {
    let (mut stack, _clean) = base_stack_with_clean();
    let raster = stack.add_raster_layer();
    let ps = PsEditorTabState {
        stack: Some(stack),
        ..Default::default()
    };
    let rows = ps.build_panel_rows();
    let order = selectable_row_order(&rows);
    assert_eq!(
        order,
        vec![RowSel::Raster(raster)],
        "only the user raster is range-selectable; the two base rows are locked out"
    );
}

/// A collapsed group emits no member rows, so the header borrows the primary highlight —
/// otherwise the active layer would be invisible whenever its group is folded.
#[test]
fn a_collapsed_group_header_carries_the_hidden_primary_highlight() {
    let empty = HashSet::new();
    let primary = RowSel::Raster(7);
    assert!(
        group_row_is_selected("g1", &empty, Some(&primary), true, Some("g1")),
        "a collapsed group holding the primary row is highlighted"
    );
    assert!(
        !group_row_is_selected("g1", &empty, Some(&primary), false, Some("g1")),
        "an EXPANDED group must not steal its member's highlight — the member row shows it"
    );
    assert!(
        !group_row_is_selected("g2", &empty, Some(&primary), true, Some("g1")),
        "an unrelated collapsed group is not highlighted"
    );
    assert!(
        group_row_is_selected("g1", &empty, Some(&RowSel::Group("g1".to_owned())), false, None),
        "a group that IS the primary row is highlighted regardless of collapse"
    );
}

// ---------------------------------------------------------------------------------------
// Region-tool host hooks: the deferred action queue, the write-region apply path, and the
// seventh dock tab's visibility.
// ---------------------------------------------------------------------------------------

/// A project with no pages and no real paths. Nothing this file's tool-action tests reach
/// touches the disk: with no `LayerDoc` bound, `route_to_doc` returns before it ever looks at
/// `project.paths`.
fn empty_project() -> ProjectData {
    use ms_project::{CanvasSettings, ProjectPaths};
    let empty = std::path::PathBuf::new;
    ProjectData {
        project_dir: empty(),
        image_dir: empty(),
        pages: Vec::new(),
        bubbles: Arc::new(Vec::new()),
        paths: ProjectPaths {
            project_dir: empty(),
            title_dir: empty(),
            notes_file: empty(),
            char_favorites_file: empty(),
            color_presets_file: empty(),
            bubbles_file: empty(),
            src_dir: empty(),
            clean_layers_dir: empty(),
            cleaned_dir: empty(),
            alt_vers_dir: empty(),
            saved_dir: empty(),
            image_bubbles_dir: empty(),
            text_images_dir: empty(),
            layers_dir: empty(),
            text_detection_dir: empty(),
            characters_dir: empty(),
            terms_file: empty(),
            settings_file: empty(),
            unsaved_dir: empty(),
            unsaved_bubbles_file: empty(),
            unsaved_clean_layers_dir: empty(),
            unsaved_image_bubbles_dir: empty(),
            unsaved_text_images_dir: empty(),
            unsaved_layers_dir: empty(),
        },
        comic_type: None,
        canvas_settings: CanvasSettings::default(),
        settings_data: serde_json::Value::Null,
        session: Default::default(),
    }
}

/// A tool that queues exactly the writes it is handed, so the TAB half of the out-channel can
/// be exercised without inventing a real region tool.
#[derive(Default)]
struct QueueingTool {
    queued: Vec<tools::PsToolAction>,
    wants_panel: bool,
}

impl PsTool for QueueingTool {
    fn id(&self) -> PsToolId {
        PsToolId::Brush
    }
    fn title(&self) -> &'static str {
        "queueing"
    }
    fn interact(&mut self, _ctx: &mut PsToolContext<'_>) -> ToolOutcome {
        ToolOutcome::default()
    }
    fn draw_overlay(
        &self,
        _painter: &egui::Painter,
        _view: &viewport::ViewTransform,
        _pointer_image: Option<Pos2>,
    ) {
    }
    fn has_options(&self) -> bool {
        false
    }
    fn hotkey_rows(&self) -> Vec<tools::PsHotkeyRow> {
        Vec::new()
    }
    fn gesture_in_flight(&self) -> bool {
        false
    }
    fn wants_main_panel(&self) -> bool {
        self.wants_panel
    }
    fn take_actions(&mut self) -> Vec<tools::PsToolAction> {
        std::mem::take(&mut self.queued)
    }
}

/// A solid `w`x`h` premultiplied source rect.
fn solid(w: usize, h: usize, color: Color32) -> ColorImage {
    ColorImage::new([w, h], vec![color; w * h])
}

/// A write request for page 0 with the given label.
fn write_action(origin: [usize; 2], pixels: ColorImage, label: &str) -> tools::PsToolAction {
    tools::PsToolAction::WriteRegion(tools::ToolRegionWrite {
        page_idx: 0,
        origin,
        pixels,
        coverage: None,
        label: label.to_string(),
    })
}

/// A tab state whose only tool queues `actions`, on a two-base-layer page 0.
fn tab_with_queued(actions: Vec<tools::PsToolAction>) -> (PsEditorTabState, LayerId) {
    let (stack, clean) = base_stack_with_clean();
    let tool = QueueingTool {
        queued: actions,
        wants_panel: false,
    };
    let ps = PsEditorTabState {
        stack: Some(stack),
        active_page_idx: Some(0),
        tools: vec![Box::new(tool)],
        active_tool_idx: 0,
        ..Default::default()
    };
    (ps, clean)
}

/// The `Клин` half of the route, asserted against the REAL shared model rather than inferred:
/// a write onto the base layer must reach `CleanOverlaysModel`, because that layer is not
/// persisted by the layer document at all and the pixels would otherwise die at the next page
/// switch.
#[test]
fn a_queued_write_onto_klin_reaches_the_clean_overlay_model() {
    let project = empty_project();
    let model = Arc::new(Mutex::new(CleanOverlaysModel::new_from_pages(&[
        std::path::PathBuf::from("0.png"),
    ])));
    assert!(
        model
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ensure_overlay(0, [2, 2]),
        "the overlay is materialized at the page size"
    );
    let (mut ps, _clean) = tab_with_queued(vec![write_action(
        [0, 0],
        solid(2, 2, Color32::RED),
        "region write",
    )]);
    ps.set_overlays_model(Arc::clone(&model));

    assert!(ps.apply_tool_actions(&project));

    let locked = model
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let rgba = locked.overlay_rgba(0).expect("the overlay is materialized");
    assert_eq!(
        rgba.get_pixel(0, 0).0,
        [255, 0, 0, 255],
        "the Клин write must be pushed into the shared model, straight-alpha"
    );
}

/// A request naming a page that is no longer resident is DROPPED, not applied to whatever page
/// happens to be open: a worker result can easily outlive a page switch, and landing it would
/// paint one page's patch onto another.
#[test]
fn a_write_for_another_page_is_dropped() {
    let project = empty_project();
    let (mut ps, clean) = tab_with_queued(vec![tools::PsToolAction::WriteRegion(
        tools::ToolRegionWrite {
            page_idx: 4,
            origin: [0, 0],
            pixels: solid(2, 2, Color32::RED),
            coverage: None,
            label: "stale".to_string(),
        },
    )]);

    assert!(!ps.apply_tool_actions(&project));

    assert_eq!(
        ps.stack
            .as_ref()
            .and_then(|s| s.layer(clean))
            .map(|l| l.image.pixels[0]),
        Some(Color32::TRANSPARENT),
        "a stale request must leave the resident page untouched"
    );
}

/// The queue is DRAINED once per frame: a second pass must find nothing, or a commit would be
/// recorded twice and undo would need two steps to take back one edit.
#[test]
fn the_action_queue_is_drained_by_one_pass() {
    let project = empty_project();
    let model = klin_model();
    let (mut ps, _clean) = tab_with_queued(vec![write_action(
        [0, 0],
        solid(2, 2, Color32::RED),
        "region write",
    )]);
    ps.set_overlays_model(Arc::clone(&model));
    assert!(ps.apply_tool_actions(&project));
    assert!(!ps.apply_tool_actions(&project), "the queue is empty now");
    let mut locked = model.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(locked.undo_overlay_history(), "the write is one clean-history step");
    assert!(!locked.undo_overlay_history(), "and only one");
}

/// A clean-overlay model of one page whose overlay is materialized at the 2x2 test page size.
fn klin_model() -> Arc<Mutex<CleanOverlaysModel>> {
    let model = Arc::new(Mutex::new(CleanOverlaysModel::new_from_pages(&[
        std::path::PathBuf::from("0.png"),
    ])));
    assert!(
        model
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ensure_overlay(0, [2, 2]),
        "the overlay is materialized at the page size"
    );
    model
}

/// Full coverage is a plain replace, and the returned rect is the written region in the
/// destination's own pixels.
#[test]
fn a_full_coverage_write_replaces_the_destination() {
    let mut dst = solid(4, 4, Color32::TRANSPARENT);
    let src = solid(2, 2, Color32::RED);
    let dirty = blend_premul_region(&mut dst, [1, 1], &src, None).expect("the rect is inside");
    assert_eq!((dirty.min_x, dirty.min_y, dirty.max_x, dirty.max_y), (1, 1, 2, 2));
    assert_eq!(dst.pixels[5], Color32::RED, "(1,1) of a 4-wide destination");
    assert_eq!(dst.pixels[0], Color32::TRANSPARENT, "outside the rect is untouched");
}

/// Coverage 255 must be bit-identical to no coverage at all — that is what lets a feathered
/// patch's opaque interior stay exact — and coverage 0 must leave the destination alone.
#[test]
fn coverage_extremes_match_replace_and_no_op() {
    let src = solid(2, 2, Color32::from_rgba_premultiplied(10, 20, 30, 200));
    let mut opaque = solid(2, 2, Color32::TRANSPARENT);
    blend_premul_region(&mut opaque, [0, 0], &src, Some(&[255u8; 4][..])).expect("inside");
    assert_eq!(opaque.pixels, src.pixels);

    let mut untouched = solid(2, 2, Color32::BLUE);
    blend_premul_region(&mut untouched, [0, 0], &src, Some(&[0u8; 4][..])).expect("inside");
    assert_eq!(untouched.pixels, vec![Color32::BLUE; 4]);
}

/// A mid-range coverage interpolates every premultiplied channel toward the source.
#[test]
fn a_partial_coverage_lerps_toward_the_source() {
    let mut dst = solid(1, 1, Color32::from_rgba_premultiplied(0, 0, 0, 0));
    let src = solid(1, 1, Color32::from_rgba_premultiplied(200, 100, 50, 255));
    blend_premul_region(&mut dst, [0, 0], &src, Some(&[128u8][..])).expect("inside");
    let px = dst.pixels[0];
    // round(200 * 128 / 255) = 100, round(100 * 128/255) = 50, round(50*128/255) = 25.
    assert_eq!((px.r(), px.g(), px.b(), px.a()), (100, 50, 25, 128));
}

/// A rect hanging off the destination is CLIPPED, never refused and never a panic: a region
/// tool works in page pixels and its ROI legitimately reaches the page edge.
#[test]
fn a_write_overhanging_the_layer_is_clipped() {
    let mut dst = solid(2, 2, Color32::TRANSPARENT);
    let src = solid(4, 4, Color32::RED);
    let dirty = blend_premul_region(&mut dst, [1, 1], &src, None).expect("part of it is inside");
    assert_eq!((dirty.min_x, dirty.min_y, dirty.max_x, dirty.max_y), (1, 1, 1, 1));
    assert_eq!(dst.pixels[3], Color32::RED);
    assert_eq!(dst.pixels[0], Color32::TRANSPARENT);

    // Entirely outside is a no-op, reported as such.
    assert!(blend_premul_region(&mut dst, [9, 9], &src, None).is_none());
}

/// A coverage buffer whose length does not match the source rect is REFUSED, not padded:
/// silently filling the difference would land a half-written patch (`CLAUDE.md` §11).
#[test]
fn a_wrongly_sized_coverage_buffer_is_refused() {
    let mut dst = solid(4, 4, Color32::TRANSPARENT);
    let src = solid(2, 2, Color32::RED);
    assert!(blend_premul_region(&mut dst, [0, 0], &src, Some(&[255u8; 3][..])).is_none());
    assert!(blend_premul_region(&mut dst, [0, 0], &src, Some(&[255u8; 5][..])).is_none());
    assert_eq!(dst.pixels, vec![Color32::TRANSPARENT; 16], "nothing was written");
}

/// The seventh dock tab follows the ACTIVE tool, not a stored user flag: switching to a tool
/// that owns a panel shows it, switching away hides it again.
#[test]
fn the_tool_panel_tab_follows_the_active_tool() {
    let tools: Vec<Box<dyn PsTool>> = vec![
        Box::new(QueueingTool {
            queued: Vec::new(),
            wants_panel: false,
        }),
        Box::new(QueueingTool {
            queued: Vec::new(),
            wants_panel: true,
        }),
    ];
    assert!(!tool_panel_visible(&tools, 0));
    assert!(tool_panel_visible(&tools, 1));
    // An out-of-range index answers `false` rather than panicking: the dock declaration runs
    // every frame, including before the tool list is ever indexed.
    assert!(!tool_panel_visible(&tools, 9));
    assert!(!tool_panel_visible(&[], 0));
}

/// None of the SHIPPED tools asks for the panel, so the default arrangement is unchanged by
/// the tab's existence — the seventh panel is declared but never drawn today.
#[test]
fn no_shipped_tool_opens_the_tool_panel() {
    let ps = PsEditorTabState::default();
    for idx in 0..ps.tools.len() {
        assert!(
            !tool_panel_visible(&ps.tools, idx),
            "tool {idx} unexpectedly asks for a dock panel"
        );
    }
}


// ---------------------------------------------------------------------------------------
// Structural edits (band order / pin) through the shared doc: doc-owned text pin meta.
// ---------------------------------------------------------------------------------------

use ms_models::layer_model::history::{LayerEditKind, NodeGeometry};
use ms_models::layer_model::layer_doc::{
    DecodedPagePayload, LayerDoc, LayerNode, NodeBody, NodeKind,
};

// Node uids must be real UUIDs: the stack projection parses them (`sync_view_from_doc`).
const R1: &str = "00000000-0000-4000-8000-000000000001";
const R2: &str = "00000000-0000-4000-8000-000000000002";
const T: &str = "00000000-0000-4000-8000-0000000000aa";

/// A unique, fresh scratch directory under the system temp dir (the crate has no `tempfile`
/// dev-dependency). Removed by [`ScratchDir`]'s drop.
struct ScratchDir(std::path::PathBuf);

impl ScratchDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "ms_ps_editor_{tag}_{}_{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        Self(dir)
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        // Best-effort cleanup of a test scratch dir; a leftover temp dir fails nothing.
        if let Err(err) = std::fs::remove_dir_all(&self.0) {
            eprintln!("scratch cleanup {}: {err}", self.0.display());
        }
    }
}

/// `empty_project` with real staging (`unsaved_layers_dir`) and committed (`layers_dir`) dirs.
fn project_in(dir: &ScratchDir) -> ProjectData {
    let mut project = empty_project();
    project.paths.unsaved_layers_dir = dir.0.join("unsaved_layers");
    project.paths.layers_dir = dir.0.join("layers");
    project
}

/// A 2x2 doc node of `kind` at unified `z`; a text node carries the given doc-owned pin meta.
fn doc_node(uid: &str, kind: NodeKind, z: u32, pinned: bool) -> LayerNode {
    let image = filled([2, 2], Color32::RED);
    let body = match kind {
        NodeKind::Raster => NodeBody::Raster {
            base_image: image.clone(),
            display_image: image,
            effects: Vec::new(),
            base_file: format!("{uid}.png"),
            mask_clip: None,
        },
        NodeKind::Text => NodeBody::Text {
            render_data: serde_json::json!({"text_params": {"text": uid}}),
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
        group_uid: None,
        text_layer_idx: (kind == NodeKind::Text).then_some(0),
        text_pinned: kind == NodeKind::Text && pinned,
        text_pinned_by_group: false,
        transform: TransformRec { cx: 1.0, cy: 1.0, rotation: 0.0, scale: 1.0 },
        deform: None,
        generation: 0,
        pixels_dirty: kind == NodeKind::Raster,
        surface_binding: None,
        body,
    }
}

/// A PS tab on page 0 wired to a doc holding raster `R1` (z0), raster `R2` (z1) and pinned text
/// `T` (z2), projected exactly like a page load (`materialize_text_runtime_from_doc` then
/// `sync_view_from_doc`). The page is flushed synchronously to staging first, so the manifest the
/// structural edits address exists. `with_saver` enables the background saver AFTER that flush.
fn ps_on_doc_page(project: &ProjectData, with_saver: bool) -> (PsEditorTabState, Arc<Mutex<LayerDoc>>) {
    let mut doc = LayerDoc::new();
    doc.insert_decoded_page(
        0,
        DecodedPagePayload {
            nodes: vec![
                doc_node(R1, NodeKind::Raster, 0, false),
                doc_node(R2, NodeKind::Raster, 1, false),
                doc_node(T, NodeKind::Text, 2, true),
            ],
            groups: Vec::new(),
        },
    );
    doc.flush_page(0, &project.paths.unsaved_layers_dir, None).expect("seed staging manifest");
    if with_saver {
        doc.enable_background_saver(None);
    }
    let doc = Arc::new(Mutex::new(doc));
    let (stack, _clean) = base_stack_with_clean();
    let mut ps = PsEditorTabState {
        stack: Some(stack),
        active_page_idx: Some(0),
        ..Default::default()
    };
    ps.set_layer_doc(Arc::clone(&doc));
    ps.materialize_text_runtime_from_doc(0);
    ps.sync_view_from_doc(0);
    (ps, doc)
}

/// Doc node `uid` of page 0.
fn find_node<'a>(doc: &'a LayerDoc, uid: &str) -> Option<&'a LayerNode> {
    doc.page(0).and_then(|page| page.nodes.iter().find(|n| n.uid == uid))
}

/// The staging manifest's pinned flag of text `uid` on page 0.
fn disk_text_pinned(project: &ProjectData, uid: &str) -> Option<bool> {
    persist::load_page_text_nodes(&project.paths.unsaved_layers_dir, None, 0)
        .expect("read staging text nodes")
        .into_iter()
        .find(|n| n.uid == uid)
        .map(|n| n.pinned)
}

/// The staging manifest's unified band order of page 0, as node uids (bottom-to-top).
fn disk_band_uids(project: &ProjectData) -> Vec<String> {
    persist::load_page_bands(&project.paths.unsaved_layers_dir, None, 0)
        .iter()
        .filter_map(|b| match b {
            Band::Raster { uid, .. } | Band::PinnedText { uid, .. } | Band::Surface { uid, .. } => Some(uid.clone()),
            Band::TextGroup { .. } => None,
        })
        .collect()
}

/// Text runtimes are materialized from the doc's pin meta with NO disk read, and a runtime whose
/// uid left the doc is dropped; with no doc the runtimes clear instead of leaking a prior page.
#[test]
fn text_runtimes_are_materialized_from_the_doc_pin_meta() {
    let dir = ScratchDir::new("materialize");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    assert_eq!(ps.text_layers.len(), 1);
    assert!(ps.text_layers[0].pinned, "pin meta comes from the doc node");

    // A doc-side pin edit (another path) is picked up by the next materialization.
    assert!(doc.lock().expect("doc lock").set_text_pin_meta(0, T, false, true));
    ps.materialize_text_runtime_from_doc(0);
    assert!(!ps.text_layers[0].pinned);
    assert!(ps.text_layers[0].pinned_by_group);

    // The node leaves the doc: its runtime is dropped.
    assert!(doc.lock().expect("doc lock").remove_node(0, T));
    ps.materialize_text_runtime_from_doc(0);
    assert!(ps.text_layers.is_empty());

    // No doc page at all (not resident): nothing to materialize.
    ps.text_layers.push(PsTextLayer::meta_from_node("stale".into(), "stale".into(), 0, None, true, false));
    ps.materialize_text_runtime_from_doc(7);
    assert!(ps.text_layers.is_empty(), "a non-resident page leaves no stale runtimes");
}

/// Saver-less doc: a band move takes the synchronous fallback — the manifest is written
/// immediately, the doc z / pin meta and the local runtime agree with it.
#[test]
fn a_band_move_without_a_saver_writes_synchronously() {
    let dir = ScratchDir::new("sync_band");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);

    // Text `T` (top) one step down: it hops below `R2`.
    ps.move_band_one(RowSel::Text(T.into()), false, &project);
    assert_eq!(disk_band_uids(&project), [R1, T, R2]);
    {
        let guard = doc.lock().expect("doc lock");
        let z = |uid: &str| find_node(&guard, uid).map(|n| n.z);
        assert!(z(R1) < z(T) && z(T) < z(R2), "doc mirrors the move");
        assert!(find_node(&guard, T).is_some_and(|n| n.text_pinned));
    }
    assert!(ps.text_layers[0].pinned);
}

/// With a saver: a band move persists the rasters and the order as saver jobs applied in FIFO
/// order (no synchronous `flush_page`), and the doc + local state update immediately.
#[test]
fn a_band_move_with_a_saver_lands_after_the_barrier() {
    let dir = ScratchDir::new("saver_band");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, true);

    ps.move_band_one(RowSel::Text(T.into()), false, &project);
    {
        let guard = doc.lock().expect("doc lock");
        let z = |uid: &str| find_node(&guard, uid).map(|n| n.z);
        assert!(z(R1) < z(T) && z(T) < z(R2), "doc mirrors the move at once");
        assert!(guard.page_has_pending_save(0));
    }
    assert!(ps.text_layers[0].pinned, "a pinned band move keeps the text pinned");

    let handle = doc.lock().expect("doc lock").saver_handle().expect("saver enabled");
    assert!(handle.barrier_blocking().is_empty(), "no failed page");
    assert_eq!(disk_band_uids(&project), [R1, T, R2]);
    assert_eq!(disk_text_pinned(&project, T), Some(true));
}
// ---------------------------------------------------------------------------------------
// Doc-level composite meta: group eye / opacity and the text eye reach the shared doc.
// ---------------------------------------------------------------------------------------

const G: &str = "00000000-0000-4000-8000-0000000000b1";

/// `ps_on_doc_page` plus a visible, opaque group `G` holding raster `R1` and text `T`, added to
/// the doc and projected (the PS view of a page whose group came from disk).
fn ps_on_doc_page_with_group(project: &ProjectData) -> (PsEditorTabState, Arc<Mutex<LayerDoc>>) {
    let (mut ps, doc) = ps_on_doc_page(project, false);
    {
        let mut guard = doc.lock().expect("doc lock");
        guard.add_group(
            0,
            persist::GroupMeta {
                uid: G.to_string(),
                name: "G".to_string(),
                visible: true,
                opacity: 1.0,
                collapsed: false,
            },
        );
        guard.set_group(0, R1, Some(G.to_string()));
        guard.set_group(0, T, Some(G.to_string()));
    }
    ps.sync_view_from_doc(0);
    (ps, doc)
}

/// The doc's `(visible, opacity)` of group `G` on page 0.
fn doc_group_meta(doc: &Arc<Mutex<LayerDoc>>) -> Option<(bool, f32)> {
    let guard = doc.lock().expect("doc lock");
    guard
        .page(0)
        .and_then(|page| page.groups.iter().find(|g| g.uid == G))
        .map(|g| (g.visible, g.opacity))
}

/// The kind of the doc history's next undo step.
fn doc_peek_undo(doc: &Arc<Mutex<LayerDoc>>) -> Option<LayerEditKind> {
    doc.lock().expect("doc lock").peek_undo_kind()
}

/// The stack's `(visible, opacity)` of group `G`.
fn stack_group_meta(ps: &PsEditorTabState) -> Option<(bool, f32)> {
    ps.group_meta_value(G).map(|v| (v.visible, v.opacity))
}

/// The group eye writes the DOC (so typing and export see it), bumps its version, survives the
/// projection that any later doc edit triggers, persists, and undoes / redoes through the doc.
#[test]
fn a_group_eye_toggle_reaches_the_doc_and_survives_a_doc_sync() {
    let dir = ScratchDir::new("group_eye");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page_with_group(&project);
    let v0 = doc.lock().expect("doc lock").version();

    ps.apply_group_op(GroupOp::ToggleGroupVisible(G.to_string()), &project);
    assert_eq!(doc_group_meta(&doc), Some((false, 1.0)), "the doc group is hidden");
    assert!(doc.lock().expect("doc lock").version() > v0, "the doc version bumped");
    assert_eq!(stack_group_meta(&ps), Some((false, 1.0)));

    // An unrelated doc edit re-projects the stack from the doc: the group stays hidden.
    ps.edit_doc_node(0, |doc| doc.set_opacity(0, R2, 0.5));
    assert_eq!(stack_group_meta(&ps), Some((false, 1.0)), "the toggle survives sync_view_from_doc");

    // Persisted through the doc page save, in the manifest's group record.
    let disk = persist::load_page_rasters(&project.paths.unsaved_layers_dir, None, 0).expect("read staging");
    assert!(disk.groups.iter().any(|g| g.uid == G && !g.visible), "the hidden group reached disk");

    assert_eq!(doc_peek_undo(&doc), Some(LayerEditKind::GroupVisibility), "one undo step per eye toggle");
    assert!(ps.undo(&project));
    assert_eq!(doc_group_meta(&doc), Some((true, 1.0)), "undo shows the group again, in the doc");
    assert!(ps.redo(&project));
    assert_eq!(doc_group_meta(&doc), Some((false, 1.0)), "redo hides it again");
}

/// A group opacity drag writes the doc on every value change but records ONE undo step for the
/// whole gesture, closed by the first panel frame without a change.
#[test]
fn a_group_opacity_drag_writes_the_doc_and_records_one_undo_step() {
    let dir = ScratchDir::new("group_opacity");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page_with_group(&project);

    for value in [0.8_f32, 0.6, 0.4] {
        ps.apply_panel_actions(
            PanelActions {
                group_op: Some(GroupOp::GroupOpacity(G.to_string(), value)),
                ..Default::default()
            },
            &project,
        );
        assert_eq!(doc_group_meta(&doc), Some((true, value)), "the doc follows each drag step");
    }
    assert_eq!(doc_peek_undo(&doc), None, "no undo step while the drag is in flight");
    assert!(!ps.undo(&project), "undo waits for the drag to end");
    // The first idle panel frame ends the gesture.
    ps.apply_panel_actions(PanelActions::default(), &project);
    assert_eq!(doc_peek_undo(&doc), Some(LayerEditKind::GroupOpacity), "one undo step for the whole drag");
    ps.apply_panel_actions(PanelActions::default(), &project);

    assert!(ps.undo(&project));
    assert_eq!(doc_group_meta(&doc), Some((true, 1.0)), "undo restores the pre-drag opacity");
    assert_eq!(doc_peek_undo(&doc), None, "idle frames recorded nothing more");
}

/// The PS text eye writes the doc text node's `visible` (typing / export omit it), survives a
/// later projection, is read back by the PS panel, and undoes through the doc.
#[test]
fn the_text_eye_writes_the_doc_node_and_survives_a_doc_sync() {
    let dir = ScratchDir::new("text_eye");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    let text_visible_in_doc = |doc: &Arc<Mutex<LayerDoc>>| {
        find_node(&doc.lock().expect("doc lock"), T).map(|n| n.visible)
    };

    ps.apply_panel_actions(
        PanelActions {
            toggle_visible_text: Some(0),
            ..Default::default()
        },
        &project,
    );
    assert_eq!(text_visible_in_doc(&doc), Some(false), "the doc text node is hidden");
    assert!(!ps.text_layers[0].visible, "the panel reads it back from the doc");

    ps.edit_doc_node(0, |doc| doc.set_opacity(0, R1, 0.5));
    assert!(!ps.text_layers[0].visible, "the eye survives sync_view_from_doc");
    let disk_visible = persist::load_page_text_nodes(&project.paths.unsaved_layers_dir, None, 0)
        .expect("read staging text nodes")
        .into_iter()
        .find(|n| n.uid == T)
        .map(|n| n.visible);
    assert_eq!(disk_visible, Some(false), "the text save persisted the hidden node");

    assert_eq!(doc_peek_undo(&doc), Some(LayerEditKind::Visibility));
    assert!(ps.undo(&project));
    assert_eq!(text_visible_in_doc(&doc), Some(true), "undo shows the text again, in the doc");
    assert!(ps.text_layers[0].visible);
}

/// One group-opacity drag tick is ONE doc version step (the mutator's own bump; `edit_doc_node`
/// adds none on top of it).
#[test]
fn one_group_opacity_tick_bumps_the_doc_version_once() {
    let dir = ScratchDir::new("opacity_bump");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page_with_group(&project);
    let (v0, r0) = {
        let guard = doc.lock().expect("doc lock");
        (guard.version(), guard.page_revision(0))
    };
    ps.apply_group_op(GroupOp::GroupOpacity(G.to_string(), 0.5), &project);
    let guard = doc.lock().expect("doc lock");
    assert_eq!(guard.version(), v0 + 1);
    assert!(guard.page_revision(0) > r0, "the edited page's revision advanced");
    assert_eq!(guard.page_revision(0), guard.version(), "one step: the page stamp is the new version");
}

/// S-050: the per-frame sync keys on the ACTIVE page's revision. An edit of another doc page (a
/// typing edit or preload elsewhere) does not re-project the active page; an edit of the active
/// page does, and records its new revision.
#[test]
fn only_an_edit_of_the_active_page_reprojects_it() {
    let dir = ScratchDir::new("page_revision_sync");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    let projected = ps.last_projected_revision;
    assert_eq!(projected, Some((0, doc.lock().expect("doc lock").page_revision(0))), "the load projection recorded page 0");
    // A marker only a re-projection would undo: `sync_view_from_doc` rebuilds the bands.
    ps.bands.clear();

    {
        let mut guard = doc.lock().expect("doc lock");
        guard.insert_decoded_page(1, DecodedPagePayload { nodes: vec![doc_node(R1, NodeKind::Raster, 0, false)], groups: Vec::new() });
        guard.set_opacity(1, R1, 0.5);
    }
    ps.refresh_view_if_doc_version_changed();
    assert!(ps.bands.is_empty(), "an edit of page 1 did not re-project page 0");
    assert_eq!(ps.last_projected_revision, projected);

    doc.lock().expect("doc lock").set_opacity(0, R1, 0.5);
    ps.refresh_view_if_doc_version_changed();
    assert!(!ps.bands.is_empty(), "an edit of the active page re-projected it");
    assert_eq!(ps.last_projected_revision, Some((0, doc.lock().expect("doc lock").page_revision(0))));
}

/// S-050: a PS funnel edit made only through `node_mut` (no bumping mutator) still marks the edited
/// page changed, so the typing tab re-projects it, and leaves other pages' revisions alone.
#[test]
fn a_node_mut_only_funnel_edit_marks_its_page_changed() {
    let dir = ScratchDir::new("node_mut_funnel");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    let r1 = {
        let mut guard = doc.lock().expect("doc lock");
        guard.insert_decoded_page(1, DecodedPagePayload { nodes: Vec::new(), groups: Vec::new() });
        guard.page_revision(1)
    };
    let r0 = doc.lock().expect("doc lock").page_revision(0);
    assert!(ps.edit_doc_node(0, |doc| {
        if let Some(node) = doc.node_mut(0, R1) {
            node.name = "renamed".to_string();
        }
    }));
    let guard = doc.lock().expect("doc lock");
    assert!(guard.page_revision(0) > r0, "the funnel marked page 0 changed");
    assert_eq!(guard.page_revision(1), r1, "page 1 is untouched");
    drop(guard);
    assert_eq!(ps.last_projected_revision, Some((0, doc.lock().expect("doc lock").page_revision(0))), "the funnel re-projected page 0");
}

/// Review High-2: a deferred (`edit_doc_node`) edit has not reached the autosave gate yet, so it
/// must be visible as `has_deferred_layer_edits` until the flush that persists it — the
/// single-image session reads it as unsaved work. An immediately persisted edit leaves it clear.
#[test]
fn a_deferred_doc_edit_is_reported_until_flushed() {
    let dir = ScratchDir::new("deferred_edits");
    let project = project_in(&dir);
    let (mut ps, _doc) = ps_on_doc_page_with_group(&project);
    assert!(!ps.has_deferred_layer_edits(), "a freshly loaded page owes nothing");
    ps.apply_group_op(GroupOp::ToggleCollapse(G.to_string()), &project);
    assert!(!ps.has_deferred_layer_edits(), "a route_to_doc edit is persisted at once");
    ps.apply_group_op(GroupOp::GroupOpacity(G.to_string(), 0.5), &project);
    assert!(ps.has_deferred_layer_edits(), "an opacity tick defers its persistence");
    ps.flush_layers(&project);
    assert!(!ps.has_deferred_layer_edits(), "the flush persisted it");
}

/// Collapse has ONE owner, the doc: the toggle writes it there and persists at once, a later group
/// eye (whose doc page save also writes the groups) keeps it, and a fresh PS view of the same doc
/// page — leaving the page and coming back — shows it collapsed. No undo step is recorded.
#[test]
fn a_group_collapse_is_doc_owned_persisted_and_survives_a_page_return() {
    let dir = ScratchDir::new("group_collapse");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page_with_group(&project);
    let doc_collapsed = |doc: &Arc<Mutex<LayerDoc>>| {
        let guard = doc.lock().expect("doc lock");
        guard.page(0).and_then(|page| page.groups.iter().find(|g| g.uid == G)).map(|g| g.collapsed)
    };
    let disk_collapsed = |project: &ProjectData| {
        persist::load_page_rasters(&project.paths.unsaved_layers_dir, None, 0)
            .expect("read staging")
            .groups
            .iter()
            .find(|g| g.uid == G)
            .map(|g| g.collapsed)
    };

    ps.apply_group_op(GroupOp::ToggleCollapse(G.to_string()), &project);
    assert_eq!(doc_collapsed(&doc), Some(true), "the doc owns the flag");
    assert!(ps.stack.as_ref().and_then(|s| s.group_by_uid(G)).is_some_and(|g| g.collapsed));
    assert_eq!(disk_collapsed(&project), Some(true), "persisted at once");
    assert!(!ps.layers_dirty, "nothing left for a tab-switch flush to lose");
    assert_eq!(doc_peek_undo(&doc), None, "collapse is view state, never an undo step");

    // The group eye's doc page save writes the doc groups, collapse included.
    ps.apply_group_op(GroupOp::ToggleGroupVisible(G.to_string()), &project);
    assert_eq!(disk_collapsed(&project), Some(true), "the eye's save keeps the collapse");

    // Leaving and returning: a fresh stack projected from the resident doc page.
    let (stack, _clean) = base_stack_with_clean();
    ps.stack = Some(stack);
    ps.materialize_text_runtime_from_doc(0);
    ps.sync_view_from_doc(0);
    assert!(ps.stack.as_ref().and_then(|s| s.group_by_uid(G)).is_some_and(|g| g.collapsed));
}

/// An undo entry whose target was deleted is skipped: the keypress undoes the next applicable edit
/// instead of silently consuming the orphan.
#[test]
fn undo_skips_a_meta_entry_whose_group_was_deleted() {
    let dir = ScratchDir::new("orphan_undo");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page_with_group(&project);
    // Text eye first (older entry), then the group eye (newest entry).
    ps.apply_panel_actions(
        PanelActions {
            toggle_visible_text: Some(0),
            ..Default::default()
        },
        &project,
    );
    ps.apply_group_op(GroupOp::ToggleGroupVisible(G.to_string()), &project);
    assert_eq!(doc_peek_undo(&doc), Some(LayerEditKind::GroupVisibility));
    // The group is deleted elsewhere (structural, no undo entry).
    ps.edit_doc_node(0, |doc| doc.remove_group(0, G));
    assert!(ps.group_meta_value(G).is_none());

    assert!(ps.undo(&project), "one keypress reaches the text eye entry");
    assert!(!doc.lock().expect("doc lock").can_undo(), "the orphan was skipped, the text entry undone");
    let visible = find_node(&doc.lock().expect("doc lock"), T).map(|n| n.visible);
    assert_eq!(visible, Some(true), "the text eye was undone");
}

// ---------------------------------------------------------------------------------------
// The chapter's shared layer history (`LayerDoc`) and the `Клин` routing.
// ---------------------------------------------------------------------------------------

/// The stack layer id of the doc raster `uid`.
fn stack_raster_id(ps: &PsEditorTabState, uid: &str) -> LayerId {
    ps.stack
        .as_ref()
        .and_then(|s| s.layers().iter().find(|l| l.kind == LayerKind::Raster && l.uid.to_string() == uid))
        .map(|l| l.id)
        .expect("the raster is projected onto the stack")
}

/// The doc base pixel 0 of raster `uid` on page 0.
fn doc_base_pixel(doc: &Arc<Mutex<LayerDoc>>, uid: &str) -> Option<Color32> {
    match &find_node(&doc.lock().expect("doc lock"), uid)?.body {
        NodeBody::Raster { base_image, .. } => base_image.pixels.first().copied(),
        NodeBody::Text { .. } | NodeBody::Surface(_) => None,
    }
}

/// A raster pixel write records ONE doc `RasterPixels` step and leaves the clean model alone; undo
/// restores the doc base AND the stack's `image` + `base_image` through the re-projection, redo
/// brings the edit back.
#[test]
fn a_raster_pixel_edit_undoes_through_the_doc_and_reprojects() {
    let dir = ScratchDir::new("pixel_undo");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    let model = klin_model();
    ps.set_overlays_model(Arc::clone(&model));
    let revision_before = model.lock().expect("model lock").revision();
    let r1 = stack_raster_id(&ps, R1);
    if let Some(stack) = ps.stack.as_mut() {
        stack.set_active(r1);
    }
    ps.tools = vec![Box::new(QueueingTool {
        queued: vec![write_action([0, 0], solid(2, 2, Color32::BLUE), "region write")],
        wants_panel: false,
    })];
    ps.active_tool_idx = 0;

    assert!(ps.apply_tool_actions(&project));
    assert_eq!(doc_base_pixel(&doc, R1), Some(Color32::BLUE), "the write reached the doc");
    assert_eq!(doc_peek_undo(&doc), Some(LayerEditKind::RasterPixels));
    assert_eq!(model.lock().expect("model lock").revision(), revision_before, "a raster write spares the clean model");

    assert!(ps.undo(&project));
    assert_eq!(doc_base_pixel(&doc, R1), Some(Color32::RED), "undo restores the doc base");
    let layer = ps.stack.as_ref().and_then(|s| s.layer(r1)).expect("raster resident");
    assert_eq!(layer.image.pixels[0], Color32::RED, "the stack image is re-projected");
    assert_eq!(layer.base_image.pixels[0], Color32::RED, "and its base");

    assert!(ps.redo(&project));
    assert_eq!(doc_base_pixel(&doc, R1), Some(Color32::BLUE));
    let layer = ps.stack.as_ref().and_then(|s| s.layer(r1)).expect("raster resident");
    assert_eq!(layer.image.pixels[0], Color32::BLUE);
}

/// ONE chronology: a `Клин` stroke, a layer edit, a second stroke — undo walks them newest first
/// whatever layer is active, redo walks them back oldest first, and the doc and clean histories
/// each move exactly when their entry is the chosen one.
#[test]
fn undo_and_redo_walk_strokes_and_layer_edits_in_one_chronology() {
    let dir = ScratchDir::new("chronology");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    let model = klin_model();
    ps.set_overlays_model(Arc::clone(&model));
    ps.last_overlay_revision = model.lock().expect("model lock").revision();
    let clean = ps
        .stack
        .as_ref()
        .and_then(|s| s.layers().iter().find(|l| l.kind == LayerKind::Clean).map(|l| l.id))
        .expect("the clean base layer is always present");
    let stroke = |ps: &mut PsEditorTabState, color: Color32| {
        if let Some(stack) = ps.stack.as_mut() {
            stack.set_active(clean);
        }
        ps.tools = vec![Box::new(QueueingTool {
            queued: vec![write_action([0, 0], solid(2, 2, color), "region write")],
            wants_panel: false,
        })];
        ps.active_tool_idx = 0;
        assert!(ps.apply_tool_actions(&project));
    };
    let clean_pixel = |ps: &PsEditorTabState| ps.stack.as_ref().and_then(|s| s.layer(clean)).map(|l| l.image.pixels[0]);
    let text_visible = |doc: &Arc<Mutex<LayerDoc>>| find_node(&doc.lock().expect("doc lock"), T).map(|n| n.visible);

    stroke(&mut ps, Color32::RED);
    ps.apply_panel_actions(PanelActions { toggle_visible_text: Some(0), ..Default::default() }, &project);
    stroke(&mut ps, Color32::BLUE);
    // A user raster active: the routing no longer depends on the active layer.
    let r1 = stack_raster_id(&ps, R1);
    if let Some(stack) = ps.stack.as_mut() {
        stack.set_active(r1);
    }
    assert_eq!(text_visible(&doc), Some(false));

    assert!(ps.undo(&project), "1st undo: the newest action, the second stroke");
    assert_eq!(clean_pixel(&ps), Some(Color32::RED));
    assert_eq!(text_visible(&doc), Some(false), "the layer edit is still applied");
    assert!(ps.undo(&project), "2nd undo: the layer edit");
    assert_eq!(text_visible(&doc), Some(true));
    assert_eq!(clean_pixel(&ps), Some(Color32::RED), "the first stroke is still applied");
    assert!(ps.undo(&project), "3rd undo: the first stroke");
    assert_eq!(clean_pixel(&ps), Some(Color32::TRANSPARENT));
    assert!(!ps.undo(&project), "nothing left");

    assert!(ps.redo(&project), "1st redo: the first stroke");
    assert_eq!(clean_pixel(&ps), Some(Color32::RED));
    assert_eq!(text_visible(&doc), Some(true));
    assert!(ps.redo(&project), "2nd redo: the layer edit");
    assert_eq!(text_visible(&doc), Some(false));
    assert_eq!(clean_pixel(&ps), Some(Color32::RED));
    assert!(ps.redo(&project), "3rd redo: the second stroke");
    assert_eq!(clean_pixel(&ps), Some(Color32::BLUE));
    assert_eq!(
        ps.last_overlay_revision,
        model.lock().expect("model lock").revision(),
        "this tab's own clean steps are adopted, so no reload follows"
    );
}

/// A cleaning-tab stroke on top of the clean history is never undone from PS: the keypress takes the
/// next PS action (here a layer edit), the cleaning stroke stays, and the notice explains why this
/// tab's own stroke beneath it is out of reach.
#[test]
fn a_cleaning_tab_stroke_on_top_is_not_undone_from_ps() {
    let dir = ScratchDir::new("foreign_clean");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    let model = klin_model();
    ps.set_overlays_model(Arc::clone(&model));
    ps.tools = vec![Box::new(QueueingTool {
        queued: vec![write_action([0, 0], solid(2, 2, Color32::RED), "region write")],
        wants_panel: false,
    })];
    ps.active_tool_idx = 0;
    assert!(ps.apply_tool_actions(&project), "a PS stroke");
    ps.apply_panel_actions(PanelActions { toggle_visible_text: Some(0), ..Default::default() }, &project);
    // The cleaning tab paints on top (an unstamped write).
    assert!(model.lock().expect("model lock").replace_region(
        0,
        [2, 2],
        ms_models::clean_overlays_model::RegionPx { x: 1, y: 1, w: 1, h: 1 },
        &solid(1, 1, Color32::GREEN)
    ));
    let model_pixel = |x: u32, y: u32| model.lock().expect("model lock").overlay_rgba(0).map(|rgba| rgba.get_pixel(x, y).0);

    assert!(ps.undo(&project), "the keypress takes the layer edit");
    assert_eq!(find_node(&doc.lock().expect("doc lock"), T).map(|n| n.visible), Some(true));
    assert_eq!(model_pixel(1, 1), Some([0, 255, 0, 255]), "the cleaning-tab stroke stays");
    assert!(ps.history_notice.is_some(), "the notice explains the skipped stroke");
    assert!(ps.history_status_lines().iter().any(|line| Some(line) == ps.history_notice.as_ref()), "and is shown");
    assert!(!ps.undo(&project), "the PS stroke beneath the cleaning stroke is out of reach");
    assert_eq!(model_pixel(0, 0), Some([255, 0, 0, 255]));
}

/// The pure chronology rule: undo takes the newer top, redo the older; a missing side yields the
/// other.
#[test]
fn the_chronology_rule_orders_by_the_history_clock() {
    use crate::history::{HistoryDir, HistorySource, next_history_source};
    // A stroke stamped at clock 3 is newer than doc entry 3 and older than doc entry 4.
    assert_eq!(next_history_source(HistoryDir::Undo, Some(3), Some(3)), Some(HistorySource::Clean));
    assert_eq!(next_history_source(HistoryDir::Undo, Some(4), Some(3)), Some(HistorySource::Doc));
    assert_eq!(next_history_source(HistoryDir::Redo, Some(3), Some(3)), Some(HistorySource::Doc));
    assert_eq!(next_history_source(HistoryDir::Redo, Some(4), Some(3)), Some(HistorySource::Clean));
    assert_eq!(next_history_source(HistoryDir::Undo, None, Some(0)), Some(HistorySource::Clean));
    assert_eq!(next_history_source(HistoryDir::Redo, Some(1), None), Some(HistorySource::Doc));
    assert_eq!(next_history_source(HistoryDir::Undo, None, None), None);
}

/// Lifecycle steps re-add at the recorded Z: deleting `R1` (z 0) and undoing brings it back below
/// `R2` with its pixels; undoing a panel «add layer» removes it again; the deletion bookkeeping
/// follows the doc's saves.
#[test]
fn layer_add_and_delete_undo_through_the_doc_at_their_z() {
    let dir = ScratchDir::new("lifecycle_undo");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    let r1 = stack_raster_id(&ps, R1);

    ps.apply_panel_actions(PanelActions { remove_raster: Some(r1), ..Default::default() }, &project);
    assert!(find_node(&doc.lock().expect("doc lock"), R1).is_none(), "deleted from the doc");
    assert_eq!(doc_peek_undo(&doc), Some(LayerEditKind::DeleteLayer));

    assert!(ps.undo(&project));
    {
        let guard = doc.lock().expect("doc lock");
        let z = |uid: &str| find_node(&guard, uid).map(|n| n.z);
        assert_eq!(z(R1), Some(0), "re-added at its recorded Z");
        assert!(z(R1) < z(R2));
    }
    assert_eq!(doc_base_pixel(&doc, R1), Some(Color32::RED), "with its pixels");
    stack_raster_id(&ps, R1);
    assert!(!ps.deleted_raster_uids.get(&0).is_some_and(|set| set.contains(R1)), "a re-added raster is not dropped again");

    assert!(ps.redo(&project), "redo deletes it again");
    assert!(find_node(&doc.lock().expect("doc lock"), R1).is_none());
    assert!(ps.deleted_raster_uids.get(&0).is_some_and(|set| set.contains(R1)), "the doc's drop is mirrored");

    let rasters_before = ps.stack.as_ref().map_or(0, LayerStack::raster_count);
    ps.apply_panel_actions(PanelActions { add_layer: true, ..Default::default() }, &project);
    assert_eq!(ps.stack.as_ref().map_or(0, LayerStack::raster_count), rasters_before + 1);
    assert_eq!(doc_peek_undo(&doc), Some(LayerEditKind::AddLayer));
    assert!(ps.undo(&project));
    assert_eq!(ps.stack.as_ref().map_or(0, LayerStack::raster_count), rasters_before, "undo removes the added layer");
}

/// A transform step on a raster whose stack layer is still `pixels_dirty` (painted, not yet
/// persisted by a page flush) must still re-project its placement: the doc wins after an undo.
#[test]
fn a_geometry_undo_reprojects_a_pixels_dirty_raster() {
    let dir = ScratchDir::new("geometry_undo");
    let project = project_in(&dir);
    // With a saver the doc node stays dirty until its save is acknowledged, like a painted raster.
    let (mut ps, doc) = ps_on_doc_page(&project, true);
    let r1 = stack_raster_id(&ps, R1);
    let moved = TransformRec { cx: 9.0, cy: 4.0, rotation: 0.5, scale: 2.0 };
    // A committed paint: the doc node and the stack layer are both dirty until a save is acknowledged
    // (no ack is polled here) or the page is flushed.
    let painted = solid(2, 2, Color32::BLUE);
    assert!(ps.route_to_doc(0, &project, |doc| doc.set_raster_pixels(0, R1, painted.clone(), painted, Vec::new(), true)));
    // What the transform tool's release does: the stack already holds the live placement, then the
    // doc settles it as one step.
    if let Some(layer) = ps.stack.as_mut().and_then(|s| s.layer_mut(r1)) {
        layer.transform = rec_to_transform(moved);
        layer.pixels_dirty = true;
    }
    assert!(ps.route_to_doc(0, &project, |doc| {
        assert!(settle_layer_placement(doc, 0, R1, |current| PlacementIntent::Affine { transform: moved, deform: own_deform(current) }, true));
    }));
    assert_eq!(doc_peek_undo(&doc), Some(LayerEditKind::Geometry));

    assert!(ps.undo(&project));
    let cx = |ps: &PsEditorTabState| ps.stack.as_ref().and_then(|s| s.layer(r1)).map(|l| l.transform.center.x);
    assert_eq!(find_node(&doc.lock().expect("doc lock"), R1).map(|n| n.transform.cx), Some(1.0));
    assert_eq!(cx(&ps), Some(1.0), "the stack follows the doc despite pixels_dirty");
    assert!(ps.redo(&project));
    assert_eq!(cx(&ps), Some(9.0));
    let handle = doc.lock().expect("doc lock").saver_handle().expect("saver enabled");
    assert!(handle.barrier_blocking().is_empty(), "every queued save landed before the scratch dir goes");
}

/// A settled placement equal to the doc's records nothing (a click without a move).
#[test]
fn an_unmoved_placement_records_no_step() {
    let mut doc = LayerDoc::new();
    doc.insert_decoded_page(0, DecodedPagePayload { nodes: vec![doc_node(R1, NodeKind::Raster, 0, false)], groups: Vec::new() });
    let unchanged = |current: &NodeGeometry| PlacementIntent::Affine { transform: current.transform, deform: current.deform.clone() };
    assert!(settle_layer_placement(&mut doc, 0, R1, unchanged, true));
    assert!(!doc.can_undo());
    assert!(!settle_layer_placement(&mut doc, 0, "missing", unchanged, true), "an absent node is refused");
}

/// One frame of canvas input at world point `at` (the test view maps screen == world).
fn canvas_input(at: Pos2, pressed: bool, down: bool, released: bool) -> CanvasInput {
    CanvasInput {
        hover_pos: Some(at),
        primary_down: down,
        primary_pressed: pressed,
        primary_released: released,
        secondary_down: false,
        middle_down: false,
        space_down: false,
        pointer_delta: Vec2::ZERO,
        scroll_y: 0.0,
        modifiers: egui::Modifiers::NONE,
        cancel_pressed: false,
        remove_point_pressed: false,
    }
}

/// B2: a PS text drag is ONE undoable `Geometry` step: undo puts the text back in the doc and in
/// the PS runtime, redo moves it again; a key press during the drag is refused.
#[test]
fn a_text_drag_is_one_undoable_step() {
    let dir = ScratchDir::new("text_drag_undo");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    let view = viewport::ViewTransform {
        viewport_rect: Rect::from_min_size(Pos2::ZERO, Vec2::splat(100.0)),
        zoom: 1.0,
        center_world: Vec2::splat(50.0),
    };
    assert!(ps.handle_text_layer_drag(&canvas_input(Pos2::new(1.0, 1.0), true, true, false), &view, true, &project));
    assert!(ps.handle_text_layer_drag(&canvas_input(Pos2::new(5.0, 1.0), false, true, false), &view, true, &project));
    assert!(!ps.undo(&project), "undo waits for the drag to end");
    assert!(ps.handle_text_layer_drag(&canvas_input(Pos2::new(5.0, 1.0), false, false, true), &view, true, &project));
    let doc_cx = |doc: &Arc<Mutex<LayerDoc>>| find_node(&doc.lock().expect("doc lock"), T).map(|n| n.transform.cx);
    assert_eq!(doc_cx(&doc), Some(5.0), "the release settled the drag into the doc");
    assert_eq!(doc_peek_undo(&doc), Some(LayerEditKind::Geometry));

    assert!(ps.undo(&project));
    assert_eq!(doc_cx(&doc), Some(1.0));
    assert_eq!(ps.text_layers[0].center().x, 1.0, "the PS runtime is re-projected");
    assert!(ps.redo(&project));
    assert_eq!(doc_cx(&doc), Some(5.0));
}

/// The history is the chapter's, not the page session's: leaving the page keeps it.
#[test]
fn a_page_switch_keeps_the_history() {
    let dir = ScratchDir::new("page_switch_history");
    let mut project = project_in(&dir);
    project.pages = vec![
        ms_project::Page { idx: 0, path: dir.0.join("0.png") },
        ms_project::Page { idx: 1, path: dir.0.join("1.png") },
    ];
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    ps.apply_panel_actions(PanelActions { toggle_visible_text: Some(0), ..Default::default() }, &project);
    ps.request_page(&project, 1);
    assert_eq!(doc_peek_undo(&doc), Some(LayerEditKind::Visibility), "the step survives the switch");
}

// ---------------------------------------------------------------------------------------
// H1: an inactive / stale PS persists its pages from the doc, never from its stack.
// ---------------------------------------------------------------------------------------

/// The staging manifest's raster `uid` of page 0, if present.
fn disk_raster(project: &ProjectData, uid: &str) -> Option<persist::RasterLayerIn> {
    persist::load_page_rasters(&project.paths.unsaved_layers_dir, None, 0)
        .expect("read staging")
        .layers
        .into_iter()
        .find(|l| l.uid == uid)
}

/// A doc undo the PS tab never projected (made in the typing tab, PS not drawn).
fn doc_side_undo(doc: &Arc<Mutex<LayerDoc>>, project: &ProjectData) {
    doc.lock()
        .expect("doc lock")
        .undo(&project.paths.unsaved_layers_dir, Some(&project.paths.layers_dir))
        .expect("the undo applies")
        .expect("there was a step");
}

/// A PS move undone in the typing tab: a later PS flush (save-to-project, page op) of the stale,
/// unprojected stack writes the UNDONE placement, as the doc holds it.
#[test]
fn a_ps_flush_after_a_doc_side_geometry_undo_writes_the_undone_placement() {
    let dir = ScratchDir::new("h1_geometry");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    let r1 = stack_raster_id(&ps, R1);
    let moved = TransformRec { cx: 9.0, cy: 4.0, rotation: 0.0, scale: 1.0 };
    if let Some(layer) = ps.stack.as_mut().and_then(|s| s.layer_mut(r1)) {
        layer.transform = rec_to_transform(moved);
    }
    assert!(ps.route_to_doc(0, &project, |doc| {
        assert!(settle_layer_placement(doc, 0, R1, |current| PlacementIntent::Affine { transform: moved, deform: own_deform(current) }, true));
    }));
    doc_side_undo(&doc, &project);
    assert_eq!(ps.stack.as_ref().and_then(|s| s.layer(r1)).map(|l| l.transform.center.x), Some(9.0), "the stack is stale");

    ps.flush_layers(&project);
    assert_eq!(disk_raster(&project, R1).map(|l| l.transform.cx), Some(1.0), "disk holds the undone placement");
    assert_eq!(find_node(&doc.lock().expect("doc lock"), R1).map(|n| n.transform.cx), Some(1.0));
}

/// A PS paint undone in the typing tab: the flush writes the undone pixels, and the next projection
/// adopts them although the paint has not been acknowledged by a saver.
#[test]
fn a_ps_flush_after_a_doc_side_pixel_undo_writes_the_undone_pixels() {
    let dir = ScratchDir::new("h1_pixels");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    let r1 = stack_raster_id(&ps, R1);
    if let Some(stack) = ps.stack.as_mut() {
        stack.set_active(r1);
    }
    ps.tools = vec![Box::new(QueueingTool {
        queued: vec![write_action([0, 0], solid(2, 2, Color32::BLUE), "region write")],
        wants_panel: false,
    })];
    ps.active_tool_idx = 0;
    assert!(ps.apply_tool_actions(&project));
    doc_side_undo(&doc, &project);

    ps.flush_layers(&project);
    assert_eq!(disk_raster(&project, R1).map(|l| l.image.pixels[0]), Some(Color32::RED), "disk holds the undone pixels");
    ps.refresh_view_if_doc_version_changed();
    let layer = ps.stack.as_ref().and_then(|s| s.layer(r1)).expect("raster resident");
    assert_eq!(layer.image.pixels[0], Color32::RED, "the projection adopts the doc");
    assert!(!layer.pixels_dirty, "a projected layer owes nothing locally");
}

/// A PS-added raster dropped by a typing-side undo is not re-written by a later PS flush.
#[test]
fn a_raster_dropped_by_a_doc_side_undo_is_not_rewritten_by_a_ps_flush() {
    let dir = ScratchDir::new("h1_drop");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    let before: BTreeSet<String> = ps
        .stack
        .as_ref()
        .map(|s| s.layers().iter().filter(|l| l.kind == LayerKind::Raster).map(|l| l.uid.to_string()).collect())
        .unwrap_or_default();
    ps.apply_panel_actions(PanelActions { add_layer: true, ..Default::default() }, &project);
    let added = ps
        .stack
        .as_ref()
        .and_then(|s| s.layers().iter().find(|l| l.kind == LayerKind::Raster && !before.contains(&l.uid.to_string())).map(|l| l.uid.to_string()))
        .expect("the new raster");
    assert!(disk_raster(&project, &added).is_some(), "the add was persisted");
    doc_side_undo(&doc, &project);
    assert!(disk_raster(&project, &added).is_none(), "the doc undo dropped it");

    ps.flush_layers(&project);
    assert!(disk_raster(&project, &added).is_none(), "the stale stack did not resurrect it");
}

/// The pre-existing variant: an ordinary typing-side move of a raster the PS editor holds is not
/// overwritten by a PS flush of its stale stack.
#[test]
fn a_ps_flush_keeps_an_ordinary_typing_side_edit() {
    let dir = ScratchDir::new("h1_typing_edit");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    {
        let mut guard = doc.lock().expect("doc lock");
        guard.set_transform(0, R2, TransformRec { cx: 7.0, cy: 1.0, rotation: 0.0, scale: 1.0 });
        guard
            .enqueue_page_save(0, &project.paths.unsaved_layers_dir, Some(&project.paths.layers_dir))
            .expect("typing-side save");
    }
    ps.flush_layers(&project);
    assert_eq!(disk_raster(&project, R2).map(|l| l.transform.cx), Some(7.0));
}

// ---------------------------------------------------------------------------------------
// M2: copy / cut / rasterize record their adds; M3: effects renders vs undo.
// ---------------------------------------------------------------------------------------

/// A copy records its add; a cut records the source's pixel change and the add, and undoing both
/// restores the source pixels in the doc.
#[test]
fn copy_and_cut_record_their_steps() {
    let dir = ScratchDir::new("m2_clip");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    let r1 = stack_raster_id(&ps, R1);
    let mut selection = Selection::empty(2, 2);
    selection.set_rect(0, 0, 2, 2);
    ps.selection = Some(selection.clone());
    ps.perform_clip(ClipMode::Copy, &[r1], &project);
    assert_eq!(doc_peek_undo(&doc), Some(LayerEditKind::AddLayer), "the copy is a recorded add");
    assert!(ps.undo(&project));
    assert_eq!(doc_peek_undo(&doc), None, "undoing the copy leaves nothing else");

    ps.selection = Some(selection);
    ps.perform_clip(ClipMode::Cut, &[r1], &project);
    assert_eq!(doc_peek_undo(&doc), Some(LayerEditKind::AddLayer));
    assert!(ps.undo(&project), "the cut's add");
    assert_eq!(doc_peek_undo(&doc), Some(LayerEditKind::RasterPixels), "then the cut's pixel change");
    assert_ne!(doc_base_pixel(&doc, R1), Some(Color32::RED), "the source was cleared");
    assert!(ps.undo(&project));
    assert_eq!(doc_base_pixel(&doc, R1), Some(Color32::RED), "the source pixels are back");
}

/// A rasterize records the text's removal and the raster's add: two undo steps bring the text back.
#[test]
fn a_rasterize_records_both_halves() {
    let dir = ScratchDir::new("m2_rasterize");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    ps.apply_text_layer_op(0, TextLayerOp::Rasterize, &project);
    assert!(find_node(&doc.lock().expect("doc lock"), T).is_none(), "the text left the doc");
    assert_eq!(doc_peek_undo(&doc), Some(LayerEditKind::AddLayer));
    assert!(ps.undo(&project));
    assert_eq!(doc_peek_undo(&doc), Some(LayerEditKind::DeleteLayer));
    assert!(ps.undo(&project));
    assert!(find_node(&doc.lock().expect("doc lock"), T).is_some(), "the text is back");
}

/// Undo waits while an effects render is in flight; a render that lands after the layer moved is
/// dropped instead of writing its job-start placement back.
#[test]
fn effects_renders_do_not_race_an_undo() {
    let dir = ScratchDir::new("m3_effects");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    ps.apply_panel_actions(PanelActions { toggle_visible_text: Some(0), ..Default::default() }, &project);
    let (_tx, rx) = mpsc::channel::<Result<PsRasterEffectsResult, String>>();
    ps.raster_effects_state = Some(rx);
    assert!(!ps.undo(&project), "undo waits for the render");
    ps.raster_effects_state = None;

    let r1 = stack_raster_id(&ps, R1);
    let base_t = ps.stack.as_ref().and_then(|s| s.layer(r1)).map(|l| l.transform).expect("raster resident");
    let moved = TransformRec { cx: 6.0, cy: 1.0, rotation: 0.0, scale: 1.0 };
    assert!(ps.route_to_doc(0, &project, |doc| {
        assert!(settle_layer_placement(doc, 0, R1, |current| PlacementIntent::Affine { transform: moved, deform: own_deform(current) }, true));
    }));
    let result = PsRasterEffectsResult {
        page_idx: 0,
        uid: R1.to_string(),
        id: r1,
        new_image: solid(4, 4, Color32::GREEN),
        origin: [1, 1],
        base_size: [2, 2],
        base_t,
        effects: vec![serde_json::json!({"type": "stroke"})],
    };
    ps.apply_ps_raster_effects_result(result, &project);
    let guard = doc.lock().expect("doc lock");
    let node = find_node(&guard, R1).expect("raster in the doc");
    assert_eq!(node.transform.cx, 6.0, "the newer placement stands");
    assert!(matches!(&node.body, NodeBody::Raster { effects, .. } if effects.is_empty()), "the stale render was dropped");
}

// ---------------------------------------------------------------------------------------
// L6: an open brush stroke is committed before any persist; L7: a new PS edit ends both redos.
// ---------------------------------------------------------------------------------------

/// Paints one brush stamp at `at` on the ACTIVE layer of `ps` and leaves the stroke OPEN (button
/// still held), exactly as `draw_canvas` would between frames: the brush becomes the active tool and
/// the stroke union is recorded.
fn open_brush_stroke(ps: &mut PsEditorTabState, at: Pos2) {
    let mut brush = BrushTool::default();
    assert!(brush.set_diameter(5));
    let outcome = {
        let stack = ps.stack.as_mut().expect("page resident");
        let page_size = stack.size();
        let mut selection = None;
        let mut ctx = PsToolContext {
            active_layer_bound: false,
            page_idx: stack.page_idx(),
            page_size,
            pointer_image: Some(at),
            pointer_in_viewport: true,
            primary_pressed: true,
            primary_down: true,
            primary_released: false,
            secondary_down: false,
            pointer_delta: Vec2::ZERO,
            modifiers: egui::Modifiers::default(),
            cancel_pressed: false,
            remove_point_pressed: false,
            view: viewport::ViewTransform {
                viewport_rect: Rect::from_min_size(Pos2::ZERO, Vec2::splat(64.0)),
                zoom: 1.0,
                center_world: Vec2::splat(32.0),
            },
            stack,
            selection: &mut selection,
        };
        brush.interact(&mut ctx)
    };
    assert!(brush.gesture_in_flight(), "the stroke is still open");
    ps.tools = vec![Box::new(brush)];
    ps.active_tool_idx = 0;
    ps.apply_tool_outcome(outcome);
    ps.brush_stroke_dirty = outcome.dirty;
    assert!(ps.brush_stroke_dirty.is_some(), "the stamp painted");
}

/// An open stroke at a flush (tab leave, exit, save, page op): it is committed first — the disk holds
/// it and it is one undo step — instead of being lost by the doc-sourced persist.
#[test]
fn a_flush_commits_an_open_brush_stroke_first() {
    for if_dirty in [false, true] {
        let dir = ScratchDir::new("l6_open_stroke");
        let project = project_in(&dir);
        let (mut ps, doc) = ps_on_doc_page(&project, false);
        let r1 = stack_raster_id(&ps, R1);
        if let Some(stack) = ps.stack.as_mut() {
            stack.set_active(r1);
        }
        let painted = |ps: &PsEditorTabState| ps.stack.as_ref().and_then(|s| s.layer(r1)).map(|l| l.image.pixels.clone());
        open_brush_stroke(&mut ps, Pos2::new(1.0, 1.0));
        let stroke_pixels = painted(&ps).expect("raster resident");
        assert_ne!(stroke_pixels, vec![Color32::RED; 4], "the stamp changed the layer");
        assert!(ps.has_deferred_layer_edits(), "an open stroke is unsaved work");

        if if_dirty {
            ps.flush_layers_if_dirty(&project);
        } else {
            ps.flush_layers(&project);
        }
        assert!(ps.brush_stroke_dirty.is_none(), "the stroke was committed");
        assert_eq!(doc_peek_undo(&doc), Some(LayerEditKind::RasterPixels), "as one undo step");
        assert_eq!(disk_raster(&project, R1).map(|l| l.image.pixels), Some(stroke_pixels), "the disk holds the stroke");
        assert!(!ps.has_deferred_layer_edits());
    }
}

/// Undo a PS `Клин` stroke, then make a NEW PS layer edit: the stroke's redo is gone.
#[test]
fn a_new_ps_layer_edit_ends_the_clean_redo() {
    let dir = ScratchDir::new("l7_doc_after_clean");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    let model = klin_model();
    ps.set_overlays_model(Arc::clone(&model));
    ps.tools = vec![Box::new(QueueingTool {
        queued: vec![write_action([0, 0], solid(2, 2, Color32::RED), "region write")],
        wants_panel: false,
    })];
    ps.active_tool_idx = 0;
    assert!(ps.apply_tool_actions(&project));
    assert!(ps.undo(&project), "the stroke is undone");
    ps.apply_panel_actions(PanelActions { toggle_visible_text: Some(0), ..Default::default() }, &project);
    assert!(!model.lock().expect("model lock").can_redo_overlay_history(), "the stroke's redo ended");
    assert!(!ps.redo(&project), "nothing to redo after a new edit");
    assert_eq!(find_node(&doc.lock().expect("doc lock"), T).map(|n| n.visible), Some(false));
}

/// Undo a PS layer edit, then paint a NEW `Клин` stroke: the layer edit's redo is gone.
#[test]
fn a_new_ps_stroke_ends_the_doc_redo() {
    let dir = ScratchDir::new("l7_clean_after_doc");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    let model = klin_model();
    ps.set_overlays_model(Arc::clone(&model));
    ps.apply_panel_actions(PanelActions { toggle_visible_text: Some(0), ..Default::default() }, &project);
    assert!(ps.undo(&project), "the layer edit is undone");
    ps.tools = vec![Box::new(QueueingTool {
        queued: vec![write_action([0, 0], solid(2, 2, Color32::RED), "region write")],
        wants_panel: false,
    })];
    ps.active_tool_idx = 0;
    assert!(ps.apply_tool_actions(&project));
    assert!(!doc.lock().expect("doc lock").can_redo(), "the layer edit's redo ended");
    assert!(!ps.redo(&project));
    assert_eq!(find_node(&doc.lock().expect("doc lock"), T).map(|n| n.visible), Some(true));
}

/// A typing-side edit (recorded in the doc, not from PS) leaves this tab's `Клин` redo alone.
#[test]
fn a_typing_side_edit_keeps_the_clean_redo() {
    let dir = ScratchDir::new("l7_typing_edit");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    let model = klin_model();
    ps.set_overlays_model(Arc::clone(&model));
    ps.tools = vec![Box::new(QueueingTool {
        queued: vec![write_action([0, 0], solid(2, 2, Color32::RED), "region write")],
        wants_panel: false,
    })];
    ps.active_tool_idx = 0;
    assert!(ps.apply_tool_actions(&project));
    assert!(ps.undo(&project));
    {
        let mut guard = doc.lock().expect("doc lock");
        guard.set_opacity(0, R2, 0.5);
        guard.record_edit(LayerEditOp::Opacity { page: 0, uid: R2.into(), before: 1.0, after: 0.5 });
    }
    assert!(ps.redo(&project), "the PS stroke is still redoable");
    let rgba = model.lock().expect("model lock").overlay_rgba(0).map(|rgba| rgba.get_pixel(0, 0).0);
    assert_eq!(rgba, Some([255, 0, 0, 255]));
}

// ---------------------------------------------------------------------------------------
// Transformation layers (surfaces): listed, never drawn, placements resolved by the doc.
// ---------------------------------------------------------------------------------------

use ms_models::layer_model::manifest::{DeformRec, HomographyRec, SurfaceMappingRec, SurfaceTransformKind};
use ms_models::layer_model::surface::{SurfaceBody, SurfaceSpec};

/// Uid of the test transformation layer.
const S: &str = "00000000-0000-4000-8000-0000000000ee";

/// The axis-aligned 20x20 page square `[0, 20]²` every test surface covers, clockwise from
/// top-left. Its flat space is `[0, 10]²` (`uv = page / 2`): affine, so no point is beyond the
/// horizon, and a move in (u, v) is told apart from the same move in page px.
const SURFACE_QUAD: [[f32; 2]; 4] = [[0.0, 0.0], [20.0, 0.0], [20.0, 20.0], [0.0, 20.0]];

fn surface_mapping() -> SurfaceMappingRec {
    SurfaceMappingRec::Homography(HomographyRec { quad_px: SURFACE_QUAD, uv_size: [10.0, 10.0] })
}

/// A doc transformation-layer node `uid` at unified `z` covering [`SURFACE_QUAD`].
pub(crate) fn surface_node(uid: &str, z: u32) -> LayerNode {
    let source = ms_models::layer_model::manifest::SurfaceSourceRec { points: ms_models::layer_model::surface::source::rectangle(10.0, 10.0), display_px: [30.0, 0.0], smooth: false };
    let body = SurfaceBody { outline_px: SURFACE_QUAD.to_vec(), mapping: surface_mapping(), source: Some(source), transform_kind: SurfaceTransformKind::Raster };
    let mut node = LayerNode::new_surface(uid, uid, true, body);
    node.z = z;
    node
}

/// Adds transformation layer [`S`] on top of page 0 (as the typing tab does: one recorded step)
/// and re-projects the tab.
fn add_test_surface(ps: &mut PsEditorTabState, doc: &Arc<Mutex<LayerDoc>>) {
    {
        let mut guard = doc.lock().expect("doc lock");
        let spec = SurfaceSpec {
            uid: S.to_owned(),
            name: "Surface".to_owned(),
            quad_px: SURFACE_QUAD,
            // The flat space `[0, 10]²` is the source box.
            source: ms_models::layer_model::surface::source::SourceShape::polygon(ms_models::layer_model::surface::source::rectangle(10.0, 10.0)),
            display_px: None,
            transform_kind: SurfaceTransformKind::Raster,
        };
        let op = guard.add_surface(0, spec).expect("the surface is valid");
        guard.record_edit(op);
    }
    ps.sync_view_from_doc(0);
}

/// The doc binding of node `uid` on page 0 (the uid of the surface it follows).
fn doc_binding(doc: &Arc<Mutex<LayerDoc>>, uid: &str) -> Option<String> {
    find_node(&doc.lock().expect("doc lock"), uid).and_then(|n| n.surface_binding.as_ref().map(|b| b.surface_uid.clone()))
}

/// Binds raster `R1` to [`S`] through the doc's placement entry point (unchanged placement) and
/// re-projects; returns its materialized mesh as the stack now holds it.
fn bind_r1(ps: &mut PsEditorTabState, doc: &Arc<Mutex<LayerDoc>>) -> Option<DeformRec> {
    {
        let mut guard = doc.lock().expect("doc lock");
        let transform = find_node(&guard, R1).map(|n| n.transform).expect("R1 is resident");
        guard.set_layer_placement(0, R1, PlacementIntent::Affine { transform, deform: None }).expect("R1 is placeable");
    }
    ps.sync_view_from_doc(0);
    assert_eq!(doc_binding(doc, R1).as_deref(), Some(S), "R1 lies on the surface, so it binds");
    let r1 = stack_raster_id(ps, R1);
    ps.stack.as_ref().and_then(|s| s.layer(r1)).and_then(|l| l.deform.clone())
}

/// The panel lists the transformation layer at its own Z (it was added on top), without a
/// selection key, and the composite builds nothing for it; ▼ moves it through the structural band
/// reorder, in the doc and in the order persisted to staging.
#[test]
fn the_tree_lists_a_surface_row_at_its_z_and_reorders_it() {
    let dir = ScratchDir::new("surface_row");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    add_test_surface(&mut ps, &doc);
    assert_eq!(ps.surfaces, vec![tree::PsSurfaceRow { uid: S.to_owned(), name: "Surface".to_owned() }]);

    let kinds = |ps: &PsEditorTabState| -> Vec<String> {
        ps.build_panel_rows()
            .iter()
            .filter_map(|row| match row {
                PanelRow::Leaf(leaf) => match leaf.kind {
                    tree::LeafKind::Surface(_) => {
                        assert!(leaf.sel.is_none(), "a surface row is not selectable");
                        Some("surface".to_owned())
                    }
                    tree::LeafKind::Text(_) => Some("text".to_owned()),
                    tree::LeafKind::Raster(_) => Some("raster".to_owned()),
                    tree::LeafKind::Base(_) => None,
                },
                PanelRow::Group(_) => None,
            })
            .collect()
    };
    assert_eq!(kinds(&ps), vec!["surface", "text", "raster", "raster"], "top-to-bottom, the surface on top");

    ps.apply_panel_actions(PanelActions { move_surface: Some((S.to_owned(), false)), ..Default::default() }, &project);
    assert_eq!(kinds(&ps), vec!["text", "surface", "raster", "raster"], "▼ moved it below the text");
    {
        let guard = doc.lock().expect("doc lock");
        let z = |uid: &str| find_node(&guard, uid).map(|n| n.z);
        assert!(z(S) < z(T) && z(S) > z(R2), "the doc took the same order");
    }
    assert_eq!(disk_band_uids(&project), vec![R1.to_owned(), R2.to_owned(), S.to_owned(), T.to_owned()], "the staging order carries the surface");
}

/// A PS text drag released on a transformation layer binds the text there (the doc resolves the
/// binding and materializes the warp); undoing the drag restores the unbound placement.
#[test]
fn a_text_drag_released_on_a_surface_binds_it() {
    let dir = ScratchDir::new("surface_text_drag");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    add_test_surface(&mut ps, &doc);
    let view = viewport::ViewTransform {
        viewport_rect: Rect::from_min_size(Pos2::ZERO, Vec2::splat(100.0)),
        zoom: 1.0,
        center_world: Vec2::splat(50.0),
    };
    assert!(ps.handle_text_layer_drag(&canvas_input(Pos2::new(1.0, 1.0), true, true, false), &view, true, &project));
    assert!(ps.handle_text_layer_drag(&canvas_input(Pos2::new(5.0, 1.0), false, true, false), &view, true, &project));
    assert!(ps.handle_text_layer_drag(&canvas_input(Pos2::new(5.0, 1.0), false, false, true), &view, true, &project));

    assert_eq!(doc_binding(&doc, T).as_deref(), Some(S), "released on the surface: bound");
    assert!(find_node(&doc.lock().expect("doc lock"), T).is_some_and(|n| n.deform.is_some()), "materialized");
    assert!(ps.text_layers[0].has_deform(), "the PS runtime draws it through the materialized mesh");
    assert_eq!(doc_peek_undo(&doc), Some(LayerEditKind::Geometry));

    assert!(ps.undo(&project));
    assert_eq!(doc_binding(&doc, T), None, "undo restores the unbound placement");
    assert!(!ps.text_layers[0].has_deform());
}

/// A deform-tool edit of a BOUND raster makes the edited mesh its own: own mesh and binding are
/// mutually exclusive, so the layer is unbound. Undo restores the binding and its materialized mesh;
/// a deform click that changed nothing never unbinds.
#[test]
fn a_deform_tool_edit_unbinds_and_undo_restores_the_binding() {
    let dir = ScratchDir::new("surface_deform");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    add_test_surface(&mut ps, &doc);
    let materialized = bind_r1(&mut ps, &doc).expect("a bound warp-enabled raster carries a mesh");
    let r1 = stack_raster_id(&ps, R1);
    if let Some(stack) = ps.stack.as_mut() {
        stack.set_active(r1);
    }

    // A click without a handle drag: nothing written, still bound, no step.
    let undo_before = doc_peek_undo(&doc);
    ps.deform_gesture_before = Some((R1.to_owned(), Some(materialized.clone())));
    ps.commit_deform_gesture(0, &project);
    assert_eq!(doc_binding(&doc, R1).as_deref(), Some(S), "an unchanged mesh keeps the binding");
    assert_eq!(doc_peek_undo(&doc), undo_before, "and records nothing");

    // A real handle drag.
    let mut edited = materialized.clone();
    if let Some(point) = edited.points_px.first_mut() {
        point[0] -= 0.5;
    }
    if let Some(layer) = ps.stack.as_mut().and_then(|s| s.layer_mut(r1)) {
        layer.deform = Some(edited.clone());
    }
    ps.deform_gesture_before = Some((R1.to_owned(), Some(materialized.clone())));
    ps.commit_deform_gesture(0, &project);
    assert_eq!(doc_binding(&doc, R1), None, "an own mesh unbinds");
    assert!(find_node(&doc.lock().expect("doc lock"), R1).is_some_and(|n| deform_eq(&n.deform, &Some(edited.clone()))), "the edited mesh is kept");
    assert_eq!(doc_peek_undo(&doc), Some(LayerEditKind::Geometry));

    assert!(ps.undo(&project));
    assert_eq!(doc_binding(&doc, R1).as_deref(), Some(S), "undo restores the binding");
    assert!(find_node(&doc.lock().expect("doc lock"), R1).is_some_and(|n| deform_eq(&n.deform, &Some(materialized.clone()))), "and its materialized mesh");
    let stack_mesh = ps.stack.as_ref().and_then(|s| s.layer(r1)).and_then(|l| l.deform.clone());
    assert!(deform_eq(&stack_mesh, &Some(materialized)), "the stack follows");
}

/// A transform-tool settle of a raster that ends off every surface leaves it unbound, and one
/// that ends on the surface binds it: the settle goes through the doc's placement rule, never a
/// verbatim (unbinding) geometry write.
#[test]
fn a_transform_settle_resolves_the_binding_in_the_doc() {
    let dir = ScratchDir::new("surface_transform");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    add_test_surface(&mut ps, &doc);
    let r1 = stack_raster_id(&ps, R1);
    if let Some(stack) = ps.stack.as_mut() {
        stack.set_active(r1);
    }
    let settle_at = |ps: &mut PsEditorTabState, cx: f32| {
        let before = ps.stack.as_ref().and_then(|s| s.layer(r1)).map(|l| l.transform).expect("R1 is on the stack");
        if let Some(layer) = ps.stack.as_mut().and_then(|s| s.layer_mut(r1)) {
            layer.transform.center.x = cx;
        }
        ps.transform_gesture_before = Some((R1.to_owned(), before));
        ps.commit_transform_gesture(0, &project);
    };
    settle_at(&mut ps, 50.0);
    assert_eq!(doc_binding(&doc, R1), None, "off the surface: unbound");
    settle_at(&mut ps, 5.0);
    assert_eq!(doc_binding(&doc, R1).as_deref(), Some(S), "dropped on the surface: bound");
    assert!(ps.undo(&project));
    assert_eq!(doc_binding(&doc, R1), None, "undo restores the previous (unbound) placement");
}

/// The doc binding of node `uid` on page 0 as `(surface uid, u, v, rotation)`.
fn doc_flat_placement(doc: &Arc<Mutex<LayerDoc>>, uid: &str) -> Option<(String, f32, f32, f32)> {
    find_node(&doc.lock().expect("doc lock"), uid)
        .and_then(|n| n.surface_binding.as_ref().map(|b| (b.surface_uid.clone(), b.u, b.v, b.rotation)))
}

/// Binds node `uid` (at its current placement) to [`S`] through the doc and re-projects.
fn bind_node(ps: &mut PsEditorTabState, doc: &Arc<Mutex<LayerDoc>>, uid: &str) {
    {
        let mut guard = doc.lock().expect("doc lock");
        let transform = find_node(&guard, uid).map(|n| n.transform).expect("the node is resident");
        guard.set_layer_placement(0, uid, PlacementIntent::Affine { transform, deform: None }).expect("placeable");
    }
    ps.sync_view_from_doc(0);
    assert_eq!(doc_binding(doc, uid).as_deref(), Some(S));
}

/// Merge-down composites each participant AS DRAWN: a raster bound to a transformation layer
/// through its materialized warp, a raster with its own mesh through that mesh (both used to be
/// sampled through the bare affine transform). The merged lower layer is a flat, page-sized
/// identity layer without a mesh and without a binding.
#[test]
fn merge_down_composites_through_meshes_and_unbinds() {
    let dir = ScratchDir::new("surface_merge");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    // A 16x16 page, so the meshes have room (`ps_on_doc_page`'s stack is 2x2).
    let page = [16, 16];
    ps.stack = Some(LayerStack::new(0, page, filled(page, Color32::TRANSPARENT), filled(page, Color32::TRANSPARENT)));
    ps.sync_view_from_doc(0);
    add_test_surface(&mut ps, &doc);
    // R1 (red, 2x2 at centre (1,1)) bound. Binding keeps its visible size (flat scale 0.5); a
    // flat-space edit then sets the flat scale to 1: 2x2 flat units, i.e. 4x4 page px over [-1, 3]².
    bind_node(&mut ps, &doc, R1);
    {
        let mut guard = doc.lock().expect("doc lock");
        let bound = find_node(&guard, R1).and_then(|n| n.surface_binding.clone()).expect("R1 is bound");
        guard.set_layer_placement(0, R1, PlacementIntent::Uv { u: bound.u, v: bound.v, rotation: bound.rotation, scale: 1.0 }).expect("flat scale 1");
    }
    ps.sync_view_from_doc(0);
    // R2 (green) with its OWN mesh over [8, 12] x [4, 8], far from its affine footprint [0, 2]².
    let green = solid(2, 2, Color32::GREEN);
    {
        let mut guard = doc.lock().expect("doc lock");
        guard.set_raster_pixels(0, R2, green.clone(), green, Vec::new(), true);
        let own = DeformRec { cols: 2, rows: 2, points_px: vec![[8.0, 4.0], [12.0, 4.0], [8.0, 8.0], [12.0, 8.0]] };
        let transform = find_node(&guard, R2).map(|n| n.transform).expect("R2 is resident");
        guard.set_layer_placement(0, R2, PlacementIntent::Affine { transform, deform: Some(own) }).expect("placeable");
    }
    ps.sync_view_from_doc(0);
    let r2 = stack_raster_id(&ps, R2);

    assert!(ps.merge_down(r2, &project));

    let guard = doc.lock().expect("doc lock");
    assert!(find_node(&guard, R2).is_none(), "the upper layer is gone");
    let merged = find_node(&guard, R1).expect("the lower layer stays");
    assert!(merged.surface_binding.is_none(), "unbound");
    assert!(merged.deform.is_none(), "no mesh");
    let NodeBody::Raster { base_image, .. } = &merged.body else {
        panic!("R1 is a raster");
    };
    assert_eq!(base_image.size, page, "page-sized");
    let at = |x: usize, y: usize| base_image.pixels[y * page[0] + x];
    // The bound warp covers page px 0..=2 (centres inside [-1, 3]); the affine 2x2 would stop at 1.
    assert_eq!(at(0, 0), Color32::RED);
    assert_eq!(at(2, 2), Color32::RED, "drawn through the materialized warp, not the transform");
    assert_eq!(at(3, 3), Color32::TRANSPARENT);
    // The own mesh lands at x 8..=11, y 4..=7; nothing at its affine footprint's free pixels.
    assert_eq!(at(8, 4), Color32::GREEN);
    assert_eq!(at(11, 7), Color32::GREEN, "drawn through its own mesh");
    assert_eq!(at(12, 8), Color32::TRANSPARENT);
    assert_eq!(at(5, 5), Color32::TRANSPARENT);
}

/// A PS text drag of a BOUND text moves it in the surface's flat space (the pointer's travel in
/// (u, v), here half the page px), keeps it bound and warped; undo restores the flat placement; a
/// drag that ends off the surface unbinds it (the doc's rule), placed flat where it was dropped.
#[test]
fn a_bound_text_drags_in_flat_space_and_unbinds_off_the_surface() {
    let dir = ScratchDir::new("surface_bound_text");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    add_test_surface(&mut ps, &doc);
    bind_node(&mut ps, &doc, T);
    assert!(ps.text_layers[0].has_deform(), "a bound warped text carries the materialized mesh");
    let view = viewport::ViewTransform {
        viewport_rect: Rect::from_min_size(Pos2::ZERO, Vec2::splat(100.0)),
        zoom: 1.0,
        center_world: Vec2::splat(50.0),
    };
    let drag = |ps: &mut PsEditorTabState, to: Pos2| {
        assert!(ps.handle_text_layer_drag(&canvas_input(Pos2::new(1.0, 1.0), true, true, false), &view, true, &project), "a bound text is draggable");
        assert!(ps.handle_text_layer_drag(&canvas_input(to, false, true, false), &view, true, &project));
        assert!(ps.handle_text_layer_drag(&canvas_input(to, false, false, true), &view, true, &project));
    };
    let start = doc_flat_placement(&doc, T).expect("bound");
    drag(&mut ps, Pos2::new(5.0, 1.0));
    let moved = doc_flat_placement(&doc, T).expect("still bound");
    assert_eq!(moved.0, S);
    assert!((moved.1 - (start.1 + 2.0)).abs() < 1e-4, "4 page px are 2 flat units: {moved:?}");
    assert!((moved.2 - start.2).abs() < 1e-4);
    assert!(find_node(&doc.lock().expect("doc lock"), T).is_some_and(|n| n.deform.is_some() && (n.transform.cx - 5.0).abs() < 1e-3));
    assert_eq!(doc_peek_undo(&doc), Some(LayerEditKind::Geometry));

    assert!(ps.undo(&project));
    let undone = doc_flat_placement(&doc, T).expect("bound again");
    assert!((undone.1 - start.1).abs() < 1e-6, "undo restores the flat placement");

    drag(&mut ps, Pos2::new(60.0, 1.0));
    assert_eq!(doc_binding(&doc, T), None, "dropped off the surface: unbound");
    let node_cx = find_node(&doc.lock().expect("doc lock"), T).map(|n| (n.transform.cx, n.deform.is_none()));
    assert!(node_cx.is_some_and(|(cx, flat)| (cx - 60.0).abs() < 1e-3 && flat), "placed flat where it was dropped: {node_cx:?}");
}

/// The transform tool's gesture on a BOUND raster (the tool edits the stack transform; the tab
/// re-derives the flat placement every frame): a move shifts (u, v) and previews the materialized
/// mesh; a rotation changes only the binding's rotation; undo restores; a move off the surface
/// unbinds.
#[test]
fn a_bound_raster_transform_settles_in_flat_space() {
    let dir = ScratchDir::new("surface_bound_raster");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    add_test_surface(&mut ps, &doc);
    bind_node(&mut ps, &doc, R1);
    let r1 = stack_raster_id(&ps, R1);
    if let Some(stack) = ps.stack.as_mut() {
        stack.set_active(r1);
    }
    let start = doc_flat_placement(&doc, R1).expect("bound");
    // One gesture: the press snapshot, the tool's edit of the stack transform, one preview frame,
    // the release.
    let gesture = |ps: &mut PsEditorTabState, edit: &dyn Fn(&mut LayerTransform), pointer: Vec2| {
        let before = ps.stack.as_ref().and_then(|s| s.layer(r1)).map(|l| l.transform).expect("R1 is on the stack");
        ps.transform_gesture_before = Some((R1.to_owned(), before));
        ps.bound_drag = ps.begin_bound_drag(R1, Vec2::new(1.0, 1.0));
        assert!(ps.bound_drag.is_some(), "a bound raster starts a flat-space drag");
        if let Some(layer) = ps.stack.as_mut().and_then(|s| s.layer_mut(r1)) {
            edit(&mut layer.transform);
        }
        ps.preview_bound_raster_drag(Some(pointer));
        assert!(ps.stack.as_ref().and_then(|s| s.layer(r1)).is_some_and(|l| l.deform.is_some()), "the preview is the materialized mesh");
        ps.commit_transform_gesture(0, &project);
    };

    gesture(&mut ps, &|t| t.center.x += 4.0, Vec2::new(5.0, 1.0));
    let moved = doc_flat_placement(&doc, R1).expect("still bound");
    assert!((moved.1 - (start.1 + 2.0)).abs() < 1e-4, "moved in flat space: {moved:?}");
    assert!((moved.3 - start.3).abs() < 1e-6, "the rotation is untouched");

    gesture(&mut ps, &|t| t.rotation += 0.5, Vec2::new(9.0, 9.0));
    let rotated = doc_flat_placement(&doc, R1).expect("still bound");
    assert!((rotated.1 - moved.1).abs() < 1e-6 && (rotated.2 - moved.2).abs() < 1e-6, "a rotation keeps (u, v)");
    assert!((rotated.3 - (start.3 + 0.5)).abs() < 1e-5, "and turns the binding");

    assert!(ps.undo(&project));
    let undone = doc_flat_placement(&doc, R1).expect("bound");
    assert!((undone.3 - start.3).abs() < 1e-6, "undo restores the rotation");

    gesture(&mut ps, &|t| t.center.x += 60.0, Vec2::new(61.0, 1.0));
    assert_eq!(doc_binding(&doc, R1), None, "moved off the surface: unbound");
}

/// An effects render that grows a raster BOUND to a transformation layer keeps its binding exactly
/// and re-materializes it for the new size (`LayerDoc::set_effects`): no affine re-centre is written
/// over the binding's cached placement.
#[test]
fn effects_on_a_bound_raster_rematerialize_and_keep_the_binding() {
    let dir = ScratchDir::new("surface_effects");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    add_test_surface(&mut ps, &doc);
    let materialized = bind_r1(&mut ps, &doc).expect("a bound warp-enabled raster carries a mesh");
    let binding_before = find_node(&doc.lock().expect("doc lock"), R1).and_then(|n| n.surface_binding.clone()).expect("bound");
    let r1 = stack_raster_id(&ps, R1);
    let base_t = ps.stack.as_ref().and_then(|s| s.layer(r1)).map(|l| l.transform).expect("raster resident");
    let result = PsRasterEffectsResult {
        page_idx: 0,
        uid: R1.to_string(),
        id: r1,
        new_image: solid(4, 4, Color32::GREEN),
        origin: [1, 1],
        base_size: [2, 2],
        base_t,
        effects: vec![serde_json::json!({"type": "stroke"})],
    };
    ps.apply_ps_raster_effects_result(result, &project);

    let guard = doc.lock().expect("doc lock");
    let node = find_node(&guard, R1).expect("raster in the doc");
    assert_eq!(node.surface_binding.as_ref(), Some(&binding_before), "the binding is kept exactly");
    assert!(matches!(&node.body, NodeBody::Raster { effects, display_image, .. } if !effects.is_empty() && display_image.size == [4, 4]));
    let mapping = guard
        .page(0)
        .and_then(|p| p.nodes.iter().find(|n| n.uid == S))
        .and_then(LayerNode::surface_body)
        .and_then(SurfaceBody::active_mapping)
        .expect("an active surface");
    let (transform, deform) = ms_models::layer_model::surface::materialize::placement_of(&binding_before, &mapping, [4, 4]).expect("on the surface");
    assert!(deform_eq(&node.deform, &deform), "re-materialized for the 4x4 render");
    assert!(!deform_eq(&node.deform, &Some(materialized)), "the mesh changed with the size");
    assert_eq!([node.transform.cx, node.transform.cy, node.transform.rotation, node.transform.scale], [transform.cx, transform.cy, transform.rotation, transform.scale], "the binding's placement, not a re-centre");
}

// ---------------------------------------------------------------------------------------
// As-drawn sampling of the CPU composite readers (`composite_rect`: selection copy / cut and the
// patch tool; `sample_as_drawn`: the eyedropper) — the same `PageSampler` merge-down uses.
// ---------------------------------------------------------------------------------------

use crate::composite::PageSampler;

/// A `size` image whose every pixel differs from its neighbours (premultiplied, alpha `alpha`), so
/// a read from the wrong place cannot pass by accident.
fn pattern(size: [usize; 2], alpha: u8, seed: u8) -> ColorImage {
    let mut image = ColorImage::filled(size, Color32::TRANSPARENT);
    for y in 0..size[1] {
        for x in 0..size[0] {
            // Wrapping test arithmetic on small indices; any byte value is a valid channel.
            let c = |k: usize| u8::try_from((x * 37 + y * 11 + k * 53 + usize::from(seed)) % usize::from(alpha.max(1))).unwrap_or(0);
            image.pixels[y * size[0] + x] = Color32::from_rgba_premultiplied(c(0), c(1), c(2), alpha);
        }
    }
    image
}

/// A 16x16 stack (opaque patterned `Исходник`, half-transparent patterned `Клин`) with one user
/// raster carrying `image` at `transform`; returns the stack and the raster's id.
fn stack_with_raster(image: ColorImage, transform: LayerTransform) -> (LayerStack, LayerId) {
    let page = [16, 16];
    let mut stack = LayerStack::new(0, page, pattern(page, 255, 1), pattern(page, 128, 2));
    let id = stack.add_raster_layer_image("r".into(), image, transform);
    (stack, id)
}

/// A curved 3x3 own mesh over roughly `[8, 13] x [4, 9]` — far from the raster's affine footprint.
fn curved_mesh() -> DeformRec {
    DeformRec {
        cols: 3,
        rows: 3,
        points_px: vec![[8.0, 4.0], [10.5, 3.6], [13.0, 4.0], [8.3, 6.5], [10.5, 6.9], [12.7, 6.5], [8.0, 9.0], [10.5, 9.4], [13.0, 9.0]],
    }
}

/// Pins the undeformed path bit for bit: for layers without a mesh `composite_rect` is exactly the
/// per-pixel affine formula it used before the as-drawn sampler (rotated, scaled, partial layer,
/// fractional opacity, a selection mask and a rectangle overhanging the page).
#[test]
fn composite_rect_of_unmeshed_layers_is_the_affine_formula_bit_for_bit() {
    let transform = LayerTransform { center: Vec2::new(7.3, 6.1), rotation: 0.37, scale: 1.7 };
    let (stack, id) = stack_with_raster(pattern([5, 4], 255, 3), transform);
    let mut mask = Selection::empty(16, 16);
    mask.set_rect(2, 1, 14, 13);
    let layers: Vec<CompositeLayer<'_>> = stack.layers().iter().map(|l| (l, if l.id == id { 0.6 } else { 1.0 })).collect();
    for (rect, mask) in [(OverlayRectPx { x: 0, y: 0, w: 16, h: 16 }, None), (OverlayRectPx { x: 3, y: 2, w: 9, h: 7 }, Some(&mask)), (OverlayRectPx { x: 10, y: 11, w: 9, h: 8 }, None)] {
        let out = composite_rect(&layers, rect, mask);
        for row in 0..rect.h {
            for col in 0..rect.w {
                let (x, y) = (rect.x + col, rect.y + row);
                let mut expected = Color32::TRANSPARENT;
                if !mask.is_some_and(|m| !m.contains(x, y)) {
                    for (layer, opacity) in &layers {
                        expected = over(scale_premultiplied(sample_layer_world(layer, x, y), *opacity), expected);
                    }
                }
                assert_eq!(out.pixels[row * rect.w + col], expected, "pixel ({x}, {y}) of {rect:?}");
            }
        }
    }
}

/// A raster with its OWN mesh is read through that mesh by `composite_rect` (the patch / copy
/// composite), pixel-identical to merge-down's whole-page composite in every crop — including crops
/// that cut the mesh — and not at its affine footprint.
#[test]
fn composite_rect_reads_a_meshed_layer_as_merge_down_does() {
    let (mut stack, id) = stack_with_raster(pattern([4, 4], 255, 4), LayerTransform { center: Vec2::new(2.0, 2.0), rotation: 0.0, scale: 1.0 });
    stack.layer_mut(id).expect("raster resident").deform = Some(curved_mesh());
    let page = stack.size();
    let refs: Vec<&Layer> = stack.layers().iter().collect();
    let whole = composite_to_page(&refs, page);
    let layers: Vec<CompositeLayer<'_>> = refs.iter().map(|l| (*l, 1.0)).collect();
    for rect in [OverlayRectPx { x: 0, y: 0, w: 16, h: 16 }, OverlayRectPx { x: 6, y: 2, w: 5, h: 4 }, OverlayRectPx { x: 10, y: 6, w: 1, h: 1 }] {
        let out = composite_rect(&layers, rect, None);
        for row in 0..rect.h {
            for col in 0..rect.w {
                let (x, y) = (rect.x + col, rect.y + row);
                assert_eq!(out.pixels[row * rect.w + col], whole.pixels[y * page[0] + x], "pixel ({x}, {y}) of {rect:?}");
            }
        }
    }
    let raster = stack.layer(id).expect("raster resident");
    assert_ne!(PageSampler::of(raster, page).at(10, 6), Color32::TRANSPARENT, "the mesh covers (10, 6)");
    assert_eq!(PageSampler::of(raster, page).at(1, 1), Color32::TRANSPARENT, "nothing at the affine footprint");
    assert_ne!(sample_layer_world(raster, 1, 1), Color32::TRANSPARENT, "where the affine read would have looked");
}

/// Selection COPY of a meshed raster lifts the pixels the canvas shows inside the selection.
#[test]
fn copy_of_a_meshed_layer_lifts_its_drawn_pixels() {
    let (mut stack, id) = stack_with_raster(pattern([4, 4], 255, 5), LayerTransform { center: Vec2::new(2.0, 2.0), rotation: 0.0, scale: 1.0 });
    stack.layer_mut(id).expect("raster resident").deform = Some(curved_mesh());
    let page = stack.size();
    let drawn = PageSampler::of(stack.layer(id).expect("raster resident"), page);
    let expected: Vec<Color32> = (4..9).flat_map(|y| (8..13).map(move |x| (x, y))).map(|(x, y)| drawn.at(x, y)).collect();
    drop(drawn);
    let mut sel = Selection::empty(16, 16);
    sel.set_rect(8, 4, 13, 9);

    clip_into_new_layer(&mut stack, &sel, ClipMode::Copy, &[id]).expect("a non-empty selection");

    let top = stack.layers().last().expect("the copy is on top");
    assert_eq!(top.image.size, [5, 5]);
    assert_eq!(top.image.pixels, expected, "the copy is the layer as drawn");
    assert!(top.image.pixels.iter().any(|p| p.a() > 0), "and not the empty affine read");
}

/// The eyedropper reads a raster BOUND to a transformation layer through its materialized warp and
/// a raster with its OWN mesh through that mesh; selection copy of the bound raster does too.
#[test]
fn the_eyedropper_and_copy_read_bound_and_meshed_rasters_as_drawn() {
    let dir = ScratchDir::new("surface_sample");
    let project = project_in(&dir);
    let (mut ps, doc) = ps_on_doc_page(&project, false);
    let page = [16, 16];
    ps.stack = Some(LayerStack::new(0, page, filled(page, Color32::TRANSPARENT), filled(page, Color32::TRANSPARENT)));
    ps.sync_view_from_doc(0);
    add_test_surface(&mut ps, &doc);
    // R1 (red 2x2) bound, flat scale 1: drawn over page [-1, 3]², while its affine stops at 1.
    bind_node(&mut ps, &doc, R1);
    {
        let mut guard = doc.lock().expect("doc lock");
        let bound = find_node(&guard, R1).and_then(|n| n.surface_binding.clone()).expect("R1 is bound");
        guard.set_layer_placement(0, R1, PlacementIntent::Uv { u: bound.u, v: bound.v, rotation: bound.rotation, scale: 1.0 }).expect("flat scale 1");
    }
    // R2 (green, above R1) with its own mesh over [8, 12] x [4, 8], affine footprint [0, 2]².
    let green = solid(2, 2, Color32::GREEN);
    {
        let mut guard = doc.lock().expect("doc lock");
        guard.set_raster_pixels(0, R2, green.clone(), green, Vec::new(), true);
        let own = DeformRec { cols: 2, rows: 2, points_px: vec![[8.0, 4.0], [12.0, 4.0], [8.0, 8.0], [12.0, 8.0]] };
        let transform = find_node(&guard, R2).map(|n| n.transform).expect("R2 is resident");
        guard.set_layer_placement(0, R2, PlacementIntent::Affine { transform, deform: Some(own) }).expect("placeable");
    }
    ps.sync_view_from_doc(0);
    let r1 = stack_raster_id(&ps, R1);
    let r1_affine = ps.stack.as_ref().and_then(|s| s.layer(r1)).map(|l| sample_layer_world(l, 2, 2));
    assert_eq!(r1_affine, Some(Color32::TRANSPARENT), "the affine read misses (2, 2)");

    let red = Some(Color32::from_rgb(255, 0, 0));
    assert_eq!(ps.sample_visible_composite(2, 2), red, "the bound warp");
    assert_eq!(ps.sample_visible_composite(1, 1), red, "R2's affine footprint shows R1, not R2");
    assert_eq!(ps.sample_visible_composite(11, 7), Some(Color32::from_rgb(0, 255, 0)), "R2's own mesh");
    assert_eq!(ps.sample_visible_composite(12, 8), None, "past both meshes");

    let mut sel = Selection::empty(16, 16);
    sel.set_rect(0, 0, 3, 3);
    let stack = ps.stack.as_mut().expect("stack resident");
    clip_into_new_layer(stack, &sel, ClipMode::Copy, &[r1]).expect("a non-empty selection");
    let top = stack.layers().last().expect("the copy is on top");
    assert_eq!(top.image.size, [3, 3]);
    assert!(top.image.pixels.iter().all(|p| *p == Color32::RED), "the whole warped 3x3 corner is red");
}

/// A CUT of a meshed raster clears every image pixel its copy lifted (both come from the one
/// triangle walk), leaves nothing visible inside the selection, and keeps the rest of the layer.
#[test]
fn cut_of_a_meshed_layer_clears_every_lifted_pixel() {
    // Every pixel of the 4x4 pattern has a distinct colour, so a lifted colour names its pixel.
    let image = pattern([4, 4], 255, 6);
    let (mut stack, id) = stack_with_raster(image.clone(), LayerTransform { center: Vec2::new(2.0, 2.0), rotation: 0.0, scale: 1.0 });
    stack.layer_mut(id).expect("raster resident").deform = Some(curved_mesh());
    // Cuts the mesh: part of the layer stays outside the selection.
    let mut sel = Selection::empty(16, 16);
    sel.set_rect(9, 5, 12, 8);

    clip_into_new_layer(&mut stack, &sel, ClipMode::Cut, &[id]).expect("a non-empty selection");

    let lifted: BTreeSet<usize> = stack
        .layers()
        .last()
        .expect("the cut is on top")
        .image
        .pixels
        .iter()
        .filter(|p| p.a() > 0)
        .map(|p| image.pixels.iter().position(|q| q == p).expect("a lifted pixel is a layer pixel"))
        .collect();
    let after = &stack.layer(id).expect("raster resident").image.pixels;
    let cleared: BTreeSet<usize> = (0..after.len()).filter(|&i| after[i] != image.pixels[i]).collect();
    assert!(!lifted.is_empty(), "the selection covers part of the mesh");
    assert!(lifted.is_subset(&cleared), "lift ⊆ clear");
    assert!(cleared.iter().all(|&i| after[i] == Color32::TRANSPARENT), "cleared means transparent");
    assert!(cleared.len() < image.pixels.len(), "pixels outside the selection stay");
    let drawn = PageSampler::of(stack.layer(id).expect("raster resident"), stack.size());
    for y in 5..8 {
        for x in 9..12 {
            assert_eq!(drawn.at(x, y), Color32::TRANSPARENT, "nothing of the cut stays visible at ({x}, {y})");
        }
    }
}

/// A MINIFYING mesh (an 8x8 image drawn over 4x4 page px) shows one image pixel per page pixel,
/// but four map into each: the cut clears all of them, as the affine clear would, so the layer
/// shows nothing inside the selection afterwards — and still shows its pixels outside it.
#[test]
fn cut_of_a_minifying_mesh_leaves_nothing_visible_in_the_selection() {
    let image = pattern([8, 8], 255, 8);
    let (mut stack, id) = stack_with_raster(image, LayerTransform { center: Vec2::new(4.0, 4.0), rotation: 0.0, scale: 1.0 });
    stack.layer_mut(id).expect("raster resident").deform = Some(DeformRec { cols: 2, rows: 2, points_px: vec![[8.0, 4.0], [12.0, 4.0], [8.0, 8.0], [12.0, 8.0]] });
    let mut sel = Selection::empty(16, 16);
    sel.set_rect(9, 5, 11, 7);

    clip_into_new_layer(&mut stack, &sel, ClipMode::Cut, &[id]).expect("a non-empty selection");

    let layer = stack.layer(id).expect("raster resident");
    let cleared = layer.image.pixels.iter().filter(|p| **p == Color32::TRANSPARENT).count();
    assert_eq!(cleared, 16, "the 2x2 page px selection covers 4x4 image pixels");
    let drawn = PageSampler::of(layer, stack.size());
    for y in 4..8 {
        for x in 8..12 {
            let selected = (9..11).contains(&x) && (5..7).contains(&y);
            assert_eq!(drawn.at(x, y) == Color32::TRANSPARENT, selected, "page pixel ({x}, {y})");
        }
    }
}

/// The copy / cut layer list offers a meshed layer by where it is DRAWN: offered when its mesh
/// meets the selection although its affine footprint does not, not offered at its affine footprint.
#[test]
fn the_clip_layer_list_offers_a_meshed_layer_where_it_is_drawn() {
    let (mut stack, id) = stack_with_raster(pattern([4, 4], 255, 9), LayerTransform { center: Vec2::new(2.0, 2.0), rotation: 0.0, scale: 1.0 });
    stack.layer_mut(id).expect("raster resident").deform = Some(curved_mesh());
    let layer = stack.layer(id).expect("raster resident");
    let mut at_mesh = Selection::empty(16, 16);
    at_mesh.set_rect(9, 5, 12, 8);
    let mut at_affine = Selection::empty(16, 16);
    at_affine.set_rect(0, 0, 3, 3);
    assert!(layer_touches_selection(layer, &at_mesh, at_mesh.bounds().expect("non-empty")), "the mesh meets it");
    assert!(!layer_touches_selection(layer, &at_affine, at_affine.bounds().expect("non-empty")), "the affine footprint is not drawn");
    // Unmeshed: the affine read as before.
    stack.layer_mut(id).expect("raster resident").deform = None;
    let layer = stack.layer(id).expect("raster resident");
    assert!(layer_touches_selection(layer, &at_affine, at_affine.bounds().expect("non-empty")));
    assert!(!layer_touches_selection(layer, &at_mesh, at_mesh.bounds().expect("non-empty")));
}

/// Layers without a valid mesh keep the affine clear unchanged: the mesh query declines them.
#[test]
fn the_cut_clear_of_an_unmeshed_layer_keeps_the_affine_rule() {
    let transform = LayerTransform { center: Vec2::new(7.3, 6.1), rotation: 0.37, scale: 1.7 };
    let (mut stack, id) = stack_with_raster(pattern([5, 4], 255, 7), transform);
    let all = [0, 0, 16, 16];
    assert!(cut_clear_pixels(stack.layer(id).expect("raster resident"), all, |_, _| true).is_none(), "no mesh");
    // A 1-column grid is not a valid mesh; it is drawn — and cleared — affinely.
    stack.layer_mut(id).expect("raster resident").deform = Some(DeformRec { cols: 1, rows: 2, points_px: vec![[0.0, 0.0], [0.0, 4.0]] });
    assert!(cut_clear_pixels(stack.layer(id).expect("raster resident"), all, |_, _| true).is_none(), "invalid mesh");
}

/// Resident tiles of every stack layer, in stack order, counted as the meshes its cache draws.
fn resident_layer_tiles(ps: &mut PsEditorTabState, ctx: &egui::Context) -> Vec<usize> {
    let view = viewport::ViewTransform {
        viewport_rect: Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 400.0)),
        zoom: 1.0,
        center_world: Vec2::ZERO,
    };
    let ids: Vec<LayerId> = ps.stack.as_ref().map(|stack| stack.layers().iter().map(|layer| layer.id).collect()).unwrap_or_default();
    ids.into_iter()
        .map(|id| {
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                if let (Some(stack), Some(cache)) = (ps.stack.as_ref(), ps.render_cache.get_mut(&id))
                    && let Some(layer) = stack.layer(id)
                {
                    cache.draw(ui.painter(), &view, 1.0, layer);
                }
            });
            let meshes = output.shapes.iter().filter(|clipped| matches!(clipped.shape, egui::Shape::Mesh(_))).count();
            output.drop_without_applying_deltas();
            meshes
        })
        .collect()
}

/// Characterization: ONE per-frame tile budget (`TILE_UPLOAD_BUDGET_PER_FRAME`) is shared by every
/// layer in stack order, so a tall page's first upload spreads over frames.
#[test]
fn upload_layers_shares_one_tile_budget_across_layers_in_stack_order() {
    // 3x2 tiles per base layer at the 1024 side: 12 tiles, 8 per frame.
    let page = [2100, 1100];
    let mut ps = PsEditorTabState {
        stack: Some(LayerStack::new(0, page, filled(page, Color32::WHITE), filled(page, Color32::TRANSPARENT))),
        ..Default::default()
    };
    let ctx = egui::Context::default();
    ps.sync_render_cache();
    ps.upload_layers(&ctx);
    assert_eq!(resident_layer_tiles(&mut ps, &ctx), vec![6, 2]);
    ps.upload_layers(&ctx);
    assert_eq!(resident_layer_tiles(&mut ps, &ctx), vec![6, 6]);
}

/// A layer whose image was resized loses its old-size tiles in `sync_render_cache` itself, even
/// on a frame whose upload budget never reaches it.
#[test]
fn sync_render_cache_frees_the_tiles_of_a_resized_layer() {
    let page = [1500, 1300];
    let mut ps = PsEditorTabState {
        stack: Some(LayerStack::new(0, page, filled(page, Color32::WHITE), filled(page, Color32::TRANSPARENT))),
        ..Default::default()
    };
    let ctx = egui::Context::default();
    ps.sync_render_cache();
    ps.upload_layers(&ctx);
    assert_eq!(resident_layer_tiles(&mut ps, &ctx), vec![4, 4]);
    let clean_id = ps.stack.as_ref().and_then(|stack| stack.layers().get(1)).map(|layer| layer.id).expect("clean base layer");
    if let Some(layer) = ps.stack.as_mut().and_then(|stack| stack.layer_mut(clean_id)) {
        layer.image = filled([10, 10], Color32::TRANSPARENT);
    }
    ps.sync_render_cache();
    assert_eq!(resident_layer_tiles(&mut ps, &ctx), vec![4, 0], "no old-size tile draws through the resized layer");
}
