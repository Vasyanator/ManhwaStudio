/*
File: crates/ms-widgets/src/spellchecked_line.rs

Purpose:
`egui::TextEdit` с фоновой проверкой орфографии по Hunspell-совместимым
словарям и подчёркиванием некорректных слов. Доступен в двух режимах:
`multiline` (растёт по тексту) и `singleline` (ровно одна строка, `Enter`
не вставляет перевод строки) — layouter у них общий.

Main responsibilities:
- оборачивать стандартный `TextEdit` без блокировки GUI-потока;
- загружать все словари из папки `spell_check` и автоматически докачивать
  словарь ДЛЯ ЯЗЫКА ВЁРСТКИ (`ms_text_util::language::text_language`) при его
  отсутствии, по одному разу на язык;
- кэшировать проверки слов и отправлять новые слова в background worker;
- подчёркивать слова с ошибками через custom layouter.

Key structures:
- `SpellcheckedTextEdit`
- `SpellcheckService`
- `DictionarySpec` / `dictionary_spec` — таблица «язык вёрстки → словарь»
  (on-disk stem + `.aff`/`.dic` pinned to an upstream commit with size + sha256).

Notes:
- Проверка использует pure-Rust crate `zspell`, совместимый с Hunspell
  словарями `.aff` + `.dic`.
- Словари читаются из app-local папки `spell_check`; GUI-поток не делает
  файловых и сетевых операций.
- Downloads use `ms_download::fetch_verified` with the pinned size + sha256 (retry,
  `Range` resume from `<file>.part`, timeouts; a mismatching body is discarded and
  never published) and publish each file by fsync + rename + directory fsync, `.dic`
  last; no cancel, because the worker lives for the whole process. Files already on
  disk are not re-verified: the folder also holds user-supplied dictionaries.
- Активный словарь следует за ЯЗЫКОМ ВЁРСТКИ (как переносы и покрытие шрифта), а
  не за языком интерфейса. Воркер сравнивает `text_language()` каждый батч
  (паттерн `panel/facade.rs`) и докачивает словарь нового языка. Скачивание
  идёт по одному разу на язык (`download_attempted: HashSet<TextLanguage>`),
  чтобы неудача одного языка не блокировала другой.
- Сопоставление по СЛОВУ: language-first, script-second. Слово в письменности
  активного языка судит ТОЛЬКО словарь этого языка (иначе оставшийся на диске
  `uk_UA` молча принял бы украинское написание в русской главе). Слово другой
  письменности судит любой словарь этой письменности — так работает смешанный
  текст (кириллическое имя в испанской главе). Если словаря активного языка нет,
  его слова остаются НЕ подчёркнутыми, а не судятся соседним словарём.
- Кэш проверок ключуется языком вёрстки (`SpellCacheKey.language`) и полностью
  очищается при смене набора загруженных словарей, чтобы вердикт, вынесенный при
  одном языке, не переживал переключение.
- Пользовательские исключения объединяют app-global `custom.dic` и project-local
  список из `settings.json`.
- The title `settings.json` is read, probed and updated ONLY through `ms_docstore`
  (`read_value`, `signature`, serialized `update` that edits only
  `canvas.project_custom_spellcheck_words`); `.aff`/`.dic` files stay plain files.
- Android touch text selection (egui fork) is on by default; a caller whose field opens its own
  long-press menu while unfocused opts out with `touch_select_when_unfocused(false)`.
- A caller that needs a genuinely one-line value picks `singleline`, never
  `multiline().desired_rows(1)` (`desired_rows` only sets a multiline field's
  initial height).
*/

use ms_text_util::language::{TextLanguage, text_language};
use ms_log::runtime_log;
use egui::epaint::text::{LayoutJob, TextFormat};
use egui::text_edit::TextEditOutput;
use egui::{Align, Color32, Id, Response, Stroke, TextBuffer, TextEdit, Ui, Widget};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::Hash;
use ms_thread as thread;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use web_time::Duration;
use zspell::Dictionary;

const CUSTOM_DICTIONARY_STEM: &str = "custom";
const CUSTOM_AFF_CONTENT: &str = "SET UTF-8\n";
const PROJECT_CUSTOM_WORDS_KEY: &str = "project_custom_spellcheck_words";

static SPELLCHECK_SERVICE_INSTANCE: OnceLock<SpellcheckService> = OnceLock::new();
static PROJECT_SPELLCHECK_SETTINGS_FILE: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static SPELLCHECK_CUSTOM_WORDS_SERVICE: OnceLock<SpellcheckCustomWordsService> = OnceLock::new();
static SPELLCHECK_WORDS_REVISION: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
enum ScriptGroup {
    Latin,
    Cyrillic,
}

/// One pinned upstream dictionary file: its raw URL at a fixed commit and the exact
/// size and lowercase sha256 of its bytes there. A download is published only when it
/// matches both (`ms_download::Expected::SizeSha256`).
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
struct PinnedDictionaryFile<'a> {
    url: &'a str,
    size: u64,
    sha256: &'a str,
}

/// Provenance of one language's Hunspell dictionary.
///
/// `stem` is OUR on-disk file stem (`<stem>.aff` + `<stem>.dic`), chosen by this
/// module and independent of the upstream filename. It must keep
/// `infer_script_group` correct (a stem typo would silently disable checking for
/// that language); the unit tests enforce this. `aff`/`dic` are the upstream files
/// pinned to one commit of their repository (both declare `SET UTF-8`; checked when
/// the pins were taken).
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
struct DictionarySpec<'a> {
    stem: &'a str,
    aff: PinnedDictionaryFile<'a>,
    dic: PinnedDictionaryFile<'a>,
}

// Pinned upstream commits (moving a pin: change the commit here AND every size + sha256
// of that source in `dictionary_spec`, recomputed from the files at the new commit).
// Macros, not `const`s, because `concat!` takes only literals.
/// `LibreOffice/dictionaries` at commit `c0865a85eb67dc377f2cf8e8fe2c4fa9e53f0dcb` (`master`, 2026-11-12).
macro_rules! libreoffice_dictionaries_base {
    () => {
        "https://raw.githubusercontent.com/LibreOffice/dictionaries/c0865a85eb67dc377f2cf8e8fe2c4fa9e53f0dcb/"
    };
}
/// `wooorm/dictionaries` at commit `8cfea406b505e4d7df52d5a19bce525df98c54ab` (`main`, 2026-11-12).
macro_rules! wooorm_dictionaries_base {
    () => {
        "https://raw.githubusercontent.com/wooorm/dictionaries/8cfea406b505e4d7df52d5a19bce525df98c54ab/dictionaries/"
    };
}

// Upstream dictionary bases. Two are needed:
// - `LibreOffice/dictionaries` is the primary source (UTF-8, official).
// - `wooorm/dictionaries` is used ONLY for `fr`, `pl`, and `sl`, and must not be
//   "fixed" back to LibreOffice:
//     * `fr`: the LibreOffice dictionaries repo has NO `fr_FR` directory at all
//       (French ships as a separate extension), so there is nothing to point at.
//     * `pl` / `sl`: LibreOffice's `pl_PL.aff` / `sl_SI.aff` declare
//       `SET ISO8859-2`. This module reads dictionary bodies with
//       `read_to_string`, which rejects non-UTF-8 bytes, so those files cannot be
//       loaded as-is. The wooorm copies declare `SET UTF-8`.

