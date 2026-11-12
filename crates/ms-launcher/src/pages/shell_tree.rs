/*
File: crates/ms-launcher/src/pages/shell_tree.rs

Purpose:
The Python console's shell as the root of its own process TREE, so a console session can end
everything the shell started (a running `pip`, `python`) before the AI backend's maintenance
lease is released.

Main responsibilities:
- `ShellTree::spawn`: starts the shell as a tree root (unix: its own process group, whose id is
  the shell's pid; Windows: a fresh job object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`);
- `ShellTree::end`: ends the tree with bounded waits and reaps the shell (job thread). Its `Drop`
  runs the same end when `end` was not called, so a panic unwinding the session's job thread
  still ends the tree before `env_maintenance` releases the lease;
- `TreeKiller`: a cheap, non-blocking "end it NOW" handle for the GUI side, used when the
  console is dropped (page close, app exit) so the tree cannot outlive a process that exits
  before the job thread gets to run.

Notes:
- unix end: SIGTERM to the group, up to `TERM_GRACE` for it to empty, SIGKILL, up to
  `KILL_WAIT` more. Exit detection uses `waitid(.., WNOWAIT)` so the shell stays a zombie (its pid
  reserved) until the group was signalled; the shell is reaped under `TreeShared::reaped`'s lock,
  and `TreeKiller` signals only while it is unreaped, so neither side signals a recycled group id.
  Limits: a process that left the group (`setsid`) escapes; one owned by another user (`sudo`)
  answers EPERM, is counted as alive and survives (logged after the bounded waits).
- Windows end: `TerminateJobObject`, then up to `KILL_WAIT` until the job has no active process
  (`JobObjectBasicAccountingInformation`). The shell is assigned to the job right after its spawn,
  so a process it started in that instant would escape (recorded in `STATE.md`).
- The Windows job code mirrors `ms_sysprobe::python_manager`'s kill-on-close job, which cannot be
  terminated or queried from outside; consolidating both there is a separate task.
*/

use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use std::sync::Arc;
#[cfg(unix)]
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use ms_log::runtime_log;

/// How long the tree gets after SIGTERM before it is SIGKILLed (unix).
#[cfg(unix)]
const TERM_GRACE: Duration = Duration::from_secs(2);

/// How long to wait for the tree to disappear after the hard kill before giving up (logged).
const KILL_WAIT: Duration = Duration::from_secs(2);

/// Poll step of the bounded waits.
const POLL_STEP: Duration = Duration::from_millis(20);

/// What the job thread and the GUI-side [`TreeKiller`] share about one tree.
#[derive(Debug)]
struct TreeShared {
    /// The shell's process-group id (its pid), always > 1.
    #[cfg(unix)]
    pgid: libc::pid_t,
    /// `true` once the shell was reaped: from then on its pid may be recycled, so the group id
    /// must not be signalled by the GUI side. Read and written under the lock, with the reap.
    #[cfg(unix)]
    reaped: Mutex<bool>,
    /// The job the shell (and everything it starts) runs in.
    #[cfg(windows)]
    job: windows_job::Job,
}

/// The shell process as the root of its own tree. Owned by the console session's job thread.
#[derive(Debug)]
pub(crate) struct ShellTree {
    child: Child,
    shared: Arc<TreeShared>,
    /// `end` already ran; `Drop` then has nothing to do.
    ended: bool,
}

