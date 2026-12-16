//! Native microphone capture for macOS (CoreAudio) and Windows (WASAPI).
//!
//! cpal is used only on these two platforms so Linux keeps its existing
//! PipeWire / PulseAudio / ALSA command-line capture without pulling in ALSA
//! development libraries. The cpal stream is created, started, owned and
//! dropped on the capture worker thread; the audio callback only downmixes
//! and queues frames into a bounded buffer so it never blocks the OS audio
//! thread and never allocates per callback.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, SampleFormat, StreamConfig};

use super::pipeline::{MonoResampler, PcmAccumulator, SampleToF32, append_downmixed, clamp_sample};
use super::{
    CaptureConfig, RawFileWriter, Recording, SAMPLE_RATE, Shared, SharedState, StopReason,
    THREAD_FINISH_GRACE, WorkerReport, Workspace, bytes_for_duration, join_thread_bounded,
    lock_state, open_private_file, retain_thread_reap,
};

impl SampleToF32 for cpal::I24 {
    #[inline]
    fn to_f32(self) -> f32 {
        clamp_sample(self.inner() as f32 / 8_388_608.0)
    }
}

impl SampleToF32 for cpal::U24 {
    #[inline]
    fn to_f32(self) -> f32 {
        clamp_sample((self.inner() as f32 - 8_388_608.0) / 8_388_608.0)
    }
}

/// Shared between the realtime audio callback, the error callback and the
/// capture worker thread.
struct CallbackState {
    queue: Mutex<VecDeque<f32>>,
    capacity_frames: usize,
    dropped_frames: AtomicU64,
    fatal: AtomicBool,
    fatal_error: Mutex<Option<String>>,
}

impl CallbackState {
    fn overflow_error(&self) -> Option<String> {
        let dropped = self.dropped_frames.load(Ordering::Relaxed);
        (dropped > 0).then(|| {
            format!(
                "microphone audio capture overflowed: {dropped} frame(s) were dropped before \
                 they could be buffered, so audio was lost. Close other applications or try \
                 another input device, then record again."
            )
        })
    }

    fn new(capacity_frames: usize) -> Self {
        let capacity_frames = capacity_frames.max(1);
        Self {
            // Preallocate the whole bounded queue so the realtime callback can
            // push without allocating unless the queue is already full (in
            // which case frames are dropped instead of growing memory).
            queue: Mutex::new(VecDeque::with_capacity(capacity_frames)),
            capacity_frames,
            dropped_frames: AtomicU64::new(0),
            fatal: AtomicBool::new(false),
            fatal_error: Mutex::new(None),
        }
    }

    fn record_fatal(&self, message: String) {
        let mut slot = self
            .fatal_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.is_none() {
            *slot = Some(message);
        }
        self.fatal.store(true, Ordering::SeqCst);
    }

    fn take_fatal(&self) -> Option<String> {
        if !self.fatal.load(Ordering::SeqCst) {
            return None;
        }
        let slot = self
            .fatal_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        slot.clone()
            .or_else(|| Some("microphone input stream failed unexpectedly".into()))
    }
}

fn handle_input<T: SampleToF32>(data: &[T], channels: usize, state: &CallbackState) {
    if data.is_empty() || channels == 0 {
        return;
    }
    match state.queue.try_lock() {
        Ok(mut queue) => {
            let dropped = append_downmixed(data, channels, &mut queue, state.capacity_frames);
            if dropped > 0 {
                state
                    .dropped_frames
                    .fetch_add(dropped as u64, Ordering::Relaxed);
            }
        }
        Err(TryLockError::Poisoned(poisoned)) => {
            let mut queue = poisoned.into_inner();
            let dropped = append_downmixed(data, channels, &mut queue, state.capacity_frames);
            if dropped > 0 {
                state
                    .dropped_frames
                    .fetch_add(dropped as u64, Ordering::Relaxed);
            }
        }
        Err(TryLockError::WouldBlock) => {
            let frames = data.len() / channels;
            state
                .dropped_frames
                .fetch_add(frames as u64, Ordering::Relaxed);
        }
    }
}

