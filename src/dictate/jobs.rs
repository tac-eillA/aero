//! Worker-thread plumbing for Dictate.
//!
//! Every blocking call — microphone start/stop, WAV inspection, local speech
//! status, model install, transcription, and the model proposal run — happens
//! on a dedicated thread. The UI polls channels from its ticker and cancels
//! work through `Arc<AtomicBool>` flags, so no worker can hang the panel.

use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use aero::agent::CancellationHandle;
use aero::proposal;
use aero::recording::{self, Clip, Recording};
use aero::speech;

use crate::agent::{self, LocalConfig, Model};
use crate::graph::Graph;

use super::logic::{self, Failure, ReplyBuffer, WavInfo};

pub type Cancel = Arc<AtomicBool>;

/// How often the proposal worker checks its cancellation flag between events.
const PROPOSAL_POLL: Duration = Duration::from_millis(25);
/// Bounded drain after cancelling a model run, before the worker drops it.
const CANCEL_DRAIN: Duration = Duration::from_millis(300);

/// A one-result job: the completion channel plus its cancellation flag.
pub struct JobSlot<T> {
    pub rx: Receiver<T>,
    pub cancel: Cancel,
}

impl<T> JobSlot<T> {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
}

/// Poll interval while draining workers during real application exit.
const SHUTDOWN_POLL: Duration = Duration::from_millis(10);

struct TrackedJob {
    cancel: Option<Cancel>,
    /// Optional shared process-control cancellation handle (proposal runs) so
    /// exit shutdown can kill a tracked provider tree immediately, including
    /// for a dismissed panel whose ProposalJob was already dropped.
    cancel_handle: Option<CancellationHandle>,
    done: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

/// Process-wide registry of every live Dictate worker thread, including jobs
/// whose panel was already dismissed and whose channel/cancel handle was
/// dropped. Exit shutdown can therefore cancel and bounded-join them all.
static TRACKED_JOBS: Mutex<Vec<TrackedJob>> = Mutex::new(Vec::new());
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

struct DoneGuard(Arc<AtomicBool>);

impl Drop for DoneGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn lock_jobs() -> std::sync::MutexGuard<'static, Vec<TrackedJob>> {
    TRACKED_JOBS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Spawn and register a named worker thread. The registry entry remains until
/// the worker finishes (or a later shutdown joins it), so dismissing a panel
/// never loses the join handle.
fn spawn_tracked<F>(name: &str, cancel: Option<Cancel>, work: F) -> io::Result<()>
where
    F: FnOnce() + Send + 'static,
{
    spawn_tracked_with_handle(name, cancel, None, work)
}

fn spawn_tracked_with_handle<F>(
    name: &str,
    cancel: Option<Cancel>,
    cancel_handle: Option<CancellationHandle>,
    work: F,
) -> io::Result<()>
where
    F: FnOnce() + Send + 'static,
{
    let done = Arc::new(AtomicBool::new(false));
    let worker_done = Arc::clone(&done);
    let mut jobs = lock_jobs();
    if SHUTTING_DOWN.load(Ordering::SeqCst) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "speech workers are shutting down",
        ));
    }
    let mut finished = Vec::new();
    jobs.retain_mut(|record| {
        if record.done.load(Ordering::SeqCst) {
            if let Some(handle) = record.handle.take() {
                finished.push(handle);
            }
            false
        } else {
            true
        }
    });
    let handle = thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            let _done = DoneGuard(worker_done);
            work();
        })?;
    jobs.push(TrackedJob {
        cancel,
        cancel_handle,
        done,
        handle: Some(handle),
    });
    drop(jobs);
    for handle in finished {
        let _ = handle.join();
    }
    Ok(())
}

/// Spawn a named worker thread that runs `work` with a cancellation flag and
/// sends its single result back on the slot's channel.
pub fn spawn_job<T, F>(name: &str, work: F) -> std::io::Result<JobSlot<T>>
where
    T: Send + 'static,
    F: FnOnce(Cancel) -> T + Send + 'static,
{
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let flag = Arc::clone(&cancel);
    spawn_tracked(name, Some(Arc::clone(&cancel)), move || {
        let outcome = work(flag);
        let _ = tx.send(outcome);
    })?;
    Ok(JobSlot { rx, cancel })
}

