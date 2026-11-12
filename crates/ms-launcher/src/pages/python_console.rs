/*
File: crates/ms-launcher/src/pages/python_console.rs

Purpose:
The lifetime of one Python environment console session as an environment job: the whole time
the console's shell runs it holds the env-job slot and the AI backend's maintenance lease
(`env_maintenance`, kind `EnvJobKind::PythonConsole`), because any command typed there may
change the environment.

Main responsibilities:
- `ConsoleSession`: the GUI side of a running session (start, send a command, stop, poll); its
  `Drop` asks the session to end, so every way the page lets go of it (Stop, page close,
  launcher exit, app exit) ends the shell and frees the lease and the slot;
- `run_session`: the job-thread loop that spawns the shell (only once the lease is held),
  forwards commands, and ends it on Stop, on a dropped GUI side or when the shell exits itself;
- `ConsoleShell`: the seam to the real OS shell (`settings_page.rs` implements it), so the loop
  is tested without a Python environment;
- the GUI side's emergency kill: the job thread hands a `shell_tree::TreeKiller` over with
  `Started`, and dropping the session fires it (non-blocking), so the tree cannot outlive an app
  that exits before the job thread runs.

Notes:
- The loop runs inside `start_env_job`'s `work`: when it returns, `env_maintenance` releases
  the lease and then the slot (reverse order of taking them), also during a panic unwind. The
  shell's tree (`shell_tree::ShellTree`) is ended before the loop returns on every end path
  (Stop, a dropped GUI side, the shell's own exit, a failed status query), and by its own `Drop`
  when the job thread unwinds, which happens before the lease is released.
- Native only, like the installer and the backend supervisor the session composes.
*/

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::time::Duration;

use ms_installer::python_deps::{EnvJobKind, PythonEnvJob};
use ms_log::runtime_log;
use ms_settings_ui::ai_backend_supervisor::AiBackendHandle;

use crate::pages::env_maintenance::{self, EnvJobError, EnvJobHandle, EnvJobPoll, EnvJobStartError};
use crate::pages::shell_tree::TreeKiller;

/// How often the job thread checks whether the shell exited while no control message arrives.
const SHELL_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Name of the session's job thread.
const SESSION_THREAD_NAME: &str = "launcher-python-console";


/// Text the console view appends to its output, sent by the shell's I/O threads and the session.
#[derive(Debug)]
pub(crate) enum PythonConsoleEvent {
    /// The lease is held and the shell runs: commands are accepted from now on. Carries the
    /// tree's emergency kill for the GUI side (`None` for a shell without one, i.e. tests).
    Started(Option<TreeKiller>),
    /// Shell output (stdout, or stderr already marked as such).
    Output(String),
    /// A localized error line of the shell's I/O.
    Error(String),
}

/// What the GUI tells the session's job thread.
#[derive(Debug)]
enum ConsoleControl {
    /// One command line for the shell's stdin.
    Command(String),
    /// End the session: kill and reap the shell.
    Stop,
}

/// How a session ended. Whatever the variant, the shell is gone and the lease and the slot are
/// released once the GUI sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConsoleSessionEnd {
    /// Ended before the shell was spawned (stopped while the backend was being stopped).
    Cancelled,
    /// The shell could not be started; carries the localized reason.
    StartFailed(String),
    /// Stopped by the user or by the GUI side going away; the shell was killed and reaped.
    Stopped,
    /// The shell exited by itself (e.g. `exit`); carries its exit status as displayed.
    Exited(String),
    /// The shell's status could not be read; it was killed and reaped. Carries the OS error.
    WaitFailed(String),
}

/// The running OS shell, as the session loop drives it. Implemented by the settings page's
/// shell runtime; tests use a fake.
pub(crate) trait ConsoleShell {
    /// Queues one command line for the shell's stdin.
    ///
    /// # Errors
    /// The localized reason the command could not be queued.
    fn send(&self, command: String) -> Result<(), String>;

