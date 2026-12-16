//! Shared model API, provider discovery, and the child-process runner used by
//! every Aero agent adapter.
//!
//! Adapters live in `src/agent/{pi,opencode,codex}.rs` and only need the types
//! and helpers exported here. All process execution goes through
//! [`RunContext::stream`] (for interactive runs) or [`capture`] (for bounded
//! discovery calls); neither uses a shell or interpolates arguments.

use anyhow::{Context, Result, anyhow, bail};
use std::{
    env, fs,
    io::{self, BufRead, BufReader, Read, Write},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

mod codex;
pub(crate) mod host;
mod opencode;
mod pi;

/// How often the runner checks child exit and cancellation while streaming.
const POLL_INTERVAL: Duration = Duration::from_millis(10);
/// How often a pipe worker checks its stop flag while waiting for I/O.
const PIPE_POLL_SLICE: Duration = Duration::from_millis(10);
/// Grace after a child exits for its pipes to reach EOF before reader workers
/// are stopped. Detached descendants can keep inherited pipe ends open forever.
const CAPTURE_DRAIN_GRACE: Duration = Duration::from_millis(100);
const STREAM_DRAIN_GRACE: Duration = Duration::from_millis(200);
/// Maximum bytes retained for a single stdout line before failing the run.
const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum stdout lines buffered between the reader thread and the stream
/// loop. Combined with `MAX_LINE_BYTES` this bounds queued bytes per process
/// (2 * 16 MiB) instead of retaining an unbounded backlog.
const STDOUT_QUEUE_DEPTH: usize = 2;
/// Proposal event-stream ceiling in payload bytes (preserves the 512 KiB
/// proposal response cap enforced by Capture and Dictate).
const MAX_PROPOSAL_EVENT_BYTES: usize = 512 * 1024;
/// Proposal event-stream ceiling in event count (finite status/tool/empty
/// bursts are stopped even when they carry zero payload bytes).
const MAX_PROPOSAL_EVENTS: usize = 16_384;
/// Ordinary chat event-stream ceiling in payload bytes (8 MiB).
const MAX_CHAT_EVENT_BYTES: usize = 8 * 1024 * 1024;
/// Ordinary chat event-stream ceiling in event count (65,536 events).
const MAX_CHAT_EVENTS: usize = 65_536;
/// Maximum bytes of stderr retained for diagnostics (the pipe is always drained).
const MAX_STDERR_BYTES: usize = 64 * 1024;
/// Maximum bytes of stderr included in a single error message.
const MAX_DIAGNOSTIC_BYTES: usize = 8 * 1024;
/// Maximum bytes of stdout accepted by [`capture`].
const MAX_CAPTURE_STDOUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_IMAGES: usize = 16;
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const MAX_TOTAL_IMAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_MODEL_ID_BYTES: usize = 512;
const MAX_ATTACHMENT_NAME_BYTES: usize = 255;
const MIN_SECRET_LEN: usize = 4;
const REDACTED: &str = "[REDACTED]";

/// Where a model comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    Local,
    OpenCode,
    OpenAI,
    Pi,
}

/// Permission profile for a run.
///
/// `Ask` is read-only: no shell and no writes. `Build` explicitly authorizes
/// tools inside the trusted workspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Access {
    Ask,
    Build,
}

/// A selectable model returned by discovery and passed back in a [`Request`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Model {
    pub source: Source,
    pub id: String,
    pub label: String,
}

/// An inline image attached to a prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
    pub name: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

/// Configuration for a local OpenAI-compatible endpoint.
///
/// `key_env` names an environment variable; the secret itself is never stored
/// in the request. Source-specific validation of these fields belongs to the
/// Pi adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalConfig {
    pub base_url: String,
    pub key_env: String,
}

/// A fully specified agent run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub model: Model,
    pub workspace: std::path::PathBuf,
    pub prompt: String,
    pub images: Vec<Attachment>,
    pub access: Access,
    pub local: LocalConfig,
}

/// Events delivered to the UI. A run always ends with exactly one `Done`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Text(String),
    Tool(String),
    Status(String),
    Error(String),
    Done,
}

/// Thread-safe cancellation handle shared by runs and discovery probes.
///
/// Cancelling marks the handle cancelled and synchronously kills any registered
/// child process tree. New child launches are refused once cancelled, so a
/// cancellation racing with a launch never leaves a process behind.
#[derive(Clone)]
pub struct CancellationHandle {
    control: Arc<ProcessControl>,
}

impl Default for CancellationHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl CancellationHandle {
    pub fn new() -> Self {
        Self {
            control: Arc::new(ProcessControl::default()),
        }
    }

    /// Immediately cancel work and kill its active process tree, if any.
    pub fn cancel(&self) {
        self.control.cancel();
    }

    /// Whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.control.is_cancelled()
    }
}

pub(crate) trait CancellationSource {
    fn cancellation_handle(&self) -> CancellationHandle;
}

impl CancellationSource for CancellationHandle {
    fn cancellation_handle(&self) -> CancellationHandle {
        self.clone()
    }
}

/// Discover models for `source`. No model list is hardcoded here; adapters ask
/// their provider or CLI and return the result.
pub fn discover(source: Source, local: &LocalConfig) -> Result<Vec<Model>> {
    discover_with_cancel(source, local, None)
}

/// Owned, cancellable discovery. Cancelling `cancel` kills any active provider
/// probe/CLI process tree and prevents later launches from starting.
pub fn discover_cancellable(
    source: Source,
    local: &LocalConfig,
    cancel: &CancellationHandle,
) -> Result<Vec<Model>> {
    discover_with_cancel(source, local, Some(cancel))
}

fn discover_with_cancel(
    source: Source,
    local: &LocalConfig,
    cancel: Option<&CancellationHandle>,
) -> Result<Vec<Model>> {
    if cancel.is_some_and(CancellationHandle::is_cancelled) {
        return Err(cancelled_error());
    }
    let models = match source {
        Source::Local | Source::Pi => pi::discover_cancellable(source, local, cancel),
        Source::OpenCode => opencode::discover_cancellable(source, local, cancel),
        Source::OpenAI => codex::discover_cancellable(source, local, cancel),
    }?;
    if cancel.is_some_and(CancellationHandle::is_cancelled) {
        return Err(cancelled_error());
    }
    normalize_discovered_models(models, source)
}

/// Minimal fixed system instruction used for proposal runs.
///
/// Proposal runs are made tool-free structurally by each adapter's flags and
/// configuration. This text only keeps the system instruction small and
/// neutral; it is never the mechanism that disables tools or context.
pub(crate) const PROPOSAL_SYSTEM_PROMPT: &str = "You are a text-only data transformation service. Follow only the user's requested output format. You have no tools and must not inspect files, environment, or external context.";

enum RunKind {
    Ordinary,
    Proposal {
        /// Codex home resolved once during synchronous proposal preflight so
        /// the global-instructions guard and the child process use the same
        /// absolute path even if the environment or cwd changes before the
        /// worker thread starts.
        codex_home: Option<std::path::PathBuf>,
    },
}

/// Start a run on a worker thread and return its event stream immediately.
///
/// Validation failures and adapter errors arrive as `Event::Error` followed by
/// `Event::Done`. `Event::Done` is emitted exactly once, even if an adapter
/// panics or emits `Done` itself.
pub fn start(request: Request) -> Run {
    spawn_run(request, RunKind::Ordinary)
}

/// Start an ordinary run that shares cancellation with `cancel`.
pub fn start_cancellable(request: Request, cancel: &CancellationHandle) -> Run {
    spawn_run_with_control(request, RunKind::Ordinary, Arc::clone(&cancel.control))
}

/// Start a structurally tool-free, context-minimal proposal run.
///
/// Unlike [`start`], a proposal run is independent of [`Access`]: even when
/// `request.access` is `Ask` or `Build`, every adapter disables all tools and
/// ambient project/system context as supported by that CLI and rejects any
/// runtime tool execution. The request's `access`, `images`, `workspace`,
/// `prompt`, `model`, and `local` fields retain their ordinary meaning.
///
/// Request validation and provider-specific proposal preflight checks run
/// synchronously and return an actionable error instead of silently falling
/// back to the ordinary tool-capable runner.
pub fn start_proposal(mut request: Request) -> Result<Run> {
    prepare_request(&mut request)?;
    let preparation = validate_proposal_request(&request)?;
    Ok(spawn_run(
        request,
        RunKind::Proposal {
            codex_home: preparation.codex_home,
        },
    ))
}

/// Start a proposal run whose cancellation is shared with `cancel`. Cancellation
/// requested before or during launch is honored synchronously by the shared
/// process-control handle, so a quit/start race cannot launch a late child.
pub fn start_proposal_cancellable(
    mut request: Request,
    cancel: &CancellationHandle,
) -> Result<Run> {
    prepare_request(&mut request)?;
    let preparation = validate_proposal_request(&request)?;
    Ok(spawn_run_with_control(
        request,
        RunKind::Proposal {
            codex_home: preparation.codex_home,
        },
        Arc::clone(&cancel.control),
    ))
}

#[derive(Default)]
struct ProposalPreparation {
    codex_home: Option<std::path::PathBuf>,
}

fn validate_proposal_request(request: &Request) -> Result<ProposalPreparation> {
    match request.model.source {
        Source::Local | Source::Pi => {
            pi::validate_proposal(request)?;
            Ok(ProposalPreparation::default())
        }
        Source::OpenCode => {
            opencode::validate_proposal(request)?;
            Ok(ProposalPreparation::default())
        }
        Source::OpenAI => Ok(ProposalPreparation {
            codex_home: codex::validate_proposal(request)?,
        }),
    }
}

fn spawn_run(request: Request, kind: RunKind) -> Run {
    spawn_run_with_control(request, kind, Arc::new(ProcessControl::default()))
}

fn spawn_run_with_control(
    mut request: Request,
    kind: RunKind,
    control: Arc<ProcessControl>,
) -> Run {
    let (tx, rx) = mpsc::channel();
    let limits = match kind {
        RunKind::Ordinary => EventLimits::ordinary(),
        RunKind::Proposal { .. } => EventLimits::proposal(),
    };
    let shared = Arc::new(Shared::new_with_control_and_limits(
        tx,
        collect_request_secrets(&request),
        control,
        limits,
    ));
    let worker_shared = Arc::clone(&shared);
    let worker_done = Arc::new(AtomicBool::new(false));
    let worker_done_flag = Arc::clone(&worker_done);
    let worker_control = Arc::clone(&shared.control);

    let spawn_result = thread::Builder::new()
        .name("aero-agent-worker".to_string())
        .spawn(move || {
            let _worker_exit = WorkerExitGuard {
                done: worker_done_flag,
            };
            let _done_guard = WorkerDoneGuard {
                shared: Arc::clone(&worker_shared),
            };
            let ctx = RunContext {
                shared: Arc::clone(&worker_shared),
            };
            let outcome =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
                    if ctx.cancelled() {
                        return Ok(());
                    }
                    prepare_request(&mut request)?;
                    if ctx.cancelled() {
                        return Ok(());
                    }
                    match kind {
                        RunKind::Ordinary => route_run(&request, &ctx),
                        RunKind::Proposal { codex_home } => {
                            route_proposal(&request, &ctx, codex_home)
                        }
                    }
                }));
            let failure = match outcome {
                Ok(Ok(())) => None,
                Ok(Err(err)) => Some(format!("{err:#}")),
                Err(payload) => Some(format!(
                    "agent adapter panicked: {}",
                    panic_message(payload.as_ref())
                )),
            };
            if let Some(message) = failure
                && !ctx.cancelled()
                && !worker_shared.error_emitted()
            {
                worker_shared.emit(Event::Error(message));
            }
            worker_shared.finish();
        });

    match spawn_result {
        Ok(handle) => {
            {
                let mut workers = lock_active_workers();
                workers.push(TrackedWorker {
                    control: worker_control,
                    shared: Arc::downgrade(&shared),
                    done: worker_done,
                });
                workers.retain(|worker| {
                    !(worker.done.load(Ordering::SeqCst) && worker.shared.upgrade().is_none())
                });
            }
            prune_finished_joins();
            Run {
                events: rx,
                shared,
                worker: Mutex::new(Some(handle)),
            }
        }
        Err(err) => {
            shared.emit(Event::Error(format!(
                "failed to start agent worker thread: {err}"
            )));
            shared.finish();
            shared.finish_worker();
            Run {
                events: rx,
                shared,
                worker: Mutex::new(None),
            }
        }
    }
}

/// A running agent request. Dropping it cancels the run and kills its process
/// group.
pub struct Run {
    pub events: Receiver<Event>,
    shared: Arc<Shared>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Run {
    /// Request cancellation. Any active child process group is killed
    /// immediately; the worker still reaps it and emits the final `Done`.
    pub fn cancel(&self) {
        self.shared.cancel();
    }

    /// A cloneable cancellation handle wired to this run's process control.
    pub fn cancellation_handle(&self) -> CancellationHandle {
        CancellationHandle {
            control: Arc::clone(&self.shared.control),
        }
    }

    /// Keep `resource` alive until both this [`Run`] has been dropped and its
    /// worker thread has truly exited. The worker drops it, or the dropping
    /// thread does when the worker is already done.
    pub fn keep_alive_until_done<T: Send + 'static>(&self, resource: T) {
        self.shared.retain_cleanup(Box::new(resource));
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        // Kill any active process group synchronously, then release retained
        // cleanup. Never block the UI waiting for the worker: hand its join to
        // a tracked short-lived reaper so real exit can bounded-wait for every
        // worker/reaper to finish instead of leaking detached threads.
        self.shared.cancel();
        self.shared.release_run();
        let handle = {
            let mut guard = self
                .worker
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.take()
        };
        let Some(handle) = handle else {
            prune_finished_joins();
            return;
        };
        if handle.is_finished() {
            let _ = handle.join();
            prune_finished_joins();
            return;
        }
        prune_finished_joins();
        let (tx, rx) = mpsc::channel::<JoinHandle<()>>();
        match thread::Builder::new()
            .name("aero-agent-reaper".to_string())
            .spawn(move || {
                if let Ok(handle) = rx.recv() {
                    let _ = handle.join();
                }
            }) {
            Ok(reaper) => match tx.send(handle) {
                Ok(()) => track_pending_join(reaper),
                Err(err) => {
                    // The reaper never received the worker handle; retain both
                    // joins in the tracked fallback list for ordinary pruning
                    // and bounded exit waits.
                    track_pending_join(reaper);
                    track_pending_join(err.0);
                }
            },
            Err(_) => {
                // The closure (and its receiver) was dropped without moving
                // the worker handle, so keep the worker join tracked too.
                track_pending_join(handle);
            }
        }
    }
}

/// One live agent worker's cancellation control and completion signal.
/// `Shared` is held weakly so the run itself controls cleanup ownership until
/// exit shutdown explicitly releases it.
struct TrackedWorker {
    control: Arc<ProcessControl>,
    shared: Weak<Shared>,
    done: Arc<AtomicBool>,
}

struct WorkerExitGuard {
    done: Arc<AtomicBool>,
}

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
    }
}

static ACTIVE_WORKERS: Mutex<Vec<TrackedWorker>> = Mutex::new(Vec::new());
static PENDING_JOINS: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

fn lock_active_workers() -> MutexGuard<'static, Vec<TrackedWorker>> {
    ACTIVE_WORKERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_pending_joins() -> MutexGuard<'static, Vec<JoinHandle<()>>> {
    PENDING_JOINS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Join any already-finished tracked reaper/worker handles without blocking
/// on live ones. Called on run transitions and during bounded exit waits.
fn prune_finished_joins() {
    let finished = {
        let mut joins = lock_pending_joins();
        let mut finished = Vec::new();
        let mut index = 0;
        while index < joins.len() {
            if joins[index].is_finished() {
                finished.push(joins.swap_remove(index));
            } else {
                index += 1;
            }
        }
        finished
    };
    for handle in finished {
        let _ = handle.join();
    }
}

fn track_pending_join(handle: JoinHandle<()>) {
    let mut joins = lock_pending_joins();
    joins.push(handle);
}

/// Cancel every active agent worker and wait up to `timeout` for workers and
/// tracked reapers to finish, releasing retained cleanup if a live run was
/// never dropped. Used only at real exit; ordinary UI cancellation remains
/// non-blocking.
pub fn shutdown_workers_for_exit(timeout: Duration) -> bool {
    let (controls, shareds) = {
        let mut workers = lock_active_workers();
        workers.retain(|worker| {
            !(worker.done.load(Ordering::SeqCst) && worker.shared.upgrade().is_none())
        });
        let mut controls = Vec::with_capacity(workers.len());
        let mut shareds = Vec::new();
        for worker in workers.iter() {
            controls.push(Arc::clone(&worker.control));
            if let Some(shared) = worker.shared.upgrade() {
                shareds.push(shared);
            }
        }
        (controls, shareds)
    };
    for control in controls {
        control.cancel();
    }
    for shared in shareds {
        shared.release_run();
    }

    let deadline = Instant::now() + timeout;
    loop {
        prune_finished_joins();
        let workers_done = lock_active_workers()
            .iter()
            .all(|worker| worker.done.load(Ordering::SeqCst));
        let joins_empty = lock_pending_joins().is_empty();
        if workers_done && joins_empty {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(2).min(deadline.saturating_duration_since(now)));
    }
}

