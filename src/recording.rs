//! Microphone capture for local dictation.
//!
//! On Linux (and other Unix systems) [`start`] launches an external PipeWire
//! recorder (`pw-record`), with lean fallbacks to `parec` and `arecord` when
//! PipeWire's tool is not installed. On macOS and Windows [`start`] captures
//! natively from the default input device through CoreAudio / WASAPI (via
//! `cpal`), converting the device's native sample rate, channel layout and
//! sample format to mono 16 kHz / 16-bit PCM with a band-limited resampler.
//!
//! Captured PCM is written into a private temporary workspace (0700 directory /
//! 0600 files on Unix; a per-user temporary directory on Windows, with cleanup
//! on every exit path). [`Recording::stop`] validates the capture and wraps it
//! in a canonical mono 16 kHz / 16-bit PCM WAV owned by [`Clip`], whose backing
//! temporary directory is removed automatically on drop.
//!
//! No microphone process or stream is opened until [`start`] is called. This
//! module never invokes a speech-to-text model.

use std::collections::VecDeque;
#[cfg(all(unix, not(target_os = "macos")))]
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(all(unix, not(target_os = "macos")))]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
#[cfg(all(unix, not(target_os = "macos")))]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
#[cfg(all(unix, not(target_os = "macos")))]
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(all(unix, not(target_os = "macos")))]
#[cfg(all(unix, not(target_os = "macos")))]
use std::sync::mpsc::{self, TryRecvError};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use tempfile::TempDir;

use crate::speech::{self, OwnedMarker};

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod native;
#[cfg(any(test, target_os = "macos", target_os = "windows"))]
mod pipeline;

/// Hard upper bound on a single dictation recording.
pub const MAX_SECONDS: u64 = 180;

/// Audio format handed to local speech-to-text engines.
const SAMPLE_RATE: u32 = 16_000;
const CHANNELS: u16 = 1;
const BITS_PER_SAMPLE: u16 = 16;
const BYTES_PER_SAMPLE: usize = 2;
const BYTES_PER_SECOND: usize = SAMPLE_RATE as usize * CHANNELS as usize * BYTES_PER_SAMPLE;

/// Number of most-recent samples used for the live input-level meter (100 ms).
const RECENT_SAMPLES: usize = SAMPLE_RATE as usize / 10;

/// A capture is treated as silent below either threshold (peak ≈ -46 dBFS).
const SILENCE_RMS: f64 = 0.002;
const SILENCE_PEAK: f64 = 164.0 / 32768.0;

/// Captured stderr is only diagnostic; never keep more than a short snippet.
#[cfg(all(unix, not(target_os = "macos")))]
const STDERR_SNIPPET_BYTES: u64 = 2048;

/// Extra wait beyond SIGKILL before giving up on reaping the recorder.
#[cfg(all(unix, not(target_os = "macos")))]
const KILL_GRACE: Duration = Duration::from_millis(500);

/// How long to wait for a recorder to exit after it closes stdout before
/// treating it as misbehaving and terminating its process group.
#[cfg(all(unix, not(target_os = "macos")))]
const EOF_EXIT_GRACE: Duration = Duration::from_millis(200);

/// Poll interval for pipe readers so cancellation and pipe closure are prompt.
#[cfg(all(unix, not(target_os = "macos")))]
const PIPE_POLL_MS: i32 = 20;

/// Bounded drain window for recorder stderr after capture stops.
#[cfg(all(unix, not(target_os = "macos")))]
const STDERR_DRAIN_GRACE: Duration = Duration::from_millis(100);

/// Extra cleanup grace after the configured stop timeout expires.
const SHUTDOWN_ESCALATION_GRACE: Duration = Duration::from_millis(750);

/// Bounded grace for helper threads (disk writer, pipe readers) to finish
/// before their join is handed to a background reaper thread.
const THREAD_FINISH_GRACE: Duration = Duration::from_millis(250);

/// Private recording workspace directory prefix and owner-marker contract.
const RECORDING_TEMP_PREFIX: &str = "aero-recording-";
const RECORDING_OWNER_FILE: &str = ".aero-recording-owner";
const RECORDING_OWNER_MAGIC: &str = "aero-recording-temp-v1";
const RECORDING_CONTENT_FILES: [&str; 3] = ["capture.pcm", "recorder.log", "recording.wav"];

/// Bounded helper-thread join outcome.
enum ThreadJoin {
    Finished { panicked: bool },
    TimedOut,
}

/// Try to join `handle` until `deadline`. If it does not finish in time, a
/// background reaper thread retains responsibility for joining it so the
/// caller (often the UI thread) is never blocked indefinitely.
fn join_thread_bounded(handle: JoinHandle<()>, deadline: Instant, reaper_name: &str) -> ThreadJoin {
    loop {
        if handle.is_finished() {
            let panicked = handle.join().is_err();
            return ThreadJoin::Finished { panicked };
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(2)));
    }
    retain_thread_reap(handle, reaper_name);
    ThreadJoin::TimedOut
}

static PENDING_THREAD_REAPS: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

fn lock_pending_reaps() -> MutexGuard<'static, Vec<JoinHandle<()>>> {
    PENDING_THREAD_REAPS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Hand a join handle to a small reaper thread (or the retained pending list
/// if spawning fails) instead of blocking the caller or dropping the handle.
fn retain_thread_reap(handle: JoinHandle<()>, reaper_name: &str) {
    let (tx, rx) = std::sync::mpsc::channel::<JoinHandle<()>>();
    let spawned = thread::Builder::new()
        .name(reaper_name.to_string())
        .spawn(move || {
            if let Ok(handle) = rx.recv() {
                let _ = handle.join();
            }
        });
    match spawned {
        Ok(_) => {
            if let Err(err) = tx.send(handle) {
                lock_pending_reaps().push(err.0);
            }
        }
        Err(_) => lock_pending_reaps().push(handle),
    }
}

enum WriterMsg {
    Data(Vec<u8>),
    Finish,
}

fn shared_error_snapshot(slot: &Mutex<Option<String>>) -> Option<String> {
    slot.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

fn set_shared_error(slot: &Mutex<Option<String>>, message: String) {
    let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = Some(message);
    }
}

/// Disk writer for private capture PCM. The capture owner only enqueues
/// bounded-by-duration PCM chunks so a stuck disk write can never block
/// capture cancellation or the audio callback drain. Finishing waits only a
/// bounded grace; a still-blocked writer is retained by a reaper thread.
struct RawFileWriter {
    tx: Option<Sender<WriterMsg>>,
    error: Arc<Mutex<Option<String>>>,
    handle: Option<JoinHandle<()>>,
}

impl RawFileWriter {
    fn spawn(mut raw_file: File) -> io::Result<Self> {
        let (tx, rx) = std::sync::mpsc::channel::<WriterMsg>();
        let error = Arc::new(Mutex::new(None));
        let thread_error = Arc::clone(&error);
        let handle = thread::Builder::new()
            .name("aero-capture-writer".into())
            .spawn(move || {
                let mut failed = false;
                for msg in rx {
                    match msg {
                        WriterMsg::Data(bytes) => {
                            if !failed && let Err(err) = raw_file.write_all(&bytes) {
                                set_shared_error(
                                    &thread_error,
                                    format!("failed to write private capture buffer: {err}"),
                                );
                                failed = true;
                            }
                        }
                        WriterMsg::Finish => break,
                    }
                }
                if !failed && let Err(err) = raw_file.flush() {
                    set_shared_error(
                        &thread_error,
                        format!("failed to flush private capture buffer: {err}"),
                    );
                }
            })?;
        Ok(Self {
            tx: Some(tx),
            error,
            handle: Some(handle),
        })
    }

    fn failed(&self) -> bool {
        self.error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
    }

    fn error(&self) -> Option<String> {
        shared_error_snapshot(&self.error)
    }

    fn write(&self, bytes: Vec<u8>) -> bool {
        if self.failed() {
            return false;
        }
        let Some(tx) = &self.tx else {
            return false;
        };
        if tx.send(WriterMsg::Data(bytes)).is_err() {
            set_shared_error(
                &self.error,
                "failed to write private capture buffer: capture writer stopped unexpectedly"
                    .into(),
            );
            return false;
        }
        true
    }

    fn finish(mut self, grace: Duration) -> Option<String> {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(WriterMsg::Finish);
        }
        if let Some(handle) = self.handle.take() {
            match join_thread_bounded(
                handle,
                Instant::now() + grace,
                "aero-capture-writer-reaper",
            ) {
                ThreadJoin::Finished { panicked: true } => set_shared_error(
                    &self.error,
                    "failed to flush private capture buffer: capture writer thread stopped unexpectedly"
                        .into(),
                ),
                ThreadJoin::Finished { panicked: false } => {}
                ThreadJoin::TimedOut => set_shared_error(
                    &self.error,
                    format!(
                        "failed to flush private capture buffer: capture writer did not finish within {} ms",
                        grace.as_millis()
                    ),
                ),
            }
        }
        shared_error_snapshot(&self.error)
    }
}

/// Start a microphone recording using the default configuration.
///
/// Candidate recorders are tried in this order: `pw-record` (PipeWire),
/// `parec` (PulseAudio / pipewire-pulse), `arecord` (ALSA). Only the first
/// recorder available on `PATH` is launched. Missing tools, connection or
/// device failures, and validation failures are returned as descriptive
/// errors. The caller must eventually call [`Recording::stop`],
/// [`Recording::cancel`], or drop the value; dropping cancels and cleans up.
pub fn start() -> Result<Recording> {
    start_with(CaptureConfig::default())
}

/// An owned, validated dictation clip backed by a private temporary WAV.
///
/// The WAV is mono, 16 kHz, 16-bit little-endian PCM with a canonical 44-byte
/// RIFF/WAVE header. It is removed automatically when the `Clip` is dropped,
/// so callers should keep it alive until transcription finishes and then let
/// it drop (or explicitly `drop(clip)`).
#[derive(Debug)]
pub struct Clip {
    // Field order matters: drop removes/releases the owner marker before
    // TempDir deletes the directory contents. The marker lock stays held for
    // the entire Clip lifetime (including any `Arc<Clip>` clones).
    _owner: OwnedMarker,
    _dir: TempDir,
    path: PathBuf,
}

