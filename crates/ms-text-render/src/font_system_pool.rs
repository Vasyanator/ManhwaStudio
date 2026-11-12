/*
File: crates/ms-text-render/src/font_system_pool.rs

Purpose:
Process-global checkout pool of reusable `cosmic_text::FontSystem` instances so
that renders do not rebuild the font database on every call.

Every pooled system is built by `font_base::new_render_font_system`, i.e. over the
bundled `fonts/ui` base with the deterministic `MsFallback` chain. The OS font
database is NOT loaded (see `font_base.rs` and
`dev-docs/unicode_base_font_plan.md`, decision 1).

Why a pool and not a thread_local:
Renders run on freshly spawned, short-lived worker threads (live-edit render,
created overlays, preview tiles). A `thread_local!` `FontSystem` would be
re-initialized (re-paying the database build) on every new thread and give
almost no benefit on the hot live-edit path. A process-global pool survives
across threads, so a `FontSystem` built once is leased by whichever thread
renders next.

Main responsibilities:
- own a bounded, mutex-guarded free list of `PooledFontSystem` items, PARTITIONED
  by `EllipsisLigatureMode`;
- lease a `FontSystem` + its per-system `FontFaceCache` for the duration of one
  render and return it afterward (`FontSystemPool::with_leased`), rerunning the render
  on another or a fresh system when admission refuses one of its fonts;
- bound growth by dropping systems whose face cache (distinct contents OR resident
  caller-font bytes) or the pool itself has grown past fixed limits (resets
  cosmic-text shaping/db growth on a long-lived `FontSystem`);
- expose `prewarm_font_system_pool` so the application can pay the first scan on
  a background thread before the first user render.

Key structures:
- `FontFaceCache`: per-`FontSystem` map of already-loaded font content (keyed by
  content id, with the resident byte length each content registered), plus the pristine default-family names captured at system creation,
  the face ids the system already held before this cache loaded anything (its
  bundled base) and a determinism taint flag.
- `PooledFontSystem`: a `FontSystem` bundled with its `FontFaceCache`.
- `FontSystemPool`: the free list plus the lease protocol (admission retries);
  one process-global instance, and private instances in tests.
- `FaceMatchKey`: what `Family::Name` matching sees of one face (match names,
  weight, style, stretch); the unit of the admission rule.

Determinism guards (renderer requires byte-identical output for identical params
even on a reused pooled system):
- Pristine default families: a fresh render system seeds fontdb generic families
  (sans-serif/serif/monospace/cursive/fantasy) with the FIRST core face of the
  bundled base (`font_base::build_base_database`). `FontFaceCache::for_system`
  captures those names once so a render whose selected face has NO family name can
  RESTORE them instead of inheriting a prior render's family (see
  `font_registry::apply_default_families`).
- Per-render admission (RENDER ADMISSION): font matching is by family name, so a
  caller face an EARLIER render left in a reused system changes this render
  whenever it shares a matching name with a face this render loads — cosmic-text
  may draw that older face instead (equal `(family, weight, style, stretch)`), and
  the real/faux bold-italic guards see its siblings (`pipeline/faux.rs`). Every
  lease therefore opens a render scope (`FontFaceCache::begin_render`) and the
  loader asks `admit_for_render` / `admit_resident_for_render` BEFORE a content
  becomes visible to the render: a content is refused when a resident CALLER
  content that is neither loaded by this render nor in its plan shares one of its
  match names (`FaceMatchKey`), or — on a system holding fonts from earlier
  renders — when another caller content declares the very same face. Before the
  lease the render hands the pool its font PLAN (`RenderFontPlan`: selected font +
  every inline font its text requests, keys looked up in parked caches or read on
  a scratch parse), and `FontSystemPool::with_leased` leases the warmest system
  that admits the whole plan (`FontFaceCache::admits_plan`), else a fresh one — so
  a planned render never aborts. A resident PLANNED content is the render's own:
  the render loads its whole plan right after the lease starts, before its first
  font-dependent decision (real/faux choice, wrap, shaping), so every decision
  sees the same caller faces whether the system is warm or fresh. A layer whose
  selected font and inline `<font=…>` share a family therefore keeps reusing its
  warm system. Should a load still be refused (a font the plan missed — a SAFETY
  NET only: the plan is exactly what the render loads, so this is not expected),
  the render stops before anything is shaped with it; the refused content never
  enters the system (a new content is checked on a scratch parse first), though
  fonts admitted earlier in that run stay registered (a legal pool state), and the
  lease reruns the render on a parked system that admits the refused content
  alone, then on a FRESH system, which admits everything by construction.
  Every `Family::Name` lookup and real/faux guard of a render therefore sees
  exactly the caller faces a fresh system would hold at that point. NOT
  covered: cosmic-text's last fallback pass tries every face of the database
  (`font/fallback/mod.rs`, the final `font_match_keys` loop), so a caller font of
  an UNRELATED family that an earlier render left can still serve a character no
  bundled font has. Caches built outside a lease (`FontFaceCache::new` /
  `for_system`) have no scope and are never refused.
- Taint-and-drop: when two DIFFERENT contents (different content id) declaring the
  same `(family, weight, style, stretch)` are both loaded by ONE render (on a
  fresh or history-free system, the only place admission lets them meet), the
  render is what a fresh system would draw, but the system now holds an ambiguous
  family. The loader marks the cache `tainted` and `return_to_pool` DROPS it.
- ELLIPSIS-PATCH PARTITION: `TextRenderParams.force_remove_ellipsis_glyph` makes
  the loader register a PATCHED copy of the caller's font (see
  `font_ligature_patch.rs`), and the flag is per render — so one process renders
  the same font both ways. `FontFaceCache` is keyed by content id ALONE, so a
  single system could serve only one of the two variants, and widening the key to
  `(content id, mode)` would instead put two faces with the same
  `(family, weight, style, stretch)` into one database — the very collision
  `collides_with_other_file` taints and drops the system for. The pool is
  therefore split by mode: a `FontSystem` is created in one mode, only ever loads
  faces of that mode, and is only ever leased to a render of that mode. The cache
  carries the mode (`FontFaceCache::ellipsis_mode`) so the loader reads it off the
  system it is loading into instead of taking it as an argument, which makes the
  wrong combination unrepresentable. Growth: the modes SHARE the
  `MAX_POOLED_SYSTEMS` ceiling (the feature must not double resident font
  memory), with `MAX_POOLED_SYSTEMS_PER_MODE` reserving room for the other mode.
- Displacement-and-drop: when the caller's font declares a family the BUNDLED base
  also declares, the loader removes the bundled faces from that system's database so
  the user's own file wins the match (`font_registry::displace_bundled_faces`). The
  system then no longer holds the base it was built on, so it is tainted for the same
  reason and dropped. `capture_preexisting_faces` is what tells the base apart from
  faces earlier renders added.

Growth bounds (memory):
- `MAX_CACHED_FILES` caps the NUMBER of distinct caller contents a system holds and
  `MAX_CACHED_FONT_BYTES` caps their resident BYTES. Both are needed: a parked system
  pins every caller buffer it ever registered (fontdb keeps the `Arc`), and callers
  that compile fonts (the typing tab's custom/hybrid faces: every «Apply» is a new
  content) supersede contents faster than any render reuses them. 64 Latin faces
  are ~20 MB, but 64 CJK faces (~20-50 MB each) are gigabytes, so the count limit
  alone does not bound memory. Only caller-registered buffers count (the bundled
  base the system was built on is shared by every system and never counted), each
  content id once, at the length of the buffer actually handed to fontdb (the
  patched copy in `EllipsisLigatureMode::Remove`).
- Over-budget eviction drops the WHOLE system, never individual faces: removing
  caller faces from a live database would make later `Family::Name` matching depend
  on what was loaded and removed before (see the taint rule above), whereas a
  dropped system is simply rebuilt from the base — the same path a tainted system
  already takes, so byte-identical output is preserved. Under both limits nothing
  changes.

Lease mechanics (detail of the pool contract in `MODULE_README.md`):
- Text preparation and font resolution run BEFORE the lease
  (`pipeline::render_text_pass_in`): the font plan (selected font + every inline
  `<font=…>` of the parsed text, resolved once and served to the inline registry) goes
  to `with_leased`, and the leased body loads all of it first. A load the plan missed
  is refused through the internal `RENDER_RESTART_ERROR` (the selected font's `?`, the
  one check after the inline fonts), and `with_leased` reruns the body (safety net).
  The leased body must therefore be repeatable, and it logs nothing before that check.
- A taint is logged once via `runtime_log::log_warn`; an over-budget drop via
  `runtime_log::log_info`. `MAX_CACHED_FONT_BYTES` is 256 MiB.
- Not pooled: the typing panel's throwaway metric-measurement `FontSystem` passes its
  own one-shot `FontFaceCache::new()` (no pristine defaults captured: single-use, so no
  restore is needed).

Notes:
`FontSystem` is `Send` but not `Sync`; ownership is moved in/out of the pool
under a `Mutex`, so nothing is shared while leased. `FontSystemPool::with_leased`
uses no Drop guard (a guard would need `Option` + `unwrap`); a panic inside the
closure leaks that one system, which the pool simply recreates, and the renderer
must not panic anyway.
*/

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use cosmic_text::{FontSystem, fontdb};

