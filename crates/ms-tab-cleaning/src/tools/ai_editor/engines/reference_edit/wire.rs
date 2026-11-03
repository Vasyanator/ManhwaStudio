/*
File: cleaning/tools/ai_editor/engines/reference_edit/wire.rs

Purpose:
The backend calls of the reference-edit engine, named by the descriptor: the region-edit run
itself with its request packing and answer validation, the `.status` query, `.unload`, and the engine's
bindings of the shared prompt-cache jobs (its `.prompt_cache.*` method family and header).

Main responsibilities:
- pack one run (`ref_edit_run_request`): header `{image_len, mask_len, reference_lens, params}`
  and the blob `region.png ++ mask.png ++ ref_0.png ++ …`, whose lengths sum EXACTLY to it;
- run it streaming on a worker (`run_ref_edit`), publishing progress frames under the
  run's generation and clearing the bar on every exit;
- validate the answer (`parse_ref_edit_run_answer`): the declared `image_len` with STRICT
  equality, a PNG of exactly the region size, the echoed `seed`, the degraded steps, the
  optional `ring_box`. The PNG is the RAW model output (protocol 17); the host post-processes
  it with the run's mask;
- turn a `ring_box` into the run's colour-match sample mask (`ring_sample_mask`);
- ask `.status` (`fetch_ref_edit_status`, recording the prompt the question carried) and
  `.unload` (`unload_ref_edit`);
- build the `.prompt_cache.*` header (`ref_edit_prompt_cache_header`); the methods are the
  descriptor's `PromptLibraryCaps` and the calls themselves the shared `PromptCacheController`'s.

Key structures:
- `RefEditRunInput`, `RefEditRunAnswer`, `RefEditRunOutcome`, `RefEditApplied`

Key functions:
- `ref_edit_run_request()`, `run_ref_edit()`, `parse_ref_edit_run_answer()`,
  `fetch_ref_edit_status()`, `unload_ref_edit()`, `ref_edit_prompt_cache_header()`

Notes:
Every function that calls the backend runs on a WORKER thread. The wire contract is
`modules/ai_backend/ipc/PROTOCOL.md` §5.4 «FLUX.3 klein region editing» (v15; GGUF formats v24); the Python
split is `_split_request_blob` in `modules/ai_backend/ipc/handlers/flux3_klein.py`, so a change
of the blob layout is a protocol change.
*/

use super::*;

/// The pixels of one run, moved onto the worker as one value.
///
/// `region`, `mask` and the optional `marks_reference` all describe `size`; `whole_region` is
/// the mode `mask_for_run` derived for exactly that `mask`. `references` are the user's extra
/// reference PNGs in order; the marks reference, when present, is sent after them.
pub(super) struct RefEditRunInput {
    pub(super) region: egui::ColorImage,
    pub(super) mask: Vec<u8>,
    pub(super) whole_region: bool,
    pub(super) size: [usize; 2],
    pub(super) references: Vec<Arc<Vec<u8>>>,
    pub(super) marks_reference: Option<egui::ColorImage>,
}

/// What the backend applied, as the answer's `applied` object reports it (validated by
/// `parse_ref_edit_answer_fields`). Logged, never
/// written back: every one of these is the user's choice (or the backend's resolution of
/// «auto»), not a recovery to remember.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct RefEditApplied {
    pub(super) format: String,
    pub(super) compute_path: String,
    pub(super) encoder_mode: String,
    pub(super) ae_dtype: String,
}

/// One validated success reply ([`parse_ref_edit_run_answer`]).
pub(super) struct RefEditRunAnswer {
    /// The RAW generated region (no feather, no colour match), exactly the requested size.
    pub(super) image: egui::ColorImage,
    /// The seed the run used (drawn by the backend when none was pinned).
    pub(super) seed: u64,
    /// The steps it ran.
    pub(super) steps: u64,
    pub(super) applied: RefEditApplied,
    /// Present when the backend had to degrade the step pair to finish.
    pub(super) degraded: Option<RunDegraded>,
    /// The ring the backend drew on the region, `[x0, y0, x1, y1]` with exclusive ends, inside
    /// the frame (Qwen, see [`ring_sample_mask`]); `None` for a run without one.
    pub(super) ring_box: Option<[usize; 4]>,
}

/// One finished run: the reply plus the run facts the host post-processes its raw image with
/// (`RawRegionResult`), moved back from the worker's `RefEditRunInput`.
pub(super) struct RefEditRunOutcome {
    pub(super) answer: RefEditRunAnswer,
    /// The L8 mask the run sent (`mask_for_run`'s output), `size` bytes.
    pub(super) mask: Vec<u8>,
    /// The run regenerated the whole region: the host colour-matches it against the region's
    /// edge band instead of a ring (`ms_region_postprocess::ColourReference::EdgeBand`).
    pub(super) whole_region: bool,
}

