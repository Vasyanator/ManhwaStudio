/*
File: clipboard/android.rs

Purpose:
Android clipboard over JNI `ClipboardManager` (`Context.getSystemService("clipboard")`):
text read, text write and image read.

Key functions:
- read_text(): `getPrimaryClip()` -> `getItemAt(0).coerceToText(context).toString()`.
- write_text(): `setPrimaryClip(ClipData.newPlainText("", text))`.
- read_image(): the first content URI of the primary clip that is an image -> copied into
  `<cacheDir>/clipboard_in/` by the Kotlin `SafBridge.copyToFile` -> read, deleted, decoded by
  `decode.rs`. File list and HTML stay on `unavailable.rs`.

Notes:
Text read and write run on the CALLING thread, like the desktop arboard calls: the clipboard
API is synchronous and its callers (the canvas paste flow, egui-winit's copy/paste through the
`egui_winit::ExternalClipboard` hook) sit on the GUI thread. Each is one short binder round
trip, the same cost class as arboard's X11/Wayland transfer; the "no JNI on the GUI thread"
rule of this crate targets the long bridge calls (class probes, SAF), which stay on workers.
The image read streams a content provider into a file and decodes it: worker threads only
(its one caller, `ms_sysprobe::paste_image`, is worker-only).
`jni_ctx::with_env` attaches the thread (cheap once attached), runs the calls inside a fresh
local frame (no local-reference leak on a thread that never returns to Java) and clears any
Java exception a failed call left pending; every failure maps to `ClipboardError::Backend`
(`WriteFailed` for the write).
Since Android 10 `getPrimaryClip()` answers null while the app has no input focus: that reads
as "no text" (`Ok(None)`) / "no image" (`NoContent`), which is exactly what the user sees.
The system grants the reading app temporary read access to the clip's content URIs, so the
copy runs right after the URI was taken from the clip. `SafBridge.copyToFile` is reused rather
than a new Kotlin helper: it is exactly "open this content URI, stream it into this file",
already device-tested by the SAF pick path. Image detection: the clip description's MIME types
first (`hasMimeType` with the any-image wildcard, no IPC), else `ContentResolver.getType(uri)`
per URI item.
*/

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use jni::errors::Error as JniError;
use jni::objects::{JObject, JString};
use jni::{Env, JValue, jni_sig, jni_str};
use ms_log::runtime_log;

use super::{ClipboardError, ClipboardRgba, decode};
use crate::android::jni_ctx::{self, JniBridgeError};
use crate::file_dialog::android as saf;
use crate::{PlatformFeature, Unavailable, UnavailableReason};

/// Directory under `Context.getCacheDir()` that holds the in-flight image copies.
const IMAGE_SCRATCH_DIR_NAME: &str = "clipboard_in";
/// The image scratch directory, resolved (and emptied of an earlier process' leftovers) by the
/// first image read of the process. A mutex, not a `OnceLock`: two first reads must not both
/// purge the directory while the other one is already copying into it.
static IMAGE_SCRATCH_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);
/// Makes every image copy's file name unique within the process.
static IMAGE_COPY_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Reads the primary clip as text. `Ok(None)` when there is no clip, it has no items, or the
/// system withholds it (app not focused).
///
/// # Errors
/// [`ClipboardError::Backend`] for any JNI / JVM failure (missing context, a thrown Java
/// exception, an unexpected null).
pub(super) fn read_text() -> Result<Option<String>, ClipboardError> {
    jni_ctx::with_env(|env, context| read_primary_clip_text(env, context).map_err(JniBridgeError::from)).map_err(|err| {
        runtime_log::log_warn(format!("[clipboard] Android clipboard text read failed: {err}"));
        ClipboardError::Backend { detail: err.to_string() }
    })
}

/// Replaces the primary clip with a plain-text clip holding `text` (empty label).
///
/// # Errors
/// [`ClipboardError::WriteFailed`] for any JNI / JVM failure. The text itself is never logged.
pub(super) fn write_text(text: &str) -> Result<(), ClipboardError> {
    jni_ctx::with_env(|env, context| set_primary_clip_text(env, context, text).map_err(JniBridgeError::from)).map_err(|err| {
        runtime_log::log_warn(format!("[clipboard] Android clipboard text write failed: {err}"));
        ClipboardError::WriteFailed { detail: err.to_string() }
    })
}

