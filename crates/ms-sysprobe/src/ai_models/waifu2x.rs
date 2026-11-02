/*
File: crates/ms-sysprobe/src/ai_models/waifu2x.rs

Purpose:
The waifu2x-ncnn-vulkan package as a model of the store: the pinned release of this platform, the
read-only probe of what is installed under a root, and (native builds, `waifu2x/install.rs`) its
install and delete. Loading the library and running it stay with `ms-launcher`.

Key items:
- `Waifu2xPackage`, `package()`: the pin of this platform, or the capability table's typed "no".
- `probe()` + `Waifu2xProbe` / `Waifu2xProbeState`: stat-only, no network.
- `legacy_install_present()`: whether a pre-generation install sits under the root.
- `install()` + `Waifu2xInstallError` / `Waifu2xInstallProgress`, `delete()`: see `waifu2x/install.rs`.

Notes:
- The layout under a root (`data_dir()/waifu2x`): `gen-<sha256 prefix>/<dir>/` per pin, the `active`
  marker naming the generation in use. Available means the marker names THIS pin's generation and
  that generation holds the library and the model folder; a tree without the marker (a legacy
  unversioned install, or a switch that never completed) is not available and gets reinstalled.
- Which OS has a package at all is `PlatformFeature::Waifu2xUpscaler`, never a `cfg` here.
*/

use std::path::{Path, PathBuf};

use ms_platform::{PlatformFeature, Unavailable};

#[cfg(not(target_arch = "wasm32"))]
mod install;
#[cfg(not(target_arch = "wasm32"))]
pub use install::{Waifu2xInstallError, Waifu2xInstallProgress, delete, install};

/// The pinned waifu2x release package of one platform: where it unpacks and what the download must
/// match. Pins come from the release assets themselves (GitHub's size and `sha256:` digest agree
/// with the hashed bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Waifu2xPackage {
    /// Top-level folder of the archive, unpacked as `<generation>/<dir>`.
    pub dir: &'static str,
    /// The shared library inside `dir`.
    pub library: &'static str,
    /// The model folder inside `dir`.
    pub model_dir: &'static str,
    /// Archive file name (also the staged `.download/<archive>` name).
    pub archive: &'static str,
    /// Release asset URL.
    pub url: &'static str,
    /// Exact archive size in bytes.
    pub size: u64,
    /// sha256 of the archive (64 lowercase hex digits).
    pub sha256: &'static str,
}

/// The package of this build. Which OS builds have a package at all is decided by
/// `PlatformFeature::Waifu2xUpscaler` (Linux and Windows); this only picks the data.
#[cfg(target_os = "windows")]
const PLATFORM_PACKAGE: Waifu2xPackage = Waifu2xPackage {
    dir: "Win",
    library: "waifu2x-ncnn-vulkan.dll",
    model_dir: "models-cunet",
    archive: "Win.zip",
    url: "https://github.com/Vasyanator/libwaifu2x-ncnn-vulkan/releases/download/1.0/Win.zip",
    size: 36_873_220,
    sha256: "8a087d5f5f35a4eeaa29e95a10741cad1c7890d19c8ddff9a5f0eb78c8844fbb",
};

/// The package of this build (see the Windows twin above).
#[cfg(not(target_os = "windows"))]
const PLATFORM_PACKAGE: Waifu2xPackage = Waifu2xPackage {
    dir: "Lin",
    library: "libwaifu2x-ncnn-vulkan.so",
    model_dir: "models-cunet",
    archive: "Lin.zip",
    url: "https://github.com/Vasyanator/libwaifu2x-ncnn-vulkan/releases/download/1.0/Lin.zip",
    size: 36_131_839,
    sha256: "6379c582c3966173504f2ddc0da00fbb29f41528c12b108fe2691317ded2cc06",
};