    /// Non-blocking check whether the shell exited (it is not reaped yet: see `shell_tree`).
    ///
    /// # Errors
    /// The OS error of the status query, as text.
    fn has_exited(&mut self) -> Result<bool, String>;

    /// Ends the shell and every process it started (`shell_tree::ShellTree::end`), waits for
    /// them (bounded) and reaps the shell, so nothing of the session runs once this returns.
    /// Returns the shell's exit status as displayed. Logs failures.
    fn end_tree(self) -> String;

    /// The tree's non-blocking emergency kill for the GUI side.
    fn killer(&self) -> Option<TreeKiller>;
}

/// The job-thread body of one session. Spawns the shell through `spawn` (unless the session was
/// already stopped), reports `Started`, then forwards commands until a Stop, a dropped control
/// channel (the GUI side is gone) or the shell's own exit. Returns only once the shell is gone.
fn run_session<S, F>(spawn: F, control_rx: &Receiver<ConsoleControl>, event_tx: &Sender<PythonConsoleEvent>) -> ConsoleSessionEnd
where
    S: ConsoleShell,
    F: FnOnce(Sender<PythonConsoleEvent>) -> Result<S, String>,
{
    // The lease may have taken a while (the backend was stopped): the session may have been
    // stopped meanwhile, and then no shell is started at all.
    let mut pending = Vec::new();
    loop {
        match control_rx.try_recv() {
            Ok(ConsoleControl::Command(command)) => pending.push(command),
            Ok(ConsoleControl::Stop) | Err(TryRecvError::Disconnected) => {
                runtime_log::log_info("[python-console] session stopped before the shell started");
                return ConsoleSessionEnd::Cancelled;
            }
            Err(TryRecvError::Empty) => break,
        }
    }
    let mut shell = match spawn(event_tx.clone()) {
        Ok(shell) => shell,
        Err(reason) => {
            runtime_log::log_error(format!("[python-console] failed to start the shell: {reason}"));
            return ConsoleSessionEnd::StartFailed(reason);
        }
    };
    runtime_log::log_info("[python-console] shell started; the AI backend stays stopped until the console stops");
    notify(event_tx, PythonConsoleEvent::Started(shell.killer()));
    for command in pending {
        forward(&shell, command, event_tx);
    }
    loop {
        match control_rx.recv_timeout(SHELL_POLL_INTERVAL) {
            Ok(ConsoleControl::Command(command)) => forward(&shell, command, event_tx),
            Ok(ConsoleControl::Stop) | Err(RecvTimeoutError::Disconnected) => {
                shell.end_tree();
                runtime_log::log_info("[python-console] shell stopped");
                return ConsoleSessionEnd::Stopped;
            }
            Err(RecvTimeoutError::Timeout) => match shell.has_exited() {
                Ok(true) => {
                    // A program it started in the background may still run: end the tree too.
                    let status = shell.end_tree();
                    runtime_log::log_info(format!("[python-console] shell exited by itself: {status}"));
                    return ConsoleSessionEnd::Exited(status);
                }
                Ok(false) => {}
                Err(err) => {
                    runtime_log::log_error(format!("[python-console] failed to poll the shell process: {err}"));
                    let status = shell.end_tree();
                    runtime_log::log_info(format!("[python-console] shell ended after the failed poll: {status}"));
                    return ConsoleSessionEnd::WaitFailed(err);
                }
            },
        }
    }
}

/// Queues `command` on `shell`; a failure is logged and shown in the console output.
fn forward(shell: &impl ConsoleShell, command: String, event_tx: &Sender<PythonConsoleEvent>) {
    if let Err(err) = shell.send(command) {
        runtime_log::log_error(format!("[python-console] failed to send a console command: {err}"));
        notify(event_tx, PythonConsoleEvent::Error(tf!("launcher.settings.shell_send_error", err = err)));
    }
}