/// Returns the dictionary provenance for `language`. Pure and total: an
/// exhaustive `match` maps every `TextLanguage` to a spec with a unique on-disk
/// stem and commit-pinned https `.aff`/`.dic` files with their size and sha256.
/// Never panics. The unit tests assert totality, stem uniqueness, URL shape, pin
/// shape, and stem→script agreement.
fn dictionary_spec(language: TextLanguage) -> DictionarySpec<'static> {
    // One entry: `$base` is a pinned-base macro, `$path` the repo-relative path without
    // extension, then the `.aff` and `.dic` size + sha256 at that commit.
    macro_rules! pinned {
        ($base:ident, $stem:literal, $path:literal, $aff_size:literal, $aff_sha:literal, $dic_size:literal, $dic_sha:literal) => {
            DictionarySpec {
                stem: $stem,
                aff: PinnedDictionaryFile { url: concat!($base!(), $path, ".aff"), size: $aff_size, sha256: $aff_sha },
                dic: PinnedDictionaryFile { url: concat!($base!(), $path, ".dic"), size: $dic_size, sha256: $dic_sha },
            }
        };
    }
    match language {
        // `ru_RU` stem is kept exactly as-is so existing installs are not re-downloaded.
        TextLanguage::Ru => pinned!(libreoffice_dictionaries_base, "ru_RU", "ru_RU/ru_RU", 71_236, "38ce7d4af78e211e9bafe4bf7e3d6a2c420591136cb738ec6648f8fdf6524cd7", 3_473_191, "f6047416a0204adbecf3a451b874ec8a97ee37e2cbc714466ef04d8dbcc0d6fc"),
        TextLanguage::Uk => pinned!(libreoffice_dictionaries_base, "uk_UA", "uk_UA/uk_UA", 211_759, "2219dd15e9802adebc45722c60943b1472640260491af38dd3e43b07e75585e6", 8_919_324, "2e5a9e67be63bdb089b3459addb5d71113319d13768e277bcae20f3cc1ad5a93"),
        TextLanguage::Be => pinned!(libreoffice_dictionaries_base, "be_BY", "be_BY/be-official", 184_150, "0a7f8246a352e7eea61f88d44a200a277a8a5dd5b06f1d7725f16138d1b751c1", 10_607_006, "86237db80ddf5dc68d4319abed4de709a2096835042b332cf323207c13e869cd"),
        TextLanguage::Sr => pinned!(libreoffice_dictionaries_base, "sr_RS", "sr/sr", 901_060, "068bd94a48136ceb577a5a794097024af6ab7fbd82a6f75cad0531cc3bb92e0a", 5_878_745, "48f4590eb63c2337a53c5a3b89b9071a80ee0d13d786c639a66744ce53803c20"),
        TextLanguage::Pl => pinned!(wooorm_dictionaries_base, "pl_PL", "pl/index", 268_824, "de7b54a8fa37562d58b481cf3d87a63e3dcc2d74021f6403eb0e4f5df9ecc225", 4_683_579, "74b6155391025419967c26913541b55b36d58e80b1028037d4a0b8ddcb18d0b7"),
        TextLanguage::Cs => pinned!(libreoffice_dictionaries_base, "cs_CZ", "cs_CZ/cs_CZ", 111_575, "7ecb20620ecd46ebd9c36f3f33e69dd4eda385cba5b2bb4e6bc396d910e297f7", 3_656_362, "d8e8c88c006fdae72dac8c85df11b0c99a773e05a4ab0fcbe92244876668ca74"),
        TextLanguage::Sk => pinned!(libreoffice_dictionaries_base, "sk_SK", "sk_SK/sk_SK", 225_271, "af67bbe8ea9dea74968ec01acd266b3f74177ca087ee6eb7898c576e0aef7a3d", 3_362_212, "3e3dbd5c6af8431a3a47652c69692f3f86d0cd82deb4418e49a057a33ef56063"),
        TextLanguage::Sl => pinned!(wooorm_dictionaries_base, "sl_SI", "sl/index", 15_054, "511043a4f9c64a966599e3d53fa1f4e9a172a87de4a7a0c2cf327098a3a605d1", 3_084_448, "5bac615dbd301ddbefbdaafdae242a89e46605916d77958df22778e770a95b9e"),
        TextLanguage::Hr => pinned!(libreoffice_dictionaries_base, "hr_HR", "hr_HR/hr_HR", 95_802, "b33461b41ec30851f901af70dc44a2be6d3ad90196ff2d5b01e60695d8182465", 731_819, "9c517653968a69389ee240b658b12c9db3ea00ce5415086ab76ade5a725e469d"),
        TextLanguage::Es => pinned!(libreoffice_dictionaries_base, "es_ES", "es/es_ES", 169_202, "e73a9bf8e1383f4986a5dc9e2fbed49371c0c61f511c626d15586bd433c1cad9", 715_989, "6975dddec3d5d2c676069537bc67b4b5f786c65c5d4cf6703a82acf779ac9ec1"),
        TextLanguage::Fr => pinned!(wooorm_dictionaries_base, "fr_FR", "fr/index", 199_870, "05a735d34c912e4e381ff08ee7c747923ccf5cf9dca81d8467982fa1ca51c2b7", 1_229_133, "984e933237bc1224a48f42828233be9b03228260ef67aa8e2bdddcd03a26230d"),
        TextLanguage::Pt => pinned!(libreoffice_dictionaries_base, "pt_PT", "pt_PT/pt_PT", 95_089, "975a209fcc892cb382fa5f34a28c391a39668661ce373ae071287809c5fcae24", 1_485_977, "e29ba2d7aa8a2ad43e9cb46ac6473064b661545c87002aea90e18899d98d3cc9"),
        TextLanguage::En => pinned!(libreoffice_dictionaries_base, "en_US", "en/en_US", 3_205, "e746c882dd6f303c2c46e7452804b9201115a6942cfeb15f18f8edf774d2e24e", 551_762, "f0b1a234bd178bdd01875b2a392a9647f888b8fe879f79c52aae62c2759b3647"),
    }
}

/// Per-word spellcheck cache key.
///
/// Carries the active typesetting `language` in addition to the script `group`
/// and the lowercased `word`. The language field is the cache-invalidation
/// contract: a verdict computed while one language was active is stored under a
/// distinct key from the same word under another language, so switching the
/// typesetting language can never surface a stale verdict (e.g. a word judged as
/// Russian keeping its verdict after a switch to Ukrainian). Per-word *matching*
/// is language-first, script-second (see `evaluate_word`); the language partitions the
/// cache.
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
struct SpellCacheKey {
    language: TextLanguage,
    group: ScriptGroup,
    word: String,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum SpellStatus {
    Pending,
    Correct,
    Incorrect,
    Unsupported,
}

#[derive(Debug, Clone)]
struct SpellRequest(SpellCacheKey);

/// The process-wide spellcheck worker handle and its verdict cache.
///
/// `alive` is `false` when the worker thread could not be spawned, and turns `false`
/// when it ends (a panic; see [`SpellWorkerExit`]): every word then reads
/// `Unsupported` (left unmarked, exactly like a language without a dictionary) instead
/// of staying `Pending` forever.
#[derive(Clone)]
struct SpellcheckService {
    tx: Sender<Vec<SpellRequest>>,
    cache: Arc<Mutex<HashMap<SpellCacheKey, SpellStatus>>>,
    alive: Arc<AtomicBool>,
}

impl SpellcheckService {
    fn global() -> &'static Self {
        SPELLCHECK_SERVICE_INSTANCE.get_or_init(Self::spawn)
    }

    fn spawn() -> Self {
        let cache = Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let worker_cache = Arc::clone(&cache);
        let worker_alive = Arc::clone(&alive);
        // The exit guard is built INSIDE the thread, so it exists only once the worker runs.
        if let Err(err) = thread::Builder::new()
            .name("spellcheck-worker".to_string())
            .spawn(move || spellcheck_worker_loop(SpellWorkerExit { rx: Some(rx), cache: worker_cache, alive: worker_alive }))
        {
            alive.store(false, Ordering::Release);
            runtime_log::log_error(format!(
                "[widgets::spellchecked_line] failed to spawn the spellcheck worker; spellchecking is unavailable for this process (words stay unmarked); error={err}"
            ));
        }
        Self { tx, cache, alive }
    }
}

#[derive(Debug, Clone, Copy)]
enum CustomWordsTarget {
    Global,
    Project,
}

#[derive(Debug, Clone)]
struct SpellcheckCustomWordRequest {
    word: String,
    target: CustomWordsTarget,
}

#[derive(Clone)]
struct SpellcheckCustomWordsService {
    tx: Sender<SpellcheckCustomWordRequest>,
}

impl SpellcheckCustomWordsService {
    fn global() -> &'static Self {
        SPELLCHECK_CUSTOM_WORDS_SERVICE.get_or_init(Self::spawn)
    }

    fn spawn() -> Self {
        let (tx, rx) = mpsc::channel();
        // On a failed spawn the closure (and `rx`) is dropped, so every later `enqueue`
        // fails with "worker is unavailable" and its caller logs the lost word.
        if let Err(err) = thread::Builder::new()
            .name("spellcheck-custom-words-worker".to_string())
            .spawn(move || spellcheck_custom_words_worker_loop(rx))
        {
            runtime_log::log_error(format!(
                "[widgets::spellchecked_line] failed to spawn the custom-words worker; adding spellcheck exceptions is unavailable for this process; error={err}"
            ));
        }
        Self { tx }
    }

    fn enqueue(&self, request: SpellcheckCustomWordRequest) -> Result<(), String> {
        self.tx
            .send(request)
            .map_err(|_| "spellcheck custom words worker is unavailable".to_string())
    }
}

#[derive(Debug)]
struct DictionaryBundle {
    /// On-disk file stem (`ru_RU`, `es_ES`, …). Identifies which language this
    /// bundle belongs to, so `evaluate_word` can prefer the active language's
    /// dictionary over another dictionary of the same script.
    stem: String,
    group: ScriptGroup,
    dictionary: Dictionary,
}

#[derive(Debug)]
struct DictionaryFiles {
    stem: String,
    aff_path: PathBuf,
    dic_path: PathBuf,
}

#[derive(Debug)]
struct SpellcheckWorkerState {
    root_dir: PathBuf,
    project_settings_file: Option<PathBuf>,
    bundles: Vec<DictionaryBundle>,
    custom_words: HashMap<ScriptGroup, HashSet<String>>,
    loaded_signature: Vec<String>,
    /// Languages whose dictionary download has already been attempted this
    /// process. Per-language (not a single boolean) so a failed download of one
    /// language never blocks a later attempt for another.
    download_attempted: HashSet<TextLanguage>,
    /// Typesetting language the worker last ensured a dictionary for. `None`
    /// until the first batch; a change drives an ensure/download of the new
    /// language's dictionary.
    active_language: Option<TextLanguage>,
}

impl SpellcheckWorkerState {
    fn new() -> Self {
        Self {
            root_dir: resolve_spellcheck_dir(),
            project_settings_file: current_project_spellcheck_settings_file(),
            bundles: Vec::new(),
            custom_words: HashMap::new(),
            loaded_signature: Vec::new(),
            download_attempted: HashSet::new(),
            active_language: None,
        }
    }
}

pub struct SpellcheckedTextEdit<'a> {
    text: &'a mut String,
    hint_text: String,
    id: Option<Id>,
    desired_width: Option<f32>,
    desired_rows: usize,
    horizontal_align: Align,
    vertical_align: Align,
    spellcheck_enabled: bool,
    /// Forwarded to the egui fork's `TextEdit::touch_select_when_unfocused` (Android only).
    touch_select_when_unfocused: bool,
    /// `true` -> `egui::TextEdit::multiline`, `false` -> `egui::TextEdit::singleline`.
    /// Chosen by the constructor and never changed afterwards.
    multiline: bool,
}

impl<'a> SpellcheckedTextEdit<'a> {
    /// Multiline spellchecked editor: `Enter` inserts a newline and the field grows with the text.
    ///
    /// `desired_rows` only sets the INITIAL height here; it does not cap growth. Use `singleline`
    /// when the value must stay exactly one line.
    #[must_use]
    pub fn multiline(text: &'a mut String) -> Self {
        Self {
            text,
            hint_text: String::new(),
            id: None,
            desired_width: None,
            desired_rows: 1,
            horizontal_align: Align::LEFT,
            vertical_align: Align::TOP,
            spellcheck_enabled: true,
            touch_select_when_unfocused: true,
            multiline: true,
        }
    }