use super::font_base;
use super::font_ligature_patch::EllipsisLigatureMode;
use super::font_provider::FontContent;
use super::font_registry::RegisteredFontFace;

/// Maximum number of distinct CALLER font contents a pooled `FontSystem` may
/// accumulate before it is dropped instead of returned. Keeps a long-lived
/// `FontSystem` from growing without bound as many different fonts are rendered.
///
/// Re-verified after the move to the bundled font base (`font_base.rs`), and kept
/// at 64: the counter measures only fonts registered through `FontFaceCache`, i.e.
/// caller-supplied `Arc<Vec<u8>>` buffers that are FULLY RESIDENT for the life of
/// the system — that is the memory this bound exists to cap, and the bundled base
/// does not contribute to it. The base changed the OTHER two costs in the safe
/// direction: per-system face metadata dropped from the OS database (thousands of
/// faces) to ~50, and the bundled `ext` bytes are file MAPPINGS
/// (`fontdb::Source::File`) whose pages the kernel shares between every pooled
/// system, so they do not scale with the pool size the way resident buffers do.
const MAX_CACHED_FILES: usize = 64;

/// Maximum resident bytes of CALLER font contents a pooled `FontSystem` may hold
/// before it is dropped instead of returned (256 MiB).
///
/// Complements `MAX_CACHED_FILES`, which bounds the count but not the size: a CJK
/// font or a CJK custom/hybrid face is ~20-50 MB, so 64 of them would pin gigabytes
/// in ONE parked system, and superseded custom faces are never rendered again yet
/// stay pinned until the system goes. 256 MiB keeps a realistic working set warm —
/// a handful of CJK faces (one page rarely mixes more than 3-5 fonts) or every
/// Latin font a project uses, for which the count limit binds first — while capping
/// the pinned garbage per system. Worst case across the pool is
/// `MAX_POOLED_SYSTEMS` times this (faces shared by several systems are one `Arc`
/// and are not duplicated), plus at most one face per system of overshoot, because
/// the check runs when a lease is returned. Counted per system by
/// `FontFaceCache::cached_font_bytes`; the bundled base is excluded (shared, mapped,
/// not caller data).
const MAX_CACHED_FONT_BYTES: usize = 256 * 1024 * 1024;

/// Maximum number of `FontSystem` instances kept warm in the free list, across
/// ALL ellipsis-patch modes. Extra systems returned beyond this are dropped.
const MAX_POOLED_SYSTEMS: usize = 12;

/// Maximum number of warm systems ONE `EllipsisLigatureMode` may occupy.
///
/// The pool is partitioned by mode (see the file header), and the total ceiling
/// above is deliberately NOT doubled: patched and unpatched systems compete for
/// the same 12 slots, so enabling the feature cannot double the renderer's
/// resident font memory. This per-mode cap only stops one mode from taking every
/// slot, which on a project that mixes both settings would leave the other mode
/// rebuilding a `FontSystem` on every render. With 8 of 12, whichever mode runs
/// first keeps at most 8 and the other still finds 4 warm systems — more than the
/// number of renders the app runs concurrently.
const MAX_POOLED_SYSTEMS_PER_MODE: usize = 8;

/// Snapshot of a `FontSystem`'s generic default-family names, captured once at
/// system creation so a later render can restore the pristine matching state.
///
/// Each field is `Some(name)` when the fresh db had a non-empty name for that
/// generic, and `None` otherwise (e.g. an empty-db throwaway system). Restoring
/// only touches the `Some` entries, so an unset generic is never clobbered.
#[derive(Debug, Default, Clone)]
struct PristineDefaultFamilies {
    sans_serif: Option<String>,
    serif: Option<String>,
    monospace: Option<String>,
    cursive: Option<String>,
    fantasy: Option<String>,
}

impl PristineDefaultFamilies {
    /// Reads the current generic default-family names from `db`. Intended to be
    /// called on a freshly created `FontSystem` before any render mutates the
    /// defaults, so the captured names are the pristine ones.
    #[must_use]
    fn capture(db: &fontdb::Database) -> Self {
        // `family_name` returns the concrete name a generic resolves to; empty
        // means unset (empty-db throwaway systems), stored as `None`.
        fn name(db: &fontdb::Database, family: fontdb::Family) -> Option<String> {
            let resolved = db.family_name(&family);
            if resolved.is_empty() {
                None
            } else {
                Some(resolved.to_string())
            }
        }
        Self {
            sans_serif: name(db, fontdb::Family::SansSerif),
            serif: name(db, fontdb::Family::Serif),
            monospace: name(db, fontdb::Family::Monospace),
            cursive: name(db, fontdb::Family::Cursive),
            fantasy: name(db, fontdb::Family::Fantasy),
        }
    }

    /// Restores each captured generic default family into `db`. Only `Some`
    /// entries are written, so generics that were unset at capture time keep
    /// whatever value they currently hold.
    fn restore_into(&self, db: &mut fontdb::Database) {
        if let Some(name) = self.sans_serif.as_ref() {
            db.set_sans_serif_family(name.clone());
        }
        if let Some(name) = self.serif.as_ref() {
            db.set_serif_family(name.clone());
        }
        if let Some(name) = self.monospace.as_ref() {
            db.set_monospace_family(name.clone());
        }
        if let Some(name) = self.cursive.as_ref() {
            db.set_cursive_family(name.clone());
        }
        if let Some(name) = self.fantasy.as_ref() {
            db.set_fantasy_family(name.clone());
        }
    }
}

/// Cache of font contents already loaded into ONE `FontSystem`'s fontdb, keyed
/// by content id. Prevents re-adding duplicate faces when the `FontSystem` is
/// reused across renders (the source of unbounded fontdb growth before pooling).
///
/// Also carries two per-system determinism guards: the pristine default-family
/// names captured at creation (`pristine`, restored on a no-family render) and a
/// `tainted` flag set when two distinct contents collide on one family name (a
/// tainted system is dropped rather than reused). See the file header.
///
/// Travels with its owning `FontSystem` inside `PooledFontSystem`, so its
/// entries always reflect exactly what that system's db has loaded.
#[derive(Debug, Default)]
pub struct FontFaceCache {
    /// Font contents already loaded, keyed by content id, with the fontdb IDs
    /// they produced and the caller bytes they keep resident.
    files: HashMap<u64, LoadedContent>,
    /// Resolved face metadata per `(content_id, face_index)` so a reused system
    /// does not re-read face records from the db.
    meta: HashMap<(u64, usize), RegisteredFontFace>,
    /// Generic default-family names captured at system creation. Empty for
    /// caches built with `new()` (throwaway systems); populated by `for_system`.
    pristine: PristineDefaultFamilies,
    /// Face ids the owning `FontSystem` already held before this cache loaded
    /// anything into it, i.e. the bundled base of that system. `None` until the
    /// first load captures it.
    preexisting: Option<HashSet<fontdb::ID>>,
    /// Set when a family-name collision between two distinct files is detected.
    /// A tainted system is dropped by `return_to_pool`, never reused.
    tainted: bool,
    /// Whether faces loaded through this cache have their ellipsis-producing
    /// ligatures removed. Fixed for the life of the owning `FontSystem`; see the
    /// ELLIPSIS-PATCH PARTITION contract in the file header.
    ellipsis_mode: EllipsisLigatureMode,
    /// Admission state of the render currently leasing the owning system; `None`
    /// outside a lease (and always for caches built by `new` / `for_system` that
    /// are never leased), which disables admission. See RENDER ADMISSION.
    render: Option<RenderScope>,
}

/// What `Family::Name` matching can see of one registered face: every name it can
/// be matched by, and the weight / style / stretch that rank it inside a family.
///
/// The match names are all of the face's family names (every language), or its
/// PostScript name when it declares none — the same fallback
/// `font_registry::resolve_registered_face` puts into a render's attrs, so a
/// nameless selected face is matched by exactly the name recorded here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FaceMatchKey {
    /// Sorted, deduplicated match names.
    names: Vec<String>,
    weight: fontdb::Weight,
    style: fontdb::Style,
    stretch: fontdb::Stretch,
}

impl FaceMatchKey {
    /// The match key of `face`.
    #[must_use]
    pub(crate) fn of_face(face: &fontdb::FaceInfo) -> Self {
        let mut names: Vec<String> = face.families.iter().map(|(name, _)| name.clone()).collect();
        if names.is_empty() && !face.post_script_name.is_empty() {
            names.push(face.post_script_name.clone());
        }
        names.sort();
        names.dedup();
        Self {
            names,
            weight: face.weight,
            style: face.style,
            stretch: face.stretch,
        }
    }

    /// The match keys of the faces `ids` names in `db`; ids `db` does not hold are
    /// skipped (they cannot be matched either).
    #[must_use]
    pub(crate) fn of_ids(db: &fontdb::Database, ids: &[fontdb::ID]) -> Vec<Self> {
        ids.iter().filter_map(|id| db.face(*id)).map(Self::of_face).collect()
    }

