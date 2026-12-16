//! Dictation and graph preview panel (`Dictate`).
//!
//! A self-contained GPUI entity that turns speech (or a typed/imported
//! transcript) into a reviewed graph preview:
//!
//! 1. **Capture** — explicit Start/Stop microphone recording with a live input
//!    meter and time limit (never started automatically), or import a
//!    compatible 16 kHz mono 16-bit PCM WAV through the native async dialog.
//! 2. **Transcript** — always-editable multiline field. Audio is transcribed
//!    locally on a worker thread with progress and cancellable failures.
//! 3. **Preview** — Generate graph sends only the reviewed transcript to the
//!    selected model in a read-only isolated run, streams activity, then parses
//!    the reply into a node/connection preview. Nothing is applied until the
//!    user chooses Append (default) or explicitly Replace and presses Apply.
//!
//! Every blocking operation runs off the UI thread and is cancelled through
//! `Arc<AtomicBool>` flags; dropping or closing the panel cancels recordings,
//! installs, transcriptions, and model runs. The entity emits exactly one of
//! [`DictateEvent::Apply`] (the full merged graph for a single undoable edit)
//! or [`DictateEvent::Close`].

mod jobs;
mod logic;
mod view;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

use aero::proposal;
use aero::recording::{Clip, Recording};
use anyhow::anyhow;
use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, IntoElement, Render, ScrollHandle,
    Subscription, Task, Window, point, px,
};
use gpui_component::input::{InputEvent, InputState};

use crate::agent::{LocalConfig, Model};
use crate::graph::Graph;

use jobs::{JobSlot, ProposalJob, ProposalMessage};
use logic::{ApplyMode, Failure, WavInfo};

/// Synchronously cancel and bounded-drain every tracked Dictate worker
/// (including dismissed panels' jobs) for application exit. Returns true when
/// all workers finished before the deadline.
pub fn shutdown_for_exit(timeout: Duration, permanent: bool) -> bool {
    jobs::shutdown_jobs_for_exit(timeout, permanent)
}

/// Ticker cadence for the live meter and job polling (~28 fps).
const TICK_INTERVAL: Duration = Duration::from_millis(36);
/// Maximum proposal messages applied per ticker step.
const PROPOSAL_POLL_MAX_EVENTS: usize = 256;
/// Maximum proposal message payload bytes applied per ticker step (a single
/// larger activity message is still applied whole).
const PROPOSAL_POLL_MAX_BYTES: usize = 128 * 1024;
/// Two Escape presses within this window discard the draft and close.
const ESCAPE_ARM_WINDOW: Duration = Duration::from_secs(3);

fn proposal_poll_budget_reached(processed_events: usize, processed_bytes: usize) -> bool {
    processed_events >= PROPOSAL_POLL_MAX_EVENTS
        || (processed_events > 0 && processed_bytes >= PROPOSAL_POLL_MAX_BYTES)
}

/// Result of the Dictate panel.
pub enum DictateEvent {
    /// Apply this complete graph as one undoable edit, then close the panel.
    Apply(crate::graph::Graph),
    /// Close or Cancel was pressed; the graph is untouched.
    Close,
}

/// The single foreground stage. Background speech status/install jobs run
/// alongside `Editing` and `Reviewing`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// Transcript is editable; no capture or model job is running.
    Editing,
    /// `recording::start` is running on a worker thread.
    StartingMic,
    /// Microphone is live and the meter is ticking.
    Recording,
    /// `Recording::stop` is finalizing the WAV on a worker thread.
    StoppingMic,
    /// Native WAV import dialog is open.
    Importing,
    /// Imported WAV header is being validated on a worker thread.
    ValidatingWav,
    /// Local speech-to-text is running on a worker thread.
    Transcribing,
    /// Model proposal run is streaming on a worker thread.
    Generating,
    /// A parsed proposal is available for review.
    Reviewing,
}

/// State of the on-device speech engine check.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SpeechState {
    /// `speech::status()` is running on a worker thread.
    Checking,
    /// Engine is ready; holds the backend name reported by `speech::status`.
    Ready(String),
    /// Model or engine is unavailable; holds the actionable status error.
    NotReady(String),
}

/// Audio waiting for (or undergoing) transcription. A recorded take owns its
/// temporary WAV through [`Clip`], so the file is deleted when the source is
/// replaced, cleared, or the panel drops.
#[derive(Debug)]
enum AudioSource {
    Clip {
        clip: Arc<Clip>,
        seconds: f64,
    },
    Imported {
        path: PathBuf,
        name: String,
        info: WavInfo,
    },
}

impl AudioSource {
    fn path(&self) -> &Path {
        match self {
            AudioSource::Clip { clip, .. } => clip.path(),
            AudioSource::Imported { path, .. } => path,
        }
    }

    fn title(&self) -> String {
        match self {
            AudioSource::Clip { .. } => "Microphone take".to_string(),
            AudioSource::Imported { name, .. } => name.clone(),
        }
    }

    fn detail(&self) -> String {
        match self {
            AudioSource::Clip { seconds, .. } => {
                format!(
                    "{} · {}",
                    logic::fmt_clock(*seconds),
                    logic::CANONICAL_FORMAT_LABEL
                )
            }
            AudioSource::Imported { info, .. } => info.summary(),
        }
    }
}

struct WavJob {
    path: PathBuf,
    slot: JobSlot<Result<WavInfo, String>>,
}

