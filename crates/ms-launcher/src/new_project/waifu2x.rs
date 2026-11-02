/*
File: crates/ms-launcher/src/new_project/waifu2x.rs

Purpose:
Background waifu2x pipeline for the New Project launcher window.

Main responsibilities:
- resolve the waifu2x shared library and model directory through `ms_sysprobe::ai_models::waifu2x`
  (which owns the pinned package, the probe, the install and the delete), or the typed "not on
  this platform" answer of `PlatformFeature::Waifu2xUpscaler` (macOS, Android and wasm have no
  package), and turn those answers into the launcher's texts;
- lazily load the shared library on first use and keep the model/context alive while the
  New Project window stays open;
- process ribbon pages directly from memory in a worker thread and stream progress back to egui;
- cancel active processing and unload the runtime when the New Project window closes;
- answer the model manager's delete: every runtime of the process is listed in `LIVE_RUNTIMES`, and
  `release_for_delete` (registered with `ms_model_store::set_waifu2x_release_hook`) refuses while a
  run holds the library and otherwise drops the context and the `Library`.

Key structures:
- Waifu2xController
- Waifu2xOptions
- Waifu2xInputImage
- Waifu2xEvent
- Waifu2xBackendProbe

Notes:
The backend is dynamically loaded at runtime via `libloading`; the application must start
without the library present. If the shared library or model directory is missing, the worker
installs the package implicitly, under `data_dir()/waifu2x`, on the same path as an explicit
install from the model manager. A run reads the disk again first: the manager may have deleted or
installed the package since the window opened.

`state` is locked for a run's whole load and process, so a failed `try_lock` is exactly "a run holds
the library". A run that starts after `release_for_delete` answered, in the instant before the
files go, meets the deleted package like any other run: a typed load error, or on Windows the
retryable `InUse`. The install is outside this: it shares the delete's busy key.
*/

use ms_config as config;
use crate::new_project::ribbon::RibbonPage;
#[cfg(not(target_arch = "wasm32"))]
use crate::new_project::ribbon::{ImportedImage, build_ribbon_pages};
use image::RgbaImage;
#[cfg(not(target_arch = "wasm32"))]
use libloading::Library;
#[cfg(not(target_arch = "wasm32"))]
use std::ffi::{CString, c_char, c_int, c_void};
#[cfg(not(target_arch = "wasm32"))]
use ms_model_store::display::waifu2x_install_error_message;
use ms_sysprobe::ai_models::waifu2x as package_store;
#[cfg(not(target_arch = "wasm32"))]
use ms_sysprobe::ai_models::waifu2x::{Waifu2xInstallError, Waifu2xInstallProgress};
use ms_sysprobe::ai_models::waifu2x::Waifu2xProbeState;
use std::path::{Path, PathBuf};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::mpsc::Sender;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Arc, Mutex, TryLockError, Weak};
#[cfg(not(target_arch = "wasm32"))]
use ms_model_store::{Waifu2xBusy, set_waifu2x_release_hook};
#[cfg(not(target_arch = "wasm32"))]
use ms_thread as thread;

#[derive(Clone)]
pub struct Waifu2xInputImage {
    pub name: String,
    pub image: RgbaImage,
}

#[derive(Clone, Copy)]
pub struct Waifu2xOptions {
    pub noise: i32,
    pub scale: u32,
    pub tile_size: u32,
}

#[derive(Debug)]
struct PendingWaifu2x {
    rx: Receiver<Waifu2xWorkerEvent>,
}

pub struct Waifu2xController {
    pending: Option<PendingWaifu2x>,
    backend: Waifu2xBackendProbe,
    /// Shared FFI runtime holding the loaded waifu2x dynamic library. The dynamic
    /// library backend does not exist on the web build, so this field (and the
    /// worker it drives) is native-only.
    #[cfg(not(target_arch = "wasm32"))]
    runtime: Option<Arc<Waifu2xSharedRuntime>>,
}

pub struct Waifu2xSuccess {
    pub pages: Vec<RibbonPage>,
    pub processed_images: usize,
    pub backend_path: PathBuf,
    backend: Waifu2xBackendProbe,
}

pub enum Waifu2xEvent {
    Progress {
        stage: String,
        current: usize,
        total: usize,
    },
    Completed(Waifu2xSuccess),
    Failed {
        user_message: String,
        log_message: String,
    },
    WorkerDisconnected,
}

enum Waifu2xWorkerEvent {
    Progress {
        stage: &'static str,
        current: usize,
        total: usize,
    },
    Finished(Result<Waifu2xSuccess, Waifu2xError>),
}

#[derive(Debug)]
struct Waifu2xError {
    user_message: String,
    log_message: String,
}

#[derive(Clone)]
pub struct Waifu2xBackendProbe {
    library_path: PathBuf,
    model_dir: PathBuf,
    availability: Waifu2xAvailability,
}

/// What the probe found for this platform's waifu2x backend.
#[derive(Clone)]
enum Waifu2xAvailability {
    /// Library and model folder are present.
    Available,
    /// The package is not installed (yet): the worker downloads it on first use.
    Missing { user_message: String },
    /// The capability table has no waifu2x on this platform (`PlatformFeature::Waifu2xUpscaler`);
    /// nothing is ever downloaded.
    PlatformUnsupported { user_message: String },
}

#[cfg(not(target_arch = "wasm32"))]
struct Waifu2xSharedRuntime {
    backend: Mutex<Waifu2xBackendProbe>,
    state: Mutex<Option<Waifu2xRuntime>>,
    cancel_handle: Mutex<Option<Waifu2xCancelHandle>>,
    shutdown_requested: AtomicBool,
}