    /// Whether the two faces can be reached by one `Family::Name`.
    #[must_use]
    fn shares_name_with(&self, other: &Self) -> bool {
        self.names.iter().any(|name| other.names.contains(name))
    }

    /// Whether the two faces are the SAME match candidate: one name reaches both
    /// and nothing ranks them apart, so only database order decides between them.
    #[must_use]
    fn is_same_face_as(&self, other: &Self) -> bool {
        self.weight == other.weight
            && self.style == other.style
            && self.stretch == other.stretch
            && self.shares_name_with(other)
    }
}

/// Whether any face of `a` shares a match name with any face of `b`.
#[must_use]
fn contents_share_a_name(a: &[FaceMatchKey], b: &[FaceMatchKey]) -> bool {
    a.iter().any(|face| b.iter().any(|other| face.shares_name_with(other)))
}

/// Whether a face of `a` is the same match candidate as a face of `b`.
#[must_use]
fn contents_share_a_face(a: &[FaceMatchKey], b: &[FaceMatchKey]) -> bool {
    a.iter().any(|face| b.iter().any(|other| face.is_same_face_as(other)))
}

/// Why admission refused a content (see RENDER ADMISSION in the file header).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RenderRejectionReason {
    /// A resident caller content this render has not loaded (yet) shares a match
    /// name with it: a fresh system would not hold that content at this point.
    NameSharedWithForeignFont,
    /// Another caller content declares the very same face, on a system that also
    /// holds fonts of earlier renders: database order, which differs from a fresh
    /// system's, would decide between the two.
    SameFaceOnReusedSystem,
}

/// The content admission refused, recorded so the lease can pick a system that
/// admits it.
#[derive(Debug, Clone)]
pub(crate) struct RenderRejection {
    content_id: u64,
    faces: Vec<FaceMatchKey>,
    reason: RenderRejectionReason,
}

/// Admission state of one render on one leased system.
#[derive(Debug, Default)]
struct RenderScope {
    /// Content ids this render admitted, in load order.
    loaded: Vec<u64>,
    /// Content ids of the render's font plan. The render loads every planned font
    /// before its first font-dependent decision, so a resident planned content is
    /// one of its own fonts however early it becomes visible.
    planned: Vec<u64>,
    /// The system held no caller content when the render began, so everything it
    /// holds was loaded by this render — exactly what a fresh system would hold.
    history_free: bool,
    /// Set by the first refusal; every later admission of this render fails too.
    rejection: Option<RenderRejection>,
}

/// One admission verdict (`FontFaceCache::admission_conflict`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Admission {
    /// No render scope: the cache is not leased, admission does not apply.
    NoScope,
    /// The render admitted this content earlier.
    AlreadyAdmitted,
    /// Admitted now.
    Admitted,
    /// Refused (or a previous refusal of this render stands).
    Refused(RenderRejectionReason),
}

/// The error text `font_registry::load_font_content` returns for a content
/// admission refused. Internal only: the render that receives it is discarded and
/// rerun by `FontSystemPool::with_leased`, so it never reaches a caller.
pub(crate) const RENDER_RESTART_ERROR: &str =
    "render font set needs another FontSystem; the render restarts on a system that admits it";

/// One content registered through a `FontFaceCache`: the faces it produced in the
/// owning system's database and the bytes that registration keeps resident.
#[derive(Debug)]
struct LoadedContent {
    /// fontdb IDs produced by (or, for bundled bytes, adopted for) this content.
    ids: Vec<fontdb::ID>,
    /// Length of the CALLER buffer handed to fontdb for this content; 0 exactly
    /// when the content was adopted from the bundled base (nothing new was
    /// registered — a caller buffer fontdb parsed is never empty).
    resident_bytes: usize,
    /// Match keys of `ids`, read by render admission.
    faces: Vec<FaceMatchKey>,
}

impl LoadedContent {
    /// Whether this content was registered from a caller buffer (as opposed to
    /// adopted from the bundled base every system starts with).
    #[must_use]
    fn is_caller(&self) -> bool {
        self.resident_bytes > 0
    }
}

impl FontFaceCache {
    /// Creates an empty cache with NO pristine defaults captured. Used by
    /// one-shot throwaway `FontSystem`s (e.g. metric measurement) that route
    /// through the cache-aware loader but are never pooled, so leaving the
    /// pristine defaults empty (no restore) does not affect determinism.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a cache that captures `font_system`'s pristine default-family
    /// names. Call on a freshly built pooled `FontSystem` so a later no-family
    /// render can restore the matching state a fresh system would have used.
    #[must_use]
    pub fn for_system(font_system: &FontSystem) -> Self {
        Self {
            pristine: PristineDefaultFamilies::capture(font_system.db()),
            ..Self::default()
        }
    }

    /// Returns this cache with `mode` fixed as its ellipsis-patch mode.
    ///
    /// Consuming builder on purpose: the mode must be decided when the owning
    /// `FontSystem` is created and never change afterwards, because the faces
    /// already registered in that system were loaded under it.
    #[must_use]
    pub(crate) fn with_ellipsis_mode(mut self, mode: EllipsisLigatureMode) -> Self {
        self.ellipsis_mode = mode;
        self
    }

    /// The ellipsis-patch mode every load through this cache must use.
    #[must_use]
    pub(crate) fn ellipsis_mode(&self) -> EllipsisLigatureMode {
        self.ellipsis_mode
    }

    /// Restores the captured pristine default families into `font_system`'s db.
    /// No-op for the generics that were unset at capture time. Used on a render
    /// whose selected face has no family name, so matching falls back to the
    /// fresh-system defaults instead of a prior render's family.
    pub(crate) fn restore_pristine_defaults(&self, font_system: &mut FontSystem) {
        self.pristine.restore_into(font_system.db_mut());
    }

    /// Records, ONCE, which faces the owning system holds before this cache loads
    /// anything into it — the bundled base that system was built on.
    ///
    /// Must be called before the first `load_font_source`, i.e. at the top of
    /// `font_registry::load_font_content`; afterwards it is a no-op. The set is what
    /// tells a BUNDLED face (which a caller font of the same family must displace)
    /// from a face an earlier render of this same system registered (which it must
    /// not: both files may be needed together as inline fonts, so that case is
    /// handled by taint alone).
    ///
    /// Captured per system rather than read off the process-wide base, because
    /// fontdb ids are database-local: the same id means different faces in the
    /// pooled systems and in the typing panel's throwaway metric system.
    pub(crate) fn capture_preexisting_faces(&mut self, font_system: &FontSystem) {
        if self.preexisting.is_none() {
            self.preexisting = Some(font_system.db().faces().map(|face| face.id).collect());
        }
    }

    /// Whether `id` is one of the faces captured by `capture_preexisting_faces`.
    /// Always `false` before the first capture, so nothing can be removed by mistake.
    #[must_use]
    pub(crate) fn is_preexisting_face(&self, id: fontdb::ID) -> bool {
        self.preexisting
            .as_ref()
            .is_some_and(|ids| ids.contains(&id))
    }

    /// Whether a family-name collision between two distinct files has tainted
    /// this system's matching. A tainted system must not be returned to the pool.
    #[must_use]
    pub(crate) fn is_tainted(&self) -> bool {
        self.tainted
    }

    /// Marks this cache/system tainted after a family-name collision so
    /// `return_to_pool` drops it instead of reusing it.
    pub(crate) fn mark_tainted(&mut self) {
        self.tainted = true;
    }

    /// Reports whether a DIFFERENT already-loaded content declares the same
    /// `(family, weight, style, stretch)` as `new_face`, which would make
    /// `Family::Name` matching history-dependent on a reused system.
    ///
    /// Returns `false` when `new_face` has no family name: a nameless face is
    /// never selected by `Family::Name`, so it cannot collide. Compares against
    /// stored metadata only (every loaded content has at least one meta entry).
    #[must_use]
    pub(crate) fn collides_with_other_file(
        &self,
        new_key: u64,
        new_face: &RegisteredFontFace,
    ) -> bool {
        let Some(new_family) = new_face.family_name.as_deref() else {
            return false;
        };
        self.meta
            .iter()
            .any(|((existing_key, _), existing_face)| {
                *existing_key != new_key
                    && existing_face.family_name.as_deref() == Some(new_family)
                    && existing_face.weight == new_face.weight
                    && existing_face.style == new_face.style
                    && existing_face.stretch == new_face.stretch
            })
    }

    /// Number of distinct font contents loaded through this cache. Used to bound
    /// pooled-system growth and in tests to assert dedup.
    #[must_use]
    pub(crate) fn distinct_file_count(&self) -> usize {
        self.files.len()
    }

    /// Resident bytes of every caller content loaded through this cache, each
    /// content id counted once (re-storing an id replaces its entry). Used to
    /// bound pooled-system memory against `MAX_CACHED_FONT_BYTES`; saturates
    /// instead of overflowing.
    #[must_use]
    pub(crate) fn cached_font_bytes(&self) -> usize {
        self.files
            .values()
            .fold(0_usize, |total, loaded| total.saturating_add(loaded.resident_bytes))
    }