/// Builds the run request: its header and the one blob it describes.
///
/// The blob is `region_png ++ mask_png ++ references[0] ++ …`; `reference_lens` lists every
/// reference's length in that order (empty = no references), so the backend can split the blob
/// with STRICT equality and refuses any request whose lengths do not sum to it.
#[must_use]
pub(super) fn ref_edit_run_request(region_png: &[u8], mask_png: &[u8], references: &[&[u8]], params: Value) -> (Value, Vec<u8>) {
    let total = region_png.len() + mask_png.len() + references.iter().map(|reference| reference.len()).sum::<usize>();
    let mut blob = Vec::with_capacity(total);
    blob.extend_from_slice(region_png);
    blob.extend_from_slice(mask_png);
    for reference in references {
        blob.extend_from_slice(reference);
    }
    let header = json!({
        "image_len": region_png.len(),
        "mask_len": mask_png.len(),
        "reference_lens": references.iter().map(|reference| reference.len()).collect::<Vec<_>>(),
        "params": params,
    });
    (header, blob)
}

/// Runs one region edit and returns the RAW generated region with the run's mask and mode.
///
/// `settings` must already be `normalized()`. `claim` is the progress claim taken on the GUI
/// thread by `start`: every write is dropped once a cancel retired its generation, the request
/// id goes to its control (a cancel that came first is sent the moment the id exists), and the
/// bar is cleared on EVERY exit, the early refusals included.
///
/// # Errors
/// A user-facing message: the sizes disagree, the region breaks the size rule, a PNG cannot be
/// encoded, the backend refused or is unreachable, or the answer is malformed
/// ([`parse_ref_edit_run_answer`]).
pub(super) fn run_ref_edit(
    desc: &EngineDescriptor,
    input: RefEditRunInput,
    settings: &RefEditSettings,
    progress: &Arc<Mutex<EngineProgress>>,
    claim: &ProgressClaim,
) -> Result<RefEditRunOutcome, String> {
    let answer = run_ref_edit_pass(desc, &input, settings, progress, claim);
    update_progress(progress, claim.generation, |state| state.active = false);
    answer.map(|answer| RefEditRunOutcome { answer, mask: input.mask, whole_region: input.whole_region })
}

/// The body of [`run_ref_edit`] without the bar bookkeeping; split so no early return can
/// leave the bar raised.
fn run_ref_edit_pass(
    desc: &EngineDescriptor,
    input: &RefEditRunInput,
    settings: &RefEditSettings,
    progress: &Arc<Mutex<EngineProgress>>,
    claim: &ProgressClaim,
) -> Result<RefEditRunAnswer, String> {
    let RefEditRunInput { region, mask, whole_region, size, references, marks_reference } = input;
    let [width, height] = *size;
    if region.size != *size || mask.len() != width.saturating_mul(height) || marks_reference.as_ref().is_some_and(|marks| marks.size != *size) {
        return Err(t!("cleaning.inpaint.size_mismatch_error").to_string());
    }
    // Re-checked on the worker against the one authority (`check_size`), not only by the frame.
    if let Some(reason) = region_size_refusal(width, height, &desc.frame) {
        return Err(reason);
    }
    // `mask_for_run` never yields an all-zero mask (an empty layer becomes the solid one of
    // the whole-region mode); kept because this validates what it is handed, and the backend
    // refuses an all-zero mask with a protocol message.
    if !mask.iter().any(|value| *value > 0) {
        return Err(t!("cleaning.tools.reference_edit.empty_mask_error").to_string());
    }
    if references.len() + usize::from(marks_reference.is_some()) > desc.max_extra_references {
        return Err(tf!("cleaning.tools.reference_edit.too_many_references_error", max = desc.max_extra_references));
    }
    let region_png = encode_color_image_png_rgba(region)?;
    let mask_png = encode_mask_png_l8(mask, width, height)?;
    let marks_png = marks_reference.as_ref().map(encode_color_image_png_rgba).transpose()?;
    let mut reference_pngs: Vec<&[u8]> = references.iter().map(|png| png.as_slice()).collect();
    if let Some(marks_png) = marks_png.as_deref() {
        reference_pngs.push(marks_png);
    }
    let (header, blob) = ref_edit_run_request(&region_png, &mask_png, &reference_pngs, settings.to_params(desc, *whole_region));
    let (answer, out_bytes) = stream_call(
        desc.methods.run,
        header,
        &blob,
        REF_EDIT_RUN_TIMEOUT,
        |id| claim.publish_request_id(id),
        |frame| publish_progress_frame(progress, claim.generation, frame),
    )?;
    parse_ref_edit_run_answer(desc, &answer, &out_bytes, *size)
}