    /// Single-line spellchecked editor: the field is exactly one row high, `Enter` does not insert
    /// a newline (it reports `lost_focus`), and the text scrolls horizontally instead of wrapping.
    ///
    /// Uses the same spellcheck layouter as `multiline`, so misspellings are underlined identically.
    /// `desired_rows` is ignored in this mode; every other builder method behaves the same.
    #[must_use]
    pub fn singleline(text: &'a mut String) -> Self {
        Self {
            text,
            hint_text: String::new(),
            id: None,
            desired_width: None,
            desired_rows: 1,
            horizontal_align: Align::LEFT,
            vertical_align: Align::TOP,
            spellcheck_enabled: true,
            touch_select_when_unfocused: true,
            multiline: false,
        }
    }

    #[must_use]
    pub fn id(mut self, id: Id) -> Self {
        self.id = Some(id);
        self
    }

    #[must_use]
    pub fn id_salt(mut self, salt: impl Hash + std::fmt::Debug) -> Self {
        self.id = Some(Id::new(salt));
        self
    }

    #[must_use]
    pub fn hint_text(mut self, hint_text: impl Into<String>) -> Self {
        self.hint_text = hint_text.into();
        self
    }

    #[must_use]
    pub fn desired_width(mut self, desired_width: f32) -> Self {
        self.desired_width = Some(desired_width);
        self
    }

    /// Initial height in rows. Multiline only; ignored by a `singleline` editor.
    #[must_use]
    pub fn desired_rows(mut self, desired_rows: usize) -> Self {
        self.desired_rows = desired_rows;
        self
    }

    #[must_use]
    pub fn horizontal_align(mut self, align: Align) -> Self {
        self.horizontal_align = align;
        self
    }

    #[must_use]
    pub fn vertical_align(mut self, align: Align) -> Self {
        self.vertical_align = align;
        self
    }

    #[must_use]
    pub fn spellcheck_enabled(mut self, enabled: bool) -> Self {
        self.spellcheck_enabled = enabled;
        self
    }

    /// Whether a finger's long press on the UNFOCUSED field selects the word under it (Android
    /// touch text selection of the egui fork; default `true`, no effect elsewhere).
    ///
    /// `false` leaves that long press to the caller as egui's `Response::long_touched` /
    /// `secondary_clicked` (e.g. a context menu); a long press on the FOCUSED field always
    /// selects, and the fork consumes it there, so the caller's long touch does not fire.
    #[must_use]
    pub fn touch_select_when_unfocused(mut self, select: bool) -> Self {
        self.touch_select_when_unfocused = select;
        self
    }

    /// Draws the editor and returns the full `TextEditOutput` (response, galley, cursor state).
    ///
    /// The spellcheck layouter is identical in both modes; only the underlying `TextEdit`
    /// constructor differs (`multiline` vs `singleline`).
    pub fn show(self, ui: &mut Ui) -> TextEditOutput {
        let spellcheck_enabled = self.spellcheck_enabled;
        let mut layouter = move |ui: &Ui, buffer: &dyn TextBuffer, wrap_width: f32| {
            build_spellcheck_galley(ui, buffer.as_str(), wrap_width, spellcheck_enabled)
        };

        // `desired_rows` is a multiline-only knob (it sets the initial row count); a single-line
        // `TextEdit` is always exactly one row high, so it is not forwarded there.
        let base = if self.multiline {
            TextEdit::multiline(self.text).desired_rows(self.desired_rows)
        } else {
            TextEdit::singleline(self.text)
        };
        let mut edit = base
            .hint_text(self.hint_text)
            .horizontal_align(self.horizontal_align)
            .vertical_align(self.vertical_align)
            .touch_select_when_unfocused(self.touch_select_when_unfocused);
        if let Some(id) = self.id {
            edit = edit.id(id);
        }
        if let Some(width) = self.desired_width {
            edit = edit.desired_width(width);
        }
        edit.layouter(&mut layouter).show(ui)
    }
}

impl Widget for SpellcheckedTextEdit<'_> {
    fn ui(self, ui: &mut Ui) -> Response {
        // egui 0.35: `TextEditOutput::response` is an `AtomLayoutResponse`; expose its
        // inner `Response` as the widget response.
        self.show(ui).response.response
    }
}

fn build_spellcheck_galley(
    ui: &Ui,
    text: &str,
    wrap_width: f32,
    spellcheck_enabled: bool,
) -> Arc<egui::Galley> {
    let font_id = ui
        .style()
        .override_font_id
        .clone()
        .unwrap_or_else(|| egui::FontSelection::Default.resolve(ui.style()));
    let text_color = ui.visuals().text_color();
    let mut job = LayoutJob::default();
    job.wrap.max_width = wrap_width;
    job.halign = Align::LEFT;
    job.text = text.to_string();

    let default_format = TextFormat::simple(font_id.clone(), text_color);
    let misspelled_format = TextFormat {
        underline: Stroke::new(1.5, Color32::from_rgb(220, 70, 70)),
        ..default_format.clone()
    };

    if !spellcheck_enabled || text.is_empty() {
        push_section(&mut job, 0..text.len(), default_format);
        return ui.fonts_mut(|fonts| fonts.layout_job(job));
    }

    let tokens = collect_word_tokens(text);
    let statuses = statuses_for_tokens(ui, &tokens);
    let mut cursor = 0usize;
    for (token, status) in tokens.iter().zip(statuses) {
        if cursor < token.range.start {
            push_section(&mut job, cursor..token.range.start, default_format.clone());
        }
        let format = if status == SpellStatus::Incorrect {
            misspelled_format.clone()
        } else {
            default_format.clone()
        };
        push_section(&mut job, token.range.clone(), format);
        cursor = token.range.end;
    }
    if cursor < text.len() {
        push_section(&mut job, cursor..text.len(), default_format);
    }

    ui.fonts_mut(|fonts| fonts.layout_job(job))
}

pub fn misspelled_word_at_pointer(ui: &Ui, output: &TextEditOutput, text: &str) -> Option<String> {
    let pointer_pos = output.response.interact_pointer_pos()?;
    let local_pos = pointer_pos - output.galley_pos;
    let cursor = output.galley.cursor_from_pos(local_pos);
    // epaint 0.35 `CCursor::index` is a `CharIndex`; take the inner character count.
    let byte_index = char_index_to_byte_index(text, cursor.index.0);
    let tokens = collect_word_tokens(text);
    let statuses = statuses_for_tokens(ui, &tokens);
    let token_index = token_index_at_byte(&tokens, byte_index)?;
    (statuses.get(token_index) == Some(&SpellStatus::Incorrect))
        .then(|| text[tokens[token_index].range.clone()].trim().to_string())
}

fn queue_custom_word_addition(word: &str, target: CustomWordsTarget) {
    let request = SpellcheckCustomWordRequest {
        word: word.to_string(),
        target,
    };
    if let Err(err) = SpellcheckCustomWordsService::global().enqueue(request) {
        runtime_log::log_error(format!(
            "[widgets::spellchecked_line] failed to queue custom spellcheck word '{word}'; error={err}"
        ));
    }
}

pub fn queue_word_to_global_exceptions(word: &str) {
    queue_custom_word_addition(word, CustomWordsTarget::Global);
}

pub fn queue_word_to_project_exceptions(word: &str) {
    queue_custom_word_addition(word, CustomWordsTarget::Project);
}

fn push_section(job: &mut LayoutJob, range: Range<usize>, format: TextFormat) {
    if range.is_empty() {
        return;
    }
    job.sections.push(egui::text::LayoutSection {
        leading_space: 0.0,
        // epaint 0.35 types layout ranges as `Range<ByteIndex>`; wrap the byte offsets.
        byte_range: egui::text::ByteIndex(range.start)..egui::text::ByteIndex(range.end),
        format,
    });
}

#[derive(Debug, Clone)]
struct WordToken {
    range: Range<usize>,
    key: Option<SpellCacheKey>,
}

fn collect_word_tokens(text: &str) -> Vec<WordToken> {
    let mut tokens = Vec::new();
    let mut current_start: Option<usize> = None;
    let mut current_end = 0usize;

    for (idx, ch) in text.char_indices() {
        if is_word_char(ch) {
            if current_start.is_none() {
                current_start = Some(idx);
            }
            current_end = idx + ch.len_utf8();
            continue;
        }

        if let Some(start) = current_start.take() {
            let range = start..current_end;
            tokens.push(WordToken {
                key: build_cache_key(&text[range.clone()]),
                range,
            });
        }
    }

    if let Some(start) = current_start {
        let range = start..text.len();
        tokens.push(WordToken {
            key: build_cache_key(&text[range.clone()]),
            range,
        });
    }

    tokens
}

fn char_index_to_byte_index(text: &str, char_index: usize) -> usize {
    text.char_indices()
        .map(|(byte_index, _)| byte_index)
        .nth(char_index)
        .unwrap_or(text.len())
}

fn token_index_at_byte(tokens: &[WordToken], byte_index: usize) -> Option<usize> {
    tokens.iter().position(|token| {
        token.range.contains(&byte_index)
            || (byte_index == token.range.end && byte_index > token.range.start)
    })
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphabetic() || ch == '\'' || ch == '-' || ch == '’'
}

/// Classifies a raw token into its script group and lowercased form, or `None`
/// when it should not be spellchecked (too short, contains digits, an all-caps
/// acronym, or mixed/unknown script). Pure and language-independent — the script
/// classification and normalization do not depend on the active language.
fn classify_and_normalize(raw: &str) -> Option<(ScriptGroup, String)> {
    let trimmed = raw.trim_matches(|ch: char| ch == '\'' || ch == '’' || ch == '-');
    if trimmed.chars().count() < 2 {
        return None;
    }
    if trimmed.chars().any(char::is_numeric) {
        return None;
    }

    let group = classify_word(trimmed)?;
    let lowered = trimmed.to_lowercase();
    if lowered.chars().all(|ch| !ch.is_alphabetic()) {
        return None;
    }
    if trimmed.chars().all(|ch| ch.is_uppercase()) && trimmed.chars().count() <= 5 {
        return None;
    }

    Some((group, lowered))
}