/// Sends `event` to the console view. A closed channel means the view is gone and the session
/// is ending anyway, so the event has no reader; that is logged, not an error.
fn notify(event_tx: &Sender<PythonConsoleEvent>, event: PythonConsoleEvent) {
    if event_tx.send(event).is_err() {
        runtime_log::log_info("[python-console] console view gone; event dropped");
    }
}

/// One poll of a session.
#[derive(Debug)]
pub(crate) enum ConsoleSessionPoll {
    /// The session runs (or waits for the lease).
    Running,
    /// The session ended: how, or why it never ran (a refused lease, a lost job thread).
    Finished(Result<ConsoleSessionEnd, EnvJobError>),
}

/// The GUI side of a running console session. Dropping it ends the session (see the file
/// header); the job thread then kills the shell and releases the lease and the slot.
#[derive(Debug)]
pub(crate) struct ConsoleSession {
    job: EnvJobHandle<ConsoleSessionEnd>,
    control_tx: Sender<ConsoleControl>,
    event_rx: Receiver<PythonConsoleEvent>,
    /// `Started` was seen: the shell runs and accepts commands.
    started: bool,
    /// Stop was requested; the session is ending.
    stopping: bool,
    /// The running tree's emergency kill (from `Started`); cleared once the session ended.
    killer: Option<TreeKiller>,
}

impl ConsoleSession {
    /// Starts a session as environment job `PythonConsole`: the slot is taken here (GUI-safe,
    /// non-blocking), the backend lease and then `spawn` run on the job thread.
    ///
    /// # Errors
    /// [`EnvJobStartError::Busy`] when another environment job runs (nothing started; its
    /// message names that job), [`EnvJobStartError::Spawn`] when the job thread was refused.
    pub(crate) fn start<S, F>(backend: &AiBackendHandle, repaint: egui::Context, spawn: F) -> Result<Self, EnvJobStartError>
    where
        S: ConsoleShell,
        F: FnOnce(Sender<PythonConsoleEvent>) -> Result<S, String> + Send + 'static,
    {
        Self::start_via(spawn, |work| env_maintenance::start_env_job(EnvJobKind::PythonConsole, backend, SESSION_THREAD_NAME, repaint, work))
    }

