/*
FILE OVERVIEW: crates/ms-tab-translation/src/machine_translation.rs
Background machine-translation controller for Translation tab.

Main types:
- `MtService`: translation provider selector (`Google` + `Yandex` + `DeepL`).
- `AiMtOptions`: AI API translation settings, ImageBubble visual detail, and project context
  snapshot.
- `MtTranslateItem` / `MtTranslateRequest`: per-bubble input and batch request payload, including
  optional ImageBubble multimodal payloads for AI API translation.
- `MtControllerEvent`: UI-facing worker events (including the rate-limit wait status
  `RateLimitWait` / `MtRateLimitWait` and the rate-limit stop `RunRateLimited`).
- `MtRunIssue` / `MtRunIssueKind`: the last run's per-bubble failures and content warnings, kept
  by the controller (`run_issues`) for the panel's warnings list and logged once there.
- `TranslationMtController`: MT run lifecycle with immediate cancel semantics.
- `ActiveMtRun`: currently active run-thread metadata (`run_id`, cancel switch, handle).
- `AiMtRun` / `MtRunCounts`: one AI API run's identity, languages, settings, channel and cancel
  switch (shared by the batched and per-ImageBubble drivers), and an MT run's running totals.
- `MtRunCancel`: a run's cancel switch: the flag checked between batches/items plus the run's
  own `GenerationTracker` (live phase / received chars of the AI API request in flight).

Runtime model:
- each MT run is executed in its own background thread (GUI thread is never blocked);
- `request_cancel` marks run cancelled, closes its generation tracker (which aborts the AI API
  HTTP request in flight and every later one of that run) and detaches the thread immediately;
- every AI API request runs through `ms_ai_api::exec_chat_validated` (tracked streaming plus ONE
  format-repair retry); a stopped request ends the run through the ordinary cancelled path
  (`RunCancelled`, no error);
- detached/stale run events are ignored by `run_id` and never touch canvas state.

Backend helper:
- `translate_texts_via_translator` dispatches into `machine_translators` backends (built-in or
  browser, by the live transport) with a detached limiter call (`MtCall::detached`: shared limiter, no cancel, silent waits); its
  public String signature serves the cleaning tab's prompt translator.
- The plain-MT run loop (`PlainMtRun`) builds ONE backend per run (`machine_translators::
  run_session` for the service and its live transport, `mt_transport::current`) and one
  `MtCall::for_run` (the run's cancel flag + a reporter that sends `WorkerEvent::RateLimitWait`,
  limiter waits and browser-attention notices alike, `MtRateLimitWaitReason`). It hands the
  provider `preferred_batch_size` consecutive bubbles per call and emits one result / progress
  event per bubble in order. A text failing with `MtItemErrorKind::CoolingDown` stops the run
  (`RunRateLimited`); `ServiceUnavailable` stops it with `RunFailed` (the browser extension is
  not usable); `Cancelled` ends it as a cancelled run.
- AI API translation sends JSON groups with bubble IDs and characters, sends ImageBubble binaries
  only in the active multimodal request, keeps text-only chat history across batches, and prunes old
  turns by an approximate context budget.
- Answers are read and validated element by element by `ai_mt_response::BatchCollector`: valid
  items are applied as soon as an answer arrives (before any retry), the one repair retry re-asks
  only the missing / invalid ids, and still-missing items become per-item failures. The retained
  chat history of a batch is exactly its user message plus ONE assistant turn holding the
  collector's canonical JSON of the accepted items (`history_json`), never the raw answer or the
  repair turns, so the two-messages-per-batch pruning and the history rewrite stay valid.
- Strict JSON (`AiMtOptions::strict_json`, opt-in): requests carry a provider JSON schema
  (`ai_mt_response::strict_answer_schema`; batches answer `{"items": [...]}`); a provider that
  rejects it is answered without it, and the rest of the run stops sending it.

Per-ImageBubble mode (`AiMtOptions::image_mode == ImagesOnly`):
- `run_ai_imagebubble_translate_async` translates one ImageBubble per request. Every non-target
  bubble is appended (text only, chosen `AiMtContextSource` original/translation) to an append-only
  chapter-context prefix; the request is laid out as system(static) + system(context, cached) +
  user(target image + instruction). Because the context is append-only and image binaries never
  enter it, request N+1's input has request N's as a literal prefix, so provider prompt caching
  reuses it (Anthropic: message-level `CacheControl`; OpenAI-style: stable `prompt_cache_key`).

Context replicas:
- `MtTranslateItem::needs_translation == false` marks an already-translated replica included only as
  ordered read-only context (with its existing translation). `split_ai_mt_batches` keeps such
  replicas in reading order around the translatable ones but cuts each batch right after its
  `batch_size`-th translatable replica, so context past a reached per-batch limit is deferred to a
  later window. Context replicas are flagged `"context": true` in the prompt and are never returned,
  counted, or reported as failures.
- Which title documents (notes template, characters, terms) a system prompt reads is decided only by
  `project_context_sources`; a single-image session reads none of them. An unreadable notes
  template, character roster or term list (anything but "not found" / absent) is logged with its
  path and the prompt's failures reach the tab as ONE run-level `MtControllerEvent::ContextNotice`
  (one line each); the prompt is built without those blocks (`MtSystemPrompt`).

ImageBubbles in AI API MT:
- Attached only when ImageBubble inclusion is on and the model is not listed as text-only
  (`ms_ai_api::image_input_support` != `NotSupported`), in ordered message parts at the chosen
  visual detail; their answer needs `original_text` plus `translation`. A multi-area ImageBubble
  is ONE item whose `MtImageInput.areas` lists every area (description, current original,
  image-relative bbox); the answer `{id, areas:[{original_text, translation}, ...]}` is applied
  only with exactly `area_count` areas (`CanvasView::apply_machine_translation_areas`).
- Binary parts are sent only in the active request; the retained chat history stores a
  text-only record of the batch, so image bytes never consume the context budget.

Run contracts:
- Events are accepted only for the active run id. A plain-MT Stop seen right after a provider
  call returned ends the run with `RunCancelled` WITHOUT applying that call's results (with the
  browser transport's batches of up to 20 texts that drops what the call received). A browser
  tab needing the user arrives as `RateLimitWait` with reason `BrowserAttention`.
- Progress events carry translated / error counts, approximate context usage and the number of
  replicas pruned. Strict JSON is persisted as `machine_translation.ai_api.strict_json`
  (default off).
- `build_ai_mt_request_preview` assembles the first AI request (system prompt + first batch with
  decoded inline images) without contacting the provider, reusing the run's exact item sort,
  batch split and `build_ai_mt_user_parts` ordering.
- Logging: every AI run writes `[MT][run <id>]` lines to `runtime_log` — a run-start summary
  (service, model, batch and item counts, image bubbles, image detail, context budget), one line
  per batch before the request and one after the response, the per-batch and final totals; raw
  provider errors are logged before being wrapped into `RunFailed`. Never API keys or image
  bytes.
*/

// AI API machine translation runs over `genai` (reached through `ms_ai_api`, which also
// owns the credential-store API keys and the async bridge), native-only and not compiled
// for wasm. The controller, worker threads, and command/event enums stay target-neutral;
// only the bodies that touch `genai` are gated behind `not(target_arch = "wasm32")` below.
#[cfg(not(target_arch = "wasm32"))]
use std::collections::VecDeque;
use std::fs;
use std::io::Cursor;
use std::panic::{self, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::Duration;
use ms_thread::{self as thread, JoinHandle};

use super::machine_translators::{self, MachineTranslatorBackend, MtItemError, MtItemErrorKind};
use super::machine_translators::deepl::DeeplMtBackend;
use super::machine_translators::google::GoogleMtBackend;
use super::machine_translators::yandex::YandexMtBackend;
use crate::mt_limits::call::{MtCall, MtWaitReason, MtWaitStatus, whole_seconds_ceil};
use crate::mt_limits::registry::MtLimiterRegistry;
use crate::mt_transport;
use ms_config::mt_transport::MtTransport;
use ms_ai_api::{AiApiService, GenerationSnapshot, GenerationTracker};
#[cfg(not(target_arch = "wasm32"))]
use ms_ai_api::{AiApiError, Validation, exec_chat_validated};
#[cfg(not(target_arch = "wasm32"))]
use ms_ai_api::structured::json_spec_format;
#[cfg(not(target_arch = "wasm32"))]
use crate::ai_mt_response::{AiMtTranslation, AnswerForm, BatchCollector, ExpectedKind, content_warnings, strict_answer_schema};
#[cfg(not(target_arch = "wasm32"))]
use ms_ai_api::AiApiTarget;
#[cfg(not(target_arch = "wasm32"))]
use ms_ai_api::client::{block_on, build_client};
#[cfg(not(target_arch = "wasm32"))]
use ms_ai_api::keys::read_api_key;
#[cfg(not(target_arch = "wasm32"))]
use ms_ai_api::model_id::model_iden;
use ms_models::SessionCapabilities;
use ms_project::{Bubble, ProjectData};
#[cfg(not(target_arch = "wasm32"))]
use ms_log::runtime_log;
use ms_tabs_simple::characters::load_characters_for_notes;
use ms_tabs_simple::terms::load_terms_for_notes;
use crate::panels::bubbles::bubble_extra_string;
use ms_project::BubbleOrderMode;
use ms_project::bubble_order::BubbleSortKey;
#[cfg(not(target_arch = "wasm32"))]
use ms_ai_api::genai::chat::{
    CacheControl, ChatMessage, ChatOptions, ChatRequest, ContentPart, ReasoningEffort,
};
use serde_json::Value;

const MT_EVENT_POLL_BUDGET: usize = 64;
const AI_MT_CONTEXT_CHAR_BUDGET: usize = 120_000;

#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub enum MtService {
    Google,
    Yandex,
    Deepl,
}

impl MtService {
    pub fn key(self) -> &'static str {
        match self {
            MtService::Google => "google",
            MtService::Yandex => "yandex",
            MtService::Deepl => "deepl",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            MtService::Google => "Google",
            MtService::Yandex => "Yandex",
            MtService::Deepl => "DeepL",
        }
    }

    pub fn from_key(raw: &str) -> Option<Self> {
        let key = raw.trim().to_ascii_lowercase();
        match key.as_str() {
            "google" => Some(MtService::Google),
            "yandex" => Some(MtService::Yandex),
            "deepl" => Some(MtService::Deepl),
            _ => None,
        }
    }

    pub fn all() -> &'static [Self] {
        &[MtService::Google, MtService::Yandex, MtService::Deepl]
    }
}

#[derive(Debug, Clone)]
pub struct MtTranslateItem {
    pub bubble_id: i64,
    pub page_idx: usize,
    pub img_v: f32,
    pub order: i32,
    pub character: String,
    pub text: String,
    pub existing_translation: String,
    pub image: Option<MtImageInput>,
    /// When `false`, this replica is already translated and is included only as ordered read-only
    /// context for the AI batch: it is shown to the model (with its `existing_translation`) so the
    /// model keeps the correct reading order and dialogue continuity, but it is never translated and
    /// never reported back as a result. Always `true` for the non-AI translators.
    pub needs_translation: bool,
}

#[derive(Debug, Clone)]
pub struct MtImageInput {
    pub description: String,
    pub source: MtImageSource,
    /// Text areas of a multi-area image bubble. Always holds at least one entry; when it holds more
    /// than one the AI request/response use the per-area protocol (each area gets its own
    /// `original_text` + `translation`).
    pub areas: Vec<MtImageArea>,
}

impl MtImageInput {
    /// True when the image bubble has more than one text area and should use the per-area protocol.
    #[must_use]
    pub fn is_multi_area(&self) -> bool {
        self.areas.len() > 1
    }
}

/// One text area of an image bubble as sent to the AI translator.
#[derive(Debug, Clone)]
pub struct MtImageArea {
    pub description: String,
    pub original: String,
    /// Area bounding box relative to the sent image (`[x1,y1,x2,y2]`, 0..1) when known (page-crop
    /// bubbles), giving the model a positional hint for which region the area refers to.
    pub rel_bbox: Option<[f32; 4]>,
}

#[derive(Debug, Clone)]
pub enum MtImageSource {
    ExternalPath(String),
    PageCrop {
        page_idx: usize,
        crop_rect: [f32; 4],
    },
}

#[derive(Debug, Clone)]
pub struct MtTranslateRequest {
    pub service: MtService,
    pub source_lang: String,
    pub target_lang: String,
    pub items: Vec<MtTranslateItem>,
    pub ai_api: Option<AiMtOptions>,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum AiMtSortMode {
    Height,
    Number,
}

impl AiMtSortMode {
    pub fn key(self) -> &'static str {
        match self {
            Self::Height => "height",
            Self::Number => "number",
        }
    }

    pub fn from_key(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "number" | "id" => Self::Number,
            _ => Self::Height,
        }
    }

    /// The bubble order this mode sorts by. The panel's own switch and key stay; only the
    /// comparison is shared with the rest of the program.
    #[must_use]
    fn bubble_order_mode(self) -> BubbleOrderMode {
        match self {
            Self::Height => BubbleOrderMode::Height,
            Self::Number => BubbleOrderMode::Order,
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum AiMtReasoning {
    None,
    Low,
    Medium,
    High,
    XHigh,
}

impl AiMtReasoning {
    pub const ALL: [Self; 5] = [Self::None, Self::Low, Self::Medium, Self::High, Self::XHigh];

    pub fn key(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::None => t!("translation.mt.reasoning_none"),
            Self::Low => t!("translation.mt.reasoning_low"),
            Self::Medium => t!("translation.mt.reasoning_medium"),
            Self::High => t!("translation.mt.reasoning_high"),
            Self::XHigh => t!("translation.mt.reasoning_very_high"),
        }
    }

    pub fn from_key(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" => Self::Low,
            "medium" => Self::Medium,
            "high" => Self::High,
            "xhigh" | "x_high" => Self::XHigh,
            _ => Self::None,
        }
    }

    /// Maps to the `genai` reasoning-effort enum. Native-only: `genai` is not
    /// compiled for the web build.
    #[cfg(not(target_arch = "wasm32"))]
    fn to_genai(self) -> Option<ReasoningEffort> {
        match self {
            Self::None => None,
            Self::Low => Some(ReasoningEffort::Low),
            Self::Medium => Some(ReasoningEffort::Medium),
            Self::High => Some(ReasoningEffort::High),
            Self::XHigh => Some(ReasoningEffort::XHigh),
        }
    }
}

const AI_MT_LOW_DETAIL_MAX_EDGE_PX: u32 = 512;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum AiMtImageDetail {
    Auto,
    Low,
    High,
}

impl AiMtImageDetail {
    pub const ALL: [Self; 3] = [Self::Auto, Self::Low, Self::High];

    pub fn key(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Low => "low",
            Self::High => "high",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Auto => t!("translation.mt.image_detail_auto"),
            Self::Low => t!("translation.mt.image_detail_low"),
            Self::High => t!("translation.mt.image_detail_high"),
        }
    }

    pub fn from_key(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" | "jpeg60" | "jpeg_60" => Self::Low,
            "high" | "jpeg92" | "jpeg_92" | "lossless" | "lossless_png" | "png" => Self::High,
            _ => Self::Auto,
        }
    }

    fn max_edge_px(self) -> Option<u32> {
        match self {
            Self::Low => Some(AI_MT_LOW_DETAIL_MAX_EDGE_PX),
            Self::Auto | Self::High => None,
        }
    }
}

/// Whether the AI translator runs in the normal batched mode or in the per-ImageBubble mode.
///
/// In [`AiMtImageMode::ImagesOnly`] every translatable item is a single ImageBubble translated in
/// its own request, preceded by the full chapter context up to that bubble (rendered as text only).
/// The request layout is built so providers can reuse the cached input prefix across the chapter's
/// image requests (see `run_ai_imagebubble_translate_async`).
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum AiMtImageMode {
    Normal,
    ImagesOnly,
}

impl AiMtImageMode {
    pub fn key(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::ImagesOnly => "images_only",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Normal => t!("translation.mt.mode_normal"),
            Self::ImagesOnly => t!("translation.mt.mode_images_only"),
        }
    }

    pub fn from_key(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "images_only" | "images" | "imagebubble" | "image_bubble" => Self::ImagesOnly,
            _ => Self::Normal,
        }
    }
}

/// Which text of a context bubble is shown to the model in [`AiMtImageMode::ImagesOnly`]: the source
/// original or the existing translation. Switchable from the panel. `Translation` falls back to the
/// original when a context bubble has no translation yet, so continuity is preserved either way.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum AiMtContextSource {
    Original,
    Translation,
}

impl AiMtContextSource {
    pub fn key(self) -> &'static str {
        match self {
            Self::Original => "original",
            Self::Translation => "translation",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Original => t!("translation.common.original_label"),
            Self::Translation => t!("translation.common.translation_label"),
        }
    }

    pub fn from_key(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "original" | "source" => Self::Original,
            _ => Self::Translation,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AiMtOptions {
    pub service: AiApiService,
    /// Server address of a compatible AI API service, as typed (validated when the run starts).
    pub base_url: String,
    pub model: String,
    pub system_instruction: String,
    pub sort_mode: AiMtSortMode,
    pub use_character_names: bool,
    pub use_notes_prompt: bool,
    pub include_characters: bool,
    pub include_terms: bool,
    pub batch_size: usize,
    pub reasoning: AiMtReasoning,
    pub context_limit_percent: u8,
    pub include_existing_translation: bool,
    pub image_detail: AiMtImageDetail,
    pub image_mode: AiMtImageMode,
    pub image_context_source: AiMtContextSource,
    /// Ask the provider for structured output (a JSON schema of the answer); off by default.
    pub strict_json: bool,
    /// What the open session offers; `title_documents` decides whether the project-context
    /// documents (notes, characters, terms) are read at all (`project_context_sources`).
    pub session_caps: SessionCapabilities,
    pub project: ProjectData,
}

/// Whole minutes in `secs`, rounded up and at least 1: the "try again in about N min" figure
/// of the rate-limit messages (`translation.mt.rate_limit.*`, `translation.tab.mt_rate_limited_*`).
#[must_use]
pub(crate) fn whole_minutes_ceil(secs: u64) -> u64 {
    secs.div_ceil(60).max(1)
}

/// What a reported run wait is waiting for (the panel words the notice by it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MtRateLimitWaitReason {
    /// The service's request limiter (spacing, a request budget, another request in flight, a
    /// short cooldown).
    Limiter,
    /// The browser tab of the service needs the user (a captcha or consent page): "solve the
    /// check in the browser tab". Always without `remaining_secs`.
    BrowserAttention,
}

/// A run waiting for a service's request limiter or for the user in the browser, as the MT
/// panel shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MtRateLimitWait {
    /// The service being waited for.
    pub service: MtService,
    /// Whole seconds left (rounded up) when known; `None` = waiting for another request of the
    /// service that is still in flight, or for the user.
    pub remaining_secs: Option<u32>,
    /// What the run waits for.
    pub reason: MtRateLimitWaitReason,
}