/// Builds the per-word cache key for `language`. Pure and total; the returned key
/// carries `language` so a verdict cached under one typesetting language is never
/// reused after the user switches languages. Returns `None` for tokens that are
/// not spellchecked (see `classify_and_normalize`).
fn build_cache_key_for(raw: &str, language: TextLanguage) -> Option<SpellCacheKey> {
    classify_and_normalize(raw).map(|(group, word)| SpellCacheKey {
        language,
        group,
        word,
    })
}

/// Cache key for the current process-global typesetting language. Cheap (one
/// atomic load); safe on the GUI thread.
fn build_cache_key(raw: &str) -> Option<SpellCacheKey> {
    build_cache_key_for(raw, text_language())
}

fn classify_word(word: &str) -> Option<ScriptGroup> {
    let mut saw_latin = false;
    let mut saw_cyrillic = false;
    for ch in word.chars() {
        if ch == '\'' || ch == '’' || ch == '-' {
            continue;
        }
        if ch.is_ascii_alphabetic() {
            saw_latin = true;
            continue;
        }
        if ('\u{0400}'..='\u{04FF}').contains(&ch) || ('\u{0500}'..='\u{052F}').contains(&ch) {
            saw_cyrillic = true;
            continue;
        }
        return None;
    }
    match (saw_latin, saw_cyrillic) {
        (true, false) => Some(ScriptGroup::Latin),
        (false, true) => Some(ScriptGroup::Cyrillic),
        _ => None,
    }
}

fn statuses_for_tokens(ui: &Ui, tokens: &[WordToken]) -> Vec<SpellStatus> {
    let service = SpellcheckService::global();
    if !service.alive.load(Ordering::Acquire) {
        // No worker (spawn failed, or it died; logged once): nothing is ever checked.
        return vec![SpellStatus::Unsupported; tokens.len()];
    }
    let mut requests = Vec::new();
    let mut statuses = Vec::with_capacity(tokens.len());

    {
        let mut cache = match service.cache.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        for token in tokens {
            let Some(key) = token.key.as_ref() else {
                statuses.push(SpellStatus::Unsupported);
                continue;
            };
            let status = cache
                .entry(key.clone())
                .or_insert_with(|| {
                    requests.push(SpellRequest(key.clone()));
                    SpellStatus::Pending
                })
                .to_owned();
            statuses.push(status);
        }
    }

    if !requests.is_empty() {
        if let Err(mpsc::SendError(lost)) = service.tx.send(requests) {
            // The worker is gone: resolve the lost words as unchecked instead of leaving
            // them `Pending` (which would repaint and retry every frame forever).
            runtime_log::log_warn("[widgets::spellchecked_line] the spellcheck worker is gone; the queued words stay unmarked");
            let mut cache = match service.cache.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            for SpellRequest(key) in lost {
                cache.insert(key, SpellStatus::Unsupported);
            }
            drop(cache);
            for status in &mut statuses {
                if *status == SpellStatus::Pending {
                    *status = SpellStatus::Unsupported;
                }
            }
        }
        ui.ctx().request_repaint_after(Duration::from_millis(120));
    } else if statuses.contains(&SpellStatus::Pending) {
        ui.ctx().request_repaint_after(Duration::from_millis(120));
    }

    statuses
}

/// The spellcheck worker's end, run by `Drop` on every exit path of the worker thread
/// (a panic while checking included): it closes the request channel, marks the service
/// dead and resolves every still-`Pending` verdict as `Unsupported`, so words queued
/// before the death never stay pending (and the GUI never repaints for them forever).
///
/// The channel is closed BEFORE the sweep: a GUI send that races the death either lands
/// before the close (its words were inserted as `Pending` first, so the sweep resolves
/// them) or fails after it (`statuses_for_tokens` resolves the returned words itself).
struct SpellWorkerExit {
    /// The request channel; `Some` for the worker's whole life, taken only by `drop`.
    rx: Option<Receiver<Vec<SpellRequest>>>,
    cache: Arc<Mutex<HashMap<SpellCacheKey, SpellStatus>>>,
    alive: Arc<AtomicBool>,
}

impl Drop for SpellWorkerExit {
    fn drop(&mut self) {
        drop(self.rx.take());
        self.alive.store(false, Ordering::Release);
        let mut cache = match self.cache.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut resolved = 0_usize;
        for status in cache.values_mut() {
            if *status == SpellStatus::Pending {
                *status = SpellStatus::Unsupported;
                resolved += 1;
            }
        }
        drop(cache);
        let cause = if std::thread::panicking() { "it panicked" } else { "its request channel closed" };
        runtime_log::log_error(format!(
            "[widgets::spellchecked_line] the spellcheck worker ended ({cause}); spellchecking is off for the rest of this process and {resolved} pending word(s) stay unmarked"
        ));
    }
}

/// The spellcheck worker thread: answers request batches until its channel closes; `exit`
/// runs the death protocol on every way out ([`SpellWorkerExit`]).
fn spellcheck_worker_loop(exit: SpellWorkerExit) {
    let Some(rx) = exit.rx.as_ref() else {
        return;
    };
    let mut state = SpellcheckWorkerState::new();
    while let Ok(mut batch) = rx.recv() {
        while let Ok(mut extra) = rx.try_recv() {
            batch.append(&mut extra);
        }
        process_spellcheck_batch(&exit.cache, &mut state, batch);
    }
}

fn spellcheck_custom_words_worker_loop(rx: Receiver<SpellcheckCustomWordRequest>) {
    while let Ok(mut latest) = rx.recv() {
        while let Ok(next) = rx.try_recv() {
            latest = next;
        }
        if let Err(err) = persist_custom_word_request(&latest) {
            runtime_log::log_error(format!(
                "[widgets::spellchecked_line] failed to persist custom spellcheck word '{}'; error={err}",
                latest.word
            ));
        }
    }
}

fn persist_custom_word_request(request: &SpellcheckCustomWordRequest) -> Result<(), String> {
    match request.target {
        CustomWordsTarget::Global => {
            let mut words = load_custom_spellcheck_words()?;
            append_custom_word(&mut words, &request.word);
            save_custom_spellcheck_words(&words)
        }
        CustomWordsTarget::Project => {
            let Some(settings_file) = current_project_spellcheck_settings_file() else {
                return Err("project settings file is not bound".to_string());
            };
            // One serialized read-modify-write: a separate load + save would let a concurrent
            // settings-tab save of the list be lost.
            update_project_spellcheck_words(&settings_file, |words| append_custom_word(words, &request.word))
        }
    }
}

fn process_spellcheck_batch(
    cache: &Arc<Mutex<HashMap<SpellCacheKey, SpellStatus>>>,
    state: &mut SpellcheckWorkerState,
    batch: Vec<SpellRequest>,
) {
    refresh_dictionaries(cache, state);

    // Evaluate every request outside the cache lock (dictionary checks are hashmap
    // lookups but there is no reason to hold the lock across them), then insert the
    // finished verdicts under a short critical section. Each key keeps its original
    // language, so the cache stays partitioned by typesetting language.
    let results: Vec<(SpellCacheKey, SpellStatus)> = batch
        .into_iter()
        .map(|SpellRequest(key)| {
            let status = evaluate_word(state, key.group, &key.word);
            (key, status)
        })
        .collect();

    let mut guard = match cache.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    for (key, status) in results {
        guard.insert(key, status);
    }
}

/// Judges a single lowercased `word` of script `group` against the currently
/// loaded state.
///
/// Dictionary choice is language-first, script-second:
/// - A word written in the ACTIVE typesetting language's own script is judged
///   ONLY by that language's dictionary. Dictionaries of other languages sharing
///   the script (left on disk from a previous selection) must not vote, or a
///   Ukrainian spelling would silently pass inside a Russian chapter.
/// - A word of the OTHER script is judged by any loaded dictionary of that script.
///   This keeps mixed-script text working (a Cyrillic name inside a Spanish
///   chapter), where being lenient is the right trade-off.
///
/// Returns `Unsupported` (word left unmarked, never flagged) when no applicable
/// dictionary is loaded — including when the active language's own dictionary is
/// missing because its download failed. Judging Ukrainian text against a Russian
/// dictionary would flag nearly every word, so silence is the honest degradation.
fn evaluate_word(state: &SpellcheckWorkerState, group: ScriptGroup, word: &str) -> SpellStatus {
    if state
        .custom_words
        .get(&group)
        .is_some_and(|custom_words| custom_words.contains(word))
    {
        return SpellStatus::Correct;
    }

    // Stem of the active language's dictionary, when the word shares its script.
    let active_stem = state
        .active_language
        .map(dictionary_spec)
        .filter(|spec| infer_script_group(spec.stem) == Some(group))
        .map(|spec| spec.stem);

    let mut saw_applicable_dictionary = false;
    for bundle in state.bundles.iter().filter(|bundle| bundle.group == group) {
        // Same-script bundles that are not the active language's dictionary do not
        // vote; other-script bundles all vote (mixed-script fallback).
        if active_stem.is_some_and(|stem| bundle.stem != stem) {
            continue;
        }
        saw_applicable_dictionary = true;
        if bundle.dictionary.check_word(word) {
            return SpellStatus::Correct;
        }
    }
    if saw_applicable_dictionary {
        SpellStatus::Incorrect
    } else {
        SpellStatus::Unsupported
    }
}