/// Dictation + preview panel. See the module docs for the workflow.
pub struct Dictate {
    // Target configuration, fixed for the lifetime of the panel.
    model: Model,
    local: LocalConfig,
    existing: Graph,

    // Controls.
    transcript_input: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
    review_scroll: ScrollHandle,

    // Foreground stage and ticker.
    stage: Stage,
    stage_started: Instant,
    ticker: Option<Task<()>>,

    // Capture.
    recording: Option<Recording>,
    mic_start_job: Option<JobSlot<anyhow::Result<Recording>>>,
    mic_stop_job: Option<JobSlot<anyhow::Result<Clip>>>,
    wav_job: Option<WavJob>,
    audio: Option<AudioSource>,
    import_seq: u64,
    auto_transcribe: bool,
    level: f32,
    peak: f32,
    last_elapsed: Duration,

    // Local speech backend.
    speech: SpeechState,
    status_job: Option<JobSlot<Result<String, String>>>,
    status_started: Option<Instant>,
    provision_job: Option<JobSlot<Result<(), String>>>,
    provision_started: Option<Instant>,
    /// A cancel was requested; the job stays owned until its worker exits so
    /// overlapping downloads can never start.
    provision_cancelling: bool,
    speech_error: Option<String>,

    // Transcription.
    transcribe_job: Option<JobSlot<Result<String, String>>>,
    /// Transcript as it stood when transcription started, so edits typed while
    /// waiting are appended to instead of overwritten.
    transcribe_base: String,
    audio_failure: Option<Failure>,

    // Preview / model run.
    proposal_job: Option<ProposalJob>,
    proposal: Option<Graph>,
    /// Exact trimmed transcript the current preview was generated from.
    proposed_for: String,
    apply_mode: ApplyMode,
    apply_error: Option<String>,
    proposal_failure: Option<Failure>,
    applied: bool,

    notice: Option<String>,
    escape_armed_at: Option<Instant>,
}

impl EventEmitter<DictateEvent> for Dictate {}

impl Dictate {
    /// Create the panel for the active `model`/`local` settings and the graph
    /// snapshot it will append to or replace. The speech engine check and an
    /// empty transcript field are ready immediately; no recording, install, or
    /// inference starts without an explicit click.
    pub fn new(
        model: Model,
        local: LocalConfig,
        existing: Graph,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let transcript_input = cx.new(|cx| {
            InputState::new(window, cx)
                .multi_line(true)
                .placeholder(view::TRANSCRIPT_PLACEHOLDER)
        });

        let mut this = Self {
            model,
            local,
            existing,
            transcript_input: transcript_input.clone(),
            _subscriptions: Vec::new(),
            review_scroll: ScrollHandle::new(),
            stage: Stage::Editing,
            stage_started: Instant::now(),
            ticker: None,
            recording: None,
            mic_start_job: None,
            mic_stop_job: None,
            wav_job: None,
            audio: None,
            import_seq: 0,
            auto_transcribe: false,
            level: 0.0,
            peak: 0.0,
            last_elapsed: Duration::ZERO,
            speech: SpeechState::Checking,
            status_job: None,
            status_started: None,
            provision_job: None,
            provision_started: None,
            provision_cancelling: false,
            speech_error: None,
            transcribe_job: None,
            transcribe_base: String::new(),
            audio_failure: None,
            proposal_job: None,
            proposal: None,
            proposed_for: String::new(),
            apply_mode: ApplyMode::Append,
            apply_error: None,
            proposal_failure: None,
            applied: false,
            notice: None,
            escape_armed_at: None,
        };

        let sub = cx.subscribe(
            &transcript_input,
            |this, _input, event: &InputEvent, cx| match event {
                InputEvent::Change => this.on_transcript_changed(cx),
                InputEvent::Focus | InputEvent::Blur => cx.notify(),
                InputEvent::PressEnter { .. } => {}
            },
        );
        this._subscriptions.push(sub);

        transcript_input.update(cx, |input, cx| input.focus(window, cx));
        this.start_status_check(window, cx);
        cx.notify();
        this
    }

    /// Re-enable the panel after the parent refused an Apply (for example
    /// because the graph changed while Dictate was open, or the window went
    /// away). Keeps the reviewed preview and transcript so the user can retry,
    /// regenerate, or close normally instead of being stuck on "Applied".
    pub fn reject_apply(&mut self, reason: impl Into<String>, cx: &mut Context<Self>) {
        if !self.applied {
            return;
        }
        self.applied = false;
        self.apply_error = Some(reason.into());
        self.escape_armed_at = None;
        if self.proposal.is_none() {
            self.set_stage(Stage::Editing);
        }
        cx.notify();
    }

