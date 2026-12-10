/*
File: crates/ms-tab-cleaning/src/tools/watermark_templates/session.rs

Purpose:
The state machine of one «Водяные знаки» template session: picking copies on the canvas,
the running build or extension, the unsaved result and a failure, plus the pure rules the
panel and the tool share (when «Построить» is enabled and why not, when the canvas selection
is diverted, the chapter key the stored references carry).

Key structures:
- `Session`: `Idle` / `Picking` / `Running` / `Result` / `Failed`.
- `Picking`, `PickSlot`: the picks so far and the intakes still in flight.
- `Running`: the job, its progress and the picks to return to on cancel or failure.
- `ResultState`: the grown library, its report, previews, marks, the name and the save state.
- `SaveTarget` / `ExtendTarget`: a new template or a stored one (id + loaded revision).
- `SessionCommand`: what a panel button asks the tool to do next frame.
- `BuildBlock`: why «Построить» is disabled.

Key functions:
- `chapter_key()`: `<title dir name>/<chapter dir name>`, the opaque chapter key of
  `ms_watermark::PageKey`.
- `build_block()`: the «Построить» rule (pure).

Notes:
- Diversion of the canvas selection is wanted exactly while `Picking` holds fewer than
  `PICKS_MAX` picks counting the intakes in flight (`Session::wants_diversion`); the tool adds
  "active" and the session capability and keeps the base flag in step every frame.
- Nothing here writes anything: only «Сохранить» in the result view stores a library.
*/

use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;

use eframe::egui;
use ms_project::ProjectData;
use ms_watermark::constants::{PICKS_MAX, PICKS_MIN};
use ms_watermark::{Library, PickBackground, PxRect, TemplateId};

use super::build_job::{BuildJob, BuildReport, Phase};
use super::marks::{MarkKind, PageMark};

/// The chapter key of `project`: `<title dir name>/<chapter dir name>`. Two titles often share
/// a chapter folder name («1»), so the title is part of it; the engine treats it as opaque.
pub(super) fn chapter_key(project: &ProjectData) -> String {
    let name = |path: &Path| path.file_name().map_or_else(|| path.to_string_lossy().into_owned(), |name| name.to_string_lossy().into_owned());
    format!("{}/{}", name(&project.paths.title_dir), name(&project.project_dir))
}

/// One accepted pick.
pub(super) struct PickSlot {
    /// Canvas page index (`Page::idx`).
    pub(super) page_idx: usize,
    /// The pick, decoded page px.
    pub(super) rect: PxRect,
    /// `[width, height]` of the decoded page.
    pub(super) page_size: [u32; 2],
    pub(super) class: PickBackground,
    /// The thumbnail texture (`None` while not uploaded).
    pub(super) thumb: Option<egui::TextureHandle>,
}

/// Why «Построить» is disabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BuildBlock {
    /// A drag is still being read.
    IntakePending { pending: usize },
    /// Fewer than `PICKS_MIN` picks.
    TooFew { have: usize },
    /// More than `PICKS_MAX` picks.
    TooMany { have: usize },
    /// No pick on this background side.
    MissingSide { missing: PickBackground },
}

/// The «Построить» rule: no intake in flight, `PICKS_MIN..=PICKS_MAX` picks, at least one light
/// and one dark. `None` = enabled.
pub(super) fn build_block(classes: &[PickBackground], pending_intakes: usize) -> Option<BuildBlock> {
    if pending_intakes > 0 {
        return Some(BuildBlock::IntakePending { pending: pending_intakes });
    }
    let have = classes.len();
    if have < PICKS_MIN {
        return Some(BuildBlock::TooFew { have });
    }
    if have > PICKS_MAX {
        return Some(BuildBlock::TooMany { have });
    }
    for side in [PickBackground::Light, PickBackground::Dark] {
        if !classes.contains(&side) {
            return Some(BuildBlock::MissingSide { missing: side });
        }
    }
    None
}

/// The picking state.
#[derive(Default)]
pub(super) struct Picking {
    pub(super) picks: Vec<PickSlot>,
    /// Drags sent to the intake worker and not answered yet.
    pub(super) pending_intakes: usize,
    /// The last refusal (user text), shown until the next accepted pick.
    pub(super) notice: Option<String>,
}

impl Picking {
    /// Whether another drag may become a pick (`PICKS_MAX` counting the intakes in flight).
    pub(super) fn accepts_more(&self) -> bool {
        self.picks.len().saturating_add(self.pending_intakes) < PICKS_MAX
    }

    /// Why «Построить» is disabled, `None` when it is enabled.
    pub(super) fn build_block(&self) -> Option<BuildBlock> {
        let classes: Vec<PickBackground> = self.picks.iter().map(|pick| pick.class).collect();
        build_block(&classes, self.pending_intakes)
    }

    /// The picks as canvas marks.
    pub(super) fn marks(&self) -> impl Iterator<Item = PageMark> + '_ {
        self.picks.iter().map(|pick| PageMark { page_idx: pick.page_idx, rect: pick.rect, page_size: pick.page_size, kind: MarkKind::Pick })
    }
}

/// A stored template being extended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ExtendTarget {
    pub(super) id: TemplateId,
    /// The revision the save expects (the panel's, replaced by the loaded one).
    pub(super) revision: u64,
    /// The template's name, for the titles.
    pub(super) name: String,
}

/// Where a result is saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SaveTarget {
    /// A new template (`TemplateStore::create`).
    New,
    /// Back into a stored template (`TemplateStore::save_library`, optimistic on `revision`).
    Existing(ExtendTarget),
}