/// Validates a run answer against the region `size` it was asked for — STRICTLY, against the
/// v15 success reply (`PROTOCOL.md` §5.4; built by the backend's `region.edit_region_bytes`).
///
/// `image_len` must equal the blob length exactly and the PNG must be exactly `size` (the
/// backend never resizes). Every other field the reply is required to carry is checked for
/// presence and type: `seed`, `steps` (inside the [`StepPolicy`]), `width` / `height` (= `size`),
/// `text_tokens`, `applied` (`format` — a DiT id of the descriptor, a GGUF one since protocol
/// 24 —, `fp8_compute` — a concrete path for fp8r, `null` otherwise —, `compute_path` — `gguf`
/// exactly for a GGUF format —, `encoder_mode` — one of `answer_encoder_modes` —, `ae_dtype`, each
/// a known value), the four step ids,
/// `degraded` and `degrade_reason` (string or `null`). A reply that misses one is a backend
/// out of step with this build, reported as such rather than as a successful run with an
/// unknown seed.
///
/// # Errors
/// A user-facing message for an empty blob, a missing or disagreeing `image_len`, an
/// undecodable PNG or one of another size, or a malformed required field (named, and logged).
pub(super) fn parse_ref_edit_run_answer(desc: &EngineDescriptor, header: &Value, blob: &[u8], size: [usize; 2]) -> Result<RefEditRunAnswer, String> {
    if blob.is_empty() {
        return Err(t!("cleaning.inpaint.no_png_result_error").to_string());
    }
    let declared = header
        .get("image_len")
        .and_then(Value::as_u64)
        .and_then(|declared| usize::try_from(declared).ok())
        .ok_or_else(|| t!("cleaning.inpaint.no_png_result_error").to_string())?;
    if declared != blob.len() {
        return Err(tf!("cleaning.tools.reference_edit.blob_length_error", declared = declared, actual = blob.len()));
    }
    let fields = parse_ref_edit_answer_fields(desc, header, size).map_err(|field| {
        ms_log::runtime_log::log_warn(format!("[cleaning] {} run answer refused: field `{field}` is missing or malformed; header: {header}", desc.log_label));
        tf!("cleaning.tools.reference_edit.malformed_answer_error", field = field)
    })?;
    let rgba = image::load_from_memory(blob).map_err(|err| tf!("cleaning.inpaint.corrupt_png_error", err = err))?.to_rgba8();
    let out = [usize::try_from(rgba.width()).unwrap_or(usize::MAX), usize::try_from(rgba.height()).unwrap_or(usize::MAX)];
    if out != size {
        return Err(tf!("cleaning.inpaint.unexpected_size_error", out_w = out[0], out_h = out[1], width = size[0], height = size[1]));
    }
    let RefEditAnswerFields { seed, steps, applied, ring_box } = fields;
    Ok(RefEditRunAnswer {
        image: egui::ColorImage::from_rgba_unmultiplied(out, rgba.as_raw()),
        seed,
        steps,
        applied,
        degraded: parse_degraded(header),
        ring_box,
    })
}

/// The required header fields of a success reply, validated.
pub(super) struct RefEditAnswerFields {
    seed: u64,
    steps: u64,
    applied: RefEditApplied,
    ring_box: Option<[usize; 4]>,
}

/// Reads the optional `ring_box` of a success reply: absent and `null` both mean no ring.
///
/// # Errors
/// `"ring_box"` for anything but four unsigned integers forming a non-empty box inside `size`.
fn parse_ring_box(header: &Value, size: [usize; 2]) -> Result<Option<[usize; 4]>, &'static str> {
    let Some(value) = header.get("ring_box").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let corner = |index: usize| value.get(index).and_then(Value::as_u64).and_then(|side| usize::try_from(side).ok()).ok_or("ring_box");
    if value.as_array().map(Vec::len) != Some(4) {
        return Err("ring_box");
    }
    let ring = [corner(0)?, corner(1)?, corner(2)?, corner(3)?];
    let [x0, y0, x1, y1] = ring;
    if x0 < x1 && x1 <= size[0] && y0 < y1 && y1 <= size[1] { Ok(Some(ring)) } else { Err("ring_box") }
}

