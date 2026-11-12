/*
File: crates/ms-text-render/src/font_registry.rs

Purpose:
Подсистема регистрации базового и inline-шрифтов нового рендера typing.

Main responsibilities:
- инкапсулировать загрузку выбранного font face;
- строить registry inline-шрифтов по label для rich-text path;
- отделить font registration от layout/raster pipeline;
- дедуплицировать загрузку шрифтов через `FontFaceCache`, чтобы переиспользуемая
  `FontSystem` из пула не накапливала дублирующиеся faces;
- следить, чтобы выбранный пользователем шрифт выигрывал сопоставление по имени
  семейства у бандлового фейса с тем же именем (`displace_bundled_faces`);
- применять патч удаления «эллипсисных» лигатур (`font_ligature_patch`) ровно
  между резидентным short-circuit и регистрацией в fontdb, если система пула
  относится к режиму `EllipsisLigatureMode::Remove`;
- строить `CustomKerningMap` — индекс «зарегистрированный face -> пользовательская
  таблица кернинг-пар» (`FontContent.custom_kerning`), единственный мост между
  `FontContent` и `LayoutGlyph::font_id`, который видят layout-пути; a face carries
  exactly ONE table, and a rebinding to a DIFFERENT one is logged rather than applied
  silently (see the "One face, one table" section on `CustomKerningMap::record`);
- отвечать на вопрос «может ли эта база обслужить такие attrs» —
  `family_has_matching_face` (style/stretch) и `family_has_face_of_requested_weight`
  (weight), guard для любой МОДИФИКАЦИИ attrs (см. UNSERVICEABLE-ATTRS GUARD в
  `MODULE_README.md`). These two and `face_serves_real_style` are `pub` so
  out-of-crate render harnesses apply the same rules.

Notes:
Fonts reach the render path by WORKING NAME through a `FontProvider`; the core
loader is `load_font_content`, which takes a resolved `FontContent` (bytes +
face + content id) and never touches the filesystem. Loading is cache-gated by
`content_id`: on a cache hit the bytes are NOT re-hashed and NOT re-loaded into
fontdb; the previously loaded face IDs and metadata are reused. Default font
families are still set every render (cheap, deterministic matching).
There is NO path-keyed loader any more: every caller — including the app's
forms-metric measurement path, which builds its own throwaway `FontSystem` — resolves
the font through a `FontProvider` and hands `load_font_content` the resulting
`FontContent`. Do not reintroduce one: a path is where bytes come from, never what a
font IS, and a second loader would key the face cache by something other than the
content id.

SELECTED FONT WINS (`displace_bundled_faces`): when the caller's own font declares a
family name the BUNDLED base also declares (a user's own "Noto Sans", or any of the ~40
bundled families), the bundled faces are REMOVED from that system's database. Without it
the user's file is loaded, matched by name and never used: cosmic-text resolves
`Family::Name` to the first `weight_diff == 0` face of the family in fontdb's query order
(ties by face id, lowest wins) and the base is registered first. fontdb cannot reorder
ids, so `remove_face` is the only lever. The scope is exactly the faces the system held
BEFORE this cache loaded anything (`FontFaceCache::capture_preexisting_faces`), never a
face an earlier render added. The system is then tainted and dropped by the pool: it no
longer holds the base it was cloned from. A CALLER-vs-CALLER collision is NOT resolved by
removal (both files may be inline fonts of one render; removing one would break its own
text): taint-and-drop is the bound there.

UNSERVICEABLE-ATTRS GUARD: a style the caller's family does not ship must never reach the
shaper — cosmic-text would keep the upright face and mark it `FAKE_ITALIC`, which the
renderer strips (`glyph_blit::raster_physical`), so the run would silently render upright.
NO attrs modification is applied unless the family still has a face passing
`face_serves_real_style` (exact `style` + `stretch`; emoji faces admitted only to keep
decisions byte-identical, so the FAMILY condition is mandatory); `stretch` is only ever
copied FROM a registered face. WEIGHT has its own predicate,
`family_has_face_of_requested_weight` (family + `face_serves_real_style` + EXACT weight):
cosmic-text's primary pick requires `font_weight_diff == 0` and does NOT rank down inside
the family (`font/fallback/mod.rs:279-287`), so a missing 700 face jumps to another family
(`Noto Sans Bold` on the bundled base), and the script/common fallback passes filter the
same way (`fallback/mod.rs:299-303`), so at 700 every bundled 400-weight fallback font
drops out and a rare glyph becomes tofu. How an illegal request degrades (faux italic /
faux bold, with a warning) is owned by `pipeline/faux.rs`. The typing width metric uses
the same rule. Any NEW code that writes `attrs.style/stretch/weight` with a value it did
not read off a registered face must pass the matching predicate first.

ELLIPSIS PATCH SEAM: `load_font_content` patches strictly BETWEEN the resident
short-circuit and the fontdb registration. Patching earlier would give the bundled
buffers a new address, register a second copy of the built-in font, trigger
`displace_bundled_faces` and taint the system on every such render; the bundled
`fonts/ui` stack is therefore never patched (and needs none: pinned by
`the_shipped_bundle_survives_the_patch_unchanged`). The mode is read off the cache of
the system being loaded into (`FontFaceCache::ellipsis_mode`), never passed in.
*/

use super::font_ligature_patch::{self, EllipsisLigatureMode};
use super::font_provider::{CustomKerningTable, FontContent, FontProvider};
use super::font_system_pool::{FaceMatchKey, FontFaceCache, RENDER_RESTART_ERROR};
use cosmic_text::{Attrs, Family, FontSystem, Stretch, Style, Weight, fontdb};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

/// Per-render index from a REGISTERED FACE to the user-authored kerning overrides
/// of the font it came from.
///
/// The layout paths only ever know a glyph's `fontdb::ID`
/// (`cosmic_text::LayoutGlyph::font_id`), while the overrides arrive on a
/// `FontContent` keyed by content id. This map is the bridge, built ONCE per
/// render (selected font + every inline `<font=…>` font) and then queried per
/// glyph pair.
///
/// A face with no overrides is simply absent, so [`Self::is_empty`] answering
/// `true` is the cheap "this render has no custom kerning at all" test that keeps
/// the byte-identical fast paths reachable.
///
/// Public (with [`Self::record`]) so an out-of-crate width metric — the typing tab's
/// form search, `forms::GlyphWidths::build` — binds a table to faces EXACTLY as the
/// renderer does, from the same `FontFaceCache` the content was loaded into.
#[derive(Debug, Default, Clone)]
pub struct CustomKerningMap {
    by_face: HashMap<fontdb::ID, FaceOverrides>,
}

/// One face's binding: the table plus the working name of the font that supplied
/// it.
///
/// The name is DIAGNOSTIC ONLY — never a lookup key — and exists so a conflicting
/// rebinding (see [`CustomKerningMap::insert`]) can name both fonts instead of
/// silently rendering one font's text with another font's pairs.
#[derive(Debug, Clone)]
struct FaceOverrides {
    table: Arc<CustomKerningTable>,
    font_name: Arc<str>,
}