impl ShellTree {
    /// Spawns `command` as the root of a new process tree. Blocking (process spawn): job thread
    /// only. A shell that could not be made a tree root is killed and reaped before the error.
    ///
    /// # Errors
    /// The spawn failure, or (Windows) the job-object failure, as text the caller localizes.
    pub(crate) fn spawn(command: Command) -> Result<Self, String> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            let mut command = command;
            command.process_group(0);
            let mut child = command.spawn().map_err(|err| format!("could not start the shell: {err}"))?;
            let pgid = match libc::pid_t::try_from(child.id()) {
                // `kill(-1, ..)` would signal every process of the user and `kill(0, ..)` our own
                // group: a group id must be a real child's pid, never 0 or 1.
                Ok(pgid) if pgid > 1 => pgid,
                other => {
                    kill_and_reap(&mut child);
                    return Err(format!("the shell's pid {} is not a usable process-group id ({other:?})", child.id()));
                }
            };
            Ok(Self { child, shared: Arc::new(TreeShared { pgid, reaped: Mutex::new(false) }), ended: false })
        }
        #[cfg(windows)]
        {
            let job = windows_job::Job::create()?;
            let mut command = command;
            let mut child = command.spawn().map_err(|err| format!("could not start the shell: {err}"))?;
            if let Err(err) = job.assign(&child) {
                kill_and_reap(&mut child);
                return Err(err);
            }
            Ok(Self { child, shared: Arc::new(TreeShared { job }), ended: false })
        }
    }

    /// The shell's stdio pipes (each `None` when not piped or already taken).
    pub(crate) fn take_stdio(&mut self) -> (Option<ChildStdin>, Option<ChildStdout>, Option<ChildStderr>) {
        (self.child.stdin.take(), self.child.stdout.take(), self.child.stderr.take())
    }

    /// The GUI-side emergency handle of this tree.
    pub(crate) fn killer(&self) -> TreeKiller {
        TreeKiller(Arc::clone(&self.shared))
    }

    /// Non-blocking: whether the shell exited. Does NOT reap it on unix (`WNOWAIT`), so its pid
    /// stays reserved until [`Self::end`] has signalled the group.
    ///
    /// # Errors
    /// The OS error of the status query, as text.
    pub(crate) fn has_exited(&mut self) -> Result<bool, String> {
        #[cfg(unix)]
        {
            let id = libc::id_t::try_from(self.shared.pgid).map_err(|err| err.to_string())?;
            // SAFETY: zeroed `siginfo_t` is the documented input for `WNOHANG` (si_pid stays 0
            // when nothing changed); `waitid` writes only into `info`, which outlives the call.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: plain FFI call with a valid out pointer; WNOWAIT leaves the child waitable.
            let result = unsafe { libc::waitid(libc::P_PID, id, &raw mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) };
            if result != 0 {
                return Err(std::io::Error::last_os_error().to_string());
            }
            // SAFETY: `waitid` returned success, so `info` is initialized for a child-state record.
            Ok(unsafe { info.si_pid() } != 0)
        }
        #[cfg(windows)]
        {
            self.child.try_wait().map(|status| status.is_some()).map_err(|err| err.to_string())
        }
    }

    /// Ends every process of the tree, waits for that (bounded, see the file header) and reaps
    /// the shell. Returns the shell's exit status as displayed (or the reap error). Blocking for
    /// at most the bounded waits: job thread only.
    pub(crate) fn end(mut self) -> String {
        self.end_inner()
    }

    /// [`Self::end`] for `&mut self` (shared with `Drop`); runs once.
    fn end_inner(&mut self) -> String {
        self.ended = true;
        #[cfg(unix)]
        {
            let pgid = self.shared.pgid;
            signal_group(pgid, libc::SIGTERM);
            if !self.wait_tree_gone(TERM_GRACE) {
                runtime_log::log_warn(format!("[python-console] process group {pgid} still alive after SIGTERM; sending SIGKILL"));
                signal_group(pgid, libc::SIGKILL);
                if !self.wait_tree_gone(KILL_WAIT) {
                    runtime_log::log_error(format!(
                        "[python-console] process group {pgid} still alive after SIGKILL (a member owned by another user, e.g. sudo?)"
                    ));
                }
            }
        }
        #[cfg(windows)]
        {
            self.shared.job.terminate();
            if !self.wait_tree_gone(KILL_WAIT) {
                runtime_log::log_error("[python-console] the shell's job still has running processes after TerminateJobObject");
            }
        }
        self.reap()
    }

    /// Reaps the shell (blocking `wait`; called once the tree was killed) and returns its
    /// status text. On unix the reap and the `reaped` flag move together under the lock.
    fn reap(&mut self) -> String {
        #[cfg(unix)]
        let mut reaped = self.shared.reaped.lock().unwrap_or_else(PoisonError::into_inner);
        let status = match self.child.wait() {
            Ok(status) => status.to_string(),
            Err(err) => {
                runtime_log::log_warn(format!("[python-console] failed to reap the shell process: {err}"));
                err.to_string()
            }
        };
        #[cfg(unix)]
        {
            *reaped = true;
        }
        status
    }

    /// Waits up to `limit` for the tree to be gone; returns whether it is.
    fn wait_tree_gone(&mut self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            if !self.tree_alive() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(POLL_STEP);
        }
    }

    /// unix: whether any member of the group other than an exited shell is still there. The
    /// exited shell is a zombie that keeps the group "alive" for `kill`, so it is reaped first
    /// (under the lock, with the flag). Windows: whether the job has an active process.
    fn tree_alive(&mut self) -> bool {
        #[cfg(unix)]
        {
            if matches!(self.has_exited(), Ok(true)) {
                let mut reaped = self.shared.reaped.lock().unwrap_or_else(PoisonError::into_inner);
                if let Err(err) = self.child.try_wait() {
                    runtime_log::log_warn(format!("[python-console] failed to reap the exited shell: {err}"));
                } else {
                    *reaped = true;
                }
            }
            group_alive(self.shared.pgid)
        }
        #[cfg(windows)]
        {
            self.shared.job.active_processes().is_none_or(|active| active > 0)
        }
    }
}

