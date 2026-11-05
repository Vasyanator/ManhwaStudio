/*
File: crates/ms-onnx/src/lib.rs

Purpose:
Crate root of `ms-onnx` — ManhwaStudio's native ONNX Runtime inference
infrastructure (Phase 0). It wraps the `ort` bindings in load-dynamic mode: the
onnxruntime shared library is resolved at RUNTIME from a caller-supplied path and
is never linked or downloaded at build time.

Key types:
- ExecutionProvider     : the inference backend to request
  (CPU/DirectML/CoreML/CUDA/WebGPU/OpenVINO/TensorRT/XNNPACK)
- NativeDeviceSelection : accelerator selection (default / numeric index /
  OpenVINO device-type string) applied to the EP when a session is built
- OrtError              : typed error surface for load and inference failures
- OrtRuntime        : a loaded, dylib-backed handle on the process's ort environment
- MangaOcrEngine    : native MangaOCR encoder+decoder inference (see `manga_ocr`)
- BaberuOcrEngine   : native Baberu OCR vision + KV-cached decoder inference: vision on
  the selected EP, decoders on CPU (see `baberu_ocr`)
- PaddleOcrEngine   : native PaddleOCR detection+recognition (see `paddle_ocr`)

Key functions:
- OrtRuntime::load          : dlopen the onnxruntime library and create the process's ort environment
  (executes real onnxruntime code: version check + `CreateEnv`)
- OrtRuntime::build_session : build an inference session applying the committed execution provider
- OrtRuntime::build_session_on : the same, on another EP of the loaded build (Baberu vision under TensorRT -> CUDA)
- OrtRuntime::build_session_cpu_only : the same session options with no execution provider (CPU)

Notes:
Pure inference infrastructure: no egui/eframe, no application config, no paths,
and no download logic. The caller owns dylib resolution and provider selection.
Session threading has one owner, `SessionThreads::for_provider` (Android pins the
intra-op pools; desktop keeps onnxruntime's defaults).
The ort environment is process-global: ort allows ONE `Environment` per process,
ever (a dropped one cannot be replaced). This crate owns it in the private
`PROCESS_ENVIRONMENT` slot, created by the first successful `OrtRuntime::load` and
never dropped; every `OrtRuntime` carries a clone, and every session is built on it.
*/

#![warn(clippy::all)]
#![warn(clippy::pedantic)]
// The crate is intentionally named after the domain concept it exports.
#![allow(clippy::module_name_repetitions)]
// `doc_markdown` systematically false-positives on the domain acronyms this crate's
// docs must name literally (MangaOCR, WordPiece, NCHW, ViTImageProcessor, ONNX
// export names, NumPy, EOS); backticking every occurrence would harm readability
// without adding meaning. Suppressed crate-wide as a not-applicable style lint.
#![allow(clippy::doc_markdown)]

pub mod baberu_ocr;
pub mod manga_ocr;
pub mod paddle_ocr;

pub use baberu_ocr::{BaberuOcrEngine, BaberuVisionPlacement};
pub use manga_ocr::MangaOcrEngine;
pub use paddle_ocr::{
    PaddleDetection, PaddleDetector, PaddleLine, PaddleOcrEngine, PaddleRecognizer,
    paddle_recognize,
};

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use ms_log::trace::cat;
use ort::environment::Environment;
use ort::ep::ExecutionProviderDispatch;
use ort::session::Session;
use ort::session::builder::GraphOptimizationLevel;

/// Inference backend requested from ONNX Runtime.
///
/// The stable [`ExecutionProvider::id`] string is used by higher layers to scope
/// per-provider configuration; the ids must stay stable across releases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionProvider {
    /// Portable CPU backend; available on every platform.
    Cpu,
    /// `DirectML` (`Direct3D` 12) GPU backend; Windows only.
    DirectMl,
    /// Core ML backend; macOS only.
    CoreMl,
    /// NVIDIA CUDA GPU backend; Linux and Windows.
    Cuda,
    /// WebGPU GPU backend via Dawn (D3D12 on Windows, Vulkan on Linux, Metal on
    /// macOS); a distinct cross-vendor GPU backend registered through ort's
    /// standard append path.
    WebGpu,
    /// Intel OpenVINO backend (x86_64 Windows/Linux). Targets Intel CPUs, iGPUs,
    /// dGPUs, and NPUs and needs an Intel device plus the OpenVINO runtime
    /// available to onnxruntime (self-contained in the Linux OpenVINO wheel; a
    /// system OpenVINO SDK on Windows). Its device is selected by a device-TYPE
    /// string (`"CPU"`/`"GPU"`/`"GPU.0"`/`"NPU"`/`"HETERO:..."`), not a numeric
    /// index — see [`NativeDeviceSelection::OpenVinoDeviceType`].
    OpenVino,
    /// NVIDIA TensorRT backend (Windows/Linux). Bundled in the CUDA ("gpu") build
    /// and needs the same NVIDIA/CUDA stack as [`ExecutionProvider::Cuda`].
    /// onnxruntime falls back per-node to CPU for TensorRT-unsupported ops. Its
    /// adapter is selected by a numeric device id
    /// ([`NativeDeviceSelection::Index`]).
    TensorRt,
    /// XNNPACK, the ARM/x86 CPU kernel library, as an onnxruntime EP (Android aarch64,
    /// where the bundled `onnxruntime-android` build carries it). It runs on the CPU with
    /// its own thread pool; nodes it does not support fall back to the CPU EP per node.
    /// No device selection.
    Xnnpack,
}