    /// Returns the fontdb IDs previously loaded for `content_id`, if any.
    #[must_use]
    pub(crate) fn loaded_ids(&self, content_id: u64) -> Option<&[fontdb::ID]> {
        self.files.get(&content_id).map(|loaded| loaded.ids.as_slice())
    }

    /// Records the fontdb IDs produced by loading `content_id`'s bytes.
    ///
    /// `resident_bytes` is the length of the CALLER buffer registered into the
    /// owning system's database for this content (the buffer actually handed to
    /// fontdb), or 0 when the faces were adopted from the bundled base. It feeds
    /// the `MAX_CACHED_FONT_BYTES` budget. `faces` are the match keys of `ids`
    /// (`FaceMatchKey::of_ids`), read by render admission.
    pub(crate) fn store_loaded(
        &mut self,
        content_id: u64,
        ids: Vec<fontdb::ID>,
        resident_bytes: usize,
        faces: Vec<FaceMatchKey>,
    ) {
        self.files.insert(content_id, LoadedContent { ids, resident_bytes, faces });
    }

    /// Opens the admission scope of one render on the owning (leased) system.
    ///
    /// Records whether the system holds any caller content yet: without one,
    /// everything the render loads is exactly what a fresh system would hold. The
    /// `plan`'s contents count as the render's own (see `RenderScope::planned`).
    fn begin_render(&mut self, plan: &RenderFontPlan) {
        self.render = Some(RenderScope {
            loaded: Vec::new(),
            planned: plan.fonts.iter().map(|(content_id, _)| *content_id).collect(),
            history_free: !self.files.values().any(LoadedContent::is_caller),
            rejection: None,
        });
    }

    /// Closes the render scope and returns the refusal it recorded, if any.
    fn end_render(&mut self) -> Option<RenderRejection> {
        self.render.take().and_then(|scope| scope.rejection)
    }

    /// Whether a content this system has NOT registered yet must be checked on a
    /// scratch parse before it is registered: only inside a render scope, and only
    /// when the system already held caller fonts at the start of that render (on a
    /// history-free system every content is admitted, see `admission_conflict`).
    #[must_use]
    pub(crate) fn render_preflight_required(&self) -> bool {
        self.render.as_ref().is_some_and(|scope| !scope.history_free)
    }

    /// Whether admission refused a content during the current render. The render
    /// must then stop: its result is discarded and rerun on another system.
    #[must_use]
    pub(crate) fn render_rejected(&self) -> bool {
        self.render.as_ref().is_some_and(|scope| scope.rejection.is_some())
    }

    /// Admits `content_id`, whose faces have the match keys `faces`, to the
    /// current render, or records the refusal and returns `false`.
    ///
    /// Always `true` outside a render scope. A content the render already admitted
    /// is admitted again without a check; after a refusal nothing is admitted.
    /// Call it BEFORE the content's faces reach the render (before registering a
    /// new content, before reusing a resident one).
    #[must_use]
    pub(crate) fn admit_for_render(&mut self, content_id: u64, faces: &[FaceMatchKey]) -> bool {
        let verdict = self.admission_conflict(content_id, faces);
        self.record_admission(content_id, verdict, || faces.to_vec())
    }

    /// [`Self::admit_for_render`] for a content this cache already holds, with
    /// the match keys recorded at its load (no allocation on the admitted path).
    #[must_use]
    pub(crate) fn admit_resident_for_render(&mut self, content_id: u64) -> bool {
        let empty: &[FaceMatchKey] = &[];
        let faces = self
            .files
            .get(&content_id)
            .map_or(empty, |loaded| loaded.faces.as_slice());
        let verdict = self.admission_conflict(content_id, faces);
        // Only a NEW refusal records the keys; `Vec::new` does not allocate.
        let faces_on_refusal = if matches!(verdict, Admission::Refused(_)) {
            self.files
                .get(&content_id)
                .map_or_else(Vec::new, |loaded| loaded.faces.clone())
        } else {
            Vec::new()
        };
        self.record_admission(content_id, verdict, || faces_on_refusal)
    }

    /// The admission rule (RENDER ADMISSION in the file header), read-only.
    #[must_use]
    fn admission_conflict(&self, content_id: u64, faces: &[FaceMatchKey]) -> Admission {
        let Some(scope) = self.render.as_ref() else {
            return Admission::NoScope;
        };
        if let Some(rejection) = scope.rejection.as_ref() {
            return Admission::Refused(rejection.reason);
        }
        if scope.loaded.contains(&content_id) {
            return Admission::AlreadyAdmitted;
        }
        let conflict = self
            .files
            .iter()
            .filter(|(id, loaded)| **id != content_id && loaded.is_caller())
            .find_map(|(id, loaded)| {
                let own = scope.loaded.contains(id) || scope.planned.contains(id);
                if !own && contents_share_a_name(faces, &loaded.faces) {
                    Some(RenderRejectionReason::NameSharedWithForeignFont)
                } else if !scope.history_free && contents_share_a_face(faces, &loaded.faces) {
                    Some(RenderRejectionReason::SameFaceOnReusedSystem)
                } else {
                    None
                }
            });
        conflict.map_or(Admission::Admitted, Admission::Refused)
    }

    /// Applies an admission verdict to the render scope and reports whether the
    /// content may be used. `faces` is only called to record a NEW refusal.
    fn record_admission(
        &mut self,
        content_id: u64,
        verdict: Admission,
        faces: impl FnOnce() -> Vec<FaceMatchKey>,
    ) -> bool {
        let Some(scope) = self.render.as_mut() else {
            return true;
        };
        match verdict {
            Admission::NoScope | Admission::AlreadyAdmitted => true,
            Admission::Admitted => {
                scope.loaded.push(content_id);
                true
            }
            Admission::Refused(reason) => {
                if scope.rejection.is_none() {
                    scope.rejection = Some(RenderRejection {
                        content_id,
                        faces: faces(),
                        reason,
                    });
                }
                false
            }
        }
    }

    /// Match keys recorded for `content_id`, if this cache registered or adopted it.
    #[must_use]
    fn recorded_faces(&self, content_id: u64) -> Option<&[FaceMatchKey]> {
        self.files.get(&content_id).map(|loaded| loaded.faces.as_slice())
    }

    /// Whether a render loading `plan` on this system would have every one of
    /// those loads admitted — the up-front form of `admission_conflict`, so the
    /// lease can choose without an aborted run.
    ///
    /// Holds for every load order, because a resident planned content counts as
    /// the render's own (`RenderScope::planned`). A planned font is refused when a
    /// resident caller content OUTSIDE the plan shares a match name with it. On a
    /// system holding caller fonts (not history-free), a planned font that is the
    /// same face as any other resident caller content or any other planned font is
    /// refused too.
    #[must_use]
    fn admits_plan(&self, plan: &RenderFontPlan) -> bool {
        let history_free = !self.files.values().any(LoadedContent::is_caller);
        let planned = |id: u64| plan.fonts.iter().any(|(planned_id, _)| *planned_id == id);
        plan.fonts.iter().all(|(content_id, faces)| {
            let residents_ok = self
                .files
                .iter()
                .filter(|(id, loaded)| **id != *content_id && loaded.is_caller())
                .all(|(id, loaded)| {
                    let name_ok = planned(*id) || !contents_share_a_name(faces, &loaded.faces);
                    name_ok && (history_free || !contents_share_a_face(faces, &loaded.faces))
                });
            let planned_ok = history_free
                || plan
                    .fonts
                    .iter()
                    .filter(|(other_id, _)| other_id != content_id)
                    .all(|(_, other)| !contents_share_a_face(faces, other));
            residents_ok && planned_ok
        })
    }

    /// Whether a render whose FIRST font is `rejection`'s content would be admitted
    /// on this system: no other caller content here shares a match name with it.
    /// Used to pick the retry system; later fonts of that render are checked as
    /// usual.
    #[must_use]
    fn admits_alone(&self, rejection: &RenderRejection) -> bool {
        !self.files.iter().any(|(id, loaded)| {
            *id != rejection.content_id
                && loaded.is_caller()
                && contents_share_a_name(&rejection.faces, &loaded.faces)
        })
    }

    /// Returns cached face metadata for `(content_id, face_index)`, if resolved
    /// before.
    #[must_use]
    pub(crate) fn cached_meta(
        &self,
        content_id: u64,
        face_index: usize,
    ) -> Option<&RegisteredFontFace> {
        self.meta.get(&(content_id, face_index))
    }

    /// Stores resolved face metadata for `(content_id, face_index)`.
    pub(crate) fn store_meta(
        &mut self,
        content_id: u64,
        face_index: usize,
        face: RegisteredFontFace,
    ) {
        self.meta.insert((content_id, face_index), face);
    }
}

/// A `FontSystem` bundled with its dedup cache and a render counter (used only
/// for diagnostics/growth reasoning).
#[derive(Debug)]
struct PooledFontSystem {
    system: FontSystem,
    cache: FontFaceCache,
    render_count: u32,
}

