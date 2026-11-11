/*
File: crates/ms-installer/src/command_runner.rs

Purpose:
Runs the installer's external commands (uv, pip, the app executable's `--version` probe) as
child processes, streaming their output and retrying failures.

Main responsibilities:
- `run_command_streaming`: spawn one command (no console window on Windows), forward every
  stdout / stderr line to the installer console sink, return the exit status and the joined
  output text;
- `run_command_with_retry` + `RetryRun`: retry a failed command up to a per-call-site budget
  after a capped 2 / 4 / 8 s backoff (`command_retry_delay`) that the cancel flag interrupts
  (`wait_unless_cancelled`).

Notes:
Blocking: callers are worker threads. A running child is never interrupted; cancel is checked
before every attempt and during the backoff. pip / uv exit codes cannot tell a network blip
from an unsatisfiable requirement, so every failure is retried.
*/

use std::io::{BufRead, BufReader, IsTerminal, Read};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use web_time::Duration;

use crate::install::InstallEvent;
use crate::utils::{apply_windows_no_window, send_console_line};

/// How a retried command is run: its user-facing name, the attempt budget, the console sink
/// (`None` = silent) and the cancel flag checked before every attempt and during the backoff.
#[derive(Clone, Copy)]
pub(crate) struct RetryRun<'a> {
    pub(crate) action_name: &'a str,
    pub(crate) attempts: usize,
    pub(crate) tx: Option<&'a mpsc::Sender<InstallEvent>>,
    pub(crate) cancel: &'a AtomicBool,
}

/// Wait before the retry that follows `failed_attempts` failed runs of a command: 2, 4, 8 s,
/// capped at 8 s.
fn command_retry_delay(failed_attempts: usize) -> Duration {
    let exponent = u32::try_from(failed_attempts.saturating_sub(1)).unwrap_or(u32::MAX).min(2);
    Duration::from_secs(2_u64 << exponent)
}

/// Sleeps `delay` in 100 ms slices through `sleep`, polling `cancel` before every slice.
/// Returns `true` as soon as the flag is seen (the wait is abandoned).
fn wait_unless_cancelled(delay: Duration, cancel: &AtomicBool, sleep: &dyn Fn(Duration)) -> bool {
    const SLICE: Duration = Duration::from_millis(100);
    let mut remaining = delay;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return true;
        }
        if remaining.is_zero() {
            return false;
        }
        let slice = remaining.min(SLICE);
        sleep(slice);
        remaining = remaining.saturating_sub(slice);
    }
}

/// Runs `executable` up to `run.attempts` times until it exits successfully, streaming its
/// output to the console sink.
///
/// Every failed run is retried after a capped exponential backoff (`command_retry_delay`).
/// pip / uv failures cannot be told apart (a network blip and an unsatisfiable requirement
/// both end in a non-zero exit), so every failure is retried and the attempt budget stays
/// small and per call site. `run.cancel` is checked before every attempt and during the
/// backoff; a running child process is not interrupted.
///
/// # Errors
/// The localized cancel text, a spawn failure, or the last output after the final attempt.
pub(crate) fn run_command_with_retry(
    executable: &Path,
    cwd: &Path,
    args: &[&str],
    run: RetryRun<'_>,
    extra_env: &[(&str, &str)],
) -> Result<(), String> {
    let RetryRun { action_name, attempts, tx, cancel } = run;
    let mut last_output = String::new();
    for attempt in 1..=attempts.max(1) {
        if cancel.load(Ordering::Relaxed) {
            return Err(tf!("installer.utils.command_cancelled_error", action_name = action_name));
        }
        if let Some(tx) = tx {
            send_console_line(tx, format!("$ {} {}", executable.display(), args.join(" ")));
            if attempts > 1 {
                send_console_line(tx, tf!("installer.utils.retry_attempt_status", attempt = attempt, attempts = attempts, action_name = action_name));
            }
        }

        let (status, output_text) = run_command_streaming(executable, cwd, args, tx, extra_env)?;
        last_output = output_text.trim().to_string();

        if status.success() {
            return Ok(());
        }

        if attempt < attempts {
            if let Some(tx) = tx {
                send_console_line(
                    tx,
                    tf!("installer.utils.retry_after_error_status", action_name = action_name),
                );
            }
            if wait_unless_cancelled(command_retry_delay(attempt), cancel, &std::thread::sleep) {
                return Err(tf!("installer.utils.command_cancelled_error", action_name = action_name));
            }
        }
    }

    Err(tf!("installer.utils.action_failed_after_retries_error", action_name = action_name, attempts = attempts, last_output = last_output))
}