/// Synchronously request cancellation of every tracked Dictate worker and
/// wait up to `timeout` for the threads to finish. Used at real exit (close or
/// app termination) so microphones, private WAV/transcript dirs, and partial
/// model downloads are cleaned up before the process goes away.
///
/// With `permanent = true` new workers are refused forever and any job still
/// running at the deadline is detached (the process is exiting). With
/// `permanent = false` (a close attempt that might still be vetoed by unsaved
/// work) leftovers stay registered and the spawn gate reopens.
pub fn shutdown_jobs_for_exit(timeout: Duration, permanent: bool) -> bool {
    let mut records = {
        let mut jobs = lock_jobs();
        SHUTTING_DOWN.store(true, Ordering::SeqCst);
        std::mem::take(&mut *jobs)
    };
    for record in &records {
        if let Some(cancel) = &record.cancel {
            cancel.store(true, Ordering::SeqCst);
        }
        if let Some(handle) = &record.cancel_handle {
            handle.cancel();
        }
    }
    let deadline = Instant::now() + timeout;
    let mut all_done = false;
    loop {
        let mut remaining = Vec::new();
        let mut finished = Vec::new();
        for mut record in records.drain(..) {
            if record.done.load(Ordering::SeqCst) {
                if let Some(handle) = record.handle.take() {
                    finished.push(handle);
                }
            } else {
                remaining.push(record);
            }
        }
        for handle in finished {
            let _ = handle.join();
        }
        records = remaining;
        if records.is_empty() {
            all_done = true;
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        thread::sleep(SHUTDOWN_POLL.min(deadline.saturating_duration_since(now)));
    }
    if !permanent {
        let mut jobs = lock_jobs();
        if !records.is_empty() {
            jobs.extend(records);
        }
        SHUTTING_DOWN.store(false, Ordering::SeqCst);
    } else if !records.is_empty() {
        // Already cancelled; dropping the join handles detaches the bounded
        // remainder as the process exits.
        drop(records);
    }
    all_done
}

/// Cancel and clean up a live recording without blocking the UI thread.
///
/// `Recording::cancel` waits for the recorder process; running it on a
/// tracked worker keeps clicks, Escape, and panel drop instant while still
/// letting real exit join the cleanup before the process goes away. If the
/// thread cannot be spawned the recording is dropped here as a fallback.
pub fn cancel_recording_async(recording: Recording) {
    let _ = spawn_tracked("aero-dictate-cancel", None, move || recording.cancel());
}

pub fn spawn_mic_start() -> std::io::Result<JobSlot<anyhow::Result<Recording>>> {
    spawn_job("aero-dictate-mic-start", |cancel| {
        if cancel.load(Ordering::SeqCst) {
            anyhow::bail!("cancelled");
        }
        let recording = recording::start()?;
        if cancel.load(Ordering::SeqCst) {
            recording.cancel();
            anyhow::bail!("cancelled");
        }
        Ok(recording)
    })
}

pub fn spawn_mic_stop(recording: Recording) -> std::io::Result<JobSlot<anyhow::Result<Clip>>> {
    spawn_job("aero-dictate-mic-stop", move |cancel| {
        if cancel.load(Ordering::SeqCst) {
            recording.cancel();
            anyhow::bail!("cancelled");
        }
        let clip = recording.stop()?;
        if cancel.load(Ordering::SeqCst) {
            // Dropping the clip removes its temporary workspace.
            drop(clip);
            anyhow::bail!("cancelled");
        }
        Ok(clip)
    })
}

/// Validate an imported WAV with the speech module's own validator (canonical
/// 16 kHz mono 16-bit PCM, truncation rejected) and return its duration.
pub fn spawn_wav_inspect(path: PathBuf) -> std::io::Result<JobSlot<Result<WavInfo, String>>> {
    spawn_job("aero-dictate-wav", move |_cancel| {
        speech::wav_duration(&path)
            .map(|duration| WavInfo {
                duration_secs: duration.as_secs_f64(),
            })
            .map_err(|err| format!("{err:#}"))
    })
}

pub fn spawn_speech_status() -> std::io::Result<JobSlot<Result<String, String>>> {
    spawn_job("aero-dictate-speech-status", |_cancel| {
        speech::status().map_err(|err| format!("{err:#}"))
    })
}

pub fn spawn_speech_provision() -> std::io::Result<JobSlot<Result<(), String>>> {
    spawn_job("aero-dictate-speech-install", |cancel| {
        speech::provision(cancel.as_ref()).map_err(|err| format!("{err:#}"))
    })
}

/// Transcribe `path` on a worker thread. `owner` keeps a recorded temporary
/// [`Clip`] alive until `speech::transcribe` has returned — i.e. until the
/// speech process is fully reaped — so cancellation or panel close never
/// deletes the WAV out from under a running engine (important on Windows,
/// where an open file cannot be removed).
pub fn spawn_transcribe(
    path: PathBuf,
    owner: Option<Arc<Clip>>,
) -> std::io::Result<JobSlot<Result<String, String>>> {
    spawn_job("aero-dictate-transcribe", move |cancel| {
        let _owner = owner;
        let result = speech::transcribe(&path, cancel.as_ref());
        // `_owner` drops here, after the engine has exited and been reaped.
        drop(_owner);
        result.map_err(|err| format!("{err:#}"))
    })
}

// ---------------------------------------------------------------------------
// Graph proposal run
// ---------------------------------------------------------------------------

/// Messages streamed from the proposal worker to the UI.
pub enum ProposalMessage {
    /// A text chunk arrived; the payload is its character count.
    Text(usize),
    /// Latest human-readable activity line from the adapter.
    Activity(String),
    /// The run finished: either a parsed graph or a user-facing failure.
    Done(Result<Graph, Failure>),
}

/// A live proposal job and its UI-side progress counters.
pub struct ProposalJob {
    pub rx: Receiver<ProposalMessage>,
    pub cancel: Cancel,
    /// Shared with the proposal run's process control so `cancel()` kills the
    /// tracked provider process tree immediately, even before the worker poll.
    cancel_handle: CancellationHandle,
    /// Exact trimmed transcript this preview is generated for.
    pub transcript: String,
    pub activity: String,
    pub text_chars: usize,
}

impl ProposalJob {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.cancel_handle.cancel();
    }
}