/// Context handed to adapter `run` functions for emitting events and running
/// child processes with cancellation and diagnostics.
#[derive(Clone)]
pub struct RunContext {
    shared: Arc<Shared>,
}

impl RunContext {
    /// Emit an event to the UI. `Done` is owned by the runner and ignored here.
    /// Diagnostic strings are stripped of credentials before sending.
    pub fn emit(&self, event: Event) {
        self.shared.emit(event);
    }

    /// Whether cancellation has been requested.
    pub fn cancelled(&self) -> bool {
        self.shared.cancelled()
    }

    /// Run a bounded subprocess (`--version`, `--list-models`, login status,
    /// etc.) with the same cancellation/process-tree semantics as [`stream`].
    /// Cancelling the owning [`Run`] terminates the whole process tree and this
    /// method returns promptly with a cancellation error.
    pub fn capture(&self, command: Command, timeout: Duration) -> Result<String> {
        capture_with_control(command, timeout, Some(Arc::clone(&self.shared.control)))
    }

    /// Run `command` to completion, piping the NDJSON lines written to stdout
    /// into `on_line` and closing stdin after writing `stdin` bytes (or using
    /// null stdin when `None`).
    ///
    /// stderr is drained concurrently so a chatty child cannot deadlock, and is
    /// included (sanitized) in failure messages. On Unix the child is placed in
    /// its own process group; cancellation, callback errors and leader exit all
    /// terminate the whole group before reaping. Callback errors and
    /// cancellation stop delivery immediately.
    pub fn stream(
        &self,
        mut command: Command,
        stdin: Option<Vec<u8>>,
        mut on_line: impl FnMut(&str) -> Result<()>,
    ) -> Result<()> {
        if self.cancelled() {
            return Err(cancelled_error());
        }

        let program = command.get_program().to_string_lossy().into_owned();
        self.shared.add_secrets(collect_command_secrets(&command));
        configure_child_stdio(&mut command, stdin.is_some());

        let mut active = match ActiveChild::spawn(command, Some(Arc::clone(&self.shared.control))) {
            Ok(active) => active,
            Err(SpawnFailure::Cancelled) => return Err(cancelled_error()),
            Err(SpawnFailure::Io(err)) => {
                let program = self.shared.sanitize(&program);
                return Err(anyhow!("failed to start `{}`: {err}", program.trim()));
            }
        };

        let child_stdin = active.child_mut().stdin.take();
        let child_stdout = match active.child_mut().stdout.take() {
            Some(stdout) => stdout,
            None => {
                self.abort_child(&mut active);
                return Err(anyhow!("failed to capture stdout from `{program}`"));
            }
        };
        let child_stderr = match active.child_mut().stderr.take() {
            Some(stderr) => stderr,
            None => {
                drop(child_stdin);
                self.abort_child(&mut active);
                return Err(anyhow!("failed to capture stderr from `{program}`"));
            }
        };

        let (line_tx, line_rx) = mpsc::sync_channel::<StdoutMsg>(STDOUT_QUEUE_DEPTH);
        let stdout_worker = match spawn_stdout_reader(child_stdout, line_tx) {
            Ok(worker) => worker,
            Err(err) => {
                self.abort_child(&mut active);
                return Err(anyhow!("failed to start output reader thread: {err}"));
            }
        };
        let stderr_worker = match spawn_stderr_reader(child_stderr) {
            Ok(worker) => worker,
            Err(err) => {
                stdout_worker.signal_stop();
                self.abort_child(&mut active);
                drop(line_rx);
                let _ = stdout_worker.join();
                return Err(anyhow!("failed to start error reader thread: {err}"));
            }
        };
        let stdin_worker = match stdin {
            Some(bytes) => {
                let Some(pipe) = child_stdin else {
                    stdout_worker.signal_stop();
                    stderr_worker.signal_stop();
                    self.abort_child(&mut active);
                    drop(line_rx);
                    let _ = stdout_worker.join();
                    let _ = stderr_worker.join();
                    return Err(anyhow!("failed to capture stdin for `{program}`"));
                };
                match spawn_stdin_writer(pipe, bytes) {
                    Ok(worker) => Some(worker),
                    Err(err) => {
                        stdout_worker.signal_stop();
                        stderr_worker.signal_stop();
                        self.abort_child(&mut active);
                        drop(line_rx);
                        let _ = stdout_worker.join();
                        let _ = stderr_worker.join();
                        return Err(anyhow!("failed to start input writer thread: {err}"));
                    }
                }
            }
            None => {
                drop(child_stdin);
                None
            }
        };

        let mut status: Option<ExitStatus> = None;
        let mut wait_error: Option<anyhow::Error> = None;
        let mut callback_error: Option<anyhow::Error> = None;
        let mut output_error: Option<anyhow::Error> = None;
        let mut stdout_closed = false;
        let mut last_exit_poll: Option<Instant> = None;
        // Once the leader exits, detached descendants may still hold the
        // inherited pipe ends open. Let the readers deliver buffered output
        // until a short idle grace expires, then stop them.
        let mut stdout_drain_deadline: Option<Instant> = None;

        loop {
            if self.cancelled() {
                break;
            }

            let now = Instant::now();
            let should_poll_exit = status.is_none()
                && last_exit_poll.is_none_or(|last| now.duration_since(last) >= POLL_INTERVAL);
            if should_poll_exit {
                last_exit_poll = Some(now);
                match active.poll_exit() {
                    Ok(Some(exit)) => {
                        status = Some(exit);
                        stdout_drain_deadline = Some(now + STREAM_DRAIN_GRACE);
                        if let Some(writer) = &stdin_worker {
                            writer.signal_stop();
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        wait_error = Some(anyhow!("failed to wait for `{program}`: {err}"));
                        break;
                    }
                }
            }

            if !stdout_closed {
                if let Some(deadline) = stdout_drain_deadline
                    && Instant::now() >= deadline
                {
                    stdout_worker.signal_stop();
                    break;
                }
                let recv_wait = match stdout_drain_deadline {
                    Some(deadline) => deadline
                        .saturating_duration_since(Instant::now())
                        .min(POLL_INTERVAL),
                    None => POLL_INTERVAL,
                };
                if recv_wait.is_zero() {
                    continue;
                }
                match line_rx.recv_timeout(recv_wait) {
                    Ok(StdoutMsg::Line(line)) => {
                        if let Err(err) = on_line(&line) {
                            callback_error = Some(err);
                            break;
                        }
                        if status.is_some() {
                            stdout_drain_deadline = Some(Instant::now() + STREAM_DRAIN_GRACE);
                        }
                    }
                    Ok(StdoutMsg::Error(message)) => {
                        output_error = Some(anyhow!(message));
                        break;
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => {
                        stdout_closed = true;
                    }
                }
            } else if status.is_some() {
                break;
            } else {
                thread::sleep(POLL_INTERVAL);
            }
        }

        let clean_exit = status.is_some()
            && !self.cancelled()
            && callback_error.is_none()
            && output_error.is_none()
            && wait_error.is_none();
        if status.is_none() {
            self.shared.signal_process(active.tree());
            match active.terminate_and_reap() {
                Ok(exit) => status = Some(exit),
                Err(err) => {
                    if wait_error.is_none() {
                        wait_error = Some(anyhow!("failed to reap `{program}`: {err}"));
                    }
                }
            }
        }
        // Drop before joining readers so Windows closes the Job Object handle
        // and unregisters this tree from cancellation.
        drop(active);

        if let Some(writer) = &stdin_worker {
            writer.signal_stop();
        }
        if clean_exit {
            // Give stderr the same bounded drain window as stdout; joining
            // below still stops it if a detached descendant holds the pipe.
            if let Some(deadline) = stdout_drain_deadline {
                let _ = stderr_worker.wait_done_until(deadline);
            }
        } else {
            stdout_worker.signal_stop();
            stderr_worker.signal_stop();
        }

        // Unblock the stdout reader if it is waiting to send into a full channel.
        drop(line_rx);
        let _ = stdout_worker.join();
        let stderr_capture = stderr_worker.join().unwrap_or_default();
        let stdin_error = match stdin_worker {
            None => None,
            Some(worker) => match worker.join() {
                Ok(Ok(())) => None,
                Ok(Err(err)) => Some(anyhow!("failed to write input to `{program}`: {err}")),
                Err(_) => Some(anyhow!("input writer thread for `{program}` panicked")),
            },
        };

        let secrets = self.shared.secrets_snapshot();
        if self.cancelled() {
            return Err(cancelled_error());
        }
        if let Some(err) = callback_error {
            return Err(attach_stderr_context(
                err,
                &program,
                &stderr_capture,
                &secrets,
            ));
        }
        if let Some(err) = output_error {
            return Err(attach_stderr_context(
                err,
                &program,
                &stderr_capture,
                &secrets,
            ));
        }
        if let Some(err) = wait_error {
            return Err(attach_stderr_context(
                err,
                &program,
                &stderr_capture,
                &secrets,
            ));
        }
        if let Some(exit) = status
            && !exit.success()
        {
            return Err(anyhow!(command_failure_message(
                &program,
                exit,
                &stderr_capture,
                &secrets
            )));
        }
        if let Some(err) = stdin_error {
            return Err(attach_stderr_context(
                err,
                &program,
                &stderr_capture,
                &secrets,
            ));
        }

        match status {
            Some(_) => Ok(()),
            None => Err(attach_stderr_context(
                anyhow!("command `{program}` ended without an exit status"),
                &program,
                &stderr_capture,
                &secrets,
            )),
        }
    }

    fn abort_child(&self, active: &mut ActiveChild) {
        self.shared.signal_process(active.tree());
        let _ = active.terminate_and_reap();
    }
}

/// Run `command` with null stdin and captured stdout/stderr, returning stdout
/// if it exits successfully within `timeout`.
///
/// The child runs in its own process group on Unix. On timeout or failure the
/// whole group is killed and the child is reaped before returning. Error
/// messages include sanitized stderr and never expose environment secrets or
/// credential-shaped command arguments.
pub fn capture(command: Command, timeout: Duration) -> Result<String> {
    capture_with_control(command, timeout, None)
}

pub(crate) fn capture_with_cancel(
    command: Command,
    timeout: Duration,
    cancel: Option<&CancellationHandle>,
) -> Result<String> {
    capture_with_control(
        command,
        timeout,
        cancel.map(|cancel| Arc::clone(&cancel.control)),
    )
}

fn capture_with_control(
    mut command: Command,
    timeout: Duration,
    control: Option<Arc<ProcessControl>>,
) -> Result<String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let secrets = normalize_secrets(collect_command_secrets(&command));
    if control
        .as_ref()
        .is_some_and(|control| control.is_cancelled())
    {
        return Err(cancelled_error());
    }
    configure_child_stdio(&mut command, false);

    let mut active = match ActiveChild::spawn(command, control.clone()) {
        Ok(active) => active,
        Err(SpawnFailure::Cancelled) => return Err(cancelled_error()),
        Err(SpawnFailure::Io(err)) => {
            let program = sanitize_text(&program, &secrets);
            return Err(anyhow!("failed to start `{}`: {err}", program.trim()));
        }
    };

    let stdout_pipe = match active.child_mut().stdout.take() {
        Some(pipe) => pipe,
        None => {
            let _ = active.terminate_and_reap();
            return Err(anyhow!(
                "failed to capture stdout from `{}`",
                sanitize_text(&program, &secrets).trim()
            ));
        }
    };
    let stderr_pipe = match active.child_mut().stderr.take() {
        Some(pipe) => pipe,
        None => {
            let _ = active.terminate_and_reap();
            return Err(anyhow!(
                "failed to capture stderr from `{}`",
                sanitize_text(&program, &secrets).trim()
            ));
        }
    };

    let stdout_worker = match spawn_capture_stdout(stdout_pipe) {
        Ok(worker) => worker,
        Err(err) => {
            let _ = active.terminate_and_reap();
            return Err(anyhow!(
                "failed to start output reader for `{}`: {err}",
                sanitize_text(&program, &secrets).trim()
            ));
        }
    };
    let stderr_worker = match spawn_capture_stderr(stderr_pipe) {
        Ok(worker) => worker,
        Err(err) => {
            stdout_worker.signal_stop();
            let _ = active.terminate_and_reap();
            let _ = stdout_worker.join();
            return Err(anyhow!(
                "failed to start error reader for `{}`: {err}",
                sanitize_text(&program, &secrets).trim()
            ));
        }
    };

    let deadline = Instant::now().checked_add(timeout);
    let mut status: Option<ExitStatus> = None;
    let mut wait_error: Option<anyhow::Error> = None;
    let mut timed_out = false;
    let mut cancelled = false;
    let mut last_exit_poll: Option<Instant> = None;

    loop {
        if control
            .as_ref()
            .is_some_and(|control| control.is_cancelled())
        {
            cancelled = true;
            break;
        }
        let now = Instant::now();
        if deadline.is_some_and(|deadline| now >= deadline) {
            timed_out = true;
            break;
        }

        let should_poll_exit =
            last_exit_poll.is_none_or(|last| now.duration_since(last) >= POLL_INTERVAL);
        if should_poll_exit {
            last_exit_poll = Some(now);
            match active.poll_exit() {
                Ok(Some(exit)) => {
                    status = Some(exit);
                    break;
                }
                Ok(None) => {}
                Err(err) => {
                    wait_error = Some(anyhow!("failed to wait for `{program}`: {err}"));
                    break;
                }
            }
        }

        let sleep_for = match deadline {
            Some(deadline) => deadline
                .saturating_duration_since(Instant::now())
                .min(POLL_INTERVAL),
            None => POLL_INTERVAL,
        };
        if !sleep_for.is_zero() {
            thread::sleep(sleep_for);
        }
    }

    if status.is_none() {
        match active.terminate_and_reap() {
            Ok(exit) => {
                if !timed_out && !cancelled {
                    status = Some(exit);
                }
            }
            Err(err) => {
                if wait_error.is_none() && !timed_out && !cancelled {
                    wait_error = Some(anyhow!("failed to reap `{program}`: {err}"));
                }
            }
        }
    }
    drop(active);

    let drain_deadline = if status.is_some()
        && !timed_out
        && !cancelled
        && wait_error.is_none()
        && !control
            .as_ref()
            .is_some_and(|control| control.is_cancelled())
    {
        let grace = Instant::now().checked_add(CAPTURE_DRAIN_GRACE);
        match (deadline, grace) {
            (Some(deadline), Some(grace)) => Some(deadline.min(grace)),
            (Some(deadline), None) => Some(deadline),
            (None, Some(grace)) => Some(grace),
            (None, None) => None,
        }
    } else {
        None
    };
    if let Some(deadline) = drain_deadline {
        let _ = stdout_worker.wait_done_until(deadline);
        let _ = stderr_worker.wait_done_until(deadline);
    } else {
        stdout_worker.signal_stop();
        stderr_worker.signal_stop();
    }

    let stdout_capture = match stdout_worker.join() {
        Ok(capture) => capture,
        Err(_) => {
            let stderr_capture = stderr_worker.join().unwrap_or_default();
            return Err(capture_error(
                anyhow!("output reader thread panicked"),
                &program,
                &stderr_capture,
                &secrets,
            ));
        }
    };
    let stderr_capture = stderr_worker.join().unwrap_or_default();
    let safe_program = sanitize_text(&program, &secrets);

    if cancelled
        || control
            .as_ref()
            .is_some_and(|control| control.is_cancelled())
    {
        return Err(cancelled_error());
    }
    if timed_out {
        let mut message = format!(
            "command `{}` timed out after {timeout:?}",
            safe_program.trim()
        );
        if let Some(stderr) = render_stderr_capture(&stderr_capture, &secrets) {
            message.push_str("\nstderr:\n");
            message.push_str(&stderr);
        }
        return Err(anyhow!(message));
    }
    if let Some(err) = wait_error {
        return Err(capture_error(err, &program, &stderr_capture, &secrets));
    }
    if let Some(exit) = status {
        if !exit.success() {
            return Err(anyhow!(command_failure_message(
                &program,
                exit,
                &stderr_capture,
                &secrets
            )));
        }
    } else {
        return Err(capture_error(
            anyhow!("command `{program}` ended without an exit status"),
            &program,
            &stderr_capture,
            &secrets,
        ));
    }

    if let Some(read_error) = stdout_capture.read_error {
        return Err(capture_error(
            anyhow!("failed to read command output: {read_error}"),
            &program,
            &stderr_capture,
            &secrets,
        ));
    }
    if stdout_capture.truncated {
        let mut message = format!(
            "command `{}` produced more than {} MiB of output",
            safe_program.trim(),
            MAX_CAPTURE_STDOUT_BYTES / (1024 * 1024)
        );
        if let Some(stderr) = render_stderr_capture(&stderr_capture, &secrets) {
            message.push_str("\nstderr:\n");
            message.push_str(&stderr);
        }
        return Err(anyhow!(message));
    }

    Ok(String::from_utf8_lossy(&stdout_capture.bytes).into_owned())
}

fn route_run(request: &Request, ctx: &RunContext) -> Result<()> {
    match request.model.source {
        Source::Local | Source::Pi => pi::run(request, ctx),
        Source::OpenCode => opencode::run(request, ctx),
        Source::OpenAI => codex::run(request, ctx),
    }
}

fn route_proposal(
    request: &Request,
    ctx: &RunContext,
    codex_home: Option<std::path::PathBuf>,
) -> Result<()> {
    match request.model.source {
        Source::Local | Source::Pi => pi::run_proposal(request, ctx),
        Source::OpenCode => opencode::run_proposal(request, ctx),
        Source::OpenAI => codex::run_proposal(request, ctx, codex_home),
    }
}

fn prepare_request(request: &mut Request) -> Result<()> {
    validate_model(&request.model)?;

    let workspace = dunce::canonicalize(&request.workspace).map_err(|err| {
        anyhow!(
            "workspace `{}` is not accessible: {err}",
            request.workspace.display()
        )
    })?;
    let metadata = fs::metadata(&workspace)
        .with_context(|| format!("workspace `{}` is not accessible", workspace.display()))?;
    if !metadata.is_dir() {
        bail!("workspace `{}` is not a directory", workspace.display());
    }
    request.workspace = workspace;

    if request.prompt.trim().is_empty() {
        bail!("prompt must not be empty");
    }
    if request.prompt.contains('\0') {
        bail!("prompt must not contain NUL characters");
    }
    validate_images(&mut request.images)?;
    Ok(())
}

/// Maximum length of an API-key environment variable name.
const MAX_KEY_ENV_NAME_BYTES: usize = 64;

/// Validate that `input` is an environment variable NAME (for example
/// `OPENAI_API_KEY`), returning the trimmed name. Blank input returns an empty
/// name. Only the NAME is accepted, never a pasted credential: prefixed
/// tokens, long hex tokens, and convincingly token-like base64 strings are
/// rejected before any stored-name exemption is considered. Errors never echo
/// the submitted text.
///
/// This is shared by the picker, persisted settings, and provider adapters.
pub fn validate_key_env_name(input: &str) -> Result<String, &'static str> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if looks_like_secret_value(trimmed) {
        return Err("That looks like a key. Enter the env variable NAME, never the key itself.");
    }
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return Ok(String::new());
    };
    if !(first.is_ascii_alphabetic() || first == '_')
        || !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return Err("Use only letters, digits, and _ in the variable NAME (e.g. OPENAI_API_KEY).");
    }
    if trimmed.len() > MAX_KEY_ENV_NAME_BYTES {
        return Err("That variable name is too long. Enter a NAME, never paste a key.");
    }
    Ok(trimmed.to_string())
}