    /// [`Self::start`] with the environment-job start injected (tests use their own slot and
    /// lease).
    fn start_via<S, F, J>(spawn: F, start_job: J) -> Result<Self, EnvJobStartError>
    where
        S: ConsoleShell,
        F: FnOnce(Sender<PythonConsoleEvent>) -> Result<S, String> + Send + 'static,
        J: FnOnce(Box<dyn FnOnce(&PythonEnvJob) -> ConsoleSessionEnd + Send>) -> Result<EnvJobHandle<ConsoleSessionEnd>, EnvJobStartError>,
    {
        let (control_tx, control_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let job = start_job(Box::new(move |_job: &PythonEnvJob| run_session(spawn, &control_rx, &event_tx)))?;
        Ok(Self { job, control_tx, event_rx, started: false, stopping: false, killer: None })
    }

    /// Whether the shell runs and accepts commands.
    pub(crate) fn is_started(&self) -> bool {
        self.started
    }

    /// Whether a Stop was requested and the session is ending.
    pub(crate) fn is_stopping(&self) -> bool {
        self.stopping
    }

    /// Queues one command line for the shell.
    ///
    /// # Errors
    /// The localized reason when the session no longer takes commands.
    pub(crate) fn send(&self, command: String) -> Result<(), String> {
        self.control_tx.send(ConsoleControl::Command(command)).map_err(|err| tf!("launcher.settings.shell_channel_closed_error", err = err))
    }

    /// Asks the session to end (idempotent). The end is seen through [`Self::poll`].
    pub(crate) fn stop(&mut self) {
        if !self.stopping {
            self.stopping = true;
            self.request_stop();
        }
    }

    /// Sends Stop; a closed channel means the job thread already ended (nothing left to stop).
    fn request_stop(&self) {
        if self.control_tx.send(ConsoleControl::Stop).is_err() {
            runtime_log::log_info("[python-console] stop requested after the session had ended");
        }
    }

    /// Drains the events that arrived (appending output through `on_output`) and reports
    /// whether the session ended. Non-blocking (GUI-safe). After `Finished`, drop the session.
    pub(crate) fn poll(&mut self, mut on_output: impl FnMut(&str)) -> ConsoleSessionPoll {
        // The job's answer is read BEFORE the events are drained: everything the session sent
        // was sent before it answered, so this drain sees all of it.
        let finished = self.job.poll();
        while let Ok(event) = self.event_rx.try_recv() {
            match event {
                PythonConsoleEvent::Started(killer) => {
                    self.started = true;
                    self.killer = killer;
                }
                PythonConsoleEvent::Output(text) | PythonConsoleEvent::Error(text) => on_output(&text),
            }
        }
        match finished {
            EnvJobPoll::Running => ConsoleSessionPoll::Running,
            EnvJobPoll::Finished(result) => {
                // The tree is gone (ended before the job answered): nothing left to kill.
                self.killer = None;
                ConsoleSessionPoll::Finished(result)
            }
        }
    }
}

impl Drop for ConsoleSession {
    /// Ends the session whatever path drops it: the tree is killed NOW from this thread
    /// (non-blocking signal / job call), because the process may exit before the job thread
    /// runs again; the job thread then still does its bounded waits and the reap if it gets to.
    /// Dropping `control_tx` right after also ends the loop (a disconnect); the explicit Stop
    /// only makes the intent visible in the log.
    fn drop(&mut self) {
        if let Some(killer) = self.killer.take()
            && killer.kill_now()
        {
            runtime_log::log_info("[python-console] console dropped: the shell's process tree was killed at once");
        }
        if !self.stopping {
            self.request_stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ConsoleSession, ConsoleSessionEnd, ConsoleSessionPoll, ConsoleShell, PythonConsoleEvent, run_session};
    use crate::pages::env_maintenance::{self, EnvJobError};
    use ms_installer::python_deps::{EnvJobKind, EnvJobSlot};
    use ms_settings_ui::ai_backend_maintenance::MaintenanceRefusal;
    use std::sync::mpsc::{self, Sender};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::{Duration, Instant};

    const WAIT: Duration = Duration::from_secs(20);

    /// Ordered record of what happened, shared by the fake shell, the fake lease and the test.
    type Events = Arc<Mutex<Vec<String>>>;

    fn push(events: &Events, event: impl Into<String>) {
        events.lock().unwrap_or_else(PoisonError::into_inner).push(event.into());
    }

    fn take(events: &Events) -> Vec<String> {
        events.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// A shell that records commands and kills; `exits_after` polls it reports an exit.
    struct FakeShell {
        events: Events,
        exits_after: Option<usize>,
        polls: usize,
    }

    impl ConsoleShell for FakeShell {
        fn send(&self, command: String) -> Result<(), String> {
            push(&self.events, format!("send {command}"));
            Ok(())
        }

        fn has_exited(&mut self) -> Result<bool, String> {
            self.polls += 1;
            Ok(self.exits_after.is_some_and(|after| self.polls >= after))
        }

        fn end_tree(self) -> String {
            push(&self.events, "end tree");
            "exit status: 0".to_string()
        }

        fn killer(&self) -> Option<super::TreeKiller> {
            None
        }
    }

    fn fake_spawn(events: &Events, exits_after: Option<usize>) -> impl FnOnce(Sender<PythonConsoleEvent>) -> Result<FakeShell, String> + Send + 'static {
        let events = Arc::clone(events);
        move |_tx| {
            push(&events, "spawn");
            Ok(FakeShell { events, exits_after, polls: 0 })
        }
    }

    #[test]
    fn stop_ends_the_shell_tree_after_forwarding_earlier_commands() {
        let events = Events::default();
        let (control_tx, control_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        control_tx.send(super::ConsoleControl::Command("pip list".into())).expect("send");
        let spawn = fake_spawn(&events, None);
        let worker = std::thread::spawn(move || run_session(spawn, &control_rx, &event_tx));
        // Stop only once the shell runs, so the pre-start check does not cancel the session.
        assert!(matches!(event_rx.recv_timeout(WAIT), Ok(PythonConsoleEvent::Started(None))));
        control_tx.send(super::ConsoleControl::Stop).expect("send stop");
        assert_eq!(worker.join().expect("session thread"), ConsoleSessionEnd::Stopped);
        assert_eq!(take(&events), ["spawn", "send pip list", "end tree"]);
    }

    #[test]
    fn a_dropped_gui_side_ends_the_session_like_stop() {
        let events = Events::default();
        let (control_tx, control_rx) = mpsc::channel::<super::ConsoleControl>();
        let (event_tx, event_rx) = mpsc::channel();
        let spawn = fake_spawn(&events, None);
        let worker = std::thread::spawn(move || run_session(spawn, &control_rx, &event_tx));
        assert!(matches!(event_rx.recv_timeout(WAIT), Ok(PythonConsoleEvent::Started(None))));
        drop(control_tx);
        assert_eq!(worker.join().expect("session thread"), ConsoleSessionEnd::Stopped);
        assert_eq!(take(&events), ["spawn", "end tree"]);
    }

    #[test]
    fn a_shell_that_exits_by_itself_ends_the_session_and_its_leftover_tree() {
        let events = Events::default();
        // Kept alive (not `_`): a dropped control side would end the session as a Stop.
        let (_control_tx, control_rx) = mpsc::channel::<super::ConsoleControl>();
        let (event_tx, _event_rx) = mpsc::channel();
        let end = run_session(fake_spawn(&events, Some(2)), &control_rx, &event_tx);
        assert_eq!(end, ConsoleSessionEnd::Exited("exit status: 0".into()));
        assert_eq!(take(&events), ["spawn", "end tree"], "what the shell left running is ended too");
    }

    #[test]
    fn a_session_stopped_before_the_lease_never_spawns_a_shell() {
        let events = Events::default();
        let (control_tx, control_rx) = mpsc::channel();
        let (event_tx, _event_rx) = mpsc::channel();
        control_tx.send(super::ConsoleControl::Stop).expect("send stop");
        assert_eq!(run_session(fake_spawn(&events, None), &control_rx, &event_tx), ConsoleSessionEnd::Cancelled);
        assert!(take(&events).is_empty(), "no shell was spawned");
    }

    #[test]
    fn a_shell_that_fails_to_start_is_reported() {
        let (_control_tx, control_rx) = mpsc::channel::<super::ConsoleControl>();
        let (event_tx, _event_rx) = mpsc::channel();
        let end = run_session(|_tx| -> Result<FakeShell, String> { Err("no shell".into()) }, &control_rx, &event_tx);
        assert_eq!(end, ConsoleSessionEnd::StartFailed("no shell".into()));
    }

    fn leaked_slot() -> &'static EnvJobSlot {
        Box::leak(Box::new(EnvJobSlot::new()))
    }

    /// A stand-in lease that records its release and whether the slot was still held then.
    struct FakeLease {
        slot: &'static EnvJobSlot,
        events: Events,
    }

    impl Drop for FakeLease {
        fn drop(&mut self) {
            push(&self.events, format!("lease released, slot held: {}", self.slot.running().is_some()));
        }
    }

    /// Waits until `slot` is free (the job thread finished releasing).
    fn wait_until_free(slot: &EnvJobSlot) {
        let deadline = Instant::now() + WAIT;
        while slot.running().is_some() {
            assert!(Instant::now() < deadline, "the session did not release the slot in time");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A session started through the environment-job path with a fake lease.
    fn start_fake_session(slot: &'static EnvJobSlot, events: &Events) -> ConsoleSession {
        let lease_events = Arc::clone(events);
        ConsoleSession::start_via(fake_spawn(events, None), move |work| {
            env_maintenance::start_with(
                EnvJobKind::PythonConsole,
                || slot.try_begin(EnvJobKind::PythonConsole),
                move || {
                    push(&lease_events, "lease acquired");
                    Ok(FakeLease { slot, events: lease_events })
                },
                "test-python-console",
                egui::Context::default(),
                work,
            )
        })
        .expect("a free slot starts the session")
    }

    /// Polls `session` until the shell runs.
    fn wait_started(session: &mut ConsoleSession) {
        let deadline = Instant::now() + WAIT;
        while !session.is_started() {
            assert!(matches!(session.poll(|_| {}), ConsoleSessionPoll::Running), "the session ended before it started");
            assert!(Instant::now() < deadline, "the shell did not start in time");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn dropping_a_running_session_ends_the_shell_tree_then_releases_lease_then_slot() {
        let slot = leaked_slot();
        let events = Events::default();
        let mut session = start_fake_session(slot, &events);
        assert_eq!(slot.running(), Some(EnvJobKind::PythonConsole), "the slot is held while the console runs");
        wait_started(&mut session);
        drop(session);
        wait_until_free(slot);
        assert_eq!(take(&events), ["lease acquired", "spawn", "end tree", "lease released, slot held: true"]);
    }

    #[test]
    fn stop_ends_the_session_and_its_end_is_reported_once_lease_and_slot_are_free() {
        let slot = leaked_slot();
        let events = Events::default();
        let mut session = start_fake_session(slot, &events);
        wait_started(&mut session);
        session.stop();
        let deadline = Instant::now() + WAIT;
        let end = loop {
            match session.poll(|_| {}) {
                ConsoleSessionPoll::Finished(result) => break result,
                ConsoleSessionPoll::Running => {
                    assert!(Instant::now() < deadline, "the session did not end in time");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        };
        assert_eq!(end, Ok(ConsoleSessionEnd::Stopped));
        assert_eq!(slot.running(), None, "the slot is free once the end is visible");
        assert_eq!(take(&events), ["lease acquired", "spawn", "end tree", "lease released, slot held: true"]);
    }

    #[test]
    fn a_busy_slot_refuses_the_session_and_a_refused_lease_spawns_no_shell() {
        let slot = leaked_slot();
        let events = Events::default();
        let running = slot.try_begin(EnvJobKind::TorchUpgrade).expect("free slot");
        let busy = ConsoleSession::start_via(fake_spawn(&events, None), |work| {
            env_maintenance::start_with(
                EnvJobKind::PythonConsole,
                || slot.try_begin(EnvJobKind::PythonConsole),
                || -> Result<(), MaintenanceRefusal> { panic!("the lease must not be requested for a busy slot") },
                "test-python-console-busy",
                egui::Context::default(),
                work,
            )
        });
        assert!(matches!(busy, Err(env_maintenance::EnvJobStartError::Busy(_))));
        drop(running);

        let mut refused = ConsoleSession::start_via(fake_spawn(&events, None), |work| {
            env_maintenance::start_with(
                EnvJobKind::PythonConsole,
                || slot.try_begin(EnvJobKind::PythonConsole),
                || -> Result<(), MaintenanceRefusal> { Err(MaintenanceRefusal::Timeout) },
                "test-python-console-refused",
                egui::Context::default(),
                work,
            )
        })
        .expect("a free slot starts the job thread");
        let deadline = Instant::now() + WAIT;
        let end = loop {
            match refused.poll(|_| {}) {
                ConsoleSessionPoll::Finished(result) => break result,
                ConsoleSessionPoll::Running => {
                    assert!(Instant::now() < deadline, "the refusal did not arrive in time");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        };
        assert_eq!(end, Err(EnvJobError::Maintenance(MaintenanceRefusal::Timeout)));
        assert!(take(&events).is_empty(), "no shell without the lease");
        assert_eq!(slot.running(), None);
    }
}
