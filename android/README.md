# ManhwaStudio for Android

Gradle project of the Android app (arm64-v8a, Android 12+ / API 31). The app is the Rust
library `manhwastudio_rs` (built as a `cdylib`) hosted by a `GameActivity`; this directory holds
only the thin Android shell. Build it with the script in the repository root:

```bash
./build-android.sh            # release-profile native library, APK in android/app/build/outputs/apk/debug/
./build-android.sh --release  # signed release APK -> target/android/ManhwaStudio_android_arm64.apk
./build-android.sh --install  # ... then `adb install -r` and launch on the connected device
./build-android.sh --logcat   # ... then follow the app's logcat
./build-android.sh --full     # also bundle the extended CJK fonts (fonts/ui/ext) and the wiki
./build-android.sh --debug    # Rust dev profile instead of release
```

Without `--release` the APK is Gradle's debug variant, signed with AGP's debug keystore
(`~/.android/debug.keystore`). `--release` builds the release variant signed with the release
keystore (see "Release builds"); it cannot be combined with `--debug`.

## Release builds

The release APK (`ManhwaStudio_android_arm64.apk`, a release asset) is signed with ONE
long-lived keystore. Android installs an update in place only when it is signed with the same
key, so **losing the keystore (or its passwords) means users can never update the app in place**:
they would have to uninstall it, losing its app data. Keep the keystore outside the repository
and back it up together with its passwords.

Create it once (JDK `keytool`; it asks for the passwords):

```bash
keytool -genkeypair -v -keystore <path outside the repo>/manhwastudio-release.jks \
  -alias manhwastudio -keyalg RSA -keysize 4096 -validity 36500
```

`./build-android.sh --release` takes the credentials from the environment, each variable falling
back to the key in brackets of the gitignored `.secret/build_config.json` (a JSON object of
strings):

- `MS_ANDROID_KEYSTORE` (`android_keystore`): absolute path of the keystore;
- `MS_ANDROID_KEYSTORE_PASSWORD` (`android_keystore_password`);
- `MS_ANDROID_KEY_ALIAS` (`android_key_alias`), e.g. `manhwastudio`;
- `MS_ANDROID_KEY_PASSWORD` (`android_key_password`).

The script checks them (and that the keystore file exists) before the Rust build starts,
exports them for Gradle and never prints a password. `app/build.gradle.kts` reads only the
environment: a credential never comes from a tracked file. When one is missing, only release
tasks fail (`checkReleaseSigning`, naming the missing variables); debug builds keep working.
The release variant is not minified (the Rust side reaches Java / Kotlin classes through JNI by
name) and is not debuggable, so `adb shell run-as` does not work with it. A device that has the
debug build installed must uninstall it before installing a release APK (different signing key).

## Prerequisites

- Rust with `rustup target add aarch64-linux-android` and `cargo install cargo-ndk`.
- Android SDK with `platforms;android-35` (AGP downloads its build-tools on first use when the
  SDK licenses are accepted), an NDK (r27 is used), and a JDK 17+ (21 recommended).
- Locations come from `ANDROID_HOME` (or `ANDROID_SDK_ROOT`), `ANDROID_NDK_HOME` and `JAVA_HOME`,
  or from `android/local.properties` (gitignored; never commit it):

  ```properties
  sdk.dir=/path/to/android-sdk
  ndk.dir=/path/to/android-sdk/ndk/<version>
  java.home=/path/to/jdk
  ```

  Without an NDK location the newest NDK under `$ANDROID_HOME/ndk` is used.
- A git checkout: the bundled files are taken from `git ls-files`, so local untracked files
  never end up in the APK.
- The winit / egui fork checkouts under `crates/` that the root `Cargo.toml` patches in.
- Gradle itself is fetched by the wrapper (`gradlew`, pinned version + SHA-256); network access
  is needed on the first build for Gradle, AGP, the AndroidX libraries, the ONNX Runtime AAR
  (Maven Central) and the `rustls-platform-verifier` AAR (its GitHub Maven archive); all are
  cached by Gradle afterwards.

## Layout