/// Reads the first image of the primary clip as straight-alpha RGBA8. Blocking (content
/// provider stream + decode): worker threads only.
///
/// # Errors
/// [`ClipboardError::NoContent`] when the clip is absent, withheld (app not focused) or holds
/// no image URI; [`ClipboardError::Unavailable`] (`ClipboardImage`, `BridgeMissing`) when the
/// APK lacks the Kotlin `SafBridge`; [`ClipboardError::Backend`] for a JNI, copy, file or
/// decode failure.
pub(super) fn read_image() -> Result<ClipboardRgba, ClipboardError> {
    let uri = jni_ctx::with_env(|env, context| find_image_uri(env, context).map_err(JniBridgeError::from))
        .map_err(|err| image_backend_error("finding the image in the clip", &err.to_string()))?;
    let Some(uri) = uri else {
        return Err(ClipboardError::NoContent);
    };
    let bridge = saf::bridge_class().map_err(|err| match err {
        JniBridgeError::BridgeMissing { .. } => {
            runtime_log::log_warn(format!("[clipboard] Android clipboard image read impossible: {err}"));
            ClipboardError::from(Unavailable::new(PlatformFeature::ClipboardImage, UnavailableReason::BridgeMissing))
        }
        other => image_backend_error("loading the SafBridge class", &other.to_string()),
    })?;
    let dest = image_scratch_dir()?.join(format!("paste-{}", IMAGE_COPY_COUNTER.fetch_add(1, Ordering::Relaxed)));
    let copied = saf::call_copy_to_file(bridge, &uri, &dest).map_err(|detail| image_backend_error("copying the clip content", &detail));
    let bytes = copied.and_then(|()| std::fs::read(&dest).map_err(|err| image_backend_error("reading the copied clip content", &err.to_string())));
    remove_scratch_file(&dest);
    let image = decode::decode_image_bytes(&bytes?).inspect_err(|err| {
        runtime_log::log_warn(format!("[clipboard] Android clipboard image decode failed: {err:?}"));
    })?;
    runtime_log::log_info(format!("[clipboard] Android clipboard image read: {}x{}", image.width, image.height));
    Ok(image)
}

/// Logs a failed image-read step at warn level and maps it to [`ClipboardError::Backend`].
fn image_backend_error(step: &str, detail: &str) -> ClipboardError {
    runtime_log::log_warn(format!("[clipboard] Android clipboard image read failed while {step}: {detail}"));
    ClipboardError::Backend { detail: format!("{step}: {detail}") }
}

/// `<cacheDir>/clipboard_in`, created; the first call of the process also deletes whatever an
/// earlier process left there (a copy interrupted by a crash).
///
/// # Errors
/// [`ClipboardError::Backend`] when the cache dir cannot be resolved or the directory created.
fn image_scratch_dir() -> Result<PathBuf, ClipboardError> {
    // A poisoned lock only means an earlier resolution panicked; the slot holds no invariant
    // beyond "Some = resolved and purged", so recover it.
    let mut slot = IMAGE_SCRATCH_DIR.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(dir) = slot.as_ref() {
        std::fs::create_dir_all(dir).map_err(|err| image_backend_error("creating the scratch folder", &err.to_string()))?;
        return Ok(dir.clone());
    }
    let cache_dir = jni_ctx::with_env(|env, context| saf::absolute_path_of(env, context, jni_str!("getCacheDir")).map_err(JniBridgeError::from))
        .map_err(|err| image_backend_error("resolving the cache folder", &err.to_string()))?;
    let dir = PathBuf::from(cache_dir).join(IMAGE_SCRATCH_DIR_NAME);
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => runtime_log::log_warn(format!("[clipboard] could not purge the clipboard scratch folder: {err}")),
    }
    std::fs::create_dir_all(&dir).map_err(|err| image_backend_error("creating the scratch folder", &err.to_string()))?;
    *slot = Some(dir.clone());
    Ok(dir)
}

/// Deletes one image copy; a failure is logged (the next process purges the folder).
fn remove_scratch_file(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => runtime_log::log_warn(format!("[clipboard] could not delete the clipboard image copy: {err}")),
    }
}