impl PooledFontSystem {
    /// Builds a fresh pooled system for `mode` over the deterministic bundled font
    /// base (`font_base::new_render_font_system`), never over the OS font database.
    ///
    /// The first call in a process resolves the `fonts/ui` manifest and reads the
    /// resident tiers (blocking I/O — see `prewarm_font_system_pool`); later calls
    /// only clone the shared `fontdb::Database`, which copies `Arc`s and name
    /// strings but no font bytes (`fontdb-0.23.0/src/lib.rs:151-159`).
    ///
    /// `mode` is fixed for the life of the system: it decides how every face
    /// loaded into it is preprocessed, so it can never be changed on a system that
    /// already holds faces (see the ELLIPSIS-PATCH PARTITION contract).
    #[must_use]
    fn new(mode: EllipsisLigatureMode) -> Self {
        // Build the system first, then capture its pristine default families so a
        // no-family render can restore fresh-system matching regardless of pool
        // history (see file header, determinism guards).
        let system = font_base::new_render_font_system();
        let cache = FontFaceCache::for_system(&system).with_ellipsis_mode(mode);
        Self {
            system,
            cache,
            render_count: 0,
        }
    }
}

/// A free list of warm `FontSystem`s plus the lease protocol over it.
///
/// `FontSystem` is `Send`, so moving it in/out under a `Mutex` is sound; nothing
/// is shared while a system is leased. Production uses the one process-global
/// instance (`GLOBAL_POOL`, through `global`); tests build
/// private instances so a sequence of renders sees exactly the history it sets up
/// (the global pool is shared by every test of the binary).
#[derive(Debug)]
pub(crate) struct FontSystemPool {
    free: Mutex<Vec<PooledFontSystem>>,
    /// Runs discarded by render admission (test diagnostics only).
    #[cfg(test)]
    discarded_runs: std::sync::atomic::AtomicUsize,
}

/// The caller fonts one render will load, with their match keys, known BEFORE the
/// lease so the pool can pick a system on which none of them will be refused.
///
/// It lists the render's selected font and every inline font its text requests,
/// and the render loads ALL of them before its first font-dependent decision —
/// that is what lets admission treat a resident planned font as the render's own
/// (`RenderScope::planned`). A font whose keys could not be read is left out,
/// which only weakens the choice: the loader still checks every load, and a
/// refusal falls back to the rerun protocol.
#[derive(Debug, Default)]
pub(crate) struct RenderFontPlan {
    /// `(content id, match keys)` of every planned font, each content id once.
    fonts: Vec<(u64, Vec<FaceMatchKey>)>,
}

/// The process-global pool every production render leases from.
static GLOBAL_POOL: FontSystemPool = FontSystemPool::new();

/// Which system a lease attempt runs on (see `FontSystemPool::with_leased`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeaseAttempt {
    /// The warmest parked system of the mode that admits the render's plan.
    Warmest,
    /// A parked system that admits the font the previous attempt refused.
    Admitting,
    /// A freshly built system: admits every font set by construction.
    Fresh,
}

impl FontSystemPool {
    /// An empty pool; systems are built on demand.
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self {
            free: Mutex::new(Vec::new()),
            #[cfg(test)]
            discarded_runs: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Number of render runs this pool discarded after an admission refusal.
    #[cfg(test)]
    pub(crate) fn discarded_runs(&self) -> usize {
        self.discarded_runs.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Number of systems parked in this pool (test diagnostics only): a render
    /// that reused a warm system leaves it unchanged, one that needed a fresh
    /// system parks one more.
    #[cfg(test)]
    pub(crate) fn parked_systems(&self) -> usize {
        self.lock_free().len()
    }

    /// Builds the [`RenderFontPlan`] of a render loading `contents` (its selected
    /// font and every inline font, in any order).
    ///
    /// Match keys come from any parked system that already registered the content
    /// (a lookup under the pool lock, the common case on repeated renders);
    /// otherwise the bytes are parsed once into a scratch fontdb database, outside
    /// the lock. Contents fontdb cannot parse are left out (their load fails later
    /// with the loader's own error).
    #[must_use]
    pub(crate) fn plan_render_fonts(&self, contents: &[&FontContent]) -> RenderFontPlan {
        let mut fonts: Vec<(u64, Vec<FaceMatchKey>)> = Vec::with_capacity(contents.len());
        let mut unknown: Vec<&FontContent> = Vec::new();
        {
            let guard = self.lock_free();
            for content in contents {
                if fonts.iter().any(|(id, _)| *id == content.content_id)
                    || unknown.iter().any(|other| other.content_id == content.content_id)
                {
                    continue;
                }
                let known = guard
                    .iter()
                    .find_map(|pooled| pooled.cache.recorded_faces(content.content_id));
                match known {
                    Some(faces) => fonts.push((content.content_id, faces.to_vec())),
                    None => unknown.push(content),
                }
            }
        }
        for content in unknown {
            let mut scratch = fontdb::Database::new();
            let ids = scratch.load_font_source(fontdb::Source::Binary(content.data.clone()));
            if !ids.is_empty() {
                fonts.push((content.content_id, FaceMatchKey::of_ids(&scratch, &ids)));
            }
        }
        RenderFontPlan { fonts }
    }

    /// Locks the free list, recovering from a poisoned mutex (a panic in another
    /// lease) instead of propagating it: the `Vec` is never left structurally
    /// invalid, so the data behind the poison is safe to reuse.
    fn lock_free(&self) -> std::sync::MutexGuard<'_, Vec<PooledFontSystem>> {
        match self.free.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Leases a warm system OF `mode` from the pool, creating a new one when the
    /// pool holds none.
    ///
    /// A system of another mode is never handed out: its database already holds
    /// faces preprocessed for that other mode (see the ELLIPSIS-PATCH PARTITION
    /// contract in the file header). The scan is over at most `MAX_POOLED_SYSTEMS`
    /// entries.
    #[must_use]
    fn checkout(&self, mode: EllipsisLigatureMode) -> PooledFontSystem {
        self.checkout_where(mode, |_| true)
    }

    /// Leases the warmest parked system of `mode` that admits `rejection`'s
    /// content as a render's first font (`FontFaceCache::admits_alone`), or a
    /// fresh one when none does.
    #[must_use]
    fn checkout_admitting(
        &self,
        mode: EllipsisLigatureMode,
        rejection: &RenderRejection,
    ) -> PooledFontSystem {
        self.checkout_where(mode, |cache| cache.admits_alone(rejection))
    }

    /// The warmest (most recently parked) system of `mode` whose cache satisfies
    /// `accept`, removed from the free list; a fresh system when none does.
    #[must_use]
    fn checkout_where(
        &self,
        mode: EllipsisLigatureMode,
        accept: impl Fn(&FontFaceCache) -> bool,
    ) -> PooledFontSystem {
        let mut guard = self.lock_free();
        let found = guard
            .iter()
            .rposition(|pooled| pooled.cache.ellipsis_mode() == mode && accept(&pooled.cache))
            .map(|index| guard.remove(index));
        drop(guard);
        found.unwrap_or_else(|| PooledFontSystem::new(mode))
    }

    /// Returns a leased system to the pool, or drops it to bound growth or
    /// preserve determinism.
    ///
    /// Drops (does not requeue) the system when its matching has been tainted
    /// (`should_requeue`), when its face cache has grown past `MAX_CACHED_FILES`
    /// or `MAX_CACHED_FONT_BYTES`, when the pool already holds
    /// `MAX_POOLED_SYSTEMS`, or when this system's ellipsis mode already occupies
    /// `MAX_POOLED_SYSTEMS_PER_MODE` slots. Dropping also resets cosmic-text
    /// shaping/db growth accumulated on a long-lived system. A system whose render
    /// admission refused a font is NOT dropped for it: the refusal happened before
    /// that font touched the database.
    fn return_to_pool(&self, pooled: PooledFontSystem) {
        if !should_requeue(&pooled.cache) {
            // Only the byte budget is logged: it is the memory-relevant drop worth
            // diagnosing, while taint already logged its cause at load time.
            let cached_bytes = pooled.cache.cached_font_bytes();
            if !pooled.cache.is_tainted() && cached_bytes > MAX_CACHED_FONT_BYTES {
                ms_log::runtime_log::log_info(format!(
                    "render FontSystem dropped for the font byte budget: {cached_bytes} bytes of caller \
                     fonts cached ({} contents, budget {MAX_CACHED_FONT_BYTES} bytes, {} renders, mode {:?}); \
                     the pool rebuilds a fresh system on demand",
                    pooled.cache.distinct_file_count(),
                    pooled.render_count,
                    pooled.cache.ellipsis_mode(),
                ));
            }
            return;
        }
        let mode = pooled.cache.ellipsis_mode();
        let mut guard = self.lock_free();
        let same_mode = guard
            .iter()
            .filter(|parked| parked.cache.ellipsis_mode() == mode)
            .count();
        if guard.len() < MAX_POOLED_SYSTEMS && same_mode < MAX_POOLED_SYSTEMS_PER_MODE {
            guard.push(pooled);
        }
        // Otherwise drop: the pool, or this mode's share of it, is already full.
    }

    /// Runs `f` with a leased `FontSystem` of `mode` and its `FontFaceCache`,
    /// returning the system to this pool afterward.
    ///
    /// `mode` selects the pool PARTITION: the leased system has only ever loaded
    /// faces preprocessed for that mode, and its cache reports the mode back to
    /// `font_registry::load_font_content`, which is how the per-render
    /// `force_remove_ellipsis_glyph` decision reaches the loader without widening
    /// the content-id cache key. See the ELLIPSIS-PATCH PARTITION contract.
    ///
    /// RENDER ADMISSION: the first run goes to the warmest parked system that
    /// admits the whole `plan` (`FontFaceCache::admits_plan`), or to a fresh system
    /// when none does, so a render whose fonts are all in its plan is never
    /// refused. Each call of `f` runs inside a render scope; should the loader
    /// still refuse one of `f`'s fonts (`FontFaceCache::render_rejected`, a font
    /// the plan missed), `f`'s result is DISCARDED and `f` runs again — first on a
    /// parked system that admits the refused font, then on a fresh system, which
    /// admits every font set (it holds nothing from an earlier render). `f` must
    /// therefore be repeatable and stop as soon as a load is refused; at most three
    /// calls happen.
    ///
    /// `f`'s accepted result is returned as-is (including `Err`), and every system
    /// is returned to the pool on every non-panicking path. A panic inside `f`
    /// leaks that one system (the pool simply recreates it); the renderer must not
    /// panic.
    pub(crate) fn with_leased<R>(
        &self,
        mode: EllipsisLigatureMode,
        plan: &RenderFontPlan,
        mut f: impl FnMut(&mut FontSystem, &mut FontFaceCache) -> R,
    ) -> R {
        let mut attempt = LeaseAttempt::Warmest;
        let mut pooled = self.checkout_where(mode, |cache| cache.admits_plan(plan));
        loop {
            pooled.cache.begin_render(plan);
            let result = f(&mut pooled.system, &mut pooled.cache);
            let rejection = pooled.cache.end_render();
            pooled.render_count = pooled.render_count.saturating_add(1);
            self.return_to_pool(pooled);
            let Some(rejection) = rejection else {
                return result;
            };
            #[cfg(test)]
            self.discarded_runs.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            ms_log::trace_log!(
                ms_log::trace::cat::RENDER,
                "font system lease attempt={attempt:?} refused content={:016x} reason={:?}; rerunning the render",
                rejection.content_id,
                rejection.reason
            );
            (attempt, pooled) = match attempt {
                LeaseAttempt::Warmest => {
                    (LeaseAttempt::Admitting, self.checkout_admitting(mode, &rejection))
                }
                LeaseAttempt::Admitting => (LeaseAttempt::Fresh, PooledFontSystem::new(mode)),
                LeaseAttempt::Fresh => {
                    // Unreachable by construction: a fresh system holds no caller
                    // font when the render begins, so `admission_conflict` finds no
                    // foreign content and the history-free rule admits same faces.
                    ms_log::runtime_log::log_error(format!(
                        "render font admission refused content {:016x} ({:?}) on a FRESH FontSystem; \
                         returning that render's result unchanged",
                        rejection.content_id, rejection.reason
                    ));
                    return result;
                }
            };
        }
    }
}

/// The process-global pool every production render leases from.
#[must_use]
pub(crate) fn global() -> &'static FontSystemPool {
    &GLOBAL_POOL
}

/// Leases a warm system of `mode` from the process-global pool (tests and
/// prewarm; renders lease through [`global`] and [`FontSystemPool::with_leased`]).
#[must_use]
fn checkout(mode: EllipsisLigatureMode) -> PooledFontSystem {
    GLOBAL_POOL.checkout(mode)
}

/// Returns a system to the process-global pool (see
/// [`FontSystemPool::return_to_pool`]).
fn return_to_pool(pooled: PooledFontSystem) {
    GLOBAL_POOL.return_to_pool(pooled);
}

/// Whether a returned system is healthy enough to requeue for reuse.
///
/// Returns `false` — meaning DROP the system — when its matching was tainted by a
/// same-face collision of two caller contents or by displacing bundled faces, or
/// when its face cache has grown past `MAX_CACHED_FILES` distinct contents or
/// `MAX_CACHED_FONT_BYTES` resident caller bytes. The `MAX_POOLED_SYSTEMS` cap is
/// enforced separately in `return_to_pool` because it depends on live pool state.
#[must_use]
fn should_requeue(cache: &FontFaceCache) -> bool {
    !cache.is_tainted()
        && cache.distinct_file_count() <= MAX_CACHED_FILES
        && cache.cached_font_bytes() <= MAX_CACHED_FONT_BYTES
}

/// Pre-builds one `FontSystem` and parks it in the pool so the first user render
/// does not pay the bundled-base build on the hot path.
///
/// That first build resolves the `fonts/ui` manifest and reads the resident tiers
/// (~19 MB of blocking I/O), which is exactly why this must run off the GUI thread.
/// Intended to be called once from a background thread at startup. Cheap to call
/// again (it just leases and returns a system).
///
/// Only the DEFAULT (`Keep`) partition is warmed. The expensive part — resolving
/// the manifest and reading the resident tiers into the process-wide base — is
/// shared by every partition, so a first render with
/// `force_remove_ellipsis_glyph` still only pays for cloning the already-built
/// database.
pub fn prewarm_font_system_pool() {
    let pooled = checkout(EllipsisLigatureMode::default());
    return_to_pool(pooled);
}

#[cfg(test)]
mod tests {
    use super::{
        EllipsisLigatureMode, FontFaceCache, FontSystemPool, MAX_CACHED_FONT_BYTES, RenderFontPlan,
        checkout, font_base, global, return_to_pool, should_requeue,
    };
    use crate::font_provider::{FontContent, font_content_id};
    use crate::font_registry::load_font_content;
    use std::path::PathBuf;
    use std::sync::Arc;