/// Best-effort, linear-time credential-shape detector for submitted key-env
/// values. It favors catching pasted tokens over accepting every unusual
/// environment variable spelling; ordinary exported names such as
/// `OPENAI_API_KEY` or `LOCAL_API_KEY` pass.
fn looks_like_secret_value(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    if lower.starts_with("bearer ")
        || lower.starts_with("basic ")
        || lower.starts_with("token ")
        || lower.starts_with("secret ")
    {
        return true;
    }
    const PREFIXES: &[&str] = &[
        "sk-",
        "sk_",
        "rk_",
        "pk_",
        "gsk_",
        "xai-",
        "pplx-",
        "secret_",
        "sbp_",
        "r8_",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "glpat-",
        "glrt-",
        "gldt-",
        "glptt-",
        "glcbt-",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "xoxr-",
        "xoxs-",
        "xapp-",
        "npm_",
        "pypi-",
        "hf_",
        "shpat_",
        "shpca_",
        "shppa_",
        "shpss_",
        "dop_v1_",
        "doo_v1_",
        "whsec_",
        "ya29.",
        "ya29_",
        "sg.",
    ];
    if PREFIXES.iter().any(|prefix| value.starts_with(prefix)) {
        return true;
    }
    if value.starts_with("AIza")
        || value.starts_with("AKIA")
        || value.starts_with("ASIA")
        || value.starts_with("SG.")
    {
        return true;
    }
    if value.len() >= 16 && value.starts_with("eyJ") {
        return true;
    }

    let body = value.trim_end_matches('=');
    if body.is_empty() {
        return false;
    }
    // Long all-hex strings (common 32/40/64-character token forms).
    if (32..=64).contains(&body.len()) && body.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return true;
    }
    if body.len() < 20 {
        return false;
    }
    let all_alnum = body.bytes().all(|byte| byte.is_ascii_alphanumeric());
    if all_alnum {
        let has_lower = body.bytes().any(|byte| byte.is_ascii_lowercase());
        let has_upper = body.bytes().any(|byte| byte.is_ascii_uppercase());
        let has_digit = body.bytes().any(|byte| byte.is_ascii_digit());
        if has_lower && has_upper {
            return true;
        }
        if body.len() >= 32 && has_digit && (has_lower || has_upper) {
            return true;
        }
        return false;
    }
    let all_b64ish = body
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'-' | b'_'));
    if !all_b64ish {
        return false;
    }
    let has_lower = body.bytes().any(|byte| byte.is_ascii_lowercase());
    let has_upper = body.bytes().any(|byte| byte.is_ascii_uppercase());
    let has_digit = body.bytes().any(|byte| byte.is_ascii_digit());
    let has_explicit_b64 = body.bytes().any(|byte| matches!(byte, b'+' | b'/' | b'-'));
    if has_explicit_b64 {
        (has_lower || has_upper) && (has_digit || (has_lower && has_upper))
    } else {
        // Underscore-only strings are usually variable names; only reject
        // clearly mixed-case token-like runs.
        has_lower && has_upper && has_digit
    }
}

fn validate_model(model: &Model) -> Result<()> {
    if model.id.is_empty() {
        bail!("model id must not be empty");
    }
    if model.id.len() > MAX_MODEL_ID_BYTES {
        bail!("model id is too long (maximum {MAX_MODEL_ID_BYTES} bytes)");
    }
    if model.id.starts_with('-') {
        bail!("model id must not start with '-'");
    }
    if model
        .id
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        bail!("model id must not contain whitespace or control characters");
    }
    Ok(())
}

fn normalize_discovered_models(models: Vec<Model>, source: Source) -> Result<Vec<Model>> {
    let mut normalized = models;
    for model in &mut normalized {
        validate_model(model).with_context(|| {
            format!("adapter returned an invalid model while discovering {source:?}")
        })?;
        if model.source != source {
            bail!(
                "adapter returned a model for {:?} while discovering {source:?}",
                model.source
            );
        }
        if model.label.trim().is_empty() {
            model.label = model.id.clone();
        }
    }
    Ok(normalized)
}

fn validate_images(images: &mut [Attachment]) -> Result<()> {
    if images.len() > MAX_IMAGES {
        bail!(
            "too many attached images: {} (maximum {MAX_IMAGES})",
            images.len()
        );
    }
    let mut total = 0usize;
    for (index, image) in images.iter_mut().enumerate() {
        let position = index + 1;
        let name = image.name.trim().to_string();
        if name.is_empty() {
            bail!("image {position} is missing a file name");
        }
        if name.len() > MAX_ATTACHMENT_NAME_BYTES {
            bail!("image {position} file name is too long");
        }
        if name == "." || name == ".." || name.contains(['/', '\\']) {
            bail!("image {position} has an invalid file name `{name}`");
        }
        if name.chars().any(char::is_control) {
            bail!("image {position} has an invalid file name");
        }
        image.name = name.clone();

        let mime = image.mime.trim().to_ascii_lowercase();
        if !matches!(mime.as_str(), "image/png" | "image/jpeg" | "image/webp") {
            bail!(
                "image `{name}` has unsupported type `{}` (use PNG, JPEG or WebP)",
                image.mime
            );
        }
        image.mime = mime;

        if image.bytes.is_empty() {
            bail!("image `{name}` is empty");
        }
        if image.bytes.len() > MAX_IMAGE_BYTES {
            bail!(
                "image `{name}` exceeds the {} MiB limit",
                MAX_IMAGE_BYTES / (1024 * 1024)
            );
        }
        total = total
            .checked_add(image.bytes.len())
            .ok_or_else(|| anyhow!("attached images are too large"))?;
        if total > MAX_TOTAL_IMAGE_BYTES {
            bail!(
                "attached images exceed the {} MiB total limit",
                MAX_TOTAL_IMAGE_BYTES / (1024 * 1024)
            );
        }
    }
    Ok(())
}

#[derive(Default)]
struct ProcessControl {
    cancelled: AtomicBool,
    state: Mutex<ProcessControlState>,
    launch_done: Condvar,
}

#[derive(Default)]
struct ProcessControlState {
    active_process: Option<host::ProcessTree>,
    pending_launches: Vec<u64>,
    next_launch_id: u64,
}

impl ProcessControl {
    fn lock_state(&self) -> MutexGuard<'_, ProcessControlState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    fn begin_launch(self: &Arc<Self>) -> Option<LaunchTicket> {
        let mut state = self.lock_state();
        if self.cancelled.load(Ordering::SeqCst) {
            return None;
        }
        state.next_launch_id = state.next_launch_id.wrapping_add(1);
        let id = state.next_launch_id;
        state.pending_launches.push(id);
        Some(LaunchTicket {
            control: Arc::clone(self),
            id,
            finished: false,
        })
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        let active = {
            let mut state = self.lock_state();
            // Wait for any spawn already in flight to observe cancellation and
            // either commit (visible below) or finish cleaning up its child.
            // The mutex is released while waiting; running processes do not
            // hold a launch ticket, so cancellation of active work stays
            // non-blocking.
            while !state.pending_launches.is_empty() {
                state = self
                    .launch_done
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            state.active_process.clone()
        };
        if let Some(tree) = active {
            // On Unix this kills the whole process group only while its leader
            // is unreaped; on Windows it terminates the Job Object tree. The
            // active-process mutex is not held while signalling.
            tree.terminate();
        }
    }

    fn signal_process(&self, tree: &host::ProcessTree) {
        let target = {
            let state = self.lock_state();
            if state
                .active_process
                .as_ref()
                .is_some_and(|current| current.same(tree))
            {
                state.active_process.clone()
            } else {
                None
            }
        };
        if let Some(target) = target {
            target.terminate();
        }
    }

    fn unregister(&self, tree: &host::ProcessTree) {
        let mut state = self.lock_state();
        if state
            .active_process
            .as_ref()
            .is_some_and(|current| current.same(tree))
        {
            state.active_process = None;
        }
    }

    #[cfg(test)]
    fn has_active_process(&self) -> bool {
        self.lock_state().active_process.is_some()
    }

    #[cfg(test)]
    fn pending_launch_count(&self) -> usize {
        self.lock_state().pending_launches.len()
    }
}

/// Two-phase launch authority: a ticket is recorded in the cancellation
/// control before spawning, then either committed with the new process tree or
/// dropped only after a cancelled launch has terminated and reaped its child.
/// `ProcessControl::cancel` waits for all tickets to resolve, so it never
/// returns while a spawn it raced could still be untracked or alive.
struct LaunchTicket {
    control: Arc<ProcessControl>,
    id: u64,
    finished: bool,
}

impl LaunchTicket {
    fn try_commit(&mut self, tree: &host::ProcessTree) -> bool {
        let mut state = self.control.lock_state();
        if self.control.cancelled.load(Ordering::SeqCst) {
            return false;
        }
        state.active_process = Some(tree.clone());
        state.pending_launches.retain(|&id| id != self.id);
        self.finished = true;
        drop(state);
        self.control.launch_done.notify_all();
        true
    }
}

impl Drop for LaunchTicket {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        {
            let mut state = self.control.lock_state();
            state.pending_launches.retain(|&id| id != self.id);
            self.finished = true;
        }
        self.control.launch_done.notify_all();
    }
}

#[derive(Default)]
struct CleanupState {
    run_alive: bool,
    worker_done: bool,
    items: Vec<Box<dyn std::any::Any + Send>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EventLimits {
    max_bytes: usize,
    max_events: usize,
    proposal: bool,
}

impl EventLimits {
    const fn ordinary() -> Self {
        Self {
            max_bytes: MAX_CHAT_EVENT_BYTES,
            max_events: MAX_CHAT_EVENTS,
            proposal: false,
        }
    }

    const fn proposal() -> Self {
        Self {
            max_bytes: MAX_PROPOSAL_EVENT_BYTES,
            max_events: MAX_PROPOSAL_EVENTS,
            proposal: true,
        }
    }
}

#[derive(Default)]
struct EmitState {
    events: usize,
    bytes: usize,
    error_emitted: bool,
    done_emitted: bool,
}

struct Shared {
    tx: Sender<Event>,
    control: Arc<ProcessControl>,
    limits: EventLimits,
    emit_lock: Mutex<EmitState>,
    cleanup: Mutex<CleanupState>,
    secrets: Mutex<Vec<String>>,
}

impl Shared {
    #[cfg(test)]
    fn new(tx: Sender<Event>, secrets: Vec<String>) -> Self {
        Self::new_with_limits(tx, secrets, EventLimits::ordinary())
    }

    #[cfg(test)]
    fn new_with_limits(tx: Sender<Event>, secrets: Vec<String>, limits: EventLimits) -> Self {
        Self::new_with_control_and_limits(tx, secrets, Arc::new(ProcessControl::default()), limits)
    }

    fn new_with_control_and_limits(
        tx: Sender<Event>,
        secrets: Vec<String>,
        control: Arc<ProcessControl>,
        limits: EventLimits,
    ) -> Self {
        Self {
            tx,
            control,
            limits,
            emit_lock: Mutex::new(EmitState::default()),
            cleanup: Mutex::new(CleanupState {
                run_alive: true,
                worker_done: false,
                items: Vec::new(),
            }),
            secrets: Mutex::new(normalize_secrets(secrets)),
        }
    }

    fn cancelled(&self) -> bool {
        self.control.is_cancelled()
    }

    fn cancel(&self) {
        self.control.cancel();
    }

    fn signal_process(&self, tree: &host::ProcessTree) {
        self.control.signal_process(tree);
    }

    fn overflow_diagnostic(&self) -> String {
        if self.limits.proposal {
            format!(
                "The model response exceeded the proposal limit ({} KiB or {} events), so the run was stopped.",
                self.limits.max_bytes / 1024,
                self.limits.max_events
            )
        } else {
            format!(
                "The agent event stream exceeded the limit ({} MiB or {} events), so the run was stopped.",
                self.limits.max_bytes / (1024 * 1024),
                self.limits.max_events
            )
        }
    }

    fn emit(&self, event: Event) {
        if matches!(event, Event::Done) {
            return;
        }
        let overflowed = {
            let mut state = self
                .emit_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.done_emitted {
                return;
            }
            let event = match event {
                Event::Done => return,
                Event::Text(text) => Event::Text(text),
                Event::Tool(detail) => Event::Tool(self.sanitize(&detail)),
                Event::Status(detail) => Event::Status(self.sanitize(&detail)),
                Event::Error(detail) => Event::Error(self.sanitize(&detail)),
            };
            let payload_bytes = match &event {
                Event::Text(text)
                | Event::Tool(text)
                | Event::Status(text)
                | Event::Error(text) => text.len(),
                Event::Done => 0,
            };
            let next_events = state.events.saturating_add(1);
            let next_bytes = state.bytes.saturating_add(payload_bytes);
            if next_events > self.limits.max_events || next_bytes > self.limits.max_bytes {
                // Stop at the ceiling: emit one clear overflow diagnostic and
                // the single terminal Done instead of truncating silently.
                let message = self.overflow_diagnostic();
                state.done_emitted = true;
                state.error_emitted = true;
                // The event channel is unbounded, so sends never block and
                // keeping them under the emit lock preserves terminal order.
                let _ = self.tx.send(Event::Error(message));
                let _ = self.tx.send(Event::Done);
                true
            } else {
                if matches!(event, Event::Error(_)) {
                    state.error_emitted = true;
                }
                state.events = next_events;
                state.bytes = next_bytes;
                let _ = self.tx.send(event);
                false
            }
        };
        if overflowed {
            // Kill the active child tree so the worker stops promptly; this is
            // outside the emit lock so cancellation/cleanup cannot deadlock.
            self.cancel();
        }
    }

    fn finish(&self) {
        let mut state = self
            .emit_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !state.done_emitted {
            state.done_emitted = true;
            let _ = self.tx.send(Event::Done);
        }
    }

    fn error_emitted(&self) -> bool {
        self.emit_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .error_emitted
    }

    fn retain_cleanup(&self, item: Box<dyn std::any::Any + Send>) {
        let mut state = self
            .cleanup
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.worker_done && !state.run_alive {
            drop(state);
            drop(item);
        } else {
            state.items.push(item);
        }
    }