/// `Context.getSystemService("clipboard")`, never null.
fn clipboard_manager<'local>(env: &mut Env<'local>, context: &JObject<'_>) -> Result<JObject<'local>, JniError> {
    let service_name = JString::from_jni_str(env, jni_str!("clipboard"))?;
    let manager = env
        .call_method(context, jni_str!("getSystemService"), jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"), &[JValue::Object(&service_name)])?
        .l()?;
    if manager.is_null() {
        return Err(JniError::NullPtr("Context.getSystemService(\"clipboard\")"));
    }
    Ok(manager)
}

/// The JNI call chain of [`write_text`].
fn set_primary_clip_text(env: &mut Env<'_>, context: &JObject<'_>, text: &str) -> Result<(), JniError> {
    let manager = clipboard_manager(env, context)?;
    let label = JString::from_str(env, "")?;
    let text = JString::from_str(env, text)?;
    let clip = env
        .call_static_method(
            jni_str!("android/content/ClipData"),
            jni_str!("newPlainText"),
            jni_sig!("(Ljava/lang/CharSequence;Ljava/lang/CharSequence;)Landroid/content/ClipData;"),
            &[JValue::Object(&label), JValue::Object(&text)],
        )?
        .l()?;
    if clip.is_null() {
        return Err(JniError::NullPtr("ClipData.newPlainText"));
    }
    env.call_method(&manager, jni_str!("setPrimaryClip"), jni_sig!("(Landroid/content/ClipData;)V"), &[JValue::Object(&clip)])?.v()?;
    Ok(())
}

/// The first content URI of the primary clip that is an image, as a string. `Ok(None)` when
/// there is no clip (or it is withheld) or no item is an image URI.
fn find_image_uri(env: &mut Env<'_>, context: &JObject<'_>) -> Result<Option<String>, JniError> {
    let manager = clipboard_manager(env, context)?;
    let clip = env.call_method(&manager, jni_str!("getPrimaryClip"), jni_sig!("()Landroid/content/ClipData;"), &[])?.l()?;
    if clip.is_null() {
        return Ok(None);
    }
    let description = env.call_method(&clip, jni_str!("getDescription"), jni_sig!("()Landroid/content/ClipDescription;"), &[])?.l()?;
    let described_as_image = if description.is_null() {
        false
    } else {
        let pattern = JString::from_jni_str(env, jni_str!("image/*"))?;
        env.call_method(&description, jni_str!("hasMimeType"), jni_sig!("(Ljava/lang/String;)Z"), &[JValue::Object(&pattern)])?.z()?
    };
    let resolver = env.call_method(context, jni_str!("getContentResolver"), jni_sig!("()Landroid/content/ContentResolver;"), &[])?.l()?;
    let item_count = env.call_method(&clip, jni_str!("getItemCount"), jni_sig!("()I"), &[])?.i()?;
    for index in 0..item_count {
        let item = env.call_method(&clip, jni_str!("getItemAt"), jni_sig!("(I)Landroid/content/ClipData$Item;"), &[JValue::Int(index)])?.l()?;
        if item.is_null() {
            continue;
        }
        let uri = env.call_method(&item, jni_str!("getUri"), jni_sig!("()Landroid/net/Uri;"), &[])?.l()?;
        if uri.is_null() {
            continue;
        }
        if described_as_image || uri_is_image(env, &resolver, &uri)? {
            let text = env.call_method(&uri, jni_str!("toString"), jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
            let text = env.cast_local::<JString>(text)?;
            if text.is_null() {
                continue;
            }
            return Ok(Some(text.try_to_string(env)?));
        }
    }
    Ok(None)
}

/// Whether `ContentResolver.getType(uri)` names an `image/*` type. A provider that refuses
/// the query (a thrown `SecurityException` and the like) or knows no type answers `false`:
/// the URI is then simply not treated as an image.
fn uri_is_image(env: &mut Env<'_>, resolver: &JObject<'_>, uri: &JObject<'_>) -> Result<bool, JniError> {
    if resolver.is_null() {
        return Ok(false);
    }
    let mime = match env.call_method(resolver, jni_str!("getType"), jni_sig!("(Landroid/net/Uri;)Ljava/lang/String;"), &[JValue::Object(uri)]) {
        Ok(value) => value.l()?,
        Err(JniError::JavaException) => {
            env.exception_clear();
            return Ok(false);
        }
        Err(other) => return Err(other),
    };
    let mime = env.cast_local::<JString>(mime)?;
    if mime.is_null() {
        return Ok(false);
    }
    Ok(mime.try_to_string(env)?.starts_with("image/"))
}

/// The JNI call chain of [`read_text`]. Every object it creates is a local reference of the
/// frame `with_env` opened.
fn read_primary_clip_text(env: &mut Env<'_>, context: &JObject<'_>) -> Result<Option<String>, JniError> {
    let manager = clipboard_manager(env, context)?;
    let clip = env.call_method(&manager, jni_str!("getPrimaryClip"), jni_sig!("()Landroid/content/ClipData;"), &[])?.l()?;
    if clip.is_null() {
        return Ok(None);
    }
    let item_count = env.call_method(&clip, jni_str!("getItemCount"), jni_sig!("()I"), &[])?.i()?;
    if item_count < 1 {
        return Ok(None);
    }
    let item = env.call_method(&clip, jni_str!("getItemAt"), jni_sig!("(I)Landroid/content/ClipData$Item;"), &[JValue::Int(0)])?.l()?;
    if item.is_null() {
        return Ok(None);
    }
    // `coerceToText` turns a URI or intent item into text as well, matching what a system
    // paste of the same clip inserts; it never returns null (an empty string at worst).
    let text = env
        .call_method(&item, jni_str!("coerceToText"), jni_sig!("(Landroid/content/Context;)Ljava/lang/CharSequence;"), &[JValue::Object(context)])?
        .l()?;
    if text.is_null() {
        return Ok(None);
    }
    let text = env.call_method(&text, jni_str!("toString"), jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
    let text = env.cast_local::<JString>(text)?;
    if text.is_null() {
        return Ok(None);
    }
    Ok(Some(text.try_to_string(env)?))
}