    /// Returns the path to a real font fixture so the test exercises actual
    /// fontdb loading, not a mock. Same fixture the pipeline tests use.
    fn test_font_path() -> PathBuf {
        crate::test_fixtures::caller_font_path()
    }

    /// Builds a `FontContent` over the fixture bytes with an EXPLICIT `content_id`
    /// so a test can model two distinct contents (e.g. two virtual fonts) that
    /// declare the same family. `content_id` is the cache key the loader dedups on.
    fn content_with_id(bytes: &Arc<Vec<u8>>, content_id: u64) -> FontContent {
        FontContent {
            name: "test-font".to_string(),
            original_name: "test-font".to_string(),
            data: Arc::clone(bytes) as crate::font_provider::FontBytes,
            face_index: 0,
            content_id,
            custom_kerning: None,
        }
    }

    /// Reads the fixture and builds the `FontContent` a `FontProvider` would hand the
    /// loader for it: the real bytes plus the content id derived from them.
    fn fixture_content(font_path: &std::path::Path) -> Option<FontContent> {
        let bytes = Arc::new(std::fs::read(font_path).ok()?);
        let content_id = font_content_id(bytes.as_slice());
        Some(content_with_id(&bytes, content_id))
    }

    #[test]
    fn loading_same_file_twice_does_not_grow_faces() {
        let font_path = test_font_path();
        if !font_path.exists() {
            // The dedup contract is only meaningful against a real font file.
            // Skip rather than fabricate a fake fontdb entry.
            eprintln!(
                "skipping loading_same_file_twice_does_not_grow_faces: font not found at {}",
                font_path.display()
            );
            return;
        }

        // Built like production (bundled base, no OS font scan) so the dedup count
        // is measured against the same database a real render sees.
        let mut system = font_base::new_render_font_system();
        let mut cache = FontFaceCache::new();

        // The SAME content resolved twice, exactly as two renders of one font do.
        let content = fixture_content(&font_path).expect("the fixture must be readable");
        let first = load_font_content(&mut system, &mut cache, &content, 0)
            .expect("first font load should succeed");
        let faces_after_first = system.db().len();
        assert_eq!(cache.distinct_file_count(), 1, "one distinct file cached");

        let second = load_font_content(&mut system, &mut cache, &content, 0)
            .expect("second font load should succeed");
        let faces_after_second = system.db().len();

        assert_eq!(
            faces_after_first, faces_after_second,
            "reloading the same file must not add duplicate faces"
        );
        assert_eq!(
            cache.distinct_file_count(),
            1,
            "the cache must still hold a single distinct file"
        );
        assert_eq!(
            first.family_name, second.family_name,
            "reused metadata must match the freshly resolved face"
        );
    }

    #[test]
    fn content_id_is_stable_for_same_bytes() {
        // The load-cache key must be a pure function of the bytes: identical bytes
        // share one id (dedup into a reused FontSystem once), different bytes get
        // different ids. This is the content-id analog of the old FileKey identity.
        let a = font_content_id(b"same font bytes");
        let b = font_content_id(b"same font bytes");
        let c = font_content_id(b"other font bytes");
        assert_eq!(a, b, "identical bytes must produce an equal content id");
        assert_ne!(a, c, "different bytes must produce different content ids");
    }