/// The waifu2x package of this platform, or the typed "not on this platform" answer of the
/// capability table (macOS, Android and wasm have no package).
///
/// # Errors
/// The [`Unavailable`] of `PlatformFeature::Waifu2xUpscaler`.
pub fn package() -> Result<&'static Waifu2xPackage, Unavailable> {
    PlatformFeature::Waifu2xUpscaler.require().map(|()| &PLATFORM_PACKAGE)
}

/// Name of the marker file in the waifu2x root that names the ACTIVE generation folder. It is
/// replaced atomically (`ms_atomic_file`: temp + fsync + rename + directory fsync), so it always
/// names one complete generation.
const ACTIVE_MARKER: &str = "active";

/// The generation folder of `package`: `gen-<first 16 hex digits of its sha256>`. A new pin unpacks
/// into a new folder, so the current generation is never touched while the next one is being
/// published.
fn generation_name(package: &Waifu2xPackage) -> String {
    let prefix = package.sha256.get(..16).unwrap_or(package.sha256);
    format!("gen-{prefix}")
}

/// What [`probe`] found on this platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waifu2xProbeState {
    /// The active generation holds the library and the model folder.
    Available,
    /// The active generation is not this pin's, or it has no library.
    LibraryMissing,
    /// The library is there, the model folder is not.
    ModelsDirMissing,
    /// The capability table has no waifu2x here; nothing is ever downloaded.
    PlatformUnsupported(Unavailable),
}

/// Result of [`probe`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waifu2xProbe {
    /// Where the library is or would be; the root itself on an unsupported platform.
    pub library_path: PathBuf,
    /// Where the model folder is or would be; the root itself on an unsupported platform.
    pub model_dir: PathBuf,
    /// The answer.
    pub state: Waifu2xProbeState,
}

impl Waifu2xProbe {
    /// Whether the package can be used right now.
    #[must_use]
    pub fn is_available(&self) -> bool {
        self.state == Waifu2xProbeState::Available
    }
}

/// Resolves the package of this platform under `root`. Reads the small marker and stats two paths;
/// no network. Worker threads only, as every store probe.
#[must_use]
pub fn probe(root: &Path) -> Waifu2xProbe {
    match package() {
        Ok(package) => probe_package(root, package),
        Err(unavailable) => Waifu2xProbe { library_path: root.to_path_buf(), model_dir: root.to_path_buf(), state: Waifu2xProbeState::PlatformUnsupported(unavailable) },
    }
}

/// Whether `root` holds this platform's package in the unversioned layout of older builds
/// (`<root>/<dir>/<library>`, no generation). Such a tree is never [`Waifu2xProbeState::Available`]:
/// a run or a download replaces it, and [`delete`] does not reach it. `false` on a platform without
/// a package. Stat-only, worker threads only.
#[must_use]
pub fn legacy_install_present(root: &Path) -> bool {
    package().is_ok_and(|package| legacy_tree_present(root, package))
}

/// [`legacy_install_present`] of `package`.
fn legacy_tree_present(root: &Path, package: &Waifu2xPackage) -> bool {
    root.join(package.dir).join(package.library).is_file()
}

/// [`probe`] of a supported platform's `package`; see the file header for "available".
fn probe_package(root: &Path, package: &Waifu2xPackage) -> Waifu2xProbe {
    let generation = generation_name(package);
    let generation_dir = root.join(&generation);
    let library_path = generation_dir.join(package.dir).join(package.library);
    let model_dir = generation_dir.join(package.dir).join(package.model_dir);
    let active = std::fs::read_to_string(root.join(ACTIVE_MARKER)).is_ok_and(|marker| marker.trim() == generation);
    let state = if !active || !library_path.is_file() {
        Waifu2xProbeState::LibraryMissing
    } else if !model_dir.is_dir() {
        Waifu2xProbeState::ModelsDirMissing
    } else {
        Waifu2xProbeState::Available
    };
    Waifu2xProbe { library_path, model_dir, state }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
