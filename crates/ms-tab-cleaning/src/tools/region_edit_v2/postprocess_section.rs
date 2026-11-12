/*
File: region_edit_v2/postprocess_section.rs

Purpose:
The host's «Постобработка» section: the region-editor section chrome around the shared settings
body of `ms_region_postprocess`, docked at the bottom of the «Редактор области» scrolled body,
under the selected engine's parameters. One section per hosted tool, editing the tool's ONE live
`PostprocessStore`, whichever engine is selected.

Key structures:
- `PostprocessAttention`: the "look here" after a generation (Idle -> Armed -> Running), GUI-free
- `AttentionFrame`: what one drawn frame of the section does for it (open, scroll, flash)

Key functions:
- `draw_postprocess_section()`: the chrome, pure over a settings value (headless-testable)
- `flash_intensity()`: the pure two-pulse curve of the flash
- `RegionEditHost::draw_postprocess()`: the host's call, over its store

Notes:
The body (dials, checkbox, ranges, texts) is `ms_region_postprocess::draw_postprocess_body`, the
one owner; this file adds the chrome every region-editor section uses
(`RegionEditToolBase::draw_region_editor_collapsible_section_with`, collapsed by default), the
store's notice line, and the bottom placement (`ms_widgets::panel_dock::elastic::bottom_aligned`).
WHETHER it is drawn is `RegionEditHost::postprocess_section_shown` (`host.rs`): the selected
engine answers raw, or the shown variant is raw.

Attention: the host arms `PostprocessAttention` (in `land_variant`) when the first RAW variant of a
generation lands (a later variant of the same generation does not; final pixels never do) and
clears it with the variants (`discard_results`: cancel, apply, deactivate; not on an engine switch,
the section is the host's). Its clock starts on the first frame the section is actually DRAWN (a
hidden dock tab or a collapsed dock panel leaves it armed; the dock panel is never forced open),
and that frame opens the section once (`CollapsingHeader::open(Some(true))` stores the state, so
the user may close it again and is not fought); the dock body scrolls the section's top into view
while it opens plus one settle frame (the bottom-docked body lags its height by a frame) and stops
for good once the user starts closing it, and two yellow pulses (`ms_theme::status::
ATTENTION_FLASH_FILL`) are painted behind the section within `ATTENTION` (3 s). Repaints are
requested only while it runs.
*/

use super::host::RegionEditHost;
use crate::tools::base::RegionEditToolBase;
use ms_region_postprocess::PostprocessSettings;
use ms_widgets::panel_dock::elastic;
use eframe::egui;
use std::time::Duration;

/// How long the attention runs once the section is drawn: two flash pulses.
pub(super) const ATTENTION: Duration = Duration::from_secs(3);

/// Pulses of the flash inside `ATTENTION`.
const FLASH_PULSES: f32 = 2.0;

/// Repaint interval while the attention runs: smooth enough for a 1.5 s pulse.
const FLASH_REPAINT: Duration = Duration::from_millis(33);

/// Frames the scroll keeps following once the section stopped growing: the bottom-docked body
/// places the section from its height LAST frame (`elastic::bottom_aligned`), so the final
/// position settles one frame after the final height.
const SCROLL_SETTLE_FRAMES: u8 = 2;

/// Corner radius of the flash band, points.
const FLASH_CORNER_RADIUS: u8 = 4;

/// Strength of the flash `elapsed_s` seconds after the attention started, in `0.0..=1.0`:
/// `0.5 * (1 - cos(2pi * 2 * t / 3))` on `[0, ATTENTION)` — two pulses, zero at 0, 1.5 and 3 s,
/// peaking at 0.75 and 2.25 s — and `0.0` outside it (also for a negative or NaN time).
#[must_use]
pub(super) fn flash_intensity(elapsed_s: f64) -> f32 {
    if !(0.0..ATTENTION.as_secs_f64()).contains(&elapsed_s) {
        return 0.0;
    }
    // `Duration` is the std's checked f64 -> f32 seconds conversion (no `as`); the range check
    // above already rules out what it refuses (negative, NaN, overflow).
    let Ok(elapsed) = Duration::try_from_secs_f64(elapsed_s) else {
        return 0.0;
    };
    let phase = std::f32::consts::TAU * FLASH_PULSES * elapsed.as_secs_f32() / ATTENTION.as_secs_f32();
    (0.5 * (1.0 - phase.cos())).clamp(0.0, 1.0)
}