impl CustomKerningMap {
    /// Whether no face in this render carries overrides.
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.by_face.is_empty()
    }

    /// The override table of `face`, or `None` when that face has none.
    ///
    /// Both lookups short-circuit on [`Self::is_empty`]: they sit in per-glyph-pair
    /// loops, and hashing a `fontdb::ID` per pair is pure waste for the
    /// overwhelmingly common render where no font has overrides at all.
    #[must_use]
    pub(crate) fn table_for(&self, face: fontdb::ID) -> Option<&CustomKerningTable> {
        if self.is_empty() {
            return None;
        }
        self.by_face
            .get(&face)
            .map(|overrides| overrides.table.as_ref())
    }

    /// Whether `face` carries a non-empty override table. The per-glyph flag that
    /// takes a run off the byte-identical shaped-position fast path
    /// (`pair_advance::KerningSettings::uses_default_metric_layout`).
    #[must_use]
    pub(crate) fn has_table(&self, face: fontdb::ID) -> bool {
        !self.is_empty() && self.by_face.contains_key(&face)
    }

    /// Records `content`'s overrides against EVERY face its bytes registered into
    /// `font_cache`'s system, if it has any.
    ///
    /// Must be called AFTER [`load_font_content`] for the same content: the face
    /// ids come from the load cache, so before the load there is nothing to key on.
    /// A content with no (or an empty) table is a no-op, which is why a font
    /// without overrides costs nothing.
    ///
    /// All faces of the file get the same table: the overrides are authored against
    /// the font ENTRY, and the panel exposes one entry per file, so there is no
    /// per-face authoring to distinguish.
    ///
    /// # One face, one table
    ///
    /// Faces are cached by `FontContent.content_id`, an identity of BYTES ONLY, so
    /// two contents can only collide on a face when their bytes are identical. The
    /// panel list guarantees that cannot mean two different tables: an entry's
    /// table is resolved by its render identity (`panel::fonts::apply_custom_kerning`
    /// keyed on `FontEntry::render_identity_name`), and
    /// `panel::fonts::merge_duplicate_font_entries` folds byte-identical files into
    /// ONE entry before that — its merge key is `(normalized PostScript name,
    /// content hash)`, and identical bytes always yield both. The only entries that
    /// skip the fold carry no table to collide with: the synthetic bundled-UI stack
    /// entry is created with an empty `custom_kerning` after
    /// `build_combined_font_list` has already run, and an unreadable/unparsable file
    /// (`content_hash == 0`) registers no face at all, so `loaded_ids` is empty.
    ///
    /// That invariant lives in another crate and cannot be enforced from here, so a
    /// violation is made LOUD rather than silent: rebinding a face to a DIFFERENT
    /// table logs a warning naming both fonts (see [`Self::insert`]). A silent
    /// rebinding would render one font's text with another font's pairs, which is
    /// invisible in the output and undiagnosable from a bug report.
    pub fn record(&mut self, font_cache: &FontFaceCache, content: &FontContent) {
        let Some(table) = content.custom_kerning_table() else {
            return;
        };
        let Some(ids) = font_cache.loaded_ids(content.content_id) else {
            return;
        };
        for id in ids {
            self.insert(*id, Arc::clone(table), content.name.as_str());
        }
    }

    /// Binds one registered face to an override table directly.
    ///
    /// The keying step of [`Self::record`], split out so a test that builds its own
    /// `fontdb::Database` (and therefore has the face id in hand but no load cache)
    /// exercises the SAME map the production path fills. `font_name` is the working
    /// name of the font the table came from; it is stored for diagnostics only.
    ///
    /// Rebinding a face to an EQUAL table is normal (the same font resolved again,
    /// as selected font and as an inline `<font=…>` name) and silent. Rebinding it
    /// to a different table breaks the "one face, one table" invariant documented on
    /// [`Self::record`]: the later table wins — deterministically, so the render
    /// stays reproducible — and a warning names both fonts.
    pub(crate) fn insert(
        &mut self,
        face: fontdb::ID,
        table: Arc<CustomKerningTable>,
        font_name: &str,
    ) {
        self.insert_overrides(
            face,
            FaceOverrides {
                table,
                font_name: Arc::from(font_name),
            },
        );
    }

    /// Folds `other`'s entries into this map (used to merge the inline-font pass
    /// into the selected font's map). Conflicts are reported exactly as in
    /// [`Self::insert`].
    pub(crate) fn merge(&mut self, other: Self) {
        for (face, overrides) in other.by_face {
            self.insert_overrides(face, overrides);
        }
    }

    /// The single write path of the map, so the conflict check cannot be bypassed.
    fn insert_overrides(&mut self, face: fontdb::ID, overrides: FaceOverrides) {
        if let Some(existing) = self.by_face.get(&face)
            // Pointer equality first: the same font resolved twice shares one `Arc`,
            // which is the overwhelmingly common rebinding and must not pay a table
            // comparison.
            && !Arc::ptr_eq(&existing.table, &overrides.table)
            && *existing.table != *overrides.table
        {
            ms_log::runtime_log::log_warn(format!(
                "custom kerning: face {face:?} is already bound to the {existing_pairs} \
                 pair(s) of font '{existing_name}' and is being rebound to the \
                 {new_pairs} pair(s) of font '{new_name}'. Both fonts resolved to \
                 BYTE-IDENTICAL content, so they share one registered face and only one \
                 table can apply; '{new_name}' wins for this render. Possible cause: two \
                 font list entries with identical bytes escaped \
                 `merge_duplicate_font_entries` and were given different kerning \
                 overrides. Expect '{existing_name}' text to be drawn with \
                 '{new_name}' pairs until the duplicate is removed.",
                existing_pairs = existing.table.len(),
                existing_name = existing.font_name,
                new_pairs = overrides.table.len(),
                new_name = overrides.font_name,
            ));
        }
        self.by_face.insert(face, overrides);
    }
}

#[derive(Debug, Clone)]
pub struct RegisteredFontFace {
    pub family_name: Option<String>,
    pub style: Option<Style>,
    pub weight: Option<Weight>,
    pub stretch: Option<Stretch>,
}

impl RegisteredFontFace {
    #[must_use]
    pub fn apply_to_attrs<'a>(&'a self, mut attrs: Attrs<'a>) -> Attrs<'a> {
        if let Some(name) = self.family_name.as_deref() {
            attrs = attrs.family(Family::Name(name));
        }
        if let Some(style) = self.style {
            attrs = attrs.style(style);
        }
        if let Some(weight) = self.weight {
            attrs = attrs.weight(weight);
        }
        if let Some(stretch) = self.stretch {
            attrs = attrs.stretch(stretch);
        }
        attrs
    }
}

pub type InlineFontRegistry = BTreeMap<String, RegisteredFontFace>;

#[derive(Debug, Default)]
pub struct InlineFontRegistryBuild {
    pub registry: InlineFontRegistry,
    pub warnings: Vec<String>,
    /// Custom kerning overrides of the inline fonts, keyed by the faces they
    /// registered. Collected here because this is the only place that holds an
    /// inline font's `FontContent` — the caller merges it into the render's map.
    pub(crate) custom_kerning: CustomKerningMap,
}

/// The loader's error when fontdb finds no face in a content's bytes (shown to
/// the user wrapped by the render's own message, as before).
const FONTDB_PARSE_ERROR: &str = "fontdb не смог распарсить данные шрифта";