/// Every runtime of the process: the windows' and the batch executor's. The one process-wide owner
/// the model manager's delete reaches them through; a runtime leaves by being dropped.
#[cfg(not(target_arch = "wasm32"))]
static LIVE_RUNTIMES: Mutex<Vec<Weak<Waifu2xSharedRuntime>>> = Mutex::new(Vec::new());

/// The waifu2x release hook: lets go of the library in every runtime of the process.
#[cfg(not(target_arch = "wasm32"))]
fn release_for_delete() -> Result<(), Waifu2xBusy> {
    // Upgraded under the lock, released outside it: unloading a library may take a while.
    let runtimes: Vec<Arc<Waifu2xSharedRuntime>> = LIVE_RUNTIMES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().filter_map(Weak::upgrade).collect();
    release_runtimes(&runtimes)
}

/// Asks every runtime first, so a refusal unloads nothing, then releases them. A run that starts
/// between the two is caught by the second pass.
#[cfg(not(target_arch = "wasm32"))]
fn release_runtimes(runtimes: &[Arc<Waifu2xSharedRuntime>]) -> Result<(), Waifu2xBusy> {
    if runtimes.iter().any(|runtime| runtime.is_running()) {
        return Err(Waifu2xBusy);
    }
    runtimes.iter().try_for_each(|runtime| runtime.release_if_idle())
}

/// Empties `slot` unless someone holds its lock; `before_drop` runs first, under the lock, so nothing
/// can start on the slot in between. A poisoned slot is emptied too: a panicked run is over, and
/// what it left must not keep the library loaded.
#[cfg(not(target_arch = "wasm32"))]
fn clear_if_idle<T>(slot: &Mutex<Option<T>>, before_drop: impl FnOnce()) -> Result<(), Waifu2xBusy> {
    let mut held = match slot.try_lock() {
        Ok(held) => held,
        Err(TryLockError::WouldBlock) => return Err(Waifu2xBusy),
        Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
    };
    before_drop();
    *held = None;
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy)]
struct Waifu2xCancelHandle {
    context: *mut c_void,
    cancel: unsafe extern "C" fn(*mut c_void),
}

#[cfg(not(target_arch = "wasm32"))]
struct Waifu2xRuntime {
    _library: Library,
    api: Waifu2xApi,
    context: *mut c_void,
    loaded_config: Option<LoadedWaifu2xConfig>,
}

// SAFETY: The waifu2x context is never accessed concurrently without external synchronisation.
// `Waifu2xSharedRuntime` serialises load/process through `state: Mutex<_>`, and cross-thread
// cancellation uses the dedicated C API function designed for that purpose.
#[cfg(not(target_arch = "wasm32"))]
unsafe impl Send for Waifu2xRuntime {}

// SAFETY: The cancel handle is copied between threads only to call the library's thread-safe
// cancellation entry point on the same context while the owning runtime stays alive.
#[cfg(not(target_arch = "wasm32"))]
unsafe impl Send for Waifu2xCancelHandle {}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LoadedWaifu2xConfig {
    noise: i32,
    scale: u32,
    tile_size: u32,
    gpu_id: i32,
    num_threads: i32,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy)]
struct Waifu2xApi {
    abi_version: unsafe extern "C" fn() -> c_int,
    global_init: unsafe extern "C" fn() -> c_int,
    global_cleanup: unsafe extern "C" fn() -> c_int,
    default_gpu_index: unsafe extern "C" fn() -> c_int,
    create: unsafe extern "C" fn() -> *mut c_void,
    destroy: unsafe extern "C" fn(*mut c_void),
    load: unsafe extern "C" fn(*mut c_void, *const Waifu2xLoadParams) -> c_int,
    process: unsafe extern "C" fn(
        *mut c_void,
        *const u8,
        c_int,
        c_int,
        c_int,
        *mut Waifu2xImage,
    ) -> c_int,
    image_free: unsafe extern "C" fn(*mut Waifu2xImage),
    cancel: unsafe extern "C" fn(*mut c_void),
    last_error: unsafe extern "C" fn(*const c_void, *mut c_char, usize) -> usize,
}

#[cfg(not(target_arch = "wasm32"))]
#[repr(C)]
struct Waifu2xImage {
    data: *mut u8,
    width: c_int,
    height: c_int,
    channels: c_int,
}

#[cfg(not(target_arch = "wasm32"))]
#[repr(C)]
struct Waifu2xLoadParams {
    model_dir_utf8: *const c_char,
    noise: c_int,
    scale: c_int,
    tile_size: c_int,
    gpu_id: c_int,
    tta_mode: c_int,
    num_threads: c_int,
}

#[cfg(not(target_arch = "wasm32"))]
const WAIFU2X_ABI_VERSION: i32 = 1;

impl Waifu2xController {
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new() -> Self {
        let backend = probe_waifu2x_backend();
        let runtime = Some(Waifu2xSharedRuntime::registered(backend.clone()));
        Self {
            pending: None,
            backend,
            runtime,
        }
    }

    /// Web build: the waifu2x dynamic library backend does not exist, so the probe
    /// reports it unavailable and no FFI runtime is created.
    #[cfg(target_arch = "wasm32")]
    pub fn new() -> Self {
        Self {
            pending: None,
            backend: probe_waifu2x_backend(),
        }
    }

    pub fn is_loading(&self) -> bool {
        self.pending.is_some()
    }

    pub fn unavailable_reason(&self) -> Option<&str> {
        self.backend.unavailable_reason()
    }