fn describe_stream_error(err: &cpal::Error) -> Option<String> {
    match err.kind() {
        // Reroutes are handled in place by cpal, and a single xrun or a
        // refused realtime promotion is a glitch/performance hint rather than
        // a capture failure.
        ErrorKind::Xrun | ErrorKind::DeviceChanged | ErrorKind::RealtimeDenied => None,
        _ => Some(format_cpal_error("microphone stream error", err)),
    }
}

#[cfg(target_os = "macos")]
fn permission_hint() -> &'static str {
    "Grant microphone access in System Settings > Privacy & Security > Microphone, \
     then restart aero."
}

#[cfg(target_os = "windows")]
fn permission_hint() -> &'static str {
    "Allow microphone access in Settings > Privacy & security > Microphone, including \
     access for desktop apps, then try again."
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn permission_hint() -> &'static str {
    "Grant microphone access in your system privacy settings, then try again."
}

fn format_cpal_error(context: &str, err: &cpal::Error) -> String {
    let detail = match err.message() {
        Some(message) if !message.trim().is_empty() => message.trim().to_string(),
        _ => err.kind().to_string(),
    };
    match err.kind() {
        ErrorKind::PermissionDenied => format!(
            "microphone permission denied ({context}): {detail}. {}",
            permission_hint()
        ),
        ErrorKind::DeviceNotAvailable => format!(
            "microphone input device is not available ({context}): {detail}. \
             Check that an input device is connected and not in use by another application."
        ),
        ErrorKind::HostUnavailable => {
            format!("audio input system is unavailable ({context}): {detail}")
        }
        ErrorKind::DeviceBusy => format!(
            "microphone input device is busy ({context}): {detail}. \
             Close other applications using the microphone and try again."
        ),
        ErrorKind::UnsupportedConfig | ErrorKind::UnsupportedOperation => {
            format!("unsupported microphone input configuration ({context}): {detail}")
        }
        ErrorKind::ResourceExhausted => {
            format!("audio capture ran out of system resources ({context}): {detail}")
        }
        ErrorKind::InvalidInput => {
            format!("invalid microphone capture configuration ({context}): {detail}")
        }
        _ => format!("microphone capture failed ({context}): {detail}"),
    }
}

fn build_stream<T>(
    device: &cpal::Device,
    stream_config: StreamConfig,
    state: Arc<CallbackState>,
    stop_timeout: Duration,
) -> std::result::Result<cpal::Stream, cpal::Error>
where
    T: cpal::SizedSample + SampleToF32 + Send + 'static,
{
    let channels = stream_config.channels as usize;
    let data_state = Arc::clone(&state);
    let error_state = Arc::clone(&state);
    device.build_input_stream::<T, _, _>(
        stream_config,
        move |data: &[T], _info: &cpal::InputCallbackInfo| {
            handle_input::<T>(data, channels, &data_state);
        },
        move |err: cpal::Error| {
            if let Some(message) = describe_stream_error(&err) {
                error_state.record_fatal(message);
            }
        },
        Some(stop_timeout),
    )
}