    /// Route an Escape event through the panel's own guard: cancel in-flight
    /// work first, close immediately when there is nothing to lose, otherwise
    /// require a second Escape. Never closes while a job is running and never
    /// discards a draft on a single keypress. Called from both the focused
    /// input's propagated `Input::Escape` action and the app-level
    /// `EscapeShortcut` binding; it always stops propagation so one keypress
    /// runs the state machine exactly once.
    pub fn handle_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        self.on_escape(window, cx);
    }

    // -----------------------------------------------------------------------
    // Small state helpers
    // -----------------------------------------------------------------------

    fn transcript(&self, cx: &App) -> String {
        self.transcript_input.read(cx).value().to_string()
    }

    fn is_proposal_fresh(&self, cx: &App) -> bool {
        self.proposal.is_some() && logic::is_fresh(&self.transcript(cx), &self.proposed_for)
    }

    fn can_capture(&self) -> bool {
        matches!(self.stage, Stage::Editing | Stage::Reviewing) && !self.applied
    }

    fn set_stage(&mut self, stage: Stage) {
        self.stage = stage;
        self.stage_started = Instant::now();
    }

    fn set_notice(&mut self, notice: impl Into<String>) {
        self.notice = Some(notice.into());
    }

    fn reset_review_scroll(&mut self) {
        self.review_scroll.set_offset(point(px(0.), px(0.)));
    }

    fn needs_tick(&self) -> bool {
        let busy_stage = !matches!(
            self.stage,
            Stage::Editing | Stage::Reviewing | Stage::Importing
        );
        busy_stage
            || self.status_job.is_some()
            || self.provision_job.is_some()
            || self.escape_armed_at.is_some()
    }

    /// Keep a single foreground ticker alive while any job, live meter, or
    /// Escape arm needs periodic polling.
    fn ensure_ticker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ticker.is_some() || !self.needs_tick() {
            return;
        }
        self.ticker = Some(cx.spawn_in(window, async move |weak, cx| {
            loop {
                cx.background_executor().timer(TICK_INTERVAL).await;
                let keep = weak
                    .update_in(cx, |this, window, cx| this.tick(window, cx))
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        }));
    }

    /// Replace the transcript programmatically (after local transcription) and
    /// leave the caret at the end so continued typing appends naturally.
    fn set_transcript_value(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let line = text.matches('\n').count() as u32;
        let character = text.rsplit('\n').next().unwrap_or("").chars().count() as u32;
        self.transcript_input.update(cx, |input, cx| {
            input.set_value(text, window, cx);
            input.set_cursor_position(
                gpui_component::input::Position::new(line, character),
                window,
                cx,
            );
            input.focus(window, cx);
        });
    }

    /// Cancel every in-flight worker and start microphone cleanup. Safe to
    /// call more than once; invoked before emitting Close/Apply and on drop.
    fn shutdown_work(&mut self) {
        self.shutdown_work_inner(false);
    }

    fn shutdown_work_inner(&mut self, sync_recording: bool) {
        if let Some(recording) = self.recording.take() {
            if sync_recording {
                recording.cancel();
            } else {
                jobs::cancel_recording_async(recording);
            }
        }
        if let Some(slot) = self.mic_start_job.take() {
            slot.cancel();
        }
        if let Some(slot) = self.mic_stop_job.take() {
            slot.cancel();
        }
        if let Some(job) = self.wav_job.take() {
            job.slot.cancel();
        }
        if let Some(slot) = self.transcribe_job.take() {
            slot.cancel();
        }
        if let Some(slot) = self.status_job.take() {
            slot.cancel();
        }
        if let Some(slot) = self.provision_job.take() {
            slot.cancel();
        }
        if let Some(job) = self.proposal_job.take() {
            job.cancel();
        }
        self.ticker = None;
        self.status_started = None;
        self.provision_started = None;
        self.provision_cancelling = false;
        self.auto_transcribe = false;
        self.level = 0.0;
        self.peak = 0.0;
    }

    fn close_and_emit(&mut self, cx: &mut Context<Self>) {
        // Once Apply has been emitted the parent is closing the panel; never
        // race it with a Close event.
        if self.applied {
            return;
        }
        self.shutdown_work();
        cx.emit(DictateEvent::Close);
    }

    // -----------------------------------------------------------------------
    // Local speech backend
    // -----------------------------------------------------------------------

    fn start_status_check(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.status_job.is_some() {
            return;
        }
        self.speech = SpeechState::Checking;
        match jobs::spawn_speech_status() {
            Ok(slot) => {
                self.status_job = Some(slot);
                self.status_started = Some(Instant::now());
                self.ensure_ticker(window, cx);
            }
            Err(err) => {
                self.speech =
                    SpeechState::NotReady(format!("Couldn't start the local speech check: {err}"));
                self.status_started = None;
            }
        }
        cx.notify();
    }

    fn recheck_speech(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.provision_job.is_some() || self.status_job.is_some() {
            return;
        }
        self.speech_error = None;
        self.start_status_check(window, cx);
    }

    fn provision_speech(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.provision_job.is_some() || self.status_job.is_some() {
            return;
        }
        self.speech_error = None;
        self.notice = None;
        self.escape_armed_at = None;
        self.provision_cancelling = false;
        match jobs::spawn_speech_provision() {
            Ok(slot) => {
                self.provision_job = Some(slot);
                self.provision_started = Some(Instant::now());
                self.ensure_ticker(window, cx);
            }
            Err(err) => {
                self.speech_error =
                    Some(format!("Couldn't start the speech model download: {err}"));
            }
        }
        cx.notify();
    }

    /// Request cancellation of the model download. The job (and its channel)
    /// stays owned in `provision_job` with `provision_cancelling` set until the
    /// worker actually exits, so the panel shows a cancelling state, hides the
    /// Download action, and can never start a second overlapping install.
    fn cancel_provision(&mut self, cx: &mut Context<Self>) {
        let Some(slot) = &self.provision_job else {
            return;
        };
        if self.provision_cancelling {
            return;
        }
        slot.cancel();
        self.provision_cancelling = true;
        self.speech_error = None;
        self.notice = None;
        self.escape_armed_at = None;
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // Capture: microphone and WAV import
    // -----------------------------------------------------------------------

    /// Clear the previous preview and audio when starting a new capture.
    fn reset_for_new_audio(&mut self) {
        self.proposal = None;
        self.proposed_for.clear();
        self.proposal_failure = None;
        self.apply_error = None;
        self.apply_mode = ApplyMode::Append;
        self.audio = None;
        self.audio_failure = None;
        self.auto_transcribe = false;
        self.notice = None;
        self.escape_armed_at = None;
        self.level = 0.0;
        self.peak = 0.0;
        self.last_elapsed = Duration::ZERO;
        self.reset_review_scroll();
    }

    fn start_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_capture() {
            return;
        }
        self.reset_for_new_audio();
        self.set_stage(Stage::Editing);
        match jobs::spawn_mic_start() {
            Ok(slot) => {
                self.mic_start_job = Some(slot);
                self.set_stage(Stage::StartingMic);
            }
            Err(err) => {
                self.audio_failure = Some(Failure::new(
                    "Couldn't start the microphone",
                    "A background recorder thread could not start. Close a few apps and try again, or import a WAV or type the transcript below.",
                    Some(err.to_string()),
                ));
            }
        }
        self.ensure_ticker(window, cx);
        cx.notify();
    }

    fn stop_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.stage != Stage::Recording {
            return;
        }
        let Some(recording) = self.recording.take() else {
            self.set_stage(Stage::Editing);
            return;
        };
        self.level = 0.0;
        self.peak = 0.0;
        match jobs::spawn_mic_stop(recording) {
            Ok(slot) => {
                self.mic_stop_job = Some(slot);
                self.set_stage(Stage::StoppingMic);
            }
            Err(err) => {
                self.set_stage(Stage::Editing);
                self.audio_failure = Some(Failure::new(
                    "Couldn't finish the recording",
                    "A background thread for finalizing the recording could not start. Record again, or import a WAV — you can also type the transcript below.",
                    Some(err.to_string()),
                ));
            }
        }
        self.ensure_ticker(window, cx);
        cx.notify();
    }

    fn import_wav(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_capture() {
            return;
        }
        self.reset_for_new_audio();
        self.import_seq = self.import_seq.wrapping_add(1);
        let seq = self.import_seq;
        self.set_stage(Stage::Importing);
        cx.spawn_in(window, async move |weak, cx| {
            let picked = rfd::AsyncFileDialog::new()
                .set_title("Import a WAV recording")
                .add_filter("WAV audio (16 kHz, mono, 16-bit PCM)", &["wav"])
                .pick_file()
                .await;
            let path = picked.map(|handle| handle.path().to_path_buf());
            let _ = weak.update_in(cx, |this, window, cx| {
                this.on_wav_picked(seq, path, window, cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn on_wav_picked(
        &mut self,
        seq: u64,
        path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if seq != self.import_seq || self.stage != Stage::Importing {
            return;
        }
        let Some(path) = path else {
            self.set_stage(Stage::Editing);
            self.set_notice("No WAV was imported.");
            cx.notify();
            return;
        };
        match jobs::spawn_wav_inspect(path.clone()) {
            Ok(slot) => {
                self.wav_job = Some(WavJob { path, slot });
                self.set_stage(Stage::ValidatingWav);
                self.ensure_ticker(window, cx);
            }
            Err(err) => {
                self.set_stage(Stage::Editing);
                self.audio_failure = Some(Failure::new(
                    "Couldn't check the WAV file",
                    "aero could not start a background check for this file. Check system resources, then import it again — or type the transcript below.",
                    Some(err.to_string()),
                ));
            }
        }
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // Local transcription
    // -----------------------------------------------------------------------

    /// Start local transcription for the held audio when the speech engine is
    /// ready. While the engine is still being checked this arms automatic
    /// transcription; when the model is missing it shows the download failure
    /// and keeps the audio for automatic retry after installation.
    fn begin_transcription(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.stage != Stage::Editing {
            return;
        }
        let Some(path) = self.audio.as_ref().map(|audio| audio.path().to_path_buf()) else {
            self.auto_transcribe = false;
            return;
        };
        self.notice = None;
        self.escape_armed_at = None;
        match &self.speech {
            SpeechState::Checking => {
                self.auto_transcribe = true;
                self.ensure_ticker(window, cx);
                cx.notify();
                return;
            }
            SpeechState::NotReady(detail) => {
                self.auto_transcribe = true;
                self.audio_failure = Some(logic::speech_not_ready_failure(detail));
                cx.notify();
                return;
            }
            SpeechState::Ready(_) => {}
        }

        self.auto_transcribe = false;
        self.audio_failure = None;
        // Keep a recorded clip alive in the worker until the speech process
        // has exited and been reaped, even if this panel drops it on cancel.
        let owner = match &self.audio {
            Some(AudioSource::Clip { clip, .. }) => Some(Arc::clone(clip)),
            _ => None,
        };
        match jobs::spawn_transcribe(path, owner) {
            Ok(slot) => {
                self.transcribe_job = Some(slot);
                self.set_stage(Stage::Transcribing);
            }
            Err(err) => {
                self.set_stage(Stage::Editing);
                self.audio_failure = Some(Failure::new(
                    "Couldn't start local transcription",
                    "A background transcription worker could not start. Close a few apps and try again, or type the transcript below.",
                    Some(err.to_string()),
                ));
            }
        }
        self.ensure_ticker(window, cx);
        cx.notify();
    }

    fn retry_transcription(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.stage != Stage::Editing || self.audio.is_none() || self.applied {
            return;
        }
        self.notice = None;
        self.escape_armed_at = None;
        self.begin_transcription(window, cx);
    }

    /// Cancel transcription immediately, discard the audio, and invalidate the
    /// worker's eventual result by dropping its channel.
    fn cancel_transcription(&mut self, cx: &mut Context<Self>) {
        if let Some(slot) = self.transcribe_job.take() {
            slot.cancel();
        }
        self.auto_transcribe = false;
        self.audio = None;
        self.audio_failure = None;
        self.set_stage(Stage::Editing);
        self.set_notice("Transcription cancelled — the audio was discarded. Record or import again, or type the transcript.");
        self.escape_armed_at = None;
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // Model proposal
    // -----------------------------------------------------------------------

    fn generate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.applied || !matches!(self.stage, Stage::Editing | Stage::Reviewing) {
            return;
        }
        let transcript = self.transcript(cx).trim().to_string();
        if transcript.is_empty() {
            self.set_notice(
                "Add a transcript first — record, import a WAV, or type the workflow below.",
            );
            self.escape_armed_at = None;
            cx.notify();
            return;
        }
        self.proposal = None;
        self.proposed_for.clear();
        self.proposal_failure = None;
        self.apply_error = None;
        self.apply_mode = ApplyMode::Append;
        self.notice = None;
        self.escape_armed_at = None;
        self.reset_review_scroll();
        match jobs::spawn_proposal(transcript, self.model.clone(), self.local.clone()) {
            Ok(job) => {
                self.proposal_job = Some(job);
                self.set_stage(Stage::Generating);
            }
            Err(err) => {
                self.set_stage(Stage::Editing);
                self.proposal_failure = Some(Failure::new(
                    "Couldn't start the model run",
                    "A background worker for the model run could not start. Close a few apps and try again.",
                    Some(err.to_string()),
                ));
            }
        }
        self.ensure_ticker(window, cx);
        cx.notify();
    }

    fn cancel_generation(&mut self, cx: &mut Context<Self>) {
        if let Some(job) = self.proposal_job.take() {
            job.cancel();
        }
        self.set_stage(Stage::Editing);
        self.set_notice("Generation cancelled — no preview was applied.");
        self.escape_armed_at = None;
        cx.notify();
    }

    /// Editing the transcript while a generation run is in flight cancels it
    /// immediately, so a stale reply can never arrive later or be applied.
    fn on_transcript_changed(&mut self, cx: &mut Context<Self>) {
        if self.stage == Stage::Generating {
            if let Some(job) = self.proposal_job.take() {
                job.cancel();
            }
            self.set_stage(Stage::Editing);
            self.escape_armed_at = None;
            self.set_notice("Transcript changed — the in-flight generation was cancelled so a stale preview can never be applied.");
        }
        cx.notify();
    }

    fn choose_mode(&mut self, mode: ApplyMode, cx: &mut Context<Self>) {
        if self.stage != Stage::Reviewing || self.applied || self.proposal.is_none() {
            return;
        }
        if self.apply_mode != mode {
            self.apply_mode = mode;
            self.apply_error = None;
            self.escape_armed_at = None;
            cx.notify();
        }
    }

    fn focus_transcript(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.transcript_input
            .update(cx, |input, cx| input.focus(window, cx));
        self.escape_armed_at = None;
        cx.notify();
    }

    /// Emit the full graph for a single undoable edit. Append preserves the
    /// existing graph via `proposal::merge`; Replace uses only the validated
    /// proposal. Re-checks freshness and stage at click time.
    fn apply(&mut self, cx: &mut Context<Self>) {
        if self.applied || self.stage != Stage::Reviewing {
            return;
        }
        let Some(proposed) = self.proposal.clone() else {
            return;
        };
        if !self.is_proposal_fresh(cx) {
            self.apply_error = Some(
                "The transcript changed after this preview was generated. Regenerate before applying."
                    .to_string(),
            );
            cx.notify();
            return;
        }
        let result = match self.apply_mode {
            ApplyMode::Append => {
                proposal::merge(&self.existing, &proposed).map_err(|err| format!("{err:#}"))
            }
            ApplyMode::Replace => proposed
                .validate()
                .map(|()| proposed.clone())
                .map_err(|err| format!("{err:#}")),
        };
        match result {
            Ok(graph) => {
                self.applied = true;
                self.apply_error = None;
                self.escape_armed_at = None;
                self.shutdown_work();
                cx.emit(DictateEvent::Apply(graph));
            }
            Err(err) => {
                self.apply_error = Some(format!("Couldn't apply the preview: {err}"));
            }
        }
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // Click / key dispatchers
    // -----------------------------------------------------------------------

    fn on_primary_capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.stage {
            Stage::Editing | Stage::Reviewing => self.start_recording(window, cx),
            Stage::Recording => self.stop_recording(window, cx),
            _ => {}
        }
    }

    fn on_secondary_capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.stage {
            Stage::Editing | Stage::Reviewing => self.import_wav(window, cx),
            Stage::StartingMic | Stage::Recording | Stage::StoppingMic | Stage::Importing => {
                self.cancel_active(window, cx);
            }
            _ => {}
        }
    }

    fn on_primary_action(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.stage {
            Stage::Generating => self.cancel_generation(cx),
            Stage::Transcribing => self.cancel_transcription(cx),
            Stage::Editing | Stage::Reviewing => self.generate(window, cx),
            _ => {}
        }
    }

    /// Cancel the active foreground operation without closing the panel.
    /// Returns `true` when something was cancelled.
    fn cancel_active(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match self.stage {
            Stage::StartingMic => {
                if let Some(slot) = self.mic_start_job.take() {
                    slot.cancel();
                }
                self.set_stage(Stage::Editing);
                self.set_notice("Microphone start cancelled — no recording was made.");
            }
            Stage::Recording => {
                if let Some(recording) = self.recording.take() {
                    jobs::cancel_recording_async(recording);
                }
                self.level = 0.0;
                self.peak = 0.0;
                self.last_elapsed = Duration::ZERO;
                self.set_stage(Stage::Editing);
                self.set_notice("Recording discarded — no audio was kept.");
            }
            Stage::StoppingMic => {
                if let Some(slot) = self.mic_stop_job.take() {
                    slot.cancel();
                }
                self.set_stage(Stage::Editing);
                self.set_notice("Recording discarded — no audio was kept.");
            }
            Stage::Importing => {
                self.import_seq = self.import_seq.wrapping_add(1);
                self.set_stage(Stage::Editing);
                self.set_notice("Import cancelled.");
            }
            Stage::ValidatingWav => {
                if let Some(job) = self.wav_job.take() {
                    job.slot.cancel();
                }
                self.set_stage(Stage::Editing);
                self.set_notice("Import cancelled.");
            }
            Stage::Transcribing => {
                self.cancel_transcription(cx);
                return true;
            }
            Stage::Generating => {
                self.cancel_generation(cx);
                return true;
            }
            Stage::Editing | Stage::Reviewing => return false,
        }
        self.escape_armed_at = None;
        self.ensure_ticker(window, cx);
        cx.notify();
        true
    }

    fn has_unsaved_work(&self, cx: &App) -> bool {
        !self.transcript(cx).trim().is_empty() || self.proposal.is_some() || self.audio.is_some()
    }

    /// Escape cancels whatever is in flight first. When idle it closes at once
    /// if there is nothing to lose; otherwise a second Escape within
    /// [`ESCAPE_ARM_WINDOW`] is required so a typo never discards a draft.
    fn on_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if self.applied {
            return;
        }
        if !matches!(self.stage, Stage::Editing | Stage::Reviewing) {
            self.cancel_active(window, cx);
            return;
        }
        // A running speech-model download is cancellable work too: Escape
        // requests cancellation first instead of closing out from under it.
        if self.provision_job.is_some() && !self.provision_cancelling {
            self.cancel_provision(cx);
            return;
        }
        if !self.has_unsaved_work(cx) {
            self.close_and_emit(cx);
            return;
        }
        let now = Instant::now();
        let armed = self
            .escape_armed_at
            .is_some_and(|at| now.duration_since(at) <= ESCAPE_ARM_WINDOW);
        if armed {
            self.escape_armed_at = None;
            self.close_and_emit(cx);
        } else {
            self.escape_armed_at = Some(now);
            self.ensure_ticker(window, cx);
            cx.notify();
        }
    }

    // -----------------------------------------------------------------------
    // Ticker: poll workers, advance the meter, expire transient state
    // -----------------------------------------------------------------------

    /// One ticker step. Returns `true` while another tick is still needed.
    fn tick(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let mut changed = false;
        changed |= self.poll_speech_status(window, cx);
        changed |= self.poll_provision(window, cx);
        changed |= self.poll_mic_start();
        changed |= self.update_recording(window, cx);
        changed |= self.poll_mic_stop(window, cx);
        changed |= self.poll_wav(window, cx);
        changed |= self.poll_transcription(window, cx);
        changed |= self.poll_proposal();

        if let Some(armed) = self.escape_armed_at
            && armed.elapsed() > ESCAPE_ARM_WINDOW
        {
            self.escape_armed_at = None;
            changed = true;
        }
        if changed {
            cx.notify();
        }
        let keep = self.needs_tick();
        if !keep {
            self.ticker = None;
        }
        keep
    }

    fn poll_speech_status(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let outcome = match &self.status_job {
            Some(slot) => match slot.rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => Some(Err(
                    "The speech engine check stopped unexpectedly. Press Recheck to try again."
                        .to_string(),
                )),
            },
            None => return false,
        };
        self.status_job = None;
        self.status_started = None;
        let Some(outcome) = outcome else {
            return false;
        };
        self.speech = match outcome {
            Ok(name) if !name.trim().is_empty() => SpeechState::Ready(name.trim().to_string()),
            Ok(_) => SpeechState::Ready("Local speech engine".to_string()),
            Err(detail) => SpeechState::NotReady(detail),
        };
        if self.auto_transcribe && self.audio.is_some() && self.stage == Stage::Editing {
            self.begin_transcription(window, cx);
        }
        true
    }

    fn poll_provision(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let outcome = match &self.provision_job {
            Some(slot) => match slot.rx.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => Err(
                    "The speech model installer stopped unexpectedly. Check your connection and disk space, then try again."
                        .to_string(),
                ),
            },
            None => return false,
        };
        let was_cancelling = self.provision_cancelling;
        self.provision_job = None;
        self.provision_started = None;
        self.provision_cancelling = false;
        match outcome {
            Ok(()) => {
                self.speech_error = None;
                self.set_notice(format!(
                    "Speech model installed ({}) — local transcription is ready.",
                    logic::MODEL_DOWNLOAD_SIZE
                ));
                self.start_status_check(window, cx);
            }
            Err(_) if was_cancelling => {
                // The worker has exited and cleaned up its temporary file.
                self.set_notice(format!(
                    "Speech model download cancelled — no model was installed. You can retry the {} download when ready, or type the transcript below.",
                    logic::MODEL_DOWNLOAD_SIZE
                ));
            }
            Err(err) => {
                if logic::speech_model_corrupt(&err) {
                    // An existing damaged file blocks installation; show repair
                    // guidance (Recheck) instead of offering a download loop.
                    self.speech_error = None;
                    self.speech = SpeechState::NotReady(err);
                } else {
                    self.speech_error = Some(err);
                    if matches!(self.speech, SpeechState::Checking) {
                        self.speech = SpeechState::NotReady(
                            "The speech model isn't installed yet. Check your connection and disk space, then try the download again."
                                .to_string(),
                        );
                    }
                }
            }
        }
        true
    }

    fn poll_mic_start(&mut self) -> bool {
        let outcome = match &self.mic_start_job {
            Some(slot) => match slot.rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => {
                    Some(Err(anyhow!("the microphone starter stopped unexpectedly")))
                }
            },
            None => return false,
        };
        self.mic_start_job = None;
        let Some(outcome) = outcome else {
            return false;
        };
        if self.stage != Stage::StartingMic {
            if let Ok(recording) = outcome {
                jobs::cancel_recording_async(recording);
            }
            return false;
        }
        match outcome {
            Ok(recording) => {
                self.recording = Some(recording);
                self.level = 0.0;
                self.peak = 0.0;
                self.last_elapsed = Duration::ZERO;
                self.set_stage(Stage::Recording);
            }
            Err(err) => {
                self.set_stage(Stage::Editing);
                self.audio_failure = Some(logic::explain_mic_error(&format!("{err:#}")));
            }
        }
        true
    }

    fn update_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.stage != Stage::Recording {
            return false;
        }
        let Some(recording) = self.recording.as_ref() else {
            self.set_stage(Stage::Editing);
            return true;
        };
        let raw = recording.level().clamp(0.0, 1.0);
        // Fast attack, gentler decay keeps the meter readable without lag.
        let smoothed = if raw >= self.level {
            raw
        } else {
            self.level * 0.80 + raw * 0.20
        };
        self.level = smoothed.clamp(0.0, 1.0);
        self.peak = (self.peak - 0.02).max(self.level).max(raw).clamp(0.0, 1.0);
        self.last_elapsed = recording.elapsed();
        let finished = recording.finished();
        if finished {
            // Automatic stop at the time limit (or a recorder that exited).
            self.stop_recording(window, cx);
        }
        true
    }

    fn poll_mic_stop(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let outcome = match &self.mic_stop_job {
            Some(slot) => match slot.rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => Some(Err(anyhow!(
                    "the recorder stopped without returning a take"
                ))),
            },
            None => return false,
        };
        self.mic_stop_job = None;
        let Some(outcome) = outcome else {
            return false;
        };
        if self.stage != Stage::StoppingMic {
            if let Ok(clip) = outcome {
                drop(clip);
            }
            return false;
        }
        match outcome {
            Ok(clip) => {
                let seconds = self.last_elapsed.as_secs_f64();
                self.audio = Some(AudioSource::Clip {
                    clip: Arc::new(clip),
                    seconds,
                });
                // Snapshot the transcript at the moment the audio is first
                // held, not when speech becomes ready later.
                self.transcribe_base = self.transcript(cx).trim().to_string();
                self.audio_failure = None;
                self.auto_transcribe = false;
                self.set_stage(Stage::Editing);
                self.begin_transcription(window, cx);
            }
            Err(err) => {
                self.set_stage(Stage::Editing);
                self.audio_failure = Some(logic::explain_recording_error(&format!("{err:#}")));
            }
        }
        true
    }

    fn poll_wav(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let outcome = match &self.wav_job {
            Some(job) => match job.slot.rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => Some(Err(
                    "The WAV check stopped unexpectedly. Import the file again.".to_string(),
                )),
            },
            None => return false,
        };
        let Some(job) = self.wav_job.take() else {
            return false;
        };
        let Some(outcome) = outcome else {
            return false;
        };
        if self.stage != Stage::ValidatingWav {
            return false;
        }
        match outcome {
            Ok(info) => {
                let name = job
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "imported.wav".to_string());
                self.audio = Some(AudioSource::Imported {
                    path: job.path,
                    name,
                    info,
                });
                // Snapshot the transcript when the imported audio becomes the
                // held source; edits made while waiting are never overwritten.
                self.transcribe_base = self.transcript(cx).trim().to_string();
                self.audio_failure = None;
                self.auto_transcribe = false;
                self.set_stage(Stage::Editing);
                self.begin_transcription(window, cx);
            }
            Err(err) => {
                self.set_stage(Stage::Editing);
                self.audio_failure = Some(logic::explain_wav_error(&err));
            }
        }
        true
    }

    fn poll_transcription(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let outcome = match &self.transcribe_job {
            Some(slot) => match slot.rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => Some(Err(
                    "Local transcription stopped unexpectedly before returning text.".to_string(),
                )),
            },
            None => return false,
        };
        self.transcribe_job = None;
        let Some(outcome) = outcome else {
            return false;
        };
        if self.stage != Stage::Transcribing {
            return false;
        }
        match outcome {
            Ok(text) => {
                let text = text.trim().to_string();
                // The temporary clip is deleted (or the imported path dropped)
                // as soon as the transcript exists.
                self.audio = None;
                self.audio_failure = None;
                self.auto_transcribe = false;
                self.set_stage(Stage::Editing);
                if text.is_empty() {
                    self.audio_failure = Some(Failure::new(
                        "No speech was detected",
                        "The audio was transcribed as empty. Check the microphone input level or try another WAV — you can also type the transcript below.",
                        None,
                    ));
                } else {
                    // Never clobber typing done while transcription was
                    // running: append to edits, otherwise replace cleanly.
                    let current = self.transcript(cx);
                    let edited_while_waiting = current.trim() != self.transcribe_base;
                    let next = if edited_while_waiting && !current.trim().is_empty() {
                        format!("{}\n{}", current.trim_end(), text)
                    } else {
                        text
                    };
                    let appended = edited_while_waiting && !current.trim().is_empty();
                    self.proposal = None;
                    self.proposed_for.clear();
                    self.proposal_failure = None;
                    self.apply_error = None;
                    self.apply_mode = ApplyMode::Append;
                    self.reset_review_scroll();
                    self.set_transcript_value(next, window, cx);
                    self.set_notice(if appended {
                        "Transcript ready — appended to the edits you typed while waiting. Review before generating."
                    } else {
                        "Transcript ready — review and edit it, then generate a preview."
                    });
                }
            }
            Err(err) => {
                // The worker has exited: release the foreground stage before
                // classifying the failure so the panel is never stuck in
                // "transcribing" with no job behind it.
                self.set_stage(Stage::Editing);
                // Only a genuinely missing model triggers the install/recheck
                // path; a corrupt model or missing CLI must not loop a download.
                let missing_model = logic::speech_issue(&err) == logic::SpeechIssue::ModelMissing;
                self.audio_failure = Some(logic::explain_transcribe_error(&err));
                if missing_model {
                    // Re-check the engine so the panel offers the download,
                    // then transcribe the held audio automatically once ready.
                    self.auto_transcribe = self.audio.is_some();
                    self.start_status_check(window, cx);
                } else if logic::speech_issue(&err) == logic::SpeechIssue::ModelCorrupt {
                    // The model failed its full integrity check even though
                    // the shallow status probe passed. Surface repair guidance
                    // (Recheck, no Download) instead of leaving a stale Ready.
                    self.auto_transcribe = false;
                    self.speech = SpeechState::NotReady(err);
                } else {
                    self.auto_transcribe = false;
                }
            }
        }
        true
    }

    fn poll_proposal(&mut self) -> bool {
        let Some(job) = self.proposal_job.as_mut() else {
            return false;
        };
        let mut changed = false;
        let mut done: Option<Result<Graph, Failure>> = None;
        let mut processed_events = 0usize;
        let mut processed_bytes = 0usize;
        loop {
            if proposal_poll_budget_reached(processed_events, processed_bytes) {
                // Leave the remaining progress messages for the next ticker
                // step; the Generating stage keeps the ticker rescheduled.
                break;
            }
            match job.rx.try_recv() {
                Ok(ProposalMessage::Text(chars)) => {
                    processed_events += 1;
                    job.text_chars = job.text_chars.saturating_add(chars);
                    changed = true;
                }
                Ok(ProposalMessage::Activity(text)) => {
                    processed_events += 1;
                    processed_bytes = processed_bytes.saturating_add(text.len());
                    job.activity = text;
                    changed = true;
                }
                Ok(ProposalMessage::Done(result)) => {
                    done = Some(result);
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    done = Some(Err(Failure::new(
                        "The model run ended early",
                        "The preview worker stopped before returning a result. Retry, or check the target model and try again.",
                        None,
                    )));
                    break;
                }
            }
        }
        let Some(result) = done else {
            return changed;
        };
        let Some(job) = self.proposal_job.take() else {
            return changed;
        };
        if self.stage != Stage::Generating {
            return changed;
        }
        match result {
            Ok(graph) if graph.node_count() > 0 => {
                self.proposal = Some(graph);
                self.proposed_for = job.transcript;
                self.apply_mode = ApplyMode::Append;
                self.apply_error = None;
                self.proposal_failure = None;
                self.notice = None;
                self.set_stage(Stage::Reviewing);
                self.reset_review_scroll();
            }
            Ok(_) => {
                self.proposal = None;
                self.proposal_failure = Some(Failure::new(
                    "The model returned an empty graph",
                    "No nodes were proposed, so there is nothing to preview. Retry or make the transcript more specific.",
                    None,
                ));
                self.set_stage(Stage::Editing);
            }
            Err(failure) => {
                self.proposal = None;
                self.proposal_failure = Some(failure);
                self.set_stage(Stage::Editing);
            }
        }
        true
    }
}

impl Drop for Dictate {
    fn drop(&mut self) {
        self.shutdown_work();
    }
}

impl Render for Dictate {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_panel(window, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::{PROPOSAL_POLL_MAX_BYTES, PROPOSAL_POLL_MAX_EVENTS, proposal_poll_budget_reached};

    #[test]
    fn proposal_poll_budget_bounds_progress_work_per_tick() {
        assert!(!proposal_poll_budget_reached(0, 0));
        assert!(!proposal_poll_budget_reached(0, PROPOSAL_POLL_MAX_BYTES));
        assert!(!proposal_poll_budget_reached(
            PROPOSAL_POLL_MAX_EVENTS - 1,
            0
        ));
        assert!(proposal_poll_budget_reached(PROPOSAL_POLL_MAX_EVENTS, 0));
        assert!(proposal_poll_budget_reached(1, PROPOSAL_POLL_MAX_BYTES));
        const {
            assert!(PROPOSAL_POLL_MAX_EVENTS > 0 && PROPOSAL_POLL_MAX_BYTES > 0);
        }
    }
}