impl MtRateLimitWait {
    /// The panel form of a wait report.
    fn from_status(status: MtWaitStatus) -> Self {
        let remaining_secs = status.remaining.map(|left| u32::try_from(whole_seconds_ceil(left)).unwrap_or(u32::MAX));
        let reason = match status.reason {
            MtWaitReason::Limiter => MtRateLimitWaitReason::Limiter,
            MtWaitReason::BrowserAttention => MtRateLimitWaitReason::BrowserAttention,
        };
        Self { service: status.service, remaining_secs, reason }
    }
}

#[derive(Debug, Clone)]
pub enum MtControllerEvent {
    RunStarted {
        total: usize,
    },
    ItemTranslated {
        bubble_id: i64,
        translated_text: String,
        original_text: Option<String>,
    },
    /// Per-area result for a multi-area image bubble: one `(original_text, translation)` per text
    /// area in order.
    ItemAreasTranslated {
        bubble_id: i64,
        areas: Vec<(String, String)>,
    },
    RunFinished {
        translated: usize,
        errors: usize,
    },
    RunCancelled {
        translated: usize,
        errors: usize,
    },
    RunFailed {
        error: String,
    },
    /// A run-level notice that does not stop the run (a project-context document could not be
    /// read and the requests go without it). Localized text, already logged by the worker.
    ContextNotice {
        notice: String,
    },
    Progress {
        translated: usize,
        errors: usize,
        total: usize,
        context_used_chars: usize,
        context_budget_chars: usize,
        pruned_replicas: usize,
    },
    /// The run waits for a service's request limiter (`Some`), or that wait ended (`None`).
    /// Only waits long enough to notice are reported.
    RateLimitWait {
        wait: Option<MtRateLimitWait>,
    },
    /// The run stopped because `service` limits requests for longer than a run waits; the
    /// remaining bubbles stay untranslated. `retry_in_secs` = when the service is usable again.
    RunRateLimited {
        service: MtService,
        translated: usize,
        errors: usize,
        retry_in_secs: u64,
    },
}

/// Whether a run issue is a failure (nothing applied) or a warning (applied, but doubtful).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MtRunIssueKind {
    /// The bubble got no translation.
    Failed,
    /// The translation was applied but a content check marked it.
    Warning,
}

/// One entry of the last run's issue list (`TranslationMtController::run_issues`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MtRunIssue {
    pub bubble_id: i64,
    pub kind: MtRunIssueKind,
    /// Localized reason.
    pub text: String,
}

/// One run's cancel switch, shared by the controller and the run thread. The run's
/// `GenerationTracker` is fresh per run, so a detached (cancelled) run can never touch the
/// progress shown for the next one.
#[derive(Debug, Clone)]
struct MtRunCancel {
    /// Checked by the run between batches and items.
    requested: Arc<AtomicBool>,
    /// Live state of the run's AI API request in flight; closed on cancel, which aborts it.
    generation: GenerationTracker,
}

impl MtRunCancel {
    fn new() -> Self {
        Self { requested: Arc::new(AtomicBool::new(false)), generation: GenerationTracker::new() }
    }

    /// Cancels the run: sets the flag, THEN closes the tracker, so a run whose request returns
    /// `AiApiError::Cancelled` always sees the flag set (the tracker's mutex orders the two) and
    /// no request of this run can start after a flag check that ran just before the cancel.
    fn request(&self) {
        self.requested.store(true, Ordering::Relaxed);
        self.generation.close();
    }

    fn is_requested(&self) -> bool {
        self.requested.load(Ordering::Relaxed)
    }
}

#[derive(Debug)]
struct ActiveMtRun {
    run_id: u64,
    cancel_requested: MtRunCancel,
    thread: JoinHandle<()>,
}

#[derive(Debug)]
pub struct TranslationMtController {
    busy: bool,
    next_run_id: u64,
    active_run: Option<ActiveMtRun>,
    detached_run_threads: Vec<JoinHandle<()>>,
    evt_tx: Sender<WorkerEvent>,
    evt_rx: Receiver<WorkerEvent>,
    /// Failures and warnings of the active or last run, in arrival order; cleared when a new
    /// run starts.
    run_issues: Vec<MtRunIssue>,
}

impl Default for TranslationMtController {
    fn default() -> Self {
        Self::new()
    }
}

impl TranslationMtController {
    pub fn new() -> Self {
        let (evt_tx, evt_rx) = mpsc::channel::<WorkerEvent>();
        Self {
            busy: false,
            next_run_id: 1,
            active_run: None,
            detached_run_threads: Vec::new(),
            evt_tx,
            evt_rx,
            run_issues: Vec::new(),
        }
    }

    pub fn is_busy(&self) -> bool {
        self.busy
    }

    pub fn start_translation(&mut self, request: MtTranslateRequest) -> Result<(), String> {
        if self.busy {
            return Err(t!("translation.mt.already_running_status").to_string());
        }
        if request.items.is_empty() {
            return Err(t!("translation.mt.no_bubbles_status").to_string());
        }

        self.reap_detached_run_threads();
        let run_id = self.next_run_id;
        self.next_run_id = self.next_run_id.saturating_add(1);
        let cancel_requested = MtRunCancel::new();
        let run_cancel_requested = cancel_requested.clone();
        let evt_tx = self.evt_tx.clone();

        let thread = thread::spawn(move || {
            let result = panic::catch_unwind(AssertUnwindSafe(|| {
                run_translate_request(run_id, request, &evt_tx, &run_cancel_requested);
            }));
            if result.is_err() {
                let _ = evt_tx.send(WorkerEvent::RunFailed {
                    run_id,
                    error: t!("translation.mt.worker_crashed_error").to_string(),
                });
            }
        });

        self.active_run = Some(ActiveMtRun {
            run_id,
            cancel_requested,
            thread,
        });
        self.busy = true;
        self.run_issues.clear();
        Ok(())
    }

    /// Per-bubble failures and content warnings of the active or last run (empty before the
    /// first run), for the panel's warnings list.
    pub fn run_issues(&self) -> &[MtRunIssue] {
        &self.run_issues
    }

    /// Records (and logs) one issue of the active run.
    fn record_issue(&mut self, bubble_id: i64, kind: MtRunIssueKind, text: String) {
        let label = match kind {
            MtRunIssueKind::Failed => "failed",
            MtRunIssueKind::Warning => "warning",
        };
        ms_log::runtime_log::log_warn(format!("[MT] bubble {bubble_id} {label}: {}", text.replace('\n', " ")));
        self.run_issues.push(MtRunIssue { bubble_id, kind, text });
    }

    /// Live state of the active run's AI API request (inactive when no run is active, for the
    /// legacy translators, and between two requests).
    pub fn generation_snapshot(&self) -> GenerationSnapshot {
        self.active_run.as_ref().map_or(GenerationSnapshot::IDLE, |run| run.cancel_requested.generation.snapshot())
    }

    /// Cancels the active run (flag + its AI API request in flight, see `MtRunCancel::request`)
    /// and detaches its thread. Returns `false` when nothing was running.
    pub fn request_cancel(&mut self) -> bool {
        if !self.busy {
            return false;
        }
        self.busy = false;
        if let Some(run) = self.active_run.take() {
            run.cancel_requested.request();
            self.detached_run_threads.push(run.thread);
            return true;
        }
        false
    }

    pub fn poll_events(&mut self) -> Vec<MtControllerEvent> {
        self.reap_detached_run_threads();
        let mut out = Vec::new();

        for _ in 0..MT_EVENT_POLL_BUDGET {
            match self.evt_rx.try_recv() {
                Ok(WorkerEvent::RunStarted { run_id, total }) => {
                    if self.is_active_run(run_id) {
                        out.push(MtControllerEvent::RunStarted { total });
                    }
                }
                Ok(WorkerEvent::ItemTranslated {
                    run_id,
                    bubble_id,
                    translated_text,
                    original_text,
                }) => {
                    if self.is_active_run(run_id) {
                        out.push(MtControllerEvent::ItemTranslated {
                            bubble_id,
                            translated_text,
                            original_text,
                        });
                    }
                }
                Ok(WorkerEvent::ItemAreasTranslated {
                    run_id,
                    bubble_id,
                    areas,
                }) => {
                    if self.is_active_run(run_id) {
                        out.push(MtControllerEvent::ItemAreasTranslated { bubble_id, areas });
                    }
                }
                Ok(WorkerEvent::ItemFailed {
                    run_id,
                    bubble_id,
                    error,
                }) => {
                    if self.is_active_run(run_id) {
                        self.record_issue(bubble_id, MtRunIssueKind::Failed, error);
                    }
                }
                Ok(WorkerEvent::ItemWarning {
                    run_id,
                    bubble_id,
                    warning,
                }) => {
                    if self.is_active_run(run_id) {
                        self.record_issue(bubble_id, MtRunIssueKind::Warning, warning);
                    }
                }
                Ok(WorkerEvent::RunFinished {
                    run_id,
                    translated,
                    errors,
                }) => {
                    if self.is_active_run(run_id) {
                        self.finish_active_run();
                        out.push(MtControllerEvent::RunFinished { translated, errors });
                    }
                }
                Ok(WorkerEvent::RunCancelled {
                    run_id,
                    translated,
                    errors,
                }) => {
                    if self.is_active_run(run_id) {
                        self.finish_active_run();
                        out.push(MtControllerEvent::RunCancelled { translated, errors });
                    }
                }
                Ok(WorkerEvent::RunFailed { run_id, error }) => {
                    if self.is_active_run(run_id) {
                        self.finish_active_run();
                        out.push(MtControllerEvent::RunFailed { error });
                    }
                }
                Ok(WorkerEvent::ContextNotice { run_id, notice }) => {
                    if self.is_active_run(run_id) {
                        out.push(MtControllerEvent::ContextNotice { notice });
                    }
                }
                Ok(WorkerEvent::Progress {
                    run_id,
                    translated,
                    errors,
                    total,
                    context_used_chars,
                    context_budget_chars,
                    pruned_replicas,
                }) => {
                    if self.is_active_run(run_id) {
                        out.push(MtControllerEvent::Progress {
                            translated,
                            errors,
                            total,
                            context_used_chars,
                            context_budget_chars,
                            pruned_replicas,
                        });
                    }
                }
                Ok(WorkerEvent::RateLimitWait { run_id, wait }) => {
                    if self.is_active_run(run_id) {
                        out.push(MtControllerEvent::RateLimitWait { wait });
                    }
                }
                Ok(WorkerEvent::RunRateLimited {
                    run_id,
                    service,
                    translated,
                    errors,
                    retry_in_secs,
                }) => {
                    if self.is_active_run(run_id) {
                        self.finish_active_run();
                        out.push(MtControllerEvent::RunRateLimited { service, translated, errors, retry_in_secs });
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.finish_active_run();
                    out.push(MtControllerEvent::RunFailed {
                        error: t!("translation.mt.worker_disconnected_error").to_string(),
                    });
                    break;
                }
            }
        }

        out
    }

    fn is_active_run(&self, run_id: u64) -> bool {
        self.active_run
            .as_ref()
            .is_some_and(|active| active.run_id == run_id)
    }

    fn finish_active_run(&mut self) {
        self.busy = false;
        if let Some(run) = self.active_run.take() {
            if run.thread.is_finished() {
                let _ = run.thread.join();
            } else {
                self.detached_run_threads.push(run.thread);
            }
        }
    }

    fn reap_detached_run_threads(&mut self) {
        if self.detached_run_threads.is_empty() {
            return;
        }
        let mut still_running = Vec::with_capacity(self.detached_run_threads.len());
        for thread in self.detached_run_threads.drain(..) {
            if thread.is_finished() {
                let _ = thread.join();
            } else {
                still_running.push(thread);
            }
        }
        self.detached_run_threads = still_running;
    }
}

impl Drop for TranslationMtController {
    fn drop(&mut self) {
        self.busy = false;
        if let Some(run) = self.active_run.take() {
            run.cancel_requested.request();
            self.detached_run_threads.push(run.thread);
        }
        self.reap_detached_run_threads();
    }
}

#[derive(Debug)]
enum WorkerEvent {
    RunStarted {
        run_id: u64,
        total: usize,
    },
    ItemTranslated {
        run_id: u64,
        bubble_id: i64,
        translated_text: String,
        original_text: Option<String>,
    },
    ItemAreasTranslated {
        run_id: u64,
        bubble_id: i64,
        areas: Vec<(String, String)>,
    },
    ItemFailed {
        run_id: u64,
        bubble_id: i64,
        error: String,
    },
    /// A translation was applied, but a content check marked it (`ai_mt_response::ContentWarning`).
    ItemWarning {
        run_id: u64,
        bubble_id: i64,
        warning: String,
    },
    RunFinished {
        run_id: u64,
        translated: usize,
        errors: usize,
    },
    RunCancelled {
        run_id: u64,
        translated: usize,
        errors: usize,
    },
    RunFailed {
        run_id: u64,
        error: String,
    },
    /// See `MtControllerEvent::ContextNotice`.
    ContextNotice {
        run_id: u64,
        notice: String,
    },
    Progress {
        run_id: u64,
        translated: usize,
        errors: usize,
        total: usize,
        context_used_chars: usize,
        context_budget_chars: usize,
        pruned_replicas: usize,
    },
    /// See `MtControllerEvent::RateLimitWait`.
    RateLimitWait {
        run_id: u64,
        wait: Option<MtRateLimitWait>,
    },
    /// See `MtControllerEvent::RunRateLimited`; the run's last event.
    RunRateLimited {
        run_id: u64,
        service: MtService,
        translated: usize,
        errors: usize,
        retry_in_secs: u64,
    },
}

/// Sends one worker event to the controller.
fn send_worker_event(evt_tx: &Sender<WorkerEvent>, event: WorkerEvent) {
    // The receiver lives in the controller and is gone only after the controller was dropped
    // (tab closed, run detached): nobody is left to tell, so a failed send is not an error.
    let _ = evt_tx.send(event);
}

fn run_translate_request(
    run_id: u64,
    request: MtTranslateRequest,
    evt_tx: &Sender<WorkerEvent>,
    cancel_requested: &MtRunCancel,
) {
    let MtTranslateRequest {
        service,
        source_lang,
        target_lang,
        items,
        ai_api,
    } = request;
    // Context-only replicas (already translated, included for ordering) are not counted as work:
    // progress totals reflect only the replicas that actually need translation.
    let total = items.iter().filter(|item| item.needs_translation).count();
    let _ = evt_tx.send(WorkerEvent::RunStarted { run_id, total });

    if let Some(ai_options) = ai_api {
        let run = AiMtRun { run_id, source_lang: &source_lang, target_lang: &target_lang, options: ai_options, evt_tx, cancel: cancel_requested };
        run_ai_translate_request(&run, items);
        return;
    }

    // ONE backend per run, so a provider keeps its run-scoped state (pooled agent, endpoint
    // memory, the browser connection check) across every bubble; the limiter call carries the
    // run's cancel flag and forwards its wait reports to the panel. The transport is read once:
    // a switch in the panel applies to the next run.
    let transport = mt_transport::current(service);
    ms_log::runtime_log::log_info(format!("[MT] run {run_id}: {} over the {} transport, {total} bubble(s)", service.title(), transport.token()));
    let backend = machine_translators::run_session(service, transport, &cancel_requested.requested);
    let report_wait = |status: Option<MtWaitStatus>| {
        send_worker_event(evt_tx, WorkerEvent::RateLimitWait { run_id, wait: status.map(MtRateLimitWait::from_status) });
    };
    let call = MtCall::for_run(MtLimiterRegistry::shared(), &cancel_requested.requested, &report_wait);
    let run = PlainMtRun { run_id, service, source_lang: &source_lang, target_lang: &target_lang, total, evt_tx };
    run.run(backend.as_ref(), &call, items);
}

/// One plain (non-AI) machine-translation run: its identity, languages and event channel.
struct PlainMtRun<'a> {
    run_id: u64,
    service: MtService,
    source_lang: &'a str,
    target_lang: &'a str,
    /// Bubbles that need translation (the progress total).
    total: usize,
    evt_tx: &'a Sender<WorkerEvent>,
}