/// Loads `content`'s bytes into `font_system` (deduplicated by `content.content_id`
/// through `font_cache`) and returns the metadata of the face at `face_index`.
///
/// Behaves exactly like the old path loader but keyed on content id instead of a
/// file path: on a cache hit the bytes are neither re-hashed nor re-registered —
/// the previously loaded fontdb IDs and resolved face metadata are reused. On a
/// miss the bytes are registered and both the IDs and metadata are cached. Either
/// way default families are set via `apply_default_families` so matching stays
/// deterministic on a reused system (a no-family face restores the system's
/// pristine defaults).
///
/// RENDER ADMISSION (`font_system_pool.rs`): inside a lease, the content is
/// admitted to the render BEFORE any of its faces becomes visible to it — before a
/// resident content is reused, and before a new one is registered (on a system
/// that already held caller fonts, the new bytes are first parsed into a scratch
/// database to learn their match keys). A refused content returns
/// `Err(RENDER_RESTART_ERROR)` with the system untouched and the refusal recorded
/// in `font_cache`; the caller must stop the render (the lease reruns it). Caches
/// outside a lease are never refused.
///
/// Determinism guard: on a miss, if a DIFFERENT already-loaded content (different
/// content id) shares this face's `(family, weight, style, stretch)` — which
/// admission only allows when the render itself loads both — the cache is marked
/// tainted so the pool drops the system instead of reusing it.
///
/// RESIDENT SHORT-CIRCUIT: when `content` carries the `'static` bytes of a BUNDLED
/// `fonts/ui` font (the "built-in interface font" the typing panel offers), those
/// bytes are already registered in every system built on the base, so the face they
/// produced is reused and NOTHING is added to the database. Without it, selecting a
/// bundled font would put a second `(family, weight, style)` face into every pooled
/// system. See `font_base::resident_face_ids`.
///
/// ELLIPSIS PATCH: when `font_cache` is in `EllipsisLigatureMode::Remove` — the
/// mode of the pool partition this system belongs to, i.e. the render's
/// `replace_ellipsis_with_dots && force_remove_ellipsis_glyph` — the bytes handed
/// to fontdb are a patched copy with every ligature rule producing the ellipsis
/// glyph removed (`font_ligature_patch`). The `content_id` still identifies the
/// ORIGINAL bytes; the registered face is a deterministic function of them plus
/// the system's mode, and a system never mixes modes, so the key stays
/// unambiguous. A font the bundled base already holds resident short-circuits
/// ABOVE this and is therefore never patched.
///
/// # Errors
/// Returns an error string if fontdb cannot parse the bytes, or
/// [`RENDER_RESTART_ERROR`] when render admission refused the content.
pub fn load_font_content(
    font_system: &mut FontSystem,
    font_cache: &mut FontFaceCache,
    content: &FontContent,
    face_index: usize,
) -> Result<RegisteredFontFace, String> {
    let content_id = content.content_id;
    // Must run before anything is registered: it is what later tells the system's own
    // bundled base from the faces this cache added (see `displace_bundled_faces`).
    font_cache.capture_preexisting_faces(font_system);

    if font_cache.loaded_ids(content_id).is_some() {
        if !font_cache.admit_resident_for_render(content_id) {
            return Err(RENDER_RESTART_ERROR.to_string());
        }
        // Cache hit: faces are already in this system's db. Reuse resolved
        // metadata, or resolve it from the already-loaded IDs on first request
        // for this face index.
        let selected = if let Some(face) = font_cache.cached_meta(content_id, face_index) {
            face.clone()
        } else {
            // `loaded_ids` is present, so this re-borrow yields the same slice.
            let ids = font_cache
                .loaded_ids(content_id)
                .ok_or_else(|| "font cache lost its loaded face IDs".to_string())?
                .to_vec();
            let resolved = resolve_registered_face(font_system, &ids, face_index);
            font_cache.store_meta(content_id, face_index, resolved.clone());
            resolved
        };
        apply_default_families(font_system, font_cache, &selected);
        return Ok(selected);
    }

    // Cache miss. If these are the resident bytes of a bundled `fonts/ui` font, the
    // faces are already in this system's database: adopt them instead of registering
    // a duplicate. No collision check runs on this path — nothing was added, so no
    // family became newly ambiguous, and tainting here would make every render with
    // the built-in font throw its pooled system away.
    if let Some(ids) = resident_ids_in(font_system, content.bytes()) {
        let faces = FaceMatchKey::of_ids(font_system.db(), &ids);
        if !font_cache.admit_for_render(content_id, &faces) {
            return Err(RENDER_RESTART_ERROR.to_string());
        }
        let selected = resolve_registered_face(font_system, &ids, face_index);
        // Adopted, not registered: the bundled buffer is the system's own base, so it
        // adds no caller bytes to the pool's byte budget.
        font_cache.store_loaded(content_id, ids, 0, faces);
        font_cache.store_meta(content_id, face_index, selected.clone());
        apply_default_families(font_system, font_cache, &selected);
        return Ok(selected);
    }

    // FORCE-REMOVE ELLIPSIS. Strictly AFTER the resident short-circuit above and
    // BEFORE registration: patching earlier would hand `resident_ids_in` a
    // different buffer ADDRESS, the bundled font would be registered a second
    // time, `displace_bundled_faces` would strip the base and the system would be
    // tainted and dropped after every render with the built-in font. The bundled
    // stack needs no patch anyway (no `fonts/ui` file carries such a rule, pinned
    // by `font_ligature_patch::the_shipped_bundle_survives_the_patch_unchanged`).
    // The mode comes from the leased cache, not from a parameter, because it is a
    // property of the whole `FontSystem` (see the pool's partition contract).
    let data = match font_cache.ellipsis_mode() {
        EllipsisLigatureMode::Keep => content.data.clone(),
        EllipsisLigatureMode::Remove => font_ligature_patch::ellipsis_free_bytes(content),
    };
    // Register the bytes into this system's db. fontdb takes the same erased
    // `Arc<dyn AsRef<[u8]>>` the content holds, so the buffer is shared, not copied.
    // Its length is what this system now keeps resident (the pool's byte budget).
    let resident_bytes = (*data).as_ref().len();
    // RENDER ADMISSION before registration: on a system holding fonts of earlier
    // renders, learn this content's match keys on a scratch database first, so a
    // refused content never enters this system (it is then reused, not dropped).
    // On a history-free system admission cannot refuse, and the keys are read from
    // the real registration below instead (no second parse).
    if font_cache.render_preflight_required() {
        let mut scratch = fontdb::Database::new();
        let scratch_ids = scratch.load_font_source(fontdb::Source::Binary(data.clone()));
        if scratch_ids.is_empty() {
            return Err(FONTDB_PARSE_ERROR.to_string());
        }
        let faces = FaceMatchKey::of_ids(&scratch, &scratch_ids);
        if !font_cache.admit_for_render(content_id, &faces) {
            return Err(RENDER_RESTART_ERROR.to_string());
        }
    }
    let source = fontdb::Source::Binary(data);
    let loaded_ids = font_system.db_mut().load_font_source(source);
    if loaded_ids.is_empty() {
        return Err(FONTDB_PARSE_ERROR.to_string());
    }
    let faces = FaceMatchKey::of_ids(font_system.db(), &loaded_ids);
    // Admits the content on a history-free system (where nothing can refuse it);
    // after the preflight above it is already admitted and this is a no-op. A
    // refusal here would mean the system now holds a face the render must not see,
    // so it is tainted as well as refused (unreachable by construction).
    if !font_cache.admit_for_render(content_id, &faces) {
        font_cache.mark_tainted();
        return Err(RENDER_RESTART_ERROR.to_string());
    }

    let selected = resolve_registered_face(font_system, &loaded_ids, face_index);
    // USER INTENT: the font the caller chose must win `Family::Name` matching over a
    // BUNDLED face that declares the same family. It cannot on its own — the base is
    // registered first, so its ids are lower and cosmic-text's primary pick takes the
    // first `weight_diff == 0` face of the family in id order. Drop the shadowing
    // bundled faces from THIS system's database clone; the system is then tainted
    // because it no longer holds the base it was built from.
    let displaced =
        displace_bundled_faces(font_system, font_cache, &loaded_ids, content.name.as_str());
    if displaced > 0 {
        font_cache.mark_tainted();
    }
    // Determinism guard: if a DIFFERENT already-loaded content declares the same
    // (family, weight, style, stretch), `Family::Name` matching becomes
    // history-dependent on this reused system. Taint it so the pool drops it and
    // never serves a future render (the residual is documented in the pool's
    // file header). Detect BEFORE storing this content's metadata so we only
    // compare against prior contents.
    if font_cache.collides_with_other_file(content_id, &selected) {
        font_cache.mark_tainted();
        ms_log::runtime_log::log_warn(format!(
            "render font family collision: content '{}' (face {face_index}) shares family '{}' \
             with an earlier font in the reused FontSystem; dropping the system after this render \
             to keep matching deterministic",
            content.name,
            selected.family_name.as_deref().unwrap_or("<none>"),
        ));
    }
    // `load_font_source` returns a `TinyVec`; store an owned `Vec` in the cache.
    font_cache.store_loaded(content_id, loaded_ids.to_vec(), resident_bytes, faces);
    font_cache.store_meta(content_id, face_index, selected.clone());
    apply_default_families(font_system, font_cache, &selected);
    Ok(selected)
}