/// Open the default input device and start its stream. Must be called on the
/// capture worker thread that will also keep the returned stream alive.
fn open_default_input(
    stop_timeout: Duration,
) -> std::result::Result<(cpal::Stream, Arc<CallbackState>, u32), String> {
    let host = cpal::default_host();
    let device = host.default_input_device().ok_or_else(|| {
        format!(
            "no microphone input device was found. Check that a microphone is connected, \
             not disabled, and that microphone permission is granted for aero. {}",
            permission_hint()
        )
    })?;
    let supported = device
        .default_input_config()
        .map_err(|err| format_cpal_error("failed to read default input format", &err))?;
    let channels = supported.channels() as usize;
    let sample_rate = supported.sample_rate();
    let sample_format = supported.sample_format();
    if channels == 0 {
        return Err("microphone input device reported zero audio channels".into());
    }
    if sample_rate == 0 {
        return Err("microphone input device reported an invalid sample rate (0 Hz)".into());
    }
    if sample_format.is_dsd() {
        return Err(format!(
            "unsupported microphone sample format `{sample_format}`: DSD input is not supported"
        ));
    }

    let queue_frames = (sample_rate as usize)
        .saturating_mul(2)
        .clamp(SAMPLE_RATE as usize, SAMPLE_RATE as usize * 24);
    let state = Arc::new(CallbackState::new(queue_frames));
    let stream_config = supported.config();
    let result = match sample_format {
        SampleFormat::I8 => {
            build_stream::<i8>(&device, stream_config, Arc::clone(&state), stop_timeout)
        }
        SampleFormat::I16 => {
            build_stream::<i16>(&device, stream_config, Arc::clone(&state), stop_timeout)
        }
        SampleFormat::I24 => {
            build_stream::<cpal::I24>(&device, stream_config, Arc::clone(&state), stop_timeout)
        }
        SampleFormat::I32 => {
            build_stream::<i32>(&device, stream_config, Arc::clone(&state), stop_timeout)
        }
        SampleFormat::I64 => {
            build_stream::<i64>(&device, stream_config, Arc::clone(&state), stop_timeout)
        }
        SampleFormat::U8 => {
            build_stream::<u8>(&device, stream_config, Arc::clone(&state), stop_timeout)
        }
        SampleFormat::U16 => {
            build_stream::<u16>(&device, stream_config, Arc::clone(&state), stop_timeout)
        }
        SampleFormat::U24 => {
            build_stream::<cpal::U24>(&device, stream_config, Arc::clone(&state), stop_timeout)
        }
        SampleFormat::U32 => {
            build_stream::<u32>(&device, stream_config, Arc::clone(&state), stop_timeout)
        }
        SampleFormat::U64 => {
            build_stream::<u64>(&device, stream_config, Arc::clone(&state), stop_timeout)
        }
        SampleFormat::F32 => {
            build_stream::<f32>(&device, stream_config, Arc::clone(&state), stop_timeout)
        }
        SampleFormat::F64 => {
            build_stream::<f64>(&device, stream_config, Arc::clone(&state), stop_timeout)
        }
        other => {
            return Err(format!("unsupported microphone sample format `{other}`"));
        }
    };
    let stream =
        result.map_err(|err| format_cpal_error("failed to open microphone input stream", &err))?;
    stream
        .play()
        .map_err(|err| format_cpal_error("failed to start microphone input stream", &err))?;
    Ok((stream, state, sample_rate))
}

fn empty_report(reason: StopReason, started: Instant, max_duration: Duration) -> WorkerReport {
    WorkerReport {
        reason,
        elapsed: started.elapsed().min(max_duration),
        total_bytes: 0,
        total_samples: 0,
        sum_squares: 0.0,
        peak_abs: 0,
        odd_trailing_byte: false,
        io_error: None,
        stderr: String::new(),
    }
}

fn fail_init(
    init_tx: &SyncSender<std::result::Result<(), String>>,
    message: String,
    started: Instant,
    max_duration: Duration,
) -> WorkerReport {
    let _ = init_tx.send(Err(message.clone()));
    empty_report(StopReason::RecorderError(message), started, max_duration)
}

struct NativeAccumulator {
    pcm: PcmAccumulator,
    writer: RawFileWriter,
    shared: Arc<Shared>,
    started: Instant,
}

impl NativeAccumulator {
    /// Enqueue 16 kHz mono s16 samples for the writer thread and update live
    /// level/statistics without performing disk IO on the capture owner thread.
    /// Returns `Ok(true)` when the duration cap was reached and `Err(())` when
    /// the writer failed (details are stored in the shared writer error slot).
    fn write_pcm(&mut self, samples: &[i16]) -> std::result::Result<bool, ()> {
        if self.writer.failed() {
            return Err(());
        }
        let (bytes, cap_reached) = self.pcm.push(samples);
        if !bytes.is_empty() {
            if !self.writer.write(bytes) {
                return Err(());
            }
            let level = self.pcm.level();
            let mut state = lock_state(&self.shared);
            state.level = level;
            state.elapsed = self.started.elapsed().min(self.shared.max_duration);
        }
        Ok(cap_reached)
    }