impl ExecutionProvider {
    /// Stable, lowercase identifier for this provider.
    ///
    /// Used as a scoping key for per-provider configuration; the returned values
    /// (`"cpu"`, `"directml"`, `"coreml"`, `"cuda"`, `"webgpu"`, `"openvino"`,
    /// `"tensorrt"`, `"xnnpack"`) are part of the crate's contract and must not change.
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            ExecutionProvider::Cpu => "cpu",
            ExecutionProvider::DirectMl => "directml",
            ExecutionProvider::CoreMl => "coreml",
            ExecutionProvider::Cuda => "cuda",
            ExecutionProvider::WebGpu => "webgpu",
            ExecutionProvider::OpenVino => "openvino",
            ExecutionProvider::TensorRt => "tensorrt",
            ExecutionProvider::Xnnpack => "xnnpack",
        }
    }

    /// Whether this provider can run on the platform this binary was built for.
    ///
    /// `DirectML` is Windows-only, Core ML is macOS-only, and CUDA is Windows/Linux
    /// only (no NVIDIA stack on macOS or Android); the CPU provider is always
    /// available. WebGPU runs on all three desktop targets via Dawn
    /// (D3D12/Vulkan/Metal), so it is available on Windows, Linux, and macOS. Higher
    /// layers use this to query provider availability without duplicating the
    /// `cfg(target_os)` logic (e.g. to decide which providers to offer). The result
    /// reflects the target this binary was compiled for, evaluated at compile time.
    ///
    /// Note: rc.12's own `ort::ep::WebGPU::supported_by_platform` returns `false`
    /// on macOS (it only counts Windows/Linux/wasm), but that predicate merely
    /// governs ort's internal log verbosity — EP registration still goes through
    /// the standard append path and works on macOS given a WebGPU-capable dylib.
    /// This crate therefore reports macOS as available rather than mirroring ort's
    /// log-only predicate.
    ///
    /// OpenVINO is limited to x86_64 Windows/Linux (mirroring ort's own
    /// `OpenVINO::supported_by_platform`) and additionally requires an Intel device
    /// plus the OpenVINO runtime reachable by onnxruntime (self-contained in the
    /// Linux OpenVINO wheel; a system OpenVINO SDK on Windows) — availability here
    /// only reflects the build target, not the presence of Intel hardware/runtime.
    /// TensorRT mirrors CUDA (Windows/Linux, not macOS): it is bundled in the CUDA
    /// ("gpu") build and needs the NVIDIA/CUDA stack; this predicate does not probe
    /// for a working NVIDIA driver.
    ///
    /// XNNPACK is offered only on aarch64 Android: the only onnxruntime build here that
    /// carries it is the `onnxruntime-android` library the APK bundles (the desktop
    /// release archives are built without it).
    #[must_use]
    pub fn is_available_on_current_platform(self) -> bool {
        match self {
            ExecutionProvider::Cpu => true,
            ExecutionProvider::DirectMl => cfg!(target_os = "windows"),
            ExecutionProvider::CoreMl => cfg!(target_os = "macos"),
            ExecutionProvider::Cuda => cfg!(any(target_os = "windows", target_os = "linux")),
            ExecutionProvider::WebGpu => {
                cfg!(any(target_os = "windows", target_os = "linux", target_os = "macos"))
            }
            ExecutionProvider::OpenVino => {
                cfg!(all(target_arch = "x86_64", any(target_os = "windows", target_os = "linux")))
            }
            ExecutionProvider::TensorRt => {
                cfg!(any(target_os = "windows", target_os = "linux"))
            }
            ExecutionProvider::Xnnpack => cfg!(all(target_os = "android", target_arch = "aarch64")),
        }
    }
}

/// The thread policy of one session: the session's intra-op pool and, for XNNPACK, the
/// EP's own pool. Produced only by [`SessionThreads::for_provider`], the one owner of
/// session threading; `None` fields keep onnxruntime's defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SessionThreads {
    /// Session intra-op thread count (`SetIntraOpNumThreads`); `None` = onnxruntime's
    /// default (one thread per core).
    intra_op_threads: Option<usize>,
    /// Whether intra-op threads may spin before blocking; `None` = onnxruntime's default
    /// (spinning on).
    intra_op_spinning: Option<bool>,
    /// XNNPACK's own pool size (`intra_op_num_threads` EP option); only read by the
    /// XNNPACK dispatch.
    xnnpack_threads: Option<NonZeroUsize>,
}

/// Android: worker threads for the CPU-class sessions. The tablet SoCs pair a few fast
/// cores with slow efficiency cores; onnxruntime's default pool (one thread per core)
/// puts work on the slow cores and the whole op waits for them. 4 is an initial value that
/// still needs the device benchmark (dev-docs/ANDROID_ONNX.md, device checklist).
const ANDROID_CPU_THREADS: NonZeroUsize = NonZeroUsize::MIN.saturating_add(3);

impl SessionThreads {
    /// The thread policy for a session on `provider` (`Cpu` for the CPU-only builder).
    ///
    /// Desktop: onnxruntime's defaults for every provider. Android: a CPU session gets
    /// [`ANDROID_CPU_THREADS`] intra-op threads; an XNNPACK session gets ONE intra-op
    /// thread without spinning plus an XNNPACK pool of [`ANDROID_CPU_THREADS`] — the
    /// layout onnxruntime documents for XNNPACK, so the two pools do not contend for the
    /// same cores. Pure.
    const fn for_provider(provider: ExecutionProvider) -> Self {
        const DEFAULTS: SessionThreads = SessionThreads { intra_op_threads: None, intra_op_spinning: None, xnnpack_threads: None };
        if !cfg!(target_os = "android") {
            return DEFAULTS;
        }
        match provider {
            ExecutionProvider::Xnnpack => SessionThreads { intra_op_threads: Some(1), intra_op_spinning: Some(false), xnnpack_threads: Some(ANDROID_CPU_THREADS) },
            ExecutionProvider::Cpu => SessionThreads { intra_op_threads: Some(ANDROID_CPU_THREADS.get()), intra_op_spinning: None, xnnpack_threads: None },
            // No accelerator EP runs on Android today (`is_available_on_current_platform`);
            // should one arrive, its threading is decided here, not defaulted silently.
            ExecutionProvider::DirectMl
            | ExecutionProvider::CoreMl
            | ExecutionProvider::Cuda
            | ExecutionProvider::WebGpu
            | ExecutionProvider::OpenVino
            | ExecutionProvider::TensorRt => DEFAULTS,
        }
    }
}