    fn release_run(&self) {
        let items = {
            let mut state = self
                .cleanup
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.run_alive = false;
            if state.worker_done {
                std::mem::take(&mut state.items)
            } else {
                Vec::new()
            }
        };
        drop(items);
    }

    fn finish_worker(&self) {
        let items = {
            let mut state = self
                .cleanup
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.worker_done = true;
            if !state.run_alive {
                std::mem::take(&mut state.items)
            } else {
                Vec::new()
            }
        };
        drop(items);
    }

    fn add_secrets(&self, additional: Vec<String>) {
        if additional.is_empty() {
            return;
        }
        let mut secrets = self
            .secrets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        secrets.extend(additional);
        *secrets = normalize_secrets(std::mem::take(&mut *secrets));
    }

    fn secrets_snapshot(&self) -> Vec<String> {
        self.secrets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn sanitize(&self, text: &str) -> String {
        let secrets = self.secrets_snapshot();
        sanitize_text(text, &secrets)
    }
}

impl CancellationSource for RunContext {
    fn cancellation_handle(&self) -> CancellationHandle {
        CancellationHandle {
            control: Arc::clone(&self.shared.control),
        }
    }
}

#[derive(Debug)]
enum SpawnFailure {
    Cancelled,
    Io(io::Error),
}

/// A managed child registered with a [`ProcessControl`] for cancellation.
/// Dropping it unregisters from the control; the inner `host::ManagedChild`
/// also terminates and reaps the process tree on drop if it was not already
/// cleaned up.
struct ActiveChild {
    child: host::ManagedChild,
    control: Option<Arc<ProcessControl>>,
}

impl ActiveChild {
    fn spawn(
        command: Command,
        control: Option<Arc<ProcessControl>>,
    ) -> std::result::Result<Self, SpawnFailure> {
        let ticket = match &control {
            Some(control) => match control.begin_launch() {
                Some(ticket) => Some(ticket),
                None => return Err(SpawnFailure::Cancelled),
            },
            None => None,
        };
        let child = host::ManagedChild::spawn(command).map_err(SpawnFailure::Io)?;
        if let Some(mut ticket) = ticket
            && !ticket.try_commit(child.tree())
        {
            // Cancellation raced the spawn. Clean up and reap the child
            // before releasing launch authority so cancel cannot return
            // while this child is untracked or alive.
            drop(child);
            drop(ticket);
            return Err(SpawnFailure::Cancelled);
        }
        Ok(Self { child, control })
    }

    fn child_mut(&mut self) -> &mut Child {
        self.child.child_mut()
    }

    fn tree(&self) -> &host::ProcessTree {
        self.child.tree()
    }

    fn poll_exit(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.poll_exit()
    }

    fn terminate_and_reap(&mut self) -> io::Result<ExitStatus> {
        self.child.terminate_and_reap()
    }
}

impl Drop for ActiveChild {
    fn drop(&mut self) {
        if let Some(control) = &self.control {
            control.unregister(self.child.tree());
        }
    }
}

struct WorkerDoneGuard {
    shared: Arc<Shared>,
}

impl Drop for WorkerDoneGuard {
    fn drop(&mut self) {
        self.shared.finish_worker();
    }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

fn configure_child_stdio(command: &mut Command, pipe_stdin: bool) {
    command
        .stdin(if pipe_stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
}

enum StdoutMsg {
    Line(String),
    Error(String),
}

/// A pipe reader/writer thread that can be asked to stop even while a
/// detached descendant keeps its inherited pipe end open. The worker exposes a
/// completion signal so callers can allow a bounded drain grace on normal exit
/// and otherwise stop + join promptly.
struct PipeWorker<T> {
    stop: Arc<AtomicBool>,
    done: Receiver<()>,
    handle: JoinHandle<T>,
}

impl<T: Send + 'static> PipeWorker<T> {
    fn spawn<F>(name: &str, run: F) -> io::Result<Self>
    where
        F: FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let (done_tx, done_rx) = mpsc::channel();
        let handle = thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                let result = run(thread_stop);
                let _ = done_tx.send(());
                result
            })?;
        Ok(Self {
            stop,
            done: done_rx,
            handle,
        })
    }

    fn signal_stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    /// Wait for the worker to finish, but no later than `deadline`.
    fn wait_done_until(&self, deadline: Instant) -> bool {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return match self.done.try_recv() {
                Ok(()) | Err(mpsc::TryRecvError::Disconnected) => true,
                Err(mpsc::TryRecvError::Empty) => false,
            };
        }
        match self.done.recv_timeout(remaining) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => true,
            Err(mpsc::RecvTimeoutError::Timeout) => false,
        }
    }

    fn join(self) -> std::result::Result<T, ()> {
        let Self { stop, handle, .. } = self;
        stop.store(true, Ordering::Release);
        handle.join().map_err(|_| ())
    }
}

#[cfg(unix)]
fn set_pipe_nonblocking<T: std::os::fd::AsRawFd>(pipe: &T) -> io::Result<()> {
    let fd = pipe.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let result = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_pipe_nonblocking<T>(_pipe: &T) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn wait_pipe_ready<T: std::os::fd::AsRawFd>(
    pipe: &T,
    events: libc::c_short,
    stop: &AtomicBool,
) -> io::Result<bool> {
    let fd = pipe.as_raw_fd();
    let timeout = PIPE_POLL_SLICE.as_millis().min(i32::MAX as u128) as libc::c_int;
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(false);
        }
        let mut pfd = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if rc > 0 {
            return Ok(true);
        }
    }
}

#[cfg(unix)]
fn read_pipe_chunk<R: Read + std::os::fd::AsRawFd>(
    pipe: &mut R,
    buf: &mut [u8],
    stop: &AtomicBool,
) -> io::Result<Option<usize>> {
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(None);
        }
        if !wait_pipe_ready(pipe, libc::POLLIN, stop)? {
            return Ok(None);
        }
        if stop.load(Ordering::Acquire) {
            return Ok(None);
        }
        match pipe.read(buf) {
            Ok(len) => return Ok(Some(len)),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(err) => return Err(err),
        }
    }
}

#[cfg(not(unix))]
fn read_pipe_chunk<R: Read>(
    pipe: &mut R,
    buf: &mut [u8],
    stop: &AtomicBool,
) -> io::Result<Option<usize>> {
    if stop.load(Ordering::Acquire) {
        return Ok(None);
    }
    loop {
        match pipe.read(buf) {
            Ok(len) => return Ok(Some(len)),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

#[cfg(unix)]
fn write_pipe_all<R: Write + std::os::fd::AsRawFd>(
    pipe: &mut R,
    bytes: &[u8],
    stop: &AtomicBool,
) -> io::Result<()> {
    let mut remaining = bytes;
    while !remaining.is_empty() {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        if !wait_pipe_ready(pipe, libc::POLLOUT, stop)? {
            return Ok(());
        }
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        match pipe.write(remaining) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write whole buffer",
                ));
            }
            Ok(len) => remaining = &remaining[len..],
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(err) => return Err(err),
        }
    }
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }
    pipe.flush()
}

#[cfg(not(unix))]
fn write_pipe_all<R: Write>(pipe: &mut R, bytes: &[u8], stop: &AtomicBool) -> io::Result<()> {
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }
    pipe.write_all(bytes).and_then(|_| pipe.flush())
}

struct StopAwareReader<R> {
    inner: R,
    stop: Arc<AtomicBool>,
}

impl<R> StopAwareReader<R> {
    fn new(inner: R, stop: Arc<AtomicBool>) -> Self {
        Self { inner, stop }
    }
}

#[cfg(unix)]
impl<R: Read + std::os::fd::AsRawFd> Read for StopAwareReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match read_pipe_chunk(&mut self.inner, buf, &self.stop)? {
            Some(len) => Ok(len),
            None => Ok(0),
        }
    }
}

#[cfg(not(unix))]
impl<R: Read> Read for StopAwareReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.stop.load(Ordering::Acquire) {
            return Ok(0);
        }
        self.inner.read(buf)
    }
}

fn spawn_stdout_reader(
    stdout: ChildStdout,
    tx: SyncSender<StdoutMsg>,
) -> io::Result<PipeWorker<()>> {
    set_pipe_nonblocking(&stdout)?;
    PipeWorker::spawn("aero-agent-stdout", move |stop| {
        read_stdout_lines(stdout, &tx, stop)
    })
}

fn send_stdout_msg(tx: &SyncSender<StdoutMsg>, mut msg: StdoutMsg, stop: &AtomicBool) -> bool {
    loop {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        match tx.try_send(msg) {
            Ok(()) => return true,
            Err(mpsc::TrySendError::Full(returned)) => {
                msg = returned;
                thread::sleep(Duration::from_millis(1));
            }
            Err(mpsc::TrySendError::Disconnected(_)) => return false,
        }
    }
}

fn read_stdout_lines(stdout: ChildStdout, tx: &SyncSender<StdoutMsg>, stop: Arc<AtomicBool>) {
    let mut reader = BufReader::new(StopAwareReader::new(stdout, Arc::clone(&stop)));
    let mut buf = Vec::new();
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        buf.clear();
        match read_line_limited(&mut reader, MAX_LINE_BYTES, &mut buf) {
            Ok(0) => break,
            Ok(_) => {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                while matches!(buf.last().copied(), Some(b'\n' | b'\r')) {
                    buf.pop();
                }
                if buf.is_empty() {
                    continue;
                }
                let line = String::from_utf8_lossy(&buf).into_owned();
                if !send_stdout_msg(tx, StdoutMsg::Line(line), &stop) {
                    break;
                }
            }
            Err(err) => {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let _ = send_stdout_msg(
                    tx,
                    StdoutMsg::Error(format!("failed to read command output: {err}")),
                    &stop,
                );
                break;
            }
        }
    }
}

fn read_line_limited<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
    buf: &mut Vec<u8>,
) -> io::Result<usize> {
    loop {
        let available = match reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            return Ok(buf.len());
        }
        let newline = available.iter().position(|&byte| byte == b'\n');
        let take = newline.map_or(available.len(), |position| position + 1);
        if buf.len().saturating_add(take) > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("line exceeded {max_bytes} bytes"),
            ));
        }
        buf.extend_from_slice(&available[..take]);
        reader.consume(take);
        if newline.is_some() {
            return Ok(buf.len());
        }
    }
}

fn spawn_stderr_reader(stderr: ChildStderr) -> io::Result<PipeWorker<StderrCapture>> {
    set_pipe_nonblocking(&stderr)?;
    PipeWorker::spawn("aero-agent-stderr", move |stop| {
        read_stderr_capture(stderr, &stop)
    })
}

fn spawn_capture_stdout(stdout: ChildStdout) -> io::Result<PipeWorker<CapturedStdout>> {
    set_pipe_nonblocking(&stdout)?;
    PipeWorker::spawn("aero-capture-stdout", move |stop| {
        read_stdout_bounded(stdout, MAX_CAPTURE_STDOUT_BYTES, &stop)
    })
}

fn spawn_capture_stderr(stderr: ChildStderr) -> io::Result<PipeWorker<StderrCapture>> {
    set_pipe_nonblocking(&stderr)?;
    PipeWorker::spawn("aero-capture-stderr", move |stop| {
        read_stderr_capture(stderr, &stop)
    })
}

fn spawn_stdin_writer(pipe: ChildStdin, bytes: Vec<u8>) -> io::Result<PipeWorker<io::Result<()>>> {
    set_pipe_nonblocking(&pipe)?;
    PipeWorker::spawn("aero-agent-stdin", move |stop| {
        write_child_stdin(pipe, bytes, &stop)
    })
}

fn write_child_stdin(mut pipe: ChildStdin, bytes: Vec<u8>, stop: &AtomicBool) -> io::Result<()> {
    let result = write_pipe_all(&mut pipe, &bytes, stop);
    // Dropping the pipe closes the child's stdin.
    drop(pipe);
    match result {
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        other => other,
    }
}

#[derive(Default)]
struct StderrCapture {
    bytes: Vec<u8>,
    truncated: bool,
}

impl StderrCapture {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

#[derive(Default)]
struct CapturedStdout {
    bytes: Vec<u8>,
    truncated: bool,
    read_error: Option<String>,
}

fn read_stderr_capture(mut stderr: ChildStderr, stop: &AtomicBool) -> StderrCapture {
    let mut capture = StderrCapture::default();
    let mut chunk = [0u8; 8192];
    loop {
        match read_pipe_chunk(&mut stderr, &mut chunk, stop) {
            Ok(Some(0)) | Ok(None) => break,
            Ok(Some(len)) => push_tail(
                &mut capture.bytes,
                &chunk[..len],
                MAX_STDERR_BYTES,
                &mut capture.truncated,
            ),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    capture
}

fn read_stdout_bounded(mut stdout: ChildStdout, limit: usize, stop: &AtomicBool) -> CapturedStdout {
    let mut capture = CapturedStdout::default();
    let mut chunk = [0u8; 8192];
    loop {
        match read_pipe_chunk(&mut stdout, &mut chunk, stop) {
            Ok(Some(0)) | Ok(None) => break,
            Ok(Some(len)) => {
                let room = limit.saturating_sub(capture.bytes.len());
                if room > 0 {
                    let take = room.min(len);
                    capture.bytes.extend_from_slice(&chunk[..take]);
                    if take < len {
                        capture.truncated = true;
                    }
                } else {
                    capture.truncated = true;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                capture.read_error = Some(err.to_string());
                break;
            }
        }
    }
    capture
}

fn push_tail(buf: &mut Vec<u8>, bytes: &[u8], max: usize, truncated: &mut bool) {
    if max == 0 {
        *truncated |= !bytes.is_empty();
        return;
    }
    if bytes.len() > max {
        buf.clear();
        buf.extend_from_slice(&bytes[bytes.len() - max..]);
        *truncated = true;
        return;
    }
    let overflow = (buf.len() + bytes.len()).saturating_sub(max);
    if overflow > 0 {
        buf.drain(..overflow);
        *truncated = true;
    }
    buf.extend_from_slice(bytes);
}

fn cancelled_error() -> anyhow::Error {
    anyhow!("cancelled")
}

fn command_failure_message(
    program: &str,
    status: ExitStatus,
    stderr: &StderrCapture,
    secrets: &[String],
) -> String {
    let program = sanitize_text(program, secrets);
    let mut message = format!(
        "command `{}` {}",
        clip_diagnostic(program.trim(), 256),
        describe_exit_status(status)
    );
    if let Some(stderr) = render_stderr_capture(stderr, secrets) {
        message.push_str("\nstderr:\n");
        message.push_str(&stderr);
    }
    message
}

fn describe_exit_status(status: ExitStatus) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return format!("was terminated by signal {signal}");
        }
    }
    if let Some(code) = status.code() {
        format!("exited with code {code}")
    } else {
        format!("ended with {status}")
    }
}

fn attach_stderr_context(
    error: anyhow::Error,
    program: &str,
    stderr: &StderrCapture,
    secrets: &[String],
) -> anyhow::Error {
    let cleaned = sanitize_text(&format!("{error:#}"), secrets);
    let cleaned = cleaned.trim();
    let program = sanitize_text(program, secrets);
    let detail = if cleaned.is_empty() {
        "unknown error"
    } else {
        cleaned
    };
    let mut message = format!(
        "command `{}` failed: {detail}",
        clip_diagnostic(program.trim(), 256)
    );
    if let Some(stderr) = render_stderr_capture(stderr, secrets) {
        message.push_str("\nstderr:\n");
        message.push_str(&stderr);
    }
    anyhow!(message)
}

fn capture_error(
    error: anyhow::Error,
    program: &str,
    stderr: &StderrCapture,
    secrets: &[String],
) -> anyhow::Error {
    attach_stderr_context(error, program, stderr, secrets)
}

fn render_stderr_capture(capture: &StderrCapture, secrets: &[String]) -> Option<String> {
    let raw = capture.text();
    let sanitized = sanitize_text(&raw, secrets);
    let trimmed = sanitized.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut rendered = clip_diagnostic(trimmed, MAX_DIAGNOSTIC_BYTES);
    if capture.truncated {
        rendered.push_str("\n[stderr truncated]");
    }
    Some(rendered)
}

fn clip_diagnostic(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    format!("...{}", &text[start..])
}

fn collect_request_secrets(request: &Request) -> Vec<String> {
    let mut secrets = generic_env_secrets();
    let key_env = request.local.key_env.trim();
    if !key_env.is_empty()
        && let Some(value) = env::var_os(key_env)
    {
        push_secret(&mut secrets, &value.to_string_lossy());
    }
    normalize_secrets(secrets)
}

fn generic_env_secrets() -> Vec<String> {
    generic_env_secrets_from(env::vars_os())
}

fn generic_env_secrets_from<I>(vars: I) -> Vec<String>
where
    I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
{
    let mut secrets = Vec::new();
    for (name, value) in vars {
        let name = name.to_string_lossy();
        if is_sensitive_env_name(&name) {
            push_secret(&mut secrets, &value.to_string_lossy());
        }
    }
    secrets
}

fn collect_command_secrets(command: &Command) -> Vec<String> {
    let mut secrets = generic_env_secrets();
    for (name, value) in command.get_envs() {
        let Some(value) = value else {
            continue;
        };
        let name = name.to_string_lossy();
        if is_sensitive_env_name(&name) {
            push_secret(&mut secrets, &value.to_string_lossy());
        } else if name.eq_ignore_ascii_case("OPENCODE_CONFIG_CONTENT") {
            collect_inline_config_secrets(&value.to_string_lossy(), &mut secrets);
        }
    }

    let args: Vec<String> = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let mut expect_value = false;
    for arg in args {
        if expect_value {
            push_secret(&mut secrets, &arg);
            expect_value = false;
            continue;
        }
        if arg.starts_with('-') {
            if let Some((flag, value)) = arg.split_once('=') {
                if is_sensitive_flag(flag) {
                    push_secret(&mut secrets, value);
                }
            } else if is_sensitive_flag(&arg) {
                expect_value = true;
            }
        }
    }
    secrets
}

/// Collect literal credential values from an inline OpenCode JSON config
/// supplied through the command environment. Only string values under
/// recognizable credential fields are collected; ordinary provider names,
/// models, endpoints, instructions and other configuration never become
/// redaction secrets. No files are read.
fn collect_inline_config_secrets(raw: &str, secrets: &mut Vec<String>) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return;
    };
    collect_config_value_secrets(&value, secrets);
}