    #[test]
    fn leased_system_exposes_the_bundled_base_and_returns_to_pool() {
        // Lease a system, touch it, and confirm a subsequent checkout can reuse a
        // pooled system (the pool is non-empty after the lease returns).
        let face_count = global().with_leased(EllipsisLigatureMode::Keep, &RenderFontPlan::default(), |system, _cache| {
            // Touch the system so the closure genuinely uses the lease.
            system.db().len()
        });
        // The leased database must be EXACTLY the bundled `fonts/ui` stack — never
        // the operating system's fonts, which is what made renders machine
        // dependent (`dev-docs/unicode_base_font_plan.md`, decision 1). When no
        // stack is resolvable (a test binary's working directory is its package
        // root) the deterministic answer is an empty database, not a system scan.
        let expected = ms_fonts::stack().map_or(0, |stack| {
            stack.core().len() + stack.bold().len() + stack.ext().len()
        });
        assert_eq!(
            face_count, expected,
            "a leased FontSystem must expose the bundled base and nothing else"
        );
        // After the lease, at least one system should be parked. Check out and
        // return it to confirm reuse works without panicking.
        let pooled = checkout(EllipsisLigatureMode::Keep);
        return_to_pool(pooled);

        // The assert above is only a proof of the NEGATIVE (nothing scanned the OS),
        // because a test binary cannot resolve the manifest. Measure the POSITIVE
        // against the shipped bundle through the same constructor the pool uses,
        // with the manifest addressed from `CARGO_MANIFEST_DIR`.
        let Some(shipped) = font_base::test_bundle::stack() else {
            eprintln!(
                "skipping the bundle-backed half of \
                 leased_system_exposes_the_bundled_base_and_returns_to_pool: fonts/ui is not \
                 present next to this checkout"
            );
            return;
        };
        let system =
            font_base::test_bundle::font_system().expect("the shipped stack was just resolved");
        assert_eq!(
            system.db().len(),
            shipped.file_count(),
            "a pooled system built over the shipped bundle must hold every bundled file"
        );
        // A pooled system captures its pristine defaults at creation; on the bundled
        // base they must name a font that actually exists, not fontdb's "Arial".
        let cache = FontFaceCache::for_system(&system);
        let restored_from = cache
            .pristine
            .sans_serif
            .clone()
            .expect("the bundled base must seed a sans-serif default");
        assert!(
            system
                .db()
                .faces()
                .any(|face| face.families.iter().any(|(name, _)| *name == restored_from)),
            "the pristine default family '{restored_from}' must be a face of the bundle"
        );
    }

    #[test]
    fn tainted_cache_is_dropped_not_requeued() {
        // A clean cache is healthy and requeued; a tainted one is dropped. This
        // is the drop DECISION `return_to_pool` applies. We assert the decision
        // rather than the global pool length because the process-global pool is
        // shared across parallel tests, so exact-count assertions are racy.
        let mut cache = FontFaceCache::new();
        assert!(
            should_requeue(&cache),
            "a fresh, untainted cache must be requeued"
        );
        cache.mark_tainted();
        assert!(
            !should_requeue(&cache),
            "a tainted cache must be dropped, never reused"
        );
    }

    #[test]
    fn two_contents_same_family_taint_and_drop() {
        // Two DIFFERENT contents (different content id) declaring the SAME family
        // name must taint the system so it is dropped instead of reused. This is
        // exactly the virtual-font case: two renamed contents backed by the same
        // family. We give the same fixture bytes two distinct content ids so the
        // loader treats them as separate loads (no dedup) that then collide on the
        // shared family name.
        let font_path = test_font_path();
        if !font_path.exists() {
            eprintln!(
                "skipping two_contents_same_family_taint_and_drop: font not found at {}",
                font_path.display()
            );
            return;
        }
        let bytes = match std::fs::read(&font_path) {
            Ok(bytes) => Arc::new(bytes),
            Err(err) => {
                eprintln!(
                    "skipping two_contents_same_family_taint_and_drop: could not read fixture: {err}"
                );
                return;
            }
        };

        // Built like production (bundled base, no OS font scan).
        let mut system = font_base::new_render_font_system();
        let mut cache = FontFaceCache::for_system(&system);

        // Distinct explicit content ids model two different (e.g. virtual) fonts.
        let first = load_font_content(&mut system, &mut cache, &content_with_id(&bytes, 1), 0)
            .expect("first content load should succeed");
        assert!(
            !cache.is_tainted(),
            "loading the first distinct content must not taint the cache"
        );
        assert!(
            should_requeue(&cache),
            "an untainted single-content cache must be requeuable"
        );

        let second = load_font_content(&mut system, &mut cache, &content_with_id(&bytes, 2), 0)
            .expect("second content load should succeed");

        // Both contents declare the same family name, so the second load collides.
        assert_eq!(
            first.family_name, second.family_name,
            "the second content must declare the same family as the first"
        );
        assert!(
            cache.is_tainted(),
            "a second distinct content with the same family name must taint the cache"
        );
        assert!(
            !should_requeue(&cache),
            "a tainted cache must be dropped by return_to_pool, not requeued"
        );
    }

    /// The byte budget is a drop decision beside the count limit: a cache holding
    /// more caller bytes than `MAX_CACHED_FONT_BYTES` is dropped, one at the budget
    /// is still requeued. Byte counts are recorded directly (no real font needed):
    /// the decision only reads what `store_loaded` recorded.
    #[test]
    fn cache_over_the_byte_budget_is_dropped_and_one_at_it_is_requeued() {
        let mut cache = FontFaceCache::new();
        cache.store_loaded(1, Vec::new(), MAX_CACHED_FONT_BYTES / 2, Vec::new());
        cache.store_loaded(2, Vec::new(), MAX_CACHED_FONT_BYTES - MAX_CACHED_FONT_BYTES / 2, Vec::new());
        assert_eq!(cache.cached_font_bytes(), MAX_CACHED_FONT_BYTES);
        assert!(
            should_requeue(&cache),
            "a cache exactly at the byte budget must still be requeued"
        );
        cache.store_loaded(3, Vec::new(), 1, Vec::new());
        assert!(
            !should_requeue(&cache),
            "a cache one byte over the budget must be dropped, never reused"
        );
    }

    /// Bundled (adopted) contents record zero bytes, so even many of them never
    /// push a system over the byte budget.
    #[test]
    fn adopted_bundled_contents_do_not_count_against_the_byte_budget() {
        let mut cache = FontFaceCache::new();
        cache.store_loaded(7, Vec::new(), 0, Vec::new());
        cache.store_loaded(8, Vec::new(), 0, Vec::new());
        assert_eq!(cache.cached_font_bytes(), 0);
        assert!(should_requeue(&cache));
    }

    /// One content is counted once: re-storing the same content id replaces its
    /// entry, and a cache hit through the real loader adds nothing.
    #[test]
    fn bytes_of_one_content_are_counted_once() {
        let mut cache = FontFaceCache::new();
        cache.store_loaded(42, Vec::new(), 1000, Vec::new());
        cache.store_loaded(42, Vec::new(), 1000, Vec::new());
        assert_eq!(
            cache.cached_font_bytes(),
            1000,
            "re-storing one content id must not double its bytes"
        );

        let font_path = test_font_path();
        if !font_path.exists() {
            eprintln!(
                "skipping the loader half of bytes_of_one_content_are_counted_once: font not found at {}",
                font_path.display()
            );
            return;
        }
        let content = fixture_content(&font_path).expect("the fixture must be readable");
        let mut system = font_base::new_render_font_system();
        let mut cache = FontFaceCache::new();
        load_font_content(&mut system, &mut cache, &content, 0)
            .expect("first font load should succeed");
        assert_eq!(
            cache.cached_font_bytes(),
            content.bytes().len(),
            "a registered caller font must count its full resident length"
        );
        load_font_content(&mut system, &mut cache, &content, 0)
            .expect("second font load should succeed");
        assert_eq!(
            cache.cached_font_bytes(),
            content.bytes().len(),
            "loading the same content again must not count its bytes twice"
        );
    }

    /// A lease must never hand out a system of the OTHER ellipsis partition: its
    /// database already holds faces preprocessed for that other mode.
    #[test]
    fn a_lease_always_matches_the_requested_ellipsis_mode() {
        // Alternate so both a fresh build and a reuse of each partition are hit.
        for mode in [
            EllipsisLigatureMode::Keep,
            EllipsisLigatureMode::Remove,
            EllipsisLigatureMode::Remove,
            EllipsisLigatureMode::Keep,
            EllipsisLigatureMode::Keep,
            EllipsisLigatureMode::Remove,
        ] {
            global().with_leased(mode, &RenderFontPlan::default(), |_system, cache| {
                assert_eq!(
                    cache.ellipsis_mode(),
                    mode,
                    "a lease must come from the requested pool partition"
                );
            });
        }
    }