/// A running build or extension.
pub(super) struct Running {
    pub(super) target: SaveTarget,
    pub(super) phase: Phase,
    pub(super) job: BuildJob,
    /// The picks of a build, restored on cancel or failure (`None` for an extension).
    pub(super) resume: Option<Picking>,
}

/// The result textures (`None` when the image was empty).
#[derive(Default)]
pub(super) struct ResultPreviews {
    pub(super) mark: Option<egui::TextureHandle>,
    pub(super) alpha: Option<egui::TextureHandle>,
}

/// An unsaved result.
pub(super) struct ResultState {
    pub(super) target: SaveTarget,
    /// Shared with the save request, never deep-copied on the GUI thread.
    pub(super) library: Arc<Library>,
    pub(super) report: BuildReport,
    pub(super) previews: ResultPreviews,
    pub(super) marks: Vec<PageMark>,
    /// The name of a new template (edited in the view).
    pub(super) name: String,
    /// A save request is in flight.
    pub(super) saving: bool,
    /// The last save failure (user text).
    pub(super) save_error: Option<String>,
}

/// One template session.
#[derive(Default)]
pub(super) enum Session {
    #[default]
    Idle,
    Picking(Picking),
    Running(Box<Running>),
    Result(Box<ResultState>),
    /// A build or extension failed (user text); a build keeps its picks for another try.
    Failed { error: String, resume: Option<Picking> },
}

impl Session {
    /// Whether the session wants the next finished canvas selection (see the file header).
    pub(super) fn wants_diversion(&self) -> bool {
        match self {
            Self::Picking(picking) => picking.accepts_more(),
            Self::Idle | Self::Running(_) | Self::Result(_) | Self::Failed { .. } => false,
        }
    }

    /// The stored template an extension is running on or holds an unsaved result for.
    pub(super) fn extension_target(&self) -> Option<&TemplateId> {
        let target = match self {
            Self::Running(running) => &running.target,
            Self::Result(result) => &result.target,
            Self::Idle | Self::Picking(_) | Self::Failed { .. } => return None,
        };
        match target {
            SaveTarget::Existing(target) => Some(&target.id),
            SaveTarget::New => None,
        }
    }

    /// Whether no session is open.
    pub(super) fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }

    /// The marks to paint now: the picks while picking (also behind a running build or a
    /// failure; at most `PICKS_MAX`, so owned), the whole result (borrowed: it may hold
    /// thousands) otherwise.
    pub(super) fn marks(&self) -> Cow<'_, [PageMark]> {
        let picks = |picking: Option<&Picking>| Cow::Owned(picking.map(|picking| picking.marks().collect()).unwrap_or_default());
        match self {
            Self::Idle => Cow::Borrowed(&[]),
            Self::Picking(picking) => picks(Some(picking)),
            Self::Running(running) => picks(running.resume.as_ref()),
            Self::Result(result) => Cow::Borrowed(&result.marks),
            Self::Failed { resume, .. } => picks(resume.as_ref()),
        }
    }
}

/// What a panel button asks the tool to do in its next `draw_overlay_ui`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SessionCommand {
    /// Start picking a new template.
    NewTemplate,
    /// Extend a stored template from this chapter.
    Extend(ExtendTarget),
    /// Remove pick `index`.
    RemovePick(usize),
    /// Run the build from the picks.
    Build,
    /// Stop the running job.
    CancelRun,
    /// Back from a failed build to its picks.
    BackToPicks,
    /// Save the result.
    Save,
    /// End the session (picks, failure or an unsaved result are dropped; nothing is written).
    Discard,
}

#[cfg(test)]
mod tests {
    use super::*;
    use PickBackground::{Dark, Light};

    #[test]
    fn build_is_enabled_only_for_two_to_four_picks_with_both_sides() {
        // Every class combination of 0-5 picks.
        for count in 0..=5usize {
            for bits in 0..(1u32 << count) {
                let classes: Vec<PickBackground> = (0..count).map(|i| if bits & (1 << i) == 0 { Light } else { Dark }).collect();
                let lights = classes.iter().filter(|&&c| c == Light).count();
                let expected = if count < PICKS_MIN {
                    Some(BuildBlock::TooFew { have: count })
                } else if count > PICKS_MAX {
                    Some(BuildBlock::TooMany { have: count })
                } else if lights == 0 {
                    Some(BuildBlock::MissingSide { missing: Light })
                } else if lights == count {
                    Some(BuildBlock::MissingSide { missing: Dark })
                } else {
                    None
                };
                assert_eq!(build_block(&classes, 0), expected, "{classes:?}");
            }
        }
        assert_eq!(build_block(&[Light, Dark], 1), Some(BuildBlock::IntakePending { pending: 1 }), "an intake in flight blocks first");
    }

    fn slot(class: PickBackground) -> PickSlot {
        PickSlot { page_idx: 0, rect: PxRect { x: 0, y: 0, w: 60, h: 60 }, page_size: [100, 100], class, thumb: None }
    }

    #[test]
    fn diversion_is_wanted_only_while_picking_below_the_maximum() {
        assert!(!Session::Idle.wants_diversion());
        let below = Picking { picks: (0..PICKS_MAX - 1).map(|_| slot(Light)).collect(), ..Picking::default() };
        assert!(Session::Picking(below).wants_diversion());
        let full = Picking { picks: (0..PICKS_MAX).map(|_| slot(Dark)).collect(), ..Picking::default() };
        assert!(!Session::Picking(full).wants_diversion());
        let in_flight = Picking { picks: (0..PICKS_MAX - 1).map(|_| slot(Dark)).collect(), pending_intakes: 1, notice: None };
        assert!(!Session::Picking(in_flight).wants_diversion(), "an intake in flight counts");
        assert!(!Session::Failed { error: String::new(), resume: Some(Picking::default()) }.wants_diversion());
    }
}
