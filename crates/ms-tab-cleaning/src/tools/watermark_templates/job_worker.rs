/*
File: crates/ms-tab-cleaning/src/tools/watermark_templates/job_worker.rs

Purpose:
The one worker lifecycle of the «Водяные знаки» tool's long jobs (the template build /
extension and the chapter detection): one `ms_thread` worker per run, a cancel flag, progress
events and one end answer over a channel, a join when the answer arrives and a cancel + join on
drop.

Key structures:
- `JobWorker<P, E>`: the running worker; `P` is the job's progress type, `E` its end answer.
- `JobPoll<P, E>`: what one poll found (latest progress, the end or the loss).
- `JobLost`: the worker ended without an answer (it panicked).

Notes:
- The body runs to its end and returns `E`; it reads the cancel flag itself (between pages and
  inside the engine's per-page work), so a drop waits at most one page step.
- A closed channel on the worker side means the tool was dropped; the event is only logged.
- Logs carry `[cleaning::watermark_templates]` and the job's label.
*/

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

use ms_log::runtime_log;
use ms_thread::JoinHandle;

use super::store_jobs::LOG_TAG;

/// The worker ended without an answer (it panicked); the details are in the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct JobLost;

/// What one poll found.
pub(super) struct JobPoll<P, E> {
    /// The latest progress, if any arrived.
    pub(super) phase: Option<P>,
    /// The job's end, if it arrived (or the worker died).
    pub(super) end: Option<Result<E, JobLost>>,
}

/// One worker message.
enum JobEvent<P, E> {
    Progress(P),
    End(E),
}

/// A running job: progress `P`, end answer `E`.
pub(super) struct JobWorker<P, E> {
    /// The job's name in log lines ("template build", "detection").
    label: &'static str,
    rx: Receiver<JobEvent<P, E>>,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl<P: Send + 'static, E: Send + 'static> JobWorker<P, E> {
    /// Starts `body` on a worker thread named `thread_name`. `body` gets the cancel flag and a
    /// progress sink and returns the job's end answer.
    ///
    /// # Errors
    /// The OS refused the thread.
    pub(super) fn start(label: &'static str, thread_name: &str, body: impl FnOnce(&AtomicBool, &mut dyn FnMut(P)) -> E + Send + 'static) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let handle = ms_thread::Builder::new().name(thread_name.to_owned()).spawn(move || {
            let end = body(&worker_cancel, &mut |phase| send(label, &tx, JobEvent::Progress(phase)));
            send(label, &tx, JobEvent::End(end));
        })?;
        Ok(Self { label, rx, cancel, handle: Some(handle) })
    }
}

impl<P, E> JobWorker<P, E> {
    /// Test seam: a job whose worker died without answering.
    #[cfg(test)]
    pub(super) fn lost(label: &'static str) -> Self {
        let (tx, rx) = mpsc::channel();
        drop(tx);
        Self { label, rx, cancel: Arc::new(AtomicBool::new(false)), handle: None }
    }

    /// Asks the worker to stop; the body answers at its next check.
    pub(super) fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Drains the worker's messages.
    pub(super) fn poll(&mut self) -> JobPoll<P, E> {
        let mut phase = None;
        loop {
            match self.rx.try_recv() {
                Ok(JobEvent::Progress(next)) => phase = Some(next),
                Ok(JobEvent::End(end)) => {
                    self.join();
                    return JobPoll { phase, end: Some(Ok(end)) };
                }
                Err(TryRecvError::Empty) => return JobPoll { phase, end: None },
                Err(TryRecvError::Disconnected) => {
                    self.join();
                    runtime_log::log_error(format!("{LOG_TAG} {} worker ended without an answer", self.label));
                    return JobPoll { phase, end: Some(Err(JobLost)) };
                }
            }
        }
    }

    /// Joins the worker (it has sent its last message or died); a panic is logged.
    fn join(&mut self) {
        if let Some(handle) = self.handle.take()
            && handle.join().is_err()
        {
            runtime_log::log_error(format!("{LOG_TAG} {} worker panicked", self.label));
        }
    }
}

impl<P, E> Drop for JobWorker<P, E> {
    /// Cancels and joins a job still running: the body checks the flag between pages and
    /// inside each page step, so the wait is at most one page. Runs at studio teardown, on the
    /// teardown worker.
    fn drop(&mut self) {
        self.cancel();
        self.join();
    }
}

/// Sends one event; a closed channel means the tool was dropped (its `Drop` joins the worker
/// after cancelling it), so the event is only logged.
fn send<P, E>(label: &str, tx: &Sender<JobEvent<P, E>>, event: JobEvent<P, E>) {
    if tx.send(event).is_err() {
        runtime_log::log_info(format!("{LOG_TAG} {label} message discarded: the tool is gone"));
    }
}
