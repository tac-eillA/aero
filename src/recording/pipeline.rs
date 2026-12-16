//! Platform-neutral audio conversion for native microphone capture.
//!
//! Native backends (CoreAudio on macOS, WASAPI on Windows) deliver whatever
//! sample format, channel layout and sample rate the default input device
//! prefers. This module converts those streams into the canonical mono
//! 16 kHz / 16-bit PCM format expected by [`super::Clip`], using a band-limited
//! sinc resampler so downsampling does not alias high frequencies back into
//! the speech band. It contains no OS-specific code and is unit tested on
//! every platform.

use std::collections::VecDeque;

use anyhow::{Result, anyhow, bail};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{
    Async, FixedAsync, Resampler, SincInterpolationParameters, SincInterpolationType,
    WindowFunction,
};

use super::{BYTES_PER_SAMPLE, RECENT_SAMPLES, SAMPLE_RATE, compute_level};

/// Fixed input chunk size for the streaming resampler (in native-rate frames).
const RESAMPLE_CHUNK_FRAMES: usize = 1024;

/// Normalize any finite floating-point sample into `-1.0..=1.0`.
///
/// NaNs and infinities are treated as silence so a misbehaving driver cannot
/// poison the resampler or the level meter.
pub(crate) fn clamp_sample(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// Convert a normalized floating-point sample to signed 16-bit PCM with
/// saturation instead of wrapping, preventing clipping distortion.
pub(crate) fn quantize_sample(value: f32) -> i16 {
    if !value.is_finite() {
        return 0;
    }
    if value >= 1.0 {
        i16::MAX
    } else if value <= -1.0 {
        i16::MIN
    } else {
        (value * 32768.0)
            .round()
            .clamp(i16::MIN as f32, i16::MAX as f32) as i16
    }
}

/// Conversion from a native device sample type to a normalized float.
pub(crate) trait SampleToF32: Copy {
    fn to_f32(self) -> f32;
}

impl SampleToF32 for i8 {
    #[inline]
    fn to_f32(self) -> f32 {
        self as f32 / 128.0
    }
}

impl SampleToF32 for i16 {
    #[inline]
    fn to_f32(self) -> f32 {
        self as f32 / 32768.0
    }
}

impl SampleToF32 for i32 {
    #[inline]
    fn to_f32(self) -> f32 {
        (self as f64 / 2_147_483_648.0) as f32
    }
}

impl SampleToF32 for i64 {
    #[inline]
    fn to_f32(self) -> f32 {
        (self as f64 / 9_223_372_036_854_775_808.0) as f32
    }
}

impl SampleToF32 for u8 {
    #[inline]
    fn to_f32(self) -> f32 {
        (self as f32 - 128.0) / 128.0
    }
}

impl SampleToF32 for u16 {
    #[inline]
    fn to_f32(self) -> f32 {
        (self as f32 - 32768.0) / 32768.0
    }
}

impl SampleToF32 for u32 {
    #[inline]
    fn to_f32(self) -> f32 {
        ((self as f64 - 2_147_483_648.0) / 2_147_483_648.0) as f32
    }
}

impl SampleToF32 for u64 {
    #[inline]
    fn to_f32(self) -> f32 {
        ((self as f64 - 9_223_372_036_854_775_808.0) / 9_223_372_036_854_775_808.0) as f32
    }
}

impl SampleToF32 for f32 {
    #[inline]
    fn to_f32(self) -> f32 {
        clamp_sample(self)
    }
}

impl SampleToF32 for f64 {
    #[inline]
    fn to_f32(self) -> f32 {
        clamp_sample(self as f32)
    }
}

/// Downmix interleaved frames of any supported sample type to mono floats,
/// appending them to `queue` while never exceeding `capacity_frames`.
///
/// Returns the number of mono frames that were dropped because the queue was
/// full. The audio callback never blocks on the consumer.
pub(crate) fn append_downmixed<T: SampleToF32>(
    input: &[T],
    channels: usize,
    queue: &mut VecDeque<f32>,
    capacity_frames: usize,
) -> usize {
    if channels == 0 || input.is_empty() {
        return 0;
    }
    let frames = input.len() / channels;
    if frames == 0 {
        return 0;
    }
    let mut dropped = 0usize;
    for frame in 0..frames {
        if queue.len() >= capacity_frames {
            dropped += frames - frame;
            break;
        }
        let base = frame * channels;
        let mut sum = 0.0f64;
        for channel in 0..channels {
            sum += input[base + channel].to_f32() as f64;
        }
        queue.push_back(clamp_sample((sum / channels as f64) as f32));
    }
    dropped
}

/// Bounded 16 kHz mono s16 accumulator used by native capture.
///
/// The accumulator owns the duration/byte cap and running audio statistics so
/// the capture owner can remain responsive while disk writes happen on a
/// separate writer thread. Samples below the cap are always encoded; reaching
/// the cap only truncates samples beyond the configured recording limit.
pub(crate) struct PcmAccumulator {
    max_bytes: u64,
    total_bytes: u64,
    total_samples: u64,
    sum_squares: f64,
    peak_abs: u32,
    recent: VecDeque<i16>,
}

impl PcmAccumulator {
    pub(crate) fn new(max_bytes: u64) -> Self {
        Self {
            max_bytes,
            total_bytes: 0,
            total_samples: 0,
            sum_squares: 0.0,
            peak_abs: 0,
            recent: VecDeque::with_capacity(RECENT_SAMPLES),
        }
    }

    /// Encode as many samples as fit under the byte cap into little-endian PCM.
    ///
    /// Returns the encoded bytes and whether the cap was reached. Below the cap
    /// no samples are silently dropped; callers must write every returned byte.
    pub(crate) fn push(&mut self, samples: &[i16]) -> (Vec<u8>, bool) {
        let remaining_samples =
            self.max_bytes.saturating_sub(self.total_bytes) / BYTES_PER_SAMPLE as u64;
        let take = samples.len().min(remaining_samples as usize);
        if take == 0 {
            return (Vec::new(), self.total_bytes >= self.max_bytes);
        }
        let mut bytes = Vec::with_capacity(take * BYTES_PER_SAMPLE);
        for &sample in &samples[..take] {
            bytes.extend_from_slice(&sample.to_le_bytes());
            self.total_samples += 1;
            let value = sample as f64;
            self.sum_squares += value * value;
            self.peak_abs = self.peak_abs.max((sample as i32).unsigned_abs());
            if self.recent.len() == RECENT_SAMPLES {
                self.recent.pop_front();
            }
            self.recent.push_back(sample);
        }
        self.total_bytes += bytes.len() as u64;
        let cap_reached = self.total_bytes >= self.max_bytes || take < samples.len();
        (bytes, cap_reached)
    }

    pub(crate) fn level(&self) -> f32 {
        compute_level(&self.recent)
    }

    pub(crate) fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub(crate) fn total_samples(&self) -> u64 {
        self.total_samples
    }

    pub(crate) fn sum_squares(&self) -> f64 {
        self.sum_squares
    }

    pub(crate) fn peak_abs(&self) -> u32 {
        self.peak_abs
    }
}

/// Streaming mono converter from a native input rate to 16 kHz s16le PCM.
pub(crate) struct MonoResampler {
    input_rate: u32,
    mode: Mode,
    total_input_frames: u64,
    emitted_frames: u64,
}

enum Mode {
    Passthrough,
    Sinc(Box<SincState>),
}

struct SincState {
    resampler: Async<f32>,
    pending: Vec<f32>,
    input_buf: Vec<f32>,
    output_buf: Vec<f32>,
    delay_remaining: usize,
}

impl MonoResampler {
    /// Build a converter for input samples at `input_rate` Hz.
    pub(crate) fn new(input_rate: u32) -> Result<Self> {
        if input_rate == 0 {
            bail!("microphone input sample rate is invalid (0 Hz)");
        }
        let mode = if input_rate == SAMPLE_RATE {
            Mode::Passthrough
        } else {
            let ratio = SAMPLE_RATE as f64 / input_rate as f64;
            let params = SincInterpolationParameters {
                sinc_len: 256,
                window: WindowFunction::BlackmanHarris2,
                oversampling_factor: 128,
                interpolation: SincInterpolationType::Cubic,
                ..SincInterpolationParameters::default()
            };
            let resampler = Async::<f32>::new_sinc(
                ratio,
                1.0,
                &params,
                RESAMPLE_CHUNK_FRAMES,
                1,
                FixedAsync::Input,
            )
            .map_err(|err| {
                anyhow!(
                    "failed to initialize audio resampler ({input_rate} Hz -> {SAMPLE_RATE} Hz): {err}"
                )
            })?;
            let delay_remaining = resampler.output_delay();
            let input_capacity = resampler.input_frames_max().max(RESAMPLE_CHUNK_FRAMES);
            let output_capacity = resampler.output_frames_max().max(1);
            Mode::Sinc(Box::new(SincState {
                resampler,
                pending: Vec::with_capacity(input_capacity.saturating_mul(2)),
                input_buf: Vec::with_capacity(input_capacity),
                output_buf: vec![0.0; output_capacity],
                delay_remaining,
            }))
        };
        Ok(Self {
            input_rate,
            mode,
            total_input_frames: 0,
            emitted_frames: 0,
        })
    }

    fn expected_output_frames(&self) -> u64 {
        if self.input_rate == SAMPLE_RATE {
            return self.total_input_frames;
        }
        let numerator = self.total_input_frames as u128 * SAMPLE_RATE as u128;
        let denominator = self.input_rate as u128;
        numerator.div_ceil(denominator).min(u64::MAX as u128) as u64
    }

    /// Feed mono f32 frames at the native rate and append resampled 16 kHz
    /// s16 samples to `out`.
    pub(crate) fn push(&mut self, samples: &[f32], out: &mut Vec<i16>) -> Result<()> {
        if samples.is_empty() {
            return Ok(());
        }
        self.total_input_frames = self.total_input_frames.saturating_add(samples.len() as u64);
        let produced = match &mut self.mode {
            Mode::Passthrough => {
                out.reserve(samples.len());
                for &sample in samples {
                    out.push(quantize_sample(sample));
                }
                samples.len()
            }
            Mode::Sinc(state) => {
                state
                    .pending
                    .extend(samples.iter().map(|&sample| clamp_sample(sample)));
                state.process_available(out)?
            }
        };
        self.emitted_frames = self.emitted_frames.saturating_add(produced as u64);
        Ok(())
    }

    /// Flush buffered resampler input and filter delay, appending the final
    /// 16 kHz s16 samples to `out`. The emitted length matches the captured
    /// input duration (rounded up to the nearest output frame).
    pub(crate) fn finish(&mut self, out: &mut Vec<i16>) -> Result<()> {
        let expected = self.expected_output_frames();
        let Mode::Sinc(state) = &mut self.mode else {
            return Ok(());
        };

        let produced = state.process_available(out)?;
        self.emitted_frames = self.emitted_frames.saturating_add(produced as u64);

        if !state.pending.is_empty() {
            let needed = state.resampler.input_frames_next();
            state.input_buf.clear();
            let take = state.pending.len().min(needed);
            state.input_buf.extend_from_slice(&state.pending[..take]);
            if state.input_buf.len() < needed {
                state.input_buf.resize(needed, 0.0);
            }
            state.pending.clear();
            let remaining = expected.saturating_sub(self.emitted_frames);
            let remaining = usize::try_from(remaining).unwrap_or(usize::MAX);
            let produced = state.process_current(out, remaining)?;
            self.emitted_frames = self.emitted_frames.saturating_add(produced as u64);
        }

        let mut guard = 0usize;
        while self.emitted_frames < expected {
            let remaining = expected - self.emitted_frames;
            let remaining = usize::try_from(remaining).unwrap_or(usize::MAX);
            let needed = state.resampler.input_frames_next();
            state.input_buf.clear();
            state.input_buf.resize(needed, 0.0);
            let produced = state.process_current(out, remaining)?;
            self.emitted_frames = self.emitted_frames.saturating_add(produced as u64);
            guard += 1;
            if guard > 4096 {
                bail!("audio resampler did not finish flushing buffered audio");
            }
        }
        Ok(())
    }
}

impl SincState {
    fn process_available(&mut self, out: &mut Vec<i16>) -> Result<usize> {
        let mut produced = 0usize;
        loop {
            let needed = self.resampler.input_frames_next();
            if self.pending.len() < needed {
                break;
            }
            self.input_buf.clear();
            self.input_buf.extend(self.pending.drain(..needed));
            produced += self.process_current(out, usize::MAX)?;
        }
        Ok(produced)
    }

    fn process_current(&mut self, out: &mut Vec<i16>, limit: usize) -> Result<usize> {
        let input_frames = self.input_buf.len();
        let output_next = self.resampler.output_frames_next();
        if self.output_buf.len() < output_next {
            self.output_buf.resize(output_next, 0.0);
        }
        let (consumed, written) = {
            let input_adapter = InterleavedSlice::new(&self.input_buf, 1, input_frames)
                .map_err(|err| anyhow!("invalid resampler input buffer: {err}"))?;
            let mut output_adapter =
                InterleavedSlice::new_mut(&mut self.output_buf, 1, output_next)
                    .map_err(|err| anyhow!("invalid resampler output buffer: {err}"))?;
            self.resampler
                .process_into_buffer(&input_adapter, &mut output_adapter, None)
                .map_err(|err| anyhow!("audio resampling failed: {err}"))?
        };
        if consumed != input_frames {
            bail!("audio resampler consumed {consumed} of {input_frames} input frames");
        }
        let written = written.min(output_next);
        let skip = self.delay_remaining.min(written);
        self.delay_remaining -= skip;
        let mut emitted = 0usize;
        for &sample in &self.output_buf[skip..written] {
            if emitted >= limit {
                break;
            }
            out.push(quantize_sample(sample));
            emitted += 1;
        }
        Ok(emitted)
    }
}