/// Accelerator selection applied to the execution provider when a session is built.
///
/// Different EPs identify a device differently, so this enum carries the shapes the
/// crate supports rather than a single `i32`:
/// - [`NativeDeviceSelection::Default`] — no explicit device; the EP picks its own
///   default (adapter 0 for index-based EPs, OpenVINO's own default device).
/// - [`NativeDeviceSelection::Index`] — a numeric adapter index, used by
///   DirectML/CUDA/TensorRT/WebGPU via `with_device_id(i32)`.
/// - [`NativeDeviceSelection::OpenVinoDeviceType`] — an OpenVINO device-TYPE string
///   (`"CPU"`/`"GPU"`/`"GPU.0"`/`"NPU"`/`"HETERO:..."`), used only by OpenVINO via
///   `with_device_type(&str)`.
///
/// Each `build_session` arm applies only the variant meaningful for its provider and
/// ignores the others (e.g. CUDA ignores `OpenVinoDeviceType`; OpenVINO ignores
/// `Index`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum NativeDeviceSelection {
    /// The execution provider's own default device (no explicit selection).
    #[default]
    Default,
    /// A numeric accelerator adapter index (DirectML/CUDA/TensorRT/WebGPU).
    Index(i32),
    /// An OpenVINO device-TYPE string (e.g. `"GPU.0"`, `"NPU"`, `"HETERO:GPU,CPU"`).
    OpenVinoDeviceType(String),
}

impl NativeDeviceSelection {
    /// The numeric adapter index if this selection is [`NativeDeviceSelection::Index`],
    /// otherwise `None`.
    ///
    /// Convenience for index-based providers (DirectML/CUDA/TensorRT/WebGPU); it
    /// intentionally maps both [`NativeDeviceSelection::Default`] and
    /// [`NativeDeviceSelection::OpenVinoDeviceType`] to `None` (no numeric adapter).
    #[must_use]
    pub fn index(&self) -> Option<i32> {
        match self {
            NativeDeviceSelection::Index(id) => Some(*id),
            NativeDeviceSelection::Default | NativeDeviceSelection::OpenVinoDeviceType(_) => None,
        }
    }
}

/// Errors from loading or warming up ONNX Runtime.
#[derive(Debug, thiserror::Error)]
pub enum OrtError {
    /// The onnxruntime shared library does not exist at the given path.
    #[error("Библиотека ONNX Runtime не найдена по пути: {0}")]
    LibraryNotFound(PathBuf),

    /// Loading the shared library (dlopen, missing `OrtGetApiBase`, a library older
    /// than the `api-*` floor) or creating the process's ort environment failed.
    /// Wraps the underlying `ort` error text.
    #[error("Не удалось загрузить ONNX Runtime: {0}")]
    LoadFailed(String),