- `settings.gradle.kts`: repositories, including the GitHub Maven archive of
  `rustls-platform-verifier`'s Kotlin component (restricted to group `org.rustls`; its version
  is the `rustls-platform-verifier-android` crate version from `cargo metadata`, handed to
  `:app` as the Gradle extra `rustlsPlatformVerifierVersion`), and the `:winit-secondary-window`
  module (see "Secondary windows" below).
- `app/build.gradle.kts`: SDK levels, versions (from the root `Cargo.toml` version `X.Y.Z`:
  versionName = `N` for a release version `N.0.0` — N being the release's commit count — else
  `X.Y.Z`; versionCode = major * 10000 + minor * 100 + patch, minor and patch below 100), release
  signing, dependencies, packaging. A debug build made under the older versionCode scheme
  (major * 1000000 + …, e.g. 3006000 for 3.6.0) carries a higher code than builds of the
  current scheme made before the first commit-count release (`3.6.0` -> 30600), so Android
  refuses those as a downgrade: uninstall it once. From release 301 on (code N * 10000 >=
  3010000) the new code is higher and no uninstall is needed for the version code alone.
- `app/src/main/AndroidManifest.xml`: `LaunchActivity` (launcher entry) and `MainActivity`
  (the `GameActivity`, `android.app.lib_name = manhwastudio_rs`).
- `app/src/main/res/xml/data_extraction_rules.xml`: Android 12+ backup / device-transfer
  exclusions (see "Credential store").
- `app/src/main/kotlin/io/github/vasyanator/manhwastudio/`:
  - `LaunchActivity.kt`: installs the bundled files on a worker thread, receives shared /
    opened images into the inbox, then starts `MainActivity` (see "Incoming images");
  - `AssetInstaller.kt`: copies `assets/ms_root/**` into `filesDir/ms_root` (the Rust runtime root);
  - `MainActivity.kt`: the `GameActivity`; hands over to `LaunchActivity` when the files are stale
    and routes physical-keyboard keys past GameTextInput (see "Keyboard and soft keyboard");
  - `platform/SafBridge.kt` + `platform/SafRequestActivity.kt`: the Storage Access Framework
    half of the Rust file dialogs (see "File dialogs" below);
  - `platform/IncomingImages.kt`: the incoming-images inbox (see "Incoming images");
  - `platform/CredentialBridge.kt`: the credential store of API keys and tokens (see
    "Credential store").
- Generated by `build-android.sh`, gitignored: `app/src/main/jniLibs/`, `app/src/main/assets/`,
  `app/src/main/res/mipmap-xxxhdpi/ic_launcher.png`.

## Secondary windows

Extra OS windows (DeX, free-form windowing) are `rs.winit.android.SecondaryWindowActivity`
instances, one task each, shown in Recents. Their Kotlin code is the Gradle library module
`android/winit-secondary-window` INSIDE the winit fork; `settings.gradle.kts` includes it from
the winit source `cargo metadata` resolves, so it follows the `[patch]` path now and a git
dependency later. The app adds `implementation(project(":winit-secondary-window"))`, the
application meta-data `rs.winit.android.NATIVE_LIB = manhwastudio_rs` and `REORDER_TASKS`. Contract
and lifecycle: `crates/winit/src/platform_impl/android/secondary/MODULE_README.md`; inclusion
details: `crates/winit/android/README.md`.

## Window insets

Android draws the app edge-to-edge (enforced from targetSdk 35): the status bar, the gesture /
navigation bar, a display cutout and the on-screen keyboard overlap the window. The winit fork
reads each window's insets through the `winit-secondary-window` module (also for the main
`GameActivity`) and egui keeps its panels inside the resulting safe area, the keyboard included
(contract: `crates/winit/src/platform_impl/android/MODULE_README.md`). Therefore the manifest
must not opt out of edge-to-edge, and `MainActivity` keeps `windowSoftInputMode="adjustResize"`,
which makes Android report the keyboard as an inset instead of panning the window.

## Keyboard and soft keyboard

GameActivity's text input (GameTextInput) is an `InputConnection` that is also the key listener
of the surface view: while the soft keyboard is requested (a text field has focus) it swallows
every printable key into its own Java buffer. `MainActivity.dispatchKeyEvent` therefore sends
key events of real keyboard devices straight to `onKeyDown` / `onKeyUp` (the native key path), so
a physical keyboard types, switches layouts and triggers shortcuts the same way whether a field
is focused or not. Soft-keyboard input still goes through GameTextInput, and the winit fork turns
its text into IME events (contract: `crates/winit/src/platform_impl/android/MODULE_README.md`);
each key therefore reaches the app exactly once.