impl Clip {
    /// Path to the private temporary WAV file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// A live microphone recording.
///
/// The recorder subprocess is stopped on `stop`, `cancel`, or drop. Every
/// wait for the worker and recorder is bounded by the configured timeout so
/// UI callers cannot hang indefinitely on a misbehaving recorder.
pub struct Recording {
    shared: Arc<Shared>,
    workspace: Option<Workspace>,
    control: Option<Sender<()>>,
    done_rx: Option<Receiver<WorkerReport>>,
    worker: Option<JoinHandle<()>>,
    #[cfg(all(unix, not(target_os = "macos")))]
    recorder_group: Option<Arc<ProcessGroup>>,
    min_duration: Duration,
    stop_timeout: Duration,
}

impl Recording {
    /// Current input level in `0.0..=1.0`, derived from the RMS and peak of
    /// the most recent 100 ms of samples. Silence is `0.0`.
    pub fn level(&self) -> f32 {
        let state = lock_state(&self.shared);
        if state.level.is_finite() {
            state.level.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// Wall-clock time since capture started, capped at the maximum duration.
    pub fn elapsed(&self) -> Duration {
        let state = lock_state(&self.shared);
        if state.finished {
            state.elapsed.min(self.shared.max_duration)
        } else {
            self.shared.started.elapsed().min(self.shared.max_duration)
        }
    }

    /// Whether capture has ended (automatic cap, recorder exit, or failure).
    ///
    /// A normal recording becomes finished automatically at [`MAX_SECONDS`].
    pub fn finished(&self) -> bool {
        let state = lock_state(&self.shared);
        state.finished || self.shared.started.elapsed() >= self.shared.max_duration
    }

    /// Stop the recorder, validate the captured audio, and return a clean WAV.
    ///
    /// Fails for recorder launch/runtime failures, zero audio, odd/truncated
    /// PCM, clips shorter than the minimum, silent clips, and unexpected
    /// container output. Any partial temporary files are deleted on failure.
    pub fn stop(mut self) -> Result<Clip> {
        let report = self.shutdown_and_wait().ok_or_else(|| {
            anyhow!(
                "audio capture did not stop within {} ms",
                self.stop_timeout.as_millis()
            )
        })?;
        {
            let workspace = self
                .workspace
                .as_ref()
                .ok_or_else(|| anyhow!("recording workspace was already closed"))?;
            validate_capture(&report, self.min_duration)?;
            write_wav(&workspace.raw_path, &workspace.wav_path, report.total_bytes)?;
            // Raw PCM and recorder diagnostics are no longer needed once the
            // final WAV exists; remove them before returning to the caller.
            let _ = fs::remove_file(&workspace.raw_path);
            let _ = fs::remove_file(&workspace.log_path);
        }
        let workspace = self
            .workspace
            .take()
            .ok_or_else(|| anyhow!("recording workspace was already closed"))?;
        let Workspace {
            owner,
            dir,
            wav_path,
            ..
        } = workspace;
        Ok(Clip {
            _owner: owner,
            _dir: dir,
            path: wav_path,
        })
    }

    /// Abort the recording and delete every temporary file.
    pub fn cancel(mut self) {
        let _ = self.shutdown_and_wait();
        // `self` drops here, removing the workspace directory and contents.
    }

    fn request_stop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(control) = self.control.take() {
            let _ = control.send(());
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        if let Some(group) = &self.recorder_group {
            group.kill();
        }
    }

    /// Stop the worker within the configured deadline. Never blocks the caller
    /// indefinitely: a worker that is still stuck (for example on an
    /// uninterruptible disk write or child reap) is handed to a reaper thread.
    fn join_worker_bounded(&mut self, deadline: Instant) {
        if let Some(worker) = self.worker.take() {
            let _ = join_thread_bounded(worker, deadline, "aero-capture-reaper");
        }
    }

    fn shutdown_and_wait(&mut self) -> Option<WorkerReport> {
        self.request_stop();
        let done_rx = self.done_rx.take()?;
        let mut deadline = Instant::now() + self.stop_timeout;
        let mut escalated = false;
        loop {
            let now = Instant::now();
            if now >= deadline {
                if !escalated {
                    escalated = true;
                    #[cfg(all(unix, not(target_os = "macos")))]
                    if let Some(group) = &self.recorder_group {
                        group.kill();
                    }
                    deadline = now + SHUTDOWN_ESCALATION_GRACE;
                    continue;
                }
                // The worker may still be stuck on an uninterruptible write or
                // child; retain reaping responsibility off the UI thread.
                self.join_worker_bounded(Instant::now());
                return None;
            }
            match done_rx.recv_timeout(deadline.saturating_duration_since(now)) {
                Ok(report) => {
                    self.join_worker_bounded(deadline);
                    return Some(report);
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    self.join_worker_bounded(deadline);
                    return None;
                }
            }
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.request_stop();
        let mut deadline = Instant::now() + self.stop_timeout;
        if let Some(done_rx) = self.done_rx.take() {
            let mut escalated = false;
            loop {
                let now = Instant::now();
                if now >= deadline {
                    if !escalated {
                        escalated = true;
                        #[cfg(all(unix, not(target_os = "macos")))]
                        if let Some(group) = &self.recorder_group {
                            group.kill();
                        }
                        deadline = now + SHUTDOWN_ESCALATION_GRACE;
                        continue;
                    }
                    break;
                }
                match done_rx.recv_timeout(deadline.saturating_duration_since(now)) {
                    Ok(_) | Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => continue,
                }
            }
        }
        self.join_worker_bounded(deadline);
        // Dropping `workspace` removes the private directory (and releases
        // its owner marker) on success, error, cancel, and drop.
    }
}

// ---------------------------------------------------------------------------
// Recorder discovery and spawning
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct CaptureConfig {
    /// `None` auto-detects an available recorder on PATH.
    recorder: Option<RecorderSpec>,
    max_duration: Duration,
    min_duration: Duration,
    stop_timeout: Duration,
    tick: Duration,
    /// How long an auto-detected recorder may take to either produce audio or
    /// exit before it is accepted as running. A recorder that exits before
    /// this deadline falls through to the next candidate.
    #[cfg_attr(
        any(target_os = "macos", target_os = "windows"),
        allow(dead_code, reason = "used by the Unix command-line recorder backend")
    )]
    startup_grace: Duration,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            recorder: None,
            max_duration: Duration::from_secs(MAX_SECONDS),
            min_duration: Duration::from_millis(250),
            stop_timeout: Duration::from_secs(2),
            tick: Duration::from_millis(20),
            startup_grace: Duration::from_millis(250),
        }
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(
    any(target_os = "macos", target_os = "windows"),
    allow(dead_code, reason = "used by the Unix command-line recorder backend")
)]
struct RecorderSpec {
    label: String,
    program: PathBuf,
    args: Vec<String>,
}

/// Recorder candidates in preference order. Each emits raw s16le mono 16 kHz
/// PCM on stdout; PipeWire's `--raw` plus file `-` selects raw stdout mode.
#[cfg(all(unix, not(target_os = "macos")))]
fn available_recorders() -> Vec<RecorderSpec> {
    let mut specs = Vec::new();

    if let Some(program) = find_program("pw-record") {
        specs.push(RecorderSpec {
            label: "PipeWire (pw-record)".into(),
            program,
            args: [
                "--rate=16000",
                "--channels=1",
                "--format=s16",
                "--channel-map=mono",
                "--raw",
                "--latency=20ms",
                "-",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        });
    }

    if let Some(program) = find_program("parec") {
        specs.push(RecorderSpec {
            label: "PulseAudio (parec)".into(),
            program,
            args: [
                "--rate=16000",
                "--channels=1",
                "--format=s16le",
                "--channel-map=mono",
                "--latency-msec=20",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        });
    }

    if let Some(program) = find_program("arecord") {
        specs.push(RecorderSpec {
            label: "ALSA (arecord)".into(),
            program,
            args: [
                "-q", "-t", "raw", "-f", "S16_LE", "-r", "16000", "-c", "1", "-",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        });
    }

    specs
}

#[cfg(all(unix, not(target_os = "macos")))]
fn find_program(name: &str) -> Option<PathBuf> {
    find_program_in(name, env::var_os("PATH").as_deref())
}

/// Resolve a recorder from an explicit `PATH` value.
///
/// Empty and relative `PATH` entries are ignored: an empty entry means the
/// current directory on Unix, and a relative entry can point at a workspace
/// file, which must never become the microphone recorder by accident.
#[cfg(all(unix, not(target_os = "macos")))]
fn find_program_in(name: &str, path_var: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    if name.contains('/') {
        let path = PathBuf::from(name);
        return is_executable(&path).then_some(path);
    }
    let path_var = path_var?;
    env::split_paths(&path_var)
        .filter(|dir| !dir.as_os_str().is_empty() && dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn start_with(config: CaptureConfig) -> Result<Recording> {
    native::start_with_native(config)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn start_with(config: CaptureConfig) -> Result<Recording> {
    if config.max_duration.is_zero() {
        bail!("maximum recording duration must be greater than zero");
    }
    if config.tick.is_zero() {
        bail!("capture polling interval must be greater than zero");
    }

    let specs = match config.recorder.clone() {
        Some(spec) => vec![spec],
        None => {
            let available = available_recorders();
            if available.is_empty() {
                bail!(
                    "no microphone recorder found on PATH: install PipeWire (pw-record), \
                     PulseAudio (parec), or ALSA (arecord)"
                );
            }
            available
        }
    };
    start_with_specs(specs, config)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn start_with_specs(specs: Vec<RecorderSpec>, config: CaptureConfig) -> Result<Recording> {
    let workspace = Workspace::create()?;
    let mut failures = Vec::new();
    let total = specs.len();

    for spec in specs {
        // Probe startups only when there are multiple candidates; this keeps
        // the single-explicit-recorder behavior (failures surface on stop)
        // while letting auto-detected candidates fall through on immediate
        // failure. With multiple candidates, all are probed so an all-failing
        // set reports every failure from start.
        let probe_startup = total > 1;
        match spawn_recorder(&spec, &workspace) {
            Ok((child, stdout, stderr, raw_file, log_file)) => {
                let group = child.group();
                let started = Instant::now();
                let shared = Arc::new(Shared {
                    state: Mutex::new(SharedState {
                        level: 0.0,
                        elapsed: Duration::ZERO,
                        finished: false,
                    }),
                    started,
                    stop: AtomicBool::new(false),
                    max_duration: config.max_duration,
                });
                let (control_tx, control_rx) = mpsc::channel::<()>();
                let (done_tx, done_rx) = mpsc::channel::<WorkerReport>();
                let worker_shared = Arc::clone(&shared);
                let worker_config = config.clone();
                let log_path = workspace.log_path.clone();
                let (init_tx, init_rx) = if probe_startup {
                    let (tx, rx) = mpsc::sync_channel::<Result<(), String>>(1);
                    (Some(tx), Some(rx))
                } else {
                    (None, None)
                };

                let worker = thread::Builder::new()
                    .name("aero-capture".into())
                    .spawn(move || {
                        let report = run_capture(
                            child,
                            stdout,
                            stderr,
                            raw_file,
                            log_file,
                            control_rx,
                            Arc::clone(&worker_shared),
                            worker_config,
                            &log_path,
                            init_tx,
                        );
                        {
                            let mut state = lock_state(&worker_shared);
                            state.finished = true;
                            state.elapsed = report.elapsed.min(worker_shared.max_duration);
                        }
                        let _ = done_tx.send(report);
                    })
                    .context("failed to start capture worker thread")?;

                if let Some(init_rx) = init_rx {
                    let wait = config
                        .startup_grace
                        .saturating_add(config.stop_timeout)
                        .max(Duration::from_millis(250));
                    match init_rx.recv_timeout(wait) {
                        Ok(Ok(())) => {}
                        Ok(Err(message)) => {
                            group.kill();
                            let wait = config.stop_timeout.max(SHUTDOWN_ESCALATION_GRACE);
                            let _ = done_rx.recv_timeout(wait);
                            let _ = worker.join();
                            failures.push(format!("{}: {message}", spec.label));
                            continue;
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            // The worker is still running; accept this candidate.
                            // Dropping init_rx makes any later startup report a no-op.
                        }
                        Err(RecvTimeoutError::Disconnected) => {
                            group.kill();
                            let _ = worker.join();
                            failures.push(format!(
                                "{}: recorder worker stopped before startup completed",
                                spec.label
                            ));
                            continue;
                        }
                    }
                }

                return Ok(Recording {
                    shared,
                    workspace: Some(workspace),
                    control: Some(control_tx),
                    done_rx: Some(done_rx),
                    worker: Some(worker),
                    recorder_group: Some(group),
                    min_duration: config.min_duration,
                    stop_timeout: config.stop_timeout,
                });
            }
            Err(err) => failures.push(format!("{}: {err:#}", spec.label)),
        }
    }

    bail!(
        "failed to launch an audio recorder: {}",
        failures.join("; ")
    )
}

struct Workspace {
    // Field order matters: the marker is released/removed before TempDir
    // removes the directory contents.
    owner: OwnedMarker,
    dir: TempDir,
    raw_path: PathBuf,
    log_path: PathBuf,
    wav_path: PathBuf,
}

impl Workspace {
    fn create() -> Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix(RECORDING_TEMP_PREFIX);
        // Request 0700 at directory creation (not just afterwards) so the
        // temporary workspace is never momentarily traversable under umask 022.
        #[cfg(unix)]
        builder.permissions(fs::Permissions::from_mode(0o700));
        let dir = builder
            .tempdir()
            .context("failed to create private recording directory")?;
        // Also require exact 0700 even under an unusual umask. On Windows the
        // directory lives under the per-user temp folder and is removed
        // (including read-only files) by `TempDir` on drop.
        #[cfg(unix)]
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))
            .context("failed to secure private recording directory")?;
        let marker_path = dir.path().join(RECORDING_OWNER_FILE);
        let owner = OwnedMarker::create(&marker_path, RECORDING_OWNER_MAGIC)
            .context("failed to mark private recording directory")?;
        let raw_path = dir.path().join("capture.pcm");
        let log_path = dir.path().join("recorder.log");
        let wav_path = dir.path().join("recording.wav");
        Ok(Self {
            owner,
            dir,
            raw_path,
            log_path,
            wav_path,
        })
    }
}

/// Reclaim only provably app-owned, abandoned recording workspaces.
///
/// Uses the same safeguards as speech temp cleanup: the directory has the
/// private recording prefix, is a real owned directory (not a symlink/alias)
/// with expected regular single-link owned content only, and holds a valid
/// 0600 owner marker whose magic matches and whose advisory lock is unlocked
/// (proving the owning process is gone) and old enough. Unmarked, too-new,
/// wrong-owner, hardlinked/aliased, symlinked, locked, or unexpected-content
/// entries are always left untouched.
pub(crate) fn cleanup_abandoned_recordings(
    root: &Path,
    min_age: Duration,
    now: SystemTime,
) -> io::Result<usize> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        if !name.starts_with(RECORDING_TEMP_PREFIX) || name.len() == RECORDING_TEMP_PREFIX.len() {
            continue;
        }
        let dir_path = entry.path();
        let Ok(dir_meta) = fs::symlink_metadata(&dir_path) else {
            continue;
        };
        if dir_meta.file_type().is_symlink()
            || !dir_meta.is_dir()
            || !speech::metadata_owned_by_current_user(&dir_meta)
            || !speech::directory_has_no_children_links(&dir_meta)
        {
            continue;
        }
        let marker_path = dir_path.join(RECORDING_OWNER_FILE);
        let Some((lock_file, marker_meta)) =
            speech::try_lock_owned_marker(&marker_path, RECORDING_OWNER_MAGIC)
        else {
            continue;
        };
        if !speech::has_single_link(&marker_meta)
            || !speech::has_private_file_mode(&marker_meta)
            || !speech::older_than(marker_meta.modified(), now, min_age)
        {
            drop(lock_file);
            continue;
        }
        let Ok(dir_entries) = fs::read_dir(&dir_path) else {
            drop(lock_file);
            continue;
        };
        let mut content_files = Vec::new();
        let mut valid = true;
        let mut saw_marker = false;
        for entry in dir_entries.flatten() {
            let Some(file_name) = entry.file_name().to_str().map(str::to_string) else {
                valid = false;
                break;
            };
            let is_marker = file_name == RECORDING_OWNER_FILE;
            if !is_marker && !RECORDING_CONTENT_FILES.contains(&file_name.as_str()) {
                valid = false;
                break;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                valid = false;
                break;
            };
            if meta.file_type().is_symlink()
                || !meta.is_file()
                || !speech::metadata_owned_by_current_user(&meta)
                || !speech::has_single_link(&meta)
            {
                valid = false;
                break;
            }
            if is_marker {
                if !speech::same_opened_file(&marker_meta, &meta) {
                    valid = false;
                    break;
                }
                saw_marker = true;
            } else {
                content_files.push(path);
            }
        }
        if !valid || !saw_marker {
            drop(lock_file);
            continue;
        }
        let mut removed_all = true;
        for path in content_files {
            if fs::remove_file(&path).is_err() {
                removed_all = false;
                break;
            }
        }
        if !removed_all {
            drop(lock_file);
            continue;
        }
        // Release the advisory lock before unlinking the marker (required on
        // Windows, harmless on Unix), then remove the now-empty directory.
        drop(lock_file);
        let _ = fs::remove_file(&marker_path);
        if fs::remove_dir(&dir_path).is_ok() || fs::symlink_metadata(&dir_path).is_err() {
            removed += 1;
        }
    }
    Ok(removed)
}

fn open_private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let file = options.open(path)?;
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

/// Minimal Unix libc bindings used for process-group containment and bounded
/// pipe polling. Calling these directly avoids adding a crate dependency.
#[cfg(all(unix, not(target_os = "macos")))]
mod unix_sys {
    use std::io;
    use std::os::raw::{c_int, c_short, c_ulong};

    const POLLIN: c_short = 0x0001;
    const POLLERR: c_short = 0x0008;
    const POLLHUP: c_short = 0x0010;
    const POLLNVAL: c_short = 0x0020;
    const SIGKILL: c_int = 9;
    const P_PID: u32 = 1;
    const WNOHANG: c_int = 1;
    const WEXITED: c_int = 4;
    const WNOWAIT: c_int = 0x0100_0000;

    #[repr(C)]
    struct PollFd {
        fd: c_int,
        events: c_short,
        revents: c_short,
    }

    /// Linux `siginfo_t` is 128 bytes; only si_pid is inspected after a
    /// non-reaping `waitid(..., WNOWAIT)` observation.
    #[repr(C, align(8))]
    struct SigInfo {
        si_signo: c_int,
        si_errno: c_int,
        si_code: c_int,
        _pad0: c_int,
        si_pid: c_int,
        si_uid: u32,
        si_status: c_int,
        _pad1: c_int,
        _rest: [u8; 96],
    }

    #[allow(clashing_extern_declarations)]
    unsafe extern "C" {
        fn kill(pid: c_int, sig: c_int) -> c_int;
        fn getpgrp() -> c_int;
        fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
        fn waitid(idtype: u32, id: u32, infop: *mut SigInfo, options: c_int) -> c_int;
    }

    /// Observe whether `pid` exited without reaping it (`WNOWAIT`), so the
    /// process group can still be signalled safely before the pid/pgid is
    /// released for reuse.
    pub fn observe_exited_without_reaping(pid: u32) -> io::Result<bool> {
        let mut info = SigInfo {
            si_signo: 0,
            si_errno: 0,
            si_code: 0,
            _pad0: 0,
            si_pid: 0,
            si_uid: 0,
            si_status: 0,
            _pad1: 0,
            _rest: [0; 96],
        };
        loop {
            let rc = unsafe {
                waitid(
                    P_PID,
                    pid,
                    &mut info as *mut SigInfo,
                    WEXITED | WNOHANG | WNOWAIT,
                )
            };
            if rc == 0 {
                return Ok(info.si_pid != 0);
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }

    /// Wait up to `timeout_ms` for `fd` to become readable or closed.
    pub fn poll_readable(fd: c_int, timeout_ms: i32) -> io::Result<bool> {
        let mut pfd = PollFd {
            fd,
            events: POLLIN,
            revents: 0,
        };
        let rc = unsafe { poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        if rc == 0 {
            return Ok(false);
        }
        Ok(pfd.revents & (POLLIN | POLLHUP | POLLERR | POLLNVAL) != 0)
    }

    /// Kill every process in the recorder's own process group, refusing to
    /// signal pid 1, our own group, or non-positive ids.
    pub fn kill_process_group(pgid: i32) {
        if pgid <= 1 {
            return;
        }
        let own_pgid = unsafe { getpgrp() };
        if pgid == own_pgid {
            return;
        }
        unsafe {
            kill(-pgid, SIGKILL);
        }
    }

    #[cfg(test)]
    pub fn process_exists(pid: i32) -> bool {
        if pid <= 0 {
            return false;
        }
        let rc = unsafe { kill(pid, 0) };
        if rc == 0 {
            true
        } else {
            // ESRCH (3) means the process does not exist; EPERM means it does.
            io::Error::last_os_error().raw_os_error() != Some(3)
        }
    }
}

/// Process-group id shared by the worker and the external `Recording` handle.
/// The mutex serializes signalling with reaping so a finished recorder's pid
/// can never be signalled after it has been reaped and potentially reused.
#[cfg(all(unix, not(target_os = "macos")))]
struct ProcessGroup {
    pgid: Mutex<Option<i32>>,
}

#[cfg(all(unix, not(target_os = "macos")))]
impl ProcessGroup {
    fn new(child_id: u32) -> Self {
        let pgid = i32::try_from(child_id).ok().filter(|&pgid| pgid > 1);
        Self {
            pgid: Mutex::new(pgid),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<i32>> {
        self.pgid
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Signal the guarded process group without waiting on any other gate.
    fn kill(&self) {
        let guard = self.lock();
        if let Some(pgid) = *guard {
            unix_sys::kill_process_group(pgid);
        }
    }

    /// Take and signal the group's pgid while holding the signal gate, then
    /// clear it so no later signal can target a reused process group. The
    /// caller must still hold the direct child unreaped while this runs.
    fn take_and_kill(&self) {
        let mut guard = self.lock();
        if let Some(pgid) = guard.take() {
            unix_sys::kill_process_group(pgid);
        }
    }

    fn clear(&self) {
        *self.lock() = None;
    }
}

/// Owns the recorder child and its process group and guarantees the whole
/// group is killed and the direct child reaped if the worker panics or exits.
/// All waiting is bounded and never performed while holding the process-group
/// signal gate; a child that cannot be reaped in time is handed to a reaper.
#[cfg(all(unix, not(target_os = "macos")))]
struct RecorderChild {
    child: Option<Child>,
    group: Arc<ProcessGroup>,
    reaped: Option<ExitStatus>,
}

#[cfg(all(unix, not(target_os = "macos")))]
impl RecorderChild {
    fn new(child: Child, group: Arc<ProcessGroup>) -> Self {
        Self {
            child: Some(child),
            group,
            reaped: None,
        }
    }

    fn group(&self) -> Arc<ProcessGroup> {
        Arc::clone(&self.group)
    }

    /// Nonblocking exit observation + group signal + reap.
    ///
    /// The child is first observed exited with `waitid(..., WNOWAIT)` so it
    /// remains an unreaped zombie holding its pid/pgid while the helper group
    /// is signalled. Only after the signal gate is cleared do we reap the
    /// direct child, so no signal can ever target a reused pgid.
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(status) = self.reaped {
            return Ok(Some(status));
        }
        let Some(child) = self.child.as_mut() else {
            return Ok(None);
        };
        let pid = child.id();
        match unix_sys::observe_exited_without_reaping(pid) {
            Ok(true) => {
                self.group.take_and_kill();
                let status = child.try_wait()?;
                if let Some(status) = status {
                    self.reaped = Some(status);
                }
                Ok(status)
            }
            Ok(false) => Ok(None),
            Err(err) => {
                // If the non-reaping observation is unavailable, still never
                // reap first and signal afterwards: reap nonblocking and clear
                // the gate without any post-reap signal.
                if let Ok(Some(status)) = child.try_wait() {
                    self.group.clear();
                    self.reaped = Some(status);
                    Ok(Some(status))
                } else {
                    Err(err)
                }
            }
        }
    }

    fn wait_bounded(&mut self, timeout: Duration) -> io::Result<Option<ExitStatus>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(Some(status));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn terminate_and_reap(&mut self) -> Option<ExitStatus> {
        if let Some(status) = self.reaped {
            return Some(status);
        }
        if self.child.is_none() {
            return self.reaped;
        }
        self.group.kill();
        let deadline = Instant::now() + KILL_GRACE;
        loop {
            match self.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) => {}
                Err(_) => break,
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        // Final SIGKILL to the group, then one last nonblocking reap attempt.
        // Never wait on the child while holding the process-group mutex.
        self.group.kill();
        if let Ok(Some(status)) = self.try_wait() {
            return Some(status);
        }
        // The child is unkillable/stuck. Release the signal gate before handing
        // the child to a dedicated reaper so the UI can never block here and no
        // later signal can target the group after it is eventually reaped.
        self.group.clear();
        if let Some(child) = self.child.take() {
            retain_child_reap(child);
        }
        self.reaped
    }
}

/// Retain responsibility for reaping a child that could not be reaped within
/// the bounded stop window. If spawning the reaper fails, keep the Child in a
/// process-wide pending list instead of dropping it unreaped.
#[cfg(all(unix, not(target_os = "macos")))]
fn retain_child_reap(child: Child) {
    let (tx, rx) = std::sync::mpsc::channel::<Child>();
    let spawned = thread::Builder::new()
        .name("aero-recorder-reaper".into())
        .spawn(move || {
            if let Ok(mut child) = rx.recv() {
                let _ = child.wait();
            }
        });
    match spawned {
        Ok(_) => {
            if let Err(err) = tx.send(child) {
                PENDING_CHILD_REAPS
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(err.0);
            }
        }
        Err(_) => {
            PENDING_CHILD_REAPS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(child);
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
static PENDING_CHILD_REAPS: Mutex<Vec<Child>> = Mutex::new(Vec::new());

#[cfg(all(unix, not(target_os = "macos")))]
impl Drop for RecorderChild {
    fn drop(&mut self) {
        let _ = self.terminate_and_reap();
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn spawn_recorder(
    spec: &RecorderSpec,
    workspace: &Workspace,
) -> Result<(RecorderChild, ChildStdout, ChildStderr, File, File)> {
    let raw_file = open_private_file(&workspace.raw_path)
        .with_context(|| format!("failed to prepare private capture file for {}", spec.label))?;
    let log_file = open_private_file(&workspace.log_path)
        .with_context(|| format!("failed to prepare private recorder log for {}", spec.label))?;

    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);

    let mut child = command.spawn().with_context(|| {
        format!(
            "failed to start {} recorder `{}`",
            spec.label,
            spec.program.display()
        )
    })?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let group = Arc::new(ProcessGroup::new(child.id()));
    let mut recorder = RecorderChild::new(child, group);

    let stdout = match stdout {
        Some(stdout) => stdout,
        None => {
            recorder.terminate_and_reap();
            bail!("{} recorder did not expose a stdout pipe", spec.label);
        }
    };
    let stderr = match stderr {
        Some(stderr) => stderr,
        None => {
            recorder.terminate_and_reap();
            bail!("{} recorder did not expose a stderr pipe", spec.label);
        }
    };

    Ok((recorder, stdout, stderr, raw_file, log_file))
}

// ---------------------------------------------------------------------------
// Capture worker
// ---------------------------------------------------------------------------

struct Shared {
    state: Mutex<SharedState>,
    started: Instant,
    stop: AtomicBool,
    max_duration: Duration,
}

struct SharedState {
    level: f32,
    elapsed: Duration,
    finished: bool,
}

fn lock_state(shared: &Shared) -> MutexGuard<'_, SharedState> {
    shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(all(unix, not(target_os = "macos")))]
enum AudioMsg {
    Data(Vec<u8>),
    Eof,
    Error(String),
}

#[cfg_attr(
    any(target_os = "macos", target_os = "windows"),
    allow(
        dead_code,
        reason = "RecorderExited and UnexpectedAudio are produced by the Unix backend"
    )
)]
enum StopReason {
    UserStopped,
    CapReached,
    RecorderExited { success: bool, code: Option<i32> },
    UnexpectedAudio(String),
    RecorderError(String),
}

struct WorkerReport {
    reason: StopReason,
    elapsed: Duration,
    total_bytes: u64,
    total_samples: u64,
    sum_squares: f64,
    peak_abs: u32,
    odd_trailing_byte: bool,
    io_error: Option<String>,
    stderr: String,
}

fn bytes_for_duration(duration: Duration) -> usize {
    let bytes = (duration.as_secs_f64() * BYTES_PER_SECOND as f64).floor();
    if !bytes.is_finite() || bytes <= 0.0 {
        return 0;
    }
    // Always keep the byte cap a whole number of 16-bit samples.
    (bytes as usize) & !(BYTES_PER_SAMPLE - 1)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn spawn_reader(
    mut stdout: ChildStdout,
    tx: Sender<AudioMsg>,
    cancel: Arc<AtomicBool>,
    shared: Arc<Shared>,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("aero-capture-reader".into())
        .spawn(move || {
            let fd = stdout.as_raw_fd();
            let mut buffer = [0u8; 4096];
            loop {
                if cancel.load(Ordering::SeqCst) || shared.stop.load(Ordering::SeqCst) {
                    break;
                }
                match unix_sys::poll_readable(fd, PIPE_POLL_MS) {
                    Ok(false) => continue,
                    Ok(true) => match stdout.read(&mut buffer) {
                        Ok(0) => {
                            let _ = tx.send(AudioMsg::Eof);
                            break;
                        }
                        Ok(n) => {
                            if tx.send(AudioMsg::Data(buffer[..n].to_vec())).is_err() {
                                break;
                            }
                        }
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(err) => {
                            let _ = tx.send(AudioMsg::Error(format!(
                                "failed to read recorder output: {err}"
                            )));
                            break;
                        }
                    },
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => {
                        let _ = tx.send(AudioMsg::Error(format!(
                            "failed to read recorder output: {err}"
                        )));
                        break;
                    }
                }
            }
        })
}

/// Drain recorder stderr continuously but persist at most a short snippet so a
/// noisy recorder cannot fill the disk.
#[cfg(all(unix, not(target_os = "macos")))]
fn spawn_stderr_collector(
    mut stderr: ChildStderr,
    mut log_file: File,
    cancel: Arc<AtomicBool>,
    shared: Arc<Shared>,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("aero-capture-stderr".into())
        .spawn(move || {
            let fd = stderr.as_raw_fd();
            let mut buffer = [0u8; 4096];
            let mut written = 0u64;
            let mut cancel_deadline: Option<Instant> = None;
            loop {
                let cancelled = cancel.load(Ordering::SeqCst) || shared.stop.load(Ordering::SeqCst);
                if cancelled && cancel_deadline.is_none() {
                    cancel_deadline = Some(Instant::now() + STDERR_DRAIN_GRACE);
                }
                if let Some(deadline) = cancel_deadline
                    && Instant::now() >= deadline
                {
                    break;
                }
                let timeout = if cancel_deadline.is_some() {
                    5
                } else {
                    PIPE_POLL_MS
                };
                match unix_sys::poll_readable(fd, timeout) {
                    Ok(false) => {
                        if cancel_deadline.is_some() {
                            break;
                        }
                    }
                    Ok(true) => match stderr.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(n) => {
                            if written < STDERR_SNIPPET_BYTES {
                                let take = ((STDERR_SNIPPET_BYTES - written) as usize).min(n);
                                if log_file.write_all(&buffer[..take]).is_err() {
                                    break;
                                }
                                written += take as u64;
                            }
                        }
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    },
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = log_file.flush();
        })
}

#[cfg(all(unix, not(target_os = "macos")))]
#[allow(clippy::too_many_arguments)]
fn run_capture(
    mut child: RecorderChild,
    stdout: ChildStdout,
    stderr: ChildStderr,
    raw_file: File,
    log_file: File,
    control_rx: Receiver<()>,
    shared: Arc<Shared>,
    config: CaptureConfig,
    log_path: &Path,
    mut init_tx: Option<SyncSender<Result<(), String>>>,
) -> WorkerReport {
    let started = shared.started;
    let max_duration = shared.max_duration;
    let max_bytes = bytes_for_duration(max_duration);
    let startup_deadline = started.checked_add(config.startup_grace).unwrap_or(started);
    let pipe_cancel = Arc::new(AtomicBool::new(false));

    let writer = match RawFileWriter::spawn(raw_file) {
        Ok(writer) => writer,
        Err(err) => {
            let message = format!("failed to prepare private capture buffer: {err}");
            if let Some(tx) = init_tx.take() {
                let _ = tx.send(Err(message.clone()));
            }
            child.terminate_and_reap();
            return WorkerReport {
                reason: StopReason::RecorderError(message),
                elapsed: started.elapsed().min(max_duration),
                total_bytes: 0,
                total_samples: 0,
                sum_squares: 0.0,
                peak_abs: 0,
                odd_trailing_byte: false,
                io_error: None,
                stderr: String::new(),
            };
        }
    };

    let (audio_tx, audio_rx) = mpsc::channel::<AudioMsg>();
    let mut reader = match spawn_reader(
        stdout,
        audio_tx,
        Arc::clone(&pipe_cancel),
        Arc::clone(&shared),
    ) {
        Ok(handle) => Some(handle),
        Err(err) => {
            let message = format!("failed to start audio reader thread: {err}");
            if let Some(tx) = init_tx.take() {
                let _ = tx.send(Err(message.clone()));
            }
            child.terminate_and_reap();
            let _ = writer.finish(THREAD_FINISH_GRACE);
            return WorkerReport {
                reason: StopReason::RecorderError(message),
                elapsed: started.elapsed().min(max_duration),
                total_bytes: 0,
                total_samples: 0,
                sum_squares: 0.0,
                peak_abs: 0,
                odd_trailing_byte: false,
                io_error: None,
                stderr: String::new(),
            };
        }
    };
    let mut stderr_collector = match spawn_stderr_collector(
        stderr,
        log_file,
        Arc::clone(&pipe_cancel),
        Arc::clone(&shared),
    ) {
        Ok(handle) => Some(handle),
        Err(err) => {
            let message = format!("failed to start recorder stderr collector: {err}");
            if let Some(tx) = init_tx.take() {
                let _ = tx.send(Err(message.clone()));
            }
            pipe_cancel.store(true, Ordering::SeqCst);
            drop(audio_rx);
            if let Some(handle) = reader.take() {
                let _ = join_thread_bounded(
                    handle,
                    Instant::now() + THREAD_FINISH_GRACE,
                    "aero-capture-reader-reaper",
                );
            }
            child.terminate_and_reap();
            let _ = writer.finish(THREAD_FINISH_GRACE);
            return WorkerReport {
                reason: StopReason::RecorderError(message),
                elapsed: started.elapsed().min(max_duration),
                total_bytes: 0,
                total_samples: 0,
                sum_squares: 0.0,
                peak_abs: 0,
                odd_trailing_byte: false,
                io_error: None,
                stderr: String::new(),
            };
        }
    };

    let mut total_bytes: u64 = 0;
    let mut total_samples: u64 = 0;
    let mut sum_squares: f64 = 0.0;
    let mut peak_abs: u32 = 0;
    let mut pending_byte: Option<u8> = None;
    let mut recent: VecDeque<i16> = VecDeque::with_capacity(RECENT_SAMPLES);
    let mut probe: Vec<u8> = Vec::with_capacity(12);
    let mut probe_done = false;
    let mut io_error: Option<String> = None;

    let reason = 'capture: loop {
        if writer.failed() {
            io_error = writer.error();
            break StopReason::RecorderError("failed to write private capture buffer".into());
        }
        if shared.stop.load(Ordering::SeqCst) {
            if let Some(tx) = init_tx.take() {
                let _ = tx.send(Ok(()));
            }
            break StopReason::UserStopped;
        }
        match control_rx.try_recv() {
            Ok(()) | Err(TryRecvError::Disconnected) => {
                if let Some(tx) = init_tx.take() {
                    let _ = tx.send(Ok(()));
                }
                break StopReason::UserStopped;
            }
            Err(TryRecvError::Empty) => {}
        }

        let remaining = max_duration.saturating_sub(started.elapsed());
        if remaining.is_zero() || total_bytes >= max_bytes as u64 {
            if let Some(tx) = init_tx.take() {
                let _ = tx.send(Ok(()));
            }
            break StopReason::CapReached;
        }

        let wait = remaining.min(config.tick);
        match audio_rx.recv_timeout(wait) {
            Ok(AudioMsg::Data(chunk)) => {
                if let Some(tx) = init_tx.take() {
                    let _ = tx.send(Ok(()));
                }
                if !probe_done {
                    let need = 12usize.saturating_sub(probe.len());
                    let take = need.min(chunk.len());
                    probe.extend_from_slice(&chunk[..take]);
                    if probe.len() == 12 {
                        probe_done = true;
                        if looks_like_wav_container(&probe) {
                            break StopReason::UnexpectedAudio(
                                "audio recorder produced an unexpected WAV/RIFF container \
                                 instead of raw PCM audio"
                                    .into(),
                            );
                        }
                    }
                }

                let remaining_bytes = max_bytes.saturating_sub(total_bytes as usize);
                let (data, hit_cap) = if chunk.len() > remaining_bytes {
                    (&chunk[..remaining_bytes], true)
                } else {
                    (&chunk[..], false)
                };

                if !data.is_empty() {
                    if !writer.write(data.to_vec()) {
                        io_error = writer
                            .error()
                            .or_else(|| Some("failed to write private capture buffer".into()));
                        break StopReason::RecorderError(
                            "failed to write private capture buffer".into(),
                        );
                    }
                    total_bytes += data.len() as u64;

                    for &byte in data {
                        match pending_byte.take() {
                            None => pending_byte = Some(byte),
                            Some(low) => {
                                let sample = i16::from_le_bytes([low, byte]);
                                total_samples += 1;
                                let value = sample as f64;
                                sum_squares += value * value;
                                peak_abs = peak_abs.max((sample as i32).unsigned_abs());
                                if recent.len() == RECENT_SAMPLES {
                                    recent.pop_front();
                                }
                                recent.push_back(sample);
                            }
                        }
                    }

                    let level = compute_level(&recent);
                    let mut state = lock_state(&shared);
                    state.level = level;
                    state.elapsed = started.elapsed().min(max_duration);
                }

                if hit_cap {
                    break StopReason::CapReached;
                }
            }
            Ok(AudioMsg::Eof) => {
                if shared.stop.load(Ordering::SeqCst) {
                    break StopReason::UserStopped;
                }
                let reason = match child.wait_bounded(EOF_EXIT_GRACE) {
                    Ok(Some(status)) => {
                        if shared.stop.load(Ordering::SeqCst) {
                            break StopReason::UserStopped;
                        }
                        StopReason::RecorderExited {
                            success: status.success(),
                            code: status.code(),
                        }
                    }
                    Ok(None) => {
                        if shared.stop.load(Ordering::SeqCst) {
                            break StopReason::UserStopped;
                        }
                        child.terminate_and_reap();
                        StopReason::RecorderError(
                            "audio recorder closed its output but did not exit".into(),
                        )
                    }
                    Err(err) => StopReason::RecorderError(format!(
                        "failed to wait for audio recorder: {err}"
                    )),
                };
                break reason;
            }
            Ok(AudioMsg::Error(message)) => {
                if shared.stop.load(Ordering::SeqCst)
                    || matches!(
                        control_rx.try_recv(),
                        Ok(()) | Err(TryRecvError::Disconnected)
                    )
                {
                    break StopReason::UserStopped;
                }
                break StopReason::RecorderError(message);
            }
            Err(RecvTimeoutError::Timeout) => {
                if init_tx.is_some()
                    && Instant::now() >= startup_deadline
                    && let Some(tx) = init_tx.take()
                {
                    let _ = tx.send(Ok(()));
                }
                // Reap an exited direct recorder even if a helper inherited its
                // stdout, killing any remaining group members so the pipe closes.
                let _ = child.try_wait();
                continue 'capture;
            }
            Err(RecvTimeoutError::Disconnected) => {
                if shared.stop.load(Ordering::SeqCst)
                    || matches!(
                        control_rx.try_recv(),
                        Ok(()) | Err(TryRecvError::Disconnected)
                    )
                {
                    break StopReason::UserStopped;
                }
                break StopReason::RecorderError(
                    "audio reader stopped unexpectedly before reporting end of stream".into(),
                );
            }
        }
    };

    // Stop the pipe readers and reap the recorder group. Every outcome except
    // the already-reaped `RecorderExited` case may leave the recorder running.
    pipe_cancel.store(true, Ordering::SeqCst);
    if !matches!(reason, StopReason::RecorderExited { .. }) {
        child.terminate_and_reap();
    }
    // Drop the receiving end so a reader blocked on sending can exit too.
    drop(audio_rx);
    if let Some(handle) = reader.take() {
        let _ = join_thread_bounded(
            handle,
            Instant::now() + THREAD_FINISH_GRACE,
            "aero-capture-reader-reaper",
        );
    }
    if let Some(handle) = stderr_collector.take() {
        let _ = join_thread_bounded(
            handle,
            Instant::now() + THREAD_FINISH_GRACE,
            "aero-capture-stderr-reaper",
        );
    }
    if let Some(err) = writer.finish(THREAD_FINISH_GRACE)
        && io_error.is_none()
    {
        io_error = Some(err);
    }

    if let Some(tx) = init_tx.take() {
        let stderr = stderr_suffix(&read_stderr(log_path));
        let message = match &reason {
            StopReason::RecorderExited { success: true, .. } => {
                format!("audio recorder exited immediately before producing audio{stderr}")
            }
            StopReason::RecorderExited {
                code: Some(code), ..
            } => format!("audio recorder failed with exit code {code}{stderr}"),
            StopReason::RecorderExited { code: None, .. } => {
                format!("audio recorder was terminated by a signal{stderr}")
            }
            StopReason::RecorderError(message) => {
                format!("audio recorder failed: {message}{stderr}")
            }
            StopReason::UserStopped | StopReason::CapReached | StopReason::UnexpectedAudio(_) => {
                format!("audio recorder exited before producing audio{stderr}")
            }
        };
        let _ = tx.send(Err(message));
    }

    WorkerReport {
        reason,
        elapsed: started.elapsed().min(max_duration),
        total_bytes,
        total_samples,
        sum_squares,
        peak_abs,
        odd_trailing_byte: pending_byte.is_some(),
        io_error,
        stderr: read_stderr(log_path),
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn read_stderr(path: &Path) -> String {
    let mut bytes = Vec::new();
    if let Ok(file) = File::open(path) {
        let _ = file.take(STDERR_SNIPPET_BYTES).read_to_end(&mut bytes);
    }
    let text = String::from_utf8_lossy(&bytes);
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(all(unix, not(target_os = "macos")))]
fn looks_like_wav_container(probe: &[u8]) -> bool {
    probe.len() >= 12 && &probe[..4] == b"RIFF" && &probe[8..12] == b"WAVE"
}

fn compute_level(recent: &VecDeque<i16>) -> f32 {
    if recent.is_empty() {
        return 0.0;
    }
    let mut sum_squares = 0.0f64;
    let mut peak = 0.0f64;
    for &sample in recent {
        let value = sample as f64 / 32768.0;
        sum_squares += value * value;
        peak = peak.max(value.abs());
    }
    let rms = (sum_squares / recent.len() as f64).sqrt();
    // Blend RMS (perceptual loudness) with peak (fast transient response).
    let level = 0.7 * rms + 0.3 * peak;
    if level.is_finite() {
        (level as f32).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

// ---------------------------------------------------------------------------
// Validation and WAV writing
// ---------------------------------------------------------------------------

fn validate_capture(report: &WorkerReport, min_duration: Duration) -> Result<()> {
    if let Some(error) = &report.io_error {
        bail!("audio capture failed: {error}");
    }

    match &report.reason {
        StopReason::RecorderError(message) => {
            let stderr = stderr_suffix(&report.stderr);
            bail!("audio capture failed: {message}{stderr}");
        }
        StopReason::UnexpectedAudio(message) => bail!("{message}"),
        StopReason::RecorderExited { success, code } => {
            let stderr = stderr_suffix(&report.stderr);
            if *success {
                bail!("audio recorder exited unexpectedly before recording was stopped{stderr}");
            }
            match code {
                Some(code) => bail!("audio recorder failed with exit code {code}{stderr}"),
                None => bail!("audio recorder was terminated by a signal{stderr}"),
            }
        }
        StopReason::UserStopped | StopReason::CapReached => {}
    }

    if report.total_bytes == 0 || report.total_samples == 0 {
        let stderr = stderr_suffix(&report.stderr);
        bail!(
            "no audio was captured: the microphone produced zero samples \
             (check that an input device is available, not muted, and that \
             microphone permission is granted){stderr}"
        );
    }

    if report.odd_trailing_byte || !report.total_bytes.is_multiple_of(BYTES_PER_SAMPLE as u64) {
        bail!(
            "truncated audio capture: recorder produced {} bytes, which is not a whole \
             number of 16-bit PCM samples",
            report.total_bytes
        );
    }

    if report.total_bytes != report.total_samples.saturating_mul(BYTES_PER_SAMPLE as u64) {
        bail!(
            "truncated or inconsistent audio capture: {} bytes did not yield matching samples",
            report.total_bytes
        );
    }

    let audio_duration = Duration::from_secs_f64(report.total_samples as f64 / SAMPLE_RATE as f64);
    if audio_duration < min_duration {
        bail!(
            "recording is too short ({:.2}s of audio); record at least {:.2}s",
            audio_duration.as_secs_f64(),
            min_duration.as_secs_f64()
        );
    }

    let rms = (report.sum_squares / report.total_samples as f64).sqrt() / 32768.0;
    let peak = report.peak_abs as f64 / 32768.0;
    if rms < SILENCE_RMS || peak < SILENCE_PEAK {
        bail!(
            "recording appears silent (RMS {:.1} dBFS, peak {:.1} dBFS); \
             check microphone input level, mute state, and system microphone permissions",
            decibels(rms),
            decibels(peak)
        );
    }

    Ok(())
}

fn decibels(normalized: f64) -> f64 {
    if normalized <= 0.0 {
        -120.0
    } else {
        20.0 * normalized.log10()
    }
}

fn stderr_suffix(stderr: &str) -> String {
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        String::new()
    } else {
        let snippet: String = trimmed.chars().take(400).collect();
        format!(": {snippet}")
    }
}

fn build_wav_header(data_len: u32) -> [u8; 44] {
    let byte_rate = SAMPLE_RATE * CHANNELS as u32 * (BITS_PER_SAMPLE as u32 / 8);
    let block_align = CHANNELS * (BITS_PER_SAMPLE / 8);
    let mut header = [0u8; 44];

    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&(36u32.wrapping_add(data_len)).to_le_bytes());
    header[8..12].copy_from_slice(b"WAVE");
    header[12..16].copy_from_slice(b"fmt ");
    header[16..20].copy_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    header[20..22].copy_from_slice(&1u16.to_le_bytes()); // format = PCM
    header[22..24].copy_from_slice(&CHANNELS.to_le_bytes());
    header[24..28].copy_from_slice(&SAMPLE_RATE.to_le_bytes());
    header[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    header[32..34].copy_from_slice(&block_align.to_le_bytes());
    header[34..36].copy_from_slice(&BITS_PER_SAMPLE.to_le_bytes());
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&data_len.to_le_bytes());

    header
}

fn write_wav(raw_path: &Path, wav_path: &Path, data_bytes: u64) -> Result<()> {
    let data_len =
        u32::try_from(data_bytes).context("captured audio is too large for a WAV file")?;
    if data_len % BYTES_PER_SAMPLE as u32 != 0 {
        bail!("truncated audio: odd PCM byte count ({data_len})");
    }
    let riff_len = 36u64
        .checked_add(data_bytes)
        .context("captured audio size overflow")?;
    u32::try_from(riff_len).context("captured audio is too large for a WAV file")?;

    let header = build_wav_header(data_len);
    let mut wav_options = OpenOptions::new();
    wav_options.write(true).create_new(true);
    #[cfg(unix)]
    wav_options.mode(0o600);
    let mut wav = wav_options
        .open(wav_path)
        .with_context(|| format!("failed to create {}", wav_path.display()))?;
    #[cfg(unix)]
    wav.set_permissions(fs::Permissions::from_mode(0o600))
        .context("failed to secure WAV file permissions")?;
    wav.write_all(&header)
        .context("failed to write WAV header")?;

    let raw = File::open(raw_path)
        .with_context(|| format!("failed to open capture buffer {}", raw_path.display()))?;
    let mut limited = raw.take(data_bytes);
    let copied = io::copy(&mut limited, &mut wav).context("failed to write WAV payload")?;
    if copied != data_bytes {
        bail!(
            "truncated audio capture: expected {data_bytes} PCM bytes but only {copied} were available"
        );
    }
    wav.flush().context("failed to flush WAV file")?;
    wav.sync_all().context("failed to sync WAV file")?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests (isolated fake recorder; no real microphone or user session touched)
// ---------------------------------------------------------------------------

#[cfg(all(test, unix, not(target_os = "macos")))]
mod tests {
    use super::*;

    const FAKE_RECORDER_SCRIPT: &str = r#"
import os, sys, time
mode = sys.argv[1]
fixture = sys.argv[2] if len(sys.argv) > 2 else ""
out = sys.stdout.buffer
def emit(data):
    out.write(data)
    out.flush()
if mode == "stream":
    with open(fixture, "rb") as f:
        emit(f.read())
    time.sleep(30)
elif mode == "endless":
    with open(fixture, "rb") as f:
        chunk = f.read()
    while True:
        emit(chunk)
elif mode == "stall":
    time.sleep(30)
elif mode == "close_sleep":
    with open(fixture, "w") as f:
        f.write(str(os.getpid()))
    out.close()
    try:
        os.close(1)
    except OSError:
        pass
    time.sleep(30)
elif mode == "tree_stdout":
    child = os.fork()
    if child == 0:
        grand = os.fork()
        if grand == 0:
            with open(fixture + ".grandchild", "w") as f:
                f.write(str(os.getpid()))
            time.sleep(30)
            os._exit(0)
        with open(fixture + ".child", "w") as f:
            f.write(str(os.getpid()))
        time.sleep(30)
        os._exit(0)
    with open(fixture, "w") as f:
        f.write(str(os.getpid()))
    out.close()
    try:
        os.close(1)
    except OSError:
        pass
    time.sleep(30)
elif mode == "orphan_tree":
    child = os.fork()
    if child == 0:
        grand = os.fork()
        if grand == 0:
            with open(fixture + ".grandchild", "w") as f:
                f.write(str(os.getpid()))
            time.sleep(30)
            os._exit(0)
        with open(fixture + ".child", "w") as f:
            f.write(str(os.getpid()))
        time.sleep(30)
        os._exit(0)
    with open(fixture, "w") as f:
        f.write(str(os.getpid()))
    sys.exit(0)
elif mode == "stderr_flood":
    sys.stderr.buffer.write(b"fake recorder flood: ")
    sys.stderr.buffer.write(b"x" * (1024 * 1024))
    sys.stderr.buffer.flush()
    with open(fixture, "rb") as f:
        emit(f.read())
    time.sleep(30)
elif mode == "exit_ok":
    with open(fixture, "rb") as f:
        emit(f.read())
elif mode == "exit_fail":
    sys.stderr.write("fake recorder: no microphone device found\n")
    sys.stderr.flush()
    sys.exit(3)
elif mode == "odd":
    with open(fixture, "rb") as f:
        emit(f.read() + b"\x01")
    time.sleep(30)
elif mode == "zeros":
    with open(fixture, "rb") as f:
        emit(f.read())
    time.sleep(30)
elif mode == "wav":
    with open(fixture, "rb") as f:
        emit(f.read())
    time.sleep(30)
else:
    sys.stderr.write("unknown mode\n")
    sys.stderr.flush()
    sys.exit(2)
"#;

    struct FakeRecorder {
        dir: TempDir,
        script: PathBuf,
    }

    impl FakeRecorder {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("fixture tempdir");
            let script = dir.path().join("fake_recorder.py");
            fs::write(&script, FAKE_RECORDER_SCRIPT).expect("write fake recorder script");
            Self { dir, script }
        }

        fn fixture(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.dir.path().join(name);
            fs::write(&path, bytes).expect("write fixture");
            path
        }

        fn spec(&self, mode: &str, fixture: Option<&Path>) -> RecorderSpec {
            let python = find_program("python3")
                .or_else(|| find_program("python"))
                .expect("recording tests require python3 on PATH");
            let mut args = vec![
                "-u".to_string(),
                self.script.display().to_string(),
                mode.to_string(),
            ];
            if let Some(fixture) = fixture {
                args.push(fixture.display().to_string());
            }
            RecorderSpec {
                label: "fake recorder".into(),
                program: python,
                args,
            }
        }
    }

    fn test_config(spec: RecorderSpec) -> CaptureConfig {
        CaptureConfig {
            recorder: Some(spec),
            max_duration: Duration::from_secs(2),
            min_duration: Duration::from_millis(250),
            stop_timeout: Duration::from_secs(2),
            tick: Duration::from_millis(10),
            startup_grace: Duration::from_millis(200),
        }
    }

    fn sine_pcm(seconds: f64, frequency: f64, amplitude: f64) -> Vec<u8> {
        let samples = (SAMPLE_RATE as f64 * seconds).round().max(1.0) as usize;
        let mut bytes = Vec::with_capacity(samples * BYTES_PER_SAMPLE);
        for index in 0..samples {
            let t = index as f64 / SAMPLE_RATE as f64;
            let value = (t * frequency * std::f64::consts::TAU).sin() * amplitude;
            let sample = (value * i16::MAX as f64).round() as i16;
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        bytes
    }

    /// Synthetic speech-like fixture: voiced fundamental with harmonics and a
    /// syllable-rate envelope, all generated in-memory with no voice assets.
    fn voice_like_pcm(seconds: f64) -> Vec<u8> {
        let samples = (SAMPLE_RATE as f64 * seconds).round().max(1.0) as usize;
        let mut bytes = Vec::with_capacity(samples * BYTES_PER_SAMPLE);
        for index in 0..samples {
            let t = index as f64 / SAMPLE_RATE as f64;
            let fundamental = std::f64::consts::TAU * 140.0 * t;
            let voiced = 0.60 * fundamental.sin()
                + 0.25 * (2.0 * fundamental).sin()
                + 0.15 * (3.0 * fundamental).sin()
                + 0.08 * (5.0 * fundamental).sin();
            let syllable = 0.55 + 0.45 * (std::f64::consts::TAU * 3.2 * t).sin();
            let sample = (voiced * syllable * 0.32 * i16::MAX as f64).round() as i16;
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        bytes
    }

    fn wav_container(pcm: &[u8]) -> Vec<u8> {
        let mut bytes = build_wav_header(pcm.len() as u32).to_vec();
        bytes.extend_from_slice(pcm);
        bytes
    }

    fn validate_wav_header(bytes: &[u8], expected_data_len: u32) {
        assert!(bytes.len() >= 44, "WAV shorter than header");
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(
            u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            36 + expected_data_len
        );
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(bytes[16..20].try_into().unwrap()), 16);
        assert_eq!(u16::from_le_bytes(bytes[20..22].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(bytes[22..24].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(bytes[24..28].try_into().unwrap()), 16000);
        assert_eq!(u32::from_le_bytes(bytes[28..32].try_into().unwrap()), 32000);
        assert_eq!(u16::from_le_bytes(bytes[32..34].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(bytes[34..36].try_into().unwrap()), 16);
        assert_eq!(&bytes[36..40], b"data");
        assert_eq!(
            u32::from_le_bytes(bytes[40..44].try_into().unwrap()),
            expected_data_len
        );
        assert_eq!(bytes.len(), 44 + expected_data_len as usize);
    }

    fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if condition() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn raw_len(recording: &Recording) -> u64 {
        recording
            .workspace
            .as_ref()
            .and_then(|workspace| fs::metadata(&workspace.raw_path).ok())
            .map(|meta| meta.len())
            .unwrap_or(0)
    }

    fn wait_for_raw_bytes(recording: &Recording, expected: u64) {
        assert!(
            wait_until(Duration::from_secs(3), || raw_len(recording) >= expected),
            "fake recorder streamed {} of {expected} fixture bytes",
            raw_len(recording)
        );
    }

    fn workspace_dir(recording: &Recording) -> PathBuf {
        recording
            .workspace
            .as_ref()
            .expect("workspace present")
            .dir
            .path()
            .to_path_buf()
    }

    fn workspace_raw_path(recording: &Recording) -> PathBuf {
        recording
            .workspace
            .as_ref()
            .expect("workspace present")
            .raw_path
            .clone()
    }

    fn workspace_log_path(recording: &Recording) -> PathBuf {
        recording
            .workspace
            .as_ref()
            .expect("workspace present")
            .log_path
            .clone()
    }

    fn mode_bits(path: &Path) -> u32 {
        fs::symlink_metadata(path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777
    }

    #[test]
    fn level_is_bounded_and_zero_for_silence() {
        let empty = VecDeque::new();
        assert_eq!(compute_level(&empty), 0.0);

        let zeros = VecDeque::from(vec![0i16; RECENT_SAMPLES]);
        assert_eq!(compute_level(&zeros), 0.0);

        let full_scale = VecDeque::from([i16::MIN, i16::MAX].repeat(RECENT_SAMPLES / 2));
        let level = compute_level(&full_scale);
        assert!(level.is_finite());
        assert!((0.0..=1.0).contains(&level));
        assert!(level > 0.9);
    }

    #[test]
    fn find_program_ignores_empty_and_relative_path_entries() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bin = tmp.path().join("bin");
        fs::create_dir(&bin).expect("create bin");
        let recorder = bin.join("aero-fake-recorder");
        fs::write(&recorder, b"#!/bin/sh\nexit 0\n").expect("write fake recorder");
        fs::set_permissions(&recorder, fs::Permissions::from_mode(0o755)).expect("chmod");

        // Relative and empty PATH entries must never resolve to cwd-relative
        // workspace files, even if an executable with the same name exists.
        let path_with_relative = format!(".::relative-bin:{}", bin.display());
        let resolved = find_program_in(
            "aero-fake-recorder",
            Some(std::ffi::OsStr::new(&path_with_relative)),
        )
        .expect("absolute entry should resolve");
        assert_eq!(resolved, recorder);

        let only_relative = find_program_in(
            "aero-fake-recorder",
            Some(std::ffi::OsStr::new(".:relative-bin:")),
        );
        assert_eq!(only_relative, None);

        let empty = find_program_in("aero-fake-recorder", Some(std::ffi::OsStr::new("")));
        assert_eq!(empty, None);
    }

    #[test]
    fn immediate_recorder_failure_falls_back_to_next_candidate() {
        let fake = FakeRecorder::new();
        let pcm = sine_pcm(0.6, 440.0, 0.4);
        let fixture = fake.fixture("fallback.pcm", &pcm);
        let specs = vec![
            fake.spec("exit_fail", None),
            fake.spec("stream", Some(&fixture)),
        ];
        let mut config = test_config(fake.spec("stream", Some(&fixture)));
        config.recorder = None;
        let recording = start_with_specs(specs, config).expect("fallback recorder starts");
        let dir = workspace_dir(&recording);
        wait_for_raw_bytes(&recording, pcm.len() as u64);

        let clip = recording.stop().expect("fallback recording stops");
        let bytes = fs::read(clip.path()).expect("read wav");
        validate_wav_header(&bytes, pcm.len() as u32);
        assert_eq!(&bytes[44..], &pcm[..]);
        drop(clip);
        assert!(!dir.exists());
    }

    #[test]
    fn captures_sine_fixture_to_valid_wav_and_cleans_up() {
        let fake = FakeRecorder::new();
        let pcm = sine_pcm(0.6, 440.0, 0.4);
        let fixture = fake.fixture("sine.pcm", &pcm);
        let recording = start_with(test_config(fake.spec("stream", Some(&fixture)))).unwrap();

        let dir = workspace_dir(&recording);
        let raw_path = workspace_raw_path(&recording);
        let log_path = workspace_log_path(&recording);
        assert_eq!(mode_bits(&dir), 0o700);
        assert_eq!(mode_bits(&raw_path), 0o600);
        assert_eq!(mode_bits(&log_path), 0o600);
        assert!(!recording.finished());

        wait_for_raw_bytes(&recording, pcm.len() as u64);
        let level = recording.level();
        assert!(level.is_finite() && (0.0..=1.0).contains(&level));
        assert!(level > 0.05, "expected audible level for sine, got {level}");
        assert!(recording.elapsed() > Duration::ZERO);
        assert!(!recording.finished());

        let clip = recording.stop().unwrap();
        let wav_path = clip.path().to_path_buf();
        assert_eq!(
            wav_path.extension().and_then(|ext| ext.to_str()),
            Some("wav")
        );
        assert!(wav_path.is_file());
        let parent = wav_path.parent().unwrap().to_path_buf();
        assert_eq!(parent, dir);
        assert_eq!(mode_bits(&parent), 0o700);
        assert_eq!(mode_bits(&wav_path), 0o600);
        assert!(!raw_path.exists());
        assert!(!log_path.exists());

        let mut entries: Vec<String> = fs::read_dir(&parent)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert_eq!(
            entries,
            vec![
                RECORDING_OWNER_FILE.to_string(),
                "recording.wav".to_string()
            ],
            "only the owner marker and final WAV should remain"
        );
        assert_eq!(mode_bits(&parent.join(RECORDING_OWNER_FILE)), 0o600);

        let bytes = fs::read(&wav_path).unwrap();
        validate_wav_header(&bytes, pcm.len() as u32);
        assert_eq!(&bytes[44..], &pcm[..]);

        drop(clip);
        assert!(!wav_path.exists());
        assert!(!parent.exists());
    }

    #[test]
    fn captures_generated_voice_like_fixture() {
        let fake = FakeRecorder::new();
        let pcm = voice_like_pcm(0.7);
        let fixture = fake.fixture("voice.pcm", &pcm);
        let recording = start_with(test_config(fake.spec("stream", Some(&fixture)))).unwrap();
        wait_for_raw_bytes(&recording, pcm.len() as u64);

        let level = recording.level();
        assert!((0.0..=1.0).contains(&level));
        assert!(level > 0.03, "expected voice-like level, got {level}");

        let clip = recording.stop().unwrap();
        let parent = clip.path().parent().unwrap().to_path_buf();
        let bytes = fs::read(clip.path()).unwrap();
        validate_wav_header(&bytes, pcm.len() as u32);
        assert_eq!(&bytes[44..], &pcm[..]);
        drop(clip);
        assert!(!parent.exists());
    }

    #[test]
    fn missing_recorder_reports_launch_failure() {
        let spec = RecorderSpec {
            label: "missing recorder".into(),
            program: PathBuf::from("/nonexistent/aero-missing-recorder"),
            args: Vec::new(),
        };
        let err = start_with(test_config(spec))
            .err()
            .expect("missing recorder should fail");
        let message = format!("{err:#}");
        assert!(
            message.contains("failed to launch an audio recorder"),
            "{message}"
        );
        assert!(message.contains("aero-missing-recorder"), "{message}");
    }

    #[test]
    fn zero_audio_is_rejected_and_cleaned_up() {
        let fake = FakeRecorder::new();
        let recording = start_with(test_config(fake.spec("stall", None))).unwrap();
        let dir = workspace_dir(&recording);
        thread::sleep(Duration::from_millis(80));

        let before_stop = Instant::now();
        let err = recording.stop().unwrap_err();
        assert!(
            before_stop.elapsed() < Duration::from_secs(1),
            "stop hung for {:?}",
            before_stop.elapsed()
        );
        let message = format!("{err:#}");
        assert!(message.contains("no audio was captured"), "{message}");
        assert!(!dir.exists());
    }

    #[test]
    fn too_short_audio_is_rejected_and_cleaned_up() {
        let fake = FakeRecorder::new();
        let pcm = sine_pcm(0.1, 440.0, 0.4);
        let fixture = fake.fixture("short.pcm", &pcm);
        let recording = start_with(test_config(fake.spec("stream", Some(&fixture)))).unwrap();
        let dir = workspace_dir(&recording);
        wait_for_raw_bytes(&recording, pcm.len() as u64);

        let err = recording.stop().unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("too short"), "{message}");
        assert!(!dir.exists());
    }

    #[test]
    fn silent_audio_is_rejected_and_level_is_zero() {
        let fake = FakeRecorder::new();
        let pcm = vec![0u8; SAMPLE_RATE as usize * BYTES_PER_SAMPLE / 2]; // 0.5 s silence
        let fixture = fake.fixture("silence.pcm", &pcm);
        let recording = start_with(test_config(fake.spec("zeros", Some(&fixture)))).unwrap();
        let dir = workspace_dir(&recording);
        wait_for_raw_bytes(&recording, pcm.len() as u64);
        assert_eq!(recording.level(), 0.0);

        let err = recording.stop().unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("silent"), "{message}");
        assert!(!dir.exists());
    }

    #[test]
    fn odd_truncated_pcm_is_rejected_and_cleaned_up() {
        let fake = FakeRecorder::new();
        let pcm = sine_pcm(0.5, 330.0, 0.4);
        let fixture = fake.fixture("sine.pcm", &pcm);
        let recording = start_with(test_config(fake.spec("odd", Some(&fixture)))).unwrap();
        let dir = workspace_dir(&recording);
        wait_for_raw_bytes(&recording, pcm.len() as u64 + 1);

        let err = recording.stop().unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("truncated audio capture"), "{message}");
        assert!(!dir.exists());
    }

    #[test]
    fn unexpected_wav_container_output_is_rejected() {
        let fake = FakeRecorder::new();
        let pcm = sine_pcm(0.5, 330.0, 0.4);
        let container = wav_container(&pcm);
        let fixture = fake.fixture("unexpected.wav", &container);
        let recording = start_with(test_config(fake.spec("wav", Some(&fixture)))).unwrap();
        let dir = workspace_dir(&recording);

        assert!(
            wait_until(Duration::from_secs(3), || recording.finished()),
            "worker should reject WAV container promptly"
        );
        let err = recording.stop().unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("unexpected WAV/RIFF container"),
            "{message}"
        );
        assert!(!dir.exists());
    }

    #[test]
    fn recorder_failure_includes_status_and_stderr() {
        let fake = FakeRecorder::new();
        let recording = start_with(test_config(fake.spec("exit_fail", None))).unwrap();
        let dir = workspace_dir(&recording);
        assert!(wait_until(Duration::from_secs(3), || recording.finished()));

        let err = recording.stop().unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("exit code 3"), "{message}");
        assert!(message.contains("no microphone device found"), "{message}");
        assert!(!dir.exists());
    }

    #[test]
    fn recorder_early_exit_is_rejected() {
        let fake = FakeRecorder::new();
        let pcm = sine_pcm(0.5, 330.0, 0.4);
        let fixture = fake.fixture("sine.pcm", &pcm);
        let recording = start_with(test_config(fake.spec("exit_ok", Some(&fixture)))).unwrap();
        let dir = workspace_dir(&recording);
        assert!(wait_until(Duration::from_secs(3), || recording.finished()));

        let err = recording.stop().unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("exited unexpectedly"), "{message}");
        assert!(!dir.exists());
    }

    #[test]
    fn automatic_cap_stops_continuous_recorder() {
        let fake = FakeRecorder::new();
        let pcm = sine_pcm(0.1, 440.0, 0.35);
        let fixture = fake.fixture("tone.pcm", &pcm);
        let mut config = test_config(fake.spec("endless", Some(&fixture)));
        config.max_duration = Duration::from_millis(350);
        config.min_duration = Duration::from_millis(250);
        let expected_bytes = bytes_for_duration(config.max_duration) as u32;
        assert_eq!(expected_bytes, 11200);

        let recording = start_with(config).unwrap();
        assert!(
            wait_until(Duration::from_secs(3), || recording.finished()),
            "recording did not stop automatically at cap"
        );
        assert!(recording.elapsed() <= Duration::from_millis(350));

        let clip = recording.stop().unwrap();
        let parent = clip.path().parent().unwrap().to_path_buf();
        let bytes = fs::read(clip.path()).unwrap();
        validate_wav_header(&bytes, expected_bytes);
        drop(clip);
        assert!(!parent.exists());
    }

    #[test]
    fn automatic_cap_stops_stalled_recorder_without_audio() {
        let fake = FakeRecorder::new();
        let mut config = test_config(fake.spec("stall", None));
        config.max_duration = Duration::from_millis(250);
        config.min_duration = Duration::from_millis(200);
        let recording = start_with(config).unwrap();
        let dir = workspace_dir(&recording);
        assert!(!recording.finished());

        let started = Instant::now();
        assert!(
            wait_until(Duration::from_secs(2), || recording.finished()),
            "stalled recording did not hit automatic cap"
        );
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_millis(150) && waited < Duration::from_millis(1500),
            "unexpected automatic cap timing: {waited:?}"
        );

        let before_stop = Instant::now();
        let err = recording.stop().unwrap_err();
        assert!(before_stop.elapsed() < Duration::from_secs(1));
        let message = format!("{err:#}");
        assert!(message.contains("no audio was captured"), "{message}");
        assert!(!dir.exists());
    }

    #[test]
    fn cancel_stops_bounded_and_removes_temp_files() {
        let fake = FakeRecorder::new();
        let pcm = sine_pcm(0.5, 330.0, 0.4);
        let fixture = fake.fixture("sine.pcm", &pcm);
        let recording = start_with(test_config(fake.spec("stream", Some(&fixture)))).unwrap();
        wait_for_raw_bytes(&recording, pcm.len() as u64);
        let dir = workspace_dir(&recording);
        assert!(dir.exists());

        let before_cancel = Instant::now();
        recording.cancel();
        assert!(
            before_cancel.elapsed() < Duration::from_secs(1),
            "cancel took {:?}",
            before_cancel.elapsed()
        );
        assert!(!dir.exists());
    }

    #[test]
    fn dropping_recording_removes_temp_files() {
        let fake = FakeRecorder::new();
        let pcm = sine_pcm(0.5, 330.0, 0.4);
        let fixture = fake.fixture("sine.pcm", &pcm);
        let recording = start_with(test_config(fake.spec("stream", Some(&fixture)))).unwrap();
        wait_for_raw_bytes(&recording, pcm.len() as u64);
        let dir = workspace_dir(&recording);
        assert!(dir.exists());

        let before_drop = Instant::now();
        drop(recording);
        assert!(
            before_drop.elapsed() < Duration::from_secs(1),
            "drop took {:?}",
            before_drop.elapsed()
        );
        assert!(!dir.exists());

        let stalled = start_with(test_config(fake.spec("stall", None))).unwrap();
        let stalled_dir = workspace_dir(&stalled);
        drop(stalled);
        assert!(!stalled_dir.exists());
    }

    fn suffixed_path(base: &Path, suffix: &str) -> PathBuf {
        let mut name = base.as_os_str().to_os_string();
        name.push(suffix);
        PathBuf::from(name)
    }

    fn wait_for_pid(path: &Path) -> u32 {
        let mut found = None;
        assert!(
            wait_until(Duration::from_secs(3), || {
                if let Ok(text) = fs::read_to_string(path)
                    && let Ok(pid) = text.trim().parse::<u32>()
                    && pid > 0
                {
                    found = Some(pid);
                    return true;
                }
                false
            }),
            "pid file {} was not written",
            path.display()
        );
        found.expect("pid was recorded")
    }

    fn wait_for_tree(pidfile: &Path) -> Vec<u32> {
        [
            pidfile.to_path_buf(),
            suffixed_path(pidfile, ".child"),
            suffixed_path(pidfile, ".grandchild"),
        ]
        .iter()
        .map(|path| wait_for_pid(path))
        .collect()
    }

    fn process_running(pid: u32) -> bool {
        if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some((_, rest)) = stat.rsplit_once(')')
            && let Some(state) = rest.split_whitespace().next()
        {
            return !matches!(state, "Z" | "X" | "x");
        }
        unix_sys::process_exists(pid as i32)
    }

    fn assert_tree_dead(pids: &[u32]) {
        assert!(
            wait_until(Duration::from_secs(2), || {
                pids.iter().all(|&pid| !process_running(pid))
            }),
            "process tree survived: {:?}",
            pids.iter()
                .map(|&pid| (pid, process_running(pid)))
                .collect::<Vec<_>>()
        );
    }

    fn start_process_tree(
        fake: &FakeRecorder,
        name: &str,
        mut config: CaptureConfig,
    ) -> (Recording, PathBuf, Vec<u32>) {
        let pidfile = fake.fixture(&format!("{name}.pid"), b"");
        config.recorder = Some(fake.spec("tree_stdout", Some(&pidfile)));
        let recording = start_with(config).expect("tree recorder starts");
        let dir = workspace_dir(&recording);
        let pids = wait_for_tree(&pidfile);
        assert!(pids.iter().all(|&pid| process_running(pid)));
        (recording, dir, pids)
    }

    #[test]
    fn recorder_that_closes_stdout_and_sleeps_is_terminated_promptly() {
        let fake = FakeRecorder::new();
        let pidfile = fake.fixture("close.pid", b"");
        let recording = start_with(test_config(fake.spec("close_sleep", Some(&pidfile)))).unwrap();
        let dir = workspace_dir(&recording);
        let pid = wait_for_pid(&pidfile);

        let started = Instant::now();
        assert!(
            wait_until(Duration::from_secs(2), || recording.finished()),
            "recorder that closed stdout without exiting was not stopped"
        );
        let err = recording.stop().unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "closing stdout hung cleanup for {:?}",
            started.elapsed()
        );
        let message = format!("{err:#}");
        assert!(message.contains("closed its output"), "{message}");
        assert!(!process_running(pid), "recorder pid {pid} survived");
        assert!(!dir.exists());
    }

    #[test]
    fn cancel_kills_process_tree_closes_pipes_and_removes_temp_files() {
        let fake = FakeRecorder::new();
        let (recording, dir, pids) =
            start_process_tree(&fake, "cancel", test_config(fake.spec("stall", None)));
        let before = Instant::now();
        recording.cancel();
        assert!(
            before.elapsed() < Duration::from_secs(1),
            "cancel took {:?}",
            before.elapsed()
        );
        assert_tree_dead(&pids);
        assert!(!dir.exists());
    }

    #[test]
    fn drop_kills_process_tree_closes_pipes_and_removes_temp_files() {
        let fake = FakeRecorder::new();
        let (recording, dir, pids) =
            start_process_tree(&fake, "drop", test_config(fake.spec("stall", None)));
        let before = Instant::now();
        drop(recording);
        assert!(
            before.elapsed() < Duration::from_secs(1),
            "drop took {:?}",
            before.elapsed()
        );
        assert_tree_dead(&pids);
        assert!(!dir.exists());
    }

    #[test]
    fn short_stop_timeout_still_reaps_process_tree() {
        let fake = FakeRecorder::new();
        let mut config = test_config(fake.spec("stall", None));
        config.stop_timeout = Duration::from_millis(1);
        let (recording, dir, pids) = start_process_tree(&fake, "short-timeout", config);
        let before = Instant::now();
        recording.cancel();
        assert!(
            before.elapsed() < Duration::from_secs(1),
            "cancel with short stop timeout took {:?}",
            before.elapsed()
        );
        assert_tree_dead(&pids);
        assert!(!dir.exists());
    }

    #[test]
    fn automatic_cap_timeout_reaps_process_tree() {
        let fake = FakeRecorder::new();
        let mut config = test_config(fake.spec("stall", None));
        config.max_duration = Duration::from_millis(250);
        config.min_duration = Duration::from_millis(100);
        let (recording, dir, pids) = start_process_tree(&fake, "cap-timeout", config);
        assert!(
            wait_until(Duration::from_secs(3), || recording.finished()),
            "stalled process tree did not hit the automatic cap"
        );
        assert_tree_dead(&pids);
        let err = recording.stop().unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("no audio was captured"), "{message}");
        assert!(!dir.exists());
    }

    #[test]
    fn exited_recorder_with_helper_retaining_stdout_is_detected_and_reaped() {
        let fake = FakeRecorder::new();
        let pidfile = fake.fixture("orphan.pid", b"");
        let recording = start_with(test_config(fake.spec("orphan_tree", Some(&pidfile)))).unwrap();
        let dir = workspace_dir(&recording);
        let pids = wait_for_tree(&pidfile);
        assert!(
            wait_until(Duration::from_secs(2), || recording.finished()),
            "helper retaining stdout prevented recorder exit detection"
        );
        assert_tree_dead(&pids);
        let err = recording.stop().unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("exited unexpectedly"), "{message}");
        assert!(!dir.exists());
    }

    #[test]
    fn huge_stderr_output_is_bounded_and_does_not_block_capture() {
        let fake = FakeRecorder::new();
        let pcm = sine_pcm(0.5, 440.0, 0.4);
        let fixture = fake.fixture("flood.pcm", &pcm);
        let recording = start_with(test_config(fake.spec("stderr_flood", Some(&fixture)))).unwrap();
        let dir = workspace_dir(&recording);
        let log_path = workspace_log_path(&recording);
        wait_for_raw_bytes(&recording, pcm.len() as u64);
        assert!(
            wait_until(Duration::from_secs(3), || {
                fs::metadata(&log_path)
                    .map(|meta| meta.len() == STDERR_SNIPPET_BYTES)
                    .unwrap_or(false)
            }),
            "stderr log was not bounded to a snippet: {:?}",
            fs::metadata(&log_path).map(|meta| meta.len())
        );
        let log_bytes = fs::read(&log_path).expect("read bounded stderr log");
        assert_eq!(log_bytes.len() as u64, STDERR_SNIPPET_BYTES);
        assert!(log_bytes.starts_with(b"fake recorder flood: "));

        let clip = recording.stop().expect("capture with noisy stderr stops");
        assert!(!log_path.exists());
        let bytes = fs::read(clip.path()).expect("read wav");
        validate_wav_header(&bytes, pcm.len() as u32);
        assert_eq!(&bytes[44..], &pcm[..]);
        drop(clip);
        assert!(!dir.exists());
    }

    fn oldify_file(path: &Path) {
        let file = OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open to oldify");
        file.set_modified(SystemTime::now() - Duration::from_secs(7200))
            .expect("set old mtime");
    }

    fn test_recording_dir(root: &Path) -> TempDir {
        let mut builder = tempfile::Builder::new();
        builder.prefix(RECORDING_TEMP_PREFIX);
        builder.permissions(fs::Permissions::from_mode(0o700));
        let dir = builder.tempdir_in(root).expect("temp recording dir");
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    fn abandon_old_marker(dir: &Path, magic: &str) {
        let marker_path = dir.join(RECORDING_OWNER_FILE);
        let marker = speech::OwnedMarker::create(&marker_path, magic).unwrap();
        marker.abandon_for_test();
        oldify_file(&marker_path);
    }

    fn assert_marker_locked(marker_path: &Path) {
        let probe = OpenOptions::new()
            .read(true)
            .write(true)
            .open(marker_path)
            .expect("open owner marker");
        assert!(
            probe.try_lock().is_err(),
            "owner marker lock must be held by the live owner"
        );
    }

    #[test]
    fn recording_owner_marker_is_locked_through_recording_clip_and_arc() {
        let fake = FakeRecorder::new();
        let pcm = sine_pcm(0.5, 330.0, 0.4);
        let fixture = fake.fixture("sine.pcm", &pcm);
        let recording = start_with(test_config(fake.spec("stream", Some(&fixture)))).unwrap();
        let dir = workspace_dir(&recording);
        let marker_path = dir.join(RECORDING_OWNER_FILE);
        assert!(marker_path.is_file());
        assert_eq!(mode_bits(&marker_path), 0o600);
        assert_marker_locked(&marker_path);

        wait_for_raw_bytes(&recording, pcm.len() as u64);
        let clip = recording.stop().unwrap();
        assert!(marker_path.is_file(), "marker must survive stop into Clip");
        assert_eq!(mode_bits(&marker_path), 0o600);
        assert_marker_locked(&marker_path);

        let clip = Arc::new(clip);
        let cloned = Arc::clone(&clip);
        drop(clip);
        assert!(
            marker_path.is_file(),
            "marker must live with remaining Arc<Clip>"
        );
        assert_marker_locked(&marker_path);
        drop(cloned);
        assert!(
            !dir.exists(),
            "last Arc<Clip> drop must remove marker and dir"
        );
    }

    #[test]
    fn cleanup_reclaims_only_proven_old_unlocked_recording_artifacts() {
        let root = tempfile::tempdir().unwrap();
        let min_age = Duration::from_secs(3600);
        let now = SystemTime::now();

        // Abandoned old app-owned workspace with expected content: removed.
        let abandoned_path = test_recording_dir(root.path()).keep();
        fs::write(abandoned_path.join("capture.pcm"), b"pcm").unwrap();
        fs::write(abandoned_path.join("recorder.log"), b"log").unwrap();
        fs::write(abandoned_path.join("recording.wav"), b"wav").unwrap();
        abandon_old_marker(&abandoned_path, RECORDING_OWNER_MAGIC);

        // Marker-only abandoned workspace (crash right after create): removed.
        let marker_only_path = test_recording_dir(root.path()).keep();
        abandon_old_marker(&marker_only_path, RECORDING_OWNER_MAGIC);

        // Recent abandoned workspace: kept.
        let recent_path = test_recording_dir(root.path()).keep();
        let recent_marker = speech::OwnedMarker::create(
            &recent_path.join(RECORDING_OWNER_FILE),
            RECORDING_OWNER_MAGIC,
        )
        .unwrap();
        recent_marker.abandon_for_test();

        // Live locked workspace (old marker): kept by the lock.
        let live = test_recording_dir(root.path());
        let live_path = live.path().to_path_buf();
        let live_marker = speech::OwnedMarker::create(
            &live_path.join(RECORDING_OWNER_FILE),
            RECORDING_OWNER_MAGIC,
        )
        .unwrap();
        oldify_file(&live_path.join(RECORDING_OWNER_FILE));

        // Old unmarked workspace: never touched.
        let unmarked_path = test_recording_dir(root.path()).keep();
        fs::write(unmarked_path.join("capture.pcm"), b"user data").unwrap();
        oldify_file(&unmarked_path.join("capture.pcm"));

        // Old wrong-owner-magic marker: kept.
        let wrong_magic_path = test_recording_dir(root.path()).keep();
        fs::write(wrong_magic_path.join("capture.pcm"), b"x").unwrap();
        abandon_old_marker(&wrong_magic_path, "aero-some-other-temp-v1");

        // Marker wrong mode (not 0600): kept.
        let wrong_mode_path = test_recording_dir(root.path()).keep();
        let wrong_mode_marker = wrong_mode_path.join(RECORDING_OWNER_FILE);
        fs::write(
            &wrong_mode_marker,
            format!("{RECORDING_OWNER_MAGIC}\npid=1\n"),
        )
        .unwrap();
        fs::set_permissions(&wrong_mode_marker, fs::Permissions::from_mode(0o644)).unwrap();
        oldify_file(&wrong_mode_marker);

        // Unexpected content file: kept intact.
        let unexpected_path = test_recording_dir(root.path()).keep();
        fs::write(unexpected_path.join("user.txt"), b"leave me").unwrap();
        abandon_old_marker(&unexpected_path, RECORDING_OWNER_MAGIC);

        // Symlinked directory with a valid-looking marker elsewhere: skipped.
        let symlink_target = root.path().join("recording-target");
        fs::create_dir(&symlink_target).unwrap();
        let marker_path = symlink_target.join(RECORDING_OWNER_FILE);
        let target_marker =
            speech::OwnedMarker::create(&marker_path, RECORDING_OWNER_MAGIC).unwrap();
        target_marker.abandon_for_test();
        oldify_file(&marker_path);
        let symlink_dir = root
            .path()
            .join(format!("{RECORDING_TEMP_PREFIX}symlinkdir"));
        std::os::unix::fs::symlink(&symlink_target, &symlink_dir).unwrap();

        // Symlinked marker pointing at an old valid outside marker: kept.
        let outside_marker = root.path().join("outside-marker");
        fs::write(&outside_marker, format!("{RECORDING_OWNER_MAGIC}\npid=1\n")).unwrap();
        fs::set_permissions(&outside_marker, fs::Permissions::from_mode(0o600)).unwrap();
        oldify_file(&outside_marker);
        let symlink_marker_path = test_recording_dir(root.path()).keep();
        std::os::unix::fs::symlink(
            &outside_marker,
            symlink_marker_path.join(RECORDING_OWNER_FILE),
        )
        .unwrap();

        // Hardlinked expected content aliases an outside user file: kept.
        let outside_user = root.path().join("outside-user.bin");
        fs::write(&outside_user, b"user data that must survive").unwrap();
        oldify_file(&outside_user);
        let hardlink_path = test_recording_dir(root.path()).keep();
        fs::hard_link(&outside_user, hardlink_path.join("capture.pcm")).unwrap();
        abandon_old_marker(&hardlink_path, RECORDING_OWNER_MAGIC);

        let removed = cleanup_abandoned_recordings(root.path(), min_age, now).unwrap();
        assert_eq!(removed, 2);
        assert!(!abandoned_path.exists());
        assert!(!marker_only_path.exists());
        assert!(recent_path.exists());
        assert!(live_path.exists());
        assert!(unmarked_path.exists());
        assert!(wrong_magic_path.exists());
        assert!(wrong_mode_path.exists());
        assert!(unexpected_path.exists());
        assert!(unexpected_path.join("user.txt").exists());
        assert!(
            symlink_dir
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(symlink_target.exists());
        assert!(symlink_marker_path.exists());
        assert!(
            symlink_marker_path
                .join(RECORDING_OWNER_FILE)
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(outside_marker.exists());
        assert!(hardlink_path.exists());
        assert!(hardlink_path.join("capture.pcm").exists());
        assert_eq!(
            fs::read(&outside_user).unwrap(),
            b"user data that must survive"
        );
        drop(live_marker);
        drop(live);
        assert!(!live_path.exists());
    }
}

// ---------------------------------------------------------------------------
// Portable tests: sample conversion, resampling, validation and cleanup.
// These run on every platform without touching a real microphone.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod portable_tests {
    use super::pipeline::{
        MonoResampler, PcmAccumulator, SampleToF32, append_downmixed, clamp_sample, quantize_sample,
    };
    use super::*;

    fn sine(rate: u32, seconds: f64, frequency: f64, amplitude: f64) -> Vec<f32> {
        let frames = (rate as f64 * seconds).round().max(1.0) as usize;
        (0..frames)
            .map(|index| {
                let t = index as f64 / rate as f64;
                ((t * frequency * std::f64::consts::TAU).sin() * amplitude) as f32
            })
            .collect()
    }

    fn resample_chunks(input_rate: u32, input: &[f32], chunk_size: usize) -> Vec<i16> {
        let mut pipeline = MonoResampler::new(input_rate).expect("resampler");
        let mut output = Vec::new();
        for chunk in input.chunks(chunk_size.max(1)) {
            pipeline.push(chunk, &mut output).expect("push");
        }
        pipeline.finish(&mut output).expect("finish");
        output
    }

    fn rms(samples: &[i16]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum: f64 = samples
            .iter()
            .map(|&sample| {
                let value = sample as f64 / 32768.0;
                value * value
            })
            .sum();
        (sum / samples.len() as f64).sqrt()
    }

    fn peak(samples: &[i16]) -> f64 {
        samples
            .iter()
            .map(|&sample| (sample as i32).unsigned_abs() as f64 / 32768.0)
            .fold(0.0, f64::max)
    }

    #[test]
    fn level_is_bounded_and_zero_for_silence_portable() {
        let empty = VecDeque::new();
        assert_eq!(compute_level(&empty), 0.0);

        let zeros = VecDeque::from(vec![0i16; RECENT_SAMPLES]);
        assert_eq!(compute_level(&zeros), 0.0);

        let full_scale = VecDeque::from([i16::MIN, i16::MAX].repeat(RECENT_SAMPLES / 2));
        let level = compute_level(&full_scale);
        assert!(level.is_finite());
        assert!((0.0..=1.0).contains(&level));
        assert!(level > 0.9);
    }

    #[test]
    fn sample_formats_normalize_and_sanitize() {
        assert_eq!(0i16.to_f32(), 0.0);
        assert!((i16::MIN.to_f32() + 1.0).abs() < 1e-6);
        assert!((i16::MAX.to_f32() - 0.9999695).abs() < 1e-5);
        assert_eq!(i8::MIN.to_f32(), -1.0);
        assert_eq!(i8::MAX.to_f32(), 127.0 / 128.0);
        assert_eq!(u8::MIN.to_f32(), -1.0);
        assert_eq!(u8::MAX.to_f32(), 127.0 / 128.0);
        assert_eq!(u16::MIN.to_f32(), -1.0);
        assert_eq!(u16::MAX.to_f32(), 32767.0 / 32768.0);
        assert_eq!(i32::MIN.to_f32(), -1.0);
        assert_eq!(u32::MIN.to_f32(), -1.0);
        assert_eq!(i64::MIN.to_f32(), -1.0);
        assert_eq!(u64::MIN.to_f32(), -1.0);
        assert_eq!(f32::NAN.to_f32(), 0.0);
        assert_eq!(f32::INFINITY.to_f32(), 0.0);
        assert_eq!(f64::NEG_INFINITY.to_f32(), 0.0);
        assert_eq!(2.5f32.to_f32(), 1.0);
        assert_eq!((-3.0f64).to_f32(), -1.0);
    }

    #[test]
    fn downmix_averages_channels_and_respects_capacity() {
        let stereo = [1.0f32, -1.0, 0.5, 0.5, 0.25, 0.75];
        let mut queue = VecDeque::new();
        let dropped = append_downmixed(&stereo, 2, &mut queue, 16);
        assert_eq!(dropped, 0);
        let mono: Vec<f32> = queue.into_iter().collect();
        assert_eq!(mono, vec![0.0, 0.5, 0.5]);

        // Four-channel input averages every channel, including integer types.
        let quad = [i16::MAX, i16::MAX, i16::MIN, i16::MIN];
        let mut queue = VecDeque::new();
        assert_eq!(append_downmixed(&quad, 4, &mut queue, 16), 0);
        assert_eq!(queue.len(), 1);
        assert!(queue[0].abs() < 1e-3);

        // Bounded queue drops excess frames instead of growing unbounded.
        let mut queue = VecDeque::from(vec![0.0f32; 2]);
        let dropped = append_downmixed(&stereo, 2, &mut queue, 3);
        assert_eq!(dropped, 2);
        assert_eq!(queue.len(), 3);
        assert_eq!(queue[2], 0.0);

        // Malformed/empty input is ignored.
        let mut queue = VecDeque::new();
        assert_eq!(append_downmixed(&stereo, 0, &mut queue, 3), 0);
        assert_eq!(append_downmixed::<f32>(&[], 2, &mut queue, 3), 0);
        assert!(queue.is_empty());
    }

    #[test]
    fn quantization_saturates_and_never_wraps() {
        assert_eq!(quantize_sample(0.0), 0);
        assert_eq!(quantize_sample(f32::NAN), 0);
        assert_eq!(quantize_sample(f32::INFINITY), 0);
        assert_eq!(quantize_sample(1.0), i16::MAX);
        assert_eq!(quantize_sample(10.0), i16::MAX);
        assert_eq!(quantize_sample(-1.0), i16::MIN);
        assert_eq!(quantize_sample(-10.0), i16::MIN);
        assert_eq!(quantize_sample(0.5), 16384);
        assert_eq!(quantize_sample(-0.5), -16384);
        assert_eq!(clamp_sample(f32::NAN), 0.0);
        assert_eq!(clamp_sample(2.0), 1.0);
        assert_eq!(clamp_sample(-2.0), -1.0);
    }

    #[test]
    fn pcm_accumulator_caps_without_dropping_below_limit() {
        let max_bytes = bytes_for_duration(Duration::from_millis(100)) as u64;
        assert_eq!(max_bytes, 3200);
        let mut acc = PcmAccumulator::new(max_bytes);
        assert_eq!(acc.level(), 0.0);

        let low = vec![-1000i16; 800];
        let (first, cap) = acc.push(&low);
        assert!(!cap);
        assert_eq!(first.len(), 1600);
        assert_eq!(&first[..2], &(-1000i16).to_le_bytes());
        assert_eq!(acc.total_bytes(), 1600);
        assert_eq!(acc.total_samples(), 800);
        assert_eq!(acc.peak_abs(), 1000);
        assert!(acc.sum_squares() > 0.0);

        let high: Vec<i16> = (0..2000)
            .map(|index| if index % 2 == 0 { 10_000 } else { -10_000 })
            .collect();
        let (second, cap) = acc.push(&high);
        assert!(cap);
        assert_eq!(second.len(), 1600);
        assert_eq!(acc.total_bytes(), max_bytes);
        assert_eq!(acc.total_samples(), 1600);
        assert_eq!(acc.peak_abs(), 10_000);
        let level = acc.level();
        assert!(level.is_finite() && (0.0..=1.0).contains(&level) && level > 0.2);

        let (extra, cap) = acc.push(&[1234i16; 16]);
        assert!(cap);
        assert!(extra.is_empty());
        assert_eq!(acc.total_bytes(), max_bytes);
        assert_eq!(acc.total_samples(), 1600);
    }

    #[test]
    fn passthrough_at_16k_preserves_pcm_length_and_tone() {
        let input = sine(SAMPLE_RATE, 0.4, 440.0, 0.4);
        let expected_len = input.len();
        let output = resample_chunks(SAMPLE_RATE, &input, 113);
        assert_eq!(output.len(), expected_len);
        let level = rms(&output);
        assert!(
            (level - 0.4 / std::f64::consts::SQRT_2).abs() < 0.02,
            "{level}"
        );
        assert!(peak(&output) <= 0.45);
    }

    #[test]
    fn resamples_48k_stereo_input_to_16k_mono_without_aliasing_or_clipping() {
        // Passband: 440 Hz at 48 kHz -> 16 kHz preserves 0.4 amplitude tone.
        let stereo_frames = sine(48_000, 0.35, 440.0, 0.4);
        let mut interleaved = Vec::with_capacity(stereo_frames.len() * 2);
        for &sample in &stereo_frames {
            interleaved.push(sample);
            interleaved.push(sample);
        }
        let mut mono = Vec::new();
        let mut queue = VecDeque::new();
        assert_eq!(
            append_downmixed(&interleaved, 2, &mut queue, stereo_frames.len()),
            0
        );
        mono.extend(queue);
        assert_eq!(mono.len(), stereo_frames.len());

        // Feed in irregular callback-sized chunks to exercise buffering.
        let mut pipeline = MonoResampler::new(48_000).expect("resampler");
        let mut output = Vec::new();
        for chunk in mono.chunks(480) {
            pipeline.push(chunk, &mut output).expect("push");
        }
        pipeline.finish(&mut output).expect("finish");

        let expected_len = 5_600usize;
        assert!(
            output.len().abs_diff(expected_len) <= 1,
            "got {} samples, expected about {expected_len}",
            output.len()
        );
        let level = rms(&output);
        assert!(
            (level - 0.4 / std::f64::consts::SQRT_2).abs() < 0.03,
            "unexpected passband RMS {level}"
        );
        assert!(peak(&output) <= 0.5, "peak {}", peak(&output));

        // Stopband: a 12 kHz tone is above the 16 kHz output Nyquist and must
        // be strongly attenuated by the anti-alias filter instead of folding to
        // 4 kHz.
        let alias_input = sine(48_000, 0.35, 12_000.0, 0.8);
        let alias_output = resample_chunks(48_000, &alias_input, 512);
        assert!(alias_output.len().abs_diff(expected_len) <= 1);
        let alias_rms = rms(&alias_output);
        assert!(
            alias_rms < 0.01,
            "alias tone was not attenuated: RMS {alias_rms}"
        );
    }

    #[test]
    fn resamples_44k1_and_8k_without_clipping_or_length_drift() {
        let input_44k = sine(44_100, 0.25, 1000.0, 0.6);
        let output_44k = resample_chunks(44_100, &input_44k, 333);
        assert!(
            output_44k.len().abs_diff(4000) <= 1,
            "44.1 kHz length {}",
            output_44k.len()
        );
        assert!((rms(&output_44k) - 0.6 / std::f64::consts::SQRT_2).abs() < 0.03);
        assert!(peak(&output_44k) <= 0.7);

        let input_8k = sine(8_000, 0.25, 440.0, 0.5);
        let output_8k = resample_chunks(8_000, &input_8k, 80);
        assert!(
            output_8k.len().abs_diff(4000) <= 1,
            "8 kHz length {}",
            output_8k.len()
        );
        assert!((rms(&output_8k) - 0.5 / std::f64::consts::SQRT_2).abs() < 0.03);
        assert!(peak(&output_8k) <= 0.6);
    }

    #[test]
    fn resampler_handles_tiny_and_chunk_invariant_streams() {
        let input = sine(48_000, 0.1, 300.0, 0.3);
        let baseline = resample_chunks(48_000, &input, 1024);
        let one_by_one = resample_chunks(48_000, &input, 1);
        assert_eq!(baseline.len(), one_by_one.len());
        let max_diff = baseline
            .iter()
            .zip(&one_by_one)
            .map(|(a, b)| (*a as i32 - *b as i32).abs())
            .max()
            .unwrap_or(0);
        assert!(max_diff <= 2, "chunking changed output by {max_diff}");

        // Very short streams still flush cleanly and never panic.
        let short = vec![0.25f32; 5];
        let output = resample_chunks(48_000, &short, 3);
        assert!(!output.is_empty());
        assert!(output.len() <= 4);

        // Zero-rate input is rejected instead of dividing by zero.
        assert!(MonoResampler::new(0).is_err());
    }

    #[test]
    fn workspace_and_private_files_clean_up_cross_platform() {
        let workspace = Workspace::create().expect("workspace");
        let dir = workspace.dir.path().to_path_buf();
        let raw_path = workspace.raw_path.clone();
        let wav_path = workspace.wav_path.clone();
        assert!(dir.is_dir());
        let marker_path = dir.join(RECORDING_OWNER_FILE);
        assert!(marker_path.is_file());
        #[cfg(unix)]
        assert_eq!(
            fs::symlink_metadata(&marker_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        {
            let mut raw = open_private_file(&raw_path).expect("raw file");
            raw.write_all(&[1, 0, 2, 0]).expect("write raw");
        }
        #[cfg(unix)]
        {
            assert_eq!(
                fs::symlink_metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::symlink_metadata(&raw_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        write_wav(&raw_path, &wav_path, 4).expect("write wav");
        #[cfg(unix)]
        assert_eq!(
            fs::symlink_metadata(&wav_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let bytes = fs::read(&wav_path).expect("read wav");
        assert_eq!(bytes.len(), 48);
        assert_eq!(&bytes[0..4], b"RIFF");
        drop(workspace);
        assert!(!dir.exists(), "workspace directory must be removed on drop");
    }
}