/// Face ids under which `bytes` are ALREADY registered in `font_system`, or `None`
/// when they are not.
///
/// Answers only for the bundled `fonts/ui` buffers (`font_base::resident_face_ids`),
/// and every id is re-validated against THIS system's database: the face must still
/// exist and its source must be the very same buffer (address + length). fontdb face
/// ids are database-local keys, so a system built on a different database (the
/// throwaway metric system, an out-of-crate harness) must never be trusted to
/// interpret a base id — the source check is what makes that impossible.
fn resident_ids_in(font_system: &FontSystem, bytes: &[u8]) -> Option<Vec<fontdb::ID>> {
    let ids = crate::font_base::resident_face_ids(bytes)?;
    let db = font_system.db();
    let same_buffer = |face: &fontdb::FaceInfo| match &face.source {
        fontdb::Source::Binary(data) => {
            let registered: &[u8] = (**data).as_ref();
            std::ptr::eq(registered.as_ptr(), bytes.as_ptr()) && registered.len() == bytes.len()
        }
        fontdb::Source::File(_) | fontdb::Source::SharedFile(_, _) => false,
    };
    ids.iter()
        .all(|id| db.face(*id).is_some_and(same_buffer))
        .then(|| ids.to_vec())
}

/// Removes from `font_system`'s database every BUNDLED face that declares a family
/// name the just-registered faces `loaded_ids` also declare, and reports how many
/// were removed.
///
/// Why it must happen at all: cosmic-text resolves `Family::Name` to the FIRST
/// `font_weight_diff == 0` face of that family in its match order
/// (`FontFallbackIter::default_font_match_key`, `font/fallback/mod.rs:279-287`), whose
/// head is fontdb's `db.query` pick (`font/system.rs:383-407`) and whose ties fall to
/// face id. Among equal faces of one family both prefer the lowest id, ids are handed
/// out in registration order and the bundled base is always registered first, so a
/// bundled face of the same family wins over the caller's font every time.
/// The user then picks "Noto Sans" (or any of the ~40 bundled families), the panel
/// resolves THEIR file, the loader registers it — and the render still uses the
/// bundled face, with different metrics and no diagnostic. fontdb cannot reorder ids,
/// so removing the shadowing faces is the only way to honour the choice.
///
/// Why the system must then be dropped: the removal is permanent for that database
/// clone. A later render leasing the same pooled system would find the bundled family
/// missing from the fallback chain, so the caller marks the cache tainted and
/// `font_system_pool::should_requeue` drops the system after this render.
///
/// Scope: only the faces the system already held before this cache loaded anything
/// (`FontFaceCache::capture_preexisting_faces`), i.e. the bundled base. A face that an
/// EARLIER render registered into the same pooled system is never touched — two caller
/// fonts sharing a family is the taint-only case (`collides_with_other_file`), because
/// both may be needed together as inline fonts in one render.
#[must_use]
fn displace_bundled_faces(
    font_system: &mut FontSystem,
    font_cache: &FontFaceCache,
    loaded_ids: &[fontdb::ID],
    content_name: &str,
) -> usize {
    let families: BTreeSet<String> = loaded_ids
        .iter()
        .filter_map(|id| font_system.db().face(*id))
        .flat_map(|face| face.families.iter().map(|(name, _)| name.clone()))
        .collect();
    if families.is_empty() {
        return 0;
    }
    let shadowing: Vec<(fontdb::ID, BTreeSet<String>)> = font_system
        .db()
        .faces()
        .filter(|face| font_cache.is_preexisting_face(face.id))
        .filter_map(|face| {
            let shared: BTreeSet<String> = face
                .families
                .iter()
                .filter(|(name, _)| families.contains(name))
                .map(|(name, _)| name.clone())
                .collect();
            (!shared.is_empty()).then_some((face.id, shared))
        })
        .collect();
    if shadowing.is_empty() {
        return 0;
    }
    // Names of the faces actually removed, for a log line that says what changed.
    let shadowed_names: BTreeSet<&String> = shadowing
        .iter()
        .flat_map(|(_, names)| names.iter())
        .collect();

    let db = font_system.db_mut();
    for (id, _) in &shadowing {
        db.remove_face(*id);
    }
    ms_log::runtime_log::log_info(format!(
        "render font '{content_name}' declares bundled famil(y/ies) {}; {} bundled face(s) were \
         removed from this render's font database so the selected font wins the match, and the \
         FontSystem is dropped after this render instead of being pooled",
        shadowed_names
            .iter()
            .map(|name| format!("'{name}'"))
            .collect::<Vec<_>>()
            .join(", "),
        shadowing.len()
    ));
    shadowing.len()
}

/// Reads the face metadata (family/style/weight/stretch) of the face at
/// `selected_face_index` among `loaded_ids`, falling back to the first ID when
/// the index is out of range. Does not mutate default families.
fn resolve_registered_face(
    font_system: &FontSystem,
    loaded_ids: &[fontdb::ID],
    selected_face_index: usize,
) -> RegisteredFontFace {
    let mut selected = RegisteredFontFace {
        family_name: None,
        style: None,
        weight: None,
        stretch: None,
    };

    let Some(face_id) = loaded_ids
        .get(selected_face_index)
        .copied()
        .or_else(|| loaded_ids.first().copied())
    else {
        // Empty ID list is prevented by the caller, but stay panic-free.
        return selected;
    };
    if let Some(face) = font_system.db().face(face_id) {
        selected.family_name = face
            .families
            .first()
            .map(|(name, _)| name.clone())
            .or_else(|| {
                if face.post_script_name.is_empty() {
                    None
                } else {
                    Some(face.post_script_name.clone())
                }
            });
        selected.style = Some(face.style);
        selected.weight = Some(face.weight);
        selected.stretch = Some(face.stretch);
    }
    selected
}

/// Whether `face` can serve a REAL (non-synthesized) request for `style` and
/// `stretch`: the renderer's own rule — exact style and stretch, the hard filter
/// cosmic-text applied before 0.17.
///
/// True iff the face has exactly `style` and exactly `stretch`, OR its PostScript
/// name contains "Emoji". The emoji clause is kept ONLY so every real-style
/// decision stays byte-identical to the pre-0.17 renderer; cosmic-text itself no
/// longer applies it (since 0.17 it ranks every face by
/// `(not_emoji, weight_diff, stretch_diff, style_diff, …)`, `font/system.rs:21-69`,
/// and filters on nothing but weight). The clause is why every caller pairs this
/// predicate with a family condition.
///
/// Public (re-exported from the crate root) so the typing tab's real-face metric
/// probe decides with the SAME rule instead of keeping a copy.
#[must_use]
pub fn face_serves_real_style(face: &fontdb::FaceInfo, style: Style, stretch: Stretch) -> bool {
    face.post_script_name.contains("Emoji") || (face.style == style && face.stretch == stretch)
}

/// Whether the family `attrs` names ships a face that serves `attrs`' style and
/// stretch for real ([`face_serves_real_style`]), i.e. whether `attrs` can be served
/// by the font the caller actually selected without any synthesis.
///
/// This is the guard every attrs MODIFICATION must pass before it is applied.
/// cosmic-text 0.19 no longer filters faces on style or stretch: it ranks them
/// (`FontSystem::get_font_matches`, `font/system.rs:359-418`, with fontdb's
/// `db.query` best match moved to the front) and its primary pick
/// (`FontFallbackIter::default_font_match_key`, `font/fallback/mod.rs:279-287`)
/// takes the first face OF THE FAMILY at the requested weight, whatever its style.
/// Setting a style the selected family does not ship therefore keeps its upright
/// face and marks every glyph `CacheKeyFlags::FAKE_ITALIC`
/// (`shape.rs:616-626`) — a bitmap skew the renderer strips
/// (`glyph_blit::raster_physical`), so the run would silently render upright. The
/// renderer instead synthesizes ITS OWN faux italic when this answers `false`.
///
/// The family condition is NOT optional: [`face_serves_real_style`] keeps the
/// emoji exemption, and the bundled base ships `12-NotoEmoji-Regular`
/// (`fonts/ui/ext`), so a database-wide check would pass for ANY attrs.
///
/// Weight is deliberately NOT part of the predicate; it has its own guard,
/// [`family_has_face_of_requested_weight`].
///
/// Public (re-exported from the crate root) so out-of-crate render harnesses that
/// build their own `FontSystem` — today the `examples/text_render_test.rs` example — can apply the
/// SAME guard instead of re-deriving these matching subtleties.
#[must_use]
pub fn family_has_matching_face(font_system: &FontSystem, attrs: &Attrs<'_>) -> bool {
    let db = font_system.db();
    let family_name = db.family_name(&attrs.family);
    db.faces().any(|face| {
        face_serves_real_style(face, attrs.style, attrs.stretch)
            && face
                .families
                .iter()
                .any(|(name, _)| name.as_str() == family_name)
    })
}