fn refresh_dictionaries(
    cache: &Arc<Mutex<HashMap<SpellCacheKey, SpellStatus>>>,
    state: &mut SpellcheckWorkerState,
) {
    state.project_settings_file = current_project_spellcheck_settings_file();
    if let Err(err) = fs::create_dir_all(&state.root_dir) {
        runtime_log::log_warn(format!(
            "[widgets::spellchecked_line] failed to create spell_check dir '{}': {err}",
            state.root_dir.display()
        ));
        return;
    }

    // The spellcheck dictionary follows the TYPESETTING language (as hyphenation and
    // font-coverage do), not the UI language. Ensure the active language's dictionary
    // is present, downloading it at most once per language. Per-word matching is
    // language-first below, so already-downloaded dictionaries of another script keep
    // working for mixed text.
    let current_language = text_language();
    state.active_language = Some(current_language);
    let spec = dictionary_spec(current_language);

    let mut files = discover_dictionary_files(&state.root_dir);
    let dictionary_missing = !contains_stem(&files, spec.stem);
    if dictionary_missing && state.download_attempted.insert(current_language) {
        if let Err(err) = download_dictionary(&state.root_dir, spec) {
            runtime_log::log_warn(format!(
                "[widgets::spellchecked_line] failed to download '{}' dictionary for language '{}': {err}",
                spec.stem,
                current_language.tag()
            ));
        }
        files = discover_dictionary_files(&state.root_dir);
    }

    let signature = dictionary_signature(&files, state.project_settings_file.as_deref());
    if signature == state.loaded_signature {
        return;
    }

    let bundles = load_dictionary_bundles(&files);
    let custom_words = load_custom_dictionary_words_from_sources(
        &state.root_dir,
        state.project_settings_file.as_deref(),
    );
    if bundles.is_empty() {
        runtime_log::log_warn(format!(
            "[widgets::spellchecked_line] no Hunspell dictionaries loaded from '{}'",
            state.root_dir.display()
        ));
    } else {
        runtime_log::log_info(format!(
            "[widgets::spellchecked_line] loaded {} spellcheck dictionaries from '{}'",
            bundles.len(),
            state.root_dir.display()
        ));
    }

    state.loaded_signature = signature;
    state.bundles = bundles;
    state.custom_words = custom_words;

    // The loaded dictionary set changed (a language was downloaded, or a file on
    // disk changed). Per-word matching is cumulative across every same-script
    // dictionary now present, so a previously-cached verdict may be wrong (e.g. a
    // word that was Incorrect before uk_UA was added may now be Correct). Clear the
    // whole cache so every visible word is re-evaluated against the new set.
    let mut guard = match cache.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard.clear();
}

fn discover_dictionary_files(root_dir: &Path) -> Vec<DictionaryFiles> {
    let Ok(entries) = fs::read_dir(root_dir) else {
        return Vec::new();
    };

    let mut aff_paths: HashMap<String, PathBuf> = HashMap::new();
    let mut dic_paths: HashMap<String, PathBuf> = HashMap::new();

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
            continue;
        };
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if stem.eq_ignore_ascii_case(CUSTOM_DICTIONARY_STEM) {
            continue;
        }
        match ext.to_ascii_lowercase().as_str() {
            "aff" => {
                aff_paths.insert(stem.to_string(), path);
            }
            "dic" => {
                dic_paths.insert(stem.to_string(), path);
            }
            _ => {}
        }
    }

    let mut bundles = Vec::new();
    for (stem, aff_path) in aff_paths {
        if let Some(dic_path) = dic_paths.get(&stem) {
            bundles.push(DictionaryFiles {
                stem,
                aff_path,
                dic_path: dic_path.clone(),
            });
        }
    }
    bundles.sort_by(|lhs, rhs| lhs.stem.cmp(&rhs.stem));
    bundles
}

/// Whether a dictionary with the given on-disk `stem` is already present (either
/// bundled or previously downloaded). Case-insensitive to match filesystem
/// case-folding.
fn contains_stem(files: &[DictionaryFiles], stem: &str) -> bool {
    files
        .iter()
        .any(|files| files.stem.eq_ignore_ascii_case(stem))
}

fn dictionary_signature(
    files: &[DictionaryFiles],
    project_settings_file: Option<&Path>,
) -> Vec<String> {
    let mut signature: Vec<String> = files
        .iter()
        .map(|files| {
            let aff_meta = fs::metadata(&files.aff_path).ok();
            let dic_meta = fs::metadata(&files.dic_path).ok();
            let aff_len = aff_meta.as_ref().map_or(0, std::fs::Metadata::len);
            let dic_len = dic_meta.as_ref().map_or(0, std::fs::Metadata::len);
            let aff_modified = aff_meta
                .and_then(|meta| meta.modified().ok())
                .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |duration| duration.as_secs());
            let dic_modified = dic_meta
                .and_then(|meta| meta.modified().ok())
                .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |duration| duration.as_secs());
            format!(
                "{}|{}|{}|{aff_len}|{dic_len}|{aff_modified}|{dic_modified}",
                files.stem,
                files.aff_path.display(),
                files.dic_path.display()
            )
        })
        .collect();
    let custom_paths = custom_dictionary_paths();
    for path in [custom_paths.0, custom_paths.1] {
        if let Ok(meta) = fs::metadata(&path) {
            let modified = meta
                .modified()
                .ok()
                .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |duration| duration.as_secs());
            signature.push(format!(
                "custom|{}|{}|{modified}",
                path.display(),
                meta.len()
            ));
        }
    }
    if let Some(path) = project_settings_file {
        // The title `settings.json` is a docstore document: probe it through the store so the
        // key keeps working whatever format the document has on disk.
        match ms_docstore::signature(&project_settings_doc(path)) {
            Ok(Some(ms_docstore::Signature::Bytes { len, mtime_ns })) => {
                // Whole seconds, as the dictionary-file entries above use.
                let modified = mtime_ns.map_or(0, |nanos| nanos / 1_000_000_000);
                signature.push(format!("project_custom|{}|{len}|{modified}", path.display()));
            }
            Ok(None) => signature.push(format!("project_custom|{}|missing", path.display())),
            // A stat failure still yields a distinct key (the cache is rebuilt once it clears);
            // the load that follows reports the failure itself.
            Err(err) => signature.push(format!("project_custom|{}|unreadable|{err}", path.display())),
        }
    }
    signature
}

fn load_dictionary_bundles(files: &[DictionaryFiles]) -> Vec<DictionaryBundle> {
    let mut bundles = Vec::new();
    for files in files {
        let Some(group) = infer_script_group(&files.stem) else {
            runtime_log::log_warn(format!(
                "[widgets::spellchecked_line] skipping dictionary '{}' with unsupported script inference",
                files.stem
            ));
            continue;
        };
        match build_dictionary(files) {
            Ok(dictionary) => bundles.push(DictionaryBundle {
                stem: files.stem.clone(),
                group,
                dictionary,
            }),
            Err(err) => {
                runtime_log::log_warn(format!(
                    "[widgets::spellchecked_line] failed to load dictionary '{}': {err}",
                    files.stem
                ));
            }
        }
    }
    bundles
}

fn build_dictionary(files: &DictionaryFiles) -> Result<Dictionary, String> {
    let aff_content = fs::read_to_string(&files.aff_path)
        .map_err(|err| format!("failed to read aff '{}': {err}", files.aff_path.display()))?;
    let dic_content = fs::read_to_string(&files.dic_path)
        .map_err(|err| format!("failed to read dic '{}': {err}", files.dic_path.display()))?;
    zspell::builder()
        .config_str(&aff_content)
        .dict_str(&dic_content)
        .build()
        .map_err(|err| format!("zspell build failed: {err}"))
}

fn infer_script_group(stem: &str) -> Option<ScriptGroup> {
    let primary = stem
        .split(['_', '-'])
        .next()
        .map(|part| part.to_ascii_lowercase())?;
    if matches!(primary.as_str(), "ru" | "uk" | "be" | "bg" | "mk" | "sr") {
        return Some(ScriptGroup::Cyrillic);
    }
    if primary.chars().all(|ch| ch.is_ascii_lowercase()) {
        return Some(ScriptGroup::Latin);
    }
    None
}

/// Log prefix of the dictionary download.
#[cfg(not(target_arch = "wasm32"))]
const DICTIONARY_LOG_TAG: &str = "[widgets::spellchecked_line]";

/// Downloads a language's Hunspell dictionary described by `spec` into
/// `root_dir`, writing `<stem>.aff` and `<stem>.dic`.
///
/// Each file is fetched into `<file>.part` (resumed across runs), checked against its
/// pinned size + sha256 and only then renamed into place, `.dic` LAST: discovery pairs
/// files by stem, so no failure or crash can leave a pair that looks complete but is
/// not (a lone `.aff` is ignored, and the next download keeps it when it matches the pin).
///
/// There is no cancel: the caller is the process-lifetime spellcheck worker, which
/// is never stopped; the download only bounds its time through the retry budget and
/// the connect / read timeouts of `ms_download`.
///
/// # Errors
/// Returns an error string (no network, HTTP failure, a body that does not match the
/// pin, or a write failure) without publishing a partial or unverified file. Runs only
/// on the background spellcheck worker thread; on wasm the download layer is
/// unavailable and this returns an error.
#[cfg(not(target_arch = "wasm32"))]
fn download_dictionary(root_dir: &Path, spec: DictionarySpec<'_>) -> Result<(), String> {
    let fetcher = ms_download::resumable::UreqFetcher::new(None);
    download_dictionary_with(&fetcher, &ms_download::resumable::RetryPolicy::standard(), root_dir, spec)
}

#[cfg(target_arch = "wasm32")]
fn download_dictionary(_root_dir: &Path, _spec: DictionarySpec<'_>) -> Result<(), String> {
    Err(t!("widgets.spellchecked_line.dictionary_download_unavailable_web").to_string())
}