/// Where the attention is. `Idle` until a generation arms it; `Running` from the first frame
/// the section is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
enum AttentionState {
    #[default]
    Idle,
    /// Armed by a landing; waits for the section to be drawn.
    Armed,
    Running {
        /// `Context::time` of the first drawn frame, seconds.
        started_at: f64,
        /// Frames the scroll still follows (`SCROLL_SETTLE_FRAMES` while the section grows).
        scroll_frames: u8,
        /// The scroll still follows the opening; ends for good once the section is fully open
        /// and settled, or as soon as the user starts closing it.
        following: bool,
    },
}

/// The "look here" of the «Постобработка» section after a generation: armed by the host, run by
/// the section's own draw (`begin_frame` before it, `end_frame` with the section's openness
/// after it). GUI-free state; one per hosted tool.
#[derive(Debug, Default)]
pub(super) struct PostprocessAttention {
    state: AttentionState,
    /// The section's openness on the last drawn frame (`CollapsingResponse::openness`): a drop
    /// means the user is closing it, and the scroll stops following.
    last_openness: f32,
}

/// What one drawn frame of the section does for the attention.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(super) struct AttentionFrame {
    /// Open the section (only the first drawn frame of a trigger).
    pub force_open: bool,
    /// Scroll the panel so the section's top is at the top of the view.
    pub scroll: bool,
    /// Flash strength, `flash_intensity` of the elapsed time.
    pub flash: f32,
    /// The attention runs: keep repainting.
    pub animating: bool,
}

impl PostprocessAttention {
    /// Arms the attention: the next drawn frame of the section starts it. Re-arming a running
    /// one restarts it.
    pub(super) fn trigger(&mut self) {
        self.state = AttentionState::Armed;
    }

    /// Forgets a pending or running attention (the variants it was about are gone).
    pub(super) fn clear(&mut self) {
        self.state = AttentionState::Idle;
    }

    /// Whether the attention is armed or running.
    #[cfg(test)]
    pub(super) fn is_pending(&self) -> bool {
        self.state != AttentionState::Idle
    }

    /// Whether the attention is armed and still waits for a drawn frame.
    #[cfg(test)]
    pub(super) fn is_armed(&self) -> bool {
        self.state == AttentionState::Armed
    }

    /// The section's openness on the last drawn frame.
    #[cfg(test)]
    pub(super) fn last_openness(&self) -> f32 {
        self.last_openness
    }

    /// Called on each drawn frame of the section BEFORE it is drawn, with `Context::time`
    /// seconds. Starts an armed attention (its clock starts now), and ends a running one past
    /// `ATTENTION`.
    pub(super) fn begin_frame(&mut self, now_s: f64) -> AttentionFrame {
        match self.state {
            AttentionState::Idle => AttentionFrame::default(),
            AttentionState::Armed => {
                self.state = AttentionState::Running { started_at: now_s, scroll_frames: SCROLL_SETTLE_FRAMES, following: true };
                AttentionFrame { force_open: true, scroll: true, flash: flash_intensity(0.0), animating: true }
            }
            AttentionState::Running { started_at, scroll_frames, .. } => {
                let elapsed = now_s - started_at;
                if elapsed >= ATTENTION.as_secs_f64() {
                    self.state = AttentionState::Idle;
                    return AttentionFrame::default();
                }
                AttentionFrame { force_open: false, scroll: scroll_frames > 0, flash: flash_intensity(elapsed), animating: true }
            }
        }
    }

    /// Called on each drawn frame of the section AFTER it is drawn, with its openness
    /// (`0.0` closed, `1.0` open). While the section opens the scroll keeps following, then for
    /// `SCROLL_SETTLE_FRAMES - 1` more frames; a shrinking openness (the user closes it) ends the
    /// following for this trigger.
    pub(super) fn end_frame(&mut self, openness: f32) {
        let previous = self.last_openness;
        self.last_openness = openness;
        let AttentionState::Running { scroll_frames, following, .. } = &mut self.state else {
            return;
        };
        if !*following {
            return;
        }
        if openness < previous {
            *following = false;
            *scroll_frames = 0;
        } else if openness < 1.0 {
            *scroll_frames = SCROLL_SETTLE_FRAMES;
        } else {
            *scroll_frames = scroll_frames.saturating_sub(1);
            *following = *scroll_frames > 0;
        }
    }
}