/// Whether the family `attrs` names ships a face of EXACTLY the weight `attrs`
/// requests, i.e. whether a real-weight request can be served by the caller's own font.
///
/// The weight analog of [`family_has_matching_face`]. cosmic-text's PRIMARY face
/// pick requires `font_weight_diff == 0` (or a variable `wght` axis covering the
/// weight) (`FontFallbackIter::default_font_match_key`, `font/fallback/mod.rs:279-287`)
/// and does not rank down inside the family, and the script/common fallback passes
/// filter candidates the same way (`font_match_keys_iter(false)`,
/// `fallback/mod.rs:299-303`). So asking for a weight the selected family does not
/// ship costs twice:
/// - the run jumps to whatever OTHER family happens to have a face at that exact
///   weight (on the bundled base: `Noto Sans Bold`), i.e. a different typeface;
/// - every fallback font of the bundle is a `Weight::NORMAL` face, so the script
///   chains become unreachable for that run and the rare planes render as tofu.
///
/// Both are silent. The renderer therefore asks this before putting `Weight::BOLD`
/// into the attrs and synthesizes faux bold instead when the answer is `false`
/// (`pipeline::faux::synthesized_bold_params`).
///
/// The face must also pass [`face_serves_real_style`] (the selected face's own
/// style and stretch), and the family condition is required for the same reason as
/// in [`family_has_matching_face`]: the emoji exemption.
///
/// Public (re-exported from the crate root) so out-of-crate render harnesses that
/// build their own `FontSystem` can apply the same rule as production.
#[must_use]
pub fn family_has_face_of_requested_weight(font_system: &FontSystem, attrs: &Attrs<'_>) -> bool {
    let db = font_system.db();
    let family_name = db.family_name(&attrs.family);
    db.faces().any(|face| {
        face_serves_real_style(face, attrs.style, attrs.stretch)
            && face.weight == attrs.weight
            && face
                .families
                .iter()
                .any(|(name, _)| name.as_str() == family_name)
    })
}

/// Makes cosmic-text's generic-family matching deterministic on a reused
/// `FontSystem` regardless of pool history. Runs every render (cheap).
///
/// When `selected` has a family name, installs it as ALL five generic default
/// families so `Family::SansSerif`/etc. resolve to the selected font. When it has
/// NO family name, RESTORES the system's pristine defaults (captured at creation
/// in `font_cache`) so matching falls back to what a fresh `FontSystem` would use
/// instead of a prior render's family that still lingers in the reused db.
///
/// Every [`load_font_content`] calls it for the face it loaded, so a render that
/// loads inline fonts after its selected font calls it AGAIN for the selected
/// face once the last inline font is loaded (`pipeline::render_text_pass_in`);
/// otherwise the generics would name the last inline font's family.
pub(crate) fn apply_default_families(
    font_system: &mut FontSystem,
    font_cache: &FontFaceCache,
    selected: &RegisteredFontFace,
) {
    if let Some(family) = selected.family_name.as_ref() {
        let db = font_system.db_mut();
        db.set_sans_serif_family(family.clone());
        db.set_serif_family(family.clone());
        db.set_monospace_family(family.clone());
        db.set_cursive_family(family.clone());
        db.set_fantasy_family(family.clone());
    } else {
        // No family name: a prior render's family may still be set as the
        // generic defaults on this reused system. Restore the pristine defaults
        // so identical params render identically regardless of pool history.
        font_cache.restore_pristine_defaults(font_system);
    }
}

#[must_use]
pub fn normalize_inline_font_label(label: &str) -> String {
    label.trim().to_ascii_lowercase()
}

/// Builds the inline-font registry for the requested labels, resolving each one
/// through the caller-supplied `fonts` provider and loading its content through
/// the shared `font_cache` so a reused `FontSystem` does not re-register duplicate
/// faces. Unknown names and load failures become warnings, not errors. When render
/// admission refuses a font (`FontFaceCache::render_rejected`), the build stops at
/// once and the caller must abandon the render (the lease reruns it).
///
/// The render calls it right after loading its selected font, with every label of
/// the PARSED text, before any font-dependent decision; each load re-points the
/// generic default families, so the caller re-applies the selected face's
/// afterwards ([`apply_default_families`]).
pub fn build_inline_font_registry(
    font_system: &mut FontSystem,
    font_cache: &mut FontFaceCache,
    fonts: &dyn FontProvider,
    requested_labels: &[String],
) -> InlineFontRegistryBuild {
    let requested_labels = requested_labels
        .iter()
        .map(|label| normalize_inline_font_label(label))
        .collect::<BTreeSet<_>>();
    if requested_labels.is_empty() {
        return InlineFontRegistryBuild::default();
    }

    let mut build = InlineFontRegistryBuild::default();
    for label in requested_labels {
        let Some(content) = fonts.resolve(&label) else {
            build.warnings.push(format!(
                "render_next inline style tag requested unknown font name '{label}'"
            ));
            continue;
        };

        match load_font_content(font_system, font_cache, &content, content.face_index) {
            // Render admission refused this font: the render is discarded and rerun
            // on another system, so stop loading (`font_system_pool.rs`).
            Err(_) if font_cache.render_rejected() => return build,
            Ok(face) => {
                // Strictly after the load: the face ids the overrides are keyed by
                // only exist in the cache once the bytes are registered.
                build.custom_kerning.record(font_cache, &content);
                build.registry.insert(label, face);
            }
            Err(error) => build.warnings.push(format!(
                "render_next failed to load inline font '{label}': {error}"
            )),
        }
    }

    build
}

#[cfg(test)]
mod tests {
    use super::{
        EllipsisLigatureMode, RegisteredFontFace, apply_default_families, face_serves_real_style,
        family_has_face_of_requested_weight, family_has_matching_face, load_font_content,
    };
    use crate::font_base;
    use crate::font_ligature_patch::test_fixture;
    use crate::font_provider::{FontContent, font_content_id};
    use crate::font_system_pool::FontFaceCache;
    use cosmic_text::{Attrs, Family, FontSystem, Metrics, Stretch, Style, Weight, fontdb};
    use std::path::PathBuf;
    use std::sync::Arc;

    /// Builds a `RegisteredFontFace` carrying only the given family name (no
    /// explicit style/weight/stretch), matching the metadata shape used on the
    /// no-attribute paths.
    fn face_with_family(family: Option<&str>) -> RegisteredFontFace {
        RegisteredFontFace {
            family_name: family.map(str::to_string),
            style: None,
            weight: None,
            stretch: None,
        }
    }