impl Drop for ShellTree {
    /// Ends the tree when [`ShellTree::end`] was not called (a panic unwinding the job thread,
    /// an early error return), so the lease is never released over a running tree.
    fn drop(&mut self) {
        if !self.ended {
            runtime_log::log_warn("[python-console] shell tree dropped without an explicit end; ending it now");
            let status = self.end_inner();
            runtime_log::log_info(format!("[python-console] shell ended on drop: {status}"));
        }
    }
}

/// The GUI side's handle to end a tree at once, without waiting (see the file header).
#[derive(Debug, Clone)]
pub(crate) struct TreeKiller(Arc<TreeShared>);

impl TreeKiller {
    /// Ends the tree NOW, non-blocking (signal sends / one job call; safe on the GUI thread).
    /// unix: SIGTERM then SIGKILL to the group, only while the shell is unreaped (its pid still
    /// reserved); Windows: `TerminateJobObject`. Returns whether a kill was sent.
    pub(crate) fn kill_now(&self) -> bool {
        #[cfg(unix)]
        {
            // `try_lock`: a held lock means the job thread is reaping the shell right now (it
            // ended the tree already); the GUI thread never waits for that.
            let reaped = match self.0.reaped.try_lock() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => return false,
            };
            if *reaped {
                return false;
            }
            signal_group(self.0.pgid, libc::SIGTERM);
            signal_group(self.0.pgid, libc::SIGKILL);
            drop(reaped);
            true
        }
        #[cfg(windows)]
        {
            self.0.job.terminate();
            true
        }
    }
}

/// Kills `child` unless it already exited, and reaps it; failures are logged.
fn kill_and_reap(child: &mut Child) {
    // An exited (and now reaped) shell needs no kill; a status error falls through to the kill.
    if let Ok(Some(_)) = child.try_wait() {
        return;
    }
    if let Err(err) = child.kill() {
        runtime_log::log_warn(format!("[python-console] failed to kill the shell process: {err}"));
    }
    if let Err(err) = child.wait() {
        runtime_log::log_warn(format!("[python-console] failed to reap the shell process: {err}"));
    }
}