/// [`download_dictionary`] over an injected HTTP seam and retry schedule (tests use an
/// in-memory fetcher and a schedule that never sleeps).
#[cfg(not(target_arch = "wasm32"))]
fn download_dictionary_with(
    fetcher: &dyn ms_download::resumable::RangeFetcher,
    retry: &ms_download::resumable::RetryPolicy<'_>,
    root_dir: &Path,
    spec: DictionarySpec<'_>,
) -> Result<(), String> {
    runtime_log::log_info(format!("{DICTIONARY_LOG_TAG} downloading '{}' dictionary into '{}'", spec.stem, root_dir.display()));
    // `.aff` first: the `.dic` published last is what makes the pair discoverable.
    for (extension, file) in [("aff", spec.aff), ("dic", spec.dic)] {
        fetch_pinned_dictionary_file(fetcher, retry, &root_dir.join(format!("{}.{extension}", spec.stem)), file)?;
    }
    runtime_log::log_info(format!("{DICTIONARY_LOG_TAG} downloaded '{}' dictionary", spec.stem));
    Ok(())
}

/// Makes `dest` hold exactly the pinned `file` (an existing matching `dest` is kept),
/// staging in `<dest>.part` and verifying size + sha256 before the rename.
///
/// # Errors
/// The failing URL and the `ms_download` error (a mismatch deletes the `.part`).
#[cfg(not(target_arch = "wasm32"))]
fn fetch_pinned_dictionary_file(
    fetcher: &dyn ms_download::resumable::RangeFetcher,
    retry: &ms_download::resumable::RetryPolicy<'_>,
    dest: &Path,
    file: PinnedDictionaryFile<'_>,
) -> Result<(), String> {
    use ms_download::resumable::ResumableFetch;
    use ms_download::{Expected, FileRequest, fetch_verified};

    let Some(name) = dest.file_name() else {
        return Err(format!("invalid dictionary path '{}'", dest.display()));
    };
    let mut part_name = name.to_os_string();
    part_name.push(".part");
    let part = dest.with_file_name(part_name);
    // Never set: the spellcheck worker lives as long as the process (see `download_dictionary`).
    let never_cancelled = AtomicBool::new(false);
    let log_context = format!("file={}", dest.display());
    let engine = ResumableFetch { fetcher, retry, cancel: &never_cancelled, log_tag: DICTIONARY_LOG_TAG, log_context: &log_context };
    let request = FileRequest { url: file.url, part: &part, dest, expected: Expected::SizeSha256 { size: file.size, sha256: file.sha256 } };
    // No UI shows this download's progress; the engine logs its own retries.
    fetch_verified(&engine, &request, &mut |_event| {}).map(|_size| ()).map_err(|err| format!("download failed for '{}': {err}", file.url))
}

fn write_text_file(path: &Path, content: &str) -> Result<(), String> {
    fs::write(path, content).map_err(|err| format!("failed to write '{}': {err}", path.display()))
}

fn project_spellcheck_settings_slot() -> &'static Mutex<Option<PathBuf>> {
    PROJECT_SPELLCHECK_SETTINGS_FILE.get_or_init(|| Mutex::new(None))
}

fn current_project_spellcheck_settings_file() -> Option<PathBuf> {
    match project_spellcheck_settings_slot().lock() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

pub fn set_project_spellcheck_settings_file(settings_file: Option<PathBuf>) {
    let changed = match project_spellcheck_settings_slot().lock() {
        Ok(mut guard) => {
            if *guard == settings_file {
                false
            } else {
                *guard = settings_file;
                true
            }
        }
        Err(poisoned) => {
            let mut guard = poisoned.into_inner();
            if *guard == settings_file {
                false
            } else {
                *guard = settings_file;
                true
            }
        }
    };
    if changed {
        invalidate_spellcheck_cache();
    }
}

pub fn current_spellcheck_words_revision() -> u64 {
    SPELLCHECK_WORDS_REVISION.load(Ordering::Relaxed)
}

pub fn load_custom_spellcheck_words() -> Result<String, String> {
    let (_, dic_path) = custom_dictionary_paths();
    let Ok(content) = fs::read_to_string(&dic_path) else {
        return Ok(String::new());
    };
    Ok(parse_custom_dictionary_words(&content).join("\n"))
}

/// Reads the project custom spellcheck words (`canvas.project_custom_spellcheck_words`) from
/// the title `settings.json`, normalized and newline-joined. An absent document yields "".
///
/// # Errors
/// Returns a technical message when the document cannot be read, does not parse, or its
/// root is not an object.
pub fn load_project_spellcheck_words(settings_file: &Path) -> Result<String, String> {
    let root = ms_docstore::read_value(&project_settings_doc(settings_file))
        .map_err(|err| format!("failed to read project spellcheck settings file '{}': {err}", settings_file.display()))?
        .unwrap_or_else(|| Value::Object(Map::new()));
    if !root.is_object() {
        return Err(format!(
            "failed to parse project spellcheck settings file '{}': root JSON value is not an object",
            settings_file.display()
        ));
    }
    let words = root
        .get("canvas")
        .and_then(Value::as_object)
        .and_then(|canvas| canvas.get(PROJECT_CUSTOM_WORDS_KEY))
        .and_then(Value::as_str)
        .unwrap_or_default();
    Ok(normalize_custom_words(words).join("\n"))
}

pub fn save_custom_spellcheck_words(raw: &str) -> Result<(), String> {
    let root_dir = resolve_spellcheck_dir();
    fs::create_dir_all(&root_dir).map_err(|err| {
        format!(
            "failed to create spell_check dir '{}': {err}",
            root_dir.display()
        )
    })?;
    let (aff_path, dic_path) = custom_dictionary_paths();
    let words = normalize_custom_words(raw);
    let dic_body = if words.is_empty() {
        "0\n".to_string()
    } else {
        format!("{}\n{}\n", words.len(), words.join("\n"))
    };
    write_text_file(&aff_path, CUSTOM_AFF_CONTENT)?;
    write_text_file(&dic_path, &dic_body)?;
    SPELLCHECK_WORDS_REVISION.fetch_add(1, Ordering::Relaxed);
    invalidate_spellcheck_cache();
    Ok(())
}

/// Stores the project custom spellcheck words into `canvas.project_custom_spellcheck_words`
/// of the title `settings.json` through the serialized `ms_docstore::update`; no other key
/// is touched. Bumps the words revision and clears the spellcheck cache on success.
///
/// # Errors
/// Returns a technical message when the existing document is malformed or not an object
/// (left untouched) or when the atomic write fails.
pub fn save_project_spellcheck_words(settings_file: &Path, raw: &str) -> Result<(), String> {
    update_project_spellcheck_words(settings_file, |words| {
        words.clear();
        words.push_str(raw);
    })
}

/// The one read-modify-write of the project word list: under the document lock, hands the
/// stored list (newline-joined; "" when absent) to `edit`, then stores the normalized result
/// and touches no other key. Bumps the words revision and clears the cache on success.
///
/// # Errors
/// As [`save_project_spellcheck_words`].
fn update_project_spellcheck_words(settings_file: &Path, edit: impl FnOnce(&mut String)) -> Result<(), String> {
    // Default options = the historical layout (2-space pretty, no trailing newline, parent
    // directories created).
    ms_docstore::update(&project_settings_doc(settings_file), ms_docstore::WriteOptions::default(), |root| {
        let Some(root_obj) = root.as_object_mut() else {
            return Err(format!(
                "failed to parse project spellcheck settings file '{}': root JSON value is not an object",
                settings_file.display()
            ));
        };
        let canvas = root_obj.entry("canvas").or_insert_with(|| Value::Object(Map::new()));
        // A non-object `canvas` is replaced by a fresh object (the historical behavior).
        if !canvas.is_object() {
            *canvas = Value::Object(Map::new());
        }
        if let Some(canvas_obj) = canvas.as_object_mut() {
            let mut words = normalize_custom_words(canvas_obj.get(PROJECT_CUSTOM_WORDS_KEY).and_then(Value::as_str).unwrap_or_default()).join("\n");
            edit(&mut words);
            canvas_obj.insert(PROJECT_CUSTOM_WORDS_KEY.to_string(), Value::String(normalize_custom_words(&words).join("\n")));
        }
        Ok(())
    })
    .map_err(|err| format!("failed to save project spellcheck settings file '{}': {err}", settings_file.display()))?;
    SPELLCHECK_WORDS_REVISION.fetch_add(1, Ordering::Relaxed);
    invalidate_spellcheck_cache();
    Ok(())
}

pub fn invalidate_spellcheck_cache() {
    if let Some(service) = SPELLCHECK_SERVICE_INSTANCE.get() {
        let mut cache = match service.cache.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        cache.clear();
    }
}

fn load_custom_dictionary_words_from_sources(
    root_dir: &Path,
    project_settings_file: Option<&Path>,
) -> HashMap<ScriptGroup, HashSet<String>> {
    let mut grouped = load_custom_dictionary_words_from_disk(root_dir);
    if let Some(path) = project_settings_file {
        let project_words = load_project_spellcheck_words(path).unwrap_or_else(|err| {
            runtime_log::log_warn(format!(
                "[widgets::spellchecked_line] failed to load project spellcheck words '{}': {err}",
                path.display()
            ));
            String::new()
        });
        merge_custom_words(&mut grouped, normalize_custom_words(&project_words));
    }
    grouped
}

fn load_custom_dictionary_words_from_disk(
    root_dir: &Path,
) -> HashMap<ScriptGroup, HashSet<String>> {
    let (_, dic_path) = custom_dictionary_paths_for_root(root_dir);
    let Ok(content) = fs::read_to_string(&dic_path) else {
        return HashMap::new();
    };
    let mut grouped: HashMap<ScriptGroup, HashSet<String>> = HashMap::new();
    merge_custom_words(&mut grouped, parse_custom_dictionary_words(&content));
    grouped
}

fn merge_custom_words(grouped: &mut HashMap<ScriptGroup, HashSet<String>>, words: Vec<String>) {
    for word in words {
        if let Some(key) = build_cache_key(&word) {
            grouped.entry(key.group).or_default().insert(key.word);
        }
    }
}

fn append_custom_word(words: &mut String, word: &str) {
    let normalized = normalize_custom_words(&format!("{words}\n{word}")).join("\n");
    words.clear();
    words.push_str(&normalized);
}

fn parse_custom_dictionary_words(content: &str) -> Vec<String> {
    content
        .lines()
        .enumerate()
        .filter_map(|(idx, line)| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            if idx == 0 && trimmed.parse::<usize>().is_ok() {
                return None;
            }
            Some(trimmed.to_string())
        })
        .collect()
}