The fork requests the soft keyboard explicitly when a text field gains focus. With a hardware
keyboard attached Android still shows at most the IME's toolbar unless the system setting
"show on-screen keyboard" (`show_ime_with_hard_keyboard`) is on; that is the platform's
behaviour, not a bug.

## File dialogs (Storage Access Framework)

The Rust file-dialog seam (`crates/ms-platform`, `file_dialog/android.rs`) loads
`io.github.vasyanator.manhwastudio.platform.SafBridge` by name (the one owner of the name is
`SAF_BRIDGE_CLASS` in `crates/ms-platform/src/android/saf.rs`; renaming or moving the class
breaks every file dialog). `SafBridge.launch` posts to the UI thread and starts the translucent
`SafRequestActivity`, which runs the AndroidX Activity Result contract of the request
(`OpenDocument`, `OpenMultipleDocuments`, `OpenDocumentTree`, `CreateDocument`) and reports
the picked URIs and names through the Rust native `SafBridge.nativeOnResult`. Picked inputs are
then copied into the app cache by Rust through the blocking `SafBridge` helpers; outputs are
written to a local staging file or folder and streamed into the chosen document or tree on
commit. The JNI contract is documented in `SafBridge.kt` and in the ms-platform
`MODULE_README.md`; the `native` method name and every static helper signature are part of it.
No storage permission is declared: SAF grants are per document, persisted only for the time
of a copy or commit and released afterwards.

## Incoming images (Share / Open with)

`LaunchActivity` is a Share target for one or several images (`SEND` / `SEND_MULTIPLE`,
`image/*`) and an "Open with" handler (`VIEW`, `content` / `file` schemes) for exactly the MIME
types of `ms_config::single_image::INPUT_FILE_TYPES`; a ms-config test
(`crates/ms-config/tests/android_manifest_mime.rs`) fails when the manifest list and that table
differ, so a new input type is added in both places.

The read grant of a shared document lives only as long as the receiving Activity, so
`LaunchActivity` copies every document into the inbox (`platform/IncomingImages.kt`, under
`cacheDir/incoming/`) on its worker thread, showing progress, before it starts `MainActivity`
and finishes; BACK during the copy cancels the batch. The images never travel in an intent:
the Rust side takes published batches from the inbox (`crates/ms-platform/src/incoming/`) at
startup and, while it runs, after the Kotlin wake-up `nativeOnIncoming`. Order is the sender's.
Documents that could not be copied are listed in the batch as skipped, with a reason.

`MainActivity` is `singleTask` (android-activity runs one GameActivity per process) and is
always started with `FLAG_ACTIVITY_NEW_TASK`, because from a share sheet `LaunchActivity` runs
inside the sending app's task. A share that arrives while the app runs therefore brings the
existing task forward (`onNewIntent`); an open SAF picker in that task is closed and reports a
cancel. Secondary windows are separate tasks (`taskAffinity=""`) and stay as they are.

Device check: `adb shell am start -a android.intent.action.SEND -t image/png --eu
android.intent.extra.STREAM <content uri> -n io.github.vasyanator.manhwastudio/.LaunchActivity`
(the sender must grant read access, so a real share from the gallery or a file manager is the
reliable test); `adb shell run-as io.github.vasyanator.manhwastudio ls -R cache/incoming`
shows the inbox.

## Credential store (API keys, tokens)

AI API keys and the Hugging Face token are kept by `platform/CredentialBridge.kt`, called from
the Rust seam `ms_platform::credentials` (`crates/ms-platform`; the class name is owned by
`CREDENTIAL_CLASS` in `credentials/android.rs`). One AES-256-GCM key is generated in the
AndroidKeyStore on the first save (non-exportable, no screen-lock requirement); every secret is
encrypted with it under a fresh IV and stored in the app-private SharedPreferences file
`ms_credentials`. The key alias, the file name and the stored value format are persistence
contracts; the JNI contract is in the Kotlin file header and the ms-platform `MODULE_README.md`.