    /// Whether this platform has waifu2x at all (`PlatformFeature::Waifu2xUpscaler`). When
    /// `false`, [`Self::unavailable_reason`] is the localized "not on this platform" text and
    /// a run fails with it without any download.
    pub fn platform_supported(&self) -> bool {
        !matches!(self.backend.availability, Waifu2xAvailability::PlatformUnsupported { .. })
    }

    pub fn backend_path(&self) -> &Path {
        &self.backend.library_path
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn begin(&mut self, images: Vec<Waifu2xInputImage>, options: Waifu2xOptions) {
        let runtime = self
            .runtime
            .get_or_insert_with(|| Waifu2xSharedRuntime::registered(self.backend.clone()))
            .clone();
        self.pending = Some(PendingWaifu2x {
            rx: spawn_waifu2x_worker(runtime, images, options),
        });
    }

    /// Web build: there is no waifu2x backend. Enqueue an immediate failure through
    /// the normal channel so `poll` surfaces a clear "unavailable on web" error
    /// instead of silently doing nothing.
    #[cfg(target_arch = "wasm32")]
    pub fn begin(&mut self, _images: Vec<Waifu2xInputImage>, _options: Waifu2xOptions) {
        let (tx, rx) = mpsc::channel();
        let _ = tx.send(Waifu2xWorkerEvent::Finished(Err(Waifu2xError {
            user_message: t!("launcher.new_project.waifu2x.web_unsupported").to_string(),
            log_message: "waifu2x backend is not available on the web build".to_string(),
        })));
        self.pending = Some(PendingWaifu2x { rx });
    }

    pub fn poll(&mut self, ctx: &egui::Context) -> Option<Waifu2xEvent> {
        let pending = self.pending.take()?;
        let mut last_progress = None;
        loop {
            match pending.rx.try_recv() {
                Ok(Waifu2xWorkerEvent::Progress {
                    stage,
                    current,
                    total,
                }) => {
                    ctx.request_repaint();
                    last_progress = Some(Waifu2xEvent::Progress {
                        stage: stage.to_string(),
                        current,
                        total,
                    });
                }
                Ok(Waifu2xWorkerEvent::Finished(result)) => match result {
                    Ok(success) => {
                        self.backend = success.backend.clone();
                        ctx.request_repaint();
                        return Some(Waifu2xEvent::Completed(success));
                    }
                    Err(err) => {
                        return Some(Waifu2xEvent::Failed {
                            user_message: err.user_message,
                            log_message: err.log_message,
                        });
                    }
                },
                Err(mpsc::TryRecvError::Empty) => {
                    self.pending = Some(pending);
                    return last_progress;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Some(Waifu2xEvent::WorkerDisconnected);
                }
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn shutdown(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.request_shutdown();
        }
        self.pending = None;
    }

    /// Web build: no FFI runtime to tear down; just drop any pending state.
    #[cfg(target_arch = "wasm32")]
    pub fn shutdown(&mut self) {
        self.pending = None;
    }
}

impl Waifu2xBackendProbe {
    #[cfg(not(target_arch = "wasm32"))]
    fn is_available(&self) -> bool {
        matches!(self.availability, Waifu2xAvailability::Available)
    }

    fn unavailable_reason(&self) -> Option<&str> {
        match &self.availability {
            Waifu2xAvailability::Available => None,
            Waifu2xAvailability::Missing { user_message } | Waifu2xAvailability::PlatformUnsupported { user_message } => Some(user_message.as_str()),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn missing_error(&self) -> Waifu2xError {
        Waifu2xError {
            user_message: self
                .unavailable_reason()
                .unwrap_or(t!("launcher.new_project.waifu2x.unavailable_error"))
                .to_string(),
            log_message: format!(
                "waifu2x backend unavailable: library='{}', model_dir='{}'",
                self.library_path.display(),
                self.model_dir.display()
            ),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Waifu2xSharedRuntime {
    fn new(backend: Waifu2xBackendProbe) -> Self {
        Self {
            backend: Mutex::new(backend),
            state: Mutex::new(None),
            cancel_handle: Mutex::new(None),
            shutdown_requested: AtomicBool::new(false),
        }
    }

    /// A new runtime the model manager's delete can reach. Every runtime is made here, so the hook
    /// exists before any library can be loaded.
    fn registered(backend: Waifu2xBackendProbe) -> Arc<Self> {
        set_waifu2x_release_hook(release_for_delete);
        let runtime = Arc::new(Self::new(backend));
        let mut live = LIVE_RUNTIMES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        live.retain(|known| known.strong_count() > 0);
        live.push(Arc::downgrade(&runtime));
        runtime
    }

    /// Whether a run holds the library right now.
    fn is_running(&self) -> bool {
        matches!(self.state.try_lock(), Err(TryLockError::WouldBlock))
    }

    /// Drops the context and the `Library`, or refuses while a run holds them. The cancel handle
    /// goes first: a concurrent `cancel` must not reach a context that is about to go.
    fn release_if_idle(&self) -> Result<(), Waifu2xBusy> {
        clear_if_idle(&self.state, || set_cancel_handle(&self.cancel_handle, None))
    }

    fn process_images(
        &self,
        images: &[Waifu2xInputImage],
        options: Waifu2xOptions,
        progress_tx: &Sender<Waifu2xWorkerEvent>,
    ) -> Result<Waifu2xSuccess, Waifu2xError> {
        let total = images.len();
        let backend = self.ensure_backend_ready(progress_tx)?;
        let mut state = self.state.lock().map_err(|_| Waifu2xError {
            user_message: t!("launcher.new_project.waifu2x.failed_error").to_string(),
            log_message: "waifu2x runtime mutex poisoned".to_string(),
        })?;

        if state.is_none() {
            send_progress(progress_tx, "prepare", 0, total);
            let runtime = create_runtime(&backend)?;
            let cancel = Waifu2xCancelHandle {
                context: runtime.context,
                cancel: runtime.api.cancel,
            };
            set_cancel_handle(&self.cancel_handle, Some(cancel));
            *state = Some(runtime);
        }

        let runtime = match state.as_mut() {
            Some(runtime) => runtime,
            None => {
                return Err(Waifu2xError {
                    user_message: t!("launcher.new_project.waifu2x.start_error").to_string(),
                    log_message: "waifu2x runtime disappeared after creation".to_string(),
                });
            }
        };

        runtime.ensure_loaded(&backend, options)?;

        let mut processed = Vec::with_capacity(total);
        for (index, input) in images.iter().enumerate() {
            if self.shutdown_requested.load(Ordering::SeqCst) {
                return Err(Waifu2xError {
                    user_message: t!("launcher.new_project.waifu2x.stopped_on_close").to_string(),
                    log_message: "waifu2x cancelled because new project window closed".to_string(),
                });
            }
            send_progress(progress_tx, "waifu2x", index + 1, total);
            let output_image = runtime
                .process_image(&input.image)
                .map_err(|err| Waifu2xError {
                    user_message: t!("launcher.new_project.waifu2x.failed_see_logs_error")
                        .to_string(),
                    log_message: format!("failed to process image '{}': {err}", input.name),
                })?;
            processed.push(ImportedImage {
                name: input.name.clone(),
                image: image::DynamicImage::ImageRgba8(output_image),
            });
        }

        send_progress(progress_tx, "preview", total, total);
        let pages = build_ribbon_pages(processed);
        if self.shutdown_requested.load(Ordering::SeqCst) {
            set_cancel_handle(&self.cancel_handle, None);
            *state = None;
        }

        Ok(Waifu2xSuccess {
            processed_images: total,
            pages,
            backend_path: backend.library_path.clone(),
            backend,
        })
    }

    fn ensure_backend_ready(
        &self,
        progress_tx: &Sender<Waifu2xWorkerEvent>,
    ) -> Result<Waifu2xBackendProbe, Waifu2xError> {
        let mut backend = self.backend.lock().map_err(|_| Waifu2xError {
            user_message: t!("launcher.new_project.waifu2x.failed_error").to_string(),
            log_message: "waifu2x backend mutex poisoned".to_string(),
        })?;
        // Never trust the answer from the window's start: the model manager installs and deletes
        // the package on its own.
        *backend = probe_waifu2x_backend();
        if backend.is_available() {
            return Ok(backend.clone());
        }

        // Window close sets `shutdown_requested`; it cancels the transfer and the backoff too.
        package_store::install(&waifu2x_root(), &self.shutdown_requested, &mut |step| send_install_progress(progress_tx, step)).map_err(|err| install_error(&err))?;
        *backend = probe_waifu2x_backend();
        if backend.is_available() {
            Ok(backend.clone())
        } else {
            Err(backend.missing_error())
        }
    }

    fn request_shutdown(&self) {
        self.shutdown_requested.store(true, Ordering::SeqCst);
        self.cancel();
        if let Ok(mut state) = self.state.try_lock() {
            set_cancel_handle(&self.cancel_handle, None);
            *state = None;
        }
    }

    fn cancel(&self) {
        let Ok(handle) = self.cancel_handle.lock() else {
            return;
        };
        let Some(handle) = *handle else {
            return;
        };
        // SAFETY: The handle is installed only while the runtime/context is alive.
        unsafe {
            (handle.cancel)(handle.context);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Waifu2xRuntime {
    fn ensure_loaded(
        &mut self,
        backend: &Waifu2xBackendProbe,
        options: Waifu2xOptions,
    ) -> Result<(), Waifu2xError> {
        let gpu_id = self.detect_gpu_id();
        let num_threads = available_parallelism_i32();
        let desired = LoadedWaifu2xConfig {
            noise: options.noise,
            scale: options.scale,
            tile_size: options.tile_size,
            gpu_id,
            num_threads,
        };
        if self.loaded_config == Some(desired) {
            return Ok(());
        }

        let model_dir_utf8 = backend.model_dir.to_str().ok_or_else(|| Waifu2xError {
            user_message: t!("launcher.new_project.waifu2x.prepare_model_path_error").to_string(),
            log_message: format!(
                "waifu2x model dir is not valid UTF-8: '{}'",
                backend.model_dir.display()
            ),
        })?;
        let model_dir = CString::new(model_dir_utf8).map_err(|err| Waifu2xError {
            user_message: t!("launcher.new_project.waifu2x.prepare_model_path_error").to_string(),
            log_message: format!(
                "waifu2x model dir contains interior NUL '{}': {err}",
                backend.model_dir.display()
            ),
        })?;
        let scale = i32::try_from(options.scale).map_err(|err| Waifu2xError {
            user_message: t!("launcher.new_project.waifu2x.invalid_scale_error").to_string(),
            log_message: format!(
                "failed to convert waifu2x scale {} to i32: {err}",
                options.scale
            ),
        })?;
        let tile_size = i32::try_from(options.tile_size).map_err(|err| Waifu2xError {
            user_message: t!("launcher.new_project.waifu2x.invalid_tile_error").to_string(),
            log_message: format!(
                "failed to convert waifu2x tile size {} to i32: {err}",
                options.tile_size
            ),
        })?;
        let params = Waifu2xLoadParams {
            model_dir_utf8: model_dir.as_ptr(),
            noise: options.noise,
            scale,
            tile_size,
            gpu_id,
            tta_mode: 0,
            num_threads,
        };

        // SAFETY: `context` and `params` are valid for the duration of the call.
        let status = unsafe { (self.api.load)(self.context, &params) };
        if status != 0 {
            return Err(Waifu2xError {
                user_message: t!("launcher.new_project.waifu2x.load_model_error").to_string(),
                log_message: format!(
                    "waifu2x_load failed with status {status}: {}",
                    self.last_error_message()
                ),
            });
        }

        self.loaded_config = Some(desired);
        Ok(())
    }

    fn process_image(&mut self, image: &RgbaImage) -> Result<RgbaImage, String> {
        let width = i32::try_from(image.width()).map_err(|err| {
            format!(
                "failed to convert input width {} to i32: {err}",
                image.width()
            )
        })?;
        let height = i32::try_from(image.height()).map_err(|err| {
            format!(
                "failed to convert input height {} to i32: {err}",
                image.height()
            )
        })?;
        let mut output = Waifu2xImage {
            data: std::ptr::null_mut(),
            width: 0,
            height: 0,
            channels: 0,
        };

        // SAFETY: `context` is valid, input buffer is immutable and tightly packed RGBA,
        // and `output` is zero-initialized as required by the C API.
        let status = unsafe {
            (self.api.process)(
                self.context,
                image.as_raw().as_ptr(),
                width,
                height,
                4,
                &mut output,
            )
        };
        if status != 0 {
            return Err(format!(
                "waifu2x_process failed with status {status}: {}",
                self.last_error_message()
            ));
        }

        let result = waifu2x_image_to_rgba(&self.api, &mut output);
        if let Err(err) = &result {
            ms_log::runtime_log::log_warn(format!(
                "[new-project] failed to decode waifu2x output image: {err}"
            ));
        }
        result
    }

    fn detect_gpu_id(&self) -> i32 {
        // SAFETY: the library is initialised and the function has no preconditions beyond that.
        let gpu_id = unsafe { (self.api.default_gpu_index)() };
        gpu_id.max(-1)
    }

    fn last_error_message(&self) -> String {
        last_error_message(self.api, self.context)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for Waifu2xRuntime {
    fn drop(&mut self) {
        // SAFETY: teardown order mirrors the C API contract. Errors are logged and ignored.
        unsafe {
            (self.api.cancel)(self.context);
            (self.api.destroy)(self.context);
            let cleanup_status = (self.api.global_cleanup)();
            if cleanup_status != 0 {
                ms_log::runtime_log::log_warn(format!(
                    "[new-project] waifu2x_global_cleanup returned {cleanup_status}"
                ));
            }
        }
    }
}

/// Every package unpacks below it.
fn waifu2x_root() -> PathBuf {
    config::waifu2x_dir()
}

/// Resolves the backend of this platform and words the answer. Reads the small active-generation
/// marker and probes two paths; no network.
fn probe_waifu2x_backend() -> Waifu2xBackendProbe {
    let probe = package_store::probe(&waifu2x_root());
    let availability = match probe.state {
        Waifu2xProbeState::Available => Waifu2xAvailability::Available,
        Waifu2xProbeState::LibraryMissing => Waifu2xAvailability::Missing {
            user_message: tf!("launcher.new_project.waifu2x.library_missing_error", library_path = probe.library_path.display()),
        },
        Waifu2xProbeState::ModelsDirMissing => Waifu2xAvailability::Missing {
            user_message: tf!("launcher.new_project.waifu2x.models_dir_missing_error", model_dir = probe.model_dir.display()),
        },
        Waifu2xProbeState::PlatformUnsupported(unavailable) => Waifu2xAvailability::PlatformUnsupported { user_message: unavailable.user_message() },
    };
    Waifu2xBackendProbe {
        library_path: probe.library_path,
        model_dir: probe.model_dir,
        availability,
    }
}

/// Forwards one install step as the worker's progress: `download_waifu2x` (bytes staged / total),
/// `verify_waifu2x` (bytes hashed of an existing prefix), `download_waifu2x_retry` (retry `k` of
/// `n` after a transient network failure) and `extract_waifu2x` (entries unpacked).
#[cfg(not(target_arch = "wasm32"))]
fn send_install_progress(progress_tx: &Sender<Waifu2xWorkerEvent>, step: Waifu2xInstallProgress) {
    match step {
        Waifu2xInstallProgress::Downloading { done, total } => send_progress(progress_tx, "download_waifu2x", saturating_usize(done), saturating_usize(total)),
        Waifu2xInstallProgress::Verifying { done, total } => send_progress(progress_tx, "verify_waifu2x", saturating_usize(done), saturating_usize(total)),
        Waifu2xInstallProgress::Retrying { attempt, max_attempts } => send_progress(progress_tx, "download_waifu2x_retry", saturating_usize(u64::from(attempt)), saturating_usize(u64::from(max_attempts))),
        Waifu2xInstallProgress::Extracting { done, total } => send_progress(progress_tx, "extract_waifu2x", done, total),
    }
}

/// The user text of a failed install, with the typed detail as the log line.
#[cfg(not(target_arch = "wasm32"))]
fn install_error(err: &Waifu2xInstallError) -> Waifu2xError {
    Waifu2xError { user_message: waifu2x_install_error_message(err), log_message: err.to_string() }
}

#[cfg(not(target_arch = "wasm32"))]
fn saturating_usize(value: u64) -> usize {
    match usize::try_from(value) {
        Ok(converted) => converted,
        Err(_) => usize::MAX,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn spawn_waifu2x_worker(
    runtime: Arc<Waifu2xSharedRuntime>,
    images: Vec<Waifu2xInputImage>,
    options: Waifu2xOptions,
) -> Receiver<Waifu2xWorkerEvent> {
    let (tx, rx) = mpsc::channel();
    let tx_worker = tx.clone();
    match thread::Builder::new()
        .name("new-project-waifu2x".to_string())
        .spawn(move || {
            let result = run_waifu2x(images, options, runtime.as_ref(), &tx_worker);
            if tx_worker
                .send(Waifu2xWorkerEvent::Finished(result))
                .is_err()
            {
                ms_log::runtime_log::log_warn("[new-project] failed to send waifu2x result to UI");
            }
        }) {
        Ok(_) => {}
        Err(err) => {
            ms_log::runtime_log::log_error(format!(
                "[new-project] failed to spawn waifu2x worker: {err}"
            ));
            if tx
                .send(Waifu2xWorkerEvent::Finished(Err(Waifu2xError {
                    user_message: t!("launcher.new_project.waifu2x.start_error").to_string(),
                    log_message: format!("failed to spawn waifu2x worker: {err}"),
                })))
                .is_err()
            {
                ms_log::runtime_log::log_warn("[new-project] failed to deliver waifu2x spawn error");
            }
        }
    }
    rx
}

#[cfg(not(target_arch = "wasm32"))]
fn run_waifu2x(
    images: Vec<Waifu2xInputImage>,
    options: Waifu2xOptions,
    runtime: &Waifu2xSharedRuntime,
    progress_tx: &Sender<Waifu2xWorkerEvent>,
) -> Result<Waifu2xSuccess, Waifu2xError> {
    if images.is_empty() {
        return Err(Waifu2xError {
            user_message: t!("launcher.new_project.open_or_download_first_error").to_string(),
            log_message: "waifu2x started without input images".to_string(),
        });
    }
    runtime.process_images(&images, options, progress_tx)
}

#[cfg(not(target_arch = "wasm32"))]
fn create_runtime(backend: &Waifu2xBackendProbe) -> Result<Waifu2xRuntime, Waifu2xError> {
    // SAFETY: Loading a shared library is inherently unsafe; the path points to the bundled
    // waifu2x backend resolved by this module.
    let library = unsafe { Library::new(&backend.library_path) }.map_err(|err| Waifu2xError {
        user_message: t!("launcher.new_project.waifu2x.load_library_error").to_string(),
        log_message: format!(
            "failed to load waifu2x library '{}': {err}",
            backend.library_path.display()
        ),
    })?;
    let api = load_waifu2x_api(&library, &backend.library_path)?;

    // SAFETY: the function pointer comes from the freshly loaded library.
    let abi_version = unsafe { (api.abi_version)() };
    if abi_version != WAIFU2X_ABI_VERSION {
        return Err(Waifu2xError {
            user_message: t!("launcher.new_project.waifu2x.unsupported_library_version_error").to_string(),
            log_message: format!(
                "waifu2x ABI mismatch for '{}': expected {}, got {}",
                backend.library_path.display(),
                WAIFU2X_ABI_VERSION,
                abi_version
            ),
        });
    }

    // SAFETY: this is the required global runtime initialisation before creating a context.
    let init_status = unsafe { (api.global_init)() };
    if init_status != 0 {
        return Err(Waifu2xError {
            user_message: t!("launcher.new_project.waifu2x.init_runtime_error").to_string(),
            log_message: format!(
                "waifu2x_global_init failed for '{}': status {init_status}",
                backend.library_path.display()
            ),
        });
    }

    // SAFETY: global_init succeeded, so creating a context is valid.
    let context = unsafe { (api.create)() };
    if context.is_null() {
        // SAFETY: matched cleanup after successful global_init.
        let cleanup_status = unsafe { (api.global_cleanup)() };
        if cleanup_status != 0 {
            ms_log::runtime_log::log_warn(format!(
                "[new-project] waifu2x_global_cleanup after create failure returned {cleanup_status}"
            ));
        }
        return Err(Waifu2xError {
            user_message: t!("launcher.new_project.waifu2x.create_context_error").to_string(),
            log_message: format!(
                "waifu2x_create returned null for '{}'",
                backend.library_path.display()
            ),
        });
    }

    Ok(Waifu2xRuntime {
        _library: library,
        api,
        context,
        loaded_config: None,
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn load_waifu2x_api(library: &Library, library_path: &Path) -> Result<Waifu2xApi, Waifu2xError> {
    Ok(Waifu2xApi {
        abi_version: load_symbol(library, library_path, b"waifu2x_abi_version\0")?,
        global_init: load_symbol(library, library_path, b"waifu2x_global_init\0")?,
        global_cleanup: load_symbol(library, library_path, b"waifu2x_global_cleanup\0")?,
        default_gpu_index: load_symbol(library, library_path, b"waifu2x_default_gpu_index\0")?,
        create: load_symbol(library, library_path, b"waifu2x_create\0")?,
        destroy: load_symbol(library, library_path, b"waifu2x_destroy\0")?,
        load: load_symbol(library, library_path, b"waifu2x_load\0")?,
        process: load_symbol(library, library_path, b"waifu2x_process\0")?,
        image_free: load_symbol(library, library_path, b"waifu2x_image_free\0")?,
        cancel: load_symbol(library, library_path, b"waifu2x_cancel\0")?,
        last_error: load_symbol(library, library_path, b"waifu2x_last_error\0")?,
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn load_symbol<T>(library: &Library, library_path: &Path, symbol: &[u8]) -> Result<T, Waifu2xError>
where
    T: Copy,
{
    // SAFETY: the symbol names are from the companion waifu2x C header and the returned
    // function pointers remain valid while `library` is kept alive inside `Waifu2xRuntime`.
    let symbol_ref = unsafe { library.get::<T>(symbol) }.map_err(|err| Waifu2xError {
        user_message: t!("launcher.new_project.waifu2x.library_corrupt_error").to_string(),
        log_message: format!(
            "failed to resolve symbol '{}' from '{}': {err}",
            String::from_utf8_lossy(symbol).trim_end_matches('\0'),
            library_path.display()
        ),
    })?;
    Ok(*symbol_ref)
}

#[cfg(not(target_arch = "wasm32"))]
fn last_error_message(api: Waifu2xApi, context: *mut c_void) -> String {
    // SAFETY: querying the required buffer length with a null buffer is part of the API contract.
    let len = unsafe { (api.last_error)(context.cast_const(), std::ptr::null_mut(), 0) };
    if len == 0 {
        return "no details provided by waifu2x".to_string();
    }

    let mut buffer = vec![0_u8; len.saturating_add(1)];
    // SAFETY: the buffer is writable and large enough for the NUL terminator.
    let written = unsafe {
        (api.last_error)(
            context.cast_const(),
            buffer.as_mut_ptr().cast::<c_char>(),
            buffer.len(),
        )
    };
    let used = written.min(len).min(buffer.len().saturating_sub(1));
    String::from_utf8_lossy(&buffer[..used]).into_owned()
}

#[cfg(not(target_arch = "wasm32"))]
fn waifu2x_image_to_rgba(api: &Waifu2xApi, image: &mut Waifu2xImage) -> Result<RgbaImage, String> {
    if image.data.is_null() {
        return Err("waifu2x returned a null output buffer".to_string());
    }

    let width = usize::try_from(image.width)
        .map_err(|err| format!("failed to convert output width {}: {err}", image.width))?;
    let height = usize::try_from(image.height)
        .map_err(|err| format!("failed to convert output height {}: {err}", image.height))?;
    let channels = usize::try_from(image.channels).map_err(|err| {
        format!(
            "failed to convert output channels {}: {err}",
            image.channels
        )
    })?;
    if channels != 3 && channels != 4 {
        // SAFETY: buffer ownership belongs to the library and must be released with image_free.
        unsafe {
            (api.image_free)(image);
        }
        return Err(format!(
            "unexpected waifu2x output channel count {channels}"
        ));
    }

    let pixel_count = width
        .checked_mul(height)
        .ok_or_else(|| "waifu2x output dimensions overflowed".to_string())?;
    let byte_len = pixel_count
        .checked_mul(channels)
        .ok_or_else(|| "waifu2x output byte length overflowed".to_string())?;

    // SAFETY: `data` points to a library-owned buffer of `byte_len` bytes according to
    // the C API contract; we copy it before freeing.
    let bytes = unsafe { std::slice::from_raw_parts(image.data.cast_const(), byte_len) }.to_vec();
    // SAFETY: free the library-owned buffer after copying it.
    unsafe {
        (api.image_free)(image);
    }

    let rgba = match channels {
        4 => bytes,
        3 => {
            let mut expanded = Vec::with_capacity(pixel_count.saturating_mul(4));
            for chunk in bytes.as_chunks::<3>().0 {
                expanded.extend_from_slice(chunk);
                expanded.push(255);
            }
            expanded
        }
        _ => unreachable!(),
    };

    let width_u32 = u32::try_from(width)
        .map_err(|err| format!("failed to convert width {width} to u32: {err}"))?;
    let height_u32 = u32::try_from(height)
        .map_err(|err| format!("failed to convert height {height} to u32: {err}"))?;
    RgbaImage::from_raw(width_u32, height_u32, rgba)
        .ok_or_else(|| "failed to build RGBA image from waifu2x output buffer".to_string())
}

#[cfg(not(target_arch = "wasm32"))]
fn available_parallelism_i32() -> i32 {
    match thread::available_parallelism() {
        Ok(value) => i32::try_from(value.get()).unwrap_or(i32::MAX),
        Err(_) => 1,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn set_cancel_handle(
    cancel_handle: &Mutex<Option<Waifu2xCancelHandle>>,
    handle: Option<Waifu2xCancelHandle>,
) {
    let Ok(mut slot) = cancel_handle.lock() else {
        ms_log::runtime_log::log_warn("[new-project] failed to lock waifu2x cancel handle");
        return;
    };
    *slot = handle;
}

#[cfg(not(target_arch = "wasm32"))]
fn send_progress(
    progress_tx: &Sender<Waifu2xWorkerEvent>,
    stage: &'static str,
    current: usize,
    total: usize,
) {
    if progress_tx
        .send(Waifu2xWorkerEvent::Progress {
            stage,
            current,
            total,
        })
        .is_err()
    {
        ms_log::runtime_log::log_warn("[new-project] failed to send waifu2x progress to UI");
    }
}

/// Synchronous waifu2x entry point for use by the batch executor (already off GUI thread).
/// Returns the resulting `RgbaImage`s or an error string.
///
/// Web build: the dynamic-library waifu2x backend does not exist in the browser, so
/// this returns a clear error instead of processing images.
#[cfg(target_arch = "wasm32")]
pub fn run_waifu2x_sync(
    _images: Vec<Waifu2xInputImage>,
    _options: Waifu2xOptions,
) -> Result<Vec<RgbaImage>, String> {
    Err("waifu2x backend is not available on the web build".to_string())
}

/// Synchronous waifu2x entry point for use by the batch executor (already off GUI thread).
/// Returns the resulting `RgbaImage`s or an error string.
#[cfg(not(target_arch = "wasm32"))]
pub fn run_waifu2x_sync(
    images: Vec<Waifu2xInputImage>,
    options: Waifu2xOptions,
) -> Result<Vec<RgbaImage>, String> {
    let backend = probe_waifu2x_backend();
    if !backend.is_available() {
        return Err(backend.missing_error().log_message);
    }
    let runtime = Waifu2xSharedRuntime::registered(backend);
    let (dummy_tx, _rx) = mpsc::channel::<Waifu2xWorkerEvent>();
    runtime
        .process_images(&images, options, &dummy_tx)
        .map(|success| {
            success
                .pages
                .into_iter()
                .map(|page| (*page.full_image()).clone())
                .collect()
        })
        .map_err(|err| err.log_message)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    /// The typed detail reaches the log and the text comes from the variant, one table per kind of
    /// failure the user can do something about.
    #[test]
    fn install_errors_keep_their_detail_for_the_log() {
        let cancelled = install_error(&Waifu2xInstallError::Download { url: "https://example.invalid/x.zip", source: ms_download::DownloadError::Cancelled });
        assert!(cancelled.log_message.contains("cancelled"), "{}", cancelled.log_message);
        let unsafe_entry = install_error(&Waifu2xInstallError::UnsafeEntry { entry: "../evil".to_owned(), path: PathBuf::from("/tmp/x.zip") });
        assert!(unsafe_entry.log_message.contains("../evil"), "{}", unsafe_entry.log_message);
        assert_ne!(cancelled.user_message, unsafe_entry.user_message);
    }

    #[test]
    fn every_install_step_becomes_its_progress_stage() {
        let (tx, rx) = mpsc::channel();
        for step in [
            Waifu2xInstallProgress::Downloading { done: 5, total: 9 },
            Waifu2xInstallProgress::Verifying { done: 1, total: 2 },
            Waifu2xInstallProgress::Retrying { attempt: 1, max_attempts: 5 },
            Waifu2xInstallProgress::Extracting { done: 3, total: 4 },
        ] {
            send_install_progress(&tx, step);
        }
        let stages: Vec<(&str, usize, usize)> = rx.try_iter().filter_map(|event| match event {
            Waifu2xWorkerEvent::Progress { stage, current, total } => Some((stage, current, total)),
            Waifu2xWorkerEvent::Finished(_) => None,
        }).collect();
        assert_eq!(stages, vec![("download_waifu2x", 5, 9), ("verify_waifu2x", 1, 2), ("download_waifu2x_retry", 1, 5), ("extract_waifu2x", 3, 4)]);
    }

    /// Records its drop, as the context and the `Library` would be released.
    struct Loaded<'a>(&'a Mutex<Vec<&'static str>>);

    impl Drop for Loaded<'_> {
        fn drop(&mut self) {
            self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push("dropped");
        }
    }

    #[test]
    fn an_idle_runtime_clears_the_cancel_handle_then_drops_what_it_holds() {
        let log = Mutex::new(Vec::new());
        let slot = Mutex::new(Some(Loaded(&log)));
        let released = clear_if_idle(&slot, || log.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push("handle cleared"));
        assert_eq!(released, Ok(()));
        assert_eq!(*log.lock().unwrap_or_else(std::sync::PoisonError::into_inner), ["handle cleared", "dropped"]);
    }

    #[test]
    fn a_run_holding_the_slot_refuses_and_keeps_it() {
        let log = Mutex::new(Vec::new());
        let slot = Mutex::new(Some(Loaded(&log)));
        let run = slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(clear_if_idle(&slot, || panic!("a refusal changes nothing")), Err(Waifu2xBusy));
        assert!(run.is_some());
        assert!(log.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_empty());
    }

    /// A panicked run is over: what it left must not keep the library loaded.
    #[test]
    fn a_poisoned_slot_is_released() {
        let log = Mutex::new(Vec::new());
        let slot = Mutex::new(Some(Loaded(&log)));
        std::thread::scope(|scope| {
            let run = scope.spawn(|| {
                let _held = slot.lock();
                panic!("deliberate test panic");
            });
            assert!(run.join().is_err());
        });
        assert_eq!(clear_if_idle(&slot, || {}), Ok(()));
        assert_eq!(*log.lock().unwrap_or_else(std::sync::PoisonError::into_inner), ["dropped"]);
    }

    fn runtime() -> Arc<Waifu2xSharedRuntime> {
        Waifu2xSharedRuntime::registered(Waifu2xBackendProbe { library_path: PathBuf::from("lib"), model_dir: PathBuf::from("models"), availability: Waifu2xAvailability::Available })
    }

    /// The delete reaches a runtime through the process-wide list, and one run anywhere refuses it.
    #[test]
    fn one_running_runtime_refuses_the_release_of_all() {
        let (idle, running) = (runtime(), runtime());
        let run = running.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(release_runtimes(&[Arc::clone(&idle), Arc::clone(&running)]), Err(Waifu2xBusy));
        assert_eq!(release_for_delete(), Err(Waifu2xBusy));
        drop(run);
        assert_eq!(release_runtimes(&[idle, running]), Ok(()));
    }

    #[test]
    fn a_dropped_runtime_leaves_the_list() {
        let gone = Arc::downgrade(&runtime());
        drop(runtime());
        assert_eq!(gone.strong_count(), 0);
        assert!(!LIVE_RUNTIMES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().any(|known| known.ptr_eq(&gone)), "the next registration prunes it");
    }

    /// A platform without a package answers with the capability text, and nothing else is probed.
    #[test]
    fn the_probe_follows_the_capability_table() {
        assert_eq!(package_store::package().is_ok(), ms_platform::PlatformFeature::Waifu2xUpscaler.is_available());
        if package_store::package().is_err() {
            assert!(!probe_waifu2x_backend().is_available());
        }
    }
}
