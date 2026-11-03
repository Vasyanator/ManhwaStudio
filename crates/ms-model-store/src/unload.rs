/*
File: crates/ms-model-store/src/unload.rs

Purpose:
The before-delete hook of `ms_sysprobe::ai_models`: every runtime that may hold the target's files
releases them before anything is touched, and a model in use refuses the delete instead.

Key items:
- `before_delete`: the hook `JobService::global` registers. One call covers one delete, a whole
  bundle included: each model is released once, and a refusal comes before the first file changes.
- `release`: the decision, over the `ModelOwners` seam (tests use a recording fake).
- `set_waifu2x_release_hook` + `Waifu2xBusy`: how the launcher, which this crate cannot reach,
  offers its loaded library.
- `BACKEND_OWNERS`: which backend unload methods release which registry model; a test keeps it
  exhaustive over the registry.

What each owner does while a run is active, read at the source:
- sd.cpp: `SdCppService::unload` CANCELS a running generation, so `is_generating` refuses first.
- Backend, small pool (AOT, ZITS, ZITS++, LaMa, SDXL, FLUX.1 Fill, watermark): a run holds the service's `_lock` for its whole length and
  `unload` takes the same lock, so the call blocks. `UNLOAD_TIMEOUT` turns that into a refusal. The
  handler stays queued in the backend and drops the model after the run: harmless, one reload.
- Backend, large pool (FLUX klein): a handle in a session is SKIPPED, and the call answers
  `{unloaded: false}` exactly as it does with nothing loaded, so its answer says nothing.
  `large_models.status` `in_use` decides, before the call and again after it.
- Native: `reset_load_latch` waits for the engine lock and drops every engine and the runtime
  (all-or-nothing). A run that already holds its `Arc`s finishes.
- OCR engines and detectors on the backend have no unload: the delete goes ahead, and a Windows
  lock comes back as the retryable `DeleteError::InUse`. Reline likewise.
- waifu2x: the library lives in `ms-launcher`, above this crate, so the launcher registers a release
  hook (`set_waifu2x_release_hook`) when its first runtime is created. It refuses while a run holds
  the library and otherwise drops context and `Library`. No hook means no runtime was ever created
  in this process, so nothing is loaded.

Notes:
- Busy checks come before any unload, and the backend before the rest, so a refusal leaves the
  other runtimes' models loaded.
- "Backend up" is `shared_client()` connecting, not the 700 ms `health` pull: a backend deep in a
  run may miss that deadline, and "down" here means the unload is skipped. A connected backend
  that then fails or times out refuses the delete; a really dead one fails to connect on the retry.
*/

use ms_backend_ipc::protocol::{
    METHOD_INPAINT_AOT_UNLOAD, METHOD_INPAINT_FIBO2_EDIT_UNLOAD, METHOD_INPAINT_FLUX2_KLEIN_UNLOAD, METHOD_INPAINT_FLUX3_KLEIN_UNLOAD, METHOD_INPAINT_FLUX_FILL_UNLOAD,
    METHOD_INPAINT_LAMA_MPE_UNLOAD, METHOD_INPAINT_LAMA_V2_UNLOAD, METHOD_INPAINT_QWEN_IMAGE21_UNLOAD, METHOD_INPAINT_SDXL_UNLOAD, METHOD_INPAINT_ZITS_PP_UNLOAD,
    METHOD_INPAINT_ZITS_UNLOAD, METHOD_LARGE_MODELS_STATUS, METHOD_WATERMARK_UNLOAD,
};
use ms_backend_ipc::{CallError, shared_client};
use ms_local_ai::large_models::parse_pool_status;
use ms_sysprobe::ai_models::external::DeleteTarget;
use ms_sysprobe::ai_models::registry::{LeafEntry, ModelEntry, ModelRuntime, all_models};
use serde_json::{Value, json};
use std::sync::OnceLock;
use std::time::Duration;

/// Longest wait for one backend unload or status answer. An idle unload takes well under this; a
/// run holds its service lock for minutes, and the delete must refuse instead of waiting.
const UNLOAD_TIMEOUT: Duration = Duration::from_secs(10);