    /// The requested execution provider is not available on this platform.
    #[error("Провайдер выполнения ONNX Runtime «{0}» недоступен на этой платформе")]
    UnsupportedProvider(&'static str),

    /// Building an inference session from a model file failed (missing file,
    /// unreadable model, or ort/session-builder error). `reason` carries the
    /// underlying ort error text for diagnostics.
    #[error("Не удалось создать сессию ONNX Runtime для модели «{path}»: {reason}")]
    SessionBuild {
        /// Path of the model file the session build was attempted from.
        path: PathBuf,
        /// Underlying ort error text.
        reason: String,
    },

    /// Running a model (encoder or decoder) failed. `stage` names which model
    /// call failed; `reason` carries the underlying ort error text.
    #[error("Ошибка инференса ONNX Runtime на этапе «{stage}»: {reason}")]
    Inference {
        /// Inference stage that failed (`"encoder"` / `"decoder"`).
        stage: &'static str,
        /// Underlying ort error text.
        reason: String,
    },

    /// A model input/output had an unexpected shape, dtype, or was missing.
    /// `detail` describes the mismatch for diagnosis.
    #[error("Непредвиденная форма тензора ONNX Runtime ({detail})")]
    TensorShape {
        /// Human-readable description of the shape/dtype mismatch.
        detail: String,
    },

    /// Loading or parsing the tokenizer vocabulary (`vocab.txt`) failed.
    #[error("Не удалось загрузить словарь MangaOCR «{path}»: {detail}")]
    VocabLoad {
        /// Path of the `vocab.txt` file that could not be loaded.
        path: PathBuf,
        /// Reason the vocabulary could not be loaded/parsed.
        detail: String,
    },

    /// The input image could not be prepared for inference (e.g. empty image).
    #[error("Не удалось подготовить изображение для MangaOCR: {detail}")]
    ImagePreprocess {
        /// Reason preprocessing failed.
        detail: String,
    },

    /// Loading or parsing the PaddleOCR character dictionary (`dict.txt`) failed.
    #[error("Не удалось загрузить словарь PaddleOCR «{path}»: {detail}")]
    PaddleDictLoad {
        /// Path of the `dict.txt` file that could not be loaded.
        path: PathBuf,
        /// Reason the dictionary could not be loaded/parsed.
        detail: String,
    },

    /// Loading or parsing the Baberu OCR character vocabulary (`tokenizer/vocab.json`)
    /// failed: unreadable file, malformed JSON, or an entry that is not one character.
    #[error("Не удалось загрузить словарь Baberu OCR «{path}»: {detail}")]
    BaberuVocabLoad {
        /// Path of the `vocab.json` file that could not be loaded.
        path: PathBuf,
        /// Reason the vocabulary could not be loaded/parsed.
        detail: String,
    },

    /// The input image could not be prepared for Baberu OCR (empty image or a size
    /// whose buffer length overflows).
    #[error("Не удалось подготовить изображение для Baberu OCR: {detail}")]
    BaberuPreprocess {
        /// Reason preprocessing failed.
        detail: String,
    },

    /// The Baberu OCR greedy decoder met unusable logits (empty, NaN, a width that
    /// changes between steps, or a token id outside the logits row).
    #[error("Ошибка декодирования Baberu OCR: {detail}")]
    BaberuDecode {
        /// Description of the invalid decoder state.
        detail: String,
    },
}

/// The process's one ort environment and the onnxruntime library it was created over.
#[derive(Debug)]
struct ProcessEnvironment {
    /// The environment every session of the process is built on (an `Arc` handle).
    environment: Environment,
    /// Path the onnxruntime library was dlopened from (the first successful load's).
    dylib_path: PathBuf,
}

/// The one owner of the process's ort environment.
///
/// ort allows a single `Environment` per process, ever: once one was built, a later
/// `EnvironmentBuilder::build` fails even after the first was dropped, and the dlopened
/// library is likewise fixed for the process. So the first successful
/// [`OrtRuntime::load`] stores the environment here and it is never taken out or
/// dropped; later loads reuse it. The mutex is held across the first dlopen +
/// `CreateEnv` so that concurrent first loads create exactly one environment; it is
/// taken only by `load` (worker threads), never per session or per inference.
static PROCESS_ENVIRONMENT: Mutex<Option<ProcessEnvironment>> = Mutex::new(None);

/// Returns the process's ort environment, creating it over `dylib_path` on first use.
///
/// First call: dlopens `dylib_path` (`ort::init_from`: ABI and `api-*` version check),
/// then builds the environment (onnxruntime `CreateEnv`) and stores it in
/// [`PROCESS_ENVIRONMENT`]. Later calls return the stored environment; a different
/// `dylib_path` does not replace the library already loaded (logged), which is why a
/// different onnxruntime build needs an app restart. A failed first call stores
/// nothing, so a later call retries.
///
/// # Errors
/// [`OrtError::LoadFailed`] if the library cannot be loaded, is too old, or the
/// environment cannot be created.
fn process_environment(dylib_path: &Path) -> Result<Environment, OrtError> {
    // A poisoned lock is recovered: the slot is written by ONE assignment after a fully
    // successful build, so a panic while it was held cannot leave a half-written value.
    let mut slot = PROCESS_ENVIRONMENT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(existing) = slot.as_ref() {
        if existing.dylib_path != dylib_path {
            ms_log::trace_log!(
                cat::STARTUP,
                "ms-onnx load: ort environment already created over {}; ignoring {}",
                existing.dylib_path.display(),
                dylib_path.display()
            );
        }
        return Ok(existing.environment.clone());
    }

    // load-dynamic: dlopen the onnxruntime library from `dylib_path` and verify its
    // `OrtGetApiBase`/version (any ABI/version mismatch fails here), then create the
    // environment, which runs real onnxruntime code (`CreateEnv`) — where a
    // CPU-feature-dispatch SIGILL on an unsupported CPU would surface. The caller's
    // crash guard brackets this whole call.
    let environment = ort::init_from(dylib_path)
        .map_err(|e| OrtError::LoadFailed(e.to_string()))?
        .with_name("manhwastudio")
        .build()
        .map_err(|e| OrtError::LoadFailed(e.to_string()))?;
    *slot = Some(ProcessEnvironment {
        environment: environment.clone(),
        dylib_path: dylib_path.to_path_buf(),
    });
    Ok(environment)
}

/// A loaded, dylib-backed handle on the process's ONNX Runtime environment.
///
/// Construct with [`OrtRuntime::load`]; holding one proves the library was loaded and
/// the environment created. The environment itself is process-global (see
/// `PROCESS_ENVIRONMENT`); this handle records the provider and device its sessions use.
#[derive(Debug)]
pub struct OrtRuntime {
    /// The process's ort environment (shared `Arc` handle); every session is built on it.
    environment: Environment,
    /// Execution provider this runtime was loaded for; applied to sessions later.
    provider: ExecutionProvider,
    /// Accelerator selection applied to the EP when it is registered.
    ///
    /// Meaningful only for the index-based EPs (DirectML/CUDA/TensorRT/WebGPU, which
    /// read [`NativeDeviceSelection::Index`]) and OpenVINO (which reads
    /// [`NativeDeviceSelection::OpenVinoDeviceType`]); ignored by CPU/CoreML/XNNPACK.
    /// [`NativeDeviceSelection::Default`] requests each provider's default device.
    device: NativeDeviceSelection,
}

impl OrtRuntime {
    /// Loads onnxruntime from `dylib_path` and creates the process's ort environment.
    ///
    /// `dylib_path` must point to the onnxruntime shared library (`libonnxruntime.so`
    /// / `onnxruntime.dll` / `libonnxruntime.dylib`). The first successful call in the
    /// process dlopens it, verifies its ABI/version and creates the ort environment
    /// (real onnxruntime code); later calls reuse that environment, and a different
    /// `dylib_path` does not replace the library already loaded. This never panics on
    /// a missing or invalid library: every failure is mapped to an [`OrtError`].
    ///
    /// `device` selects the accelerator applied to the execution provider when the
    /// session is built (see [`OrtRuntime::build_session`]). It is honored only by
    /// the index-based EPs (DirectML/CUDA/TensorRT/WebGPU, via
    /// [`NativeDeviceSelection::Index`]) and OpenVINO (via
    /// [`NativeDeviceSelection::OpenVinoDeviceType`]); it is ignored by CPU/CoreML/XNNPACK.
    /// [`NativeDeviceSelection::Default`] selects each provider's default device. The
    /// value is stored on the returned runtime and does not affect dylib loading here.
    ///
    /// # Errors
    /// - [`OrtError::UnsupportedProvider`] if `provider` cannot run on this platform.
    /// - [`OrtError::LibraryNotFound`] if `dylib_path` does not exist.
    /// - [`OrtError::LoadFailed`] if the library cannot be loaded, its ABI/version
    ///   is incompatible, or the environment cannot be created.
    pub fn load(
        dylib_path: &Path,
        provider: ExecutionProvider,
        device: NativeDeviceSelection,
    ) -> Result<Self, OrtError> {
        ms_log::trace_log!(
            cat::STARTUP,
            "ms-onnx load start provider={} path={}",
            provider.id(),
            dylib_path.display()
        );

        // Reject providers that cannot run on this platform before touching ort,
        // so callers get a precise error instead of a later session failure.
        if !provider.is_available_on_current_platform() {
            return Err(OrtError::UnsupportedProvider(provider.id()));
        }

        // Distinguish "missing file" from "load failed" up front. `ort::init_from`
        // would otherwise surface a generic dlopen error, and for a relative path
        // it also probes the executable directory; we require the caller-supplied
        // path to exist as given.
        if !dylib_path.exists() {
            return Err(OrtError::LibraryNotFound(dylib_path.to_path_buf()));
        }

        let environment = process_environment(dylib_path)?;

        ms_log::trace_log!(cat::STARTUP, "ms-onnx load done provider={}", provider.id());
        Ok(OrtRuntime {
            environment,
            provider,
            device,
        })
    }