    fn writer_failed(&self) -> bool {
        self.writer.failed()
    }

    fn report(self, reason: StopReason) -> WorkerReport {
        let Self {
            pcm,
            writer,
            shared,
            started,
        } = self;
        let io_error = writer.finish(THREAD_FINISH_GRACE);
        let elapsed = started.elapsed().min(shared.max_duration);
        WorkerReport {
            reason,
            elapsed,
            total_bytes: pcm.total_bytes(),
            total_samples: pcm.total_samples(),
            sum_squares: pcm.sum_squares(),
            peak_abs: pcm.peak_abs(),
            odd_trailing_byte: false,
            io_error,
            stderr: String::new(),
        }
    }
}

fn drain_queue(state: &CallbackState, out: &mut VecDeque<f32>) {
    let mut queue = state
        .queue
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    debug_assert!(
        queue.capacity() >= state.capacity_frames && out.capacity() >= state.capacity_frames,
        "both callback queue and drained buffer must stay preallocated"
    );
    std::mem::swap(&mut *queue, out);
}

fn stop_requested(shared: &Shared, control_rx: &Receiver<()>) -> bool {
    if shared.stop.load(Ordering::SeqCst) {
        return true;
    }
    matches!(
        control_rx.try_recv(),
        Ok(()) | Err(TryRecvError::Disconnected)
    )
}