fn collect_config_value_secrets(value: &serde_json::Value, secrets: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, value) in map {
                if is_sensitive_credential_key(key) {
                    collect_inline_credential_value(value, secrets);
                } else {
                    collect_config_value_secrets(value, secrets);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_config_value_secrets(item, secrets);
            }
        }
        _ => {}
    }
}

fn collect_inline_credential_value(value: &serde_json::Value, secrets: &mut Vec<String>) {
    match value {
        serde_json::Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.len() >= MIN_SECRET_LEN
                && !trimmed.starts_with('$')
                && !trimmed.starts_with("{env:")
            {
                push_secret(secrets, trimmed);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                if matches!(item, serde_json::Value::String(_)) {
                    collect_inline_credential_value(item, secrets);
                } else {
                    collect_config_value_secrets(item, secrets);
                }
            }
        }
        serde_json::Value::Object(_) => collect_config_value_secrets(value, secrets),
        _ => {}
    }
}

fn push_secret(secrets: &mut Vec<String>, value: &str) {
    if value.len() >= MIN_SECRET_LEN {
        secrets.push(value.to_string());
        let trimmed = value.trim();
        if trimmed != value && trimmed.len() >= MIN_SECRET_LEN {
            secrets.push(trimmed.to_string());
        }
    }
}

fn normalize_secrets(mut secrets: Vec<String>) -> Vec<String> {
    secrets.retain(|secret| secret.len() >= MIN_SECRET_LEN);
    secrets.sort_by(|left, right| right.len().cmp(&left.len()).then_with(|| left.cmp(right)));
    secrets.dedup();
    secrets
}

fn is_sensitive_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    const NEEDLES: &[&str] = &[
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "API_KEY",
        "APIKEY",
        "ACCESS_KEY",
        "PRIVATE_KEY",
        "CREDENTIAL",
        "AUTH",
        "COOKIE",
        "SESSION",
    ];
    if NEEDLES.iter().any(|needle| upper.contains(needle)) {
        return true;
    }
    upper
        .split(['_', '-'])
        .any(|part| matches!(part, "KEY" | "PAT" | "PWD"))
}

fn is_sensitive_flag(flag: &str) -> bool {
    let lower = flag
        .trim_start_matches('-')
        .to_ascii_lowercase()
        .replace('_', "-");
    const NEEDLES: &[&str] = &[
        "token",
        "secret",
        "password",
        "passwd",
        "api-key",
        "apikey",
        "access-key",
        "private-key",
        "authorization",
        "credential",
        "cookie",
        "auth",
    ];
    if NEEDLES.iter().any(|needle| lower.contains(needle)) {
        return true;
    }
    lower
        .split('-')
        .any(|part| matches!(part, "key" | "pat" | "pwd"))
}

fn sanitize_text(text: &str, secrets: &[String]) -> String {
    let mut cleaned = text.to_string();
    for secret in secrets {
        if secret.len() >= MIN_SECRET_LEN && cleaned.contains(secret) {
            cleaned = cleaned.replace(secret, REDACTED);
        }
    }
    let mut output = String::with_capacity(cleaned.len());
    for (index, line) in cleaned.split('\n').enumerate() {
        if index > 0 {
            output.push('\n');
        }
        let line = redact_json_credential_fields(line);
        let line = redact_inline_headers(&line);
        let line = redact_scheme_tokens(&line);
        let line = redact_query_params(&line);
        let line = redact_url_passwords(&line);
        output.push_str(&line);
    }
    output
}

fn normalize_credential_key(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

/// Recognize credential-bearing JSON fields, header names, and query
/// parameters without treating normal prose (for example "author: Jane" or
/// token counts) as credentials.
fn is_sensitive_credential_key(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let normalized = normalize_credential_key(trimmed);
    if matches!(
        normalized.as_str(),
        "auth"
            | "authorization"
            | "proxyauthorization"
            | "token"
            | "accesstoken"
            | "refreshtoken"
            | "idtoken"
            | "authtoken"
            | "sessiontoken"
            | "apikey"
            | "xapikey"
            | "xgoogapikey"
            | "key"
            | "accesskey"
            | "accesskeyid"
            | "secretkey"
            | "secretaccesskey"
            | "privatekey"
            | "pwd"
            | "pass"
            | "password"
            | "passwd"
            | "pat"
            | "secret"
            | "clientsecret"
            | "credential"
            | "credentials"
            | "cookie"
            | "setcookie"
            | "session"
            | "sessionid"
            | "bearer"
            | "sig"
            | "signature"
    ) {
        return true;
    }
    if normalized.ends_with("token")
        || normalized.ends_with("secret")
        || normalized.ends_with("password")
        || normalized.ends_with("passwd")
        || normalized.ends_with("credential")
        || normalized.ends_with("credentials")
        || normalized.ends_with("apikey")
        || normalized.ends_with("authorization")
    {
        return true;
    }
    normalized.ends_with("key") && (trimmed.contains(['-', '_']) || trimmed.ends_with("Key"))
}

fn is_sensitive_query_param(raw: &str) -> bool {
    if is_sensitive_credential_key(raw) {
        return true;
    }
    let normalized = normalize_credential_key(raw);
    normalized.ends_with("signature")
        || matches!(normalized.as_str(), "code" | "oauthcode" | "xamzsignature")
}

/// Redact string/scalar values for recognizable credential keys in inline
/// JSON-like diagnostics (for example `{"api_key":"..."}`), preserving the
/// surrounding structure and non-sensitive fields.
fn redact_json_credential_fields(line: &str) -> String {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut output = String::with_capacity(len);
    let mut cursor = 0usize;
    let mut index = 0usize;
    while index < len {
        if bytes[index] != b'"' {
            index += 1;
            continue;
        }
        let key_start = index + 1;
        let mut key_end = key_start;
        let mut escaped = false;
        while key_end < len {
            let byte = bytes[key_end];
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                break;
            }
            key_end += 1;
        }
        if key_end >= len {
            break;
        }
        let key = &line[key_start..key_end];
        let mut after_key = key_end + 1;
        while after_key < len && matches!(bytes[after_key], b' ' | b'\t') {
            after_key += 1;
        }
        if after_key >= len || bytes[after_key] != b':' || !is_sensitive_credential_key(key) {
            index = key_end + 1;
            continue;
        }
        let mut value_start = after_key + 1;
        while value_start < len && matches!(bytes[value_start], b' ' | b'\t') {
            value_start += 1;
        }
        if value_start >= len {
            index = value_start;
            continue;
        }
        if line[value_start..].starts_with(REDACTED) {
            let end = value_start + REDACTED.len();
            output.push_str(&line[cursor..end]);
            cursor = end;
            index = end;
            continue;
        }
        if bytes[value_start] == b'"' {
            let mut value_end = value_start + 1;
            let mut value_escaped = false;
            while value_end < len {
                let byte = bytes[value_end];
                if value_escaped {
                    value_escaped = false;
                } else if byte == b'\\' {
                    value_escaped = true;
                } else if byte == b'"' {
                    break;
                }
                value_end += 1;
            }
            if value_end >= len {
                break;
            }
            output.push_str(&line[cursor..=value_start]);
            output.push_str(REDACTED);
            cursor = value_end;
            index = value_end + 1;
            continue;
        }
        let mut value_end = value_start;
        while value_end < len && !matches!(bytes[value_end], b',' | b'}' | b']' | b'\n' | b'\r') {
            value_end += 1;
        }
        let mut trimmed_end = value_end;
        while trimmed_end > value_start && bytes[trimmed_end - 1].is_ascii_whitespace() {
            trimmed_end -= 1;
        }
        output.push_str(&line[cursor..value_start]);
        output.push_str(REDACTED);
        cursor = trimmed_end;
        index = value_end;
    }
    output.push_str(&line[cursor..]);
    output
}

fn is_header_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
}

fn is_header_boundary(byte: u8) -> bool {
    byte.is_ascii_whitespace()
        || matches!(
            byte,
            b'{' | b',' | b';' | b'(' | b'[' | b'=' | b'|' | b'>' | b'"' | b'\''
        )
}

/// Identify whether a credential header starts inside a single- or
/// double-quoted diagnostic string, and whether the opening quote itself was
/// escaped by an outer JSON/log envelope (for example `\"X-API-Key: ...\"`).
fn header_quote_context(bytes: &[u8], name_start: usize) -> Option<(u8, bool)> {
    let quote = *bytes.get(name_start.checked_sub(1)?)?;
    if !matches!(quote, b'"' | b'\'') {
        return None;
    }
    let mut backslashes = 0usize;
    let mut index = name_start - 1;
    while index > 0 && bytes[index - 1] == b'\\' {
        backslashes += 1;
        index -= 1;
    }
    Some((quote, backslashes % 2 == 1))
}

/// Find the end of a header value that started inside `quote`. Ordinary
/// quoted contexts honor backslash escapes inside the value; outer-escaped
/// contexts decode one JSON-like escape layer so escaped delimiters and
/// embedded escaped quotes keep their original encoding while surrounding
/// safe content is preserved.
fn header_value_end(line: &str, value_start: usize, quote: u8, outer_escaped: bool) -> usize {
    let bytes = line.as_bytes();
    let len = bytes.len();
    if outer_escaped {
        let mut index = value_start;
        let mut original_escaped = false;
        while index < len {
            let raw_start = index;
            let decoded = if bytes[index] == b'\\' && index + 1 < len {
                let next = bytes[index + 1];
                index += 2;
                next
            } else {
                index += 1;
                bytes[raw_start]
            };
            if original_escaped {
                original_escaped = false;
            } else if decoded == b'\\' {
                original_escaped = true;
            } else if decoded == quote {
                return raw_start;
            }
        }
        return len;
    }
    let mut index = value_start;
    let mut escaped = false;
    while index < len {
        let byte = bytes[index];
        if escaped {
            escaped = false;
        } else if byte == b'\\' {
            escaped = true;
        } else if byte == quote {
            return index;
        }
        index += 1;
    }
    len
}

/// Redact classic and inline `Header-Name: value` diagnostics for recognized
/// credential headers, including headers inside single/double-quoted values,
/// JSON string values, and escaped embedded quotes. Quoted contexts stop at
/// their closing delimiter so surrounding safe fields and text are preserved.
fn redact_inline_headers(line: &str) -> String {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut output = String::with_capacity(len);
    let mut cursor = 0usize;
    let mut index = 0usize;
    while index < len {
        if !is_header_name_byte(bytes[index]) {
            index += 1;
            continue;
        }
        let boundary = index == 0 || is_header_boundary(bytes[index - 1]);
        if !boundary {
            index += 1;
            continue;
        }
        let name_start = index;
        let mut name_end = index;
        while name_end < len && is_header_name_byte(bytes[name_end]) {
            name_end += 1;
        }
        let name = &line[name_start..name_end];
        if !is_sensitive_credential_key(name) {
            index = name_end;
            continue;
        }
        let mut colon = name_end;
        while colon < len && matches!(bytes[colon], b' ' | b'\t') {
            colon += 1;
        }
        if colon >= len || bytes[colon] != b':' {
            index = name_end;
            continue;
        }
        let mut value_start = colon + 1;
        while value_start < len && matches!(bytes[value_start], b' ' | b'\t') {
            value_start += 1;
        }
        if value_start >= len {
            index = len;
            continue;
        }
        if line[value_start..].starts_with(REDACTED) {
            index = value_start + REDACTED.len();
            continue;
        }
        let value_end = match header_quote_context(bytes, name_start) {
            Some((quote, outer_escaped)) => {
                header_value_end(line, value_start, quote, outer_escaped)
            }
            None => len,
        };
        if value_end <= value_start {
            index = name_end;
            continue;
        }
        output.push_str(&line[cursor..value_start]);
        output.push_str(REDACTED);
        cursor = value_end;
        index = value_end;
    }
    output.push_str(&line[cursor..]);
    output
}

/// Redact recognizable credential query parameters (`?api_key=...`,
/// `&access_token=...`) in diagnostic text, preserving unrelated parameters.
fn redact_query_params(line: &str) -> String {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut output = String::with_capacity(len);
    let mut cursor = 0usize;
    let mut index = 0usize;
    while index < len {
        if !matches!(bytes[index], b'?' | b'&') {
            index += 1;
            continue;
        }
        let param_start = index + 1;
        let mut name_end = param_start;
        let mut eq = None;
        while name_end < len {
            let byte = bytes[name_end];
            if byte == b'=' {
                eq = Some(name_end);
                break;
            }
            if matches!(
                byte,
                b'&' | b'#' | b'?' | b'"' | b'\'' | b'<' | b'>' | b')' | b']' | b'}' | b',' | b';'
            ) || byte.is_ascii_whitespace()
            {
                break;
            }
            name_end += 1;
        }
        let Some(eq) = eq else {
            index += 1;
            continue;
        };
        let name = &line[param_start..eq];
        if !is_sensitive_query_param(name) {
            index += 1;
            continue;
        }
        let value_start = eq + 1;
        if line[value_start..].starts_with(REDACTED) {
            let end = value_start + REDACTED.len();
            output.push_str(&line[cursor..end]);
            cursor = end;
            index = end;
            continue;
        }
        let mut value_end = value_start;
        while value_end < len {
            let byte = bytes[value_end];
            if matches!(
                byte,
                b'&' | b'#' | b'?' | b'"' | b'\'' | b'<' | b'>' | b')' | b']' | b'}' | b',' | b';'
            ) || byte.is_ascii_whitespace()
            {
                break;
            }
            value_end += 1;
        }
        output.push_str(&line[cursor..value_start]);
        output.push_str(REDACTED);
        cursor = value_end;
        index = value_end;
    }
    output.push_str(&line[cursor..]);
    output
}

fn redact_scheme_tokens(line: &str) -> String {
    const SCHEMES: [&[u8]; 2] = [b"bearer ", b"basic "];
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut output = String::with_capacity(len);
    let mut cursor = 0usize;
    let mut index = 0usize;
    while index < len {
        let scheme_len = SCHEMES.iter().find_map(|scheme| {
            let scheme_len = scheme.len();
            (index + scheme_len <= len
                && bytes[index..index + scheme_len].eq_ignore_ascii_case(scheme))
            .then_some(scheme_len)
        });
        let Some(scheme_len) = scheme_len else {
            index += 1;
            continue;
        };
        let after_scheme = index + scheme_len;
        let mut token_start = after_scheme;
        while token_start < len && bytes[token_start].is_ascii_whitespace() {
            token_start += 1;
        }
        let quote = if token_start < len && matches!(bytes[token_start], b'"' | b'\'') {
            Some(bytes[token_start])
        } else {
            None
        };
        let token_body = token_start + usize::from(quote.is_some());
        let mut token_end = token_body;
        while token_end < len {
            let byte = bytes[token_end];
            if byte.is_ascii_whitespace()
                || matches!(byte, b',' | b';' | b')' | b']' | b'}')
                || Some(byte) == quote
            {
                break;
            }
            token_end += 1;
        }
        if token_end == token_body {
            output.push_str(&line[cursor..token_body]);
            cursor = token_body;
            index = token_body;
            continue;
        }
        if line[token_body..].starts_with(REDACTED) {
            let end = token_body + REDACTED.len();
            index = end;
            continue;
        }
        output.push_str(&line[cursor..token_body]);
        output.push_str(REDACTED);
        cursor = token_end;
        index = token_end;
    }
    output.push_str(&line[cursor..]);
    output
}

