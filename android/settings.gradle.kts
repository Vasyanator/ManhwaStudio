// Gradle settings of the ManhwaStudio Android app: the `:app` module plus the
// `:winit-secondary-window` library module that lives in the winit fork's source.
//
// The native library, the bundled assets and the launcher icon are NOT produced by Gradle:
// `build-android.sh` in the repository root stages them into `app/src/main/` before it runs
// Gradle (see android/README.md). All repositories are declared here, centrally.

pluginManagement {
    repositories {
        google()
        mavenCentral()
        gradlePluginPortal()
    }
}

// Rust crates that ship an Android (Gradle) component inside their source are located through
// `cargo metadata`, so the component always matches the crate Cargo resolved: a crates.io
// release, a git checkout or a local `[patch]` path alike. One query serves every lookup.
val cargoPackages: List<Map<String, Any?>> by lazy {
    val repoRoot = settingsDir.parentFile
    val metadata = providers.exec {
        workingDir = repoRoot
        commandLine(
            "cargo", "metadata", "--format-version", "1",
            "--filter-platform", "aarch64-linux-android",
            "--manifest-path", File(repoRoot, "Cargo.toml").path,
        )
    }.standardOutput.asText.get()
    @Suppress("UNCHECKED_CAST")
    (groovy.json.JsonSlurper().parseText(metadata) as Map<String, Any?>)["packages"] as List<Map<String, Any?>>
}

/** Source directory of the resolved Cargo package [name]; [purpose] names it in the error. */
fun cargoPackageDir(name: String, purpose: String): File {
    val manifestPaths = cargoPackages.filter { it["name"] == name }.map { it["manifest_path"] as String }.distinct()
    val manifestPath = manifestPaths.singleOrNull()
        ?: throw GradleException(
            "cargo metadata lists ${manifestPaths.size} $name packages (expected exactly one); " +
                "$purpose cannot be found",
        )
    return File(manifestPath).parentFile
}

// The Kotlin half of `rustls-platform-verifier` (Maven `org.rustls:rustls-platform-verifier`) is
// served by the crate's GitHub Maven archive; its version must EQUAL the resolved
// `rustls-platform-verifier-android` crate version (that crate exists only to carry it; since
// 0.2.0 it no longer ships the AAR in its source). Published to `:app` as a Gradle extra.
val rustlsPlatformVerifierVersion: String by lazy {
    val versions = cargoPackages.filter { it["name"] == "rustls-platform-verifier-android" }.map { it["version"] as String }.distinct()
    versions.singleOrNull()
        ?: throw GradleException(
            "cargo metadata lists ${versions.size} rustls-platform-verifier-android versions (expected exactly one); " +
                "the Android TLS verifier component version cannot be chosen",
        )
}
gradle.extra["rustlsPlatformVerifierVersion"] = rustlsPlatformVerifierVersion

// The Kotlin half of winit's secondary windows (`rs.winit.android.SecondaryWindowActivity`) is a
// Gradle library module INSIDE the winit fork's source (`android/winit-secondary-window`).
fun winitSecondaryWindowModuleDir(): File =
    File(cargoPackageDir("winit", "the winit secondary-window Android module"), "android/winit-secondary-window")

dependencyResolutionManagement {
    repositoriesMode.set(RepositoriesMode.FAIL_ON_PROJECT_REPOS)
    repositories {
        google()
        mavenCentral()
        maven {
            url = uri("https://github.com/rustls/rustls-platform-verifier/raw/maven-archive/android-release-support/maven/")
            content { includeGroup("org.rustls") }
        }
    }
}

rootProject.name = "ManhwaStudio"
include(":app")
include(":winit-secondary-window")
project(":winit-secondary-window").projectDir = winitSecondaryWindowModuleDir()