/// The colour-match sample mask of a run whose backend drew a ring: `mask` with the whole
/// `ring_box` set. The model may leave the ring in its answer, and the global fit and the local
/// target read the pixels OUTSIDE the sample mask, where the reference has no ring. Marking the
/// box takes it out of both. The box comes from the backend, the one owner of the ring's geometry.
///
/// The sample mask is a partition, not an exclusion: the local match reads its CURRENT colour
/// INSIDE it, so ring pixels stay among those samples, as outliers of a robust mode. The engine's
/// tests pin what that leaves: nothing at the default settings, one level at full strength.
///
/// `ring_box` is `parse_ring_box`'s, so it lies inside `size`; `mask` holds `size` bytes (a
/// shorter one is the host's refusal, `postprocess::check`).
pub(super) fn ring_sample_mask(mask: &[u8], size: [usize; 2], ring_box: [usize; 4]) -> Vec<u8> {
    let [x0, y0, x1, y1] = ring_box;
    let mut sample_mask = mask.to_vec();
    for row in sample_mask.chunks_exact_mut(size[0]).take(y1).skip(y0) {
        row[x0..x1].fill(255);
    }
    sample_mask
}

/// Checks every required field of a success reply (see [`parse_ref_edit_run_answer`]).
///
/// # Errors
/// The wire name of the first field that is missing, of the wrong type or out of its value set.
pub(super) fn parse_ref_edit_answer_fields(desc: &EngineDescriptor, header: &Value, size: [usize; 2]) -> Result<RefEditAnswerFields, &'static str> {
    let uint = |name: &'static str| header.get(name).and_then(Value::as_u64).ok_or(name);
    let seed = uint("seed")?;
    let steps = uint("steps")?;
    if !(u64::from(desc.steps.min)..=u64::from(desc.steps.max)).contains(&steps) {
        return Err("steps");
    }
    for (name, expected) in [("width", size[0]), ("height", size[1])] {
        if usize::try_from(uint(name)?).ok() != Some(expected) {
            return Err(name);
        }
    }
    uint("text_tokens")?;
    let applied = header.get("applied").and_then(Value::as_object).ok_or("applied")?;
    let text = |name: &'static str, allowed: &[&str]| {
        applied.get(name).and_then(Value::as_str).filter(|value| allowed.contains(value)).map(str::to_string).ok_or(name)
    };
    // `format` is the DiT id that ran: one the descriptor offers (natives and GGUF ids since
    // protocol 24); a GGUF DiT computes through `gguf`, a native one never does.
    let format = applied.get("format").and_then(Value::as_str).and_then(|format| desc.dit_choice(format)).ok_or("format")?;
    let compute_path = text("compute_path", &["native", "scaled_mm", "dequant", "gguf"])?;
    if (compute_path == "gguf") != format.is_gguf() {
        return Err("compute_path");
    }
    let format = format.wire.to_string();
    let encoder_mode = text("encoder_mode", desc.answer_encoder_modes)?;
    let ae_dtype = text("ae_dtype", &["float32", "bfloat16"])?;
    // fp8r reports its concrete path, every other format `null`.
    let fp8_ok = match applied.get("fp8_compute") {
        Some(Value::Null) => format != REF_EDIT_FP8_FORMAT,
        Some(Value::String(path)) => format == REF_EDIT_FP8_FORMAT && matches!(path.as_str(), "scaled_mm" | "dequant"),
        Some(_) | None => false,
    };
    if !fp8_ok {
        return Err("applied.fp8_compute");
    }
    let vram = |name: &'static str, effective: bool| {
        header.get(name).and_then(Value::as_str).and_then(VramStep::from_wire).filter(|step| !(effective && *step == VramStep::Auto)).ok_or(name)
    };
    let ram = |name: &'static str, effective: bool| {
        header.get(name).and_then(Value::as_str).and_then(RamStep::from_wire).filter(|step| !(effective && *step == RamStep::Auto)).ok_or(name)
    };
    vram("vram_step", false)?;
    ram("ram_step", false)?;
    vram("vram_step_effective", true)?;
    ram("ram_step_effective", true)?;
    header.get("degraded").and_then(Value::as_bool).ok_or("degraded")?;
    if !matches!(header.get("degrade_reason"), Some(Value::Null | Value::String(_))) {
        return Err("degrade_reason");
    }
    let ring_box = parse_ring_box(header, size)?;
    Ok(RefEditAnswerFields { seed, steps, applied: RefEditApplied { format, compute_path, encoder_mode, ae_dtype }, ring_box })
}

/// Asks `.status` about `params` (normalized; their `source_root` is the package root the
/// answer describes). Worker threads only.
///
/// The answer's `prompt_cached` is about the prompt that travelled (`params.prompt`, already
/// trimmed), so that prompt is recorded with it (`RefEditStatus::prompt_cache_asked_about`).
///
/// # Errors
/// The user-facing message of a refused or unreachable call.
pub(super) fn fetch_ref_edit_status(desc: &EngineDescriptor, params: Value) -> Result<RefEditStatus, String> {
    let asked_about = params.get("prompt").and_then(Value::as_str).map(str::to_string);
    let client = backend_ipc::shared_client().map_err(|_| ai_backend_offline_error().to_string())?;
    let (header, _blob) = client
        .call(desc.methods.status, json!({ "params": params }), &[], REF_EDIT_QUERY_TIMEOUT)
        .map_err(map_call_error)?;
    Ok(RefEditStatus { prompt_cache_asked_about: asked_about, ..parse_ref_edit_status(&header) })
}