/// Start a read-only proposal run on a worker thread.
pub fn spawn_proposal(
    transcript: String,
    model: Model,
    local: LocalConfig,
) -> std::io::Result<ProposalJob> {
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_handle = CancellationHandle::new();
    let (tx, rx) = mpsc::channel();
    let flag = Arc::clone(&cancel);
    let worker_cancel = cancel_handle.clone();
    let worker_transcript = transcript.clone();
    spawn_tracked_with_handle(
        "aero-dictate-proposal",
        Some(Arc::clone(&cancel)),
        Some(cancel_handle.clone()),
        move || run_proposal(worker_transcript, model, local, flag, worker_cancel, tx),
    )?;
    Ok(ProposalJob {
        rx,
        cancel,
        cancel_handle,
        transcript,
        activity: String::new(),
        text_chars: 0,
    })
}

fn run_proposal(
    transcript: String,
    model: Model,
    local: LocalConfig,
    cancel: Cancel,
    cancel_handle: CancellationHandle,
    tx: mpsc::Sender<ProposalMessage>,
) {
    // Only the caller/UI cancellation flag means a user cancel. The shared
    // CancellationHandle is also cancelled internally by the agent when its
    // event stream overflows; that terminal Error+Done pair must still be
    // drained and reported instead of silently returning.
    let is_user_cancelled = || cancel.load(Ordering::SeqCst);
    if is_user_cancelled() {
        return;
    }
    let model_name = logic::model_label(&model);
    let mut run = match proposal::start_cancellable(&transcript, model, local, &cancel_handle) {
        Ok(run) => run,
        Err(err) => {
            if is_user_cancelled() {
                return;
            }
            let _ = tx.send(ProposalMessage::Done(Err(Failure::new(
                "Couldn't start the model run",
                "Check the selected target model and its sign-in, provider, or local endpoint, then retry or edit the transcript.",
                Some(format!("{err:#}")),
            ))));
            return;
        }
    };

    let mut reply = ReplyBuffer::new();
    let mut run_error: Option<String> = None;
    loop {
        if is_user_cancelled() {
            cancel_run(&mut run);
            return;
        }
        match run.run.events.recv_timeout(PROPOSAL_POLL) {
            Ok(agent::Event::Text(chunk)) => {
                let chars = chunk.chars().count();
                if chars == 0 {
                    continue;
                }
                // Stop a runaway model the moment its reply crosses the cap;
                // never retain more than MAX_REPLY_BYTES of streamed text.
                if !reply.push(&chunk) {
                    cancel_run(&mut run);
                    let _ = tx.send(ProposalMessage::Done(Err(Failure {
                        title: "The model reply was too large",
                        message: format!(
                            "The reply exceeded {} KiB, so aero stopped the run immediately and nothing was applied. Retry, or make the transcript more specific.",
                            logic::MAX_REPLY_BYTES / 1024
                        ),
                        detail: Some(format!(
                            "Runaway reply cancelled as soon as it exceeded the {} byte cap ({} bytes retained; nothing was parsed).",
                            logic::MAX_REPLY_BYTES,
                            reply.len()
                        )),
                        excerpt: None,
                    })));
                    return;
                }
                if tx.send(ProposalMessage::Text(chars)).is_err() {
                    cancel_run(&mut run);
                    return;
                }
            }
            Ok(agent::Event::Status(text)) => {
                let _ = tx.send(ProposalMessage::Activity(activity_line(&text)));
            }
            Ok(agent::Event::Tool(text)) => {
                let _ = tx.send(ProposalMessage::Activity(activity_line(&text)));
            }
            Ok(agent::Event::Error(text)) => {
                if run_error.is_none() {
                    run_error = Some(text);
                }
            }
            Ok(agent::Event::Done) => break,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                let detail = run_error.unwrap_or_else(|| {
                    "The model process ended without a completion event.".to_string()
                });
                let _ = tx.send(ProposalMessage::Done(Err(Failure {
                    title: "The model run ended early",
                    message: "The run stopped before reporting completion, so no preview was made. Retry, or pick a different target model.".to_string(),
                    detail: Some(detail),
                    excerpt: logic::reply_excerpt(reply.text()),
                })));
                return;
            }
        }
    }
    if is_user_cancelled() {
        return;
    }

    let excerpt = logic::reply_excerpt(reply.text());
    if let Some(error) = run_error {
        let _ = tx.send(ProposalMessage::Done(Err(Failure {
            title: "The model run failed",
            message: "The selected target model did not finish. Check its sign-in, provider, or local endpoint, then retry or edit the transcript.".to_string(),
            detail: Some(error),
            excerpt,
        })));
        return;
    }
    if reply.text().trim().is_empty() {
        let _ = tx.send(ProposalMessage::Done(Err(Failure {
            title: "The model returned no graph",
            message: format!(
                "{model_name} finished without returning a graph. Retry, edit the transcript, or choose a different target model."
            ),
            detail: None,
            excerpt: None,
        })));
        return;
    }

    let outcome = match proposal::parse_response(reply.text()) {
        Ok(graph) if graph.nodes().is_empty() => Err(Failure {
            title: "The model returned an empty graph",
            message: "No nodes were proposed, so there is nothing to preview. Retry or make the transcript more specific.".to_string(),
            detail: Some("The parsed proposal contained zero nodes.".to_string()),
            excerpt,
        }),
        Ok(graph) => Ok(graph),
        Err(err) => Err(Failure {
            title: "The model's reply wasn't a usable graph",
            message: "The reply could not be read as proposed nodes and connections, so nothing was changed. Retry to ask again, or edit the transcript to make the workflow clearer.".to_string(),
            detail: Some(format!("{err:#}")),
            excerpt,
        }),
    };
    let _ = tx.send(ProposalMessage::Done(outcome));
    // Dropping `run` here (off the UI thread) cancels and reaps any leftover
    // process group and removes its isolated temporary workspace.
}