impl PlainMtRun<'_> {
    /// Translates the items that need it, `backend.preferred_batch_size()` consecutive bubbles
    /// per backend call, and emits one `ItemTranslated` / `ItemFailed` plus one `Progress` per
    /// bubble in input order, then exactly one terminal event: `RunFinished`, `RunCancelled`
    /// (the cancel flag is checked before and after every call; a `Cancelled` item also ends
    /// the run), `RunRateLimited` (the first `CoolingDown` item fails) or `RunFailed` (a
    /// `ServiceUnavailable` item: the transport cannot serve any later text; its message is the
    /// run's error, the item itself is not counted). A stop-kind item ends the run only after
    /// its whole batch was applied: every `Ok` and `Failed` result of the batch is still
    /// emitted; the remaining stop-kind items and later batches stay untranslated (not
    /// counted). The first stop-kind item decides the terminal event.
    fn run(&self, backend: &dyn MachineTranslatorBackend, call: &MtCall<'_>, items: Vec<MtTranslateItem>) {
        // The non-AI translators have no batch context, so context-only replicas (if any leaked
        // in) are skipped instead of being sent to the provider.
        let (bubble_ids, texts): (Vec<i64>, Vec<String>) = items.into_iter().filter(|item| item.needs_translation).map(|item| (item.bubble_id, item.text)).unzip();
        let batch_size = backend.preferred_batch_size().max(1);
        let mut texts = texts.into_iter();
        let mut counts = MtRunCounts::default();
        for batch_ids in bubble_ids.chunks(batch_size) {
            if call.is_cancelled() {
                self.send_cancelled(counts);
                return;
            }
            let batch_texts: Vec<String> = texts.by_ref().take(batch_ids.len()).collect();
            let outcome = backend.translate_texts(call, self.source_lang, self.target_lang, batch_texts);
            if call.is_cancelled() {
                self.send_cancelled(counts);
                return;
            }
            match outcome {
                Ok(results) if results.len() == batch_ids.len() => {
                    if let Some(stop) = self.apply_batch(batch_ids, results, &mut counts) {
                        match stop {
                            RunStop::Cancelled => self.send_cancelled(counts),
                            RunStop::RateLimited { retry_in } => send_worker_event(self.evt_tx, WorkerEvent::RunRateLimited {
                                run_id: self.run_id,
                                service: self.service,
                                translated: counts.translated,
                                errors: counts.errors,
                                retry_in_secs: retry_in.as_secs(),
                            }),
                            RunStop::Failed { message } => send_worker_event(self.evt_tx, WorkerEvent::RunFailed { run_id: self.run_id, error: message }),
                        }
                        return;
                    }
                }
                Ok(results) => {
                    let error = tf!("translation.mt.invalid_response_error", expected = batch_ids.len(), results = results.len());
                    self.fail_batch(batch_ids, &error, &mut counts);
                }
                // A provider-level failure fails every bubble of the batch with the same reason.
                Err(error) => self.fail_batch(batch_ids, &error, &mut counts),
            }
        }
        send_worker_event(self.evt_tx, WorkerEvent::RunFinished { run_id: self.run_id, translated: counts.translated, errors: counts.errors });
    }

    /// Emits the results of one batch in order (`Ok` -> `ItemTranslated`, `Failed` and the
    /// first `CoolingDown` -> `ItemFailed`, each with its progress event) and returns the
    /// first stop-kind item's reason, if any. Later stop-kind items are not reported: those
    /// texts were never sent.
    fn apply_batch(&self, bubble_ids: &[i64], results: Vec<Result<String, MtItemError>>, counts: &mut MtRunCounts) -> Option<RunStop> {
        let mut stop = None;
        for (&bubble_id, result) in bubble_ids.iter().zip(results) {
            match result {
                Ok(translated_text) => {
                    send_worker_event(self.evt_tx, WorkerEvent::ItemTranslated { run_id: self.run_id, bubble_id, translated_text, original_text: None });
                    counts.translated += 1;
                }
                Err(MtItemError { message, kind }) => match kind {
                    MtItemErrorKind::Failed => self.fail_item(bubble_id, message, counts),
                    MtItemErrorKind::Cancelled => {
                        stop.get_or_insert(RunStop::Cancelled);
                        continue;
                    }
                    MtItemErrorKind::CoolingDown { retry_in } => {
                        if stop.is_some() {
                            continue;
                        }
                        stop = Some(RunStop::RateLimited { retry_in });
                        self.fail_item(bubble_id, message, counts);
                    }
                    // The run's error says it once; the bubble stays untranslated, uncounted.
                    MtItemErrorKind::ServiceUnavailable => {
                        stop.get_or_insert(RunStop::Failed { message });
                        continue;
                    }
                },
            }
            self.send_progress(*counts);
        }
        stop
    }

    /// Reports one failed bubble and counts it.
    fn fail_item(&self, bubble_id: i64, error: String, counts: &mut MtRunCounts) {
        send_worker_event(self.evt_tx, WorkerEvent::ItemFailed { run_id: self.run_id, bubble_id, error });
        counts.errors += 1;
    }

    /// Fails every bubble of a batch with `error`, each followed by its progress event.
    fn fail_batch(&self, bubble_ids: &[i64], error: &str, counts: &mut MtRunCounts) {
        for &bubble_id in bubble_ids {
            self.fail_item(bubble_id, error.to_string(), counts);
            self.send_progress(*counts);
        }
    }

    fn send_progress(&self, counts: MtRunCounts) {
        send_mt_progress(self.evt_tx, WorkerProgressSnapshot::simple(self.run_id, counts.translated, counts.errors, self.total));
    }

    fn send_cancelled(&self, counts: MtRunCounts) {
        send_worker_event(self.evt_tx, WorkerEvent::RunCancelled { run_id: self.run_id, translated: counts.translated, errors: counts.errors });
    }
}

/// Why a plain MT run stops before its last batch.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RunStop {
    /// A provider answered `MtItemErrorKind::Cancelled` (the run was stopped).
    Cancelled,
    /// The service cools for longer than a run waits (`MtItemErrorKind::CoolingDown`).
    RateLimited { retry_in: Duration },
    /// The transport cannot serve the run (`MtItemErrorKind::ServiceUnavailable`); `message` is
    /// the localized run error.
    Failed { message: String },
}

/// Running totals of an MT run (plain or AI API): bubbles translated and bubbles failed. Context
/// replicas are never counted.
#[derive(Debug, Clone, Copy, Default)]
struct MtRunCounts {
    translated: usize,
    errors: usize,
}

/// One AI API machine-translation run: its identity, languages, settings, event channel and
/// cancel switch, shared by the batched and the per-ImageBubble drivers. The bubbles to
/// translate are passed separately (the drivers consume them).
struct AiMtRun<'a> {
    run_id: u64,
    source_lang: &'a str,
    target_lang: &'a str,
    options: AiMtOptions,
    evt_tx: &'a Sender<WorkerEvent>,
    cancel: &'a MtRunCancel,
}

#[derive(Debug, Clone, Copy)]
struct WorkerProgressSnapshot {
    run_id: u64,
    translated: usize,
    errors: usize,
    total: usize,
    context_used_chars: usize,
    context_budget_chars: usize,
    pruned_replicas: usize,
}

impl WorkerProgressSnapshot {
    fn simple(run_id: u64, translated: usize, errors: usize, total: usize) -> Self {
        Self {
            run_id,
            translated,
            errors,
            total,
            context_used_chars: 0,
            context_budget_chars: 0,
            pruned_replicas: 0,
        }
    }
}

fn send_mt_progress(evt_tx: &Sender<WorkerEvent>, progress: WorkerProgressSnapshot) {
    let _ = evt_tx.send(WorkerEvent::Progress {
        run_id: progress.run_id,
        translated: progress.translated,
        errors: progress.errors,
        total: progress.total,
        context_used_chars: progress.context_used_chars,
        context_budget_chars: progress.context_budget_chars,
        pruned_replicas: progress.pruned_replicas,
    });
}

/// Dispatches a blocking MT request to the backend selected by `service` and its live
/// transport (`mt_transport::current`: built-in HTTP or the user's browser extension).
///
/// `texts` are translated as one batch. The outer `Err` is a provider-level
/// failure; the inner per-text `Result` is that text's own outcome (its localized
/// message). BLOCKING network I/O, paced by the process-wide MT limiter
/// (`mt_limits`, a detached call: it cannot be stopped, waits at most
/// `DETACHED_MAX_WAIT` and shows no wait status): callers must run it on a worker
/// thread, never on the GUI thread. Over the browser transport the whole call has 30 s
/// (`browser::DETACHED_OVERALL`) and fails at once, per text, when no extension is connected.
// `pub`, not crate-private: the cleaning tab's prompt translator (another crate) reuses it;
// duplicating the three-arm match there would let the two dispatchers drift.
pub fn translate_texts_via_translator(
    service: MtService,
    source_lang: &str,
    target_lang: &str,
    texts: Vec<String>,
) -> Result<Vec<Result<String, String>>, String> {
    let call = MtCall::detached();
    let results = match mt_transport::current(service) {
        MtTransport::Builtin => match service {
            MtService::Google => GoogleMtBackend.translate_texts(&call, source_lang, target_lang, texts),
            MtService::Yandex => YandexMtBackend.translate_texts(&call, source_lang, target_lang, texts),
            MtService::Deepl => DeeplMtBackend.translate_texts(&call, source_lang, target_lang, texts),
        },
        #[cfg(not(target_arch = "wasm32"))]
        MtTransport::Browser => machine_translators::browser::detached_session(service).translate_texts(&call, source_lang, target_lang, texts),
        // No browser transport on the web: the service's web stub answers "unavailable".
        #[cfg(target_arch = "wasm32")]
        MtTransport::Browser => match service {
            MtService::Google => GoogleMtBackend.translate_texts(&call, source_lang, target_lang, texts),
            MtService::Yandex => YandexMtBackend.translate_texts(&call, source_lang, target_lang, texts),
            MtService::Deepl => DeeplMtBackend.translate_texts(&call, source_lang, target_lang, texts),
        },
    }?;
    Ok(item_results_to_messages(results))
}

/// The String form of a batch's per-text results for callers outside the run loop: every
/// failure kind becomes its localized message (a detached call is never cancelled, and a
/// cooldown is just that text's failure there).
fn item_results_to_messages(results: Vec<Result<String, MtItemError>>) -> Vec<Result<String, String>> {
    results.into_iter().map(|result| result.map_err(|err| err.message)).collect()
}

/// Web stub: AI API translation runs over `genai` + `tokio`, which are not
/// compiled for the browser build. Fails the run with a clear message rather than
/// producing a fake translation. Signature matches the native twin so the neutral
/// `run_translate_request` dispatch compiles on both targets.
#[cfg(target_arch = "wasm32")]
fn run_ai_translate_request(run: &AiMtRun<'_>, _items: Vec<MtTranslateItem>) {
    let _ = run.evt_tx.send(WorkerEvent::RunFailed {
        run_id: run.run_id,
        error: t!("translation.mt.ai_api_web_unavailable_error").to_string(),
    });
}

/// Runs one AI API translation run on the calling worker thread: resolves the target and its API
/// key, sorts `items`, drives the batched or per-ImageBubble driver to completion and sends
/// exactly one terminal event (`RunFinished`, `RunCancelled` or `RunFailed`).
#[cfg(not(target_arch = "wasm32"))]
fn run_ai_translate_request(run: &AiMtRun<'_>, mut items: Vec<MtTranslateItem>) {
    let AiMtRun { run_id, evt_tx, cancel: cancel_requested, ref options, .. } = *run;
    let service = options.service;
    let target = match AiApiTarget::new(service, &options.base_url) {
        Ok(target) => target,
        Err(error) => {
            runtime_log::log_error(format!("[MT][run {run_id}] invalid AI API target for {}: {error}", service.label()));
            // A failed send means the controller (and its tab) was dropped; the failure is logged above.
            let _ = evt_tx.send(WorkerEvent::RunFailed { run_id, error: error.to_string() });
            return;
        }
    };
    // A compatible service may run without a key (sent as an empty key; only a key stored for
    // this exact base URL is ever sent); every other service needs a stored one.
    let api_key = match read_api_key(&target).map_err(|err| err.to_string()) {
        Ok(key) if !key.trim().is_empty() || !service.requires_key() => key,
        Ok(_) => {
            let _ = evt_tx.send(WorkerEvent::RunFailed {
                run_id,
                error: tf!("translation.mt.api_key_missing_error", service = service.label()),
            });
            return;
        }
        Err(error) => {
            runtime_log::log_error(format!(
                "[MT][run {run_id}] failed to read API key for {}: {error}",
                service.label()
            ));
            let _ = evt_tx.send(WorkerEvent::RunFailed { run_id, error });
            return;
        }
    };

    sort_ai_mt_items(&mut items, options.sort_mode());

    let mut counts = MtRunCounts::default();
    let result = block_on(async { run_ai_translate_async(run, items, api_key, &mut counts).await });
    let result = match result {
        Ok(result) => result,
        Err(err) => {
            runtime_log::log_error(format!(
                "[MT][run {run_id}] failed to create async runtime: {err}"
            ));
            // The receiver lives in `TranslationMtController`; a failed send means the
            // controller (and its tab) was dropped, so nobody is left to show the failure,
            // which is already in the log above.
            let _ = evt_tx.send(WorkerEvent::RunFailed {
                run_id,
                error: tf!("translation.mt.async_runtime_error", err = err),
            });
            return;
        }
    };

    if let Err(error) = result {
        runtime_log::log_error(format!(
            "[MT][run {run_id}] AI translation run failed: {}",
            error.replace('\n', " ")
        ));
        let _ = evt_tx.send(WorkerEvent::RunFailed { run_id, error });
        return;
    }

    if cancel_requested.is_requested() {
        let _ = evt_tx.send(WorkerEvent::RunCancelled {
            run_id,
            translated: counts.translated,
            errors: counts.errors,
        });
    } else {
        let _ = evt_tx.send(WorkerEvent::RunFinished {
            run_id,
            translated: counts.translated,
            errors: counts.errors,
        });
    }
}

/// Drives one AI API run in the normal (batched chat-history) mode, or hands it to the
/// per-ImageBubble driver in `ImagesOnly` mode. Item results and progress go to `run.evt_tx` as
/// they arrive; `counts` accumulates the totals for the caller's terminal event. A cancel ends
/// the run with `Ok(())`; `Err` is the localized run error (provider failure, bad request build).
#[cfg(not(target_arch = "wasm32"))]
async fn run_ai_translate_async(run: &AiMtRun<'_>, items: Vec<MtTranslateItem>, api_key: String, counts: &mut MtRunCounts) -> Result<(), String> {
    // Per-ImageBubble mode is a separate single-turn-per-image driver with its own prompts and cache
    // strategy; the batched chat-history path below is only for the normal mode.
    if run.options.image_mode == AiMtImageMode::ImagesOnly {
        return run_ai_imagebubble_translate_async(run, items, api_key, counts).await;
    }
    let AiMtRun { run_id, source_lang, target_lang, ref options, evt_tx, cancel: cancel_requested } = *run;
    let MtRunCounts { translated, errors } = counts;

    let target = AiApiTarget::new(options.service, &options.base_url).map_err(|err| err.to_string())?;
    let client = build_client(&target, api_key);
    let model = model_iden(options.service, &options.model).map_err(|err| err.to_string())?;
    let system_prompt = build_ai_mt_system_prompt(source_lang, target_lang, options);
    send_context_notice(run_id, system_prompt.context_notice, evt_tx);
    let mut chat_req = ChatRequest::default().with_system(system_prompt.text);
    let chat_options = build_ai_mt_chat_options(options.reasoning);
    let batch_size = options.batch_size.clamp(1, 100);
    let context_budget = context_char_budget(options.context_limit_percent);
    let total = items.iter().filter(|item| item.needs_translation).count();
    let context_items = items.len().saturating_sub(total);
    let items_with_images = items.iter().filter(|item| item.image.is_some()).count();
    let mut history_batch_sizes: VecDeque<usize> = VecDeque::new();
    let mut pruned_replicas = 0usize;
    // The answer form follows the system prompt for the whole run; the schema itself is dropped
    // once the provider rejected it (`structured_output_rejected`).
    let answer_form = if options.strict_json { AnswerForm::WrappedArray } else { AnswerForm::Array };
    let mut send_schema = options.strict_json;

    let batches = split_ai_mt_batches(&items, batch_size);
    let batch_total = batches.len();
    runtime_log::log_info(format!(
        "[MT][run {run_id}] start AI translation: service={:?}, model='{}', {source_lang}->{target_lang}, batch_size={batch_size}, batches={batch_total}, translate={total}, context={context_items}, total_items={}, image_bubbles={items_with_images}, image_detail={:?}, context_limit={}% (~{context_budget} chars)",
        options.service,
        options.model,
        items.len(),
        options.image_detail,
        options.context_limit_percent,
    ));

    for (batch_idx, chunk) in batches.into_iter().enumerate() {
        let batch_no = batch_idx + 1;
        if cancel_requested.is_requested() {
            runtime_log::log_info(format!(
                "[MT][run {run_id}] cancelled before batch {batch_no}/{batch_total} (translated={translated}, errors={errors})",
                translated = *translated,
                errors = *errors,
            ));
            return Ok(());
        }

        pruned_replicas = pruned_replicas.saturating_add(prune_ai_mt_chat_context(
            &mut chat_req,
            &mut history_batch_sizes,
            context_budget,
        ));
        let translate_in_batch = chunk.iter().filter(|item| item.needs_translation).count();
        let context_in_batch = chunk.len().saturating_sub(translate_in_batch);
        let (user_message, image_stats) = match build_ai_mt_user_message(chunk, options) {
            Ok(message) => message,
            Err(err) => {
                runtime_log::log_error(format!(
                    "[MT][run {run_id}] batch {batch_no}/{batch_total}: failed to build request: {err}"
                ));
                return Err(err);
            }
        };
        runtime_log::log_info(format!(
            "[MT][run {run_id}] batch {batch_no}/{batch_total} -> sending: replicas={} (translate={translate_in_batch}, context={context_in_batch}), images={} ({} KiB), history_turns={}, pruned_total={pruned_replicas}",
            chunk.len(),
            image_stats.image_count,
            image_stats.image_bytes / 1024,
            history_batch_sizes.len(),
        ));
        chat_req = chat_req.append_message(user_message);
        let mut collector = BatchCollector::new(chunk, answer_form, false);
        let request_options = if send_schema {
            let kinds: Vec<ExpectedKind> = chunk.iter().filter(|item| item.needs_translation).map(ExpectedKind::of).collect();
            Some(chat_options.clone().unwrap_or_default().with_response_format(json_spec_format("manga_translation_batch", strict_answer_schema(&kinds, answer_form))))
        } else {
            chat_options.clone()
        };
        // Valid items of every answer are applied at once (also when a retry follows); the
        // validator re-asks only what is still missing. Tag 0: MT's Stop cancels the whole run
        // (`request_cancel`), it never targets one request.
        let exchange = exec_chat_validated(&client, model.clone(), chat_req.clone(), request_options.as_ref(), &cancel_requested.generation, 0, |answer, attempt| {
            let report = collector.absorb(&answer.text, answer.truncated);
            runtime_log::log_info(format!(
                "[MT][run {run_id}] batch {batch_no}/{batch_total} <- answer {}: {} chars, {}",
                attempt + 1,
                answer.text.chars().count(),
                report.log_summary(),
            ));
            for id in &report.newly_accepted {
                if let (Some(item), Some(entry)) = (chunk.iter().find(|item| item.bubble_id == *id), collector.accepted(*id)) {
                    emit_accepted_translation(run_id, evt_tx, item, entry, target_lang);
                    *translated = translated.saturating_add(1);
                }
            }
            Validation { value: (), repair: collector.repair_request(&report) }
        })
        .await;
        let exchange = match exchange {
            Ok(exchange) => exchange,
            // Only `request_cancel` / drop close the tracker, after setting the flag: the caller
            // reports `RunCancelled`.
            Err(AiApiError::Cancelled) => {
                runtime_log::log_info(format!(
                    "[MT][run {run_id}] cancelled during batch {batch_no}/{batch_total} (translated={translated}, errors={errors})",
                    translated = *translated,
                    errors = *errors,
                ));
                return Ok(());
            }
            Err(err) => {
                // Log the raw provider error before it is wrapped and surfaced as RunFailed, so the
                // exact cause (rate limit, quota, oversized request, network) is recoverable.
                let detail = err.chat_failure_detail();
                runtime_log::log_error(format!(
                    "[MT][run {run_id}] batch {batch_no}/{batch_total}: provider request failed: {detail}"
                ));
                return Err(tf!("translation.mt.ai_translate_failed_error", err = detail));
            }
        };
        if exchange.structured_output_rejected && send_schema {
            send_schema = false;
            runtime_log::log_warn(format!("[MT][run {run_id}] the provider rejected the strict JSON format; the rest of the run is sent without it"));
        }
        // History keeps the batch's user message plus ONE canonical assistant turn (see the file
        // header), never the raw answer or the repair turns.
        replace_last_ai_mt_user_message_with_history(&mut chat_req, chunk, options)?;
        chat_req = chat_req.append_message(ChatMessage::assistant(collector.history_json()));
        history_batch_sizes.push_back(chunk.len());

        for item in chunk.iter().filter(|item| item.needs_translation) {
            if collector.accepted(item.bubble_id).is_none() {
                // A failed send means the controller (and its tab) was dropped; nothing to report to.
                let _ = evt_tx.send(WorkerEvent::ItemFailed {
                    run_id,
                    bubble_id: item.bubble_id,
                    error: collector.failure_text(item.bubble_id),
                });
                *errors = errors.saturating_add(1);
            }
        }
        let context_used_chars = chat_req
            .messages
            .iter()
            .map(ChatMessage::size)
            .sum::<usize>();
        let _ = evt_tx.send(WorkerEvent::Progress {
            run_id,
            translated: *translated,
            errors: *errors,
            total,
            context_used_chars,
            context_budget_chars: context_budget,
            pruned_replicas,
        });
        runtime_log::log_info(format!(
            "[MT][run {run_id}] batch {batch_no}/{batch_total} done: translated={}/{total}, errors={}, context_used~{context_used_chars}/{context_budget} chars",
            *translated, *errors,
        ));
    }

    runtime_log::log_info(format!(
        "[MT][run {run_id}] AI translation finished: translated={}/{total}, errors={}, pruned_total={pruned_replicas}",
        *translated, *errors,
    ));
    Ok(())
}