/// Draws the «Постобработка» section for `settings` and returns whether a value changed.
///
/// Call it as the LAST thing of the scrolled body, directly in the `Ui` the dock hands the panel
/// (or a `push_id` child of it), never inside a nested `ScrollArea`: it sits at the bottom of the
/// body's free room while the body is shorter than the panel, and right after the content once
/// the body scrolls (`elastic::bottom_aligned` contract). `salt` is the tool's stable,
/// NON-localized key (`PostprocessStoreSpec::section_salt`); it keys the remembered section
/// height, the fold state and the body's widget ids. The section starts collapsed. `notice` is a
/// localized line drawn at the top of the body, red when its flag says it is an error.
///
/// `attention` is driven here, one step per drawn frame (`PostprocessAttention`): a starting one
/// opens the section once, the enclosing scroll area follows the opening, and the flash is
/// painted BEHIND the header and the body; repaints are requested only while it runs.
#[must_use]
pub(super) fn draw_postprocess_section(ui: &mut egui::Ui, salt: &'static str, settings: &mut PostprocessSettings, notice: Option<(&str, bool)>, attention: &mut PostprocessAttention) -> bool {
    let frame = attention.begin_frame(ui.ctx().time());
    let mut changed = false;
    elastic::bottom_aligned(ui, (salt, "postprocess"), |ui| {
        // A slot reserved BEFORE the section's own shapes, so the flash filled into it after the
        // draw (`Painter::set`, egui-0.36.2/src/painter.rs:242) sits behind the header and dials.
        let flash_slot = ui.painter().add(egui::Shape::Noop);
        let open = frame.force_open.then_some(true);
        let response = RegionEditToolBase::draw_region_editor_collapsible_section_with(ui, (salt, "postprocess"), ms_region_postprocess::section_title(), false, open, |ui| {
            if let Some((text, error)) = notice {
                let colour = if error { ms_theme::status::ERROR } else { ms_theme::status::WARNING };
                ui.colored_label(colour, text);
            }
            changed = ms_region_postprocess::draw_postprocess_body(ui, settings, (salt, "postprocess_body"));
        });
        let bottom = response.body_response.as_ref().map_or(response.header_response.rect.bottom(), |body| body.rect.bottom());
        // The full width of the body, not the header's: a default collapsing header is only as
        // wide as its text (`collapsing_header.rs:526-529`, without `collapsing_header_frame`).
        let section = egui::Rect::from_x_y_ranges(ui.max_rect().x_range(), egui::Rangef::new(response.header_response.rect.top(), bottom));
        if frame.flash > 0.0 {
            ui.painter().set(flash_slot, egui::Shape::rect_filled(section, egui::CornerRadius::same(FLASH_CORNER_RADIUS), ms_theme::status::ATTENTION_FLASH_FILL.gamma_multiply(frame.flash)));
        }
        if frame.scroll {
            // Sets the pass's scroll target for the enclosing dock-body `ScrollArea`
            // (egui-0.36.2/src/ui.rs:1405-1418); `none()` jumps, so the section never trails a
            // body that is still growing under the opening header.
            ui.scroll_to_rect_animation(section, Some(egui::Align::Min), egui::style::ScrollAnimation::none());
        }
        attention.end_frame(response.openness);
    });
    if frame.scroll {
        // The scroll follows the opening frame by frame; the collapsing animation repaints on its
        // own, the settle frames after it do not.
        ui.ctx().request_repaint();
    } else if frame.animating {
        ui.ctx().request_repaint_after(FLASH_REPAINT);
    }
    changed
}