    #[test]
    fn apply_default_families_sets_named_and_restores_pristine() {
        // Built exactly like a pooled system (bundled base, no OS font scan), so the
        // captured pristine defaults are the ones production actually restores.
        let mut system = font_base::new_render_font_system();
        // Capture the pristine defaults the FRESH system uses, exactly as a
        // pooled system does at creation time.
        let cache = FontFaceCache::for_system(&system);
        let pristine_sans = system.db().family_name(&Family::SansSerif).to_string();
        let pristine_serif = system.db().family_name(&Family::Serif).to_string();
        let pristine_mono = system.db().family_name(&Family::Monospace).to_string();
        let pristine_cursive = system.db().family_name(&Family::Cursive).to_string();
        let pristine_fantasy = system.db().family_name(&Family::Fantasy).to_string();
        assert!(
            !pristine_sans.is_empty(),
            "a fresh FontSystem must expose a non-empty sans-serif default"
        );

        // Some(family): every generic default becomes that family.
        let named = face_with_family(Some("Ms Determinism Test Family"));
        apply_default_families(&mut system, &cache, &named);
        for family in [
            Family::SansSerif,
            Family::Serif,
            Family::Monospace,
            Family::Cursive,
            Family::Fantasy,
        ] {
            assert_eq!(
                system.db().family_name(&family),
                "Ms Determinism Test Family",
                "a named face must install its family as every generic default"
            );
        }

        // None: the pristine defaults are restored, undoing the prior render's
        // family so a nameless face matches fresh-system behavior.
        let nameless = face_with_family(None);
        apply_default_families(&mut system, &cache, &nameless);
        assert_eq!(
            system.db().family_name(&Family::SansSerif),
            pristine_sans,
            "a nameless face must restore the pristine sans-serif default"
        );
        assert_eq!(system.db().family_name(&Family::Serif), pristine_serif);
        assert_eq!(system.db().family_name(&Family::Monospace), pristine_mono);
        assert_eq!(system.db().family_name(&Family::Cursive), pristine_cursive);
        assert_eq!(system.db().family_name(&Family::Fantasy), pristine_fantasy);
    }

    /// The upright-only test fixture, the same one the pipeline/pool tests use.
    fn fixture_font_path() -> PathBuf {
        crate::test_fixtures::caller_font_path()
    }

    /// Builds a render `FontSystem` with the upright-only fixture registered as
    /// the selected font, and returns it with that face's base attrs metadata.
    fn system_with_fixture() -> Option<(FontSystem, RegisteredFontFace)> {
        let path = fixture_font_path();
        let bytes = std::fs::read(path).ok()?;
        let content_id = font_content_id(&bytes);
        let content = FontContent {
            name: "fixture".to_string(),
            original_name: "fixture".to_string(),
            data: Arc::new(bytes),
            face_index: 0,
            content_id,
            custom_kerning: None,
        };
        let mut system = font_base::new_render_font_system();
        let mut cache = FontFaceCache::for_system(&system);
        let face = load_font_content(&mut system, &mut cache, &content, 0).ok()?;
        Some((system, face))
    }

    #[test]
    fn base_attrs_of_the_selected_face_always_match_it() {
        let Some((system, face)) = system_with_fixture() else {
            eprintln!("skipping base_attrs_of_the_selected_face_always_match_it: fixture missing");
            return;
        };
        let attrs = face.apply_to_attrs(Attrs::new().metrics(Metrics::new(32.0, 32.0)));
        assert!(
            family_has_matching_face(&system, &attrs),
            "the selected face must always satisfy its own base attrs"
        );

        // Why STRETCH can never empty the match set the way STYLE does, recorded
        // here rather than in prose: `stretch` is only ever copied FROM a
        // registered face (`RegisteredFontFace::apply_to_attrs`, and the inline
        // `<font=...>` branch of `apply_inline_style_to_attrs`), never
        // synthesized, so the face that supplied it always matches it back. The
        // renderer has no "force condensed" flag that could make attrs ask for a
        // stretch nobody ships — unlike `force_italic`, which asks for a style
        // out of thin air. Asserted both ways below.
        assert_eq!(
            attrs.stretch,
            face.stretch.unwrap_or(Stretch::Normal),
            "base attrs must carry exactly the selected face's own stretch"
        );
        let condensed = attrs.clone().stretch(Stretch::Condensed);
        assert!(
            !family_has_matching_face(&system, &condensed),
            "a stretch nobody ships would be unserviceable — no code path may request one"
        );
    }

    /// Face ids of every face in `system` declaring `family`.
    fn face_ids_of_family(system: &FontSystem, family: &str) -> Vec<fontdb::ID> {
        system
            .db()
            .faces()
            .filter(|face| face.families.iter().any(|(name, _)| name == family))
            .map(|face| face.id)
            .collect()
    }

    /// A font the caller selected must WIN `Family::Name` matching over a bundled
    /// face that declares the same family.
    ///
    /// The scenario is a user importing their own copy of one of the ~40 bundled
    /// families (a newer "Noto Sans" with different metrics, say). The panel resolves
    /// their file and the loader registers it, but cosmic-text picks the first
    /// `weight_diff == 0` face of the family in ID ORDER and the base is registered
    /// first — so before the displacement the render silently used the bundled face,
    /// with no warning and no taint. Regression guard for that.
    #[test]
    fn a_selected_font_wins_over_the_bundled_face_of_the_same_family() {
        let Some(shipped) = font_base::test_bundle::stack() else {
            eprintln!(
                "skipping a_selected_font_wins_over_the_bundled_face_of_the_same_family: fonts/ui \
                 is not present next to this checkout"
            );
            return;
        };
        let Some(bundled_font) = shipped.core.first() else {
            eprintln!("skipping: the shipped core tier is empty");
            return;
        };
        let Ok(bytes) = std::fs::read(&bundled_font.path) else {
            eprintln!("skipping: {} is unreadable", bundled_font.path.display());
            return;
        };
        let mut system =
            font_base::test_bundle::font_system().expect("the shipped stack was just resolved");
        let mut cache = FontFaceCache::for_system(&system);

        let family = bundled_font.family_name;
        let bundled_ids = face_ids_of_family(&system, family);
        assert!(
            !bundled_ids.is_empty(),
            "the bundle must ship at least one '{family}' face for this test to mean anything"
        );

        // The user's OWN copy: the same file read fresh, so the bytes are not the
        // resident `'static` buffer and the resident short-circuit cannot fire.
        let content_id = font_content_id(&bytes);
        let content = FontContent {
            name: "user-copy".to_string(),
            original_name: "user-copy".to_string(),
            data: Arc::new(bytes),
            face_index: 0,
            content_id,
            custom_kerning: None,
        };
        let selected = load_font_content(&mut system, &mut cache, &content, 0)
            .expect("the user's own copy must load");
        assert_eq!(
            selected.family_name.as_deref(),
            Some(family),
            "the fixture for this test must declare the bundled family"
        );

        for id in &bundled_ids {
            assert!(
                system.db().face(*id).is_none(),
                "the bundled '{family}' face must be gone from this render's database"
            );
        }
        let remaining = face_ids_of_family(&system, family);
        let caller_ids = cache
            .loaded_ids(content_id)
            .expect("the caller's font was just registered")
            .to_vec();
        assert_eq!(
            remaining, caller_ids,
            "only the caller's own faces may answer to '{family}' afterwards"
        );

        // The system now differs from the base it was cloned from, so it must never
        // serve another render.
        assert!(
            cache.is_tainted(),
            "a system whose bundled faces were displaced must be dropped, not pooled"
        );
    }

    /// The displacement must be surgical: a caller font that shares no family name
    /// with the bundle leaves the base intact and the system reusable.
    #[test]
    fn an_unrelated_caller_font_displaces_nothing() {
        let Some(shipped) = font_base::test_bundle::stack() else {
            eprintln!(
                "skipping an_unrelated_caller_font_displaces_nothing: fonts/ui is not present \
                 next to this checkout"
            );
            return;
        };
        let Ok(bytes) = std::fs::read(fixture_font_path()) else {
            eprintln!("skipping an_unrelated_caller_font_displaces_nothing: fixture missing");
            return;
        };
        let mut system =
            font_base::test_bundle::font_system().expect("the shipped stack was just resolved");
        let mut cache = FontFaceCache::for_system(&system);
        let content_id = font_content_id(&bytes);
        let content = FontContent {
            name: "fixture".to_string(),
            original_name: "fixture".to_string(),
            data: Arc::new(bytes),
            face_index: 0,
            content_id,
            custom_kerning: None,
        };

        load_font_content(&mut system, &mut cache, &content, 0).expect("fixture must load");

        assert_eq!(
            system.db().len(),
            shipped.file_count() + 1,
            "an unrelated font must only ADD its own face"
        );
        assert!(
            !cache.is_tainted(),
            "an unrelated font must leave the pooled system reusable"
        );
    }