/// Redact URL userinfo in diagnostic output: `user:password@host` becomes
/// `user:[REDACTED]@host`, and an opaque token-only userinfo without a colon
/// (`https://token@host/path`) becomes `https://[REDACTED]@host/path`.
///
/// This sanitizer is applied only to diagnostics (stderr, status/tool/error
/// events, captured failure text). Streamed model-generated `Text` events are
/// never rewritten, so legitimate code or prose is left intact.
fn redact_url_passwords(line: &str) -> String {
    let mut output = String::with_capacity(line.len());
    let mut cursor = 0usize;
    while let Some(relative) = line[cursor..].find("://") {
        let authority_start = cursor + relative + 3;
        let authority_len = line[authority_start..]
            .find(|ch: char| matches!(ch, '/' | '?' | '#') || ch.is_whitespace())
            .unwrap_or(line.len() - authority_start);
        let authority = &line[authority_start..authority_start + authority_len];
        if let Some(at) = authority.rfind('@') {
            let userinfo = &authority[..at];
            if !userinfo.is_empty() {
                if let Some(colon) = userinfo.find(':') {
                    let password_start = authority_start + colon + 1;
                    let password_end = authority_start + at;
                    if password_end > password_start {
                        output.push_str(&line[cursor..password_start]);
                        output.push_str(REDACTED);
                        cursor = password_end;
                        continue;
                    }
                } else {
                    let userinfo_end = authority_start + at;
                    output.push_str(&line[cursor..authority_start]);
                    output.push_str(REDACTED);
                    cursor = userinfo_end;
                    continue;
                }
            }
        }
        output.push_str(&line[cursor..authority_start]);
        cursor = authority_start;
    }
    output.push_str(&line[cursor..]);
    output
}

#[cfg(test)]
mod url_redaction_tests {
    use super::*;

    #[test]
    fn sanitizer_redacts_url_userinfo_passwords_tokens_and_exact_secrets() {
        let secrets = vec!["exact-secret-value".to_string()];
        let input = "line1 https://user:pass123@example.com:8443/v1?x=1#frag\n\
            token-only https://ghp_OpaqueToken987@api.example.com/v1\n\
            token-only http://single-token@127.0.0.1:8080/v1\n\
            ipv6 https://tok@[::1]:9000/v1\n\
            quoted \"https://quote-token@example.org/path\"\n\
            upper HTTPS://CaseUser:CasePass@Example.com/V1 and HTTPS://CaseToken@Example.com\n\
            exact https://exact-secret-value@example.com/a and https://user:exact-secret-value@example.com/b\n\
            benign https://example.com/v1/path?email=user@example.com and mailto:user@example.com\n\
            unchanged /v1/models and git@github.com:org/repo.git";
        let output = sanitize_text(input, &secrets);
        for leaked in [
            "pass123",
            "ghp_OpaqueToken987",
            "single-token",
            "tok@",
            "quote-token",
            "CasePass",
            "CaseToken",
            "exact-secret-value",
        ] {
            assert!(!output.contains(leaked), "leaked {leaked}: {output}");
        }
        assert!(
            output.contains("https://user:[REDACTED]@example.com:8443/v1?x=1#frag"),
            "{output}"
        );
        assert!(
            output.contains("https://[REDACTED]@api.example.com/v1"),
            "{output}"
        );
        assert!(
            output.contains("http://[REDACTED]@127.0.0.1:8080/v1"),
            "{output}"
        );
        assert!(
            output.contains("https://[REDACTED]@[::1]:9000/v1"),
            "{output}"
        );
        assert!(
            output.contains("\"https://[REDACTED]@example.org/path\""),
            "{output}"
        );
        assert!(
            output.contains("HTTPS://CaseUser:[REDACTED]@Example.com/V1"),
            "{output}"
        );
        assert!(
            output.contains("HTTPS://[REDACTED]@Example.com"),
            "{output}"
        );
        assert!(
            output.contains("https://[REDACTED]@example.com/a"),
            "{output}"
        );
        assert!(
            output.contains("https://user:[REDACTED]@example.com/b"),
            "{output}"
        );
        assert!(
            output.contains("https://example.com/v1/path?email=user@example.com"),
            "{output}"
        );
        assert!(output.contains("mailto:user@example.com"), "{output}");
        assert!(output.contains("git@github.com:org/repo.git"), "{output}");
        assert!(output.contains("/v1/models"), "{output}");
        assert_eq!(sanitize_text(&output, &secrets), output);
    }
}
#[test]
fn sanitizer_redacts_query_params_inline_json_headers_and_keeps_benign_text() {
    let input = concat!(
        "GET https://api.example.com/v1?api_key=query-secret-a&x=1&access_token=query-secret-b#frag\n",
        "{\"authorization\":\"Bearer json-secret-a\",\"api_key\":\"json-secret-b\",",
        "\"x-api-key\":\"json-secret-c\",\"content\":\"normal text\",",
        "\"token_count\":42,\"max_tokens\":100,\"author\":\"Jane\"}\n",
        "upstream failed: Authorization: Basic aGVhZGVyLXNlY3JldA==\n",
        "X-API-Key: header-secret-a\n",
        "Cookie: session=header-secret-b; theme=dark\n",
        "Content-Type: application/json\n",
        "benign The token budget is 4096; author: Jane; see https://example.com/v1?x=1&email=user@example.com\n",
        "unknown=arbitrary-secret-values-are-not-recognizable",
    );
    let output = sanitize_text(input, &[]);
    for leaked in [
        "query-secret-a",
        "query-secret-b",
        "json-secret-a",
        "json-secret-b",
        "json-secret-c",
        "aGVhZGVyLXNlY3JldA",
        "header-secret-a",
        "header-secret-b",
    ] {
        assert!(!output.contains(leaked), "leaked {leaked}: {output}");
    }
    assert!(
        output.contains(
            "https://api.example.com/v1?api_key=[REDACTED]&x=1&access_token=[REDACTED]#frag"
        ),
        "{output}"
    );
    assert!(output.contains("\"content\":\"normal text\""), "{output}");
    assert!(output.contains("\"token_count\":42"), "{output}");
    assert!(output.contains("\"max_tokens\":100"), "{output}");
    assert!(output.contains("\"author\":\"Jane\""), "{output}");
    assert!(
        output.contains("Content-Type: application/json"),
        "{output}"
    );
    assert!(
            output.contains("benign The token budget is 4096; author: Jane; see https://example.com/v1?x=1&email=user@example.com"),
            "{output}"
        );
    // Unrecognized arbitrary values remain a documented limitation.
    assert!(output.contains("unknown=arbitrary-secret-values-are-not-recognizable"));
    assert_eq!(
        sanitize_text(&output, &[]),
        output,
        "sanitizer must be idempotent"
    );

    let bearer = sanitize_text("call failed: Bearer xyz123", &[]);
    assert!(bearer.contains("Bearer [REDACTED]"), "{bearer}");
    assert_eq!(sanitize_text(&bearer, &[]), bearer);
    let quoted = sanitize_text("{\"token\":\"abc\",\"note\":\"ok\"}", &[]);
    assert_eq!(quoted, "{\"token\":\"[REDACTED]\",\"note\":\"ok\"}");
    assert_eq!(sanitize_text(&quoted, &[]), quoted);
}