Cloud backup is disabled in the manifest, and `res/xml/data_extraction_rules.xml` excludes
`ms_credentials.xml` from cloud backup and from the device-to-device transfer that Android 12+
performs even with `allowBackup="false"`; the Keystore key never travels anyway, so a copied
entry could not be decrypted. Whenever the key is missing (restore, Keystore reset), the entries
stay in place and every read reports "cannot be decrypted" instead of "no key"; saving the key
again replaces the entry. No minification is configured, so the class needs no keep rule; one
is needed if R8 is ever enabled (the class and its `@JvmStatic` methods are reached only by
name from JNI).

Device check: save an API key in the AI API connection widget, force-stop the app, start it
again and confirm the key still reads (the widget shows it stored); `adb shell run-as
io.github.vasyanator.manhwastudio cat shared_prefs/ms_credentials.xml` shows only `v1.<hex>`
names and `1:...` ciphertexts, never a plaintext key.

## Native ONNX Runtime

The native AI path (MangaOCR, PaddleOCR detection + recognition, Baberu OCR) loads the official
`com.microsoft.onnxruntime:onnxruntime-android` AAR's `libonnxruntime.so` (CPU and XNNPACK
execution providers), declared in `app/build.gradle.kts`. Gradle merges it into the APK
(about +10 MB compressed, ~28 MB installed); `useLegacyPackaging = true` extracts it into the
package's `nativeLibraryDir`, from which the Rust side loads it by path
(`ms_platform::native_libs`, `ms_onnx_runtime` bundled rows) — nothing is downloaded on the
device. The AAR's Java-API JNI library `libonnxruntime4j_jni.so` is excluded (unused). The AAR
version is pinned twice on purpose and checked by a host test in `ms-onnx-runtime`
(`bundled_version_matches_the_gradle_aar_pin`): bump `build.gradle.kts` and the `bundled` rows of
`crates/ms-onnx-runtime/src/ort_manifest.json` (and the catalog in `builds.rs`) together.

Device check: after the first native OCR the session log has the line
`[onnx-runtime] using bundled ONNX Runtime ... at <nativeLibraryDir>/libonnxruntime.so`. If the system kills the app for memory during the
first inference, the native crash guard stays "Suspect" like after a crash, and native AI stays
off until "Retry ORT" in the AI settings.

## Bundled files and the runtime root

The Rust side runs with `filesDir/ms_root` as its working directory and runtime root
(`src/android_entry.rs`). The script bundles the tracked `fonts/` files (without
`fonts/ui/ext` unless `--full`; `--full` also adds `wiki/`), the launcher background images
(`ui_new/menu_imgs`, see below) and two control assets: `ms_root.files` (the file list) and
`ms_root.stamp` (a content hash of the bundle: file paths and contents).

The launcher backgrounds are tracked, pre-compressed images (`ui_new/menu_imgs`, ~8.7 MB:
downscaled to the size the launcher's blurred column background can show). AGP stores `.png` /
`.jpg` / `.webp` assets uncompressed, so they cost their file size in the APK. The launcher
finds them because the runtime root resolves to the working directory `ms_root` there (no
program markers, `ms_config::runtime_root` rule 4).

`AssetInstaller` deletes the installed stamp first, copies every file through a temporary file
and an atomic rename, removes files that an earlier bundle installed and this one no longer
ships, and writes the stamp LAST. It only ever overwrites or deletes files it installed itself;
user documents (`user_config`, `fonts_data`, presets, imported fonts, projects) are never
touched. The native side refuses to start unless the installed stamp equals the bundled one, so
a stale or half-copied root is never used. An APK update that leaves the bundle unchanged
copies nothing; one whose bundle changed (a font or a background image added, edited, renamed
or deleted) gets a new stamp, so the installer re-copies the bundle and deletes the files that
are no longer listed.

## Device notes

- Use one `adb` binary consistently: two different adb versions kill each other's server and
  drop wireless connections. The script calls the `adb` on `PATH`.
- `adb shell run-as io.github.vasyanator.manhwastudio ls files/ms_root` inspects the runtime
  root (works because the debug APK is debuggable; not with a release APK).
- Logcat tag `ManhwaStudio` carries the app's `log` lines and the winit fork's `tracing` lines
  (`winit ime:`, `winit insets:`, warnings), at Info level and above.