    /// The weight guard must answer for the family the caller actually selected.
    #[test]
    fn a_family_without_a_bold_face_reports_no_bold_weight() {
        let Some((system, face)) = system_with_fixture() else {
            eprintln!("skipping a_family_without_a_bold_face_reports_no_bold_weight: fixture missing");
            return;
        };
        let attrs = face.apply_to_attrs(Attrs::new().metrics(Metrics::new(32.0, 32.0)));
        assert!(
            family_has_face_of_requested_weight(&system, &attrs),
            "the selected face must satisfy its own weight"
        );
        assert!(
            !family_has_face_of_requested_weight(&system, &attrs.clone().weight(Weight::BOLD)),
            "a family with no Bold file must not report a bold face"
        );
    }

    /// A family that DOES ship the requested weight must keep its real face — the
    /// guard must not degrade a legitimate bold request.
    #[test]
    fn a_family_with_a_bold_face_reports_the_bold_weight() {
        let Some(system) = font_base::test_bundle::font_system() else {
            eprintln!(
                "skipping a_family_with_a_bold_face_reports_the_bold_weight: fonts/ui is not \
                 present next to this checkout"
            );
            return;
        };
        // The bundle ships `bold/00-NotoSans-Bold.ttf` next to the regular face, so
        // "Noto Sans" is exactly the family that must NOT be degraded.
        let attrs = Attrs::new()
            .metrics(Metrics::new(32.0, 32.0))
            .family(Family::Name("Noto Sans"));
        assert!(
            family_has_face_of_requested_weight(&system, &attrs.clone().weight(Weight::BOLD)),
            "the bundled bold tier must satisfy a real bold request on its own family"
        );
    }

    /// End-to-end reason the bold guard exists: a REAL bold request on a family
    /// without a Bold file does not merely change typeface, it makes the whole
    /// script fallback chain unreachable for that run.
    ///
    /// Both halves are asserted against the SHIPPED bundle: at the weight the
    /// renderer keeps after degrading (the selected face's own 400) a rare Han
    /// ideograph reaches the rare-plane chain; at `Weight::BOLD` it cannot, because
    /// the script pass admits only `font_weight_diff == 0` candidates and every
    /// bundled fallback face is a 400 one.
    #[test]
    fn a_bold_request_on_a_boldless_family_would_lose_the_script_chain() {
        let Ok(bytes) = std::fs::read(fixture_font_path()) else {
            eprintln!(
                "skipping a_bold_request_on_a_boldless_family_would_lose_the_script_chain: \
                 fixture missing"
            );
            return;
        };
        let Some(mut system) = font_base::test_bundle::font_system() else {
            eprintln!(
                "skipping a_bold_request_on_a_boldless_family_would_lose_the_script_chain: \
                 fonts/ui is not present next to this checkout"
            );
            return;
        };
        let mut cache = FontFaceCache::for_system(&system);
        let content_id = font_content_id(&bytes);
        let content = FontContent {
            name: "fixture".to_string(),
            original_name: "fixture".to_string(),
            data: Arc::new(bytes),
            face_index: 0,
            content_id,
            custom_kerning: None,
        };
        let face = load_font_content(&mut system, &mut cache, &content, 0)
            .expect("the fixture must load into a bundle-backed system");
        let attrs = face.apply_to_attrs(Attrs::new().metrics(Metrics::new(32.0, 32.0)));

        assert!(
            !family_has_face_of_requested_weight(&system, &attrs.clone().weight(Weight::BOLD)),
            "the fixture family ships no Bold face, so the renderer must degrade the request"
        );

        // A CJK Extension F ideograph: only the rare-plane fonts cover it.
        let rare = '\u{2CEA1}'.to_string();
        let kept = font_base::test_bundle::shaped_glyphs(&mut system, &rare, &attrs);
        assert!(
            kept.iter().all(|(glyph_id, _)| *glyph_id != 0),
            "at the kept weight the rare ideograph must reach the script chain, got {kept:?}"
        );

        let real_bold = font_base::test_bundle::shaped_glyphs(
            &mut system,
            &rare,
            &attrs.clone().weight(Weight::BOLD),
        );
        assert!(
            real_bold.iter().any(|(glyph_id, _)| *glyph_id == 0),
            "the avoided outcome changed: a real bold request now reaches the script chain \
             ({real_bold:?}); re-check `pipeline::faux::synthesized_bold_params`"
        );
    }

    #[test]
    fn a_real_italic_request_is_unserviceable_on_an_upright_only_family() {
        let Some((system, face)) = system_with_fixture() else {
            eprintln!(
                "skipping a_real_italic_request_is_unserviceable_on_an_upright_only_family: \
                 fixture missing"
            );
            return;
        };
        let attrs = face.apply_to_attrs(Attrs::new().metrics(Metrics::new(32.0, 32.0)));
        assert!(
            !family_has_matching_face(&system, &attrs.clone().style(Style::Italic)),
            "an upright-only family must not report an italic face"
        );
    }

    /// The naive guard — "some face in the database serves the style" — is NOT
    /// enough, because [`face_serves_real_style`] keeps the emoji exemption (any
    /// face whose PostScript name contains "Emoji") and the bundled base ships
    /// `12-NotoEmoji-Regular`. Without the family condition the italic request
    /// above would look serviceable. Reads the repository bundle directly, because
    /// a test binary's working directory never resolves `ms_fonts::stack()`.
    #[test]
    fn the_real_style_rule_keeps_the_emoji_exemption() {
        let emoji_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fonts/ui/ext/12-NotoEmoji-Regular.ttf");
        let Ok(emoji_bytes) = std::fs::read(&emoji_path) else {
            eprintln!(
                "skipping the_real_style_rule_keeps_the_emoji_exemption: {} \
                 is not present next to this checkout",
                emoji_path.display()
            );
            return;
        };
        let Some((mut system, face)) = system_with_fixture() else {
            eprintln!("skipping the_real_style_rule_keeps_the_emoji_exemption: fixture missing");
            return;
        };
        let ids = system
            .db_mut()
            .load_font_source(fontdb::Source::Binary(Arc::new(emoji_bytes)));
        assert!(!ids.is_empty(), "the bundled emoji font must parse");

        let italic = face
            .apply_to_attrs(Attrs::new().metrics(Metrics::new(32.0, 32.0)))
            .style(Style::Italic);
        let emoji_face = ids
            .iter()
            .find_map(|id| system.db().face(*id))
            .expect("a face id the database just returned resolves");
        assert_eq!(emoji_face.style, Style::Normal, "the bundled emoji face is upright");
        assert!(
            face_serves_real_style(emoji_face, Style::Italic, italic.stretch),
            "the emoji face passes the real-style rule for ANY style"
        );
        assert!(
            !family_has_matching_face(&system, &italic),
            "the family condition must still reject the request the selected font cannot serve"
        );
    }

    /// Builds a face record with the given style and stretch for the predicate tests.
    fn face_info(post_script_name: &str, style: Style, stretch: Stretch) -> fontdb::FaceInfo {
        fontdb::FaceInfo {
            id: fontdb::ID::dummy(),
            source: fontdb::Source::Binary(Arc::new(Vec::<u8>::new())),
            index: 0,
            families: vec![("Probe".to_string(), fontdb::Language::English_UnitedStates)],
            post_script_name: post_script_name.to_string(),
            style,
            weight: Weight::NORMAL,
            stretch,
            monospaced: false,
        }
    }

    #[test]
    fn the_real_style_rule_requires_the_exact_style_and_stretch() {
        let upright = face_info("Probe-Regular", Style::Normal, Stretch::Normal);
        assert!(face_serves_real_style(&upright, Style::Normal, Stretch::Normal));
        assert!(!face_serves_real_style(&upright, Style::Italic, Stretch::Normal));
        assert!(!face_serves_real_style(&upright, Style::Oblique, Stretch::Normal));
        assert!(!face_serves_real_style(&upright, Style::Normal, Stretch::Condensed));

        let italic = face_info("Probe-Italic", Style::Italic, Stretch::Normal);
        assert!(face_serves_real_style(&italic, Style::Italic, Stretch::Normal));
        assert!(
            !face_serves_real_style(&italic, Style::Oblique, Stretch::Normal),
            "italic and oblique are distinct real styles"
        );
    }