/// Header line that precedes the joined chapter-context descriptors in the per-ImageBubble request.
/// Kept constant so the context block stays a byte-stable, append-only prefix across image requests.
const IMAGEBUBBLE_CONTEXT_HEADER: &str = "Chapter context so far (already known bubbles in reading order; never translate or echo these):";

/// Per-ImageBubble translation driver.
///
/// Walks the sorted items once. Non-translatable items are appended to an append-only text
/// `context` prefix (rendered as the chosen [`AiMtContextSource`]). Each translatable ImageBubble is
/// sent in its own single-turn request laid out as:
/// `system(static) + system(chapter context, cached) + user(target image + instruction)`. Because
/// the context is append-only and the image binary never enters the context, request N+1's input has
/// request N's input as a literal prefix, so provider prompt caching reuses it across the chapter.
#[cfg(not(target_arch = "wasm32"))]
async fn run_ai_imagebubble_translate_async(run: &AiMtRun<'_>, items: Vec<MtTranslateItem>, api_key: String, counts: &mut MtRunCounts) -> Result<(), String> {
    let AiMtRun { run_id, source_lang, target_lang, ref options, evt_tx, cancel: cancel_requested } = *run;
    let target = AiApiTarget::new(options.service, &options.base_url).map_err(|err| err.to_string())?;
    let client = build_client(&target, api_key);
    let model = model_iden(options.service, &options.model).map_err(|err| err.to_string())?;
    let MtSystemPrompt { text: system_prompt, context_notice } = build_ai_mt_imagebubble_system_prompt(source_lang, target_lang, options);
    send_context_notice(run_id, context_notice, evt_tx);
    // OpenAI-style providers route by this stable key; Anthropic gets message-level cache markers.
    let cache_key = format!(
        "mtimg-{}-{source_lang}-{target_lang}",
        options.service.key()
    );
    let chat_options = build_ai_mt_imagebubble_chat_options(options.reasoning, &cache_key);
    let anthropic_cache = matches!(options.service, AiApiService::Anthropic);
    let context_budget = context_char_budget(options.context_limit_percent);
    let total = items.iter().filter(|item| item.needs_translation).count();
    let context_items = items.len().saturating_sub(total);

    runtime_log::log_info(format!(
        "[MT][run {run_id}] start AI ImageBubble translation: service={:?}, model='{}', {source_lang}->{target_lang}, targets={total}, context_items={context_items}, context_source={:?}, image_detail={:?}, anthropic_cache={anthropic_cache}, context_limit={}% (~{context_budget} chars)",
        options.service,
        options.model,
        options.image_context_source,
        options.image_detail,
        options.context_limit_percent,
    ));

    let mut context: Vec<String> = Vec::new();
    let mut pruned_replicas = 0usize;
    let mut target_no = 0usize;
    // Cleared for the rest of the run once the provider rejected the schema.
    let mut send_schema = options.strict_json;

    for item in &items {
        if cancel_requested.is_requested() {
            runtime_log::log_info(format!(
                "[MT][run {run_id}] cancelled (translated={translated}, errors={errors})",
                translated = counts.translated,
                errors = counts.errors,
            ));
            return Ok(());
        }

        if !item.needs_translation {
            context.push(imagebubble_context_line_for_item(
                item,
                options.image_context_source,
            ));
            pruned_replicas = pruned_replicas
                .saturating_add(prune_imagebubble_context(&mut context, context_budget));
            continue;
        }

        target_no += 1;
        let target_total = total;
        let encoded = match imagebubble_target_image(options, item) {
            Ok(encoded) => encoded,
            Err(err) => {
                runtime_log::log_error(format!(
                    "[MT][run {run_id}] target {target_no}/{target_total} (id={}): image load failed: {err}",
                    item.bubble_id,
                ));
                let _ = evt_tx.send(WorkerEvent::ItemFailed {
                    run_id,
                    bubble_id: item.bubble_id,
                    error: err,
                });
                counts.errors = counts.errors.saturating_add(1);
                send_imagebubble_progress(run, *counts, total, &context, context_budget, pruned_replicas);
                continue;
            }
        };

        let image_bytes = encoded.bytes.len();
        let chat_req = build_imagebubble_chat_request(
            &system_prompt,
            &context,
            item,
            encoded,
            anthropic_cache,
            options.include_existing_translation,
        )?;
        runtime_log::log_info(format!(
            "[MT][run {run_id}] target {target_no}/{target_total} (id={}) -> sending: context_items={}, context~{} chars, image={} KiB",
            item.bubble_id,
            context.len(),
            imagebubble_context_chars(&context),
            image_bytes / 1024,
        ));

        let mut collector = BatchCollector::new(std::slice::from_ref(item), AnswerForm::Object, true);
        let request_options = if send_schema {
            let schema = strict_answer_schema(&[ExpectedKind::of(item)], AnswerForm::Object);
            Some(chat_options.clone().unwrap_or_default().with_response_format(json_spec_format("manga_image_bubble_translation", schema)))
        } else {
            chat_options.clone()
        };
        // Tag 0: MT's Stop cancels the whole run (`request_cancel`), it never targets one request.
        let exchange = exec_chat_validated(&client, model.clone(), chat_req, request_options.as_ref(), &cancel_requested.generation, 0, |answer, attempt| {
            let report = collector.absorb(&answer.text, answer.truncated);
            runtime_log::log_info(format!(
                "[MT][run {run_id}] target {target_no}/{target_total} (id={}) <- answer {}: {} chars, {}",
                item.bubble_id,
                attempt + 1,
                answer.text.chars().count(),
                report.log_summary(),
            ));
            Validation { value: (), repair: collector.repair_request(&report) }
        })
        .await;
        match exchange {
            Ok(exchange) => {
                if exchange.structured_output_rejected && send_schema {
                    send_schema = false;
                    runtime_log::log_warn(format!("[MT][run {run_id}] the provider rejected the strict JSON format; the rest of the run is sent without it"));
                }
            }
            // Only `request_cancel` / drop close the tracker, after setting the flag: the caller
            // reports `RunCancelled`.
            Err(AiApiError::Cancelled) => {
                runtime_log::log_info(format!(
                    "[MT][run {run_id}] cancelled during target {target_no}/{target_total} (translated={translated}, errors={errors})",
                    translated = counts.translated,
                    errors = counts.errors,
                ));
                return Ok(());
            }
            Err(err) => {
                let detail = err.chat_failure_detail();
                runtime_log::log_error(format!(
                    "[MT][run {run_id}] target {target_no}/{target_total} (id={}): provider request failed: {detail}",
                    item.bubble_id,
                ));
                return Err(tf!("translation.mt.ai_translate_failed_error", err = detail));
            }
        }
        let resolved = emit_imagebubble_result(run, item, &collector, counts);

        // Fold the just-handled image into the context as text (never its binary) so it carries over
        // to the next image while keeping the cached prefix cheap.
        context.push(imagebubble_context_line_for_target(
            item,
            options.image_context_source,
            resolved.as_ref(),
        ));
        pruned_replicas =
            pruned_replicas.saturating_add(prune_imagebubble_context(&mut context, context_budget));
        send_imagebubble_progress(run, *counts, total, &context, context_budget, pruned_replicas);
    }

    runtime_log::log_info(format!(
        "[MT][run {run_id}] AI ImageBubble translation finished: translated={}/{total}, errors={}, pruned_total={pruned_replicas}",
        counts.translated, counts.errors,
    ));
    Ok(())
}

/// Sends one `Progress` event of a per-ImageBubble run: the running `counts` out of `total`
/// targets, the chapter-context size as actually sent against `context_budget` (chars) and the
/// number of context items pruned so far.
#[cfg(not(target_arch = "wasm32"))]
fn send_imagebubble_progress(run: &AiMtRun<'_>, counts: MtRunCounts, total: usize, context: &[String], context_budget: usize, pruned_replicas: usize) {
    send_mt_progress(
        run.evt_tx,
        WorkerProgressSnapshot {
            run_id: run.run_id,
            translated: counts.translated,
            errors: counts.errors,
            total,
            context_used_chars: imagebubble_context_chars(context),
            context_budget_chars: context_budget,
            pruned_replicas,
        },
    );
}

#[cfg(not(target_arch = "wasm32"))]
fn imagebubble_context_chars(context: &[String]) -> usize {
    // +1 per joined newline, matching the text actually sent.
    context.iter().map(String::len).sum::<usize>() + context.len().saturating_sub(1)
}

/// Keeps the append-only context prefix under budget by dropping whole oldest items from the front.
/// Trimming the front does invalidate the shared cached prefix at that boundary, so this only fires
/// when the chapter context (text only) actually exceeds the budget — for typical chapters it never
/// does and the prefix stays fully cacheable. Returns how many items were dropped.
#[cfg(not(target_arch = "wasm32"))]
fn prune_imagebubble_context(context: &mut Vec<String>, budget: usize) -> usize {
    let mut pruned = 0usize;
    while context.len() > 1 && imagebubble_context_chars(context) > budget {
        context.remove(0);
        pruned += 1;
    }
    pruned
}

/// Loads and encodes the binary image for a target ImageBubble.
fn imagebubble_target_image(
    options: &AiMtOptions,
    item: &MtTranslateItem,
) -> Result<EncodedMtImage, String> {
    let image = item
        .image
        .as_ref()
        .ok_or_else(|| t!("translation.mt.imagebubble_no_image_error").to_string())?;
    load_mt_encoded_image(&options.project, image, options.image_detail)
}

/// Builds the single-turn request for one target ImageBubble: a static system prompt, a cached
/// system block with the chapter context so far, and a user message with the target image.
#[cfg(not(target_arch = "wasm32"))]
fn build_imagebubble_chat_request(
    system_prompt: &str,
    context: &[String],
    target: &MtTranslateItem,
    encoded: EncodedMtImage,
    anthropic_cache: bool,
    include_existing_translation: bool,
) -> Result<ChatRequest, String> {
    let mut req = ChatRequest::default().with_system(system_prompt.to_string());
    if !context.is_empty() {
        let context_text = format!("{IMAGEBUBBLE_CONTEXT_HEADER}\n{}", context.join("\n"));
        let mut context_msg = ChatMessage::system(context_text);
        if anthropic_cache {
            // Marks the cache breakpoint at the end of the context block: Anthropic caches the whole
            // prefix up to and including it (static system + chapter context), never the image tail.
            context_msg = context_msg.with_options(CacheControl::Ephemeral);
        }
        req = req.append_message(context_msg);
    }
    let descriptor = ai_mt_target_descriptor(target, include_existing_translation)?;
    let parts = vec![
        ContentPart::from_text(descriptor),
        ContentPart::from_binary_base64(
            encoded.mime_type,
            ms_ai_api::base64_encode(&encoded.bytes),
            Some(format!(
                "image-bubble-{}.{}",
                target.bubble_id, encoded.extension
            )),
        ),
    ];
    req = req.append_message(ChatMessage::user(parts));
    Ok(req)
}

/// Renders the directive + descriptor for the one target ImageBubble (reusing the ordered-item JSON).
fn ai_mt_target_descriptor(
    target: &MtTranslateItem,
    include_existing_translation: bool,
) -> Result<String, String> {
    let body = ai_mt_ordered_item_descriptor(target, include_existing_translation)?;
    Ok(format!(
        "Target image bubble to translate now. Read the attached image and translate ONLY this bubble; return a single JSON object as instructed.\n{body}"
    ))
}

/// Builds the chapter context line (compact JSON) for a non-target bubble, using the chosen source.
fn imagebubble_context_line_for_item(item: &MtTranslateItem, source: AiMtContextSource) -> String {
    let text = imagebubble_context_text(&item.text, &item.existing_translation, source);
    imagebubble_context_line(item.bubble_id, &item.character, text)
}

/// Builds the chapter context line for a just-translated target image, preferring the model's
/// resolved original/translation and falling back to the item's stored fields when missing.
#[cfg(not(target_arch = "wasm32"))]
fn imagebubble_context_line_for_target(
    item: &MtTranslateItem,
    source: AiMtContextSource,
    resolved: Option<&ResolvedImageText>,
) -> String {
    let original = resolved
        .map(|resolved| resolved.original.as_str())
        .filter(|original| !original.trim().is_empty())
        .unwrap_or(item.text.as_str());
    let translation = resolved
        .map(|resolved| resolved.translation.as_str())
        .filter(|translation| !translation.trim().is_empty())
        .unwrap_or(item.existing_translation.as_str());
    let text = imagebubble_context_text(original, translation, source);
    imagebubble_context_line(item.bubble_id, &item.character, text)
}

/// Picks the context text for the chosen source. `Translation` prefers the translation but falls back
/// to the original when there is no translation yet, so still-untranslated context bubbles remain
/// useful for continuity.
fn imagebubble_context_text<'a>(
    original: &'a str,
    translation: &'a str,
    source: AiMtContextSource,
) -> &'a str {
    match source {
        AiMtContextSource::Original => original,
        AiMtContextSource::Translation => {
            if translation.trim().is_empty() {
                original
            } else {
                translation
            }
        }
    }
}

/// Serializes one context bubble as a compact one-line JSON object. The `id` is always present (so
/// reading order/continuity is preserved even for empty text); `character`/`text` only when non-empty.
fn imagebubble_context_line(id: i64, character: &str, text: &str) -> String {
    let mut entry = serde_json::Map::new();
    entry.insert("id".to_string(), Value::Number(id.into()));
    if !character.trim().is_empty() {
        entry.insert(
            "character".to_string(),
            Value::String(character.trim().to_string()),
        );
    }
    let text = text.trim();
    if !text.is_empty() {
        entry.insert("text".to_string(), Value::String(text.to_string()));
    }
    serde_json::to_string(&Value::Object(entry)).unwrap_or_else(|_| format!("{{\"id\":{id}}}"))
}

/// Resolved source/translation text of a translated image, used to fold it into later context.
#[cfg(not(target_arch = "wasm32"))]
struct ResolvedImageText {
    original: String,
    translation: String,
}

/// Sends the per-item translation event for a single target ImageBubble (the collector's accepted
/// entry, or a failure with its reason) and returns its resolved text for context folding, or
/// `None` when the model returned nothing usable (reported as a failure).
#[cfg(not(target_arch = "wasm32"))]
fn emit_imagebubble_result(run: &AiMtRun<'_>, item: &MtTranslateItem, collector: &BatchCollector, counts: &mut MtRunCounts) -> Option<ResolvedImageText> {
    let Some(entry) = collector.accepted(item.bubble_id) else {
        // A failed send means the controller (and its tab) was dropped; nothing to report to.
        let _ = run.evt_tx.send(WorkerEvent::ItemFailed {
            run_id: run.run_id,
            bubble_id: item.bubble_id,
            error: collector.failure_text(item.bubble_id),
        });
        counts.errors = counts.errors.saturating_add(1);
        return None;
    };
    emit_accepted_translation(run.run_id, run.evt_tx, item, entry, run.target_lang);
    counts.translated = counts.translated.saturating_add(1);
    if entry.areas.is_empty() {
        Some(ResolvedImageText {
            original: entry.original_text.clone().unwrap_or_default(),
            translation: entry.translation.clone(),
        })
    } else {
        Some(ResolvedImageText {
            original: join_nonempty(entry.areas.iter().map(|area| area.original_text.as_str())),
            translation: join_nonempty(entry.areas.iter().map(|area| area.translation.as_str())),
        })
    }
}

/// Sends the result event of an accepted translation (`ItemAreasTranslated` for a multi-area
/// image item, `ItemTranslated` otherwise) followed by one `ItemWarning` per content check that
/// marked it (`ai_mt_response::content_warnings`; warnings never hold the translation back).
#[cfg(not(target_arch = "wasm32"))]
fn emit_accepted_translation(
    run_id: u64,
    evt_tx: &Sender<WorkerEvent>,
    item: &MtTranslateItem,
    entry: &AiMtTranslation,
    target_lang: &str,
) {
    let kind = ExpectedKind::of(item);
    // A failed send means the controller (and its tab) was dropped; nothing to report to.
    let _ = match kind {
        ExpectedKind::MultiImage { .. } => evt_tx.send(WorkerEvent::ItemAreasTranslated {
            run_id,
            bubble_id: item.bubble_id,
            areas: entry.areas.iter().map(|area| (area.original_text.clone(), area.translation.clone())).collect(),
        }),
        ExpectedKind::Text | ExpectedKind::SingleImage => evt_tx.send(WorkerEvent::ItemTranslated {
            run_id,
            bubble_id: item.bubble_id,
            translated_text: entry.translation.clone(),
            original_text: entry.original_text.clone(),
        }),
    };
    for warning in content_warnings(kind, &item.text, entry, target_lang) {
        // As above: only a dropped controller makes the send fail.
        let _ = evt_tx.send(WorkerEvent::ItemWarning { run_id, bubble_id: item.bubble_id, warning: warning.text() });
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn join_nonempty<'a>(parts: impl Iterator<Item = &'a str>) -> String {
    parts
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" / ")
}