    /// Execution provider this runtime was loaded for.
    #[must_use]
    pub fn provider(&self) -> ExecutionProvider {
        self.provider
    }

    /// Accelerator selection this runtime applies when building sessions.
    ///
    /// [`NativeDeviceSelection::Default`] means each provider's default device; the
    /// value is ignored for the CPU and CoreML providers.
    #[must_use]
    pub fn device(&self) -> &NativeDeviceSelection {
        &self.device
    }

    /// Convenience: the numeric adapter index for index-based providers, or `None`.
    ///
    /// Equivalent to `self.device().index()`; returns `None` for
    /// [`NativeDeviceSelection::Default`] and [`NativeDeviceSelection::OpenVinoDeviceType`].
    #[must_use]
    pub fn device_id(&self) -> Option<i32> {
        self.device.index()
    }

    /// Builds an inference session from `model_path` for this runtime's provider.
    ///
    /// The session is created with all graph optimizations enabled
    /// (`GraphOptimizationLevel::All`), matching the Python reference's
    /// `ORT_ENABLE_ALL`. The execution provider recorded at [`OrtRuntime::load`] is
    /// then applied:
    /// - [`ExecutionProvider::Cpu`] registers NO execution provider, so ONNX
    ///   Runtime uses its built-in CPU backend (byte-identical to the historical
    ///   MangaOCR session builder).
    /// - [`ExecutionProvider::DirectMl`] / [`ExecutionProvider::CoreMl`] /
    ///   [`ExecutionProvider::Cuda`] / [`ExecutionProvider::WebGpu`] /
    ///   [`ExecutionProvider::OpenVino`] / [`ExecutionProvider::TensorRt`] /
    ///   [`ExecutionProvider::Xnnpack`] register
    ///   the matching EP with `error_on_failure()`, so a broken GPU/accelerator
    ///   setup surfaces as an [`OrtError::SessionBuild`] instead of silently falling
    ///   back to CPU. (TensorRT is registered alone; onnxruntime still falls back
    ///   per-node to CPU for ops TensorRT cannot run — that is not an EP failure.)
    ///
    /// The runtime's [`OrtRuntime::device`] selects the accelerator:
    /// - DirectML/CUDA/TensorRT/WebGPU read [`NativeDeviceSelection::Index`]: when
    ///   present, the `i32` adapter index is passed via `with_device_id(id)`;
    ///   otherwise the EP is registered with `default()` (adapter 0 / the provider's
    ///   default device-selection path).
    /// - OpenVINO reads [`NativeDeviceSelection::OpenVinoDeviceType`]: when present,
    ///   the device-TYPE string is passed via `with_device_type(s)`; otherwise
    ///   OpenVINO chooses its own default device.
    /// - CoreML, XNNPACK and CPU ignore the device selection entirely.
    ///
    /// Session threading follows `SessionThreads::for_provider` (Android only; desktop
    /// keeps onnxruntime's defaults).
    ///
    /// WebGPU additionally pins the Dawn backend to the platform's native GPU API
    /// (D3D12 on Windows, Vulkan on Linux); on macOS no backend is set and Dawn
    /// defaults to Metal (ort exposes no `Metal` `DawnBackendType` variant).
    ///
    /// Each EP wrapper (`ort::ep::*`) is compiled only behind its ort cargo feature,
    /// all enabled in this crate's manifest. The provider was already gated to the
    /// current platform by [`OrtRuntime::load`], so no re-check is done here.
    ///
    /// # Errors
    /// [`OrtError::SessionBuild`] if the builder cannot be created, the execution
    /// provider registration fails, or the model file is missing/unreadable.
    pub fn build_session(&self, model_path: &Path) -> Result<Session, OrtError> {
        build_session_with(&self.environment, model_path, self.provider, execution_provider_dispatch(self.provider, &self.device))
    }