    /// End-to-end guard for the partition: the SAME font rendered through the pool
    /// in both modes must shape `...` differently every time, in any order.
    ///
    /// Without the partition the first variant to enter a system would win for
    /// every later render on it — `FontFaceCache` is keyed by content id alone —
    /// and the feature would silently render the wrong thing.
    #[test]
    fn both_ellipsis_modes_keep_shaping_the_same_font_their_own_way() {
        use cosmic_text::{Attrs, Metrics};

        let bytes = crate::font_ligature_patch::test_fixture::bytes();
        let content = FontContent {
            name: "ellipsis-fixture".to_string(),
            original_name: "ellipsis-fixture".to_string(),
            data: Arc::new(bytes.clone()),
            face_index: 0,
            content_id: font_content_id(&bytes),
            custom_kerning: None,
        };

        let shaped_dots = |mode| {
            global().with_leased(mode, &RenderFontPlan::default(), |system, cache| {
                let face = load_font_content(system, cache, &content, 0)
                    .expect("the fixture must load into a leased system");
                let attrs = face.apply_to_attrs(Attrs::new().metrics(Metrics::new(32.0, 32.0)));
                let glyphs = font_base::test_bundle::shaped_glyphs(system, "...", &attrs);
                // The pool is process-global and shared with every other test in
                // this binary; taint the system so the fixture face is dropped
                // with it instead of lingering in a requeued database.
                cache.mark_tainted();
                glyphs.len()
            })
        };

        for _ in 0..2 {
            assert_eq!(
                shaped_dots(EllipsisLigatureMode::Remove),
                3,
                "with the patch the three periods must stay three glyphs"
            );
            assert_eq!(
                shaped_dots(EllipsisLigatureMode::Keep),
                1,
                "without the patch the fixture's liga rule must fuse them into one"
            );
        }
    }

    /// Reads the tracked caller fixture (Arimo Regular) into a shared buffer.
    fn fixture_bytes() -> Arc<Vec<u8>> {
        Arc::new(std::fs::read(test_font_path()).expect("the tracked caller fixture must be readable"))
    }

    /// RENDER ADMISSION, common path: a font of an UNRELATED family on a system
    /// holding another caller font is admitted at once, on the warm system.
    #[test]
    fn an_unrelated_font_is_admitted_on_the_warm_system() {
        let pool = FontSystemPool::new();
        let arimo = content_with_id(&fixture_bytes(), 1);
        let unrelated_bytes = Arc::new(crate::font_ligature_patch::test_fixture::bytes());
        let unrelated = content_with_id(&unrelated_bytes, 2);
        pool.with_leased(EllipsisLigatureMode::Keep, &RenderFontPlan::default(), |system, cache| {
            load_font_content(system, cache, &arimo, 0).map(|_| ())
        })
        .expect("the first font loads on a fresh system");

        let mut attempts = 0_u32;
        let held = pool
            .with_leased(EllipsisLigatureMode::Keep, &RenderFontPlan::default(), |system, cache| {
                attempts += 1;
                load_font_content(system, cache, &unrelated, 0).map(|_| cache.distinct_file_count())
            })
            .expect("an unrelated font must load");
        assert_eq!(attempts, 1, "no refusal, so the render runs exactly once");
        assert_eq!(held, 2, "it ran on the warm system that already held the first font");
    }

    /// RENDER ADMISSION: a font sharing a family with a caller font an EARLIER
    /// render left is refused before it touches the system, the refused system is
    /// requeued unchanged (not tainted), and the render reruns on a system without
    /// the foreign font.
    #[test]
    fn a_font_sharing_a_family_with_an_earlier_render_reruns_elsewhere() {
        let pool = FontSystemPool::new();
        let bytes = fixture_bytes();
        let first = content_with_id(&bytes, 1);
        let second = content_with_id(&bytes, 2);
        pool.with_leased(EllipsisLigatureMode::Keep, &RenderFontPlan::default(), |system, cache| {
            load_font_content(system, cache, &first, 0).map(|_| ())
        })
        .expect("the first font loads on a fresh system");

        let mut attempts = 0_u32;
        let held = pool
            .with_leased(EllipsisLigatureMode::Keep, &RenderFontPlan::default(), |system, cache| {
                attempts += 1;
                load_font_content(system, cache, &second, 0)
                    .map(|_| (cache.loaded_ids(1).is_some(), cache.loaded_ids(2).is_some()))
            })
            .expect("the accepted run must load the second font");
        assert_eq!(attempts, 2, "refused on the warm system, accepted on a fresh one");
        assert_eq!(held, (false, true), "the accepted system holds only the second font");

        let parked = pool.lock_free();
        assert_eq!(parked.len(), 2, "the refused system is requeued, not dropped");
        assert!(
            parked.iter().any(|pooled| pooled.cache.loaded_ids(1).is_some()
                && pooled.cache.loaded_ids(2).is_none()
                && !pooled.cache.is_tainted()),
            "the refused system must keep exactly its earlier font and stay untainted"
        );
    }

    /// RENDER ADMISSION with a plan: a resident caller font that shares a family
    /// with a planned font is the render's own when it is IN the plan (the render
    /// loads its whole plan before deciding anything), in either load order — but a
    /// same-family sibling OUTSIDE the plan still sends the render elsewhere.
    #[test]
    fn a_planned_same_family_sibling_is_admitted_on_the_warm_system() {
        let pool = FontSystemPool::new();
        let regular_bytes = fixture_bytes();
        let bold_bytes = Arc::new(crate::test_fixtures::with_table_u16(&regular_bytes, b"OS/2", 4, 700));
        let regular = content_with_id(&regular_bytes, 1);
        let bold = content_with_id(&bold_bytes, 2);
        pool.with_leased(EllipsisLigatureMode::Keep, &RenderFontPlan::default(), |system, cache| {
            load_font_content(system, cache, &regular, 0)?;
            load_font_content(system, cache, &bold, 0).map(|_| ())
        })
        .expect("a fresh system holds the Regular and its Bold sibling");
        assert_eq!(pool.parked_systems(), 1, "precondition: one warm system holds both");

        let plan = pool.plan_render_fonts(&[&regular, &bold]);
        for (first, second) in [(&regular, &bold), (&bold, &regular)] {
            let mut attempts = 0_u32;
            let held = pool
                .with_leased(EllipsisLigatureMode::Keep, &plan, |system, cache| {
                    attempts += 1;
                    load_font_content(system, cache, first, 0)?;
                    load_font_content(system, cache, second, 0).map(|_| cache.distinct_file_count())
                })
                .expect("the planned pair loads");
            assert_eq!(attempts, 1, "a planned sibling is never refused");
            assert_eq!(held, 2, "it ran on the warm system that already held both");
            assert_eq!(pool.parked_systems(), 1, "no system was built for it");
        }

        let regular_only = pool.plan_render_fonts(&[&regular]);
        let mut attempts = 0_u32;
        pool.with_leased(EllipsisLigatureMode::Keep, &regular_only, |system, cache| {
            attempts += 1;
            load_font_content(system, cache, &regular, 0).map(|_| ())
        })
        .expect("the Regular alone loads");
        assert_eq!(attempts, 1, "the plan placed it on a system without the sibling up front");
        assert_eq!(pool.parked_systems(), 2, "that system was built fresh: the warm one holds the sibling");
    }

    /// RENDER ADMISSION: two same-face fonts loaded by ONE render are what a fresh
    /// system would hold, so they are admitted on a fresh system — and on a system
    /// that held one of them from an earlier render the render moves to a fresh
    /// system (database order would differ there). Either way the system that
    /// holds both is tainted and dropped.
    #[test]
    fn same_face_fonts_of_one_render_run_only_on_a_history_free_system() {
        let bytes = fixture_bytes();
        let first = content_with_id(&bytes, 1);
        let second = content_with_id(&bytes, 2);
        let load_both = |system: &mut cosmic_text::FontSystem, cache: &mut FontFaceCache| {
            load_font_content(system, cache, &first, 0)?;
            load_font_content(system, cache, &second, 0)?;
            Ok::<bool, String>(cache.is_tainted())
        };

        let pool = FontSystemPool::new();
        let mut attempts = 0_u32;
        let tainted = pool
            .with_leased(EllipsisLigatureMode::Keep, &RenderFontPlan::default(), |system, cache| {
                attempts += 1;
                load_both(system, cache)
            })
            .expect("a fresh system admits both");
        assert_eq!(attempts, 1);
        assert!(tainted, "the ambiguous system is tainted");
        assert!(pool.lock_free().is_empty(), "and dropped");

        let pool = FontSystemPool::new();
        pool.with_leased(EllipsisLigatureMode::Keep, &RenderFontPlan::default(), |system, cache| {
            load_font_content(system, cache, &first, 0).map(|_| ())
        })
        .expect("the first font loads on a fresh system");
        let mut attempts = 0_u32;
        pool.with_leased(EllipsisLigatureMode::Keep, &RenderFontPlan::default(), |system, cache| {
            attempts += 1;
            load_both(system, cache)
        })
        .expect("the render is accepted on a fresh system");
        assert_eq!(attempts, 2, "refused on the reused system, accepted on a fresh one");
        let parked = pool.lock_free();
        assert_eq!(parked.len(), 1, "only the untouched earlier system stays parked");
        assert!(parked[0].cache.loaded_ids(2).is_none());
    }
}