/// Runs `executable` once in `cwd` with `args` and `extra_env`, forwarding every non-empty
/// output line to `tx` (when given) and returning the exit status plus stdout and stderr joined.
///
/// stderr is inherited instead of captured when this process's stderr is a terminal and the
/// command is `uv` (`should_inherit_command_stderr`); its text then reaches neither `tx` nor the
/// returned output.
///
/// # Errors
/// A localized message when the process cannot be spawned or waited for, or an output reader
/// thread panicked. A non-zero exit is NOT an error here: callers judge the status.
pub(crate) fn run_command_streaming(
    executable: &Path,
    cwd: &Path,
    args: &[&str],
    tx: Option<&mpsc::Sender<InstallEvent>>,
    extra_env: &[(&str, &str)],
) -> Result<(std::process::ExitStatus, String), String> {
    let mut cmd = std::process::Command::new(executable);
    let inherit_stderr = should_inherit_command_stderr(executable);
    apply_windows_no_window(&mut cmd);
    cmd.current_dir(cwd)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(if inherit_stderr {
            Stdio::inherit()
        } else {
            Stdio::piped()
        });
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| tf!("installer.utils.run_executable_error", executable = executable.display(), e = e))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| t!("installer.utils.no_process_stdout_error").to_string())?;
    let tx_out = tx.cloned();
    let out_handle = ms_thread::spawn(move || stream_reader_lines(stdout, tx_out));
    let err_handle = child.stderr.take().map(|stderr| {
        let tx_err = tx.cloned();
        ms_thread::spawn(move || stream_reader_lines(stderr, tx_err))
    });

    let status = child
        .wait()
        .map_err(|e| tf!("installer.utils.wait_python_process_error", e = e))?;
    let out_text = out_handle
        .join()
        .map_err(|_| t!("installer.utils.join_stdout_reader_error").to_string())?;
    let err_text = match err_handle {
        Some(handle) => handle
            .join()
            .map_err(|_| t!("installer.utils.join_stderr_reader_error").to_string())?,
        None => String::new(),
    };

    Ok((status, format!("{out_text}\n{err_text}")))
}

/// Whether `run_command_streaming` passes stderr through: only for `uv` under a terminal.
fn should_inherit_command_stderr(executable: &Path) -> bool {
    std::io::stderr().is_terminal()
        && executable
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| stem.eq_ignore_ascii_case("uv"))
}

/// Reads `reader` line by line until EOF or a read error, sending each non-empty line to `tx`
/// and returning the collected lines.
fn stream_reader_lines<R: Read>(reader: R, tx: Option<mpsc::Sender<InstallEvent>>) -> String {
    let mut collected = String::new();
    let mut br = BufReader::new(reader);
    let mut line = String::new();
    loop {
        line.clear();
        match br.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let printable = line.trim_end_matches(&['\r', '\n'][..]).to_string();
                if !printable.is_empty() {
                    if let Some(tx) = &tx {
                        send_console_line(tx, printable.clone());
                    }
                    collected.push_str(&printable);
                    collected.push('\n');
                }
            }
            Err(_) => break,
        }
    }
    collected
}

#[cfg(test)]
mod tests {
    use super::{command_retry_delay, wait_unless_cancelled};
    use std::time::Duration;

    #[test]
    fn command_retry_backoff_doubles_from_two_seconds_and_caps_at_eight() {
        let delays: Vec<u64> = (1..=5).map(|attempt| command_retry_delay(attempt).as_secs()).collect();
        assert_eq!(delays, vec![2, 4, 8, 8, 8]);
    }

    #[test]
    fn command_retry_wait_sleeps_in_slices_and_stops_on_cancel() {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, Ordering};

        let slices = Mutex::new(Vec::new());
        let cancel = AtomicBool::new(false);
        let record = |slice: Duration| {
            if let Ok(mut slices) = slices.lock() {
                slices.push(slice);
            }
        };
        assert!(!wait_unless_cancelled(Duration::from_millis(250), &cancel, &record));
        assert_eq!(slices.lock().map(|slices| slices.len()).unwrap_or(0), 3, "250 ms = 100 + 100 + 50 ms slices");

        // The flag set during the wait ends it at the next slice boundary.
        let cancel_on_sleep = |_slice: Duration| cancel.store(true, Ordering::Relaxed);
        assert!(wait_unless_cancelled(Duration::from_secs(8), &cancel, &cancel_on_sleep));
        assert!(wait_unless_cancelled(Duration::from_secs(8), &cancel, &|_| panic!("a set flag must not sleep")));
    }
}