fn normalize_custom_words(raw: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut words = Vec::new();
    for word in raw.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let normalized = word.to_string();
        if seen.insert(normalized.to_lowercase()) {
            words.push(normalized);
        }
    }
    words
}

fn custom_dictionary_paths() -> (PathBuf, PathBuf) {
    custom_dictionary_paths_for_root(&resolve_spellcheck_dir())
}

fn custom_dictionary_paths_for_root(root_dir: &Path) -> (PathBuf, PathBuf) {
    (
        root_dir.join(format!("{CUSTOM_DICTIONARY_STEM}.aff")),
        root_dir.join(format!("{CUSTOM_DICTIONARY_STEM}.dic")),
    )
}

/// The title `settings.json` as a docstore document.
fn project_settings_doc(settings_file: &Path) -> ms_docstore::DocRef {
    ms_docstore::DocRef::new(settings_file, ms_docstore::DocKind::ProjectSettings)
}

fn resolve_spellcheck_dir() -> PathBuf {
    ms_config::data_dir().join("spell_check")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ms_text_util::language::ScriptGroup as TextScriptGroup;
    use std::collections::HashSet;

    /// A cache holding one `Pending` and one `Correct` verdict, plus the worker's exit parts.
    fn exit_fixture() -> (Sender<Vec<SpellRequest>>, SpellWorkerExit, SpellCacheKey, SpellCacheKey) {
        let pending = SpellCacheKey { language: TextLanguage::En, group: ScriptGroup::Latin, word: "queued".to_string() };
        let correct = SpellCacheKey { language: TextLanguage::En, group: ScriptGroup::Latin, word: "checked".to_string() };
        let cache = Arc::new(Mutex::new(HashMap::from([
            (pending.clone(), SpellStatus::Pending),
            (correct.clone(), SpellStatus::Correct),
        ])));
        let (tx, rx) = mpsc::channel();
        let exit = SpellWorkerExit { rx: Some(rx), cache, alive: Arc::new(AtomicBool::new(true)) };
        (tx, exit, pending, correct)
    }

    /// Words queued before the worker died must not stay `Pending`; the
    /// service reads dead and the channel is closed, so later sends fail visibly.
    #[test]
    fn worker_death_resolves_pending_words_and_closes_the_channel() {
        let (tx, exit, pending, correct) = exit_fixture();
        let cache = Arc::clone(&exit.cache);
        let alive = Arc::clone(&exit.alive);
        let worker = std::thread::spawn(move || {
            let _exit = exit;
            panic!("simulated spellcheck worker panic");
        });
        assert!(worker.join().is_err(), "the simulated worker panicked");

        assert!(!alive.load(Ordering::Acquire));
        let guard = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(guard.get(&pending), Some(&SpellStatus::Unsupported));
        assert_eq!(guard.get(&correct), Some(&SpellStatus::Correct), "finished verdicts are kept");
        drop(guard);
        assert!(tx.send(vec![SpellRequest(pending)]).is_err(), "the request channel is closed");
    }

    /// The same protocol runs on a normal end of the worker loop (its channel closed).
    #[test]
    fn worker_loop_end_resolves_pending_words() {
        let (tx, exit, pending, _correct) = exit_fixture();
        let cache = Arc::clone(&exit.cache);
        let alive = Arc::clone(&exit.alive);
        drop(tx);
        spellcheck_worker_loop(exit);
        assert!(!alive.load(Ordering::Acquire));
        let guard = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(guard.get(&pending), Some(&SpellStatus::Unsupported));
    }

    /// The widget-level (`Latin`/`Cyrillic`) script a language's dictionary must
    /// classify to. Derived from the language's segmentation group so the two
    /// stay in sync: only the Cyrillic-Slavic languages use a Cyrillic dictionary.
    fn expected_widget_script(language: TextLanguage) -> ScriptGroup {
        match language.group() {
            TextScriptGroup::CyrillicSlavic => ScriptGroup::Cyrillic,
            TextScriptGroup::LatinSlavic
            | TextScriptGroup::Romance
            | TextScriptGroup::English => ScriptGroup::Latin,
        }
    }

    /// The two constructors must differ ONLY in the `multiline` flag (which `show` turns into
    /// `TextEdit::multiline` vs `TextEdit::singleline`); every other default stays shared, and the
    /// builder methods must keep working after either one.
    #[test]
    fn singleline_and_multiline_constructors_differ_only_in_mode() {
        let mut text = String::new();
        let single = SpellcheckedTextEdit::singleline(&mut text);
        assert!(!single.multiline);
        assert!(single.spellcheck_enabled);
        assert!(single.id.is_none());
        assert!(single.touch_select_when_unfocused);

        let mut other = String::new();
        let multi = SpellcheckedTextEdit::multiline(&mut other)
            .id_salt("test_salt")
            .desired_rows(4)
            .spellcheck_enabled(false)
            .touch_select_when_unfocused(false);
        assert!(multi.multiline);
        assert!(!multi.touch_select_when_unfocused);
        assert_eq!(multi.desired_rows, 4);
        assert!(!multi.spellcheck_enabled);
        assert!(multi.id.is_some());
    }

    #[test]
    fn dictionary_spec_is_total_with_unique_stems_and_valid_urls() {
        let mut stems = HashSet::new();
        for language in TextLanguage::all() {
            // Total: every language yields a spec (the match is exhaustive; this
            // just exercises it and guards the invariants below).
            let spec = dictionary_spec(language);

            assert!(
                stems.insert(spec.stem),
                "duplicate on-disk stem '{}' for language '{}'",
                spec.stem,
                language.tag()
            );

            for url in [spec.aff.url, spec.dic.url] {
                assert!(
                    url.starts_with("https://"),
                    "non-https url for '{}': {url}",
                    spec.stem
                );
            }
            assert!(
                spec.aff.url.ends_with(".aff"),
                "aff url must end in .aff for '{}': {}",
                spec.stem,
                spec.aff.url
            );
            assert!(
                spec.dic.url.ends_with(".dic"),
                "dic url must end in .dic for '{}': {}",
                spec.stem,
                spec.dic.url
            );
        }
        assert_eq!(stems.len(), TextLanguage::all().len());
    }

    #[test]
    fn every_spec_stem_infers_the_expected_script() {
        // A stem typo would make `infer_script_group` return the wrong script (or
        // `None`), silently disabling checking for that language.
        for language in TextLanguage::all() {
            let spec = dictionary_spec(language);
            assert_eq!(
                infer_script_group(spec.stem),
                Some(expected_widget_script(language)),
                "stem '{}' (language '{}') infers the wrong script",
                spec.stem,
                language.tag()
            );
        }
    }

    #[test]
    fn cache_key_partitions_by_language() {
        // A word cached under one typesetting language must be a DIFFERENT key from
        // the same word under another language, so switching languages never reuses
        // a stale verdict. The script group and normalized word are identical (the
        // word matching stays script-based); only the language field differs.
        let ru = build_cache_key_for("привет", TextLanguage::Ru)
            .expect("cyrillic word should classify");
        let uk = build_cache_key_for("привет", TextLanguage::Uk)
            .expect("cyrillic word should classify");

        assert_ne!(ru, uk, "keys must differ across languages");
        assert_eq!(ru.language, TextLanguage::Ru);
        assert_eq!(uk.language, TextLanguage::Uk);
        assert_eq!(ru.group, uk.group);
        assert_eq!(ru.group, ScriptGroup::Cyrillic);
        assert_eq!(ru.word, uk.word);
    }

    /// Builds an in-memory dictionary bundle from a word list. No filesystem, no
    /// network: `zspell` accepts the `.aff`/`.dic` bodies as strings.
    fn test_bundle(stem: &str, group: ScriptGroup, words: &[&str]) -> DictionaryBundle {
        let dic_body = format!("{}\n{}\n", words.len(), words.join("\n"));
        let dictionary = zspell::builder()
            .config_str("SET UTF-8\n")
            .dict_str(&dic_body)
            .build()
            .expect("in-memory test dictionary should build");
        DictionaryBundle {
            stem: stem.to_string(),
            group,
            dictionary,
        }
    }

    fn test_state(active: Option<TextLanguage>, bundles: Vec<DictionaryBundle>) -> SpellcheckWorkerState {
        SpellcheckWorkerState {
            root_dir: PathBuf::from("/nonexistent-spellcheck-root"),
            project_settings_file: None,
            bundles,
            custom_words: HashMap::new(),
            loaded_signature: Vec::new(),
            download_attempted: HashSet::new(),
            active_language: active,
        }
    }

    /// The regression this guards: with `ru_RU` and `uk_UA` both left on disk, a
    /// purely script-based match would accept a Ukrainian spelling inside a Russian
    /// chapter. Only the ACTIVE language's dictionary may vote on its own script.
    #[test]
    fn same_script_dictionary_of_another_language_does_not_vote() {
        let bundles = vec![
            test_bundle("ru_RU", ScriptGroup::Cyrillic, &["привет"]),
            test_bundle("uk_UA", ScriptGroup::Cyrillic, &["привіт"]),
        ];
        let state = test_state(Some(TextLanguage::Ru), bundles);

        assert_eq!(
            evaluate_word(&state, ScriptGroup::Cyrillic, "привет"),
            SpellStatus::Correct,
            "the active language's own word must be accepted"
        );
        assert_eq!(
            evaluate_word(&state, ScriptGroup::Cyrillic, "привіт"),
            SpellStatus::Incorrect,
            "a Ukrainian spelling must not pass just because uk_UA is still on disk"
        );
    }

    /// A word of the OTHER script is still judged by any dictionary of that script,
    /// so mixed-script text (a Cyrillic name inside a Spanish chapter) keeps working.
    #[test]
    fn other_script_dictionary_still_votes_for_mixed_text() {
        let bundles = vec![
            test_bundle("es_ES", ScriptGroup::Latin, &["casa"]),
            test_bundle("ru_RU", ScriptGroup::Cyrillic, &["привет"]),
        ];
        let state = test_state(Some(TextLanguage::Es), bundles);

        assert_eq!(
            evaluate_word(&state, ScriptGroup::Cyrillic, "привет"),
            SpellStatus::Correct,
            "a Cyrillic word must still match the Cyrillic dictionary on disk"
        );
        assert_eq!(evaluate_word(&state, ScriptGroup::Latin, "casa"), SpellStatus::Correct);
        assert_eq!(evaluate_word(&state, ScriptGroup::Latin, "kasa"), SpellStatus::Incorrect);
    }

    /// When the active language's dictionary is absent (e.g. its download failed),
    /// its words are left UNMARKED rather than judged by a sibling-script dictionary
    /// that would flag nearly all of them.
    #[test]
    fn missing_active_dictionary_leaves_words_unmarked() {
        let bundles = vec![test_bundle("ru_RU", ScriptGroup::Cyrillic, &["привет"])];
        let state = test_state(Some(TextLanguage::Sr), bundles);

        assert_eq!(
            evaluate_word(&state, ScriptGroup::Cyrillic, "здраво"),
            SpellStatus::Unsupported,
            "Serbian text must not be judged by the Russian dictionary"
        );
    }

    #[test]
    fn classification_is_language_independent() {
        // The (group, normalized word) pair does not depend on the active language;
        // only the cache partition does.
        let latin = classify_and_normalize("Casa").expect("latin word should classify");
        assert_eq!(latin, (ScriptGroup::Latin, "casa".to_string()));

        for language in TextLanguage::all() {
            let key = build_cache_key_for("Casa", language).expect("should classify");
            assert_eq!(key.group, ScriptGroup::Latin);
            assert_eq!(key.word, "casa");
            assert_eq!(key.language, language);
        }
    }

    /// The project word list round-trips through `settings.json` without touching the keys
    /// other writers own, and the append path keeps what was already stored.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn project_words_update_only_their_key() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
        let path = dir.path().join("settings.json");
        std::fs::write(&path, r#"{"OCR":{"engine":"paddle"},"canvas":{"bubble_type":"aside"}}"#).map_err(|err| err.to_string())?;
        save_project_spellcheck_words(&path, "Foo\nbar\nfoo\n")?;
        update_project_spellcheck_words(&path, |words| append_custom_word(words, "Baz"))?;
        assert_eq!(load_project_spellcheck_words(&path)?, "Foo\nbar\nBaz");
        let root: Value = serde_json::from_str(&std::fs::read_to_string(&path).map_err(|err| err.to_string())?).map_err(|err| err.to_string())?;
        assert_eq!(root["OCR"]["engine"], "paddle");
        assert_eq!(root["canvas"]["bubble_type"], "aside");
        Ok(())
    }

    /// A malformed or non-object `settings.json` is reported by both the reader and the
    /// writer and stays byte-identical; an absent one reads as an empty list.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn project_words_never_overwrite_malformed_settings() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
        let path = dir.path().join("settings.json");
        assert_eq!(load_project_spellcheck_words(&path)?, "");
        for seed in ["{ broken", "\"text\""] {
            std::fs::write(&path, seed).map_err(|err| err.to_string())?;
            assert!(load_project_spellcheck_words(&path).is_err());
            assert!(save_project_spellcheck_words(&path, "word").is_err());
            assert_eq!(std::fs::read_to_string(&path).map_err(|err| err.to_string())?, seed);
        }
        Ok(())
    }

    /// In-memory server for several URLs (full answers, and ranges from an offset).
    #[cfg(not(target_arch = "wasm32"))]
    struct MapFetcher {
        bodies: HashMap<&'static str, &'static [u8]>,
        requested: Mutex<Vec<String>>,
    }

    #[cfg(not(target_arch = "wasm32"))]
    impl ms_download::resumable::RangeFetcher for MapFetcher {
        fn fetch(&self, url: &str, offset: u64) -> Result<ms_download::resumable::FetchResponse, ms_download::resumable::FetchError> {
            use ms_download::resumable::{FetchError, FetchResponse, FetchStatus};
            let permanent = |detail: String| FetchError::Permanent { detail, status: None };
            self.requested.lock().map_err(|err| permanent(err.to_string()))?.push(url.to_string());
            let body = self.bodies.get(url).ok_or_else(|| permanent(format!("404 {url}")))?;
            let start = usize::try_from(offset).map_err(|err| permanent(err.to_string()))?;
            let rest = body.get(start..).ok_or_else(|| permanent("offset past the body".to_string()))?;
            let total = u64::try_from(body.len()).map_err(|err| permanent(err.to_string()))?;
            let status = if offset > 0 { FetchStatus::Partial } else { FetchStatus::Full };
            Ok(FetchResponse { status, total_len: Some(total), identity: None, content_type: None, body: Box::new(std::io::Cursor::new(rest.to_vec())) })
        }
    }

    /// A retry schedule without retries or sleeps.
    #[cfg(not(target_arch = "wasm32"))]
    fn no_retry() -> ms_download::resumable::RetryPolicy<'static> {
        ms_download::resumable::RetryPolicy { max_retries: 0, first_delay: Duration::ZERO, max_delay: Duration::ZERO, retry_after_cap: Duration::ZERO, wait_slice: Duration::from_millis(1), sleep: &|_| {} }
    }

    /// A test spec: `.aff` = "abc", `.dic` = "hello world" (sha256 of each written out).
    #[cfg(not(target_arch = "wasm32"))]
    fn test_spec() -> DictionarySpec<'static> {
        DictionarySpec {
            stem: "xx_XX",
            aff: PinnedDictionaryFile { url: "https://example.invalid/xx.aff", size: 3, sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad" },
            dic: PinnedDictionaryFile { url: "https://example.invalid/xx.dic", size: 11, sha256: "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9" },
        }
    }

    /// Bodies matching the pins are published as a discoverable pair, `.aff` fetched first,
    /// and no staging file stays behind.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn pinned_dictionary_download_publishes_verified_pair() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
        let spec = test_spec();
        let fetcher = MapFetcher { bodies: HashMap::from([(spec.aff.url, b"abc".as_slice()), (spec.dic.url, b"hello world".as_slice())]), requested: Mutex::new(Vec::new()) };
        download_dictionary_with(&fetcher, &no_retry(), dir.path(), spec)?;
        assert_eq!(fs::read(dir.path().join("xx_XX.aff")).map_err(|err| err.to_string())?, b"abc");
        assert_eq!(fs::read(dir.path().join("xx_XX.dic")).map_err(|err| err.to_string())?, b"hello world");
        let requested = fetcher.requested.lock().map_err(|err| err.to_string())?.clone();
        assert_eq!(requested, vec![spec.aff.url.to_string(), spec.dic.url.to_string()]);
        let files = discover_dictionary_files(dir.path());
        assert_eq!(files.iter().map(|files| files.stem.as_str()).collect::<Vec<_>>(), vec!["xx_XX"]);
        let names: Vec<_> = fs::read_dir(dir.path()).map_err(|err| err.to_string())?.filter_map(Result::ok).map(|entry| entry.file_name()).collect();
        assert_eq!(names.len(), 2, "only the published pair may remain: {names:?}");
        Ok(())
    }

    /// A `.dic` whose bytes differ from the pin (same size) is never published: the pair
    /// stays undiscoverable and its staging file is removed.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn pinned_dictionary_download_refuses_a_mismatching_body() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
        let spec = test_spec();
        let fetcher = MapFetcher { bodies: HashMap::from([(spec.aff.url, b"abc".as_slice()), (spec.dic.url, b"HELLO WORLD".as_slice())]), requested: Mutex::new(Vec::new()) };
        let err = download_dictionary_with(&fetcher, &no_retry(), dir.path(), spec).expect_err("hash mismatch");
        assert!(err.contains(spec.dic.url), "{err}");
        assert!(!dir.path().join("xx_XX.dic").exists());
        assert!(!dir.path().join("xx_XX.dic.part").exists());
        assert!(discover_dictionary_files(dir.path()).is_empty());
        Ok(())
    }

    /// An already-matching `.aff` (a lone one left by an earlier failure) is kept without a
    /// request; only the `.dic` is fetched.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn pinned_dictionary_download_keeps_a_matching_file() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
        let spec = test_spec();
        fs::write(dir.path().join("xx_XX.aff"), b"abc").map_err(|err| err.to_string())?;
        let fetcher = MapFetcher { bodies: HashMap::from([(spec.dic.url, b"hello world".as_slice())]), requested: Mutex::new(Vec::new()) };
        download_dictionary_with(&fetcher, &no_retry(), dir.path(), spec)?;
        let requested = fetcher.requested.lock().map_err(|err| err.to_string())?.clone();
        assert_eq!(requested, vec![spec.dic.url.to_string()]);
        Ok(())
    }

    /// Every shipped pin names a fixed commit (no branch), a positive size and a
    /// 64-hex lowercase sha256.
    #[test]
    fn every_dictionary_is_pinned_to_a_commit_with_size_and_sha256() {
        for language in TextLanguage::all() {
            let spec = dictionary_spec(language);
            for file in [spec.aff, spec.dic] {
                assert!(
                    file.url.starts_with(libreoffice_dictionaries_base!()) || file.url.starts_with(wooorm_dictionaries_base!()),
                    "url not under a pinned base: {}",
                    file.url
                );
                assert!(!file.url.contains("/master/") && !file.url.contains("/main/"), "branch url: {}", file.url);
                assert!(file.size > 0, "zero size pin: {}", file.url);
                assert!(file.sha256.len() == 64 && file.sha256.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)), "bad sha256 pin: {}", file.url);
            }
        }
    }
}