    /// Builds a session on `provider` instead of the committed one, with the same options,
    /// `error_on_failure()` registration and this runtime's [`OrtRuntime::device`] as
    /// [`OrtRuntime::build_session`]. For a graph that must not use the committed EP but
    /// can use another EP of the same build: Baberu runs its vision graph on CUDA when
    /// the committed EP is TensorRT (no TensorRT engine cache is configured). The caller
    /// must pick an EP the loaded onnxruntime build carries; registration fails otherwise.
    ///
    /// # Errors
    /// - [`OrtError::UnsupportedProvider`] if `provider` cannot run on this platform.
    /// - [`OrtError::SessionBuild`] as for [`OrtRuntime::build_session`].
    pub fn build_session_on(&self, provider: ExecutionProvider, model_path: &Path) -> Result<Session, OrtError> {
        if !provider.is_available_on_current_platform() {
            return Err(OrtError::UnsupportedProvider(provider.id()));
        }
        build_session_with(&self.environment, model_path, provider, execution_provider_dispatch(provider, &self.device))
    }

    /// Builds an inference session from `model_path` on ONNX Runtime's built-in CPU
    /// backend, whatever execution provider this runtime was loaded for.
    ///
    /// Same session options as [`OrtRuntime::build_session`]
    /// (`GraphOptimizationLevel::All`), but no execution provider is registered and the
    /// runtime's [`OrtRuntime::device`] is ignored. For graphs that are CPU-oriented on
    /// every accelerator build: Baberu's int8 decoders (`DynamicQuantizeLinear` +
    /// `MatMulInteger`, plus the KV-cache ops) fall back node by node to the CPU on GPU
    /// EPs and run 2-4x slower per token there than on a plain CPU session (benchmark
    /// 2026-10-06), and the CPU fallback of a Baberu vision session whose provider build
    /// failed.
    ///
    /// # Errors
    /// [`OrtError::SessionBuild`] if the builder cannot be created or the model file is
    /// missing/unreadable.
    pub fn build_session_cpu_only(&self, model_path: &Path) -> Result<Session, OrtError> {
        build_session_with(&self.environment, model_path, ExecutionProvider::Cpu, None)
    }
}

/// Builds the ort execution-provider dispatch for `provider` (an [`OrtRuntime`]'s
/// committed one, or the one [`OrtRuntime::build_session_on`] asks for) with `device`.
///
/// Returns `None` for [`ExecutionProvider::Cpu`] (no EP is registered, so ONNX
/// Runtime uses its built-in CPU backend). For every other provider it returns
/// the matching `ort::ep::*` dispatch with `error_on_failure()` set and `device`
/// applied per the provider's device model (numeric `Index` for
/// DirectML/CUDA/TensorRT/WebGPU, device-TYPE string for OpenVINO). See
/// [`OrtRuntime::build_session`] for the full contract. Pure: it only fills option
/// maps, no onnxruntime call happens before registration. The match is exhaustive:
/// a new provider variant must force a decision here.
fn execution_provider_dispatch(provider: ExecutionProvider, device: &NativeDeviceSelection) -> Option<ExecutionProviderDispatch> {
    match provider {
        ExecutionProvider::Cpu => None,
        ExecutionProvider::DirectMl => {
            // `with_device_id` selects a specific adapter via the `_DML` append
            // path; `default()` alone keeps the `_DML2` device-filter path, so
            // only set the id when the caller requested a concrete adapter.
            Some(match device.index() {
                Some(id) => ort::ep::DirectML::default().with_device_id(id).build().error_on_failure(),
                None => ort::ep::DirectML::default().build().error_on_failure(),
            })
        }
        ExecutionProvider::CoreMl => Some(ort::ep::CoreML::default().build().error_on_failure()),
        ExecutionProvider::Cuda => {
            // CUDA takes the adapter as its `device_id` provider option; leave it
            // unset (`default()`) to fall back to onnxruntime's default device 0.
            Some(match device.index() {
                Some(id) => ort::ep::CUDA::default().with_device_id(id).build().error_on_failure(),
                None => ort::ep::CUDA::default().build().error_on_failure(),
            })
        }
        ExecutionProvider::TensorRt => {
            // TensorRT takes the adapter as its `device_id` provider option; leave
            // it unset (`default()`) to fall back to onnxruntime's default device.
            // Registered alone: onnxruntime falls back per-node to CPU for ops
            // TensorRT does not support (that is not an EP-registration failure).
            Some(match device.index() {
                Some(id) => ort::ep::TensorRT::default().with_device_id(id).build().error_on_failure(),
                None => ort::ep::TensorRT::default().build().error_on_failure(),
            })
        }
        ExecutionProvider::OpenVino => {
            // OpenVINO selects its device by a device-TYPE string, not a numeric
            // index; apply it only when the caller provided one, otherwise leave
            // OpenVINO to choose its own default device.
            Some(match device {
                NativeDeviceSelection::OpenVinoDeviceType(device_type) => {
                    ort::ep::OpenVINO::default().with_device_type(device_type).build().error_on_failure()
                }
                NativeDeviceSelection::Default | NativeDeviceSelection::Index(_) => {
                    ort::ep::OpenVINO::default().build().error_on_failure()
                }
            })
        }
        ExecutionProvider::WebGpu => {
            // ort passes these as bare WebGPU option names (`deviceId`,
            // `dawnBackendType`); onnxruntime prefixes them with
            // `ep.webgpuexecutionprovider.` itself. (ort before rc.14 passed the
            // already-prefixed names, which onnxruntime then prefixed again, so both
            // options were silently ignored.)
            let mut ep = ort::ep::WebGPU::default();
            // WebGPU takes the adapter as its `deviceId` provider option; leave
            // it unset (`default()`) to fall back to the default adapter.
            if let Some(id) = device.index() {
                ep = ep.with_device_id(id);
            }
            // Pin the Dawn backend to the platform's native GPU API. On macOS no
            // backend is set: `DawnBackendType` has only `Vulkan`/`D3D12` (no
            // `Metal`), and Dawn defaults to Metal there.
            #[cfg(target_os = "windows")]
            {
                ep = ep.with_dawn_backend_type(ort::ep::webgpu::DawnBackendType::D3D12);
            }
            #[cfg(target_os = "linux")]
            {
                ep = ep.with_dawn_backend_type(ort::ep::webgpu::DawnBackendType::Vulkan);
            }
            Some(ep.build().error_on_failure())
        }
        ExecutionProvider::Xnnpack => {
            // XNNPACK has no device; its pool size comes from the one thread-policy
            // owner, which also shrinks the session's own intra-op pool to match.
            let mut ep = ort::ep::XNNPACK::default();
            if let Some(threads) = SessionThreads::for_provider(provider).xnnpack_threads {
                ep = ep.with_intra_op_num_threads(threads);
            }
            Some(ep.build().error_on_failure())
        }
    }
}

/// The one session builder behind [`OrtRuntime::build_session`],
/// [`OrtRuntime::build_session_on`] and [`OrtRuntime::build_session_cpu_only`]: all graph
/// optimizations, the thread policy of `provider` ([`SessionThreads::for_provider`]), then
/// `ep` when given (`None` = ONNX Runtime's built-in CPU backend), then the model file.
/// `provider` is the EP `ep` was built for (`Cpu` when `ep` is `None`); `environment` is
/// the process's ort environment the session is created in.
///
/// # Errors
/// [`OrtError::SessionBuild`] if the builder cannot be created, a thread option or the
/// execution provider registration fails, or the model file is missing/unreadable.
fn build_session_with(
    environment: &Environment,
    model_path: &Path,
    provider: ExecutionProvider,
    ep: Option<ExecutionProviderDispatch>,
) -> Result<Session, OrtError> {
    // The ort builder methods return DISTINCT error generics (`ort::Error<T>`), so each
    // fallible step maps its own error inline (Display -> String) rather than sharing one
    // closure — a single closure would fix `T` and not typecheck.
    let builder = Session::builder(environment).map_err(|e| OrtError::SessionBuild {
        path: model_path.to_path_buf(),
        reason: e.to_string(),
    })?;
    let mut builder =
        builder.with_optimization_level(GraphOptimizationLevel::All).map_err(|e| {
            OrtError::SessionBuild {
                path: model_path.to_path_buf(),
                reason: e.to_string(),
            }
        })?;

    // Thread policy (desktop: nothing set, so its sessions keep onnxruntime's defaults
    // byte-for-byte; see `SessionThreads::for_provider`).
    let threads = SessionThreads::for_provider(provider);
    if let Some(count) = threads.intra_op_threads {
        builder = builder.with_intra_threads(count).map_err(|e| OrtError::SessionBuild {
            path: model_path.to_path_buf(),
            reason: e.to_string(),
        })?;
    }
    if let Some(spinning) = threads.intra_op_spinning {
        builder = builder.with_intra_op_spinning(spinning).map_err(|e| OrtError::SessionBuild {
            path: model_path.to_path_buf(),
            reason: e.to_string(),
        })?;
    }

    // Register the provider (if any) and commit the session. `None` registers nothing,
    // keeping the historical CPU-only builder byte-identical.
    if let Some(ep) = ep {
        builder = builder.with_execution_providers([ep]).map_err(|e| OrtError::SessionBuild {
            path: model_path.to_path_buf(),
            reason: e.to_string(),
        })?;
    }

    builder.commit_from_file(model_path).map_err(|e| OrtError::SessionBuild {
        path: model_path.to_path_buf(),
        reason: e.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_missing_dylib_returns_typed_error_without_panic() {
        // A path that cannot exist on either check target. `load` must map this to
        // a typed error and never panic, and must not require a real onnxruntime.
        let missing = Path::new("/nonexistent/ms-onnx/does-not-exist/libonnxruntime.so");
        let result =
            OrtRuntime::load(missing, ExecutionProvider::Cpu, NativeDeviceSelection::Default);
        assert!(matches!(result, Err(OrtError::LibraryNotFound(_))));
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn load_rejects_coreml_off_macos() {
        // Provider gating happens before any dylib access, so no onnxruntime binary
        // is needed. Both check targets (linux-gnu, windows-gnu) are non-macOS.
        let any = Path::new("libonnxruntime.so");
        assert!(matches!(
            OrtRuntime::load(any, ExecutionProvider::CoreMl, NativeDeviceSelection::Default),
            Err(OrtError::UnsupportedProvider("coreml"))
        ));
    }

    #[test]
    fn dispatch_registers_the_matching_ort_ep_for_every_provider() {
        // Pure: building a dispatch only fills option maps, so no onnxruntime library
        // is needed. CPU registers nothing; every other provider maps to exactly its
        // own ort EP, whatever device selection is stored.
        let devices = [
            NativeDeviceSelection::Default,
            NativeDeviceSelection::Index(1),
            NativeDeviceSelection::OpenVinoDeviceType("GPU.0".to_string()),
        ];
        let expected: [(ExecutionProvider, Option<&str>); 8] = [
            (ExecutionProvider::Cpu, None),
            (ExecutionProvider::DirectMl, Some("DmlExecutionProvider")),
            (ExecutionProvider::CoreMl, Some("CoreMLExecutionProvider")),
            (ExecutionProvider::Cuda, Some("CUDAExecutionProvider")),
            (ExecutionProvider::WebGpu, Some("WebGpuExecutionProvider")),
            (ExecutionProvider::OpenVino, Some("OpenVINOExecutionProvider")),
            (ExecutionProvider::TensorRt, Some("TensorrtExecutionProvider")),
            (ExecutionProvider::Xnnpack, Some("XnnpackExecutionProvider")),
        ];
        for device in &devices {
            for (provider, name) in expected {
                let dispatch = execution_provider_dispatch(provider, device);
                assert_eq!(dispatch.as_ref().map(ExecutionProviderDispatch::name), name, "{provider:?} {device:?}");
            }
        }
    }

    #[test]
    fn provider_ids_are_stable() {
        assert_eq!(ExecutionProvider::Cpu.id(), "cpu");
        assert_eq!(ExecutionProvider::DirectMl.id(), "directml");
        assert_eq!(ExecutionProvider::CoreMl.id(), "coreml");
        assert_eq!(ExecutionProvider::Cuda.id(), "cuda");
        assert_eq!(ExecutionProvider::WebGpu.id(), "webgpu");
        assert_eq!(ExecutionProvider::OpenVino.id(), "openvino");
        assert_eq!(ExecutionProvider::TensorRt.id(), "tensorrt");
        assert_eq!(ExecutionProvider::Xnnpack.id(), "xnnpack");
    }

    #[test]
    fn session_threads_follow_the_platform_policy() {
        let cpu = SessionThreads::for_provider(ExecutionProvider::Cpu);
        let xnnpack = SessionThreads::for_provider(ExecutionProvider::Xnnpack);
        if cfg!(target_os = "android") {
            assert_eq!(cpu.intra_op_threads, Some(4));
            assert_eq!(cpu.xnnpack_threads, None);
            assert_eq!(xnnpack.intra_op_threads, Some(1));
            assert_eq!(xnnpack.intra_op_spinning, Some(false));
            assert_eq!(xnnpack.xnnpack_threads.map(NonZeroUsize::get), Some(4));
        } else {
            // Desktop sessions keep onnxruntime's defaults for every provider.
            for provider in [ExecutionProvider::Cpu, ExecutionProvider::Cuda, ExecutionProvider::WebGpu, ExecutionProvider::Xnnpack] {
                assert_eq!(
                    SessionThreads::for_provider(provider),
                    SessionThreads { intra_op_threads: None, intra_op_spinning: None, xnnpack_threads: None },
                    "{provider:?}"
                );
            }
        }
    }

    #[test]
    fn cpu_is_always_available() {
        // CPU is the portable backend; it must be available on every target.
        assert!(ExecutionProvider::Cpu.is_available_on_current_platform());
    }

    #[test]
    fn provider_availability_matches_current_target() {
        // The predicate reflects the compile-time target. Assert each provider
        // against this build's `cfg(target_os)` so both GNU check targets are
        // covered (Windows: DirectML on, CoreML off, CUDA on, WebGPU on; Linux:
        // DirectML off, CoreML off, CUDA on, WebGPU on).
        assert_eq!(
            ExecutionProvider::DirectMl.is_available_on_current_platform(),
            cfg!(target_os = "windows")
        );
        assert_eq!(
            ExecutionProvider::CoreMl.is_available_on_current_platform(),
            cfg!(target_os = "macos")
        );
        // CUDA: Windows/Linux only; Android (`target_os = "android"`) is not Linux here.
        assert_eq!(
            ExecutionProvider::Cuda.is_available_on_current_platform(),
            cfg!(any(target_os = "windows", target_os = "linux"))
        );
        // WebGPU runs on all three desktop targets via Dawn.
        assert_eq!(
            ExecutionProvider::WebGpu.is_available_on_current_platform(),
            cfg!(any(target_os = "windows", target_os = "linux", target_os = "macos"))
        );
        // OpenVINO: x86_64 Windows/Linux only (mirrors ort's own predicate).
        assert_eq!(
            ExecutionProvider::OpenVino.is_available_on_current_platform(),
            cfg!(all(target_arch = "x86_64", any(target_os = "windows", target_os = "linux")))
        );
        // TensorRT: Windows/Linux, not macOS (mirrors CUDA).
        assert_eq!(
            ExecutionProvider::TensorRt.is_available_on_current_platform(),
            cfg!(any(target_os = "windows", target_os = "linux"))
        );
        // XNNPACK: only the bundled aarch64 Android build carries it.
        assert_eq!(
            ExecutionProvider::Xnnpack.is_available_on_current_platform(),
            cfg!(all(target_os = "android", target_arch = "aarch64"))
        );
    }

    #[test]
    fn native_device_selection_index_projection() {
        // The `index()` helper projects only `Index`; `Default` and
        // `OpenVinoDeviceType` carry no numeric adapter.
        assert_eq!(NativeDeviceSelection::Default.index(), None);
        assert_eq!(NativeDeviceSelection::Index(3).index(), Some(3));
        assert_eq!(
            NativeDeviceSelection::OpenVinoDeviceType("NPU".to_string()).index(),
            None
        );
        // The default is `Default` (no explicit device).
        assert_eq!(NativeDeviceSelection::default(), NativeDeviceSelection::Default);
    }
}