/// System prompt of the per-ImageBubble mode (static part; the chapter context travels
/// separately). `context_notice` as in `MtSystemPrompt`.
fn build_ai_mt_imagebubble_system_prompt(
    source_lang: &str,
    target_lang: &str,
    options: &AiMtOptions,
) -> MtSystemPrompt {
    let mut parts = Vec::new();
    let base = options.system_instruction.trim();
    if base.is_empty() {
        parts.push("You are a manga/comic translation engine. Translate faithfully into Russian. Since the text was recognized using OCR, there may be errors, and the English text is often in uppercase. Do not preserve line breaks; write the translation in normal text, not in all caps. Preserve tone, names, honorifics, jokes, and speaker intent.".to_string());
    } else {
        parts.push(base.to_string());
    }
    parts.push(format!(
        "Source language: {source_lang}. Target language: {target_lang}."
    ));
    parts.push("You are given the full preceding context of the chapter as ordered, already-known bubbles (in the system context), followed by exactly one target image bubble (the user message, with an attached image). Use the context only to keep names, tone, honorifics and terminology consistent — never translate, echo, or output the context bubbles. Read the attached image and translate ONLY the target image bubble. Return a single JSON object. For a single-area bubble: {\"id\": number, \"original_text\": string, \"translation\": string}. For a multi-area bubble (it has \"area_count\" and an ordered \"areas\" list): {\"id\": number, \"areas\": [{\"original_text\": string, \"translation\": string}, ...]} with exactly area_count entries in the same order as the input areas. Output only that JSON object: no markdown, no commentary, no other ids.".to_string());
    if options.use_character_names {
        parts.push("Use character names as speaker context, but do not add speaker labels unless they are present in the source text.".to_string());
    }

    let context_notice = push_project_context_parts(&mut parts, options);

    MtSystemPrompt { text: parts.join("\n\n"), context_notice }
}

#[cfg(not(target_arch = "wasm32"))]
fn build_ai_mt_imagebubble_chat_options(
    reasoning: AiMtReasoning,
    cache_key: &str,
) -> Option<ChatOptions> {
    let mut options = ChatOptions::default().with_prompt_cache_key(cache_key.to_string());
    if let Some(effort) = reasoning.to_genai() {
        options = options
            .with_reasoning_effort(effort)
            .with_normalize_reasoning_content(true);
    }
    Some(options)
}

impl AiMtOptions {
    fn sort_mode(&self) -> AiMtSortMode {
        self.sort_mode
    }
}

/// Splits sorted, reading-order items into AI batches.
///
/// Each batch holds at most `batch_size` replicas that need translation, plus any already-translated
/// context replicas that precede or sit between them in reading order. A batch is cut right after
/// its `batch_size`-th translatable replica, so a context replica that follows once the per-batch
/// limit is already reached is deferred to a later batch (it only joins the window once translation
/// reaches it). The final segment is emitted only when it still contains a translatable replica, so
/// a trailing run of context-only replicas is never sent on its own.
///
/// `items` must already be sorted into the intended reading order. `batch_size` must be >= 1.
fn split_ai_mt_batches(items: &[MtTranslateItem], batch_size: usize) -> Vec<&[MtTranslateItem]> {
    let batch_size = batch_size.max(1);
    let mut batches = Vec::new();
    let mut start = 0usize;
    let mut translate_in_batch = 0usize;
    for (idx, item) in items.iter().enumerate() {
        if !item.needs_translation {
            continue;
        }
        translate_in_batch += 1;
        if translate_in_batch == batch_size {
            // Cut immediately after the limit-th translatable replica; any context that follows
            // belongs to the next window.
            batches.push(&items[start..=idx]);
            start = idx + 1;
            translate_in_batch = 0;
        }
    }
    if start < items.len() && items[start..].iter().any(|item| item.needs_translation) {
        batches.push(&items[start..]);
    }
    batches
}

/// Stably sorts `items` by the program's one bubble comparator, in `sort_mode`'s order.
fn sort_ai_mt_items(items: &mut [MtTranslateItem], sort_mode: AiMtSortMode) {
    let mode = sort_mode.bubble_order_mode();
    let key = |item: &MtTranslateItem| BubbleSortKey { page: item.page_idx, order: item.order, img_v: item.img_v };
    items.sort_by(|a, b| mode.compare(key(a), key(b)));
}

/// System prompt of the batched mode: instruction, languages, the answer format and the project
/// context. `context_notice` as in `MtSystemPrompt`.
fn build_ai_mt_system_prompt(
    source_lang: &str,
    target_lang: &str,
    options: &AiMtOptions,
) -> MtSystemPrompt {
    let mut parts = Vec::new();
    let base = options.system_instruction.trim();
    if base.is_empty() {
        parts.push("You are a manga/comic translation engine. Translate faithfully into Russian. Since the text was recognized using OCR, there may be errors, and the English text is often in uppercase. Do not preserve line breaks; write the translation in normal text, not in all caps. Preserve tone, names, honorifics, jokes, and speaker intent. Return only valid JSON with id and translation.".to_string());
    } else {
        parts.push(base.to_string());
    }
    parts.push(format!(
        "Source language: {source_lang}. Target language: {target_lang}."
    ));
    parts.push("Input batches contain ordered text replicas and may contain image bubbles when a multimodal model is selected. Text replicas have id and text. Image bubbles have id, description, and an attached image; for those, read the image and infer the original visible text. A multi-area image bubble additionally has \"area_count\" and an ordered \"areas\" list (each area has index, optional description, optional current_original_text, optional image_bbox = [x1,y1,x2,y2] relative to the attached image); translate each area separately. Some items may be marked \"context\": true and carry an existing_translation: these are already translated and are included only to preserve reading order and dialogue continuity. Never translate context items and never include them in your output. Translate every other item separately. Return a flat JSON array where every id that needs translation appears exactly once and context ids never appear. For text items return {\"id\": number, \"translation\": string}. For single-area image items return {\"id\": number, \"original_text\": string, \"translation\": string}. For multi-area image items return {\"id\": number, \"areas\": [{\"original_text\": string, \"translation\": string}, ...]} with exactly area_count entries in the same order as the input areas. Do not merge, omit, renumber, explain, or add markdown.".to_string());
    if options.use_character_names {
        parts.push("Use character names as speaker context, but do not add speaker labels unless they are present in the source text.".to_string());
    }
    if options.strict_json {
        // Strict structured output needs an object at the top level (`AnswerForm::WrappedArray`).
        parts.push("Structured output is enforced: wrap the array in a JSON object as {\"items\": [...]}. Every other rule above still applies.".to_string());
    }

    let context_notice = push_project_context_parts(&mut parts, options);

    MtSystemPrompt { text: parts.join("\n\n"), context_notice }
}

/// Which title documents the MT system prompt reads for project context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProjectContextSources {
    /// The notes template (which itself pulls in characters and terms).
    notes: bool,
    /// The character roster, outside the notes template.
    characters: bool,
    /// The term list, outside the notes template.
    terms: bool,
}

/// Decides which project-context documents a run reads from the panel toggles. The notes
/// template replaces the two separate blocks. Without title documents
/// (`SessionCapabilities::title_documents` false: a single-image session has no title) it reads
/// none of them whatever the persisted toggles say (the panel hides them there): the documents
/// would be looked up inside the throwaway scratch directory.
fn project_context_sources(
    use_notes_prompt: bool,
    include_characters: bool,
    include_terms: bool,
    title_documents: bool,
) -> ProjectContextSources {
    if !title_documents {
        return ProjectContextSources { notes: false, characters: false, terms: false };
    }
    ProjectContextSources {
        notes: use_notes_prompt,
        characters: !use_notes_prompt && include_characters,
        terms: !use_notes_prompt && include_terms,
    }
}

/// A built MT system prompt plus the run-level notice its project context produced.
#[derive(Debug)]
struct MtSystemPrompt {
    text: String,
    /// Localized notice when a project-context document could not be read and the prompt was
    /// built without it (already logged); the run shows it (`MtControllerEvent::ContextNotice`).
    #[cfg_attr(target_arch = "wasm32", expect(dead_code, reason = "read only by the AI API run paths, which are not compiled for wasm"))]
    context_notice: Option<String>,
}

/// Sends a run's context notice (if any) to the controller. A closed channel means the
/// controller is gone and nobody is left to show it, like every other worker event here.
#[cfg(not(target_arch = "wasm32"))]
fn send_context_notice(run_id: u64, notice: Option<String>, evt_tx: &Sender<WorkerEvent>) {
    if let Some(notice) = notice {
        let _ = evt_tx.send(WorkerEvent::ContextNotice { run_id, notice });
    }
}

/// Appends the optional project-context prompt blocks (notes template, or characters + terms) shared
/// by the normal and per-ImageBubble system prompts; which ones is `project_context_sources`.
/// Returns a localized notice when the notes template could not be read (logged here with its
/// path); the prompt then goes without notes.
fn push_project_context_parts(parts: &mut Vec<String>, options: &AiMtOptions) -> Option<String> {
    let sources = project_context_sources(
        options.use_notes_prompt,
        options.include_characters,
        options.include_terms,
        options.session_caps.title_documents,
    );
    let mut notices = Vec::new();
    if sources.notes {
        let notes = build_notes_prompt(&options.project, true, true, &mut notices)
            .unwrap_or_else(|err| report_context_read_failure(ContextDocument::NotesTemplate, &options.project, &err, &mut notices));
        if let Some(notes) = notes {
            parts.push(format!("Secondary project notes:\n{notes}"));
        }
    }
    if sources.characters
        && let Some(chars) = context_block(build_characters_prompt(&options.project), ContextDocument::Characters, &options.project, &mut notices)
    {
        parts.push(chars);
    }
    if sources.terms
        && let Some(terms) = context_block(build_terms_prompt(&options.project), ContextDocument::Terms, &options.project, &mut notices)
    {
        parts.push(terms);
    }
    combined_context_notice(&notices)
}

/// A title document the MT system prompt reads for project context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContextDocument {
    NotesTemplate,
    Characters,
    Terms,
}

impl ContextDocument {
    /// The configured location of the document (the characters DIRECTORY for the roster).
    fn path(self, project: &ProjectData) -> &std::path::Path {
        match self {
            Self::NotesTemplate => &project.paths.notes_file,
            Self::Characters => &project.paths.characters_dir,
            Self::Terms => &project.paths.terms_file,
        }
    }

    /// Log name of the document.
    fn log_name(self) -> &'static str {
        match self {
            Self::NotesTemplate => "notes template",
            Self::Characters => "character roster",
            Self::Terms => "term list",
        }
    }

    /// Localized run notice for a failed read of this document.
    fn notice(self, path: &std::path::Path, err: &dyn std::fmt::Display) -> String {
        let path = path.display();
        match self {
            Self::NotesTemplate => tf!("translation.mt.notes_read_error", path = path, err = err),
            Self::Characters => tf!("translation.mt.characters_read_error", path = path, err = err),
            Self::Terms => tf!("translation.mt.terms_read_error", path = path, err = err),
        }
    }
}

/// Logs a failed project-context read with its path and records its localized notice; the
/// prompt goes without that block, so the result is always `None`.
fn report_context_read_failure(
    doc: ContextDocument,
    project: &ProjectData,
    err: &dyn std::fmt::Display,
    notices: &mut Vec<String>,
) -> Option<String> {
    let path = doc.path(project);
    ms_log::runtime_log::log_warn(format!(
        "[MT] Failed to read the {}; the request is sent without it.\nPath: {}\nError: {err}\nPossible cause: the file is unreadable (permissions), not valid UTF-8 or malformed",
        doc.log_name(),
        path.display()
    ));
    notices.push(doc.notice(path, err));
    None
}

/// The block of a project-context read, or `None` (reported through `notices`) when it failed.
fn context_block(
    result: Result<Option<String>, String>,
    doc: ContextDocument,
    project: &ProjectData,
    notices: &mut Vec<String>,
) -> Option<String> {
    result.unwrap_or_else(|err| report_context_read_failure(doc, project, &err, notices))
}

/// One notice text for all project-context failures of a prompt (one line each), so a single
/// toast shows every one of them; `None` when nothing failed.
fn combined_context_notice(notices: &[String]) -> Option<String> {
    (!notices.is_empty()).then(|| notices.join("\n"))
}

#[cfg(not(target_arch = "wasm32"))]
fn build_ai_mt_chat_options(reasoning: AiMtReasoning) -> Option<ChatOptions> {
    reasoning.to_genai().map(|effort| {
        ChatOptions::default()
            .with_reasoning_effort(effort)
            .with_normalize_reasoning_content(true)
    })
}

fn build_ai_mt_batch_prompt(
    items: &[MtTranslateItem],
    include_existing_translation: bool,
) -> Result<String, String> {
    let mut groups: Vec<(String, Vec<&MtTranslateItem>)> = Vec::new();
    for item in items {
        let character = item.character.trim().to_string();
        if let Some((_, entries)) = groups.iter_mut().find(|(name, _)| *name == character) {
            entries.push(item);
        } else {
            groups.push((character, vec![item]));
        }
    }
    let payload = groups
        .into_iter()
        .map(|(character, replicas)| {
            let replicas = replicas
                .into_iter()
                .map(|item| {
                    let mut replica = serde_json::Map::new();
                    replica.insert("id".to_string(), Value::Number(item.bubble_id.into()));
                    replica.insert("text".to_string(), Value::String(item.text.clone()));
                    if include_existing_translation && !item.existing_translation.trim().is_empty()
                    {
                        replica.insert(
                            "existing_translation".to_string(),
                            Value::String(item.existing_translation.clone()),
                        );
                    }
                    Value::Object(replica)
                })
                .collect::<Vec<_>>();
            serde_json::json!({
                "character": character,
                "replicas": replicas,
            })
        })
        .collect::<Vec<_>>();
    let json = serde_json::to_string(&payload)
        .map_err(|err| tf!("translation.mt.serialize_batch_error", err = err))?;
    Ok(format!("Translate this JSON batch:\n{json}"))
}

/// Diagnostic counts for the image binaries attached to a single AI MT request: how many image
/// parts were sent and their total encoded (pre-base64) size in bytes. Used only for logging.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, Copy, Default)]
struct MtBatchImageStats {
    image_count: usize,
    image_bytes: usize,
}

/// One ordered element of an assembled AI MT user message, before it is turned into either a real
/// `genai` request or a human-readable preview. Keeps the exact text/image interleaving so both
/// consumers stay byte-for-byte identical.
enum MtUserPart {
    /// A text block exactly as it would be sent to the model.
    Text(String),
    /// An image bubble binary attached at this position, paired with its source bubble id.
    Image {
        bubble_id: i64,
        encoded: EncodedMtImage,
    },
}

/// Assembles the ordered parts of the AI MT user message for one batch.
///
/// Plain untranslated-text batches collapse to a single compact character-grouped prompt; batches
/// that carry context replicas or images switch to the ordered per-item representation with image
/// binaries interleaved after their item descriptor. This is the single source of truth shared by
/// the real request builder and the request preview.
fn build_ai_mt_user_parts(
    items: &[MtTranslateItem],
    options: &AiMtOptions,
) -> Result<Vec<MtUserPart>, String> {
    // The compact character-grouped prompt is only safe when the batch is plain untranslated text:
    // images need their binary parts, and context replicas need the ordered representation so the
    // model sees the exact reading-order interleaving of translated and untranslated replicas.
    let has_context = items.iter().any(|item| !item.needs_translation);
    if !has_context && !items.iter().any(|item| item.image.is_some()) {
        let prompt = build_ai_mt_batch_prompt(items, options.include_existing_translation)?;
        return Ok(vec![MtUserPart::Text(prompt)]);
    }

    let mut parts = vec![MtUserPart::Text(
        "Translate this ordered batch. Items appear in reading order. Each following text part describes one item; if an image follows that item description, use that attached image for that same id. Items marked \"context\": true are already translated and are included only to preserve reading order and dialogue continuity: do not translate them and do not include them in your output. Return only the required JSON array for the items that need translation.".to_string(),
    )];
    for item in items {
        let descriptor = ai_mt_ordered_item_descriptor(item, options.include_existing_translation)?;
        parts.push(MtUserPart::Text(descriptor));
        if let Some(image) = item.image.as_ref() {
            let encoded = load_mt_encoded_image(&options.project, image, options.image_detail)?;
            parts.push(MtUserPart::Image {
                bubble_id: item.bubble_id,
                encoded,
            });
        }
    }
    parts.push(MtUserPart::Text(
        "Return a flat JSON array containing only the items that need translation (omit every item marked \"context\": true). Text item shape: {\"id\": number, \"translation\": string}. Single-area image item shape: {\"id\": number, \"original_text\": string, \"translation\": string}. Multi-area image item shape: {\"id\": number, \"areas\": [{\"original_text\": string, \"translation\": string}, ...]} with one entry per input area in order.".to_string(),
    ));
    Ok(parts)
}

#[cfg(not(target_arch = "wasm32"))]
fn build_ai_mt_user_message(
    items: &[MtTranslateItem],
    options: &AiMtOptions,
) -> Result<(ChatMessage, MtBatchImageStats), String> {
    let user_parts = build_ai_mt_user_parts(items, options)?;
    // A single text part means a plain text-only batch: keep the compact `Text` message content so
    // context sizing and retained history match the previous behavior exactly.
    if let [MtUserPart::Text(text)] = user_parts.as_slice() {
        return Ok((
            ChatMessage::user(text.clone()),
            MtBatchImageStats::default(),
        ));
    }

    let mut parts = Vec::with_capacity(user_parts.len());
    let mut image_stats = MtBatchImageStats::default();
    for part in user_parts {
        match part {
            MtUserPart::Text(text) => parts.push(ContentPart::from_text(text)),
            MtUserPart::Image { bubble_id, encoded } => {
                image_stats.image_count = image_stats.image_count.saturating_add(1);
                image_stats.image_bytes =
                    image_stats.image_bytes.saturating_add(encoded.bytes.len());
                parts.push(ContentPart::from_binary_base64(
                    encoded.mime_type,
                    ms_ai_api::base64_encode(&encoded.bytes),
                    Some(format!("image-bubble-{bubble_id}.{}", encoded.extension)),
                ));
            }
        }
    }
    Ok((ChatMessage::user(parts), image_stats))
}

/// One ordered element of an AI MT request preview: text exactly as sent, or a decoded image shown
/// inline at the position the binary would occupy in the request.
#[derive(Debug, Clone)]
pub enum MtRequestPreviewPart {
    Text(String),
    Image(MtRequestPreviewImage),
}

/// A decoded image attachment for the request preview. `rgba` is row-major RGBA8 of size
/// `width * height * 4`, decoded from the exact PNG bytes that would be sent (`png_byte_len`).
#[derive(Debug, Clone)]
pub struct MtRequestPreviewImage {
    pub bubble_id: i64,
    pub width: u32,
    pub height: u32,
    pub png_byte_len: usize,
    pub rgba: Vec<u8>,
}

/// Human-readable preview of the first AI MT request (system prompt + first batch user message with
/// images inline) that a translate action would send, assembled without contacting the provider.
#[derive(Debug, Clone)]
pub struct MtRequestPreview {
    pub system_prompt: String,
    pub batch_total: usize,
    pub translate_count: usize,
    pub context_count: usize,
    pub total_item_count: usize,
    pub image_count: usize,
    pub image_bytes: usize,
    pub parts: Vec<MtRequestPreviewPart>,
}