fn run_native_capture(
    raw_path: PathBuf,
    init_tx: SyncSender<std::result::Result<(), String>>,
    control_rx: Receiver<()>,
    shared: Arc<Shared>,
    config: CaptureConfig,
) -> WorkerReport {
    let started = shared.started;
    let max_duration = shared.max_duration;

    let (stream, state, input_rate) = match open_default_input(config.stop_timeout) {
        Ok(opened) => opened,
        Err(message) => return fail_init(&init_tx, message, started, max_duration),
    };
    // Device opening is not interruptible; if startup was cancelled/timed out
    // while opening, release the stream immediately instead of starting capture.
    if stop_requested(&shared, &control_rx) {
        drop(stream);
        return empty_report(StopReason::UserStopped, started, max_duration);
    }
    let mut pipeline = match MonoResampler::new(input_rate) {
        Ok(pipeline) => pipeline,
        Err(err) => {
            drop(stream);
            return fail_init(
                &init_tx,
                format!("failed to initialize audio conversion: {err:#}"),
                started,
                max_duration,
            );
        }
    };
    let raw_file = match open_private_file(&raw_path) {
        Ok(file) => file,
        Err(err) => {
            drop(stream);
            return fail_init(
                &init_tx,
                format!("failed to prepare private capture buffer: {err}"),
                started,
                max_duration,
            );
        }
    };
    let max_bytes = bytes_for_duration(max_duration) as u64;
    let writer = match RawFileWriter::spawn(raw_file) {
        Ok(writer) => writer,
        Err(err) => {
            drop(stream);
            return fail_init(
                &init_tx,
                format!("failed to prepare private capture buffer: {err}"),
                started,
                max_duration,
            );
        }
    };
    let mut acc = NativeAccumulator {
        pcm: PcmAccumulator::new(max_bytes),
        writer,
        shared: Arc::clone(&shared),
        started,
    };
    if stop_requested(&shared, &control_rx) {
        drop(stream);
        return acc.report(StopReason::UserStopped);
    }
    if init_tx.send(Ok(())).is_err() {
        // The caller gave up on startup; stop and tear down on this thread.
        drop(stream);
        return acc.report(StopReason::UserStopped);
    }

    let mut pcm: Vec<i16> = Vec::new();
    let mut drained: VecDeque<f32> = VecDeque::with_capacity(state.capacity_frames);

    let mut reason = loop {
        if acc.writer_failed() {
            break StopReason::RecorderError("failed to write private capture buffer".into());
        }
        // Report a fatal stream error even if the user stopped at the same time.
        if let Some(message) = state.take_fatal() {
            break StopReason::RecorderError(message);
        }
        if let Some(message) = state.overflow_error() {
            break StopReason::RecorderError(message);
        }
        if shared.stop.load(Ordering::SeqCst) {
            break StopReason::UserStopped;
        }
        match control_rx.try_recv() {
            Ok(()) | Err(TryRecvError::Disconnected) => break StopReason::UserStopped,
            Err(TryRecvError::Empty) => {}
        }
        if started.elapsed() >= max_duration || acc.pcm.total_bytes() >= max_bytes {
            break StopReason::CapReached;
        }

        let remaining = max_duration.saturating_sub(started.elapsed());
        let wait = remaining.min(config.tick);
        let stop_requested = match control_rx.recv_timeout(wait) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => true,
            Err(RecvTimeoutError::Timeout) => false,
        };
        if let Some(message) = state.take_fatal() {
            break StopReason::RecorderError(message);
        }
        if let Some(message) = state.overflow_error() {
            break StopReason::RecorderError(message);
        }
        if stop_requested || shared.stop.load(Ordering::SeqCst) {
            break StopReason::UserStopped;
        }
        if acc.writer_failed() {
            break StopReason::RecorderError("failed to write private capture buffer".into());
        }
        if started.elapsed() >= max_duration {
            break StopReason::CapReached;
        }

        drain_queue(&state, &mut drained);
        if !drained.is_empty() {
            let samples = drained.make_contiguous();
            pcm.clear();
            if let Err(err) = pipeline.push(samples, &mut pcm) {
                drained.clear();
                break StopReason::RecorderError(format!("audio conversion failed: {err:#}"));
            }
            drained.clear();
            if !pcm.is_empty() {
                match acc.write_pcm(&pcm) {
                    Ok(true) => break StopReason::CapReached,
                    Ok(false) => {}
                    Err(()) => {
                        break StopReason::RecorderError(
                            "failed to write private capture buffer".into(),
                        );
                    }
                }
            }
        }
    };

    // The cpal stream is owned by this thread and must be dropped here before
    // flushing buffered resampler tail samples.
    drop(stream);

    if matches!(reason, StopReason::UserStopped | StopReason::CapReached) {
        drain_queue(&state, &mut drained);
        if !drained.is_empty() {
            let samples = drained.make_contiguous();
            pcm.clear();
            match pipeline.push(samples, &mut pcm) {
                Ok(()) => {
                    drained.clear();
                    if !pcm.is_empty() && acc.write_pcm(&pcm).is_err() {
                        reason = StopReason::RecorderError(
                            "failed to write private capture buffer".into(),
                        );
                    }
                }
                Err(err) => {
                    drained.clear();
                    reason = StopReason::RecorderError(format!("audio conversion failed: {err:#}"));
                }
            }
        }
        if matches!(reason, StopReason::UserStopped | StopReason::CapReached) {
            pcm.clear();
            match pipeline.finish(&mut pcm) {
                Ok(()) => {
                    if !pcm.is_empty() && acc.write_pcm(&pcm).is_err() {
                        reason = StopReason::RecorderError(
                            "failed to write private capture buffer".into(),
                        );
                    }
                }
                Err(err) => {
                    reason = StopReason::RecorderError(format!("audio conversion failed: {err:#}"));
                }
            }
        }
    }

    if !matches!(reason, StopReason::RecorderError(_)) {
        if acc.writer_failed() {
            reason = StopReason::RecorderError("failed to write private capture buffer".into());
        } else if let Some(message) = state.overflow_error() {
            reason = StopReason::RecorderError(message);
        }
    }

    acc.report(reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_denied_message_is_actionable() {
        let err = cpal::Error::with_message(ErrorKind::PermissionDenied, "OS denied access");
        let message = format_cpal_error("failed to open microphone input stream", &err);
        let lower = message.to_lowercase();
        assert!(message.contains("permission denied"), "{message}");
        assert!(message.contains("OS denied access"), "{message}");
        assert!(message.contains("microphone"), "{message}");
        assert!(lower.contains("settings"), "{message}");
    }

    #[test]
    fn device_and_config_errors_are_descriptive() {
        let missing = cpal::Error::with_message(ErrorKind::DeviceNotAvailable, "disconnected");
        let message = format_cpal_error("failed to open microphone input stream", &missing);
        assert!(message.contains("not available"), "{message}");
        assert!(message.contains("disconnected"), "{message}");

        let unsupported = cpal::Error::from(ErrorKind::UnsupportedConfig);
        let message = format_cpal_error("failed to read default input format", &unsupported);
        assert!(
            message.contains("unsupported microphone input configuration"),
            "{message}"
        );
    }

    #[test]
    fn callback_state_downmixes_bounds_queue_and_keeps_first_error() {
        let state = CallbackState::new(2);
        handle_input(&[0.5f32, 0.5, -0.5, -0.5, 0.25, 0.25], 2, &state);
        {
            let queue = state.queue.lock().unwrap();
            assert_eq!(queue.len(), 2);
            assert_eq!(queue[0], 0.5);
            assert_eq!(queue[1], -0.5);
        }
        assert_eq!(state.dropped_frames.load(Ordering::Relaxed), 1);
        let overflow = state.overflow_error().expect("overflow must be surfaced");
        assert!(overflow.contains("overflowed"), "{overflow}");
        assert!(overflow.contains("dropped"), "{overflow}");

        state.record_fatal("first error".into());
        state.record_fatal("second error".into());
        assert_eq!(state.take_fatal().as_deref(), Some("first error"));
    }

    #[test]
    fn repeated_queue_swap_keeps_both_buffers_preallocated_without_growth() {
        let capacity = 8;
        let state = CallbackState::new(capacity);
        let mut drained = VecDeque::with_capacity(state.capacity_frames);
        let queue_capacity = state.queue.lock().unwrap().capacity();
        let drained_capacity = drained.capacity();
        assert!(
            queue_capacity >= capacity && drained_capacity >= capacity,
            "both callback queue and drain buffer must be preallocated: queue={queue_capacity} drained={drained_capacity}"
        );
        let mut buffer_addresses: Vec<usize> = Vec::new();
        for cycle in 0..64 {
            handle_input(&[0.25f32; 8], 1, &state);
            let filled_ptr = state.queue.lock().unwrap().as_slices().0.as_ptr() as usize;
            drain_queue(&state, &mut drained);
            assert_eq!(drained.len(), capacity, "cycle {cycle}");
            let drained_ptr = drained.as_slices().0.as_ptr() as usize;
            assert_eq!(
                drained_ptr, filled_ptr,
                "swap must move the same preallocated buffer on cycle {cycle}"
            );
            if let Some(index) = buffer_addresses.iter().position(|&ptr| ptr == filled_ptr) {
                assert_eq!(
                    index,
                    cycle % buffer_addresses.len(),
                    "buffers must alternate between the same two preallocated allocations on cycle {cycle}"
                );
            } else {
                // At most the callback queue and the drained buffer may ever
                // be distinct allocations; any new address means a swap
                // allocated or replaced a zero-capacity buffer.
                assert!(
                    buffer_addresses.len() < 2,
                    "unexpected third buffer allocation on cycle {cycle}: {buffer_addresses:?} vs {filled_ptr:#x}"
                );
                buffer_addresses.push(filled_ptr);
            }
            assert_eq!(
                state.queue.lock().unwrap().capacity(),
                queue_capacity,
                "callback queue capacity changed on cycle {cycle}"
            );
            assert_eq!(
                drained.capacity(),
                drained_capacity,
                "drain buffer capacity changed on cycle {cycle}"
            );
            assert_eq!(state.dropped_frames.load(Ordering::Relaxed), 0);
            drained.clear();
        }
        assert_eq!(buffer_addresses.len(), 2);
    }

    #[test]
    fn nonfatal_stream_events_are_ignored() {
        assert!(describe_stream_error(&cpal::Error::from(ErrorKind::Xrun)).is_none());
        assert!(describe_stream_error(&cpal::Error::from(ErrorKind::DeviceChanged)).is_none());
        assert!(describe_stream_error(&cpal::Error::from(ErrorKind::RealtimeDenied)).is_none());
        assert!(describe_stream_error(&cpal::Error::from(ErrorKind::PermissionDenied)).is_some());
        assert!(describe_stream_error(&cpal::Error::from(ErrorKind::DeviceNotAvailable)).is_some());
    }
}