fn cancel_run(run: &mut proposal::ProposalRun) {
    run.run.cancel();
    let deadline = Instant::now() + CANCEL_DRAIN;
    while Instant::now() < deadline {
        match run.run.events.recv_timeout(Duration::from_millis(20)) {
            Ok(agent::Event::Done) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

fn activity_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    if line.is_empty() {
        "Working…".to_string()
    } else {
        logic::shorten(line, 72)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proposal_job_cancel_cancels_the_shared_handle_synchronously() {
        let cancel = Arc::new(AtomicBool::new(false));
        let handle = CancellationHandle::new();
        let (tx, rx) = mpsc::channel();
        let job = ProposalJob {
            rx,
            cancel: Arc::clone(&cancel),
            cancel_handle: handle.clone(),
            transcript: String::new(),
            activity: String::new(),
            text_chars: 0,
        };
        assert!(!cancel.load(Ordering::SeqCst));
        assert!(!handle.is_cancelled());
        job.cancel();
        assert!(cancel.load(Ordering::SeqCst));
        assert!(
            handle.is_cancelled(),
            "ProposalJob::cancel must synchronously cancel tracked run/tree"
        );
        drop(tx);
    }

    use std::sync::Mutex;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn exit_shutdown_cancels_and_joins_dismissed_sleeping_jobs() {
        let _guard = TEST_LOCK.lock().unwrap();
        let observed_cancel = Arc::new(AtomicBool::new(false));
        let worker_observed = Arc::clone(&observed_cancel);
        let slot = spawn_job("aero-test-sleeping-job", move |cancel| {
            loop {
                if cancel.load(Ordering::SeqCst) {
                    worker_observed.store(true, Ordering::SeqCst);
                    return;
                }
                thread::sleep(Duration::from_millis(5));
            }
        })
        .unwrap();
        // Simulate a dismissed panel dropping its slot/handles.
        drop(slot);

        let started = Instant::now();
        assert!(shutdown_jobs_for_exit(Duration::from_secs(2), false));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(observed_cancel.load(Ordering::SeqCst));
    }

    #[test]
    fn exit_shutdown_is_bounded_and_keeps_slow_jobs_registered() {
        let _guard = TEST_LOCK.lock().unwrap();
        let finished_late = Arc::new(AtomicBool::new(false));
        let worker_flag = Arc::clone(&finished_late);
        let slot = spawn_job("aero-test-slow-job", move |_cancel| {
            thread::sleep(Duration::from_millis(400));
            worker_flag.store(true, Ordering::SeqCst);
        })
        .unwrap();
        drop(slot);

        let started = Instant::now();
        assert!(!shutdown_jobs_for_exit(Duration::from_millis(80), false));
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_millis(70), "{elapsed:?}");
        assert!(elapsed < Duration::from_millis(350), "{elapsed:?}");

        // The spawn gate reopens for a close attempt that did not exit, and
        // the slow job remains tracked for the next drain.
        let after = spawn_job("aero-test-after-drain", |_| 42).unwrap();
        assert_eq!(after.rx.recv_timeout(Duration::from_secs(1)).unwrap(), 42);

        let deadline = Instant::now() + Duration::from_secs(2);
        while !finished_late.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(finished_late.load(Ordering::SeqCst));
        assert!(shutdown_jobs_for_exit(Duration::from_secs(2), false));
    }

    #[test]
    fn exit_shutdown_cancels_shared_handle_for_dismissed_worker() {
        let _guard = TEST_LOCK.lock().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let handle = CancellationHandle::new();
        let worker_flag = Arc::clone(&cancel);
        let worker_handle = handle.clone();
        let observed = handle.clone();
        spawn_tracked_with_handle(
            "aero-test-shared-handle-job",
            Some(cancel),
            Some(handle),
            move || {
                while !worker_flag.load(Ordering::SeqCst) && !worker_handle.is_cancelled() {
                    thread::sleep(Duration::from_millis(5));
                }
            },
        )
        .unwrap();
        assert!(!observed.is_cancelled());
        assert!(shutdown_jobs_for_exit(Duration::from_secs(2), false));
        assert!(
            observed.is_cancelled(),
            "shutdown must cancel the registered shared cancellation handle"
        );
    }

    #[cfg(unix)]
    #[test]
    fn proposal_overflow_reports_actual_limit_error_exactly_once() {
        use std::ffi::OsString;
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        struct EnvGuard {
            key: &'static str,
            old: Option<OsString>,
        }
        impl EnvGuard {
            fn set(key: &'static str, value: &std::path::Path) -> Self {
                let old = std::env::var_os(key);
                unsafe { std::env::set_var(key, value) };
                Self { key, old }
            }
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match &self.old {
                    Some(old) => unsafe { std::env::set_var(self.key, old) },
                    None => unsafe { std::env::remove_var(self.key) },
                }
            }
        }

        let _guard = TEST_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-pi.sh");
        let fixture = dir.path().join("fake-pi.sh.fixture");
        // A full 512 KiB text delta is accepted, then one more byte crosses
        // the proposal event limit inside the agent Shared emitter, which
        // emits Error+Done and cancels its internal CancellationHandle.
        let full = "x".repeat(512 * 1024);
        let body = format!(
            "{{\"type\":\"message_start\",\"message\":{{\"role\":\"assistant\",\"content\":[]}}}}\n\
             {{\"type\":\"message_update\",\"assistantMessageEvent\":{{\"type\":\"text_delta\",\"delta\":\"{full}\",\"contentIndex\":0}}}}\n\
             {{\"type\":\"message_update\",\"assistantMessageEvent\":{{\"type\":\"text_delta\",\"delta\":\"!\",\"contentIndex\":0}}}}\n\
             {{\"type\":\"message_end\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"{full}!\"}}],\"stopReason\":\"stop\"}}}}\n"
        );
        fs::write(&fixture, body).unwrap();
        fs::write(
            &script,
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'aero-fake-pi 0.0.1'; exit 0; fi\ncat \"${0}.fixture\"\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let _env = EnvGuard::set("AERO_PI_CLI", &script);

        let model = Model {
            source: agent::Source::Pi,
            id: "aero-fake/fake-vision".to_string(),
            label: "Fake Pi model".to_string(),
        };
        let local = LocalConfig {
            base_url: String::new(),
            key_env: String::new(),
        };
        let job = spawn_proposal("add a plan".to_string(), model, local).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut done = Vec::new();
        while Instant::now() < deadline {
            match job.rx.recv_timeout(Duration::from_millis(100)) {
                Ok(ProposalMessage::Done(result)) => {
                    done.push(result);
                    break;
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        assert_eq!(done.len(), 1, "overflow run must send one Done result");
        let failure = done.pop().unwrap().expect_err("overflow must be a failure");
        let detail = failure.detail.unwrap_or_default();
        assert!(
            detail.contains("512 KiB") && detail.contains("proposal limit"),
            "actual internal overflow error must be reported, got title={:?} detail={detail:?}",
            failure.title
        );
        assert_ne!(failure.title, "The model run ended early");
        assert!(
            shutdown_jobs_for_exit(Duration::from_secs(2), false),
            "overflow worker must finish promptly"
        );
        let remaining: Vec<_> = job.rx.try_iter().collect();
        assert!(
            !remaining
                .iter()
                .any(|message| matches!(message, ProposalMessage::Done(_))),
            "actual terminal error must be reported exactly once ({} extra message(s))",
            remaining.len()
        );
    }
}