/// Builds a preview of the first AI MT request for `items` under `options`, mirroring the real
/// assembly (sort, batch split, system prompt, ordered user parts) but decoding image binaries for
/// display instead of sending them.
///
/// `items` are taken by value and sorted internally with the configured sort mode. Returns an error
/// when there is nothing to translate or when an image fails to load, encode, or decode. This loads
/// and decodes images, so it must run off the GUI thread.
#[must_use = "the preview is the only result; ignoring it loses the assembled request"]
pub fn build_ai_mt_request_preview(
    source_lang: &str,
    target_lang: &str,
    mut items: Vec<MtTranslateItem>,
    options: &AiMtOptions,
) -> Result<MtRequestPreview, String> {
    sort_ai_mt_items(&mut items, options.sort_mode());
    if options.image_mode == AiMtImageMode::ImagesOnly {
        return build_ai_mt_imagebubble_request_preview(source_lang, target_lang, &items, options);
    }
    let batch_size = options.batch_size.clamp(1, 100);
    let batches = split_ai_mt_batches(&items, batch_size);
    let batch_total = batches.len();
    let Some(first) = batches.into_iter().next() else {
        return Err(t!("translation.mt.no_replicas_preview_status").to_string());
    };

    // A context notice is already logged; the preview shows the prompt exactly as a run would
    // build it, and the run itself surfaces the notice.
    let system_prompt = build_ai_mt_system_prompt(source_lang, target_lang, options).text;
    let translate_count = first.iter().filter(|item| item.needs_translation).count();
    let context_count = first.len().saturating_sub(translate_count);
    let user_parts = build_ai_mt_user_parts(first, options)?;

    let mut parts = Vec::with_capacity(user_parts.len());
    let mut image_count = 0usize;
    let mut image_bytes = 0usize;
    for part in user_parts {
        match part {
            MtUserPart::Text(text) => parts.push(MtRequestPreviewPart::Text(text)),
            MtUserPart::Image { bubble_id, encoded } => {
                // Re-decode of our own encoded MT image (a page crop, page-sized at most with
                // no detail cap): the page limits apply.
                let decoded = ms_page_ops::page_decode::decode_page_image(&encoded.bytes)
                    .map_err(|err| {
                        tf!("translation.mt.decode_preview_image_error", err = err)
                    })?
                    .to_rgba8();
                image_count = image_count.saturating_add(1);
                image_bytes = image_bytes.saturating_add(encoded.bytes.len());
                parts.push(MtRequestPreviewPart::Image(MtRequestPreviewImage {
                    bubble_id,
                    width: decoded.width(),
                    height: decoded.height(),
                    png_byte_len: encoded.bytes.len(),
                    rgba: decoded.into_raw(),
                }));
            }
        }
    }

    Ok(MtRequestPreview {
        system_prompt,
        batch_total,
        translate_count,
        context_count,
        total_item_count: first.len(),
        image_count,
        image_bytes,
        parts,
    })
}