    /// Builds the `FontContent` a provider would hand the loader for `bytes`.
    fn content_over(name: &str, bytes: Vec<u8>) -> FontContent {
        let content_id = font_content_id(&bytes);
        FontContent {
            name: name.to_string(),
            original_name: name.to_string(),
            data: Arc::new(bytes),
            face_index: 0,
            content_id,
            custom_kerning: None,
        }
    }

    /// Loads `content` into a fresh render system of `mode` and returns the
    /// system together with the attrs of the registered face.
    fn system_with(
        mode: EllipsisLigatureMode,
        content: &FontContent,
    ) -> (FontSystem, RegisteredFontFace) {
        let mut system = font_base::new_render_font_system();
        let mut cache = FontFaceCache::for_system(&system).with_ellipsis_mode(mode);
        let face = load_font_content(&mut system, &mut cache, content, 0)
            .expect("the test content must load");
        (system, face)
    }

    /// Number of glyphs `text` shapes to with the caller's own face.
    fn shaped_len(system: &mut FontSystem, face: &RegisteredFontFace, text: &str) -> usize {
        let attrs = face.apply_to_attrs(Attrs::new().metrics(Metrics::new(32.0, 32.0)));
        font_base::test_bundle::shaped_glyphs(system, text, &attrs).len()
    }

    /// The whole point of `force_remove_ellipsis_glyph`: with the patch on, the
    /// three periods the pipeline substituted for `…` must SURVIVE as three
    /// glyphs — and nothing else about the font may change.
    #[test]
    fn the_ellipsis_patch_removes_only_the_ellipsis_ligature() {
        let content = content_over("ellipsis-fixture", test_fixture::bytes());

        let (mut patched, patched_face) = system_with(EllipsisLigatureMode::Remove, &content);
        assert_eq!(
            shaped_len(&mut patched, &patched_face, "..."),
            3,
            "the patched font must not fuse three periods back into the ellipsis glyph"
        );
        assert_eq!(
            shaped_len(&mut patched, &patched_face, ".a"),
            1,
            "the sibling rule in the SAME LigatureSet must survive the offset-array shift"
        );
        assert_eq!(
            shaped_len(&mut patched, &patched_face, "fi"),
            1,
            "a ligature of another LigatureSet must be untouched"
        );
        assert_eq!(
            shaped_len(&mut patched, &patched_face, "\u{2026}"),
            1,
            "a literal ellipsis reaches its glyph through cmap and must still render"
        );

        // Same font, unpatched: the rule the feature exists for is really there.
        let (mut kept, kept_face) = system_with(EllipsisLigatureMode::Keep, &content);
        assert_eq!(
            shaped_len(&mut kept, &kept_face, "..."),
            1,
            "without the patch the fixture's liga rule must fuse the periods"
        );
    }

    /// The patch must not disturb a REAL shipped font: `00-NotoSans-Regular.ttf`
    /// carries 691 ligatures (including `fi` in `liga`) and none of them outputs
    /// the ellipsis, so shaping must be identical in both modes.
    #[test]
    fn the_bundled_noto_sans_keeps_its_ligatures_under_the_patch() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fonts/ui/core/00-NotoSans-Regular.ttf");
        let Ok(bytes) = std::fs::read(&path) else {
            eprintln!(
                "skipping the_bundled_noto_sans_keeps_its_ligatures_under_the_patch: {} is not \
                 present next to this checkout",
                path.display()
            );
            return;
        };
        // A caller's OWN copy of the file (read fresh), so the resident
        // short-circuit cannot fire and the loader really registers bytes.
        let content = content_over("noto-sans-copy", bytes);

        for text in ["fi", "...", "\u{2026}"] {
            let (mut kept, kept_face) = system_with(EllipsisLigatureMode::Keep, &content);
            let (mut patched, patched_face) = system_with(EllipsisLigatureMode::Remove, &content);
            assert_eq!(
                shaped_len(&mut patched, &patched_face, text),
                shaped_len(&mut kept, &kept_face, text),
                "'{text}' must shape identically in both modes on a font with no ellipsis ligature"
            );
        }
        let (mut patched, patched_face) = system_with(EllipsisLigatureMode::Remove, &content);
        assert_eq!(
            shaped_len(&mut patched, &patched_face, "fi"),
            1,
            "the `fi` ligature of the bundled Noto Sans must still apply after the patch"
        );
    }

    /// The dedup contract must hold in the patched partition too: the patch runs
    /// on the first load only, and a second load of the same content reuses the
    /// face already in the database.
    #[test]
    fn reloading_a_patched_content_adds_no_second_face() {
        let content = content_over("ellipsis-fixture", test_fixture::bytes());
        let mut system = font_base::new_render_font_system();
        let mut cache =
            FontFaceCache::for_system(&system).with_ellipsis_mode(EllipsisLigatureMode::Remove);

        let first = load_font_content(&mut system, &mut cache, &content, 0)
            .expect("the fixture must load into a patched system");
        let faces_after_first = system.db().len();
        assert_eq!(cache.distinct_file_count(), 1);

        let second = load_font_content(&mut system, &mut cache, &content, 0)
            .expect("the second load must hit the cache");
        assert_eq!(
            system.db().len(),
            faces_after_first,
            "a cached patched content must not be registered a second time"
        );
        assert_eq!(
            cache.distinct_file_count(),
            1,
            "the patched face is still keyed by the ORIGINAL content id"
        );
        assert_eq!(first.family_name, second.family_name);
        assert!(
            !cache.is_tainted(),
            "loading one font twice must leave the system reusable"
        );
    }

    /// The map is a FACE -> table index, so one face can carry exactly one table.
    /// Two fonts colliding on a face would otherwise leave the render depending on
    /// map iteration order; the binding must be the LAST one written, deterministically,
    /// and a warning (not a silent swap) is what tells the user it happened.
    #[test]
    fn one_face_keeps_exactly_one_kerning_table() {
        use super::CustomKerningMap;
        use crate::font_provider::CustomKerningTable;

        let face = fontdb::ID::dummy();
        let first = Arc::new(CustomKerningTable::from_pairs([('A', 'V', -40.0)]));
        let second = Arc::new(CustomKerningTable::from_pairs([('A', 'V', 70.0)]));

        let mut map = CustomKerningMap::default();
        map.insert(face, Arc::clone(&first), "first font");
        assert_eq!(
            map.table_for(face).and_then(|table| table.delta_per_mille('A', 'V')),
            Some(-40.0)
        );

        // A conflicting rebinding: the later table wins, and it wins the same way
        // every run (this is what the warning reports rather than hides).
        map.insert(face, Arc::clone(&second), "second font");
        assert_eq!(
            map.table_for(face).and_then(|table| table.delta_per_mille('A', 'V')),
            Some(70.0),
            "a conflicting rebinding must resolve to the LAST table, not to chance"
        );

        // The normal case — the SAME font resolved twice (selected font plus an
        // inline `<font=...>` naming it) — must be inert.
        map.insert(face, Arc::clone(&second), "second font");
        assert_eq!(
            map.table_for(face).and_then(|table| table.delta_per_mille('A', 'V')),
            Some(70.0)
        );

        // `merge` is the inline-font pass folding into the selected font's map and
        // must obey exactly the same rule.
        let mut inline = CustomKerningMap::default();
        inline.insert(face, Arc::clone(&first), "inline font");
        map.merge(inline);
        assert_eq!(
            map.table_for(face).and_then(|table| table.delta_per_mille('A', 'V')),
            Some(-40.0),
            "merge must bind the merged-in table, like any other write"
        );
        assert!(map.has_table(face));
    }
}