/// Entry point used by [`super::start_with`] on macOS and Windows.
pub(super) fn start_with_native(config: CaptureConfig) -> Result<Recording> {
    if config.max_duration.is_zero() {
        bail!("maximum recording duration must be greater than zero");
    }
    if config.tick.is_zero() {
        bail!("capture polling interval must be greater than zero");
    }
    if config.recorder.is_some() {
        bail!("custom recorder overrides are not supported by native microphone capture");
    }

    let workspace = Workspace::create()?;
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
    let (init_tx, init_rx) = mpsc::sync_channel::<std::result::Result<(), String>>(1);
    let worker_shared = Arc::clone(&shared);
    let worker_config = config.clone();
    let raw_path = workspace.raw_path.clone();

    let worker = thread::Builder::new()
        .name("aero-capture".into())
        .spawn(move || {
            let report = run_native_capture(
                raw_path,
                init_tx,
                control_rx,
                Arc::clone(&worker_shared),
                worker_config,
            );
            {
                let mut state = lock_state(&worker_shared);
                state.finished = true;
                state.elapsed = report.elapsed.min(worker_shared.max_duration);
            }
            let _ = done_tx.send(report);
        })
        .context("failed to start capture worker thread")?;

    let init_timeout = config.stop_timeout.saturating_add(Duration::from_secs(2));
    match init_rx.recv_timeout(init_timeout) {
        Ok(Ok(())) => Ok(Recording {
            shared,
            workspace: Some(workspace),
            control: Some(control_tx),
            done_rx: Some(done_rx),
            worker: Some(worker),
            min_duration: config.min_duration,
            stop_timeout: config.stop_timeout,
        }),
        Ok(Err(message)) => {
            shared.stop.store(true, Ordering::SeqCst);
            let _ = control_tx.send(());
            // The worker sends its startup error just before exiting; wait for
            // it to close files so workspace cleanup also works on Windows.
            let _ = done_rx.recv_timeout(config.stop_timeout);
            let _ = join_thread_bounded(
                worker,
                Instant::now() + THREAD_FINISH_GRACE,
                "aero-capture-reaper",
            );
            bail!("{message}");
        }
        Err(RecvTimeoutError::Timeout) => {
            shared.stop.store(true, Ordering::SeqCst);
            let _ = control_tx.send(());
            let joined = match done_rx.recv_timeout(config.stop_timeout) {
                Ok(_) | Err(RecvTimeoutError::Disconnected) => true,
                Err(RecvTimeoutError::Timeout) => matches!(
                    done_rx.recv_timeout(super::SHUTDOWN_ESCALATION_GRACE),
                    Ok(_) | Err(RecvTimeoutError::Disconnected)
                ),
            };
            if joined {
                let _ = join_thread_bounded(
                    worker,
                    Instant::now() + THREAD_FINISH_GRACE,
                    "aero-capture-reaper",
                );
            } else {
                // The OS device-open call is not interruptible. The worker
                // checks the stop flag immediately after it returns and drops
                // any opened stream before touching the workspace, so retain
                // reaping responsibility off-thread instead of blocking here.
                retain_thread_reap(worker, "aero-capture-reaper");
            }
            bail!(
                "timed out starting microphone capture after {} ms",
                init_timeout.as_millis()
            );
        }
        Err(RecvTimeoutError::Disconnected) => {
            let _ = join_thread_bounded(
                worker,
                Instant::now() + THREAD_FINISH_GRACE,
                "aero-capture-reaper",
            );
            bail!("audio capture worker stopped before the microphone stream started");
        }
    }
}