/// Builds a preview of the first per-ImageBubble request: the system prompt, the chapter context
/// gathered before the first target image, and that target's instruction + decoded image. `items`
/// must already be sorted into reading order. `batch_total` reports the number of image requests the
/// run would make (one per target).
fn build_ai_mt_imagebubble_request_preview(
    source_lang: &str,
    target_lang: &str,
    items: &[MtTranslateItem],
    options: &AiMtOptions,
) -> Result<MtRequestPreview, String> {
    let target_total = items.iter().filter(|item| item.needs_translation).count();
    let mut context: Vec<String> = Vec::new();
    let mut target: Option<&MtTranslateItem> = None;
    for item in items {
        if item.needs_translation {
            target = Some(item);
            break;
        }
        context.push(imagebubble_context_line_for_item(
            item,
            options.image_context_source,
        ));
    }
    let Some(target) = target else {
        return Err(t!("translation.mt.no_imagebubble_preview_status").to_string());
    };

    // Context notice: see `build_ai_mt_request_preview`.
    let system_prompt = build_ai_mt_imagebubble_system_prompt(source_lang, target_lang, options).text;
    let encoded = imagebubble_target_image(options, target)?;
    let decoded = ms_page_ops::page_decode::decode_page_image(&encoded.bytes)
        .map_err(|err| tf!("translation.mt.decode_preview_image_error", err = err))?
        .to_rgba8();

    let mut parts = Vec::new();
    if !context.is_empty() {
        parts.push(MtRequestPreviewPart::Text(format!(
            "{IMAGEBUBBLE_CONTEXT_HEADER}\n{}",
            context.join("\n")
        )));
    }
    parts.push(MtRequestPreviewPart::Text(ai_mt_target_descriptor(
        target,
        options.include_existing_translation,
    )?));
    parts.push(MtRequestPreviewPart::Image(MtRequestPreviewImage {
        bubble_id: target.bubble_id,
        width: decoded.width(),
        height: decoded.height(),
        png_byte_len: encoded.bytes.len(),
        rgba: decoded.into_raw(),
    }));

    Ok(MtRequestPreview {
        system_prompt,
        batch_total: target_total,
        translate_count: 1,
        context_count: context.len(),
        total_item_count: context.len() + 1,
        image_count: 1,
        image_bytes: encoded.bytes.len(),
        parts,
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn replace_last_ai_mt_user_message_with_history(
    chat_req: &mut ChatRequest,
    items: &[MtTranslateItem],
    options: &AiMtOptions,
) -> Result<(), String> {
    if !items.iter().any(|item| item.image.is_some()) {
        return Ok(());
    }
    let Some(last_message) = chat_req.messages.last_mut() else {
        return Ok(());
    };
    *last_message = ChatMessage::user(build_ai_mt_history_prompt(
        items,
        options.include_existing_translation,
    )?);
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn build_ai_mt_history_prompt(
    items: &[MtTranslateItem],
    include_existing_translation: bool,
) -> Result<String, String> {
    let mut parts = vec![
        "Previously translated multimodal batch. Images were attached in the API request, but binary image data is omitted from retained chat history.".to_string(),
    ];
    for item in items {
        parts.push(ai_mt_ordered_item_descriptor(
            item,
            include_existing_translation,
        )?);
    }
    Ok(parts.join("\n\n"))
}

fn ai_mt_ordered_item_descriptor(
    item: &MtTranslateItem,
    include_existing_translation: bool,
) -> Result<String, String> {
    let mut entry = serde_json::Map::new();
    entry.insert("id".to_string(), Value::Number(item.bubble_id.into()));
    // Context replicas are flagged so the model keeps them for ordering but never translates them.
    if !item.needs_translation {
        entry.insert("context".to_string(), Value::Bool(true));
    }
    if !item.character.trim().is_empty() {
        entry.insert(
            "character".to_string(),
            Value::String(item.character.clone()),
        );
    }
    if let Some(image) = item.image.as_ref() {
        entry.insert("type".to_string(), Value::String("image".to_string()));
        if !image.description.trim().is_empty() {
            entry.insert(
                "description".to_string(),
                Value::String(image.description.clone()),
            );
        }
        if image.is_multi_area() {
            // Multi-area image bubble: list every text area so the model returns one
            // {original_text, translation} per area, in this exact order.
            entry.insert(
                "area_count".to_string(),
                Value::Number(image.areas.len().into()),
            );
            let areas = image
                .areas
                .iter()
                .enumerate()
                .map(|(idx, area)| {
                    let mut area_entry = serde_json::Map::new();
                    area_entry.insert("index".to_string(), Value::Number(idx.into()));
                    if !area.description.trim().is_empty() {
                        area_entry.insert(
                            "description".to_string(),
                            Value::String(area.description.clone()),
                        );
                    }
                    if !area.original.trim().is_empty() {
                        area_entry.insert(
                            "current_original_text".to_string(),
                            Value::String(area.original.clone()),
                        );
                    }
                    if let Some(bbox) = area.rel_bbox {
                        area_entry.insert(
                            "image_bbox".to_string(),
                            Value::Array(bbox.iter().map(|v| Value::from(f64::from(*v))).collect()),
                        );
                    }
                    Value::Object(area_entry)
                })
                .collect::<Vec<_>>();
            entry.insert("areas".to_string(), Value::Array(areas));
        } else if !item.text.trim().is_empty() {
            entry.insert(
                "current_original_text".to_string(),
                Value::String(item.text.clone()),
            );
        }
    } else {
        entry.insert("type".to_string(), Value::String("text".to_string()));
        entry.insert("text".to_string(), Value::String(item.text.clone()));
    }
    // A context replica must always carry its current translation (that is the continuity it
    // provides); a translatable replica only includes it when the option is enabled.
    if (!item.needs_translation || include_existing_translation)
        && !item.existing_translation.trim().is_empty()
    {
        entry.insert(
            "existing_translation".to_string(),
            Value::String(item.existing_translation.clone()),
        );
    }
    let json = serde_json::to_string(&Value::Object(entry))
        .map_err(|err| tf!("translation.mt.serialize_item_error", err = err))?;
    Ok(format!("Item:\n{json}"))
}

#[cfg(not(target_arch = "wasm32"))]
fn context_char_budget(percent: u8) -> usize {
    let percent = usize::from(percent.clamp(10, 100));
    AI_MT_CONTEXT_CHAR_BUDGET.saturating_mul(percent) / 100
}

#[derive(Debug)]
struct EncodedMtImage {
    bytes: Vec<u8>,
    mime_type: &'static str,
    extension: &'static str,
}

fn load_mt_encoded_image(
    project: &ProjectData,
    image: &MtImageInput,
    detail: AiMtImageDetail,
) -> Result<EncodedMtImage, String> {
    let source = match &image.source {
        MtImageSource::ExternalPath(raw_path) => {
            let path = resolve_project_image_bubble_path(project, raw_path);
            ms_page_ops::page_decode::open_page_image(&path).map_err(|err| match err {
                ms_page_ops::page_decode::PageDecodeError::TooLarge(size) => {
                ms_log::runtime_log::log_warn(format!("[mt] {} refused by the page limits: {size}", path.display()));
                ms_project::page_too_large_message(&path, size)
            }
                other @ (ms_page_ops::page_decode::PageDecodeError::Io(_) | ms_page_ops::page_decode::PageDecodeError::Image(_)) => tf!("translation.mt.open_image_error", path = path.display(), err = other),
            })?
        }
        MtImageSource::PageCrop {
            page_idx,
            crop_rect,
        } => {
            let page = project
                .pages
                .iter()
                .find(|page| page.idx == *page_idx)
                .ok_or_else(|| tf!("translation.mt.crop_page_not_found_error", page_idx = page_idx + 1))?;
            let source = ms_page_ops::page_decode::open_page_image(&page.path)
                .map_err(|err| match err {
                    ms_page_ops::page_decode::PageDecodeError::TooLarge(size) => {
                ms_log::runtime_log::log_warn(format!("[mt] {} refused by the page limits: {size}", page.path.display()));
                ms_project::page_too_large_message(&page.path, size)
            }
                    other @ (ms_page_ops::page_decode::PageDecodeError::Io(_) | ms_page_ops::page_decode::PageDecodeError::Image(_)) => {
                        tf!("translation.mt.open_page_error", page = page.path.display(), err = other)
                    }
                })?
                .to_rgba8();
            let rect = normalize_uv_rect(*crop_rect);
            let width = source.width().max(1);
            let height = source.height().max(1);
            let max_x = width as f32;
            let max_y = height as f32;
            let x1 = (rect[0] * max_x).floor().clamp(0.0, (max_x - 1.0).max(0.0)) as u32;
            let y1 = (rect[1] * max_y).floor().clamp(0.0, (max_y - 1.0).max(0.0)) as u32;
            let x2 = (rect[2] * max_x).ceil().clamp(x1 as f32 + 1.0, max_x) as u32;
            let y2 = (rect[3] * max_y).ceil().clamp(y1 as f32 + 1.0, max_y) as u32;
            let cropped = image::imageops::crop_imm(&source, x1, y1, x2 - x1, y2 - y1).to_image();
            image::DynamicImage::ImageRgba8(cropped)
        }
    };
    let source = prepare_mt_image_for_detail(source, detail);
    encode_png(source)
}

fn resolve_project_image_bubble_path(project: &ProjectData, raw_path: &str) -> PathBuf {
    let path = PathBuf::from(raw_path);
    if path.is_absolute() {
        return path;
    }
    let unsaved_path = project.paths.unsaved_dir.join(&path);
    if unsaved_path.exists() {
        return unsaved_path;
    }
    let saved_path = project.project_dir.join(&path);
    if saved_path.exists() {
        return saved_path;
    }
    unsaved_path
}

fn encode_png(image: image::DynamicImage) -> Result<EncodedMtImage, String> {
    let mut out = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
        .map_err(|err| tf!("translation.mt.encode_imagebubble_error", err = err))?;
    Ok(EncodedMtImage {
        bytes: out,
        mime_type: "image/png",
        extension: "png",
    })
}

fn prepare_mt_image_for_detail(
    image: image::DynamicImage,
    detail: AiMtImageDetail,
) -> image::DynamicImage {
    let Some(max_edge) = detail.max_edge_px() else {
        return image;
    };
    let width = image.width();
    let height = image.height();
    let longest_edge = width.max(height);
    if longest_edge <= max_edge {
        return image;
    }
    let scale = max_edge as f32 / longest_edge as f32;
    let new_width = ((width as f32) * scale).round().max(1.0) as u32;
    let new_height = ((height as f32) * scale).round().max(1.0) as u32;
    image.resize(new_width, new_height, image::imageops::FilterType::Lanczos3)
}

fn normalize_uv_rect(rect: [f32; 4]) -> [f32; 4] {
    [
        rect[0].min(rect[2]).clamp(0.0, 1.0),
        rect[1].min(rect[3]).clamp(0.0, 1.0),
        rect[0].max(rect[2]).clamp(0.0, 1.0),
        rect[1].max(rect[3]).clamp(0.0, 1.0),
    ]
}

#[cfg(not(target_arch = "wasm32"))]
fn prune_ai_mt_chat_context(
    chat_req: &mut ChatRequest,
    history_batch_sizes: &mut VecDeque<usize>,
    budget: usize,
) -> usize {
    let mut pruned_replicas = 0usize;
    while chat_req
        .messages
        .iter()
        .map(ChatMessage::size)
        .sum::<usize>()
        > budget
        && chat_req.messages.len() > 2
    {
        chat_req.messages.drain(0..2);
        pruned_replicas =
            pruned_replicas.saturating_add(history_batch_sizes.pop_front().unwrap_or(0));
    }
    pruned_replicas
}

/// Fills the title's notes template (`{charas}` / `{terms}` placeholders; a block whose
/// placeholder is absent is appended). `Ok(None)` when no template exists yet (file not found)
/// or the result is blank; `Err` on any other read failure of the template. A failed character
/// or term read inside it leaves that block empty and is reported through `notices`.
fn build_notes_prompt(
    project: &ProjectData,
    include_characters: bool,
    include_terms: bool,
    notices: &mut Vec<String>,
) -> std::io::Result<Option<String>> {
    let template = match fs::read_to_string(&project.paths.notes_file) {
        Ok(template) => template,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let chars = if include_characters {
        context_block(build_characters_prompt(project), ContextDocument::Characters, project, notices).unwrap_or_default()
    } else {
        String::new()
    };
    let terms = if include_terms {
        context_block(build_terms_prompt(project), ContextDocument::Terms, project, notices).unwrap_or_default()
    } else {
        String::new()
    };
    let mut text = template
        .replace("{charas}", &chars)
        .replace("{terms}", &terms);
    if include_characters && !template.contains("{charas}") && !chars.trim().is_empty() {
        text.push('\n');
        text.push_str(&chars);
    }
    if include_terms && !template.contains("{terms}") && !terms.trim().is_empty() {
        text.push('\n');
        text.push_str(&terms);
    }
    Ok((!text.trim().is_empty()).then_some(text))
}

/// The "Characters:" prompt block. `Ok(None)` for an absent or empty roster; `Err` (the
/// loader's technical message) when the roster cannot be read or parsed.
fn build_characters_prompt(project: &ProjectData) -> Result<Option<String>, String> {
    let chars = load_characters_for_notes(project)?;
    if chars.is_empty() {
        return Ok(None);
    }
    let lines = chars
        .into_iter()
        .filter(|entry| !entry.name.trim().is_empty())
        .map(|entry| {
            let description = entry.description.trim();
            if description.is_empty() {
                format!("- {}", entry.name.trim())
            } else {
                format!("- {}: {description}", entry.name.trim())
            }
        })
        .collect::<Vec<_>>();
    Ok((!lines.is_empty()).then(|| format!("Characters:\n{}", lines.join("\n"))))
}

/// The "Terms:" prompt block. `Ok(None)` for an absent or empty glossary; `Err` (the
/// loader's technical message) when the glossary cannot be read or parsed.
fn build_terms_prompt(project: &ProjectData) -> Result<Option<String>, String> {
    let terms = load_terms_for_notes(project)?;
    if terms.is_empty() {
        return Ok(None);
    }
    let lines = terms
        .into_iter()
        .filter(|entry| !entry.name.trim().is_empty())
        .map(|entry| {
            let mut parts = vec![entry.name.trim().to_string()];
            if !entry.orig_name.trim().is_empty() {
                parts.push(format!("orig: {}", entry.orig_name.trim()));
            }
            if !entry.description.trim().is_empty() {
                parts.push(entry.description.trim().to_string());
            }
            format!("- {}", parts.join(" | "))
        })
        .collect::<Vec<_>>();
    Ok((!lines.is_empty()).then(|| format!("Terms:\n{}", lines.join("\n"))))
}

pub fn character_for_bubble(bubble: &Bubble, use_character_names: bool) -> String {
    if !use_character_names {
        return String::new();
    }
    let character = bubble_extra_string(&bubble.extra, "character_name");
    let clarification = bubble_extra_string(&bubble.extra, "clarification");
    if character.trim().is_empty() {
        return String::new();
    }
    if clarification.trim().is_empty() {
        character
    } else {
        format!("{character} ({clarification})")
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AiApiService, AiMtContextSource, AiMtImageDetail, AiMtImageMode, AiMtOptions,
        AiMtReasoning, AiMtSortMode, IMAGEBUBBLE_CONTEXT_HEADER, MtImageArea,
        MtImageInput, MtImageSource, MtRequestPreviewPart, MtTranslateItem, ResolvedImageText,
        ai_mt_ordered_item_descriptor, build_ai_mt_batch_prompt, build_ai_mt_history_prompt,
        build_ai_mt_imagebubble_request_preview, build_ai_mt_request_preview,
        imagebubble_context_line_for_item, imagebubble_context_line_for_target,
        prepare_mt_image_for_detail,
        sort_ai_mt_items, split_ai_mt_batches, ProjectContextSources, project_context_sources,
    };
    use ms_models::SessionCapabilities;
    use ms_project::{CanvasSettings, ProjectData, ProjectPaths};
    use std::path::PathBuf;
    use std::sync::Arc;

    /// The notes template replaces the two separate blocks in a project, and a single-image
    /// session reads no project-context document whatever the persisted toggles say.
    #[test]
    fn project_context_sources_follow_the_toggles_and_skip_single_image_sessions() {
        let none = ProjectContextSources { notes: false, characters: false, terms: false };
        assert_eq!(
            project_context_sources(true, true, true, true),
            ProjectContextSources { notes: true, characters: false, terms: false }
        );
        assert_eq!(
            project_context_sources(false, true, false, true),
            ProjectContextSources { notes: false, characters: true, terms: false }
        );
        assert_eq!(
            project_context_sources(false, false, true, true),
            ProjectContextSources { notes: false, characters: false, terms: true }
        );
        for (notes, characters, terms) in [(true, true, true), (false, true, true), (false, false, false)] {
            assert_eq!(project_context_sources(notes, characters, terms, false), none);
        }
    }

    /// Minimal in-memory `ProjectData` for tests that do not touch image binaries or notes files.
    fn empty_project() -> ProjectData {
        let empty_path = PathBuf::new;
        ProjectData {
            project_dir: empty_path(),
            image_dir: empty_path(),
            pages: Vec::new(),
            bubbles: Arc::new(Vec::new()),
            paths: ProjectPaths {
                project_dir: empty_path(),
                title_dir: empty_path(),
                notes_file: empty_path(),
                char_favorites_file: empty_path(),
                color_presets_file: empty_path(),
                bubbles_file: empty_path(),
                src_dir: empty_path(),
                clean_layers_dir: empty_path(),
                cleaned_dir: empty_path(),
                alt_vers_dir: empty_path(),
                saved_dir: empty_path(),
                image_bubbles_dir: empty_path(),
                text_images_dir: empty_path(),
                layers_dir: empty_path(),
                text_detection_dir: empty_path(),
                characters_dir: empty_path(),
                terms_file: empty_path(),
                settings_file: empty_path(),
                unsaved_dir: empty_path(),
                unsaved_bubbles_file: empty_path(),
                unsaved_clean_layers_dir: empty_path(),
                unsaved_image_bubbles_dir: empty_path(),
                unsaved_text_images_dir: empty_path(),
                unsaved_layers_dir: empty_path(),
            },
            comic_type: None,
            canvas_settings: CanvasSettings::default(),
            settings_data: serde_json::Value::Null,
            session: Default::default(),
        }
    }

    /// A missing notes template is "no notes"; any other read failure is an error that the
    /// system prompt turns into a logged run notice instead of silently dropping it (S-007).
    /// Characters and terms stay off, so no title document other than the template is read.
    #[test]
    fn notes_template_read_failure_becomes_a_context_notice() {
        let dir = std::env::temp_dir().join(format!("ms_mt_notes_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create the test's temp dir");
        let mut project = empty_project();

        project.paths.notes_file = dir.join("missing_notes.txt");
        assert!(matches!(super::build_notes_prompt(&project, false, false, &mut Vec::new()), Ok(None)));

        project.paths.notes_file = dir.join("notes.txt");
        std::fs::write(&project.paths.notes_file, "Keep honorifics.").expect("write the test template");
        assert_eq!(super::build_notes_prompt(&project, false, false, &mut Vec::new()).ok().flatten().as_deref(), Some("Keep honorifics."));

        // A directory cannot be read as a file: a real read failure, not "not found".
        project.paths.notes_file = dir.clone();
        assert!(super::build_notes_prompt(&project, false, false, &mut Vec::new()).is_err());
        let mut options = ai_options(4);
        options.use_notes_prompt = true;
        options.project = project;
        let mut parts = Vec::new();
        let notice = super::push_project_context_parts(&mut parts, &options);
        assert!(parts.is_empty(), "no notes block without a readable template: {parts:?}");
        assert!(notice.is_some(), "the read failure must reach the run as a notice");
        assert_eq!(super::build_ai_mt_system_prompt("en", "ru", &options).context_notice, notice);

        std::fs::remove_dir_all(&dir).expect("remove the test's temp dir");
    }

    /// A character roster that cannot be read is reported like the notes template: the block
    /// is left out (separately, and inside a readable notes template) and a notice is raised.
    #[test]
    fn character_roster_read_failure_becomes_a_context_notice() {
        let dir = std::env::temp_dir().join(format!("ms_mt_chars_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create the test's temp dir");
        let mut project = empty_project();
        // A regular file where the characters DIRECTORY is expected: the roster loader cannot
        // create the directory, a real read failure (nothing else is touched).
        project.paths.characters_dir = dir.join("not_a_dir");
        std::fs::write(&project.paths.characters_dir, "x").expect("write the blocking file");
        assert!(super::build_characters_prompt(&project).is_err());

        let mut options = ai_options(4);
        options.include_characters = true;
        options.project = project.clone();
        let mut parts = Vec::new();
        let notice = super::push_project_context_parts(&mut parts, &options);
        assert!(parts.is_empty(), "{parts:?}");
        assert!(notice.is_some());

        project.paths.notes_file = dir.join("notes.txt");
        std::fs::write(&project.paths.notes_file, "Notes {charas} end").expect("write the test template");
        let mut notices = Vec::new();
        let notes = super::build_notes_prompt(&project, true, false, &mut notices).expect("the template is readable");
        assert_eq!(notes.as_deref(), Some("Notes  end"));
        assert_eq!(notices.len(), 1);

        std::fs::remove_dir_all(&dir).expect("remove the test's temp dir");
    }

    /// Several failures of one prompt become ONE notice text (one line each), so a single toast
    /// shows all of them instead of the last overwriting the others.
    #[test]
    fn context_notices_are_combined_into_one_text() {
        assert_eq!(super::combined_context_notice(&[]), None);
        let notices = ["notes failed".to_string(), "terms failed".to_string()];
        assert_eq!(super::combined_context_notice(&notices).as_deref(), Some("notes failed\nterms failed"));
    }

    /// Builds plain AI MT options with the given batch size for preview/batching tests.
    fn ai_options(batch_size: usize) -> AiMtOptions {
        AiMtOptions {
            service: AiApiService::OpenAi,
            base_url: String::new(),
            model: "gpt-test".to_string(),
            system_instruction: "Translate well.".to_string(),
            sort_mode: AiMtSortMode::Height,
            use_character_names: false,
            use_notes_prompt: false,
            include_characters: false,
            include_terms: false,
            batch_size,
            reasoning: AiMtReasoning::None,
            context_limit_percent: 50,
            include_existing_translation: false,
            image_detail: AiMtImageDetail::Auto,
            image_mode: AiMtImageMode::Normal,
            image_context_source: AiMtContextSource::Translation,
            strict_json: false,
            session_caps: SessionCapabilities::PROJECT,
            project: empty_project(),
        }
    }

    /// Builds a context (non-target) text replica with both original and translation filled.
    fn ctx_item(bubble_id: i64, original: &str, translation: &str) -> MtTranslateItem {
        MtTranslateItem {
            bubble_id,
            page_idx: 0,
            img_v: f32::from(bubble_id as i16),
            order: bubble_id as i32,
            character: String::new(),
            text: original.to_string(),
            existing_translation: translation.to_string(),
            image: None,
            needs_translation: false,
        }
    }

    /// Builds a translatable single-area ImageBubble target for the ImagesOnly tests.
    fn image_target(bubble_id: i64) -> MtTranslateItem {
        MtTranslateItem {
            bubble_id,
            page_idx: 0,
            img_v: f32::from(bubble_id as i16),
            order: bubble_id as i32,
            character: String::new(),
            text: String::new(),
            existing_translation: String::new(),
            image: Some(MtImageInput {
                description: String::new(),
                source: MtImageSource::ExternalPath(format!("image_bubbles/{bubble_id}.png")),
                areas: vec![MtImageArea {
                    description: String::new(),
                    original: String::new(),
                    rel_bbox: None,
                }],
            }),
            needs_translation: true,
        }
    }

    #[test]
    fn imagebubble_context_prefix_is_append_only() {
        // The context block for the second image must contain the first image's context block as a
        // literal prefix — the invariant provider prompt caching relies on.
        let one = imagebubble_context_line_for_item(
            &ctx_item(1, "hello", "привет"),
            AiMtContextSource::Translation,
        );
        let two = imagebubble_context_line_for_item(
            &ctx_item(2, "world", "мир"),
            AiMtContextSource::Translation,
        );
        let first = format!("{IMAGEBUBBLE_CONTEXT_HEADER}\n{one}");
        let second = format!("{IMAGEBUBBLE_CONTEXT_HEADER}\n{one}\n{two}");
        assert!(second.starts_with(&first));
    }

    #[test]
    fn imagebubble_context_source_switches_original_vs_translation() {
        let item = ctx_item(7, "SALE", "распродажа");
        let original = imagebubble_context_line_for_item(&item, AiMtContextSource::Original);
        let translation = imagebubble_context_line_for_item(&item, AiMtContextSource::Translation);
        assert!(original.contains("SALE") && !original.contains("распродажа"));
        assert!(translation.contains("распродажа") && !translation.contains("SALE"));
        // Translation falls back to the original when there is no translation yet.
        let untranslated = ctx_item(8, "RUN", "");
        let fallback =
            imagebubble_context_line_for_item(&untranslated, AiMtContextSource::Translation);
        assert!(fallback.contains("RUN"));
    }

    #[test]
    fn imagebubble_target_context_uses_resolved_text_not_binary() {
        // After translating, the image folds into context as text (resolved translation), never as a
        // binary reference, so later requests keep a cheap cacheable prefix.
        let target = image_target(9);
        let resolved = ResolvedImageText {
            original: "BANG".to_string(),
            translation: "БАХ".to_string(),
        };
        let line = imagebubble_context_line_for_target(
            &target,
            AiMtContextSource::Translation,
            Some(&resolved),
        );
        assert!(line.contains("\"id\":9"));
        assert!(line.contains("БАХ"));
        assert!(!line.contains("image_bubbles"));
        assert!(!line.contains("base64") && !line.contains("data:image"));
    }

    #[test]
    fn imagebubble_request_preview_renders_single_target_image() {
        let _locale = crate::hold_locale_for_test();
        // Two context replicas then one image target: the preview must describe exactly one image and
        // carry the per-image system contract.
        let mut items = vec![
            ctx_item(1, "a", "а"),
            ctx_item(2, "b", "б"),
            image_target(3),
        ];
        // prepare_mt_image_for_detail is not exercised here; the external path won't load, so guard
        // only the pre-load assembly by checking the error path stays specific to image loading.
        sort_ai_mt_items(&mut items, AiMtSortMode::Number);
        let options = ai_options(10);
        let result = build_ai_mt_imagebubble_request_preview("en", "ru", &items, &options);
        // The fake external image path cannot be opened, so the preview fails at image load — but
        // only after selecting the single target and gathering its two context replicas.
        assert!(result.is_err());
        let err = result.unwrap_err();
        // Pin the catalog key rather than a Russian substring. Tests share one process and
        // `locale_store`'s tests install a catalog into the process-global `ArcSwap`, so which
        // language `t!` yields here depends on test order. Comparing against the template's
        // fixed prefix is locale-independent and still proves the image-load error was chosen.
        let template = t!("translation.mt.open_image_error");
        let prefix = template.split("{path}").next().unwrap_or(template);
        assert!(
            err.starts_with(prefix),
            "expected the image-load error, got {err:?}"
        );
    }

    /// Both AI MT sort modes reach the shared comparator: `Number` is the numbered bubble order.
    #[test]
    fn ai_sort_modes_map_onto_the_shared_bubble_order() {
        let keyed = |bubble_id: i64, page_idx: usize, order: i32, img_v: f32| {
            let mut item = text_item(bubble_id, true);
            item.page_idx = page_idx;
            item.order = order;
            item.img_v = img_v;
            item
        };
        let ids = |items: &[MtTranslateItem]| items.iter().map(|item| item.bubble_id).collect::<Vec<_>>();
        let mut items = vec![keyed(1, 1, 0, 0.1), keyed(2, 0, 2, 0.2), keyed(3, 0, 1, 0.9)];
        sort_ai_mt_items(&mut items, AiMtSortMode::Height);
        assert_eq!(ids(&items), [2, 3, 1]);
        sort_ai_mt_items(&mut items, AiMtSortMode::Number);
        assert_eq!(ids(&items), [3, 2, 1]);
    }

    /// Builds a plain text replica with the given translate flag for batching/context tests.
    fn text_item(bubble_id: i64, needs_translation: bool) -> MtTranslateItem {
        MtTranslateItem {
            bubble_id,
            page_idx: 0,
            img_v: 0.0,
            order: 0,
            character: String::new(),
            text: format!("orig {bubble_id}"),
            existing_translation: if needs_translation {
                String::new()
            } else {
                format!("перевод {bubble_id}")
            },
            image: None,
            needs_translation,
        }
    }

    /// Collects the bubble ids of each produced batch for compact assertions.
    fn batch_ids(items: &[MtTranslateItem], batch_size: usize) -> Vec<Vec<i64>> {
        split_ai_mt_batches(items, batch_size)
            .into_iter()
            .map(|chunk| chunk.iter().map(|item| item.bubble_id).collect())
            .collect()
    }

    #[test]
    fn ai_batch_prompt_groups_replicas_by_character() {
        let items = vec![
            MtTranslateItem {
                bubble_id: 2,
                page_idx: 0,
                img_v: 0.2,
                order: 2,
                character: "A".to_string(),
                text: "second".to_string(),
                existing_translation: String::new(),
                image: None,
                needs_translation: true,
            },
            MtTranslateItem {
                bubble_id: 5,
                page_idx: 0,
                img_v: 0.3,
                order: 3,
                character: "A".to_string(),
                text: "third".to_string(),
                existing_translation: String::new(),
                image: None,
                needs_translation: true,
            },
            MtTranslateItem {
                bubble_id: 1,
                page_idx: 0,
                img_v: 0.1,
                order: 1,
                character: "B".to_string(),
                text: "first".to_string(),
                existing_translation: String::new(),
                image: None,
                needs_translation: true,
            },
        ];
        let prompt = build_ai_mt_batch_prompt(&items, false).expect("prompt");
        assert!(prompt.contains("\"character\":\"A\""));
        assert!(prompt.contains("\"id\":2"));
        assert!(prompt.contains("\"id\":5"));
        assert!(prompt.contains("\"character\":\"B\""));
    }

    #[test]
    fn ai_batch_prompt_can_include_existing_translation() {
        let items = vec![MtTranslateItem {
            bubble_id: 7,
            page_idx: 0,
            img_v: 0.1,
            order: 1,
            character: String::new(),
            text: "hello".to_string(),
            existing_translation: "старый перевод".to_string(),
            image: None,
            needs_translation: true,
        }];
        let prompt = build_ai_mt_batch_prompt(&items, true).expect("prompt");
        assert!(prompt.contains("\"existing_translation\":\"старый перевод\""));
    }

    #[test]
    fn ai_multimodal_item_descriptor_includes_description() {
        let item = MtTranslateItem {
            bubble_id: 9,
            page_idx: 0,
            img_v: 0.1,
            order: 1,
            character: String::new(),
            text: String::new(),
            existing_translation: String::new(),
            image: Some(MtImageInput {
                description: "sign on a store window".to_string(),
                source: MtImageSource::ExternalPath("image_bubbles/9.png".to_string()),
                areas: vec![MtImageArea {
                    description: "sign on a store window".to_string(),
                    original: String::new(),
                    rel_bbox: None,
                }],
            }),
            needs_translation: true,
        };
        let descriptor = ai_mt_ordered_item_descriptor(&item, false).expect("descriptor");
        assert!(descriptor.contains("\"type\":\"image\""));
        assert!(descriptor.contains("\"description\":\"sign on a store window\""));
    }

    #[test]
    fn ai_multimodal_history_prompt_omits_binary_image_data() {
        let items = vec![MtTranslateItem {
            bubble_id: 9,
            page_idx: 0,
            img_v: 0.1,
            order: 1,
            character: String::new(),
            text: "SALE".to_string(),
            existing_translation: String::new(),
            image: Some(MtImageInput {
                description: "sign".to_string(),
                source: MtImageSource::ExternalPath("image_bubbles/9.png".to_string()),
                areas: vec![MtImageArea {
                    description: "sign".to_string(),
                    original: "SALE".to_string(),
                    rel_bbox: None,
                }],
            }),
            needs_translation: true,
        }];
        let prompt = match build_ai_mt_history_prompt(&items, false) {
            Ok(prompt) => prompt,
            Err(error) => panic!("history prompt failed: {error}"),
        };
        assert!(prompt.contains("binary image data is omitted"));
        assert!(prompt.contains("\"type\":\"image\""));
        assert!(!prompt.contains("data:image"));
        assert!(!prompt.contains("base64"));
    }

    #[test]
    fn ai_multimodal_descriptor_lists_areas_for_multi_area_image() {
        let item = MtTranslateItem {
            bubble_id: 7,
            page_idx: 0,
            img_v: 0.2,
            order: 1,
            character: String::new(),
            text: String::new(),
            existing_translation: String::new(),
            image: Some(MtImageInput {
                description: "two signs".to_string(),
                source: MtImageSource::ExternalPath("image_bubbles/7.png".to_string()),
                areas: vec![
                    MtImageArea {
                        description: "left sign".to_string(),
                        original: String::new(),
                        rel_bbox: Some([0.0, 0.0, 0.5, 1.0]),
                    },
                    MtImageArea {
                        description: "right sign".to_string(),
                        original: String::new(),
                        rel_bbox: Some([0.5, 0.0, 1.0, 1.0]),
                    },
                ],
            }),
            needs_translation: true,
        };
        let descriptor = ai_mt_ordered_item_descriptor(&item, false).expect("descriptor");
        assert!(descriptor.contains("\"area_count\":2"));
        assert!(descriptor.contains("\"areas\""));
        assert!(descriptor.contains("left sign") && descriptor.contains("right sign"));
        assert!(descriptor.contains("image_bbox"));
    }

    #[test]
    fn ai_image_detail_parses_legacy_and_current_keys() {
        assert_eq!(AiMtImageDetail::from_key("jpeg_60"), AiMtImageDetail::Low);
        assert_eq!(AiMtImageDetail::from_key("png"), AiMtImageDetail::High);
        assert_eq!(AiMtImageDetail::from_key("unknown"), AiMtImageDetail::Auto);
    }

    #[test]
    fn ai_low_image_detail_downscales_long_edge_without_jpeg_loss() {
        let image = image::DynamicImage::ImageRgba8(image::RgbaImage::new(1200, 600));
        let prepared = prepare_mt_image_for_detail(image, AiMtImageDetail::Low);
        assert_eq!(prepared.width(), 512);
        assert_eq!(prepared.height(), 256);
    }

    #[test]
    fn batch_split_includes_context_around_untranslated_replica() {
        // [ctx, NEEDS, ctx]: with room in the batch the untranslated replica keeps its surrounding
        // already-translated context in reading order.
        let items = vec![text_item(1, false), text_item(2, true), text_item(3, false)];
        assert_eq!(batch_ids(&items, 2), vec![vec![1, 2, 3]]);
    }

    #[test]
    fn batch_split_defers_context_after_batch_limit_is_reached() {
        // [NEEDS, ctx, NEEDS] with batch_size 1: the limit is hit at id 1, so the following context
        // id 2 is not pulled into the first batch; it joins the window only once translation reaches
        // id 3.
        let items = vec![text_item(1, true), text_item(2, false), text_item(3, true)];
        assert_eq!(batch_ids(&items, 1), vec![vec![1], vec![2, 3]]);
    }

    #[test]
    fn batch_split_drops_trailing_context_only_run() {
        // A trailing run of already-translated replicas with no untranslated replica after them is
        // never sent on its own.
        let items = vec![text_item(1, true), text_item(2, true), text_item(3, false)];
        assert_eq!(batch_ids(&items, 2), vec![vec![1, 2]]);
    }

    #[test]
    fn batch_split_keeps_leading_context_for_first_window() {
        let items = vec![text_item(1, false), text_item(2, false), text_item(3, true)];
        assert_eq!(batch_ids(&items, 2), vec![vec![1, 2, 3]]);
    }

    #[test]
    fn request_preview_covers_only_first_batch_with_system_prompt() {
        // Three translatable replicas with batch_size 2 -> two batches; the preview must describe
        // only the first batch while reporting the total batch count.
        let items = vec![text_item(1, true), text_item(2, true), text_item(3, true)];
        let preview = build_ai_mt_request_preview("ja", "ru", items, &ai_options(2))
            .expect("preview builds for plain text items");

        assert_eq!(preview.batch_total, 2);
        assert_eq!(preview.translate_count, 2);
        assert_eq!(preview.context_count, 0);
        assert_eq!(preview.total_item_count, 2);
        assert_eq!(preview.image_count, 0);
        assert!(preview.system_prompt.contains("Translate well."));
        assert!(preview.system_prompt.contains("Target language: ru"));
        // A plain text-only batch collapses to a single grouped text part with no images.
        assert_eq!(preview.parts.len(), 1);
        let MtRequestPreviewPart::Text(text) = &preview.parts[0] else {
            panic!("expected a single text part for a text-only batch");
        };
        assert!(text.contains("orig 1"));
        assert!(text.contains("orig 2"));
        // The third replica belongs to the second batch and must not leak into the preview.
        assert!(!text.contains("orig 3"));
    }

    #[test]
    fn request_preview_errors_when_nothing_to_translate() {
        // Only context replicas: no translatable replica means no batch and no preview.
        let items = vec![text_item(1, false), text_item(2, false)];
        let result = build_ai_mt_request_preview("ja", "ru", items, &ai_options(4));
        assert!(result.is_err());
    }

    #[test]
    fn context_descriptor_flags_item_and_carries_existing_translation() {
        let item = text_item(4, false);
        let descriptor = ai_mt_ordered_item_descriptor(&item, false).expect("descriptor");
        assert!(descriptor.contains("\"context\":true"));
        assert!(descriptor.contains("\"existing_translation\":\"перевод 4\""));
    }

    #[test]
    fn strict_json_adds_the_wrapper_rule_to_the_system_prompt() {
        let mut options = ai_options(4);
        let plain = super::build_ai_mt_system_prompt("en", "ru", &options).text;
        assert!(!plain.contains("{\"items\": [...]}"));
        options.strict_json = true;
        assert!(super::build_ai_mt_system_prompt("en", "ru", &options).text.contains("{\"items\": [...]}"));
    }
}

/// The plain-MT run loop (`PlainMtRun`: batching, per-bubble events, cancel, rate-limit stop)
/// and the controller's mapping of the limiter events, over a scripted backend and a fake-clock
/// limiter; no network.
#[cfg(test)]
mod plain_mt_tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use super::{
        ActiveMtRun, MtControllerEvent, MtItemError, MtItemErrorKind, MtRateLimitWait, MtRateLimitWaitReason, MtRunCancel, MtService, MtTranslateItem, MtWaitStatus,
        PlainMtRun, TranslationMtController, WorkerEvent, item_results_to_messages, whole_minutes_ceil,
    };
    use crate::machine_translators::MachineTranslatorBackend;
    use crate::mt_limits::call::MtCall;
    use crate::mt_limits::test_support::FakeClock;

    type BatchReply = Result<Vec<Result<String, MtItemError>>, String>;

    /// Records every batch it is given and answers scripted replies in order; once the script
    /// is used up it translates every text as `tr <text>`. Optionally sets a cancel flag while
    /// its `cancel_during`-th call (1-based) is in flight.
    struct ScriptedBackend<'a> {
        batch_size: usize,
        replies: RefCell<VecDeque<BatchReply>>,
        batches: RefCell<Vec<Vec<String>>>,
        cancel_during: Option<(usize, &'a AtomicBool)>,
    }

    impl<'a> ScriptedBackend<'a> {
        fn new(batch_size: usize, replies: Vec<BatchReply>) -> Self {
            Self { batch_size, replies: RefCell::new(replies.into()), batches: RefCell::new(Vec::new()), cancel_during: None }
        }

        fn cancelling(mut self, call_number: usize, flag: &'a AtomicBool) -> Self {
            self.cancel_during = Some((call_number, flag));
            self
        }

        fn batches(&self) -> Vec<Vec<String>> {
            self.batches.borrow().clone()
        }
    }

    impl MachineTranslatorBackend for ScriptedBackend<'_> {
        fn translate_texts(&self, _call: &MtCall<'_>, _source_lang: &str, _target_lang: &str, texts: Vec<String>) -> BatchReply {
            self.batches.borrow_mut().push(texts.clone());
            if let Some((call_number, flag)) = self.cancel_during
                && self.batches.borrow().len() == call_number
            {
                flag.store(true, Ordering::Relaxed);
            }
            self.replies.borrow_mut().pop_front().unwrap_or_else(|| Ok(texts.iter().map(|text| Ok(format!("tr {text}"))).collect()))
        }

        fn preferred_batch_size(&self) -> usize {
            self.batch_size
        }
    }

    fn item(bubble_id: i64, needs_translation: bool) -> MtTranslateItem {
        MtTranslateItem {
            bubble_id,
            page_idx: 0,
            img_v: 0.0,
            order: 0,
            character: String::new(),
            text: format!("t{bubble_id}"),
            existing_translation: String::new(),
            image: None,
            needs_translation,
        }
    }

    fn items(ids: &[i64]) -> Vec<MtTranslateItem> {
        ids.iter().map(|&id| item(id, true)).collect()
    }

    fn failed(message: &str) -> Result<String, MtItemError> {
        Err(MtItemError::failed(message.to_string()))
    }

    /// Compact, exhaustive rendering of the worker events for order assertions.
    fn describe(event: &WorkerEvent) -> String {
        match event {
            WorkerEvent::RunStarted { total, .. } => format!("started {total}"),
            WorkerEvent::ItemTranslated { bubble_id, translated_text, .. } => format!("ok {bubble_id} {translated_text}"),
            WorkerEvent::ItemAreasTranslated { bubble_id, .. } => format!("areas {bubble_id}"),
            WorkerEvent::ItemFailed { bubble_id, error, .. } => format!("fail {bubble_id} {error}"),
            WorkerEvent::ItemWarning { bubble_id, .. } => format!("warn {bubble_id}"),
            WorkerEvent::RunFinished { translated, errors, .. } => format!("finished {translated}/{errors}"),
            WorkerEvent::RunCancelled { translated, errors, .. } => format!("cancelled {translated}/{errors}"),
            WorkerEvent::RunFailed { error, .. } => format!("run failed {error}"),
            WorkerEvent::ContextNotice { notice, .. } => format!("notice {notice}"),
            WorkerEvent::Progress { translated, errors, total, .. } => format!("progress {translated}/{errors}/{total}"),
            WorkerEvent::RateLimitWait { wait, .. } => format!("wait {wait:?}"),
            WorkerEvent::RunRateLimited { service, translated, errors, retry_in_secs, .. } => format!("rate limited {service:?} {translated}/{errors} {retry_in_secs}"),
        }
    }

    /// Runs `PlainMtRun` over `backend` with a fake-clock limiter and returns its events.
    fn run_plain(backend: &ScriptedBackend<'_>, cancel: &AtomicBool, items: Vec<MtTranslateItem>) -> Vec<String> {
        let (_clock, registry) = FakeClock::registry();
        let (evt_tx, evt_rx) = mpsc::channel();
        let ignore = |_status: Option<MtWaitStatus>| {};
        let call = MtCall::for_run(&registry, cancel, &ignore);
        let total = items.iter().filter(|item| item.needs_translation).count();
        let run = PlainMtRun { run_id: 7, service: MtService::Deepl, source_lang: "ja", target_lang: "ru", total, evt_tx: &evt_tx };
        run.run(backend, &call, items);
        drop(evt_tx);
        evt_rx.iter().map(|event| describe(&event)).collect()
    }

    fn texts(ids: &[i64]) -> Vec<String> {
        ids.iter().map(|id| format!("t{id}")).collect()
    }

    #[test]
    fn batch_size_one_sends_one_call_per_bubble_and_skips_context_items() {
        let backend = ScriptedBackend::new(1, Vec::new());
        let cancel = AtomicBool::new(false);
        let mut run_items = items(&[1, 2]);
        run_items.insert(1, item(9, false));
        run_items.push(item(3, true));
        let events = run_plain(&backend, &cancel, run_items);
        assert_eq!(backend.batches(), [texts(&[1]), texts(&[2]), texts(&[3])]);
        assert_eq!(events, ["ok 1 tr t1", "progress 1/0/3", "ok 2 tr t2", "progress 2/0/3", "ok 3 tr t3", "progress 3/0/3", "finished 3/0"]);
    }

    #[test]
    fn batches_keep_input_order_and_per_item_errors() {
        let backend = ScriptedBackend::new(2, vec![Ok(vec![Ok("a".to_string()), failed("bad 2")]), Ok(vec![failed("bad 3"), Ok("d".to_string())])]);
        let cancel = AtomicBool::new(false);
        let events = run_plain(&backend, &cancel, items(&[1, 2, 3, 4, 5]));
        assert_eq!(backend.batches(), [texts(&[1, 2]), texts(&[3, 4]), texts(&[5])]);
        assert_eq!(
            events,
            [
                "ok 1 a", "progress 1/0/5", "fail 2 bad 2", "progress 1/1/5", "fail 3 bad 3", "progress 1/2/5", "ok 4 d", "progress 2/2/5", "ok 5 tr t5",
                "progress 3/2/5", "finished 3/2",
            ]
        );
    }

    #[test]
    fn a_wrong_result_count_or_a_provider_error_fails_the_whole_batch() {
        let backend = ScriptedBackend::new(2, vec![Ok(vec![Ok("only one".to_string())]), Err("setup failed".to_string())]);
        let cancel = AtomicBool::new(false);
        let events = run_plain(&backend, &cancel, items(&[1, 2, 3, 4]));
        assert_eq!(events.len(), 9, "{events:?}");
        assert!(events[0].starts_with("fail 1 ") && events[2].starts_with("fail 2 ") && events[0] == events[2].replacen("fail 2", "fail 1", 1), "{events:?}");
        assert_eq!(events[1], "progress 0/1/4");
        assert_eq!(&events[4..], ["fail 3 setup failed", "progress 0/3/4", "fail 4 setup failed", "progress 0/4/4", "finished 0/4"]);
    }

    #[test]
    fn cancel_during_a_call_ends_the_run_before_the_next_batch() {
        let cancel = AtomicBool::new(false);
        let backend = ScriptedBackend::new(2, Vec::new()).cancelling(2, &cancel);
        let events = run_plain(&backend, &cancel, items(&[1, 2, 3, 4, 5]));
        assert_eq!(backend.batches(), [texts(&[1, 2]), texts(&[3, 4])], "no call after the cancel");
        assert_eq!(events, ["ok 1 tr t1", "progress 1/0/5", "ok 2 tr t2", "progress 2/0/5", "cancelled 2/0"]);
    }

    #[test]
    fn a_cancelled_item_ends_the_run_and_a_set_flag_sends_nothing() {
        let cancelled = Err(MtItemError { message: "stopped".to_string(), kind: MtItemErrorKind::Cancelled });
        let backend = ScriptedBackend::new(3, vec![Ok(vec![Ok("a".to_string()), cancelled, Ok(String::new())])]);
        let cancel = AtomicBool::new(false);
        // The batch's other results are applied before the run ends.
        assert_eq!(run_plain(&backend, &cancel, items(&[1, 2, 3, 4])), ["ok 1 a", "progress 1/0/4", "ok 3 ", "progress 2/0/4", "cancelled 2/0"]);

        let untouched = ScriptedBackend::new(1, Vec::new());
        let stopped = AtomicBool::new(true);
        assert_eq!(run_plain(&untouched, &stopped, items(&[1])), ["cancelled 0/0"]);
        assert!(untouched.batches().is_empty());
    }

    #[test]
    fn a_cooling_service_fails_the_item_and_stops_the_run_after_its_batch() {
        let cooling = |secs| Err(MtItemError { message: "cooling".to_string(), kind: MtItemErrorKind::CoolingDown { retry_in: Duration::from_secs(secs) } });
        let backend = ScriptedBackend::new(5, vec![Ok(vec![Ok("a".to_string()), cooling(300), Ok("c".to_string()), cooling(200), failed("bad 5")])]);
        let cancel = AtomicBool::new(false);
        let events = run_plain(&backend, &cancel, items(&[1, 2, 3, 4, 5, 6]));
        assert_eq!(backend.batches().len(), 1);
        // Every Ok / Failed result of the batch is applied; only the first cooling item fails
        // and decides the stop; the later cooling text and the next batch stay untranslated.
        assert_eq!(
            events,
            ["ok 1 a", "progress 1/0/6", "fail 2 cooling", "progress 1/1/6", "ok 3 c", "progress 2/1/6", "fail 5 bad 5", "progress 2/2/6", "rate limited Deepl 2/2 300"]
        );
    }

    #[test]
    fn an_unavailable_service_fails_the_run_after_applying_its_batch() {
        let unavailable = |message: &str| Err(MtItemError { message: message.to_string(), kind: MtItemErrorKind::ServiceUnavailable });
        let backend = ScriptedBackend::new(4, vec![Ok(vec![Ok("a".to_string()), unavailable("not connected"), failed("bad 3"), unavailable("later")])]);
        let cancel = AtomicBool::new(false);
        let events = run_plain(&backend, &cancel, items(&[1, 2, 3, 4, 5]));
        assert_eq!(backend.batches().len(), 1, "no call after the stop");
        // Ok and Failed results are applied; the unavailable texts are not counted; the first
        // unavailable message is the run's error.
        assert_eq!(events, ["ok 1 a", "progress 1/0/5", "fail 3 bad 3", "progress 1/1/5", "run failed not connected"]);
    }

    #[test]
    fn wait_reports_round_up_to_whole_seconds() {
        let status = |remaining| MtWaitStatus { service: MtService::Google, remaining, reason: crate::mt_limits::call::MtWaitReason::Limiter };
        assert_eq!(
            MtRateLimitWait::from_status(status(Some(Duration::from_millis(2100)))),
            MtRateLimitWait { service: MtService::Google, remaining_secs: Some(3), reason: MtRateLimitWaitReason::Limiter }
        );
        let attention = MtWaitStatus { service: MtService::Deepl, remaining: None, reason: crate::mt_limits::call::MtWaitReason::BrowserAttention };
        assert_eq!(MtRateLimitWait::from_status(attention), MtRateLimitWait { service: MtService::Deepl, remaining_secs: None, reason: MtRateLimitWaitReason::BrowserAttention });
        assert_eq!(MtRateLimitWait::from_status(status(Some(Duration::from_secs(4)))).remaining_secs, Some(4));
        assert_eq!(MtRateLimitWait::from_status(status(None)).remaining_secs, None);
        assert_eq!([whole_minutes_ceil(0), whole_minutes_ceil(59), whole_minutes_ceil(60), whole_minutes_ceil(61)], [1, 1, 1, 2]);
    }

    #[test]
    fn detached_results_keep_only_the_messages() {
        let results = vec![Ok("a".to_string()), failed("bad"), Err(MtItemError { message: "cool".to_string(), kind: MtItemErrorKind::CoolingDown { retry_in: Duration::from_secs(9) } })];
        assert_eq!(item_results_to_messages(results), [Ok("a".to_string()), Err("bad".to_string()), Err("cool".to_string())]);
    }

    /// A controller whose active run is `run_id` (an already finished thread stands in for it).
    fn controller_with_active_run(run_id: u64) -> TranslationMtController {
        let mut controller = TranslationMtController::new();
        let thread = ms_thread::spawn(|| {});
        controller.active_run = Some(ActiveMtRun { run_id, cancel_requested: MtRunCancel::new(), thread });
        controller.busy = true;
        controller
    }

    fn send(controller: &TranslationMtController, event: WorkerEvent) {
        controller.evt_tx.send(event).unwrap_or_else(|err| panic!("the controller owns the receiver: {err}"));
    }

    #[test]
    fn controller_maps_limiter_events_of_the_active_run_only() {
        let mut controller = controller_with_active_run(4);
        let wait = MtRateLimitWait { service: MtService::Deepl, remaining_secs: Some(3), reason: MtRateLimitWaitReason::Limiter };
        send(&controller, WorkerEvent::RateLimitWait { run_id: 3, wait: Some(wait) });
        send(&controller, WorkerEvent::RateLimitWait { run_id: 4, wait: Some(wait) });
        send(&controller, WorkerEvent::RateLimitWait { run_id: 4, wait: None });
        send(&controller, WorkerEvent::RunRateLimited { run_id: 3, service: MtService::Google, translated: 9, errors: 9, retry_in_secs: 9 });
        let events = controller.poll_events();
        assert!(matches!(events.as_slice(), [MtControllerEvent::RateLimitWait { wait: Some(first) }, MtControllerEvent::RateLimitWait { wait: None }] if *first == wait), "{events:?}");
        assert!(controller.is_busy(), "a stale run's stop must not end the active run");

        send(&controller, WorkerEvent::RunRateLimited { run_id: 4, service: MtService::Google, translated: 2, errors: 1, retry_in_secs: 300 });
        let events = controller.poll_events();
        assert!(
            matches!(events.as_slice(), [MtControllerEvent::RunRateLimited { service: MtService::Google, translated: 2, errors: 1, retry_in_secs: 300 }]),
            "{events:?}"
        );
        assert!(!controller.is_busy());
        assert!(controller.active_run.is_none());
    }
}