/// Sends `signal` to process group `pgid` (> 1, see `ShellTree::spawn`). A group that no
/// longer exists (`ESRCH`) is the goal, not an error; any other failure is logged.
#[cfg(unix)]
fn signal_group(pgid: libc::pid_t, signal: libc::c_int) {
    // SAFETY: `kill` takes plain integers and touches no memory of ours; a negative pid
    // addresses the process group `pgid`, which `ShellTree::spawn` proved is > 1.
    let result = unsafe { libc::kill(-pgid, signal) };
    if result != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ESRCH) {
            runtime_log::log_warn(format!("[python-console] signal {signal} to process group {pgid} failed: {err}"));
        }
    }
}

/// Whether any process of group `pgid` (> 1) still exists (`EPERM` counts as existing).
#[cfg(unix)]
fn group_alive(pgid: libc::pid_t) -> bool {
    // SAFETY: signal 0 only checks for existence; plain integers, no memory involved.
    let result = unsafe { libc::kill(-pgid, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// The Windows job object of one shell tree.
#[cfg(windows)]
mod windows_job {
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    use ms_log::runtime_log;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
        QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
    };

    /// An owned job handle with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`: closing it (on drop)
    /// ends every process still in the job.
    #[derive(Debug)]
    pub(super) struct Job(HANDLE);

    // SAFETY: a job handle is a kernel object reference; the calls made on it (terminate,
    // query, assign) are thread-safe, and it is closed exactly once, in `Drop`, when the last
    // `Arc<TreeShared>` owner lets go.
    unsafe impl Send for Job {}
    // SAFETY: see `Send`; no call mutates Rust-side state.
    unsafe impl Sync for Job {}

    fn last_error() -> u32 {
        // SAFETY: reads the calling thread's last-error code; no preconditions.
        unsafe { GetLastError() }
    }

    impl Job {
        /// Creates an unnamed kill-on-close job.
        pub(super) fn create() -> Result<Self, String> {
            // SAFETY: null attributes and name create an unnamed job owned by this process.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(format!("CreateJobObjectW failed with Windows error {}", last_error()));
            }
            let job = Self(handle);
            let len = u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()).map_err(|err| err.to_string())?;
            // SAFETY: all-zero is a valid value of this plain-data struct; only LimitFlags is set.
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: valid job handle, a pointer to an initialized struct of exactly `len` bytes.
            let ok = unsafe { SetInformationJobObject(job.0, JobObjectExtendedLimitInformation, std::ptr::addr_of!(limits).cast(), len) };
            if ok == 0 {
                return Err(format!("SetInformationJobObject(KILL_ON_JOB_CLOSE) failed with Windows error {}", last_error()));
            }
            Ok(job)
        }

        /// Puts `child` into the job.
        pub(super) fn assign(&self, child: &Child) -> Result<(), String> {
            // SAFETY: valid job handle; the process handle is owned by `child` and stays valid
            // for the call; assignment transfers no ownership.
            let ok = unsafe { AssignProcessToJobObject(self.0, child.as_raw_handle()) };
            if ok == 0 {
                return Err(format!("AssignProcessToJobObject failed with Windows error {}", last_error()));
            }
            Ok(())
        }

        /// Ends every process in the job (non-blocking; termination completes asynchronously).
        pub(super) fn terminate(&self) {
            // SAFETY: valid job handle; exit code 1 for the terminated processes.
            if unsafe { TerminateJobObject(self.0, 1) } == 0 {
                runtime_log::log_warn(format!("[python-console] TerminateJobObject failed with Windows error {}", last_error()));
            }
        }

        /// Number of processes still active in the job; `None` when the query fails (logged).
        pub(super) fn active_processes(&self) -> Option<u32> {
            let len = u32::try_from(size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>()).ok()?;
            let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
            // SAFETY: valid job handle, a writable struct of exactly `len` bytes, null return length.
            let ok = unsafe { QueryInformationJobObject(self.0, JobObjectBasicAccountingInformation, std::ptr::addr_of_mut!(info).cast(), len, std::ptr::null_mut()) };
            if ok == 0 {
                runtime_log::log_warn(format!("[python-console] QueryInformationJobObject failed with Windows error {}", last_error()));
                return None;
            }
            Some(info.ActiveProcesses)
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle is owned by this value and closed exactly once here.
            if unsafe { CloseHandle(self.0) } == 0 {
                runtime_log::log_warn(format!("[python-console] CloseHandle(job) failed with Windows error {}", last_error()));
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::ShellTree;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    const WAIT: Duration = Duration::from_secs(20);

    /// A real `sh` that started a background `sleep` and wrote its pid; the guard's `Drop`
    /// ends the tree and removes the scratch dir, so a failing assertion leaks nothing.
    struct SleepingShell {
        tree: Option<ShellTree>,
        dir: PathBuf,
        sleep_pid: libc::pid_t,
    }

    impl SleepingShell {
        fn start(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("ms_launcher_shell_tree_{}_{name}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("create scratch dir");
            let pid_file = dir.join("sleep.pid");
            let mut command = std::process::Command::new("sh");
            command.arg("-c").arg(r#"sleep 20 & echo $! > "$1"; wait"#).arg("sh").arg(&pid_file);
            let mut guard = Self { tree: None, dir, sleep_pid: 0 };
            guard.tree = Some(ShellTree::spawn(command).expect("spawn the shell"));
            let deadline = Instant::now() + WAIT;
            guard.sleep_pid = loop {
                if let Some(pid) = std::fs::read_to_string(&pid_file).ok().and_then(|text| text.trim().parse::<libc::pid_t>().ok()) {
                    break pid;
                }
                assert!(Instant::now() < deadline, "the shell did not start its child in time");
                std::thread::sleep(Duration::from_millis(10));
            };
            assert!(process_running(guard.sleep_pid), "the child runs before the tree is ended");
            guard
        }

        fn wait_child_gone(&self) {
            let deadline = Instant::now() + WAIT;
            while process_running(self.sleep_pid) {
                assert!(Instant::now() < deadline, "the shell's child outlived its tree");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    impl Drop for SleepingShell {
        fn drop(&mut self) {
            // Dropping the tree ends it (ShellTree's own Drop) if a test did not.
            drop(self.tree.take());
            if let Err(err) = std::fs::remove_dir_all(&self.dir) {
                eprintln!("could not remove scratch dir {}: {err}", self.dir.display());
            }
        }
    }

    /// Whether `pid` is a live (not zombie) process. A zombie is dead: its reaper is init or a
    /// subreaper of the test environment, not this test.
    fn process_running(pid: libc::pid_t) -> bool {
        // SAFETY: signal 0 only checks for existence; plain integers, no memory involved.
        if unsafe { libc::kill(pid, 0) } != 0 {
            return false;
        }
        // Linux: `/proc/<pid>/stat` field 3 is the state; `Z` is a zombie. Elsewhere a process
        // that still answers is counted as running.
        std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |stat| {
            stat.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().next()).is_none_or(|state| state != "Z")
        })
    }

    #[test]
    fn end_ends_what_the_shell_started_and_reaps_the_shell() {
        let mut shell = SleepingShell::start("end");
        let tree = shell.tree.take().expect("tree");
        let killer = tree.killer();
        let status = tree.end();
        assert!(!status.is_empty());
        shell.wait_child_gone();
        assert!(!killer.kill_now(), "a reaped shell's group id is never signalled again");
    }

    #[test]
    fn dropping_the_tree_without_end_still_ends_it() {
        let mut shell = SleepingShell::start("drop");
        drop(shell.tree.take());
        shell.wait_child_gone();
    }

    #[test]
    fn the_gui_side_kill_ends_the_tree_without_waiting() {
        let mut shell = SleepingShell::start("kill_now");
        let mut tree = shell.tree.take().expect("tree");
        assert!(tree.killer().kill_now(), "an unreaped tree is signalled");
        shell.wait_child_gone();
        let deadline = Instant::now() + WAIT;
        while !tree.has_exited().expect("status") {
            assert!(Instant::now() < deadline, "the shell outlived the kill");
            std::thread::sleep(Duration::from_millis(10));
        }
        tree.end();
    }
}