/// Builds the request header of a prompt-cache call from `settings` (which must already be
/// `normalized()`): their `params` (root, encoder format and candidates, «через энкодер» switches, prompt,
/// library id, precision order) plus the operation's own fields BESIDE them
/// (`prompt_cache_header`: `name`, `file`, `path`), the FLUX.2 klein shape.
#[must_use]
pub(super) fn ref_edit_prompt_cache_header(desc: &EngineDescriptor, settings: &RefEditSettings, extra: &[(&str, Value)]) -> Value {
    // `whole_region = false` as on every other query path: a prompt-cache call carries no mask.
    prompt_cache_header(settings.to_params(desc, false), extra)
}

/// Releases the model's resident weights. Returns whether anything was unloaded. Worker
/// threads only.
///
/// # Errors
/// The user-facing message of a refused or unreachable call.
pub(super) fn unload_ref_edit(desc: &EngineDescriptor) -> Result<bool, String> {
    let client = backend_ipc::shared_client().map_err(|_| ai_backend_offline_error().to_string())?;
    let (header, _blob) = client
        .call(desc.methods.unload, json!({}), &[], REF_EDIT_QUERY_TIMEOUT)
        .map_err(map_call_error)?;
    Ok(header.get("unloaded").and_then(Value::as_bool).unwrap_or(false))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A prompt-cache header carries the normalized params (library id, precision order,
    /// encoder, prompt) and the operation's fields beside them, where the backend reads them.
    #[test]
    fn prompt_cache_headers_carry_the_params_and_the_operation_fields() {
        let settings = RefEditSettings { prompt: "  remove the sfx ".to_string(), text_encoder_format: "q8_0".to_string(), ..RefEditSettings::default() }.normalized(&FLUX3);
        let plain = ref_edit_prompt_cache_header(&FLUX3, &settings, &[]);
        assert_eq!(plain["params"]["prompt"], json!("remove the sfx"));
        assert_eq!(plain["params"]["prompt_library"], json!("flux3_klein"));
        assert_eq!(plain["params"]["text_encoder_format"], json!("q8_0"));
        assert_eq!((plain["params"]["region_to_encoder"].clone(), plain["params"]["references_to_encoder"].clone()), (json!(false), json!(false)), "no image in the encoder: the library serves it");
        assert!(plain["params"].get("encoder_mode").is_none(), "protocol 28 retired the field");
        let named = ref_edit_prompt_cache_header(&FLUX3, &settings, &[("name", json!("sfx"))]);
        assert_eq!(named["name"], json!("sfx"));
        assert!(named["params"].get("name").is_none());
        let exported = ref_edit_prompt_cache_header(&FLUX3, &settings, &[("file", json!("a.msprompt")), ("path", json!("/tmp/a.msprompt"))]);
        assert_eq!((exported["file"].clone(), exported["path"].clone()), (json!("a.msprompt"), json!("/tmp/a.msprompt")));
        assert_eq!(flux3_prompt_methods().build, "inpaint.flux3_klein.prompt_cache.build");
        assert_eq!(flux3_prompt_methods().list, "inpaint.flux3_klein.prompt_cache.list");
        assert_eq!(flux3_prompt_methods().export, "inpaint.flux3_klein.prompt_cache.export");
        assert_eq!(flux3_prompt_methods().import, "inpaint.flux3_klein.prompt_cache.import");
    }

    /// The declared lengths cover the blob exactly and in order — the backend splits it with
    /// strict equality.
    #[test]
    fn the_request_names_every_segment_in_order() {
        let (header, blob) = ref_edit_run_request(b"REGION", b"MASK", &[b"R1", b"REF2"], json!({ "steps": 16 }));
        assert_eq!(blob, b"REGIONMASKR1REF2");
        assert_eq!(header["image_len"], json!(6));
        assert_eq!(header["mask_len"], json!(4));
        assert_eq!(header["reference_lens"], json!([2, 4]));
        assert_eq!(header["params"]["steps"], json!(16));
        let declared: u64 = header["image_len"].as_u64().unwrap_or(0)
            + header["mask_len"].as_u64().unwrap_or(0)
            + header["reference_lens"].as_array().map_or(0, |lens| lens.iter().filter_map(Value::as_u64).sum());
        assert_eq!(usize::try_from(declared).ok(), Some(blob.len()));
        let (bare, _) = ref_edit_run_request(b"R", b"M", &[], json!({}));
        assert_eq!(bare["reference_lens"], json!([]), "no references is an empty list");
    }

    fn png(width: usize, height: usize) -> Vec<u8> {
        let image = egui::ColorImage::filled([width, height], Color32::from_rgb(1, 2, 3));
        encode_color_image_png_rgba(&image).expect("encode")
    }

    /// A complete v15 success reply for a `w`x`h` region (`region.edit_region_bytes`).
    fn full_answer(blob: &[u8], w: usize, h: usize) -> Value {
        json!({
            "image_len": blob.len(),
            "seed": 3_141_592_653u64,
            "steps": 16,
            "width": w,
            "height": h,
            "text_tokens": 77,
            "applied": { "format": "fp8r", "fp8_compute": "dequant", "compute_path": "dequant", "encoder_mode": "text", "ae_dtype": "float32" },
            "vram_step": "auto", "ram_step": "auto", "vram_step_effective": "half", "ram_step_effective": "run",
            "degraded": true, "degrade_reason": "device_oom"
        })
    }

    /// The answer shape of the backend: the region PNG, its length, the echoed seed, the
    /// applied object and the §5.10 degrade keys.
    #[test]
    fn a_run_answer_is_validated_and_its_seed_read() {
        let blob = png(128, 256);
        let outcome = parse_ref_edit_run_answer(&FLUX3, &full_answer(&blob, 128, 256), &blob, [128, 256]).expect("a valid answer");
        assert_eq!(outcome.image.size, [128, 256]);
        assert_eq!(outcome.seed, 3_141_592_653);
        assert_eq!(outcome.steps, 16);
        assert_eq!(outcome.applied.compute_path, "dequant");
        let degraded = outcome.degraded.expect("degraded");
        assert_eq!(degraded.vram, Some(VramStep::Half));
        assert_eq!(degraded.ram, Some(RamStep::Run));
        // A bf16 run reports no fp8 path, and an undegraded one a null reason.
        let mut bf16 = full_answer(&blob, 128, 256);
        bf16["applied"]["format"] = json!("bf16");
        bf16["applied"]["fp8_compute"] = Value::Null;
        bf16["applied"]["compute_path"] = json!("native");
        bf16["degraded"] = json!(false);
        bf16["degrade_reason"] = Value::Null;
        let outcome = parse_ref_edit_run_answer(&FLUX3, &bf16, &blob, [128, 256]).expect("a valid bf16 answer");
        assert!(outcome.degraded.is_none());
        // Protocol 24: a GGUF DiT reports its id and the `gguf` path (`large_model.compute_path`).
        let mut gguf = full_answer(&blob, 128, 256);
        gguf["applied"]["format"] = json!("q8_0");
        gguf["applied"]["fp8_compute"] = Value::Null;
        gguf["applied"]["compute_path"] = json!("gguf");
        let outcome = parse_ref_edit_run_answer(&FLUX3, &gguf, &blob, [128, 256]).expect("a valid GGUF answer");
        assert_eq!(outcome.applied.format, "q8_0");
        assert_eq!(outcome.applied.compute_path, "gguf");
    }

    /// `ring_box`: absent and `null` are no ring, a box inside the frame is read as sent, and
    /// anything else is a malformed answer, named.
    #[test]
    fn the_ring_box_is_optional_and_checked() {
        let blob = png(128, 64);
        let parse = |ring: Option<Value>| {
            let mut header = full_answer(&blob, 128, 64);
            if let Some(ring) = ring {
                header["ring_box"] = ring;
            }
            parse_ref_edit_answer_fields(&FLUX3, &header, [128, 64]).map(|fields| fields.ring_box).map_err(str::to_string)
        };
        assert_eq!(parse(None), Ok(None));
        assert_eq!(parse(Some(Value::Null)), Ok(None));
        assert_eq!(parse(Some(json!([0, 2, 128, 64]))), Ok(Some([0, 2, 128, 64])));
        for bad in [json!([1, 2, 3]), json!([1, 2, 3, 4, 5]), json!("box"), json!([1, 2, -3, 4]), json!([1.5, 2, 3, 4]), json!([3, 2, 3, 4]), json!([1, 4, 3, 4]), json!([0, 0, 129, 64]), json!([0, 0, 128, 65])] {
            assert_eq!(parse(Some(bad.clone())), Err("ring_box".to_string()), "{bad}");
        }
    }

    /// The sample mask is the run's mask plus the whole box; nothing else moves.
    #[test]
    fn the_ring_sample_mask_sets_the_box_over_the_mask() {
        let mut mask = vec![0u8; 5 * 4];
        mask[2 * 5 + 2] = 255;
        let sample = ring_sample_mask(&mask, [5, 4], [1, 1, 4, 3]);
        let expected: [u8; 20] = [0, 0, 0, 0, 0, 0, 255, 255, 255, 0, 0, 255, 255, 255, 0, 0, 0, 0, 0, 0];
        assert_eq!(sample, expected);
    }

    /// The length, the blob and the size are refused as before.
    #[test]
    fn a_malformed_answer_is_refused() {
        let blob = png(128, 128);
        let mut wrong_len = full_answer(&blob, 128, 128);
        wrong_len["image_len"] = json!(blob.len() + 1);
        assert!(parse_ref_edit_run_answer(&FLUX3, &wrong_len, &blob, [128, 128]).is_err());
        let mut no_len = full_answer(&blob, 128, 128);
        if let Some(object) = no_len.as_object_mut() {
            object.remove("image_len");
        }
        assert!(parse_ref_edit_run_answer(&FLUX3, &no_len, &blob, [128, 128]).is_err(), "image_len is required");
        assert!(parse_ref_edit_run_answer(&FLUX3, &full_answer(&[], 128, 128), &[], [128, 128]).is_err());
        let resized = png(128, 144);
        assert!(parse_ref_edit_run_answer(&FLUX3, &full_answer(&resized, 128, 128), &resized, [128, 128]).is_err(), "the backend never resizes");
    }

    /// Every required field, missing and wrong-typed (or out of its value set), is refused and
    /// named — never a "successful" run with an unknown seed.
    #[test]
    fn every_required_answer_field_is_checked() {
        let blob = png(128, 128);
        let cases: Vec<(&str, Option<Value>, &str)> = vec![
            ("seed", None, "seed"),
            ("seed", Some(json!("42")), "seed"),
            ("seed", Some(json!(-1)), "seed"),
            ("steps", None, "steps"),
            ("steps", Some(json!(1.5)), "steps"),
            ("steps", Some(json!(0)), "steps"),
            ("width", None, "width"),
            ("width", Some(json!(256)), "width"),
            ("height", Some(json!("128")), "height"),
            ("text_tokens", None, "text_tokens"),
            ("text_tokens", Some(json!(true)), "text_tokens"),
            ("applied", None, "applied"),
            ("applied", Some(json!("fp8r")), "applied"),
            ("vram_step", None, "vram_step"),
            ("ram_step", Some(json!(3)), "ram_step"),
            ("vram_step_effective", Some(json!("auto")), "vram_step_effective"),
            ("ram_step_effective", None, "ram_step_effective"),
            ("degraded", None, "degraded"),
            ("degraded", Some(json!("yes")), "degraded"),
            ("degrade_reason", None, "degrade_reason"),
            ("degrade_reason", Some(json!(7)), "degrade_reason"),
        ];
        for (field, value, named) in cases {
            let mut answer = full_answer(&blob, 128, 128);
            match value {
                Some(value) => answer[field] = value,
                None => {
                    if let Some(object) = answer.as_object_mut() {
                        object.remove(field);
                    }
                }
            }
            assert_eq!(parse_ref_edit_answer_fields(&FLUX3, &answer, [128, 128]).err(), Some(named), "{field}");
            assert!(parse_ref_edit_run_answer(&FLUX3, &answer, &blob, [128, 128]).is_err(), "{field}");
        }
        let applied_cases: Vec<(&str, Option<Value>, &str)> = vec![
            ("format", None, "format"),
            ("format", Some(json!("int8")), "format"),
            ("compute_path", Some(json!(1)), "compute_path"),
            ("compute_path", Some(json!("magic")), "compute_path"),
            ("compute_path", Some(json!("gguf")), "compute_path"),
            ("encoder_mode", None, "encoder_mode"),
            ("ae_dtype", Some(json!("float16")), "ae_dtype"),
            ("fp8_compute", None, "applied.fp8_compute"),
            ("fp8_compute", Some(Value::Null), "applied.fp8_compute"),
            ("fp8_compute", Some(json!("auto")), "applied.fp8_compute"),
        ];
        for (field, value, named) in applied_cases {
            let mut answer = full_answer(&blob, 128, 128);
            match value {
                Some(value) => answer["applied"][field] = value,
                None => {
                    if let Some(object) = answer["applied"].as_object_mut() {
                        object.remove(field);
                    }
                }
            }
            assert_eq!(parse_ref_edit_answer_fields(&FLUX3, &answer, [128, 128]).err(), Some(named), "applied.{field}");
        }
        // A non-fp8r format must not report an fp8 path.
        let mut nvfp4 = full_answer(&blob, 128, 128);
        nvfp4["applied"]["format"] = json!("nvfp4");
        assert_eq!(parse_ref_edit_answer_fields(&FLUX3, &nvfp4, [128, 128]).err(), Some("applied.fp8_compute"));
        // A GGUF format must compute through `gguf`.
        let mut gguf = full_answer(&blob, 128, 128);
        gguf["applied"]["format"] = json!("q4_k_m");
        gguf["applied"]["fp8_compute"] = Value::Null;
        assert_eq!(parse_ref_edit_answer_fields(&FLUX3, &gguf, [128, 128]).err(), Some("compute_path"));
    }

    /// The worker refuses what the backend would, before encoding anything — no backend needed.
    #[test]
    fn the_worker_refuses_a_bad_region_before_the_wire() {
        let progress = Arc::new(Mutex::new(EngineProgress::default()));
        let settings = RefEditSettings::default().normalized(&FLUX3);
        let input = |size: [usize; 2], references: usize| RefEditRunInput {
            region: egui::ColorImage::filled(size, Color32::WHITE),
            mask: vec![255; size[0] * size[1]],
            whole_region: true,
            size,
            references: (0..references).map(|_| Arc::new(vec![1u8])).collect(),
            marks_reference: None,
        };
        let claim = begin_progress_generation(&progress);
        assert!(run_ref_edit(&FLUX3, input([120, 128], 0), &settings, &progress, &claim).is_err(), "off the 16 grid");
        assert!(run_ref_edit(&FLUX3, input([128, 1024], 0), &settings, &progress, &claim).is_err(), "steeper than 4:1");
        assert!(run_ref_edit(&FLUX3, input([128, 128], 10), &settings, &progress, &claim).is_err(), "ten extra references");
        assert!(!lock_progress(&progress).active, "the bar is cleared on a refusal");
    }

    /// The run, `.status` and `.unload` method names, the prompt-cache family and the timeouts
    /// its calls run under.
    #[test]
    fn the_method_names_and_the_timeouts_are_pinned() {
        assert_eq!(backend_ipc::protocol::METHOD_INPAINT_FLUX3_KLEIN, "inpaint.flux3_klein");
        assert_eq!(backend_ipc::protocol::METHOD_INPAINT_FLUX3_KLEIN_STATUS, "inpaint.flux3_klein.status");
        assert_eq!(backend_ipc::protocol::METHOD_INPAINT_FLUX3_KLEIN_UNLOAD, "inpaint.flux3_klein.unload");
        assert_eq!(REF_EDIT_RUN_TIMEOUT, Duration::from_secs(10_800));
        assert_eq!(REF_EDIT_QUERY_TIMEOUT, Duration::from_secs(60));
        assert_eq!(
            flux3_prompt_methods(),
            PromptCacheMethods {
                build: "inpaint.flux3_klein.prompt_cache.build",
                list: "inpaint.flux3_klein.prompt_cache.list",
                export: "inpaint.flux3_klein.prompt_cache.export",
                import: "inpaint.flux3_klein.prompt_cache.import",
                build_timeout: Duration::from_secs(10_800),
                query_timeout: Duration::from_secs(60),
                log_label: "FLUX.3 klein",
            }
        );
    }

    /// The header bytes of a run (sorted keys) with and without references.
    #[test]
    fn the_request_header_bytes_are_pinned() {
        let (header, _blob) = ref_edit_run_request(b"REGION", b"MASK", &[b"R1", b"REF2"], json!({ "steps": 16 }));
        assert_eq!(serde_json::to_string(&header).expect("serializes"), r#"{"image_len":6,"mask_len":4,"params":{"steps":16},"reference_lens":[2,4]}"#);
        let (bare, _blob) = ref_edit_run_request(b"R", b"M", &[], json!({}));
        assert_eq!(serde_json::to_string(&bare).expect("serializes"), r#"{"image_len":1,"mask_len":1,"params":{},"reference_lens":[]}"#);
    }

    /// A prompt-cache header is the `params` of the same settings plus the operation's fields
    /// beside them, nothing else (the `params` bytes are pinned in `settings.rs`).
    #[test]
    fn the_prompt_cache_header_bytes_are_pinned() {
        let settings = RefEditSettings { source_mode: "manual".to_string(), model_root: "/home/u/flux3-package".to_string(), ..RefEditSettings::default() }.normalized(&FLUX3);
        let params = serde_json::to_string(&settings.to_params(&FLUX3, false)).expect("serializes");
        let plain = ref_edit_prompt_cache_header(&FLUX3, &settings, &[]);
        assert_eq!(serde_json::to_string(&plain).expect("serializes"), format!(r#"{{"params":{params}}}"#));
        let exported = ref_edit_prompt_cache_header(&FLUX3, &settings, &[("name", json!("sfx")), ("file", json!("a.msprompt"))]);
        assert_eq!(serde_json::to_string(&exported).expect("serializes"), format!(r#"{{"file":"a.msprompt","name":"sfx","params":{params}}}"#));
    }
}