#[test]
fn sanitizer_redacts_quoted_json_and_escaped_credential_headers() {
    let cases = [
        (
            r#"header "X-API-Key: quoted-secret-b" end"#,
            r#"header "X-API-Key: [REDACTED]" end"#,
            "quoted-secret-b",
        ),
        (
            r#"{"error":"X-API-Key: json-header-secret-c","note":"ok"}"#,
            r#"{"error":"X-API-Key: [REDACTED]","note":"ok"}"#,
            "json-header-secret-c",
        ),
        (
            "'Cookie: session=cookie-secret-a; theme=dark' trailing",
            "'Cookie: [REDACTED]' trailing",
            "cookie-secret-a",
        ),
        (
            r#"{"detail":"Authorization: Bearer auth-secret-a","ok":true}"#,
            r#"{"detail":"Authorization: [REDACTED]","ok":true}"#,
            "auth-secret-a",
        ),
        (
            r#""Proxy-Authorization: Basic auth-secret-b" after"#,
            r#""Proxy-Authorization: [REDACTED]" after"#,
            "auth-secret-b",
        ),
        (
            r#"{"error":"X-Api-Key: key-secret-a","note":"ok"}"#,
            r#"{"error":"X-Api-Key: [REDACTED]","note":"ok"}"#,
            "key-secret-a",
        ),
        (
            r#"{"error":"X-API-Key: escaped\"tail-secret","note":"ok"}"#,
            r#"{"error":"X-API-Key: [REDACTED]","note":"ok"}"#,
            r#"escaped\"tail-secret"#,
        ),
        (
            r#"{"error":"\"X-API-Key: outer-secret\"","note":"ok"}"#,
            r#"{"error":"\"X-API-Key: [REDACTED]\"","note":"ok"}"#,
            "outer-secret",
        ),
        (
            r#""X-API-Key: clé-secrète" après"#,
            r#""X-API-Key: [REDACTED]" après"#,
            "clé-secrète",
        ),
        (
            r#""X-API-Key: first-secret","Cookie: second-secret""#,
            r#""X-API-Key: [REDACTED]","Cookie: [REDACTED]""#,
            "first-secret",
        ),
    ];
    for (input, expected, secret) in cases {
        let output = sanitize_text(input, &[]);
        assert!(!output.contains(secret), "leaked {secret}: {output}");
        if input.contains("second-secret") {
            assert!(!output.contains("second-secret"), "{output}");
            assert!(
                output.contains(r#""X-API-Key: [REDACTED]","Cookie: [REDACTED]""#),
                "{output}"
            );
        } else {
            assert_eq!(output, expected);
        }
        assert_eq!(
            sanitize_text(&output, &[]),
            output,
            "not idempotent: {output}"
        );
    }
    let benign = r#"préface "author: José" — note: café; {"content":"normal text"}"#;
    assert_eq!(sanitize_text(benign, &[]), benign);
}

#[test]
fn inline_opencode_config_secrets_only_collect_credential_literals() {
    let config = serde_json::json!({
        "providers": {
            "synthetic": {
                "name": "benign-provider-name",
                "settings": {
                    "baseURL": "https://synthetic.invalid/v1",
                    "apiKey": "inline-provider-secret-a"
                },
                "headers": {
                    "Authorization": "Bearer inline-header-secret-b"
                }
            }
        },
        "instructions": ["benign-instruction-note"],
        "referenceOnly": {"apiKey": "$SYNTHETIC_ENV_NAME"}
    });
    let mut command = Command::new("sh");
    command.env("OPENCODE_CONFIG_CONTENT", config.to_string());
    let secrets = normalize_secrets(collect_command_secrets(&command));
    assert!(
        secrets
            .iter()
            .any(|value| value == "inline-provider-secret-a")
    );
    assert!(
        secrets
            .iter()
            .any(|value| value == "Bearer inline-header-secret-b")
    );
    assert!(!secrets.iter().any(|value| value == "benign-provider-name"));
    assert!(
        !secrets
            .iter()
            .any(|value| value == "benign-instruction-note")
    );
    assert!(!secrets.iter().any(|value| value == "$SYNTHETIC_ENV_NAME"));
    let diagnostic = "failed with inline-provider-secret-a and Bearer inline-header-secret-b; benign-provider-name";
    let sanitized = sanitize_text(diagnostic, &secrets);
    assert!(
        !sanitized.contains("inline-provider-secret-a"),
        "{sanitized}"
    );
    assert!(!sanitized.contains("inline-header-secret-b"), "{sanitized}");
    assert!(sanitized.contains("benign-provider-name"), "{sanitized}");
}

#[test]
fn assistant_text_events_are_never_rewritten_by_diagnostic_sanitizer() {
    let (tx, rx) = mpsc::channel();
    let shared = Arc::new(Shared::new(tx, vec!["assistant-exact-secret".to_string()]));
    let assistant = "X-API-Key: assistant-exact-secret\nliteral prose stays";
    shared.emit(Event::Text(assistant.to_string()));
    shared.emit(Event::Status(
        "X-API-Key: assistant-exact-secret".to_string(),
    ));
    let text = rx.recv_timeout(Duration::from_secs(1)).expect("text event");
    let status = rx
        .recv_timeout(Duration::from_secs(1))
        .expect("status event");
    assert_eq!(text, Event::Text(assistant.to_string()));
    match status {
        Event::Status(detail) => {
            assert!(!detail.contains("assistant-exact-secret"), "{detail}");
        }
        other => panic!("expected status, got {other:?}"),
    }
}

#[test]
fn shared_key_env_validation_rejects_secret_shapes_without_echo() {
    for valid in [
        "OPENAI_API_KEY",
        "LOCAL_API_KEY",
        "_LOCAL2",
        "my_key",
        "NPM_TOKEN",
        "MY_SECRET",
        "SECRET_KEY",
        "",
    ] {
        let expected = valid.trim().to_string();
        assert_eq!(
            validate_key_env_name(valid).unwrap(),
            expected,
            "ordinary name should pass: {valid:?}"
        );
    }
    let too_long = format!("LOCAL_{}", "A".repeat(58));
    assert_eq!(too_long.len(), 64);
    assert_eq!(validate_key_env_name(&too_long).unwrap(), too_long);
    assert!(validate_key_env_name(&"LOCAL_".repeat(12)).is_err());
    for secret in [
        "sk-proj-abc123",
        "sk_live_secret",
        "xai-abcdef1234567890",
        "pplx-abcdef1234567890",
        "secret_abcdef1234567890",
        "sbp_abcdef1234567890",
        "NPM_TOKEN_IS_FINE_BUT_npm_abcdef1234567890",
        "ghp_abcdef1234567890",
        "github_pat_abcdef1234567890",
        "xoxb-1234567890",
        "AIzaSyExample",
        "AKIAabcdef1234567890",
        "abcdef0123456789abcdef0123456789",
        "0123456789abcdef0123456789abcdef01234567",
        "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
        "dGhpcyBpcyBhIHNlY3JldCB0b2tlbg==",
        "QWxleGFuZGVyU3VwZXJTZWNyZXRLZXlUb2tlbg",
        "Bearer sk-abc",
        "OPENAI-KEY",
        "1TOKEN",
    ] {
        let error = validate_key_env_name(secret).expect_err("secret/invalid shape must fail");
        assert!(!error.contains(secret), "error echoed value: {error}");
        assert!(
            !error.contains(&secret[..secret.len().min(8)]),
            "error leaked prefix: {error}"
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};
    use tempfile::tempdir;

    fn context_with_secrets(secrets: Vec<String>) -> (RunContext, Receiver<Event>, Arc<Shared>) {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared::new(tx, secrets));
        (
            RunContext {
                shared: Arc::clone(&shared),
            },
            rx,
            shared,
        )
    }

    fn sample_request(workspace: PathBuf) -> Request {
        Request {
            model: Model {
                source: Source::Pi,
                id: "provider/model-1".to_string(),
                label: "Model One".to_string(),
            },
            workspace,
            prompt: "Do the thing".to_string(),
            images: Vec::new(),
            access: Access::Ask,
            local: LocalConfig {
                base_url: String::new(),
                key_env: String::new(),
            },
        }
    }

    fn spawn_marker_stream(marker: PathBuf) -> (Run, JoinHandle<Result<()>>, Receiver<String>) {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared::new(tx, Vec::new()));
        let ctx = RunContext {
            shared: Arc::clone(&shared),
        };
        let (line_tx, line_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let mut command = Command::new("sh");
            command
                .arg("-c")
                .arg("(sleep 0.6; printf alive > \"$1\") & printf 'started\\n'; wait")
                .arg("sh")
                .arg(&marker);
            ctx.stream(command, None, move |line| {
                let _ = line_tx.send(line.to_string());
                Ok(())
            })
        });
        let run = Run {
            events: rx,
            shared,
            worker: Mutex::new(None),
        };
        (run, handle, line_rx)
    }

    #[test]
    fn stream_runs_process_pipes_stdin_and_yields_lines() {
        let (ctx, _rx, _shared) = context_with_secrets(Vec::new());
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg("cat; printf 'second\\n\\nthird-without-newline'");
        let mut lines = Vec::new();
        ctx.stream(command, Some(b"first\n".to_vec()), |line| {
            lines.push(line.to_string());
            Ok(())
        })
        .expect("stream should succeed");
        assert_eq!(lines, vec!["first", "second", "third-without-newline"]);
    }

    #[test]
    fn stream_uses_null_stdin_when_none() {
        let (ctx, _rx, _shared) = context_with_secrets(Vec::new());
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg("if read line; then printf 'read:%s\\n' \"$line\"; else printf 'eof\\n'; fi");
        let mut lines = Vec::new();
        ctx.stream(command, None, |line| {
            lines.push(line.to_string());
            Ok(())
        })
        .expect("stream should succeed");
        assert_eq!(lines, vec!["eof"]);
    }

    #[test]
    fn stream_surfaces_nonzero_exit_and_redacts_secrets() {
        let (ctx, _rx, _shared) = context_with_secrets(vec!["env-secret-123456".to_string()]);
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg("printf 'boom env-secret-123456 arg-secret-abcdef\\n' >&2; exit 7")
            .arg("sh")
            .arg("--api-key")
            .arg("arg-secret-abcdef");
        let error = ctx
            .stream(command, None, |_| Ok(()))
            .expect_err("nonzero exit must fail");
        let message = format!("{error:#}");
        assert!(message.contains("exited with code 7"), "{message}");
        assert!(message.contains("boom"), "{message}");
        assert!(message.contains(REDACTED), "{message}");
        assert!(!message.contains("env-secret-123456"), "{message}");
        assert!(!message.contains("arg-secret-abcdef"), "{message}");
    }

    #[test]
    fn stream_reports_spawn_failure() {
        let (ctx, _rx, _shared) = context_with_secrets(Vec::new());
        let error = ctx
            .stream(
                Command::new("/definitely/not/a/real/aero-test-binary"),
                None,
                |_| Ok(()),
            )
            .expect_err("missing binary must fail");
        let message = format!("{error:#}");
        assert!(message.contains("failed to start"), "{message}");
    }

    #[test]
    fn stream_stops_process_group_on_callback_error() {
        let (ctx, _rx, _shared) = context_with_secrets(Vec::new());
        let dir = tempdir().expect("tempdir");
        let marker = dir.path().join("callback-survived");
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg("(sleep 0.5; printf alive > \"$1\") & printf 'first\\n'; wait")
            .arg("sh")
            .arg(&marker);
        let started = Instant::now();
        let error = ctx
            .stream(command, None, |line| {
                if line == "first" {
                    bail!("callback rejected line");
                }
                Ok(())
            })
            .expect_err("callback error must fail stream");
        assert!(format!("{error:#}").contains("callback rejected line"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "stream did not stop promptly"
        );
        thread::sleep(Duration::from_millis(750));
        assert!(
            !marker.exists(),
            "background process group survived callback failure"
        );
    }

    #[test]
    fn stream_drains_large_stderr_without_deadlock() {
        let (ctx, _rx, _shared) = context_with_secrets(Vec::new());
        let dir = tempdir().expect("tempdir");
        let noise = dir.path().join("noise");
        fs::write(&noise, vec![b'e'; 1024 * 1024]).expect("write noise");
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg("cat \"$1\" >&2; printf 'finished\\n'")
            .arg("sh")
            .arg(&noise);
        let mut lines = Vec::new();
        ctx.stream(command, None, |line| {
            lines.push(line.to_string());
            Ok(())
        })
        .expect("large stderr must be drained");
        assert_eq!(lines, vec!["finished"]);
    }

    #[test]
    fn stream_keeps_stderr_tail_on_failure() {
        let (ctx, _rx, _shared) = context_with_secrets(Vec::new());
        let dir = tempdir().expect("tempdir");
        let noise = dir.path().join("noise");
        fs::write(&noise, vec![b'z'; 512 * 1024]).expect("write noise");
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg("cat \"$1\" >&2; printf 'failure-tail-marker\\n' >&2; exit 5")
            .arg("sh")
            .arg(&noise);
        let error = ctx
            .stream(command, None, |_| Ok(()))
            .expect_err("nonzero exit must fail");
        let message = format!("{error:#}");
        assert!(message.contains("exited with code 5"), "{message}");
        assert!(message.contains("failure-tail-marker"), "{message}");
        assert!(message.contains("stderr truncated"), "{message}");
    }

    #[test]
    fn capture_returns_output_and_reports_sanitized_errors() {
        let mut ok = Command::new("sh");
        ok.arg("-c").arg("printf 'hello\\nworld\\n'");
        let output = capture(ok, Duration::from_secs(5)).expect("capture should succeed");
        assert_eq!(output, "hello\nworld\n");

        let mut bad = Command::new("sh");
        bad.arg("-c")
            .arg("printf 'bad-secret-9999\\n' >&2; exit 4")
            .arg("sh")
            .arg("--token")
            .arg("bad-secret-9999");
        let error = capture(bad, Duration::from_secs(5)).expect_err("nonzero exit must fail");
        let message = format!("{error:#}");
        assert!(message.contains("exited with code 4"), "{message}");
        assert!(message.contains(REDACTED), "{message}");
        assert!(!message.contains("bad-secret-9999"), "{message}");
    }

    fn wait_for_marker(path: &std::path::Path, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if path.exists() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        path.exists()
    }

    #[test]
    fn cancel_during_context_capture_kills_blocking_preflight_promptly() {
        let dir = tempdir().expect("tempdir");
        let marker = dir.path().join("preflight-cancel-survived");
        let started = dir.path().join("preflight-started");
        let (ctx, _rx, shared) = context_with_secrets(Vec::new());
        let worker_ctx = ctx.clone();
        let worker_marker = marker.clone();
        let worker_started = started.clone();
        let handle = thread::spawn(move || {
            let mut command = Command::new("sh");
            command
                .arg("-c")
                .arg("printf started > \"$2\"; (sleep 0.7; printf alive > \"$1\") & wait")
                .arg("sh")
                .arg(&worker_marker)
                .arg(&worker_started);
            worker_ctx.capture(command, Duration::from_secs(30))
        });
        assert!(
            wait_for_marker(&started, Duration::from_secs(3)),
            "blocking fake preflight did not start"
        );
        let cancel_at = Instant::now();
        shared.cancel();
        let result = handle
            .join()
            .expect("capture thread panicked")
            .expect_err("cancelled preflight must fail");
        let elapsed = cancel_at.elapsed();
        assert!(
            format!("{result:#}").contains("cancelled"),
            "unexpected cancellation error: {result:#}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "preflight cancellation took too long: {elapsed:?}"
        );
        thread::sleep(Duration::from_millis(800));
        assert!(
            !marker.exists(),
            "preflight process group survived Run::cancel"
        );
    }

    #[test]
    fn capture_timeout_kills_process_group_and_reaps() {
        let dir = tempdir().expect("tempdir");
        let marker = dir.path().join("timeout-survived");
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg("(sleep 0.7; printf alive > \"$1\") & printf 'started\\n'; wait")
            .arg("sh")
            .arg(&marker);
        let started = Instant::now();
        let error = capture(command, Duration::from_millis(200)).expect_err("must time out");
        let elapsed = started.elapsed();
        assert!(format!("{error:#}").contains("timed out"), "{error:#}");
        assert!(
            elapsed >= Duration::from_millis(150),
            "timeout fired too early: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "timeout took too long: {elapsed:?}"
        );
        thread::sleep(Duration::from_millis(800));
        assert!(
            !marker.exists(),
            "background process survived capture timeout"
        );
    }

    #[test]
    fn repeated_run_cancel_is_idempotent_and_still_reaps_child() {
        let dir = tempdir().expect("tempdir");
        let marker = dir.path().join("repeat-cancel-survived");
        let (run, handle, lines) = spawn_marker_stream(marker.clone());
        let first = lines
            .recv_timeout(Duration::from_secs(3))
            .expect("child did not start");
        assert_eq!(first, "started");
        let started = Instant::now();
        run.cancel();
        run.cancel();
        let result = handle.join().expect("stream thread panicked");
        let error = result.expect_err("cancelled stream must fail");
        assert!(format!("{error:#}").contains("cancelled"), "{error:#}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "repeated cancel took too long: {:?}",
            started.elapsed()
        );
        thread::sleep(Duration::from_millis(750));
        assert!(
            !marker.exists(),
            "process group survived repeated cancellation"
        );
    }

    #[test]
    fn run_cancel_kills_process_group_and_unblocks_stream() {
        let dir = tempdir().expect("tempdir");
        let marker = dir.path().join("cancel-survived");
        let (run, handle, lines) = spawn_marker_stream(marker.clone());
        let first = lines
            .recv_timeout(Duration::from_secs(3))
            .expect("child did not start");
        assert_eq!(first, "started");
        let started = Instant::now();
        run.cancel();
        let result = handle.join().expect("stream thread panicked");
        let error = result.expect_err("cancelled stream must fail");
        assert!(format!("{error:#}").contains("cancelled"), "{error:#}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cancel took too long: {:?}",
            started.elapsed()
        );
        thread::sleep(Duration::from_millis(750));
        assert!(!marker.exists(), "process group survived cancellation");
    }

    #[test]
    fn dropping_run_cancels_and_kills_process_group() {
        let dir = tempdir().expect("tempdir");
        let marker = dir.path().join("drop-survived");
        let (run, handle, lines) = spawn_marker_stream(marker.clone());
        let first = lines
            .recv_timeout(Duration::from_secs(3))
            .expect("child did not start");
        assert_eq!(first, "started");
        let started = Instant::now();
        drop(run);
        let result = handle.join().expect("stream thread panicked");
        let error = result.expect_err("dropped run must cancel stream");
        assert!(format!("{error:#}").contains("cancelled"), "{error:#}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "drop cancellation took too long: {:?}",
            started.elapsed()
        );
        thread::sleep(Duration::from_millis(750));
        assert!(!marker.exists(), "process group survived dropping the run");
    }

    #[test]
    fn request_validation_rejects_bad_inputs() {
        let dir = tempdir().expect("tempdir");
        let mut valid = sample_request(dir.path().to_path_buf());
        prepare_request(&mut valid).expect("valid request should pass");

        let mut missing_workspace = sample_request(dir.path().join("missing"));
        let error = prepare_request(&mut missing_workspace).expect_err("missing workspace");
        assert!(format!("{error:#}").contains("workspace"), "{error:#}");

        let mut empty_prompt = sample_request(dir.path().to_path_buf());
        empty_prompt.prompt = "   \n".to_string();
        let error = prepare_request(&mut empty_prompt).expect_err("empty prompt");
        assert!(format!("{error:#}").contains("prompt"), "{error:#}");

        let mut bad_model = sample_request(dir.path().to_path_buf());
        bad_model.model.id = "bad model".to_string();
        let error = prepare_request(&mut bad_model).expect_err("bad model id");
        assert!(format!("{error:#}").contains("model id"), "{error:#}");

        let mut bad_mime = sample_request(dir.path().to_path_buf());
        bad_mime.images = vec![Attachment {
            name: "note.txt".to_string(),
            mime: "text/plain".to_string(),
            bytes: vec![1, 2, 3],
        }];
        let error = prepare_request(&mut bad_mime).expect_err("bad mime");
        assert!(
            format!("{error:#}").contains("unsupported type"),
            "{error:#}"
        );

        let mut bad_name = sample_request(dir.path().to_path_buf());
        bad_name.images = vec![Attachment {
            name: "../escape.png".to_string(),
            mime: "image/png".to_string(),
            bytes: vec![1, 2, 3],
        }];
        let error = prepare_request(&mut bad_name).expect_err("bad name");
        assert!(
            format!("{error:#}").contains("invalid file name"),
            "{error:#}"
        );

        let mut empty_image = sample_request(dir.path().to_path_buf());
        empty_image.images = vec![Attachment {
            name: "empty.png".to_string(),
            mime: "image/png".to_string(),
            bytes: Vec::new(),
        }];
        let error = prepare_request(&mut empty_image).expect_err("empty image");
        assert!(format!("{error:#}").contains("empty"), "{error:#}");

        let mut good_image = sample_request(dir.path().to_path_buf());
        good_image.images = vec![Attachment {
            name: " photo.png ".to_string(),
            mime: " IMAGE/PNG ".to_string(),
            bytes: vec![1, 2, 3],
        }];
        prepare_request(&mut good_image).expect("valid image should pass");
        assert_eq!(good_image.images[0].name, "photo.png");
        assert_eq!(good_image.images[0].mime, "image/png");

        // LocalConfig is provider-specific; adapters own its validation.
        let mut local_source = sample_request(dir.path().to_path_buf());
        local_source.model.source = Source::Local;
        prepare_request(&mut local_source)
            .expect("shared validation leaves LocalConfig to adapters");
    }

    #[test]
    fn start_proposal_validates_synchronously_and_ignores_access() {
        let dir = tempdir().expect("tempdir");
        let mut invalid_workspace = sample_request(dir.path().join("missing"));
        invalid_workspace.model.source = Source::OpenCode;
        invalid_workspace.model.id = "fake/fake-1".to_string();
        let error = start_proposal(invalid_workspace)
            .err()
            .expect("missing workspace must fail before spawning");
        assert!(format!("{error:#}").contains("workspace"), "{error:#}");

        let mut invalid_local = sample_request(dir.path().to_path_buf());
        invalid_local.model.source = Source::Local;
        invalid_local.local.base_url = "not a url".to_string();
        let error = start_proposal(invalid_local)
            .err()
            .expect("invalid Local config must fail closed before spawning");
        assert!(
            format!("{error:#}").contains("base URL") || format!("{error:#}").contains("url"),
            "{error:#}"
        );

        let mut invalid_model = sample_request(dir.path().to_path_buf());
        invalid_model.model.source = Source::OpenAI;
        invalid_model.model.id = "bad model id".to_string();
        let error = start_proposal(invalid_model)
            .err()
            .expect("invalid model id must fail before spawning");
        assert!(format!("{error:#}").contains("model id"), "{error:#}");

        // Access is deliberately irrelevant to proposal routing: Build is
        // accepted by preflight without becoming an ordinary tool-capable run.
        let mut build_proposal = sample_request(dir.path().to_path_buf());
        build_proposal.model.source = Source::Local;
        build_proposal.access = Access::Build;
        build_proposal.local.base_url = "http://127.0.0.1:9/v1".to_string();
        validate_proposal_request(&build_proposal)
            .expect("proposal preflight should ignore Access::Build");

        // Ordinary start keeps its existing signature and asynchronous validation.
        let mut ordinary = sample_request(dir.path().join("missing"));
        ordinary.model.source = Source::OpenCode;
        ordinary.model.id = "fake/fake-1".to_string();
        let run = start(ordinary);
        drop(run);
    }

    #[test]
    fn sanitizer_redacts_common_credential_shapes() {
        let secrets = vec!["exact-secret-value".to_string()];
        let input = "Authorization: Bearer abc.def\napi call failed: Bearer xyz123 exact-secret-value https://user:pass123@example.com/v1";
        let output = sanitize_text(input, &secrets);
        assert!(!output.contains("abc.def"), "{output}");
        assert!(!output.contains("xyz123"), "{output}");
        assert!(!output.contains("exact-secret-value"), "{output}");
        assert!(!output.contains("pass123"), "{output}");
        assert!(output.contains("Bearer [REDACTED]"), "{output}");
        assert!(
            output.contains("https://user:[REDACTED]@example.com/v1"),
            "{output}"
        );
    }

    #[test]
    fn dropping_run_offloads_join_and_keeps_retained_cleanup_until_worker_exit() {
        use std::sync::Condvar;
        let root = tempdir().expect("tempdir");
        let workspace = root.path().join("worker-cwd");
        fs::create_dir_all(&workspace).expect("create worker cwd");
        let cleanup = tempfile::Builder::new()
            .prefix("aero-retained-")
            .tempdir_in(root.path())
            .expect("create retained cleanup dir");
        let cleanup_path = cleanup.path().to_path_buf();
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared::new(tx, Vec::new()));
        shared.retain_cleanup(Box::new(cleanup));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (started_tx, started_rx) = mpsc::channel();
        let (checked_tx, checked_rx) = mpsc::channel();
        let worker_shared = Arc::clone(&shared);
        let worker_workspace = workspace.clone();
        let worker_gate = Arc::clone(&gate);
        let handle = thread::spawn(move || {
            let _done = WorkerDoneGuard {
                shared: worker_shared,
            };
            let _ = started_tx.send(());
            let (lock, cv) = &*worker_gate;
            let mut released = lock.lock().expect("gate lock");
            while !*released {
                released = cv.wait(released).expect("gate wait");
            }
            drop(released);
            assert!(
                worker_workspace.is_dir(),
                "retained worker cwd was deleted while the worker was still running"
            );
            let _ = checked_tx.send(());
        });
        started_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("worker did not start");
        let run = Run {
            events: rx,
            shared: Arc::clone(&shared),
            worker: Mutex::new(Some(handle)),
        };
        let drop_started = Instant::now();
        drop(run);
        assert!(
            drop_started.elapsed() < Duration::from_millis(250),
            "Run::drop blocked the UI thread: {:?}",
            drop_started.elapsed()
        );
        assert!(
            cleanup_path.exists(),
            "retained cleanup was dropped while the worker was still alive"
        );

        {
            let (lock, cv) = &*gate;
            let mut released = lock.lock().expect("gate lock");
            *released = true;
            cv.notify_all();
        }
        checked_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("worker did not finish after release");
        let deadline = Instant::now() + Duration::from_secs(3);
        while cleanup_path.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !cleanup_path.exists(),
            "retained cleanup was not removed after the worker exited"
        );
    }

    #[test]
    fn cancellation_handle_kills_sleeping_tree_and_refuses_late_launch() {
        let dir = tempdir().expect("tempdir");
        let started = dir.path().join("handle-started");
        let survived = dir.path().join("handle-survived");
        let launch_marker = dir.path().join("late-launch");
        let cancel = CancellationHandle::new();
        let worker_cancel = cancel.clone();
        let worker_started = started.clone();
        let worker_survived = survived.clone();
        let worker = thread::spawn(move || {
            let mut command = Command::new("sh");
            command
                .arg("-c")
                .arg("printf started > \"$1\"; (sleep 0.7; printf alive > \"$2\") & wait")
                .arg("sh")
                .arg(&worker_started)
                .arg(&worker_survived);
            capture_with_cancel(command, Duration::from_secs(30), Some(&worker_cancel))
        });
        assert!(
            wait_for_marker(&started, Duration::from_secs(3)),
            "sleeping fake CLI did not start"
        );
        let cancel_at = Instant::now();
        cancel.cancel();
        let error = worker
            .join()
            .expect("capture worker panicked")
            .expect_err("cancelled capture must fail");
        assert!(format!("{error:#}").contains("cancelled"), "{error:#}");
        assert!(
            cancel_at.elapsed() < Duration::from_secs(2),
            "cancellation took too long: {:?}",
            cancel_at.elapsed()
        );
        thread::sleep(Duration::from_millis(800));
        assert!(!survived.exists(), "cancelled process tree survived");

        let mut late = Command::new("sh");
        late.arg("-c")
            .arg("printf launched > \"$1\"")
            .arg("sh")
            .arg(&launch_marker);
        let error = capture_with_cancel(late, Duration::from_secs(5), Some(&cancel))
            .expect_err("cancelled handle must refuse a late launch");
        assert!(format!("{error:#}").contains("cancelled"), "{error:#}");
        assert!(
            !launch_marker.exists(),
            "cancelled handle launched a late child"
        );
    }

    #[test]
    fn late_cancellation_after_completion_does_not_signal_or_block() {
        let cancel = CancellationHandle::new();
        let mut command = Command::new("sh");
        command.arg("-c").arg("printf 'done\\n'");
        let output = capture_with_cancel(command, Duration::from_secs(5), Some(&cancel))
            .expect("capture should complete normally");
        assert_eq!(output, "done\n");
        assert!(
            !cancel.control.has_active_process(),
            "completed capture left its tree registered for cancellation"
        );
        assert_eq!(cancel.control.pending_launch_count(), 0);
        let started = Instant::now();
        cancel.cancel();
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "late cancellation after completion blocked: {:?}",
            started.elapsed()
        );
        let started = Instant::now();
        cancel.cancel();
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "repeated late cancellation blocked: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn cancellation_between_reap_and_unregister_never_signals_reaped_group() {
        let control = Arc::new(ProcessControl::default());
        let mut command = Command::new("sh");
        command.arg("-c").arg("exit 0");
        let mut active =
            ActiveChild::spawn(command, Some(Arc::clone(&control))).expect("spawn active child");
        let tree = active.tree().clone();
        let deadline = Instant::now() + Duration::from_secs(3);
        while active.poll_exit().expect("poll exit").is_none() {
            assert!(Instant::now() < deadline, "child did not exit");
            std::thread::sleep(Duration::from_millis(5));
        }
        // The worker has reaped the leader but has not dropped ActiveChild yet;
        // a queued cancellation handle races this exact window.
        let attempts = tree.signal_attempts();
        let started = Instant::now();
        control.cancel();
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "cancellation during reap/unregister window blocked: {:?}",
            started.elapsed()
        );
        assert_eq!(
            tree.signal_attempts(),
            attempts,
            "cancellation signalled a group whose leader was already reaped"
        );
        drop(active);
        assert!(!control.has_active_process());
        let attempts = tree.signal_attempts();
        control.cancel();
        tree.terminate();
        assert_eq!(
            tree.signal_attempts(),
            attempts,
            "post-drop queued handle signalled a reaped group"
        );
    }

    #[test]
    fn pending_launch_authority_serializes_cancel_with_spawn_cleanup() {
        let control = Arc::new(ProcessControl::default());
        let mut ticket = control.begin_launch().expect("launch ticket");
        assert_eq!(control.pending_launch_count(), 1);
        let mut command = Command::new("sh");
        command.arg("-c").arg("sleep 10");
        let child = host::ManagedChild::spawn(command).expect("spawn uncommitted child");
        let cancel_control = Arc::clone(&control);
        let (done_tx, done_rx) = mpsc::channel();
        let cancel_thread = thread::spawn(move || {
            cancel_control.cancel();
            let _ = done_tx.send(());
        });
        assert!(
            done_rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "cancel returned while a launch ticket was still unresolved"
        );
        assert!(
            !ticket.try_commit(child.tree()),
            "cancelled launch must not commit an active process tree"
        );
        let cleanup_started = Instant::now();
        drop(child);
        drop(ticket);
        assert!(
            cleanup_started.elapsed() < Duration::from_secs(2),
            "cancelled launch cleanup blocked: {:?}",
            cleanup_started.elapsed()
        );
        cancel_thread.join().expect("cancel thread panicked");
        assert!(done_rx.recv_timeout(Duration::from_secs(1)).is_ok());
        assert_eq!(control.pending_launch_count(), 0);
        assert!(!control.has_active_process());

        control.cancel();
        assert!(
            control.begin_launch().is_none(),
            "cancelled control issued another launch ticket"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn capture_timeout_kills_detached_setsid_descendant_holding_pipes() {
        let dir = tempdir().expect("tempdir");
        let marker = dir.path().join("detached-timeout-survived");
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(r#"(setsid sh -c 'sleep 0.5; printf alive > "$1"; sleep 2' sh "$1" &) & sleep 10"#)
            .arg("sh")
            .arg(&marker);
        let started = Instant::now();
        let error = capture(command, Duration::from_millis(250)).expect_err("must time out");
        assert!(format!("{error:#}").contains("timed out"), "{error:#}");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "detached descendant holding pipes wedged timeout cleanup: {elapsed:?}"
        );
        std::thread::sleep(Duration::from_millis(650));
        assert!(
            !marker.exists(),
            "setsid descendant survived timeout cleanup"
        );
    }

    #[test]
    fn pre_cancelled_proposal_handle_never_launches_provider() {
        let dir = tempdir().expect("tempdir");
        let cancel = CancellationHandle::new();
        cancel.cancel();
        let mut request = sample_request(dir.path().to_path_buf());
        request.model.source = Source::Pi;
        request.model.id = "fake/provider-model".to_string();
        let run = start_proposal_cancellable(request, &cancel).expect("start run");
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_done = false;
        while Instant::now() < deadline {
            match run.events.recv_timeout(Duration::from_millis(50)) {
                Ok(Event::Done) => {
                    saw_done = true;
                    break;
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(saw_done, "pre-cancelled proposal did not complete promptly");
    }

    #[cfg(unix)]
    #[test]
    fn generic_env_secrets_handles_invalid_unicode_env_entries() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let synthetic = generic_env_secrets_from(vec![
            (
                OsString::from("AERO_TEST_VALID_TOKEN"),
                OsString::from("valid-synthetic-secret"),
            ),
            (
                OsString::from_vec(vec![b'B', 0xff, b'D']),
                OsString::from_vec(vec![b'v', 0xfe, b'x']),
            ),
            (
                OsString::from("AERO_TEST_NONUTF8_VALUE_SECRET"),
                OsString::from_vec(vec![b's', 0xff, b'k', b'z']),
            ),
        ]);
        assert!(
            synthetic
                .iter()
                .any(|secret| secret == "valid-synthetic-secret")
        );
        assert!(
            synthetic.iter().any(|secret| secret.contains('\u{fffd}')),
            "lossy non-UTF-8 secret was not collected: {synthetic:?}"
        );

        const CHILD_MARKER: &str = "AERO_TEST_INVALID_UNICODE_ENV_CHILD";
        if std::env::var_os(CHILD_MARKER).is_some() {
            let secrets = generic_env_secrets();
            assert!(
                secrets.iter().any(|secret| secret == "valid-child-secret"),
                "valid child secret missing"
            );
            let mut request = sample_request(std::env::temp_dir());
            request.local.key_env = "AERO_TEST_INVALID_UNICODE_KEY".to_string();
            let request_secrets = collect_request_secrets(&request);
            assert!(
                request_secrets
                    .iter()
                    .any(|secret| secret.contains('\u{fffd}')),
                "collect_request_secrets did not read non-UTF-8 key env value"
            );
            return;
        }

        let mut command = Command::new(std::env::current_exe().expect("current test exe"));
        command
            .arg("generic_env_secrets_handles_invalid_unicode_env_entries")
            .arg("--nocapture")
            .env(CHILD_MARKER, "1")
            .env("AERO_TEST_VALID_SECRET_VAR", "valid-child-secret")
            .env(
                "AERO_TEST_INVALID_UNICODE_KEY",
                OsString::from_vec(vec![b'v', 0xff, b'x', b'y']),
            )
            .env(
                OsString::from_vec(vec![b'A', 0xff, b'B']),
                OsString::from_vec(vec![b'v', 0xfe, b'x']),
            );
        let status = command.status().expect("spawn isolated env test child");
        assert!(status.success(), "isolated invalid-env child failed");
    }

    fn drain_events(rx: &Receiver<Event>) -> Vec<Event> {
        rx.try_iter().collect()
    }

    #[test]
    fn event_queue_byte_cap_emits_one_overflow_diagnostic_and_done() {
        let (tx, rx) = mpsc::channel();
        let shared = Shared::new_with_limits(
            tx,
            Vec::new(),
            EventLimits {
                max_bytes: 10,
                max_events: 100,
                proposal: false,
            },
        );
        shared.emit(Event::Text("12345".to_string()));
        shared.emit(Event::Text("67890".to_string()));
        shared.emit(Event::Text("x".to_string()));
        shared.emit(Event::Status("ignored after overflow".to_string()));
        shared.emit(Event::Error("ignored error after overflow".to_string()));
        shared.finish();

        let events = drain_events(&rx);
        assert_eq!(events.len(), 4, "{events:?}");
        assert_eq!(events[0], Event::Text("12345".to_string()));
        assert_eq!(events[1], Event::Text("67890".to_string()));
        match &events[2] {
            Event::Error(message) => {
                assert!(message.contains("limit"), "{message}");
                assert!(message.contains("stopped"), "{message}");
            }
            other => panic!("expected overflow diagnostic, got {other:?}"),
        }
        assert_eq!(events[3], Event::Done);
        assert!(shared.error_emitted());
        assert!(shared.cancelled(), "overflow must cancel the active run");
    }

    #[test]
    fn event_queue_event_cap_handles_status_tool_error_and_empty_bursts() {
        let (tx, rx) = mpsc::channel();
        let shared = Shared::new_with_limits(
            tx,
            Vec::new(),
            EventLimits {
                max_bytes: 1024,
                max_events: 4,
                proposal: false,
            },
        );
        // Zero-byte and status/tool/error events all count as burst events.
        shared.emit(Event::Status(String::new()));
        shared.emit(Event::Tool("tool".to_string()));
        shared.emit(Event::Text(String::new()));
        shared.emit(Event::Status("four".to_string()));
        shared.emit(Event::Error("fifth does not fit".to_string()));
        shared.emit(Event::Tool("late".to_string()));
        shared.finish();

        let events = drain_events(&rx);
        assert_eq!(events.len(), 6, "{events:?}");
        assert_eq!(events[0], Event::Status(String::new()));
        assert_eq!(events[1], Event::Tool("tool".to_string()));
        assert_eq!(events[2], Event::Text(String::new()));
        assert_eq!(events[3], Event::Status("four".to_string()));
        assert!(matches!(&events[4], Event::Error(message) if message.contains("limit")));
        assert_eq!(events[5], Event::Done);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::Error(_)))
                .count(),
            1,
            "overflow must produce exactly one diagnostic: {events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::Done))
                .count(),
            1
        );
        assert_eq!(events.last(), Some(&Event::Done));
    }

    #[test]
    fn proposal_event_cap_preserves_the_512_kib_limit() {
        let (tx, rx) = mpsc::channel();
        let shared = Shared::new_with_limits(tx, Vec::new(), EventLimits::proposal());
        let full_chunk = "x".repeat(MAX_PROPOSAL_EVENT_BYTES);
        shared.emit(Event::Text(full_chunk));
        shared.emit(Event::Text("!".to_string()));
        shared.finish();
        let events = drain_events(&rx);
        assert_eq!(events.len(), 3, "{events:?}");
        assert!(matches!(&events[0], Event::Text(text) if text.len() == MAX_PROPOSAL_EVENT_BYTES));
        assert!(
            matches!(&events[1], Event::Error(message) if message.contains("512 KiB") && message.contains("proposal limit"))
        );
        assert_eq!(events[2], Event::Done);
    }

    #[test]
    fn event_overflow_during_stream_cancels_fake_child_without_deadlock() {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared::new_with_limits(
            tx,
            Vec::new(),
            EventLimits {
                max_bytes: 64,
                max_events: 16,
                proposal: false,
            },
        ));
        let ctx = RunContext {
            shared: Arc::clone(&shared),
        };
        let handle = thread::spawn(move || {
            let mut command = Command::new("sh");
            command
                .arg("-c")
                .arg("while :; do printf 'abcdefghij\\n'; done");
            ctx.stream(command, None, |_| {
                ctx.emit(Event::Text("abcdefghij".to_string()));
                Ok(())
            })
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut events = Vec::new();
        let mut saw_done = false;
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(event) => {
                    if event == Event::Done {
                        saw_done = true;
                        events.push(event);
                        break;
                    }
                    events.push(event);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(saw_done, "overflow did not terminate with Done: {events:?}");
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::Done))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::Error(_)))
                .count(),
            1
        );
        let result = handle.join().expect("stream thread panicked");
        assert!(result.is_err(), "overflowed stream should stop cancelled");
        assert!(shared.cancelled());
    }

    #[test]
    fn read_line_limited_rejects_an_oversized_line_without_unbounded_growth() {
        let data = b"123456789\nnext\n";
        let mut reader = BufReader::new(&data[..]);
        let mut buf = Vec::new();
        let err = read_line_limited(&mut reader, 4, &mut buf).unwrap_err();
        assert!(err.to_string().contains("line exceeded 4 bytes"), "{err}");
        assert!(buf.len() <= 4);
    }
    #[cfg(unix)]
    #[test]
    fn capture_timeout_is_bounded_when_detached_descendant_keeps_pipes_open() {
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg("setsid sh -c '(sleep 2 &); exit 0' & sleep 10");
        let started = Instant::now();
        let error = capture(command, Duration::from_millis(250))
            .expect_err("pipe-retaining leader must time out");
        let elapsed = started.elapsed();
        assert!(format!("{error:#}").contains("timed out"), "{error:#}");
        assert!(
            elapsed >= Duration::from_millis(150),
            "timeout fired too early: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "detached pipe holder delayed capture timeout: {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn capture_success_drains_output_without_waiting_for_detached_pipe_holder() {
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg("setsid sh -c '(sleep 2 &); exit 0' & printf 'done\\n'");
        let started = Instant::now();
        let output = capture(command, Duration::from_secs(5))
            .expect("normal leader exit should succeed despite detached pipe holder");
        let elapsed = started.elapsed();
        assert_eq!(output, "done\n");
        assert!(
            elapsed < Duration::from_secs(1),
            "capture waited for detached pipe holder: {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stream_completes_without_waiting_for_detached_pipe_holder() {
        let (ctx, _rx, _shared) = context_with_secrets(Vec::new());
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg("setsid sh -c '(sleep 2 &); exit 0' & printf 'started\\n'");
        let mut lines = Vec::new();
        let started = Instant::now();
        ctx.stream(command, None, |line| {
            lines.push(line.to_string());
            Ok(())
        })
        .expect("normal leader exit should complete stream");
        let elapsed = started.elapsed();
        assert_eq!(lines, vec!["started"]);
        assert!(
            elapsed < Duration::from_secs(1),
            "stream waited for detached pipe holder: {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stream_cancel_is_bounded_when_detached_descendant_keeps_pipes_open() {
        let (ctx, _rx, shared) = context_with_secrets(Vec::new());
        let worker_ctx = ctx.clone();
        let (line_tx, line_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let mut command = Command::new("sh");
            command
                .arg("-c")
                .arg("setsid sh -c '(sleep 2 &); exit 0' & printf 'started\\n'; sleep 10");
            worker_ctx.stream(command, None, move |line| {
                let _ = line_tx.send(line.to_string());
                Ok(())
            })
        });
        let first = line_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("child did not start");
        assert_eq!(first, "started");
        let started = Instant::now();
        shared.cancel();
        let result = handle.join().expect("stream thread panicked");
        let error = result.expect_err("cancelled stream must fail");
        assert!(format!("{error:#}").contains("cancelled"), "{error:#}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "cancel waited for detached pipe holder: {:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn stream_large_stdin_does_not_deadlock_on_detached_stdin_reader() {
        let (ctx, _rx, _shared) = context_with_secrets(Vec::new());
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg("setsid sh -c '(sleep 2 &); exit 0' & exit 0");
        let input = vec![b'x'; 1024 * 1024];
        let started = Instant::now();
        ctx.stream(command, Some(input), |_| Ok(()))
            .expect("leader exit should stop the blocked stdin writer");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "stdin writer stayed blocked on detached reader: {elapsed:?}"
        );
    }
}
