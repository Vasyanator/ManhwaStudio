/*
File: crates/ms-installer/src/python_deps/runner.rs

Purpose:
Chooses the program that installs Python packages into an environment and builds its
install / uninstall commands.

Main responsibilities:
- `PipInstallRunner` (`uv` against an explicit interpreter, or `python -m pip`) and its
  resolution for an already-provisioned environment (`resolve_runtime_pip_runner`: uv next to
  the interpreter, `installer_files/uv`, uv on `PATH`, then `python -m pip`);
- find the `uv` executable inside an unpacked uv directory (`resolve_uv_executable`, shared
  with the uv provisioning in `utils.rs`);
- run `pip install` / `pip uninstall` through the runner under the retry rules of
  `crate::command_runner::run_command_with_retry` (`RetryRun`).

Notes:
Blocking: the run functions spawn processes and wait for them, so callers are worker threads.
Which specs to install and the progress reporting around them live in `install_steps.rs`.
*/

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::command_runner::{RetryRun, run_command_with_retry};

/// Finds the `uv` executable in an unpacked uv directory: `uv` / `bin/uv` (`uv.exe` /
/// `bin/uv.exe` on Windows) directly in `uv_dir` or in one of its immediate subdirectories.
///
/// # Errors
/// A localized message when `uv_dir` cannot be listed or holds no `uv` executable.
pub(crate) fn resolve_uv_executable(uv_dir: &Path) -> Result<PathBuf, String> {
    let candidates: &[&str] = if cfg!(windows) {
        &["uv.exe", "bin/uv.exe"]
    } else {
        &["uv", "bin/uv"]
    };

    for rel in candidates {
        let candidate = uv_dir.join(rel);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }

    let nested: Vec<_> = fs::read_dir(uv_dir)
        .map_err(|e| tf!("installer.utils.read_uv_dir_error", uv_dir = uv_dir.display(), e = e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| tf!("installer.utils.read_uv_dir_io_error", uv_dir = uv_dir.display(), e = e))?;

    for entry in nested {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        for rel in candidates {
            let candidate = path.join(rel);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }

    Err(tf!("installer.utils.uv_executable_not_found_error", uv_dir = uv_dir.display()))
}

/// Which program installs Python packages into the managed environment.
#[derive(Debug)]
pub enum PipInstallRunner {
    /// A resolved `uv` executable driving `uv pip ...` against an explicit interpreter.
    Uv(PathBuf),
    /// Fallback: the environment's own `python -m pip`.
    PythonPip,
}

impl PipInstallRunner {
    /// Short display name of the runner for console lines (`uv pip (<path>)` / `python -m pip`).
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Uv(path) => format!("uv pip ({})", path.display()),
            Self::PythonPip => "python -m pip".to_string(),
        }
    }
}

/// Picks the package installer for an already-provisioned environment: the `uv`
/// next to the interpreter, then the installer-managed `installer_files/uv`, then
/// any `uv` on `PATH`, and finally `python -m pip`.
pub fn resolve_runtime_pip_runner(root_dir: &Path, python_exe: &Path) -> PipInstallRunner {
    let uv_name = if cfg!(target_os = "windows") {
        "uv.exe"
    } else {
        "uv"
    };
    if let Some(env_uv) = python_exe
        .parent()
        .map(|python_dir| python_dir.join(uv_name))
        .filter(|candidate| candidate.is_file())
    {
        return PipInstallRunner::Uv(env_uv);
    }

    let bundled_uv_dir = root_dir.join("installer_files").join("uv");
    if bundled_uv_dir.is_dir()
        && let Ok(uv_exe) = resolve_uv_executable(&bundled_uv_dir)
    {
        return PipInstallRunner::Uv(uv_exe);
    }
    find_executable_on_path(uv_name)
        .map(PipInstallRunner::Uv)
        .unwrap_or(PipInstallRunner::PythonPip)
}

fn find_executable_on_path(name: &str) -> Option<PathBuf> {
    let paths = env::var_os("PATH")?;
    env::split_paths(&paths)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

fn run_uv_pip_install_with_retry(
    uv_exe: &Path,
    python_exe: &Path,
    cwd: &Path,
    pip_args: &[&str],
    run: RetryRun<'_>,
) -> Result<(), String> {
    let python_arg = python_exe.to_string_lossy().into_owned();
    let mut args = vec![
        "pip".to_string(),
        "install".to_string(),
        "--python".to_string(),
        python_arg,
    ];
    args.extend(pip_args.iter().map(|arg| (*arg).to_string()));
    let args_ref = args.iter().map(String::as_str).collect::<Vec<_>>();
    run_command_with_retry(uv_exe, cwd, &args_ref, run, &[])
}

/// Runs `pip install <pip_args>` into `python_exe`'s environment through `pip_runner`
/// (`uv pip install --python <py>` or `python -m pip install`) under the retry rules of `run`.
///
/// # Errors
/// See `run_command_with_retry`.
pub(crate) fn run_pip_install_with_retry(
    pip_runner: &PipInstallRunner,
    python_exe: &Path,
    cwd: &Path,
    pip_args: &[&str],
    run: RetryRun<'_>,
) -> Result<(), String> {
    match pip_runner {
        PipInstallRunner::Uv(uv_exe) => run_uv_pip_install_with_retry(
            uv_exe,
            python_exe,
            cwd,
            pip_args,
            run,
        ),
        PipInstallRunner::PythonPip => {
            let mut args = vec!["-m".to_string(), "pip".to_string(), "install".to_string()];
            args.extend(pip_args.iter().map(|arg| (*arg).to_string()));
            let args_ref = args.iter().map(String::as_str).collect::<Vec<_>>();
            run_command_with_retry(python_exe, cwd, &args_ref, run, &[])
        }
    }
}

/// Uninstalls `names` from `python_exe`'s environment through `pip_runner`
/// (`uv pip uninstall --python <py> <names…>` or `python -m pip uninstall -y <names…>`) under
/// the retry rules of `run`. Does nothing when `names` is empty.
///
/// # Errors
/// See `run_command_with_retry`.
pub(crate) fn run_pip_uninstall_with_retry(
    pip_runner: &PipInstallRunner,
    python_exe: &Path,
    cwd: &Path,
    names: &[String],
    run: RetryRun<'_>,
) -> Result<(), String> {
    if names.is_empty() {
        return Ok(());
    }
    let (executable, mut args) = match pip_runner {
        PipInstallRunner::Uv(uv_exe) => (
            uv_exe.as_path(),
            vec![
                "pip".to_string(),
                "uninstall".to_string(),
                "--python".to_string(),
                python_exe.to_string_lossy().into_owned(),
            ],
        ),
        PipInstallRunner::PythonPip => (
            python_exe,
            vec!["-m".to_string(), "pip".to_string(), "uninstall".to_string(), "-y".to_string()],
        ),
    };
    args.extend(names.iter().cloned());
    let args_ref = args.iter().map(String::as_str).collect::<Vec<_>>();
    run_command_with_retry(executable, cwd, &args_ref, run, &[])
}