/// A run holds the waifu2x library, so it cannot be released now. Retryable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Waifu2xBusy;

/// Drops every loaded waifu2x library of the process, or refuses with nothing changed. Runs on the
/// deleting worker and may block for as long as a library takes to unload.
pub type Waifu2xReleaseHook = fn() -> Result<(), Waifu2xBusy>;

/// The owner of the launcher's waifu2x runtimes; set once, by the launcher.
static WAIFU2X_RELEASE_HOOK: OnceLock<Waifu2xReleaseHook> = OnceLock::new();

/// Registers the function a waifu2x delete calls first. Set once per process; a repeated call is
/// ignored, so the owner may call this whenever it creates a runtime.
pub fn set_waifu2x_release_hook(hook: Waifu2xReleaseHook) {
    WAIFU2X_RELEASE_HOOK.get_or_init(|| hook);
}

/// How the backend releases one registry model.
#[derive(Debug, Clone, Copy)]
struct BackendOwner {
    /// Registry model id.
    model: &'static str,
    /// The methods that drop it; empty: nothing can (OCR engines, detectors, Reline).
    unload: &'static [&'static str],
    /// Its handles live in the large-model pool, whose unload skips a handle in a session.
    large_pool: bool,
}

const fn owner(model: &'static str, unload: &'static [&'static str], large_pool: bool) -> BackendOwner {
    BackendOwner { model, unload, large_pool }
}

/// Every registry model the backend may read. A session of ANY large model refuses a delete of a
/// FLUX leaf: handle names are the backend's business, and the refusal is retryable.
const BACKEND_OWNERS: &[BackendOwner] = &[
    owner("manga_ocr", &[], false),
    owner("paddle_ocr", &[], false),
    owner("paddle_ocr_vl", &[], false),
    owner("baberu_ocr", &[], false),
    owner("easyocr", &[], false),
    owner("surya", &[], false),
    owner("comic_text_detector", &[], false),
    owner("reline", &[], false),
    owner("aot", &[METHOD_INPAINT_AOT_UNLOAD], false),
    owner("zits", &[METHOD_INPAINT_ZITS_UNLOAD], false),
    owner("zits_pp", &[METHOD_INPAINT_ZITS_PP_UNLOAD], false),
    owner("lama", &[METHOD_INPAINT_LAMA_V2_UNLOAD, METHOD_INPAINT_LAMA_MPE_UNLOAD], false),
    owner("sdxl", &[METHOD_INPAINT_SDXL_UNLOAD], false),
    owner("flux1_fill", &[METHOD_INPAINT_FLUX_FILL_UNLOAD], false),
    owner("watermark_removal", &[METHOD_WATERMARK_UNLOAD], false),
    owner("flux2_klein_4b", &[METHOD_INPAINT_FLUX2_KLEIN_UNLOAD], true),
    owner("flux2_klein_9b", &[METHOD_INPAINT_FLUX2_KLEIN_UNLOAD], true),
    owner("flux3_klein", &[METHOD_INPAINT_FLUX3_KLEIN_UNLOAD], true),
    owner("fibo2_edit", &[METHOD_INPAINT_FIBO2_EDIT_UNLOAD], true),
    owner("qwen_image21", &[METHOD_INPAINT_QWEN_IMAGE21_UNLOAD], true),
];

/// The runtimes as `release` needs them.
trait ModelOwners {
    /// A sd.cpp generation is in flight.
    fn sd_generating(&self) -> bool;
    /// A sd.cpp worker process is alive.
    fn sd_worker_running(&self) -> bool;
    /// Stops every sd.cpp worker.
    fn sd_unload(&self);
    /// The backend process answers its socket.
    fn backend_up(&self) -> bool;
    /// One bounded backend call with an empty request.
    fn backend_call(&self, method: &str) -> Result<Value, CallError>;
    /// Drops every native ONNX engine.
    fn native_reset(&self);
    /// Drops the launcher's waifu2x library, or says a run holds it.
    fn waifu2x_release(&self) -> Result<(), Waifu2xBusy>;
}

/// The real runtimes.
struct RealOwners;

impl ModelOwners for RealOwners {
    fn sd_generating(&self) -> bool {
        ms_sdcpp::service().is_generating()
    }

    fn sd_worker_running(&self) -> bool {
        ms_sdcpp::service().is_worker_running()
    }

    fn sd_unload(&self) {
        ms_sdcpp::service().unload();
    }

    fn backend_up(&self) -> bool {
        shared_client().is_ok()
    }

    fn backend_call(&self, method: &str) -> Result<Value, CallError> {
        let client = shared_client().map_err(CallError::Transport)?;
        client.call(method, json!({}), &[], UNLOAD_TIMEOUT).map(|(header, _blob)| header)
    }

    fn native_reset(&self) {
        ms_native_runtime::reset_load_latch();
    }

    fn waifu2x_release(&self) -> Result<(), Waifu2xBusy> {
        WAIFU2X_RELEASE_HOOK.get().map_or(Ok(()), |release| release())
    }
}

/// The hook: releases `target` from every runtime that may hold it. Blocking, on the delete job.
///
/// # Errors
/// The localized reason; nothing was deleted then.
pub(crate) fn before_delete(target: &DeleteTarget<'_>) -> Result<(), String> {
    let ids: Vec<&str> = match target {
        DeleteTarget::Pinned(specs) => specs.iter().map(|spec| spec.id).collect(),
        DeleteTarget::MainRepo(entry) => vec![entry.id],
        // One leaf each; a Reline checkpoint is named by its store, the leaf's runtimes are the
        // same for every file in it.
        DeleteTarget::Reline(_) => vec!["reline"],
        DeleteTarget::Waifu2x => vec!["waifu2x"],
    };
    release(&ids, &RealOwners)
}

/// The model and leaf of a registry leaf id.
fn find_leaf(id: &str) -> Option<(&'static ModelEntry, &'static LeafEntry)> {
    all_models().iter().find_map(|model| model.parts.iter().flat_map(|part| part.leaves).find(|leaf| leaf.id == id).map(|leaf| (model, leaf)))
}

/// The refusal of a model in use.
fn busy_text(name: &str) -> String {
    tf!("settings.models.job.unload_busy_error", name = name)
}

/// The refusal of an owner that failed; `detail` goes to the log only.
fn failed_text(name: &str, detail: &str) -> String {
    ms_log::runtime_log::log_error(format!("[model-job] unloading '{name}' failed: {detail}"));
    tf!("settings.models.job.unload_failed_error", name = name)
}

/// Whether any large-model handle is in a session.
fn large_pool_in_use(name: &str, owners: &dyn ModelOwners) -> Result<bool, String> {
    let header = owners.backend_call(METHOD_LARGE_MODELS_STATUS).map_err(|err| failed_text(name, &err.to_string()))?;
    let status = parse_pool_status(&header["large_models"], &header["limits"]).map_err(|err| failed_text(name, &format!("{err:?}")))?;
    Ok(status.entries.iter().any(|entry| entry.in_use))
}

/// Asks the backend to release `owner`'s model.
fn release_from_backend(name: &str, owner: &BackendOwner, owners: &dyn ModelOwners) -> Result<(), String> {
    if owner.unload.is_empty() || !owners.backend_up() {
        return Ok(());
    }
    if owner.large_pool && large_pool_in_use(name, owners)? {
        return Err(busy_text(name));
    }
    for method in owner.unload {
        match owners.backend_call(method) {
            Ok(_answer) => {}
            // No answer in time: a run holds the service lock.
            Err(CallError::Transport(detail)) => {
                ms_log::runtime_log::log_warn(format!("[model-job] '{method}' of '{name}' did not answer: {detail}"));
                return Err(busy_text(name));
            }
            Err(err @ (CallError::Error(_) | CallError::Interrupted(_))) => return Err(failed_text(name, &err.to_string())),
        }
    }
    // A session that started between the check and the unload was skipped by it.
    if owner.large_pool && large_pool_in_use(name, owners)? {
        return Err(busy_text(name));
    }
    Ok(())
}

/// Releases the leaves `ids`, one delete's worth, from their runtimes, or says why it cannot. Each
/// runtime and each backend model is released once, however many leaves read it.
fn release(ids: &[&str], owners: &dyn ModelOwners) -> Result<(), String> {
    let mut targets = Vec::with_capacity(ids.len());
    for id in ids {
        let Some(target) = find_leaf(id) else {
            // Nobody can tell who holds it, so it is not ours to delete.
            return Err(failed_text(id, "the id is not a registry leaf"));
        };
        targets.push(target);
    }
    // The name of the first model `runtime` reads; `None`: no leaf of this delete is on it.
    let reading = |runtime: ModelRuntime| targets.iter().find(|(_model, leaf)| leaf.runtimes.contains(&runtime)).map(|(model, _leaf)| crate::display::model_display_name(model));
    if let Some(name) = reading(ModelRuntime::Waifu2xNcnn)
        && owners.waifu2x_release().is_err()
    {
        return Err(busy_text(&name));
    }
    if let Some(name) = reading(ModelRuntime::SdCpp)
        && owners.sd_generating()
    {
        return Err(busy_text(&name));
    }
    let mut released: Vec<&str> = Vec::with_capacity(targets.len());
    for (model, leaf) in &targets {
        if !leaf.runtimes.contains(&ModelRuntime::PythonBackend) || released.contains(&model.id) {
            continue;
        }
        released.push(model.id);
        let name = crate::display::model_display_name(model);
        let Some(owner) = BACKEND_OWNERS.iter().find(|owner| owner.model == model.id) else {
            return Err(failed_text(&name, "no backend owner row for this model"));
        };
        release_from_backend(&name, owner, owners)?;
    }
    if let Some(name) = reading(ModelRuntime::SdCpp)
        && owners.sd_worker_running()
    {
        owners.sd_unload();
        // `unload` only logs a worker it could not stop.
        if owners.sd_worker_running() {
            return Err(failed_text(&name, "a sd.cpp worker is still running"));
        }
    }
    if reading(ModelRuntime::NativeOnnx).is_some() {
        owners.native_reset();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ms_sysprobe::ai_models::registry::all_leaves;
    use std::cell::{Cell, RefCell};

    /// Records every action; answers per field.
    #[derive(Default)]
    struct FakeOwners {
        generating: bool,
        worker: Cell<bool>,
        worker_survives: bool,
        down: bool,
        in_use: Cell<bool>,
        /// `in_use` turns on after the first unload call.
        session_starts_during_unload: bool,
        unload_error: Option<fn() -> CallError>,
        waifu2x_busy: bool,
        calls: RefCell<Vec<String>>,
    }

    impl ModelOwners for FakeOwners {
        fn sd_generating(&self) -> bool {
            self.generating
        }

        fn sd_worker_running(&self) -> bool {
            self.worker.get()
        }

        fn sd_unload(&self) {
            self.calls.borrow_mut().push("sd_unload".to_owned());
            self.worker.set(self.worker_survives);
        }

        fn backend_up(&self) -> bool {
            !self.down
        }

        fn backend_call(&self, method: &str) -> Result<Value, CallError> {
            if method == METHOD_LARGE_MODELS_STATUS {
                let entry = json!({
                    "model": "flux2_klein", "key": "k", "format": null, "device": null, "vram_step": null, "ram_step": null,
                    "device_bytes": 0, "host_bytes": 0, "in_use": self.in_use.get(), "degraded": false, "degrade_reason": null, "components": {}
                });
                return Ok(json!({ "large_models": [entry], "limits": { "vram_cap": null, "ram_cap": null } }));
            }
            self.calls.borrow_mut().push(method.to_owned());
            if self.session_starts_during_unload {
                self.in_use.set(true);
            }
            self.unload_error.map_or(Ok(json!({ "unloaded": false })), |error| Err(error()))
        }

        fn native_reset(&self) {
            self.calls.borrow_mut().push("native_reset".to_owned());
        }

        fn waifu2x_release(&self) -> Result<(), Waifu2xBusy> {
            self.calls.borrow_mut().push("waifu2x_release".to_owned());
            if self.waifu2x_busy { Err(Waifu2xBusy) } else { Ok(()) }
        }
    }

    /// A pinned leaf read by the backend and sd.cpp.
    fn flux_leaf() -> &'static str {
        all_leaves().find(|leaf| leaf.runtimes.contains(&ModelRuntime::SdCpp) && leaf.runtimes.contains(&ModelRuntime::PythonBackend)).expect("a FLUX leaf").id
    }

    fn calls(owners: &FakeOwners) -> Vec<String> {
        owners.calls.borrow().clone()
    }

    /// The table cannot silently miss a model: a new backend model must say how it is released.
    #[test]
    fn every_backend_model_has_exactly_one_owner_row_and_every_row_a_model() {
        for model in all_models() {
            let backend = model.parts.iter().flat_map(|part| part.leaves).any(|leaf| leaf.runtimes.contains(&ModelRuntime::PythonBackend));
            let rows = BACKEND_OWNERS.iter().filter(|owner| owner.model == model.id).count();
            assert_eq!(rows, usize::from(backend), "{}", model.id);
        }
        for owner in BACKEND_OWNERS {
            assert!(all_models().iter().any(|model| model.id == owner.model), "{}", owner.model);
        }
    }

    /// ZITS and ZITS++ are small-pool services, each dropped through its own method.
    #[test]
    fn the_zits_models_unload_through_their_own_method_in_the_small_pool() {
        for (model, method) in [("zits", METHOD_INPAINT_ZITS_UNLOAD), ("zits_pp", METHOD_INPAINT_ZITS_PP_UNLOAD)] {
            let row = BACKEND_OWNERS.iter().find(|owner| owner.model == model).expect("an owner row");
            assert_eq!(row.unload, [method]);
            assert!(!row.large_pool, "{model}");
        }
    }

    /// The two edit models sit in the large pool and each drops through its own method.
    #[test]
    fn the_edit_models_unload_through_their_own_method_in_the_large_pool() {
        for (model, method) in [("fibo2_edit", METHOD_INPAINT_FIBO2_EDIT_UNLOAD), ("qwen_image21", METHOD_INPAINT_QWEN_IMAGE21_UNLOAD)] {
            let row = BACKEND_OWNERS.iter().find(|owner| owner.model == model).expect("an owner row");
            assert_eq!(row.unload, [method]);
            assert!(row.large_pool, "{model}");
        }
    }

    #[test]
    fn a_running_generation_refuses_before_anything_unloads() {
        let owners = FakeOwners { generating: true, ..FakeOwners::default() };
        owners.worker.set(true);
        assert!(release(&[flux_leaf()], &owners).is_err());
        assert!(calls(&owners).is_empty(), "{:?}", calls(&owners));
    }

    #[test]
    fn a_large_model_session_refuses_before_the_unload_call() {
        let owners = FakeOwners::default();
        owners.in_use.set(true);
        owners.worker.set(true);
        assert!(release(&[flux_leaf()], &owners).is_err());
        assert!(calls(&owners).is_empty(), "{:?}", calls(&owners));
    }

    /// `{unloaded: false}` also answers a skipped handle, so the pool is asked again afterwards.
    #[test]
    fn a_session_that_started_during_the_unload_refuses_too() {
        let owners = FakeOwners { session_starts_during_unload: true, ..FakeOwners::default() };
        owners.worker.set(true);
        assert!(release(&[flux_leaf()], &owners).is_err());
        assert!(!calls(&owners).contains(&"sd_unload".to_owned()), "the other runtime keeps its model");
    }

    /// A small-pool run holds the service lock, so the call times out; a backend error is a
    /// refusal as well.
    #[test]
    fn an_unanswered_or_failed_unload_refuses_and_stops() {
        for error in [(|| CallError::Transport("timeout".to_owned())) as fn() -> CallError, || CallError::Error("boom".to_owned())] {
            let owners = FakeOwners { unload_error: Some(error), ..FakeOwners::default() };
            assert!(release(&["sdxl_inpaint_0_1_fp16"], &owners).is_err());
        }
        let owners = FakeOwners { unload_error: Some(|| CallError::Transport("timeout".to_owned())), ..FakeOwners::default() };
        assert!(release(&["lama_best"], &owners).is_err());
        assert_eq!(calls(&owners), [METHOD_INPAINT_LAMA_V2_UNLOAD], "the second method is not called after a refusal");
    }

    #[test]
    fn an_idle_flux_leaf_is_released_from_the_backend_then_sd_cpp() {
        let owners = FakeOwners::default();
        owners.worker.set(true);
        assert_eq!(release(&[flux_leaf()], &owners), Ok(()));
        let called = calls(&owners);
        assert_eq!(called.len(), 2, "{called:?}");
        assert!(called[0].starts_with("inpaint.flux"), "{called:?}");
        assert_eq!(called[1], "sd_unload");
    }

    #[test]
    fn a_stopped_worker_is_not_touched_and_a_surviving_one_refuses() {
        let idle = FakeOwners::default();
        assert_eq!(release(&[flux_leaf()], &idle), Ok(()));
        assert!(!calls(&idle).contains(&"sd_unload".to_owned()));

        let stuck = FakeOwners { worker_survives: true, ..FakeOwners::default() };
        stuck.worker.set(true);
        assert!(release(&[flux_leaf()], &stuck).is_err());
    }

    /// A backend that is down holds nothing: the delete goes ahead without a call.
    #[test]
    fn a_backend_that_is_down_is_skipped() {
        let owners = FakeOwners { down: true, ..FakeOwners::default() };
        assert_eq!(release(&["lama_best"], &owners), Ok(()));
        assert!(calls(&owners).is_empty());
    }

    /// Native leaves reset the native runtime; a model the backend cannot unload makes no call.
    #[test]
    fn a_native_leaf_resets_the_runtime_and_ocr_has_no_backend_call() {
        let owners = FakeOwners::default();
        assert_eq!(release(&["manga_base_onnx"], &owners), Ok(()));
        assert_eq!(calls(&owners), ["native_reset"]);
    }

    #[test]
    fn an_id_outside_the_registry_is_refused() {
        let owners = FakeOwners::default();
        assert!(release(&["no_such_leaf"], &owners).is_err());
        assert!(calls(&owners).is_empty());
    }

    /// A bundle refuses before its first leaf is released, and a model is released once.
    #[test]
    fn a_bundle_is_checked_whole_and_each_model_is_released_once() {
        let owners = FakeOwners::default();
        assert!(release(&["lama_best", "no_such_leaf"], &owners).is_err());
        assert!(calls(&owners).is_empty(), "{:?}", calls(&owners));

        let lama = all_models().iter().find(|model| model.id == "lama").expect("the LaMa model");
        let leaves: Vec<&str> = lama.parts.iter().flat_map(|part| part.leaves).map(|leaf| leaf.id).collect();
        assert!(leaves.len() > 1, "{leaves:?}");
        assert_eq!(release(&leaves, &owners), Ok(()));
        assert_eq!(calls(&owners), [METHOD_INPAINT_LAMA_V2_UNLOAD, METHOD_INPAINT_LAMA_MPE_UNLOAD]);
    }

    /// The launcher's owner is asked first; a run keeps the library, and the delete stops here.
    #[test]
    fn waifu2x_is_released_by_its_owner_and_a_run_refuses_the_delete() {
        let idle = FakeOwners::default();
        assert_eq!(release(&["waifu2x"], &idle), Ok(()));
        assert_eq!(calls(&idle), ["waifu2x_release"]);

        let busy = FakeOwners { waifu2x_busy: true, ..FakeOwners::default() };
        assert!(release(&["waifu2x"], &busy).is_err());
        assert_eq!(calls(&busy), ["waifu2x_release"]);
    }

    /// No other model reaches the launcher's owner.
    #[test]
    fn a_leaf_of_another_runtime_never_asks_the_waifu2x_owner() {
        let owners = FakeOwners { waifu2x_busy: true, ..FakeOwners::default() };
        assert_eq!(release(&["lama_best"], &owners), Ok(()));
        assert!(!calls(&owners).contains(&"waifu2x_release".to_owned()));
    }
}