impl RegionEditHost {
    /// Draws the section over the tool's live settings and hands an edit to the store, which
    /// owes the save; the shown raw variant is re-derived from the new values on the next pass
    /// (`reconcile_postprocess`). Runs the tool's `postprocess_attention` on this drawn frame.
    pub(super) fn draw_postprocess(&mut self, ui: &mut egui::Ui) {
        let mut settings = self.postprocess.settings();
        let notice = self.postprocess.notice();
        let changed = draw_postprocess_section(ui, self.spec.postprocess.section_salt, &mut settings, notice.as_ref().map(|(text, error)| (text.as_str(), *error)), &mut self.postprocess_attention);
        if changed {
            self.postprocess.edit(settings);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    /// Without input nothing changes, and a collapsed section does not touch the settings.
    #[test]
    fn an_untouched_section_reports_no_change() {
        let ctx = egui::Context::default();
        let mut settings = PostprocessSettings::default();
        let mut changed = true;
        for _ in 0..2 {
            ctx.run_ui(egui::RawInput::default(), |ui| {
                changed = draw_postprocess_section(ui, "cleaning_postprocess_section_test", &mut settings, Some(("notice", true)), &mut PostprocessAttention::default());
            })
            .drop_without_applying_deltas();
        }
        assert!(!changed);
        assert_eq!(settings, PostprocessSettings::default());
    }

    /// The flash is two pulses: dark at 0, 1.5 and 3 s, full at 0.75 and 2.25 s, nothing
    /// outside the window.
    #[test]
    fn flash_intensity_has_two_pulses_in_three_seconds() {
        let near = |value: f32, expected: f32| (value - expected).abs() < 1e-4;
        assert!(near(flash_intensity(0.0), 0.0));
        assert!(near(flash_intensity(0.75), 1.0));
        assert!(near(flash_intensity(1.5), 0.0));
        assert!(near(flash_intensity(2.25), 1.0));
        assert!(flash_intensity(2.999) < 0.01);
        assert!(flash_intensity(0.3) > 0.0 && flash_intensity(0.3) < 1.0);
        for outside in [-0.1, 3.0, 10.0, f64::NAN, f64::INFINITY] {
            assert!(near(flash_intensity(outside), 0.0), "{outside}");
        }
    }

    /// An armed attention does nothing until the section is drawn: the clock starts on the first
    /// `begin_frame`, however late.
    #[test]
    fn attention_waits_for_the_first_drawn_frame() {
        let mut attention = PostprocessAttention::default();
        assert_eq!(attention.begin_frame(1.0), AttentionFrame::default(), "idle does nothing");
        attention.trigger();
        assert!(attention.is_armed());
        // Long after the landing (the dock tab was hidden), the first drawn frame starts it.
        let first = attention.begin_frame(100.0);
        assert!(first.force_open && first.scroll && first.animating);
        assert!(!attention.is_armed() && attention.is_pending());
        attention.end_frame(0.0);
        let later = attention.begin_frame(100.75);
        assert!(later.animating && (later.flash - 1.0).abs() < 1e-4, "the clock started at 100 s: {later:?}");
    }

    /// The section is opened on the first frame only; the scroll follows while it opens and one
    /// settle frame after, and stops for good when the user starts closing it.
    #[test]
    fn attention_forces_open_once_and_scrolls_while_opening() {
        let mut attention = PostprocessAttention::default();
        attention.trigger();
        assert!(attention.begin_frame(0.0).force_open);
        attention.end_frame(0.1);
        let frame = attention.begin_frame(0.02);
        assert!(!frame.force_open && frame.scroll, "opening: {frame:?}");
        attention.end_frame(0.6);
        assert!(attention.begin_frame(0.04).scroll);
        attention.end_frame(1.0);
        assert!(attention.begin_frame(0.06).scroll, "one settle frame after the full height");
        attention.end_frame(1.0);
        assert!(!attention.begin_frame(0.08).scroll, "settled");
        attention.end_frame(1.0);
        assert!(!attention.begin_frame(0.1).scroll);

        // The user closes it during the opening: no more scrolling, no reopening.
        let mut attention = PostprocessAttention::default();
        attention.trigger();
        attention.begin_frame(0.0);
        attention.end_frame(0.5);
        attention.begin_frame(0.02);
        attention.end_frame(0.3);
        for step in 2..10_u32 {
            let frame = attention.begin_frame(f64::from(step) * 0.02);
            assert!(!frame.scroll && !frame.force_open, "closed by the user: {frame:?}");
            attention.end_frame(0.0);
        }
    }

    /// Past three seconds the attention is over and asks for nothing more.
    #[test]
    fn attention_ends_after_three_seconds() {
        let mut attention = PostprocessAttention::default();
        attention.trigger();
        attention.begin_frame(5.0);
        attention.end_frame(1.0);
        assert!(attention.begin_frame(7.9).animating);
        attention.end_frame(1.0);
        assert_eq!(attention.begin_frame(8.0), AttentionFrame::default());
        assert!(!attention.is_pending());
        attention.trigger();
        attention.clear();
        assert!(!attention.is_pending(), "clear drops an armed one");
    }

    /// Headless: an attention opens the collapsed section (egui reports the openness, which
    /// ends fully open) and ends after its three seconds; without one the section stays closed.
    #[test]
    fn an_attention_opens_the_section() {
        // 80 frames of 50 ms: the attention armed after frame 2 starts at 0.15 s and is over at
        // 3.15 s, before the last frame (3.95 s).
        let run = |arm: bool| {
            let ctx = egui::Context::default();
            let mut settings = PostprocessSettings::default();
            let mut attention = PostprocessAttention::default();
            let mut opened = false;
            let mut flashed_behind = false;
            for frame in 0..80_u32 {
                let input = egui::RawInput { time: Some(f64::from(frame) * 0.05), ..Default::default() };
                let output = ctx.run_ui(input, |ui| {
                    let _changed = draw_postprocess_section(ui, "cleaning_postprocess_attention_test", &mut settings, None, &mut attention);
                });
                // The flash is the one yellow fill, and it precedes (lies under) every text.
                let flash = output.shapes.iter().position(|clipped| matches!(&clipped.shape, egui::Shape::Rect(rect) if rect.fill.a() > 0 && rect.fill.r() > rect.fill.b().saturating_add(10)));
                let first_text = output.shapes.iter().position(|clipped| matches!(clipped.shape, egui::Shape::Text(_)));
                if let (Some(flash), Some(text)) = (flash, first_text) {
                    assert!(flash < text, "the flash is painted behind the section");
                    flashed_behind = true;
                }
                output.drop_without_applying_deltas();
                opened |= attention.last_openness() > 0.0;
                if arm && frame == 2 {
                    assert!(!opened, "closed before the trigger");
                    attention.trigger();
                }
            }
            (attention, opened, flashed_behind)
        };
        let (idle, opened, flashed) = run(false);
        assert!(!opened && idle.last_openness() <= 0.0, "no attention, the section stays closed");
        assert!(!flashed, "and nothing flashes");

        let (attention, opened, flashed) = run(true);
        assert!(opened && flashed);
        assert!((attention.last_openness() - 1.0).abs() < f32::EPSILON, "the attention left it open: {}", attention.last_openness());
        assert!(!attention.is_pending(), "and is over");
    }

    /// Every key the section draws (the body's, owned by `ms_region_postprocess`, and the
    /// store's notices) exists in both reference catalogs with the placeholders the code fills.
    /// A `t!` call cannot check this: a unit test runs with no catalog loaded.
    #[test]
    fn the_reference_catalogs_carry_the_section_keys() {
        let keys: [(&str, &[&str]); 13] = [
            ("cleaning.region_postprocess.section_title", &[]),
            ("cleaning.region_postprocess.feather_label", &[]),
            ("cleaning.region_postprocess.feather_hint", &[]),
            ("cleaning.region_postprocess.color_match_label", &[]),
            ("cleaning.region_postprocess.color_match_hint", &[]),
            ("cleaning.region_postprocess.color_match_local_label", &[]),
            ("cleaning.region_postprocess.color_match_local_hint", &[]),
            ("cleaning.region_postprocess.color_match_scale_label", &[]),
            ("cleaning.region_postprocess.color_match_scale_hint", &[]),
            ("cleaning.tab.pixels_suffix", &[]),
            ("cleaning.tools.area_editor.postprocess_moved_aside_status", &["{path}"]),
            ("cleaning.tools.area_editor.postprocess_save_blocked_error", &["{err}"]),
            ("cleaning.tools.area_editor.postprocess_save_error", &["{err}"]),
        ];
        for (tag, source) in ms_i18n::embedded_locales().iter().filter(|(tag, _)| matches!(*tag, "en" | "ru")) {
            let catalog: Value = serde_json::from_str(source).unwrap_or_else(|error| panic!("locale `{tag}` is not valid JSON: {error}"));
            for (key, placeholders) in keys {
                let text = catalog.get(key).and_then(Value::as_str).unwrap_or_else(|| panic!("locale `{tag}` lacks `{key}`"));
                assert!(!text.trim().is_empty(), "locale `{tag}`: `{key}` is empty");
                for placeholder in placeholders {
                    assert!(text.contains(placeholder), "locale `{tag}`: `{key}` must carry `{placeholder}`");
                }
            }
        }
    }
}
