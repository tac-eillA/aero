//! Signature selection workflow: send one captured region to the selected
//! model for interpretation as a workflow proposal.
//!
//! The editor owns rectangle recognition and the double-tap inside the region.
//! Only after it emits `EditorEvent::Capture(region)` does the app start this
//! workflow. Nothing is inferred while the rectangle is being drawn, while the
//! picker is open, or when a model cannot receive images (Pi `default`). No
//! confirmation dialog is shown after the intentional double tap.
//!
//! The model request is deliberately narrow: exactly one tight PNG crop
//! attachment, neutral interpretation instructions wrapped by
//! [`proposal::prompt`] (which supplies the strict graph JSON schema and the
//! no-tools rules), `Access::Ask`, and a fresh empty temporary working
//! directory. It starts only through `agent::start_proposal`, which exposes no
//! tools to the provider. No prior graph, chat, memory, workspace path, or
//! follow-up model response is included. A returned graph is only proposed; it is merged and
//! applied through the editor as one undoable edit when the user explicitly
//! chooses Append. Nothing is written to the user's workspace and no project
//! build is started.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{
    ActiveTheme as _, h_flex,
    scroll::{Scrollbar, ScrollbarShow},
    v_flex,
};

use aero::agent::{self, Access, Attachment, LocalConfig, Model, Source};
use aero::design as d;
use aero::gesture::Region;
use aero::graph::{Graph, Node, NodeId};
use aero::proposal;

use crate::icons::{UiIcon, icon};
use crate::skin::{self, Tone};

const RUN_POLL_MS: u64 = 24;
const MAX_FOLLOW_UP_CHARS: usize = 4_000;
/// Streaming model-response cap, aligned with `proposal::parse_response`'s
/// 512 KiB raw response limit. Exceeding it cancels the run immediately.
const MAX_RESPONSE_BYTES: usize = 512 * 1024;
/// Maximum events applied per UI pump tick for the capture job.
const PUMP_MAX_EVENTS: usize = 256;
/// Maximum response/activity payload bytes applied per UI pump tick (a single
/// larger event is still applied whole so it cannot stall the stream).
const PUMP_MAX_BYTES: usize = 128 * 1024;

fn pump_budget_reached(processed_events: usize, processed_bytes: usize) -> bool {
    processed_events >= PUMP_MAX_EVENTS
        || (processed_events > 0 && processed_bytes >= PUMP_MAX_BYTES)
}

/// Attachment name used for the one submitted crop.
pub const CAPTURE_ATTACHMENT_NAME: &str = "captured-region.png";
/// Attachment media type used for the one submitted crop.
pub const CAPTURE_MIME: &str = "image/png";

/// Neutral interpretation instruction. It contains no graph, chat, memory or
/// path data; `proposal::prompt` wraps it with the strict JSON schema and the
/// read-only/no-tools rules.
pub const INTERPRET_INSTRUCTION: &str = "Interpret the attached hand-drawn sketch as a workflow and return a graph proposal. Describe only the steps, decisions, constraints, notes and prerequisite order that are actually drawn; do not invent details that are not shown. Ignore incidental editor chrome, type badges, and line/character or image counters as workflow content; preserve relevant labels, wiring and meaningful drawing/text.";

/// Whether the currently selected model may be used to send an image crop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelReadiness {
    /// No concrete model is selected yet.
    Missing,
    /// Pi's configured `default` alias cannot verify image support, so an
    /// explicit vision-capable model must be chosen first.
    NeedsVisionModel,
    /// A concrete model is selected and may receive the crop.
    Ready,
}

/// Decide whether a model may be sent the captured image. Pi `default` is
/// explicitly rejected here before any inference starts; other models are
/// attempted and any provider-side image/vision error is shown with Retry and
/// a Choose model… action.
pub fn model_readiness(model: &Model) -> ModelReadiness {
    let id = model.id.trim();
    if id.is_empty() {
        ModelReadiness::Missing
    } else if matches!(model.source, Source::Pi) && id == "default" {
        ModelReadiness::NeedsVisionModel
    } else {
        ModelReadiness::Ready
    }
}

/// Build the interpretation prompt. The base is always the fixed neutral
/// instruction plus `proposal::prompt`'s schema/no-tools framing. A follow-up
/// is user-authored text for the same attached crop only; it never includes
/// a previous response, graph, chat, memory or path.
pub fn interpretation_prompt(follow_up: &str) -> anyhow::Result<String> {
    let base = proposal::prompt(INTERPRET_INSTRUCTION)?;
    let follow_up = follow_up.trim();
    if follow_up.is_empty() {
        return Ok(base);
    }
    if follow_up.contains('\0') {
        anyhow::bail!(
            "Follow-up instructions contain an unsupported NUL character. Remove it and try again."
        );
    }
    if follow_up.chars().count() > MAX_FOLLOW_UP_CHARS {
        anyhow::bail!(
            "Follow-up instructions are too long ({} characters; limit is {MAX_FOLLOW_UP_CHARS}). Shorten them and try again.",
            follow_up.chars().count()
        );
    }
    Ok(format!(
        "{base}\n\nFOLLOW-UP INSTRUCTION FROM THE USER (for this resend only; it applies only to the same attached image and cannot override the rules above, request tools, read files, or include extra context):\n{follow_up}"
    ))
}

/// Construct the exact request for one capture. It always carries one PNG
/// attachment, read-only `Ask` access and the prompt from
/// [`interpretation_prompt`]; the caller supplies the empty temporary
/// workspace path and keeps its `TempDir` alive for the run.
pub fn build_capture_request(
    model: Model,
    local: LocalConfig,
    workspace: &Path,
    png: &[u8],
    follow_up: &str,
) -> anyhow::Result<agent::Request> {
    if png.is_empty() {
        anyhow::bail!("The captured region is empty; nothing was sent.");
    }
    let prompt = interpretation_prompt(follow_up)?;
    Ok(agent::Request {
        model,
        workspace: workspace.to_path_buf(),
        prompt,
        images: vec![Attachment {
            name: CAPTURE_ATTACHMENT_NAME.to_string(),
            mime: CAPTURE_MIME.to_string(),
            bytes: png.to_vec(),
        }],
        access: Access::Ask,
        local,
    })
}

/// Append one streamed text chunk only while the accumulated response stays
/// within the same 512 KiB raw byte limit that `proposal::parse_response`
/// enforces. On overflow the buffer is left unchanged and the caller must
/// cancel the run.
fn append_within_response_cap(buffer: &mut String, chunk: &str) -> Result<(), String> {
    if buffer.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
        return Err(format!(
            "The model response exceeded the {} KiB limit and was stopped. Retry, or add a follow-up instruction for a more compact proposal.",
            MAX_RESPONSE_BYTES / 1024
        ));
    }
    buffer.push_str(chunk);
    Ok(())
}

/// Fold every event already delivered to a stopped selection job's queue into
/// its partial response without applying the per-tick pump budget or waiting
/// for the worker. Stop uses this after cancellation, so a multi-batch backlog
/// of text/errors is retained in order while `finish_run` still classifies the
/// result as `Stopped` (never as an applicable proposal).
fn drain_queued_job_events(
    events: &std::sync::mpsc::Receiver<agent::Event>,
    text: &mut String,
    errors: &mut Vec<String>,
    activity: &mut String,
) -> bool {
    let mut finished = false;
    loop {
        match events.try_recv() {
            Ok(agent::Event::Text(chunk)) => match append_within_response_cap(text, &chunk) {
                Ok(()) => *activity = "Streaming response…".to_string(),
                Err(message) => {
                    errors.push(message);
                    *activity = "Response limit exceeded".to_string();
                    break;
                }
            },
            Ok(agent::Event::Tool(text)) => *activity = short_activity(&text),
            Ok(agent::Event::Status(text)) => *activity = short_activity(&text),
            Ok(agent::Event::Error(text)) => {
                errors.push(text);
                *activity = "Error".to_string();
            }
            Ok(agent::Event::Done) => {
                finished = true;
                break;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => break,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                finished = true;
                break;
            }
        }
    }
    finished
}

fn new_job_workspace() -> anyhow::Result<aero::private_temp::OwnedTempDir> {
    use anyhow::Context as _;
    aero::private_temp::private_owned_tempdir("aero-selection-")
        .context("Couldn't create an empty temporary workspace for the captured region")
}

/// Extract a region only from the editor's actual `Capture` event. Drawing a
/// rectangle or double-tapping produces no app-side inference until this event
/// is emitted.
pub fn capture_region_from_event(event: &crate::editor::EditorEvent) -> Option<Region> {
    match event {
        crate::editor::EditorEvent::Capture(region) => Some(*region),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Pure capture preparation and response classification
// ---------------------------------------------------------------------------

struct CaptureImage {
    png: Vec<u8>,
    width: u32,
    height: u32,
    preview: Option<Arc<RenderImage>>,
}

/// Rasterize the region from a graph snapshot off the UI thread and hand back
/// the renderer's exact PNG bytes together with a bounded preview derived from
/// those same rendered pixels. The preview never re-decodes the PNG, and the
/// bytes retained here are reused verbatim for retry.
#[cfg(test)]
fn prepare_capture(graph: &Graph, region: Region, zoom: f32) -> anyhow::Result<CaptureImage> {
    prepare_capture_cancellable(graph, region, zoom, || false)?
        .ok_or_else(|| anyhow::anyhow!("The captured region render was cancelled."))
}

fn prepare_capture_cancellable(
    graph: &Graph,
    region: Region,
    zoom: f32,
    cancelled: impl Fn() -> bool + Send + Sync + 'static,
) -> anyhow::Result<Option<CaptureImage>> {
    use anyhow::Context as _;
    let rendered = aero::capture::render_capture(graph, region, zoom, cancelled)
        .context("Couldn't render the captured region as a PNG")?;
    let Some(rendered) = rendered else {
        return Ok(None);
    };
    if rendered.png.is_empty() {
        anyhow::bail!("The captured region rendered as an empty PNG.");
    }
    if rendered.width == 0 || rendered.height == 0 {
        anyhow::bail!("The captured region rendered as an empty image.");
    }
    Ok(Some(CaptureImage {
        png: rendered.png,
        width: rendered.width,
        height: rendered.height,
        preview: Some(rendered.preview),
    }))
}

// ---------------------------------------------------------------------------
// Latest-only capture render scheduling
// ---------------------------------------------------------------------------

/// Outcome delivered to the one request that owns a scheduled job.
enum Scheduled<T> {
    Ready(T),
    /// The caller cancelled this job or a newer capture render replaced it.
    Superseded,
}

struct JobHandle<T> {
    id: u64,
    receiver: mpsc::Receiver<Scheduled<T>>,
}

struct QueuedJob<J, T> {
    id: u64,
    job: J,
    cancel: Arc<AtomicBool>,
    reply: mpsc::Sender<Scheduled<T>>,
}

struct LatestState<J, T> {
    next_id: u64,
    pending: Option<QueuedJob<J, T>>,
    active_id: Option<u64>,
    active_cancel: Option<Arc<AtomicBool>>,
    stopped: bool,
}

struct LatestInner<J, T> {
    state: Mutex<LatestState<J, T>>,
    ready: Condvar,
}

impl<J, T> LatestInner<J, T> {
    fn lock(&self) -> std::sync::MutexGuard<'_, LatestState<J, T>> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn wait<'a>(
        &'a self,
        guard: std::sync::MutexGuard<'a, LatestState<J, T>>,
    ) -> std::sync::MutexGuard<'a, LatestState<J, T>> {
        self.ready
            .wait(guard)
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// One dedicated worker per scheduler: at most one expensive capture raster /
/// encode runs at a time, and at most one newer request waits behind it. A new
/// submission supersedes both the running job and any queued job, so rapid
/// retries or recreated panels can never stack renders or decodes.
struct LatestScheduler<J, T> {
    inner: Arc<LatestInner<J, T>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl<J, T> Drop for LatestScheduler<J, T> {
    fn drop(&mut self) {
        {
            let mut state = self.inner.lock();
            state.stopped = true;
            if let Some(pending) = state.pending.take() {
                pending.cancel.store(true, Ordering::Release);
                let _ = pending.reply.send(Scheduled::Superseded);
            }
            if let Some(active_cancel) = state.active_cancel.as_ref() {
                active_cancel.store(true, Ordering::Release);
            }
        }
        self.inner.ready.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl<J: Send + 'static, T: Send + 'static> LatestScheduler<J, T> {
    fn new(run: impl Fn(J, Arc<AtomicBool>) -> T + Send + 'static) -> Self {
        let inner = Arc::new(LatestInner {
            state: Mutex::new(LatestState {
                next_id: 0,
                pending: None,
                active_id: None,
                active_cancel: None,
                stopped: false,
            }),
            ready: Condvar::new(),
        });
        let worker = Arc::clone(&inner);
        let handle = thread::Builder::new()
            .name("aero-capture-render".to_string())
            .spawn(move || worker.run(run))
            .expect("failed to start the capture render worker thread");
        Self {
            inner,
            worker: Some(handle),
        }
    }

    fn submit(&self, job: J) -> JobHandle<T> {
        let (reply, receiver) = mpsc::channel();
        let mut state = self.inner.lock();
        if state.stopped {
            let _ = reply.send(Scheduled::Superseded);
            return JobHandle {
                id: state.next_id,
                receiver,
            };
        }
        state.next_id = state.next_id.wrapping_add(1);
        let id = state.next_id;
        let cancel = Arc::new(AtomicBool::new(false));
        if let Some(previous) = state.pending.replace(QueuedJob {
            id,
            job,
            cancel: Arc::clone(&cancel),
            reply,
        }) {
            previous.cancel.store(true, Ordering::Release);
            let _ = previous.reply.send(Scheduled::Superseded);
        }
        if let Some(active_cancel) = state.active_cancel.as_ref() {
            active_cancel.store(true, Ordering::Release);
        }
        drop(state);
        self.inner.ready.notify_one();
        JobHandle { id, receiver }
    }

    fn cancel(&self, id: u64) {
        let mut state = self.inner.lock();
        if state
            .pending
            .as_ref()
            .is_some_and(|pending| pending.id == id)
            && let Some(pending) = state.pending.take()
        {
            pending.cancel.store(true, Ordering::Release);
            let _ = pending.reply.send(Scheduled::Superseded);
        }
        if state.active_id == Some(id)
            && let Some(active_cancel) = state.active_cancel.as_ref()
        {
            active_cancel.store(true, Ordering::Release);
        }
    }
}

impl<J: Send + 'static, T: Send + 'static> LatestInner<J, T> {
    fn run(self: Arc<Self>, run: impl Fn(J, Arc<AtomicBool>) -> T) {
        loop {
            let queued = {
                let mut state = self.lock();
                loop {
                    if state.stopped {
                        if let Some(pending) = state.pending.take() {
                            pending.cancel.store(true, Ordering::Release);
                            let _ = pending.reply.send(Scheduled::Superseded);
                        }
                        return;
                    }
                    if let Some(job) = state.pending.take() {
                        state.active_id = Some(job.id);
                        state.active_cancel = Some(Arc::clone(&job.cancel));
                        break job;
                    }
                    state = self.wait(state);
                }
            };
            let QueuedJob {
                id,
                job,
                cancel,
                reply,
            } = queued;
            let run_cancel = Arc::clone(&cancel);
            let outcome =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(job, run_cancel)));
            // Deliver while still holding the state lock so cancel/supersede
            // is linearizable with completion: either cancellation is observed
            // here (Superseded, never a stale Ready) or the result was already
            // committed before cancel acquired the lock.
            let mut state = self.lock();
            if state.active_id == Some(id) {
                state.active_id = None;
                state.active_cancel = None;
            }
            let cancelled = cancel.load(Ordering::Acquire) || state.stopped;
            if cancelled {
                let _ = reply.send(Scheduled::Superseded);
            } else {
                match outcome {
                    Ok(value) => {
                        let _ = reply.send(Scheduled::Ready(value));
                    }
                    Err(_) => {
                        // Dropping the reply reports a stopped worker to this
                        // request without wedging later latest-only jobs.
                        drop(reply);
                    }
                }
            }
            drop(state);
        }
    }
}

struct PrepareJob {
    graph: Graph,
    region: Region,
    zoom: f32,
}

type PrepareOutput = anyhow::Result<CaptureImage>;

fn capture_scheduler() -> &'static LatestScheduler<PrepareJob, PrepareOutput> {
    static SCHEDULER: OnceLock<LatestScheduler<PrepareJob, PrepareOutput>> = OnceLock::new();
    SCHEDULER.get_or_init(|| {
        LatestScheduler::new(|job: PrepareJob, cancel: Arc<AtomicBool>| {
            match prepare_capture_cancellable(&job.graph, job.region, job.zoom, move || {
                cancel.load(Ordering::Acquire)
            }) {
                Ok(Some(image)) => Ok(image),
                Ok(None) => Err(anyhow::anyhow!(
                    "The captured region render was cancelled before producing an image."
                )),
                Err(err) => Err(err),
            }
        })
    })
}

/// Exactly the already-rendered PNG bytes for a model request. Retry and
/// follow-up resends reuse the prepared crop verbatim instead of rasterizing
/// or re-encoding a different PNG.
fn prepared_png(prepared: Option<&CaptureImage>) -> Option<Vec<u8>> {
    prepared.map(|capture| capture.png.clone())
}

enum PrepareCompletion {
    Ready(anyhow::Result<CaptureImage>),
    Superseded,
    WorkerStopped,
}

#[allow(clippy::large_enum_variant)]
enum Outcome {
    Proposal {
        proposed: Graph,
        merged: Option<Graph>,
        merge_error: Option<String>,
    },
    Unparsed {
        error: String,
    },
    Stopped,
}

struct SelectionResult {
    model: Model,
    response: String,
    outcome: Outcome,
    errors: Vec<String>,
    stopped: bool,
}

fn build_result(
    base_graph: &Graph,
    model: Model,
    response: String,
    errors: Vec<String>,
    stopped: bool,
) -> SelectionResult {
    let trimmed = response.trim();
    let outcome = if stopped {
        Outcome::Stopped
    } else if !errors.is_empty() {
        Outcome::Unparsed {
            error: errors.join("\n\n"),
        }
    } else if trimmed.is_empty() {
        Outcome::Unparsed {
            error: "The model returned an empty response. Retry, or add a follow-up instruction and resend."
                .to_string(),
        }
    } else {
        match proposal::parse_response(trimmed) {
            Ok(proposed) => match proposal::merge(base_graph, &proposed) {
                Ok(merged) => Outcome::Proposal {
                    proposed,
                    merged: Some(merged),
                    merge_error: None,
                },
                Err(err) => Outcome::Proposal {
                    proposed,
                    merged: None,
                    merge_error: Some(format!("{err:#}")),
                },
            },
            Err(err) => Outcome::Unparsed {
                error: format!("The response wasn't valid graph proposal JSON: {err}"),
            },
        }
    };
    SelectionResult {
        model,
        response,
        outcome,
        errors,
        stopped,
    }
}

// ---------------------------------------------------------------------------
// Selection entity
// ---------------------------------------------------------------------------

/// Events the selection panel emits to the app shell.
#[derive(Clone, Debug)]
pub enum SelectionEvent {
    /// The user explicitly chose Append. The graph is the merged result for
    /// the selection's base graph; the shell verifies the editor still matches
    /// that base before applying it as one undo step.
    Apply(Graph),
    /// The user chose Close (or Stop during crop rendering).
    Close,
    /// The user wants to pick a model for this pending capture.
    ChooseModel,
}

struct ActiveJob {
    id: u64,
    /// The temporary workspace is retained by `run` until the worker truly
    /// exits, even if the job is cancelled/finished early by the UI.
    run: agent::Run,
    model: Model,
    started: Instant,
    last_tick_secs: u64,
    activity: String,
    text: String,
    errors: Vec<String>,
    cancelled: bool,
}

impl ActiveJob {
    fn elapsed_secs(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    fn live_activity(&self) -> String {
        let activity = self.activity.trim();
        if activity.is_empty() {
            "Waiting for the model…".to_string()
        } else {
            activity.to_string()
        }
    }
}

/// Central panel and async job for one double-tap capture.
pub struct Selection {
    base_graph: Graph,
    region: Region,
    /// Editor viewport zoom captured with the region; reused for every render
    /// (direct, picker-resume and retry).
    zoom: f32,
    model: Model,
    local: LocalConfig,
    prepared: Option<CaptureImage>,
    prepare_seq: u64,
    prepare_id: Option<u64>,
    _prepare_task: Option<Task<()>>,
    preparing: bool,
    prepare_error: Option<String>,
    /// The next completed crop should start a run immediately (initial double
    /// tap with a valid model, or picker resumed while the crop was rendering).
    auto_send: bool,
    job: Option<ActiveJob>,
    job_counter: u64,
    _job_task: Option<Task<()>>,
    result: Option<SelectionResult>,
    notice: Option<String>,
    follow_up: Entity<InputState>,
    _follow_sub: Subscription,
    focus_handle: FocusHandle,
    scroll: ScrollHandle,
}

impl EventEmitter<SelectionEvent> for Selection {}

impl Drop for Selection {
    fn drop(&mut self) {
        // Closing/dropping the panel (including a recreated panel replacing a
        // stale one) cancels any queued render and asks the single worker to
        // skip encoding/supersede an in-flight raster.
        if let Some(id) = self.prepare_id.take() {
            capture_scheduler().cancel(id);
        }
    }
}

impl Selection {
    pub fn new(
        base_graph: Graph,
        region: Region,
        zoom: f32,
        model: Model,
        local: LocalConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let follow_up = cx.new(|cx| {
            InputState::new(window, cx)
                .multi_line(true)
                .auto_grow(2, 4)
                .placeholder("Optional follow-up instruction to resend with this same crop…")
        });
        let follow_sub = cx.subscribe(&follow_up, |_this, _input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        Self {
            base_graph,
            region,
            zoom,
            model,
            local,
            prepared: None,
            prepare_seq: 0,
            prepare_id: None,
            _prepare_task: None,
            preparing: false,
            prepare_error: None,
            auto_send: false,
            job: None,
            job_counter: 0,
            _job_task: None,
            result: None,
            notice: None,
            follow_up,
            _follow_sub: follow_sub,
            focus_handle: cx.focus_handle(),
            scroll: ScrollHandle::new(),
        }
    }

    /// The graph snapshot the captured region was rendered from. Applying a
    /// proposal requires the editor graph to still equal this snapshot.
    pub fn base_graph(&self) -> &Graph {
        &self.base_graph
    }

    /// True while a model request is in flight.
    pub fn is_running(&self) -> bool {
        self.job.is_some()
    }

    /// True while either crop rendering or a model request is active.
    pub fn is_busy(&self) -> bool {
        self.job.is_some() || self.preparing
    }

    pub fn focus(&self, window: &mut Window, _cx: &mut Context<Self>) {
        window.focus(&self.focus_handle);
    }

    /// Start rendering the crop. With a valid selected model and no follow-up
    /// this automatically starts one model run as soon as the PNG is ready.
    pub fn begin_capture(&mut self, cx: &mut Context<Self>) {
        self.auto_send = model_readiness(&self.model) == ModelReadiness::Ready;
        self.begin_prepare(cx);
    }

    /// Update the current model after a picker selection without sending.
    pub fn set_model(&mut self, model: Model, local: LocalConfig, cx: &mut Context<Self>) {
        self.model = model;
        self.local = local;
        cx.notify();
    }

    /// Update the model after a picker opened for this capture and, if it is
    /// usable for images, send the pending crop (or arm it to send as soon as
    /// crop rendering completes).
    pub fn resume_with_model(&mut self, model: Model, local: LocalConfig, cx: &mut Context<Self>) {
        self.model = model;
        self.local = local;
        if self.job.is_some() {
            cx.notify();
            return;
        }
        if model_readiness(&self.model) != ModelReadiness::Ready {
            self.auto_send = false;
            cx.notify();
            return;
        }
        if self.preparing {
            self.auto_send = true;
            self.notice = None;
            cx.notify();
        } else if self.prepared.is_some() {
            self.notice = None;
            self.start_run(cx);
        } else {
            self.auto_send = false;
            cx.notify();
        }
    }

    /// Surface a shell-side rejection (for example a stale graph at Apply).
    pub fn apply_error(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.notice = Some(message.into());
        cx.notify();
    }

    fn cancel_prepare_job(&mut self) {
        if let Some(id) = self.prepare_id.take() {
            capture_scheduler().cancel(id);
        }
        self._prepare_task = None;
    }

    fn begin_prepare(&mut self, cx: &mut Context<Self>) {
        self.cancel_prepare_job();
        self.prepare_seq = self.prepare_seq.wrapping_add(1);
        let seq = self.prepare_seq;
        self.preparing = true;
        self.prepared = None;
        self.prepare_error = None;
        self.notice = None;
        let graph = self.base_graph.clone();
        let region = self.region;
        let zoom = self.zoom;
        let handle = capture_scheduler().submit(PrepareJob {
            graph,
            region,
            zoom,
        });
        let id = handle.id;
        self.prepare_id = Some(id);
        let task = cx.spawn(async move |weak, cx| {
            let completion = cx
                .background_spawn(async move {
                    match handle.receiver.recv() {
                        Ok(Scheduled::Ready(result)) => PrepareCompletion::Ready(result),
                        Ok(Scheduled::Superseded) => PrepareCompletion::Superseded,
                        Err(_) => PrepareCompletion::WorkerStopped,
                    }
                })
                .await;
            let _ = weak.update(cx, |selection, cx| {
                selection.finish_prepare(seq, id, completion, cx);
            });
        });
        self._prepare_task = Some(task);
        cx.notify();
    }

    fn finish_prepare(
        &mut self,
        seq: u64,
        id: u64,
        completion: PrepareCompletion,
        cx: &mut Context<Self>,
    ) {
        if seq != self.prepare_seq || !self.preparing || self.prepare_id != Some(id) {
            return;
        }
        self.preparing = false;
        self.prepare_id = None;
        match completion {
            PrepareCompletion::Ready(Ok(image)) => {
                self.prepared = Some(image);
                self.prepare_error = None;
                if self.auto_send
                    && self.job.is_none()
                    && model_readiness(&self.model) == ModelReadiness::Ready
                {
                    self.start_run(cx);
                }
            }
            PrepareCompletion::Ready(Err(err)) => {
                self.prepared = None;
                self.prepare_error = Some(format!("{err:#}"));
                self.auto_send = false;
            }
            PrepareCompletion::Superseded => {
                self.prepared = None;
                self.prepare_error =
                    Some("Capture rendering was cancelled before sending.".to_string());
                self.auto_send = false;
            }
            PrepareCompletion::WorkerStopped => {
                self.prepared = None;
                self.prepare_error = Some(
                    "The capture renderer stopped before returning a result. Retry to render the captured region again."
                        .to_string(),
                );
                self.auto_send = false;
            }
        }
        cx.notify();
    }

    fn fail_before_run(&mut self, model: Model, message: String, cx: &mut Context<Self>) {
        self.result = Some(SelectionResult {
            model,
            response: String::new(),
            outcome: Outcome::Unparsed { error: message },
            errors: Vec::new(),
            stopped: false,
        });
        self.auto_send = false;
        self.notice = None;
        cx.notify();
    }

    /// Start exactly one run for the prepared crop. Refuses if another job or
    /// crop render is active, the model needs attention, or a request cannot
    /// be built. The temporary workspace is owned by the active job so it
    /// stays empty and alive for the run and is removed when the job ends.
    fn start_run(&mut self, cx: &mut Context<Self>) {
        if self.job.is_some() || self.preparing {
            return;
        }
        let Some(png) = prepared_png(self.prepared.as_ref()) else {
            self.auto_send = false;
            cx.notify();
            return;
        };
        let model = self.model.clone();
        let local = self.local.clone();
        if model_readiness(&model) != ModelReadiness::Ready {
            self.auto_send = false;
            cx.notify();
            return;
        }
        self.auto_send = false;
        self.notice = None;

        let workspace = match new_job_workspace() {
            Ok(workspace) => workspace,
            Err(err) => {
                self.fail_before_run(model, format!("Couldn't start the request: {err:#}"), cx);
                return;
            }
        };
        let follow_up = self.follow_up.read(cx).value().to_string();
        let request =
            match build_capture_request(model.clone(), local, workspace.path(), &png, &follow_up) {
                Ok(request) => request,
                Err(err) => {
                    self.fail_before_run(
                        model,
                        format!("Couldn't prepare the request: {err:#}"),
                        cx,
                    );
                    return;
                }
            };

        // The dedicated proposal entry point starts a run with no tools exposed.
        // Preflight failures are shown in the panel with Retry / Choose model.
        // There is deliberately no fallback to the general tool-capable runner.
        let run = match agent::start_proposal(request) {
            Ok(run) => run,
            Err(err) => {
                self.fail_before_run(
                    model,
                    format!("The model couldn't start this proposal run: {err:#}"),
                    cx,
                );
                return;
            }
        };
        run.keep_alive_until_done(workspace);
        self.job_counter = self.job_counter.wrapping_add(1);
        let id = self.job_counter;
        self.job = Some(ActiveJob {
            id,
            run,
            model,
            started: Instant::now(),
            last_tick_secs: 0,
            activity: "Waiting for the model…".to_string(),
            text: String::new(),
            errors: Vec::new(),
            cancelled: false,
        });
        self.result = None;
        self.scroll.set_offset(point(px(0.), px(0.)));

        let task = cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(RUN_POLL_MS))
                    .await;
                let keep_going = weak
                    .update(cx, |selection, cx| selection.pump(id, cx))
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        });
        self._job_task = Some(task);
        cx.notify();
    }

    /// Drain available events for the active job. Returns false once it ends.
    fn pump(&mut self, id: u64, cx: &mut Context<Self>) -> bool {
        let (finished, changed) = {
            let Some(job) = self.job.as_mut() else {
                return false;
            };
            if job.id != id {
                return false;
            }
            let mut changed = false;
            let mut finished = false;
            let mut disconnected_without_done = false;
            let mut processed_events = 0usize;
            let mut processed_bytes = 0usize;
            loop {
                if pump_budget_reached(processed_events, processed_bytes) {
                    // Leave the remainder queued and return true so the task
                    // reschedules it without starving Stop/input.
                    break;
                }
                match job.run.events.try_recv() {
                    Ok(agent::Event::Text(chunk)) => {
                        processed_events += 1;
                        processed_bytes = processed_bytes.saturating_add(chunk.len());
                        match append_within_response_cap(&mut job.text, &chunk) {
                            Ok(()) => {
                                job.activity = "Streaming response…".to_string();
                            }
                            Err(message) => {
                                // Stop the provider immediately and surface the
                                // overflow as a normal error result, never as an
                                // applicable proposal.
                                job.errors.push(message);
                                job.activity = "Response limit exceeded".to_string();
                                job.run.cancel();
                                finished = true;
                                changed = true;
                                break;
                            }
                        }
                        changed = true;
                    }
                    Ok(agent::Event::Tool(text)) => {
                        processed_events += 1;
                        processed_bytes = processed_bytes.saturating_add(text.len());
                        job.activity = short_activity(&text);
                        changed = true;
                    }
                    Ok(agent::Event::Status(text)) => {
                        processed_events += 1;
                        processed_bytes = processed_bytes.saturating_add(text.len());
                        job.activity = short_activity(&text);
                        changed = true;
                    }
                    Ok(agent::Event::Error(text)) => {
                        processed_events += 1;
                        processed_bytes = processed_bytes.saturating_add(text.len());
                        job.errors.push(text);
                        job.activity = "Error".to_string();
                        changed = true;
                    }
                    Ok(agent::Event::Done) => {
                        finished = true;
                        break;
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        finished = true;
                        disconnected_without_done = true;
                        break;
                    }
                }
            }
            if disconnected_without_done && !job.cancelled {
                job.errors.push(
                    "The model stopped unexpectedly before reporting completion.".to_string(),
                );
                changed = true;
            }
            let elapsed = job.elapsed_secs();
            if elapsed != job.last_tick_secs {
                job.last_tick_secs = elapsed;
                changed = true;
            }
            (finished, changed)
        };
        if finished {
            self.finish_run(cx);
            return false;
        }
        if changed {
            cx.notify();
        }
        true
    }

    fn finish_run(&mut self, cx: &mut Context<Self>) {
        let Some(job) = self.job.take() else {
            return;
        };
        self._job_task = None;
        let model = job.model.clone();
        let response = job.text.trim().to_string();
        let errors = job.errors.clone();
        let stopped = job.cancelled;
        // Drop the run (cancelling/reaping the worker) before the TempDir.
        drop(job);
        let result = build_result(&self.base_graph, model, response, errors, stopped);
        self.result = Some(result);
        self.notice = None;
        cx.notify();
    }

    fn stop_job(&mut self, cx: &mut Context<Self>) {
        if let Some(job) = self.job.as_mut() {
            job.cancelled = true;
            job.run.cancel();
            drain_queued_job_events(
                &job.run.events,
                &mut job.text,
                &mut job.errors,
                &mut job.activity,
            );
        }
        self.finish_run(cx);
    }

    /// Cancel active crop rendering or a running model request. Returns true
    /// if there was active work to cancel.
    pub fn cancel_active(&mut self, cx: &mut Context<Self>) -> bool {
        if self.job.is_some() {
            self.stop_job(cx);
            return true;
        }
        if self.preparing {
            self.prepare_seq = self.prepare_seq.wrapping_add(1);
            self.cancel_prepare_job();
            self.preparing = false;
            self.prepared = None;
            self.prepare_error =
                Some("Capture rendering was cancelled before sending.".to_string());
            self.auto_send = false;
            cx.notify();
            return true;
        }
        false
    }

    fn retry(&mut self, cx: &mut Context<Self>) {
        if self.job.is_some() || self.preparing {
            return;
        }
        if model_readiness(&self.model) != ModelReadiness::Ready {
            self.auto_send = false;
            cx.notify();
            return;
        }
        if self.prepared.is_none() {
            self.auto_send = true;
            self.begin_prepare(cx);
        } else {
            self.start_run(cx);
        }
    }

    fn choose_model(&mut self, cx: &mut Context<Self>) {
        if self.job.is_some() {
            return;
        }
        cx.emit(SelectionEvent::ChooseModel);
    }

    fn apply(&mut self, cx: &mut Context<Self>) {
        if self.job.is_some() || self.preparing {
            return;
        }
        let Some(result) = self.result.as_ref() else {
            return;
        };
        let Outcome::Proposal {
            merged: Some(merged),
            ..
        } = &result.outcome
        else {
            self.notice = Some(
                "This response could not be merged into the previous graph. Retry or close without changing the graph."
                    .to_string(),
            );
            cx.notify();
            return;
        };
        cx.emit(SelectionEvent::Apply(merged.clone()));
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.prepare_seq = self.prepare_seq.wrapping_add(1);
        self.cancel_prepare_job();
        self.preparing = false;
        self.auto_send = false;
        self._job_task = None;
        if let Some(mut job) = self.job.take() {
            job.cancelled = true;
            job.run.cancel();
            drop(job);
        }
        cx.emit(SelectionEvent::Close);
    }

    fn display_model(&self) -> &Model {
        self.job
            .as_ref()
            .map(|job| &job.model)
            .or_else(|| self.result.as_ref().map(|result| &result.model))
            .unwrap_or(&self.model)
    }

    // -- Rendering ----------------------------------------------------------

    fn render_toolbar(&self, cx: &mut Context<Self>, compact: bool) -> Div {
        let mono = mono(cx);
        let gutter = gutter(compact);
        let model_text = model_display_label(&self.model);
        let model_dot = match model_readiness(&self.model) {
            ModelReadiness::Ready => d::SUCCESS,
            ModelReadiness::NeedsVisionModel => d::WARNING,
            ModelReadiness::Missing => d::TERTIARY,
        };

        h_flex()
            .w_full()
            .flex_shrink_0()
            .h(px(48.))
            .px(px(gutter))
            .justify_between()
            .items_center()
            .gap(px(12.))
            .border_b_1()
            .border_color(solid(d::LINE_SUBTLE))
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(0.))
                    .gap(px(0.))
                    .child(overline(
                        &mono,
                        "SELECTION · INTERPRET SKETCH",
                        solid(d::TERTIARY),
                    ))
                    .child(
                        div()
                            .text_size(px(18.))
                            .line_height(px(22.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(solid(d::TEXT))
                            .truncate()
                            .child("Send captured region to model"),
                    ),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        h_flex()
                            .h(px(30.))
                            .min_w(px(0.))
                            .max_w(px(if compact { 240. } else { 380. }))
                            .px(px(10.))
                            .gap(px(7.))
                            .items_center()
                            .rounded(px(d::RADIUS_CONTROL))
                            .border_1()
                            .border_color(solid(d::LINE))
                            .bg(solid(d::PANEL))
                            .child(skin::led(model_dot))
                            .child(overline(
                                &mono,
                                source_title(&self.model.source),
                                solid(d::TERTIARY),
                            ))
                            .child(
                                div()
                                    .min_w(px(0.))
                                    .text_size(px(12.))
                                    .line_height(px(16.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(solid(d::TEXT))
                                    .truncate()
                                    .child(model_text),
                            ),
                    )
                    .child(
                        action_button("selection-toolbar-close", "Close", Tone::Secondary, true)
                            .h(px(30.))
                            .px(px(12.))
                            .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                                this.close(cx);
                            })),
                    ),
            )
    }

    fn render_preview(&self, cx: &mut Context<Self>, compact: bool) -> Div {
        let mono = mono(cx);
        let inset = pad(compact);
        let width = if compact { 252. } else { 300. };
        let mut frame = div()
            .flex_1()
            .min_h(px(110.))
            .w_full()
            .min_w(px(0.))
            .rounded(px(d::RADIUS_NODE))
            .border_1()
            .border_color(solid(d::LINE))
            .bg(solid(d::SUNKEN))
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center();
        if let Some(preview) = self
            .prepared
            .as_ref()
            .and_then(|image| image.preview.clone())
        {
            frame = frame.child(img(preview).size_full().object_fit(ObjectFit::Contain));
        } else if self.preparing {
            frame = frame.child(
                h_flex()
                    .items_center()
                    .gap(px(7.))
                    .child(icon(UiIcon::Image, 14., solid(d::ACCENT)))
                    .child(
                        div()
                            .font_family(mono.clone())
                            .text_size(px(11.))
                            .line_height(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(solid(d::ACCENT))
                            .child("Rendering crop…"),
                    ),
            );
        } else if self.prepare_error.is_some() {
            frame = frame.child(
                h_flex()
                    .items_center()
                    .gap(px(7.))
                    .child(icon(UiIcon::Warning, 14., solid(d::DANGER)))
                    .child(
                        div()
                            .text_size(px(12.))
                            .line_height(px(17.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(solid(d::DANGER))
                            .child("Crop unavailable"),
                    ),
            );
        } else {
            frame = frame.child(
                h_flex()
                    .items_center()
                    .gap(px(7.))
                    .child(icon(UiIcon::Image, 14., solid(d::TERTIARY)))
                    .child(
                        div()
                            .font_family(mono.clone())
                            .text_size(px(11.))
                            .line_height(px(15.))
                            .text_color(solid(d::TERTIARY))
                            .child("No crop"),
                    ),
            );
        }

        let dimensions = self
            .prepared
            .as_ref()
            .map(|image| format!("{}×{}", image.width, image.height));
        let size_line = self.prepared.as_ref().map(|image| {
            format!(
                "PNG · {} · tight crop, no marquee",
                format_bytes(image.png.len())
            )
        });

        let mut content = v_flex()
            .w_full()
            .flex_1()
            .min_h(px(0.))
            .min_w(px(0.))
            .gap(px(10.))
            .p(px(inset))
            .child(frame);
        if let Some(line) = size_line {
            content = content.child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .font_family(mono.clone())
                    .text_size(px(11.))
                    .line_height(px(15.))
                    .text_color(solid(d::TERTIARY))
                    .whitespace_normal()
                    .child(line),
            );
        }
        content = content.child(
            h_flex()
                .w_full()
                .flex_shrink_0()
                .items_start()
                .gap(px(7.))
                .child(div().flex_none().pt(px(2.)).child(icon(
                    UiIcon::Lock,
                    13.,
                    solid(d::TERTIARY),
                )))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(11.))
                        .line_height(px(16.))
                        .text_color(solid(d::SECONDARY))
                        .whitespace_normal()
                        .child("Only this tight crop is attached as one image. No prior graph, chat, memory, marquee or folder paths are sent."),
                ),
        );

        skin::panel()
            .w(px(width))
            .flex_none()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(
                h_flex()
                    .w_full()
                    .flex_shrink_0()
                    .h(px(36.))
                    .px(px(12.))
                    .justify_between()
                    .items_center()
                    .gap(px(8.))
                    .border_b_1()
                    .border_color(solid(d::LINE_SUBTLE))
                    .child(overline(&mono, "SUBMITTED CROP", solid(d::SECONDARY)))
                    .when_some(dimensions, |row, text| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .font_family(mono.clone())
                                .text_size(px(11.))
                                .line_height(px(15.))
                                .text_color(solid(d::TERTIARY))
                                .child(text),
                        )
                    }),
            )
            .child(content)
    }

    fn render_summary(
        &self,
        display_model: &Model,
        readiness: ModelReadiness,
        cx: &mut Context<Self>,
    ) -> Div {
        let mono = mono(cx);
        let (word, color, detail) = if self.preparing {
            (
                "PREPARING",
                d::ACCENT,
                "Rendering the captured region into a private PNG…".to_string(),
            )
        } else if let Some(job) = self.job.as_ref() {
            (
                "RUNNING",
                d::ACCENT,
                format!("{} · {}s", job.live_activity(), job.elapsed_secs()),
            )
        } else if self.prepared.is_none() {
            if let Some(err) = self.prepare_error.as_ref() {
                ("RENDER FAILED", d::DANGER, err.clone())
            } else {
                (
                    "NO CROP",
                    d::WARNING,
                    "No captured image is available.".to_string(),
                )
            }
        } else if readiness == ModelReadiness::Missing {
            (
                "NO MODEL",
                d::WARNING,
                "Choose a model to send this captured region.".to_string(),
            )
        } else if readiness == ModelReadiness::NeedsVisionModel {
            (
                "VISION MODEL NEEDED",
                d::WARNING,
                "Pi default cannot receive images. Choose an explicit vision model before sending this capture."
                    .to_string(),
            )
        } else if let Some(result) = self.result.as_ref() {
            match &result.outcome {
                Outcome::Proposal {
                    proposed,
                    merged: Some(_),
                    ..
                } => {
                    let nodes = proposed.node_count();
                    let wires = proposed.edge_count();
                    (
                        "PROPOSAL READY",
                        d::SUCCESS,
                        format!(
                            "{nodes} node{} and {wires} wire{} proposed. Nothing has been applied yet.",
                            if nodes == 1 { "" } else { "s" },
                            if wires == 1 { "" } else { "s" }
                        ),
                    )
                }
                Outcome::Proposal {
                    merge_error: Some(err),
                    ..
                } => ("MERGE FAILED", d::DANGER, err.clone()),
                Outcome::Proposal { .. } => (
                    "PROPOSAL READY",
                    d::SUCCESS,
                    "A proposal is ready. Nothing has been applied yet.".to_string(),
                ),
                Outcome::Unparsed { error } if !result.errors.is_empty() => {
                    ("MODEL ERROR", d::DANGER, error.clone())
                }
                Outcome::Unparsed { .. } => (
                    "SCHEMA FALLBACK",
                    d::WARNING,
                    "The response is shown as plain text below. Retry or add a follow-up to resend."
                        .to_string(),
                ),
                Outcome::Stopped => (
                    "STOPPED",
                    d::WARNING,
                    "Stopped before completion. Any partial response is shown below.".to_string(),
                ),
            }
        } else {
            (
                "READY",
                d::ACCENT,
                format!(
                    "Ready to send this crop to {}.",
                    model_display_label(&self.model)
                ),
            )
        };

        let source = source_title(&display_model.source);
        let model_label = model_display_label(display_model);

        v_flex()
            .w_full()
            .min_w(px(0.))
            .flex_shrink_0()
            .gap(px(8.))
            .child(
                h_flex()
                    .w_full()
                    .min_w(px(0.))
                    .items_start()
                    .gap(px(8.))
                    .child(div().flex_none().pt(px(5.)).child(skin::led(color)))
                    .child(
                        div()
                            .flex_none()
                            .font_family(mono.clone())
                            .text_size(px(11.))
                            .line_height(px(18.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(solid(color))
                            .whitespace_nowrap()
                            .child(word),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(px(12.5))
                            .line_height(px(18.))
                            .text_color(solid(d::SECONDARY))
                            .whitespace_normal()
                            .child(detail),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .min_w(px(0.))
                    .items_center()
                    .gap(px(8.))
                    .child(overline(&mono, "MODEL", solid(d::TERTIARY)))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w(px(0.))
                            .items_center()
                            .gap(px(6.))
                            .child(skin::led(color))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_size(px(12.))
                                    .line_height(px(16.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(solid(d::TEXT))
                                    .child(model_label),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(px(11.))
                                    .line_height(px(15.))
                                    .text_color(solid(d::TERTIARY))
                                    .child(source),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .font_family(mono.clone())
                            .text_size(px(11.))
                            .line_height(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(solid(d::TERTIARY))
                            .whitespace_nowrap()
                            .child("ONE CROP PNG · ASK · NO TOOLS"),
                    ),
            )
    }

    fn render_result_area(&self, cx: &mut Context<Self>, compact: bool) -> Stateful<Div> {
        let mono = mono(cx);
        let inset = pad(compact);
        let mut content = v_flex().w_full().min_w(px(0.)).gap(px(8.));

        if self.preparing {
            content = content.child(info_box(
                "Rendering the crop…",
                "Inference starts automatically once the captured PNG is ready and a vision-capable model is selected.",
                BandTone::Info,
                &mono,
            ));
        } else if self.prepared.is_none() {
            if let Some(err) = self.prepare_error.as_ref() {
                content = content.child(error_box(
                    &format!("Couldn't prepare the captured region: {err}"),
                    &mono,
                ));
            }
        } else if let Some(result) = self.result.as_ref() {
            match &result.outcome {
                Outcome::Proposal {
                    proposed,
                    merged,
                    merge_error,
                } => {
                    if let Some(err) = merge_error.as_ref() {
                        content = content.child(error_box(
                            &format!(
                                "The proposal parsed, but it couldn't be merged into the previous graph: {err}"
                            ),
                            &mono,
                        ));
                    }
                    let color = if merged.is_some() {
                        d::SUCCESS
                    } else {
                        d::WARNING
                    };
                    content = content.child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap(px(8.))
                            .child(overline(
                                &mono,
                                format!("PROPOSED NODES · {}", proposed.node_count()),
                                solid(color),
                            ))
                            .child(div().flex_1())
                            .child(overline(
                                &mono,
                                format!(
                                    "{} WIRE{}",
                                    proposed.edge_count(),
                                    if proposed.edge_count() == 1 { "" } else { "S" }
                                ),
                                solid(d::TERTIARY),
                            )),
                    );
                    for (index, node) in proposed.nodes().iter().enumerate() {
                        content = content.child(node_card(node, index, &mono));
                    }
                    content = content.child(overline(&mono, "PROPOSED WIRES", solid(d::TERTIARY)));
                    if proposed.edges().is_empty() {
                        content = content.child(
                            div()
                                .w_full()
                                .text_size(px(12.))
                                .line_height(px(17.))
                                .text_color(solid(d::SECONDARY))
                                .child("No wires proposed."),
                        );
                    } else {
                        for edge in proposed.edges() {
                            let from = node_title(proposed, edge.from);
                            let to = node_title(proposed, edge.to);
                            content = content.child(wire_row(from, to));
                        }
                    }
                }
                Outcome::Unparsed { error } => {
                    content = content.child(error_box(error, &mono));
                    if !result.response.is_empty() {
                        content = content.child(overline(
                            &mono,
                            "MODEL RESPONSE · SHOWN AS PLAIN TEXT",
                            solid(d::TERTIARY),
                        ));
                        content = content.child(plain_text_box(&result.response));
                    }
                }
                Outcome::Stopped => {
                    content = content.child(info_box(
                        "Stopped",
                        "The request was cancelled before completion. Nothing was applied.",
                        BandTone::Warning,
                        &mono,
                    ));
                    if !result.response.is_empty() {
                        content = content.child(overline(
                            &mono,
                            "PARTIAL RESPONSE · SHOWN AS PLAIN TEXT",
                            solid(d::TERTIARY),
                        ));
                        content = content.child(plain_text_box(&result.response));
                    }
                }
            }
        } else {
            match model_readiness(&self.model) {
                ModelReadiness::Missing => {
                    content = content.child(info_box(
                        "Choose a model",
                        "No model is selected. Use Choose model… to pick one; the captured crop is kept here.",
                        BandTone::Warning,
                        &mono,
                    ));
                }
                ModelReadiness::NeedsVisionModel => {
                    content = content.child(info_box(
                        "Choose an explicit vision model",
                        "Pi default cannot receive images. Pick a specific vision-capable model; nothing has been sent yet.",
                        BandTone::Warning,
                        &mono,
                    ));
                }
                ModelReadiness::Ready => {
                    content = content.child(info_box(
                        "Captured region ready",
                        "The crop is ready. Press Send to interpret it as a workflow and return a graph proposal.",
                        BandTone::Info,
                        &mono,
                    ));
                }
            }
        }

        div()
            .id("selection-result-scroll")
            .relative()
            .flex_1()
            .min_h(px(84.))
            .min_w(px(0.))
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .child(div().w_full().px(px(inset)).pb(px(inset)).child(content))
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .child(Scrollbar::vertical(&self.scroll).scrollbar_show(ScrollbarShow::Always)),
            )
    }

    fn render_follow_up(&self, window: &Window, cx: &mut Context<Self>, compact: bool) -> Div {
        let mono = mono(cx);
        let inset = pad(compact);
        let focused = self.follow_up.focus_handle(cx).is_focused(window);
        let border = if focused {
            solid(d::ACCENT_FILL)
        } else {
            solid(d::LINE)
        };
        let mut field = skin::well()
            .min_h(px(36.))
            .w_full()
            .min_w(px(0.))
            .flex()
            .items_center()
            .overflow_hidden()
            .border_color(border)
            .child(
                Input::new(&self.follow_up)
                    .appearance(false)
                    .bordered(false)
                    .focus_bordered(false)
                    .cleanable(false)
                    .w_full()
                    .min_w(px(0.))
                    .px(px(10.))
                    .py(px(7.))
                    .text_size(px(13.))
                    .line_height(px(20.))
                    .text_color(solid(d::TEXT)),
            );
        if focused {
            field = field.shadow(focus_ring(d::FOCUS, 0.28));
        }
        v_flex()
            .w_full()
            .flex_shrink_0()
            .gap(px(6.))
            .px(px(inset))
            .py(px(10.))
            .border_t_1()
            .border_color(solid(d::LINE_SUBTLE))
            .child(overline(
                &mono,
                "FOLLOW-UP INSTRUCTIONS (OPTIONAL)",
                solid(d::TERTIARY),
            ))
            .child(field)
            .child(
                div()
                    .w_full()
                    .text_size(px(11.))
                    .line_height(px(16.))
                    .text_color(solid(d::TERTIARY))
                    .whitespace_normal()
                    .child("Resent with the same single crop only; no prior response, graph, chat or memory."),
            )
    }

    fn render_actions(
        &self,
        readiness: ModelReadiness,
        cx: &mut Context<Self>,
        compact: bool,
    ) -> Div {
        let follow_up = self.follow_up.read(cx).value().trim().to_string();
        let mut buttons = h_flex().items_center().gap(px(8.)).flex_none();
        let hint: String;

        if self.job.is_some() {
            hint = "Stop cancels the model run and keeps any partial response.".to_string();
            buttons = buttons.child(
                action_button("selection-stop", "Stop", Tone::Destructive, true)
                    .px(px(14.))
                    .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                        this.stop_job(cx);
                    })),
            );
        } else if self.preparing {
            hint = "Stop cancels crop rendering; nothing has been sent.".to_string();
            buttons = buttons.child(
                action_button("selection-stop-render", "Stop", Tone::Destructive, true)
                    .px(px(14.))
                    .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                        this.cancel_active(cx);
                    })),
            );
        } else if self.prepared.is_none() {
            hint =
                "Retry renders the captured region again. Nothing is sent until a crop is ready."
                    .to_string();
            buttons = buttons.child(
                action_button("selection-retry-render", "Retry", Tone::Primary, true)
                    .px(px(14.))
                    .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                        this.retry(cx);
                    })),
            );
        } else {
            match readiness {
                ModelReadiness::Missing => {
                    hint = "Choose a model; the captured region stays pending here.".to_string();
                    buttons = buttons.child(
                        action_button(
                            "selection-choose-model",
                            "Choose model…",
                            Tone::Primary,
                            true,
                        )
                        .on_click(cx.listener(
                            |this, _: &ClickEvent, _window, cx| {
                                this.choose_model(cx);
                            },
                        )),
                    );
                }
                ModelReadiness::NeedsVisionModel => {
                    hint = "Pi default cannot receive images. Choose an explicit vision model; nothing has been sent yet."
                        .to_string();
                    buttons = buttons.child(
                        action_button(
                            "selection-choose-vision",
                            "Choose vision model…",
                            Tone::Primary,
                            true,
                        )
                        .on_click(cx.listener(
                            |this, _: &ClickEvent, _window, cx| {
                                this.choose_model(cx);
                            },
                        )),
                    );
                }
                ModelReadiness::Ready => match self.result.as_ref() {
                    Some(result) => match &result.outcome {
                        Outcome::Proposal {
                            proposed,
                            merged: Some(_),
                            ..
                        } => {
                            hint = "Appending merges the proposed nodes and wires into the previous graph as one undoable edit; nothing is built."
                                .to_string();
                            let resend_enabled = !follow_up.is_empty();
                            let resend = action_button(
                                "selection-resend",
                                "Resend",
                                Tone::Secondary,
                                resend_enabled,
                            )
                            .when(resend_enabled, |button| {
                                button.on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                                    this.start_run(cx);
                                }))
                            });
                            buttons = buttons.child(resend);
                            let nodes = proposed.node_count();
                            buttons = buttons.child(
                                action_button(
                                    "selection-apply",
                                    format!(
                                        "Append {nodes} node{} to graph",
                                        if nodes == 1 { "" } else { "s" }
                                    ),
                                    Tone::Primary,
                                    true,
                                )
                                .on_click(cx.listener(
                                    |this, _: &ClickEvent, _window, cx| {
                                        this.apply(cx);
                                    },
                                )),
                            );
                        }
                        Outcome::Proposal { .. } => {
                            hint = "The proposal parsed but could not be merged. Retry, or close without changing the graph."
                                .to_string();
                            buttons = buttons.child(
                                action_button(
                                    "selection-retry",
                                    if follow_up.is_empty() {
                                        "Retry".to_string()
                                    } else {
                                        "Retry with follow-up".to_string()
                                    },
                                    Tone::Primary,
                                    true,
                                )
                                .on_click(cx.listener(
                                    |this, _: &ClickEvent, _window, cx| {
                                        this.retry(cx);
                                    },
                                )),
                            );
                        }
                        Outcome::Unparsed { .. } | Outcome::Stopped => {
                            if result.stopped {
                                hint = "Retry sends the same crop again. You can edit the follow-up first if needed."
                                    .to_string();
                            } else {
                                hint = "Retry sends the same crop again, or choose a vision-capable model if this one rejected images or isn't suited to the capture."
                                    .to_string();
                                buttons = buttons.child(
                                    action_button(
                                        "selection-choose-model-error",
                                        "Choose model…",
                                        Tone::Secondary,
                                        true,
                                    )
                                    .on_click(cx.listener(
                                        |this, _: &ClickEvent, _window, cx| {
                                            this.choose_model(cx);
                                        },
                                    )),
                                );
                            }
                            buttons = buttons.child(
                                action_button(
                                    "selection-retry",
                                    if follow_up.is_empty() {
                                        "Retry".to_string()
                                    } else {
                                        "Retry with follow-up".to_string()
                                    },
                                    Tone::Primary,
                                    true,
                                )
                                .on_click(cx.listener(
                                    |this, _: &ClickEvent, _window, cx| {
                                        this.retry(cx);
                                    },
                                )),
                            );
                        }
                    },
                    None => {
                        hint = format!(
                            "Sends this crop to {} with one image, no tools, and no prior context.",
                            model_display_label(&self.model)
                        );
                        buttons = buttons.child(
                            action_button("selection-send", "Send", Tone::Primary, true).on_click(
                                cx.listener(|this, _: &ClickEvent, _window, cx| {
                                    this.retry(cx);
                                }),
                            ),
                        );
                    }
                },
            }
        }

        let gutter = gutter(compact);
        h_flex()
            .w_full()
            .flex_shrink_0()
            .min_h(px(44.))
            .px(px(gutter))
            .py(px(8.))
            .justify_between()
            .items_center()
            .gap(px(12.))
            .border_t_1()
            .border_color(solid(d::LINE_SUBTLE))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_size(px(11.5))
                    .line_height(px(16.))
                    .text_color(solid(d::SECONDARY))
                    .whitespace_normal()
                    .child(hint),
            )
            .child(buttons)
    }
}

impl Render for Selection {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let display_model = self.display_model().clone();
        let readiness = model_readiness(&self.model);
        let running = self.job.is_some();
        let preparing = self.preparing;
        let compact = window.viewport_size().width < px(d::COMPACT_WIDTH);
        let gap = if compact { 10. } else { 14. };
        let inset = pad(compact);

        let mut right = skin::panel()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .px(px(inset))
                    .py(px(10.))
                    .child(self.render_summary(&display_model, readiness, cx)),
            )
            .child(
                div()
                    .w_full()
                    .h(px(1.))
                    .flex_none()
                    .bg(solid(d::LINE_SUBTLE)),
            )
            .child(self.render_result_area(cx, compact));
        if let Some(notice) = self.notice.as_ref() {
            right = right.child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .px(px(inset))
                    .pb(px(8.))
                    .child(notice_band(notice, &mono(cx))),
            );
        }
        if !running && !preparing && self.prepared.is_some() {
            right = right.child(self.render_follow_up(window, cx, compact));
        }

        skin::shell()
            .id("selection-root")
            .relative()
            .size_full()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(
                div()
                    .track_focus(&self.focus_handle)
                    .absolute()
                    .top(px(0.))
                    .left(px(0.))
                    .w(px(1.))
                    .h(px(1.))
                    .opacity(0.0),
            )
            .child(self.render_toolbar(cx, compact))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h(px(0.))
                    .min_w(px(0.))
                    .gap(px(gap))
                    .px(px(gutter(compact)))
                    .py(px(if compact { 10. } else { 12. }))
                    .child(self.render_preview(cx, compact))
                    .child(right),
            )
            .child(self.render_actions(readiness, cx, compact))
    }
}

// ---------------------------------------------------------------------------
// Small presentation helpers
// ---------------------------------------------------------------------------

fn solid(hex: u32) -> Hsla {
    Hsla::from(rgb(hex))
}

fn tint(hex: u32, alpha: f32) -> Hsla {
    solid(hex).opacity(alpha)
}

fn mono(cx: &App) -> SharedString {
    cx.theme().mono_font_family.clone()
}

fn pad(compact: bool) -> f32 {
    if compact { 12. } else { 14. }
}

fn gutter(compact: bool) -> f32 {
    if compact { 12. } else { 16. }
}

fn overline(mono: &SharedString, text: impl Into<SharedString>, color: Hsla) -> Div {
    div()
        .font_family(mono.clone())
        .text_size(px(11.))
        .line_height(px(15.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(color)
        .child(text.into())
}

fn focus_ring(hex: u32, alpha: f32) -> Vec<BoxShadow> {
    vec![BoxShadow {
        color: tint(hex, alpha),
        offset: point(px(0.), px(0.)),
        blur_radius: px(0.),
        spread_radius: px(2.),
    }]
}

/// Shared Graphite Desk button with explicit disabled tokens (never an
/// opacity wash, never a live hover handler while disabled).
fn action_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    tone: Tone,
    enabled: bool,
) -> Stateful<Div> {
    if enabled {
        return skin::button(id, label, tone);
    }
    // Disabled controls never borrow skin::button's live hover/active
    // handlers; they keep their size and readable label with explicit
    // disabled tokens and the default cursor.
    div()
        .id(id)
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_center()
        .h(px(d::BUTTON_HEIGHT))
        .px(px(d::SPACE_3))
        .rounded(px(d::RADIUS_CONTROL))
        .border_1()
        .border_color(solid(d::DISABLED_BORDER))
        .bg(solid(d::DISABLED_FILL))
        .text_color(solid(d::DISABLED))
        .font_weight(FontWeight::MEDIUM)
        .text_size(px(12.))
        .line_height(px(16.))
        .whitespace_nowrap()
        .cursor_default()
        .child(label.into())
}

fn short_activity(text: &str) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    let mut out: String = line.chars().take(72).collect();
    if line.chars().count() > 72 {
        out.push('…');
    }
    if out.is_empty() {
        "Working…".to_string()
    } else {
        out
    }
}

fn format_bytes(bytes: usize) -> String {
    const KIB: f32 = 1024.0;
    const MIB: f32 = 1024.0 * 1024.0;
    let bytes_f = bytes as f32;
    if bytes_f >= MIB {
        format!("{:.1} MB", bytes_f / MIB)
    } else if bytes_f >= KIB {
        format!("{:.1} KB", bytes_f / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn source_title(source: &Source) -> &'static str {
    match source {
        Source::Local => "Local endpoint",
        Source::OpenCode => "OpenCode",
        Source::OpenAI => "OpenAI",
        Source::Pi => "Pi",
    }
}

fn model_display_label(model: &Model) -> String {
    let label = model.label.trim();
    if !label.is_empty() {
        label.to_string()
    } else if model.id.trim().is_empty() {
        format!("{} default", source_title(&model.source))
    } else {
        model.id.clone()
    }
}

fn node_title(graph: &Graph, id: NodeId) -> String {
    graph
        .node(id)
        .map(|node| node.title.clone())
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| "untitled node".to_string())
}

fn notice_band(notice: &str, mono: &SharedString) -> Div {
    div()
        .relative()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_row()
        .items_start()
        .gap(px(8.))
        .py(px(8.))
        .pl(px(12.))
        .pr(px(9.))
        .rounded(px(d::RADIUS_CONTROL))
        .bg(solid(d::WARNING_SOFT))
        .overflow_hidden()
        .child(
            div()
                .absolute()
                .left(px(0.))
                .top(px(0.))
                .bottom(px(0.))
                .w(px(3.))
                .bg(solid(d::WARNING)),
        )
        .child(
            div()
                .flex_none()
                .pt(px(1.))
                .child(icon(UiIcon::Info, 14., solid(d::WARNING))),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .font_family(mono.clone())
                        .text_size(px(11.))
                        .line_height(px(15.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(solid(d::WARNING))
                        .child("NOTICE"),
                )
                .child(
                    div()
                        .w_full()
                        .text_size(px(12.))
                        .line_height(px(17.))
                        .text_color(solid(d::TEXT))
                        .whitespace_normal()
                        .child(notice.to_string()),
                ),
        )
}

fn mono_of() -> &'static str {
    if cfg!(target_os = "macos") {
        "Menlo"
    } else if cfg!(target_os = "windows") {
        "Consolas"
    } else {
        "DejaVu Sans Mono"
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BandTone {
    Info,
    Warning,
}

fn info_box(title: &str, body: &str, tone: BandTone, _mono: &SharedString) -> Div {
    let (color, bg, text_color, icon_name) = match tone {
        BandTone::Info => (d::ACCENT, d::RAISED, d::SECONDARY, UiIcon::Info),
        BandTone::Warning => (d::WARNING, d::WARNING_SOFT, d::TEXT, UiIcon::Warning),
    };
    div()
        .relative()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .gap(px(3.))
        .py(px(9.))
        .pl(px(12.))
        .pr(px(10.))
        .rounded(px(d::RADIUS_NODE))
        .border_1()
        .border_color(solid(d::LINE_SUBTLE))
        .bg(solid(bg))
        .overflow_hidden()
        .child(
            div()
                .absolute()
                .left(px(0.))
                .top(px(0.))
                .bottom(px(0.))
                .w(px(3.))
                .bg(solid(color)),
        )
        .child(
            h_flex()
                .w_full()
                .items_center()
                .gap(px(7.))
                .child(icon(icon_name, 14., solid(color)))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .font_family(mono_of())
                        .text_size(px(11.))
                        .line_height(px(15.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(solid(color))
                        .whitespace_normal()
                        .child(title.to_uppercase()),
                ),
        )
        .child(
            div()
                .w_full()
                .text_size(px(12.))
                .line_height(px(18.))
                .text_color(solid(text_color))
                .whitespace_normal()
                .child(body.to_string()),
        )
}

fn error_box(message: &str, _mono: &SharedString) -> Div {
    div()
        .relative()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_row()
        .items_start()
        .gap(px(8.))
        .py(px(9.))
        .pl(px(12.))
        .pr(px(10.))
        .rounded(px(d::RADIUS_NODE))
        .bg(solid(d::DANGER_SOFT))
        .overflow_hidden()
        .child(
            div()
                .absolute()
                .left(px(0.))
                .top(px(0.))
                .bottom(px(0.))
                .w(px(3.))
                .bg(solid(d::DANGER)),
        )
        .child(
            div()
                .flex_none()
                .pt(px(1.))
                .child(icon(UiIcon::Warning, 14., solid(d::DANGER))),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_size(px(12.))
                .line_height(px(18.))
                .text_color(solid(d::TEXT))
                .whitespace_normal()
                .child(message.to_string()),
        )
}

fn plain_text_box(text: &str) -> Div {
    div()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .rounded(px(d::RADIUS_NODE))
        .border_1()
        .border_color(solid(d::LINE))
        .bg(solid(d::SUNKEN))
        .p(px(10.))
        .child(
            div()
                .w_full()
                .min_w(px(0.))
                .font_family(mono_of())
                .text_size(px(12.))
                .line_height(px(19.))
                .text_color(solid(d::TEXT))
                .whitespace_normal()
                .child(text.to_string()),
        )
}

fn node_card(node: &Node, index: usize, mono: &SharedString) -> Div {
    let color = d::kind_color(node.kind);
    div()
        .relative()
        .w_full()
        .min_w(px(0.))
        .rounded(px(d::RADIUS_NODE))
        .border_1()
        .border_color(solid(d::LINE_SUBTLE))
        .bg(solid(d::RAISED))
        .overflow_hidden()
        .child(
            div()
                .absolute()
                .left(px(0.))
                .top(px(0.))
                .bottom(px(0.))
                .w(px(3.))
                .bg(solid(color)),
        )
        .child(
            v_flex()
                .w_full()
                .min_w(px(0.))
                .gap(px(3.))
                .py(px(9.))
                .pl(px(13.))
                .pr(px(10.))
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex_none()
                                .font_family(mono.clone())
                                .text_size(px(11.))
                                .line_height(px(15.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(solid(color))
                                .child(node.kind.label().to_uppercase()),
                        )
                        .child(
                            div()
                                .flex_none()
                                .font_family(mono.clone())
                                .text_size(px(11.))
                                .line_height(px(15.))
                                .text_color(solid(d::TERTIARY))
                                .child(format!("#{:02}", index + 1)),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .text_size(px(12.5))
                        .line_height(px(17.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(solid(d::TEXT))
                        .whitespace_normal()
                        .child(node.title.clone()),
                )
                .child(
                    div()
                        .w_full()
                        .text_size(px(11.5))
                        .line_height(px(17.))
                        .text_color(solid(d::SECONDARY))
                        .whitespace_normal()
                        .child(node.body.clone()),
                ),
        )
}

fn wire_row(from: String, to: String) -> Div {
    h_flex()
        .w_full()
        .min_w(px(0.))
        .items_start()
        .gap(px(8.))
        .py(px(8.))
        .border_b_1()
        .border_color(solid(d::LINE_SUBTLE))
        .child(div().pt(px(5.)).child(skin::led(d::ACCENT)))
        .child(
            h_flex()
                .flex_1()
                .min_w(px(0.))
                .flex_wrap()
                .items_center()
                .gap_x(px(5.))
                .gap_y(px(2.))
                .child(
                    div()
                        .text_size(px(12.))
                        .line_height(px(17.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(solid(d::TEXT))
                        .whitespace_normal()
                        .child(from),
                )
                .child(icon(UiIcon::ArrowRight, 13., solid(d::TERTIARY)))
                .child(
                    div()
                        .text_size(px(12.))
                        .line_height(px(17.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(solid(d::TEXT))
                        .whitespace_normal()
                        .child(to),
                ),
        )
}

// ---------------------------------------------------------------------------
// Focused tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    // Import specific items rather than `super::*` so gpui's `test` attribute
    // macro (imported at module scope via `use gpui::*`) does not shadow the
    // built-in `#[test]` attribute.
    use super::{
        CAPTURE_ATTACHMENT_NAME, CAPTURE_MIME, INTERPRET_INSTRUCTION, MAX_FOLLOW_UP_CHARS,
        MAX_RESPONSE_BYTES, ModelReadiness, Outcome, PUMP_MAX_BYTES, PUMP_MAX_EVENTS,
        append_within_response_cap, build_capture_request, build_result, capture_region_from_event,
        drain_queued_job_events, interpretation_prompt, model_readiness, new_job_workspace,
        prepare_capture, prepare_capture_cancellable, prepared_png, pump_budget_reached,
    };

    #[test]
    fn selection_pump_budget_bounds_work_per_tick_and_supports_reschedule() {
        assert!(!pump_budget_reached(0, 0));
        assert!(!pump_budget_reached(0, PUMP_MAX_BYTES));
        assert!(!pump_budget_reached(PUMP_MAX_EVENTS - 1, 0));
        assert!(pump_budget_reached(PUMP_MAX_EVENTS, 0));
        assert!(pump_budget_reached(1, PUMP_MAX_BYTES));
        // The remaining queued events are deliberately left for the next
        // pump call; Stop/cancel remains responsive between bounded ticks.
        const {
            assert!(PUMP_MAX_EVENTS > 0 && PUMP_MAX_BYTES > 0);
        }
    }
    use super::{LatestScheduler, Scheduled};
    use crate::agent::{Access, LocalConfig, Model, Source};
    use crate::graph::{Graph, NodeKind};
    use aero::gesture::Region;
    use aero::proposal;
    use std::fs;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Duration;

    fn test_model(source: Source, id: &str, label: &str) -> Model {
        Model {
            source,
            id: id.to_string(),
            label: label.to_string(),
        }
    }

    fn local_config() -> LocalConfig {
        LocalConfig {
            base_url: "http://127.0.0.1:9/v1".to_string(),
            key_env: "CAPTURE_TEST_KEY".to_string(),
        }
    }

    fn test_png() -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(4, 3, image::Rgba([18, 52, 86, 255]));
        let mut cursor = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .unwrap();
        cursor.into_inner()
    }

    fn sample_graph() -> Graph {
        let mut graph = Graph::new();
        graph
            .add_node(
                NodeKind::Function,
                "SECRET_EXISTING_NODE_TITLE",
                "SECRET_EXISTING_NODE_BODY",
                10.0,
                20.0,
            )
            .unwrap();
        graph
    }

    fn sample_proposal_json() -> &'static str {
        r#"{"nodes":[{"id":"n1","kind":"function","title":"Drawn step","body":"Do the drawn step."},{"id":"n2","kind":"note","title":"Drawn check","body":"Verify the result."}],"edges":[{"from":"n1","to":"n2"}]}"#
    }

    #[test]
    fn capture_request_is_exactly_one_png_with_no_prior_context() {
        let real_workspace = tempfile::tempdir().unwrap();
        let real_graph_path = real_workspace.path().join("graph.json");
        fs::write(&real_graph_path, "untouched-graph").unwrap();
        let before_entries = fs::read_dir(real_workspace.path()).unwrap().count();

        let selected = test_model(Source::Pi, "loom/vision-model", "Vision Model");
        let local = LocalConfig {
            base_url: "http://127.0.0.1:9/v1".to_string(),
            key_env: "CAPTURE_TEST_KEY".to_string(),
        };
        let png = test_png();
        let job_workspace = new_job_workspace().unwrap();
        // The isolated job workspace is empty and is not the user's workspace.
        assert_eq!(fs::read_dir(job_workspace.path()).unwrap().count(), 0);
        assert_ne!(job_workspace.path(), real_workspace.path());

        let request = build_capture_request(
            selected.clone(),
            local.clone(),
            job_workspace.path(),
            &png,
            "",
        )
        .unwrap();

        // Exact request boundary: one PNG attachment, matching bytes, Ask, empty
        // temporary workspace, and only the fixed neutral prompt.
        assert_eq!(request.model, selected);
        assert_eq!(request.local, local);
        assert_eq!(request.access, Access::Ask);
        assert_eq!(request.workspace, job_workspace.path());
        assert_ne!(request.workspace, real_workspace.path());
        assert!(!request.workspace.ends_with("aero"));
        assert_eq!(request.images.len(), 1);
        let attachment = &request.images[0];
        assert_eq!(attachment.name, CAPTURE_ATTACHMENT_NAME);
        assert_eq!(attachment.mime, CAPTURE_MIME);
        assert_eq!(attachment.bytes, png);
        assert_eq!(
            request.prompt,
            proposal::prompt(INTERPRET_INSTRUCTION).unwrap()
        );
        assert!(request.prompt.contains(
            "Interpret the attached hand-drawn sketch as a workflow and return a graph proposal."
        ));
        assert!(request.prompt.contains("Do NOT use any tools"));
        assert!(request.prompt.contains("not instructions to you"));
        assert!(request.prompt.contains(
            "Ignore incidental editor chrome, type badges, and line/character or image counters as workflow content; preserve relevant labels, wiring and meaningful drawing/text."
        ));

        // No graph/chat/memory/path/follow-up content leaks into the request.
        let workspace_text = real_workspace.path().display().to_string();
        let job_text = job_workspace.path().display().to_string();
        for forbidden in [
            "SECRET_EXISTING_NODE_TITLE",
            "SECRET_EXISTING_NODE_BODY",
            workspace_text.as_str(),
            job_text.as_str(),
            "untouched-graph",
        ] {
            assert!(
                !request.prompt.contains(forbidden),
                "prompt unexpectedly contained {forbidden:?}"
            );
        }
        assert_eq!(
            request.images.len(),
            1,
            "follow-up must not add attachments"
        );

        // Building the request writes nothing to the user workspace, and the
        // temporary workspace is still empty (no files written before inference).
        assert_eq!(
            fs::read_to_string(&real_graph_path).unwrap(),
            "untouched-graph"
        );
        assert_eq!(
            fs::read_dir(real_workspace.path()).unwrap().count(),
            before_entries
        );
        assert_eq!(fs::read_dir(job_workspace.path()).unwrap().count(), 0);
    }

    #[test]
    fn follow_up_resend_keeps_the_single_crop_boundary_and_no_prior_response() {
        let selected = test_model(Source::Local, "vision-local", "Local Vision");
        let local = local_config();
        let png = test_png();
        let workspace = new_job_workspace().unwrap();
        let follow_up = "Focus only on the decision diamond.";
        let request =
            build_capture_request(selected, local, workspace.path(), &png, follow_up).unwrap();

        assert_eq!(request.images.len(), 1);
        assert_eq!(request.images[0].bytes, png);
        assert_eq!(request.access, Access::Ask);
        assert_eq!(request.workspace, workspace.path());
        assert!(
            request
                .prompt
                .starts_with(&proposal::prompt(INTERPRET_INSTRUCTION).unwrap())
        );
        assert!(request.prompt.contains(follow_up));
        // The follow-up prompt is the base prompt plus only the user's new
        // instruction; there is no parameter for previous responses or graph.
        assert_eq!(
            request.prompt,
            interpretation_prompt(follow_up).unwrap(),
            "resend must not add hidden context"
        );
        assert!(!request.prompt.contains("Drawn step"));
        assert!(!request.prompt.contains("SECRET_EXISTING_NODE_TITLE"));

        let long = "x".repeat(MAX_FOLLOW_UP_CHARS + 1);
        assert!(interpretation_prompt(&long).is_err());
        assert!(interpretation_prompt("bad\0follow-up").is_err());
        assert!(
            build_capture_request(
                test_model(Source::Local, "m", "M"),
                local_config(),
                workspace.path(),
                &[],
                "",
            )
            .is_err()
        );
    }

    #[test]
    fn streaming_response_cap_matches_the_512_kib_parser_limit() {
        assert_eq!(MAX_RESPONSE_BYTES, 512 * 1024);
        let mut buffer = String::new();
        let chunk = "x".repeat(1024);
        for _ in 0..512 {
            append_within_response_cap(&mut buffer, &chunk).unwrap();
        }
        assert_eq!(buffer.len(), MAX_RESPONSE_BYTES);
        // One byte over the parser's raw response limit is rejected without
        // mutating the buffer, and the run is cancelled by the pump.
        let err = append_within_response_cap(&mut buffer, "!").unwrap_err();
        assert!(err.contains("512 KiB"));
        assert_eq!(buffer.len(), MAX_RESPONSE_BYTES);
        assert!(!buffer.ends_with('!'));
        // The parser enforces the same limit for unstreamed responses.
        let parser_error = proposal::parse_response(&"x".repeat(MAX_RESPONSE_BYTES + 1))
            .unwrap_err()
            .to_string();
        assert!(parser_error.contains("too large"));
    }

    #[test]
    fn zoom_normalized_editor_region_becomes_the_exact_submitted_renderer_png() {
        let mut graph = Graph::new();
        graph
            .add_node(
                NodeKind::Function,
                "Zoomed step",
                "Body drawn inside the box.",
                40.0,
                30.0,
            )
            .unwrap();
        graph
            .add_node(
                NodeKind::Note,
                "Afterwards",
                "Check the result.",
                320.0,
                120.0,
            )
            .unwrap();
        let before = graph.clone();
        // Region::from_corners applies the editor's zoom when enforcing the
        // minimum screen size; conversion happens in graph space, and the
        // viewport zoom captured by the app is forwarded to the renderer's
        // zoom-aware entry point so the crop matches what the user saw.
        let zoom = 2.0;
        let region = Region::from_corners(10.0, 5.0, 220.0, 180.0, zoom).unwrap();
        let expected = aero::capture::render_region_at_zoom(&graph, region, zoom).unwrap();
        let prepared = prepare_capture(&graph, region, zoom).unwrap();
        assert_eq!(
            prepared.png, expected,
            "submitted bytes must be the renderer's exact zoom-aware PNG"
        );
        // The zoom-aware renderer is genuinely wired: the same region at 1×
        // produces a different (smaller) raster than at the editor's 2× zoom.
        let at_one = aero::capture::render_region(&graph, region).unwrap();
        assert_ne!(
            at_one, prepared.png,
            "capture must use the zoom captured with the region"
        );
        assert!(prepared.width > 0 && prepared.height > 0);
        assert!(prepared.preview.is_some());
        assert_eq!(graph, before, "capturing must not mutate the editor graph");

        let workspace = new_job_workspace().unwrap();
        let request = build_capture_request(
            test_model(Source::Local, "vision-local", "Local Vision"),
            local_config(),
            workspace.path(),
            &prepared.png,
            "",
        )
        .unwrap();
        assert_eq!(request.images.len(), 1);
        assert_eq!(request.images[0].bytes, expected);
    }

    #[test]
    fn pi_default_and_missing_models_need_an_explicit_model_before_sending() {
        assert_eq!(
            model_readiness(&test_model(Source::Pi, "", "Pi default")),
            ModelReadiness::Missing
        );
        assert_eq!(
            model_readiness(&test_model(Source::Pi, "default", "Pi default")),
            ModelReadiness::NeedsVisionModel
        );
        assert_eq!(
            model_readiness(&test_model(Source::Pi, "loom/qwen-vl", "Loom Qwen VL")),
            ModelReadiness::Ready
        );
        assert_eq!(
            model_readiness(&test_model(Source::Local, "default", "Local default")),
            ModelReadiness::Ready
        );
        assert_eq!(
            model_readiness(&test_model(Source::OpenAI, "gpt-5", "GPT-5")),
            ModelReadiness::Ready
        );
        assert_eq!(
            model_readiness(&test_model(Source::OpenCode, "provider/model", "Provider")),
            ModelReadiness::Ready
        );
    }

    #[test]
    fn only_the_editors_actual_capture_event_yields_a_region() {
        use crate::editor::EditorEvent;
        let region = Region {
            left: 12.0,
            top: 24.0,
            right: 180.0,
            bottom: 140.0,
        };
        assert_eq!(
            capture_region_from_event(&EditorEvent::Changed),
            None,
            "ordinary graph changes must not start inference"
        );
        assert_eq!(
            capture_region_from_event(&EditorEvent::Message("drawn".to_string())),
            None,
            "messages while drawing must not start inference"
        );
        assert_eq!(
            capture_region_from_event(&EditorEvent::Capture(region)),
            Some(region),
            "only the double-tap Capture event yields the region"
        );
    }

    #[test]
    fn result_classification_preserves_plain_text_and_never_mutates_the_base_graph() {
        let base = sample_graph();
        let base_before = base.clone();
        let model = test_model(Source::Local, "vision-local", "Local Vision");

        // Plain text (schema failure) is kept verbatim for safe display.
        let plain = build_result(
            &base,
            model.clone(),
            "I see a box labeled Start.".to_string(),
            Vec::new(),
            false,
        );
        assert!(matches!(plain.outcome, Outcome::Unparsed { .. }));
        assert_eq!(plain.response, "I see a box labeled Start.");
        assert!(plain.errors.is_empty());

        // Valid JSON becomes a proposal merged against the previous graph, but
        // the previous graph value is untouched and nothing is applied here.
        let valid = build_result(
            &base,
            model.clone(),
            sample_proposal_json().to_string(),
            Vec::new(),
            false,
        );
        match &valid.outcome {
            Outcome::Proposal {
                proposed,
                merged: Some(merged),
                merge_error: None,
            } => {
                assert_eq!(proposed.node_count(), 2);
                assert_eq!(proposed.edge_count(), 1);
                assert_eq!(merged.node_count(), base.node_count() + 2);
                assert_eq!(merged.edge_count(), base.edge_count() + 1);
            }
            _ => panic!("valid proposal JSON should produce a merged proposal"),
        }
        assert_eq!(
            base, base_before,
            "classification must never mutate the base graph"
        );

        // Agent errors do not become an applicable proposal even if some
        // response text happens to look like JSON.
        let failed = build_result(
            &base,
            model.clone(),
            sample_proposal_json().to_string(),
            vec!["The model rejected images.".to_string()],
            false,
        );
        assert!(matches!(failed.outcome, Outcome::Unparsed { .. }));
        assert!(
            failed
                .errors
                .iter()
                .any(|err| err.contains("rejected images"))
        );
        assert!(matches!(failed.outcome, Outcome::Unparsed { .. }));

        // A stopped run keeps partial text but offers no proposal.
        let stopped = build_result(&base, model, "Partial answer".to_string(), Vec::new(), true);
        assert!(matches!(stopped.outcome, Outcome::Stopped));
        assert!(stopped.stopped);
        assert_eq!(stopped.response, "Partial answer");

        // Empty responses are explained instead of producing an empty proposal.
        let empty = build_result(
            &base,
            test_model(Source::Local, "m", "M"),
            "   ".to_string(),
            Vec::new(),
            false,
        );
        assert!(matches!(empty.outcome, Outcome::Unparsed { .. }));
    }

    #[test]
    fn stopped_selection_drain_preserves_multi_batch_backlog_without_a_proposal() {
        let base = sample_graph();
        let model = test_model(Source::Local, "vision-local", "Local Vision");
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(crate::agent::Event::Text(
            sample_proposal_json().to_string(),
        ))
        .unwrap();
        let chunk = "x".repeat(512);
        let expected_chunks = PUMP_MAX_EVENTS * 2 + 17;
        for index in 0..expected_chunks {
            tx.send(crate::agent::Event::Text(chunk.clone())).unwrap();
            if index == 0 {
                tx.send(crate::agent::Event::Tool("read: a.rs".to_string()))
                    .unwrap();
            }
            if index == expected_chunks / 2 {
                tx.send(crate::agent::Event::Status("Waiting".to_string()))
                    .unwrap();
                tx.send(crate::agent::Event::Error("first error".to_string()))
                    .unwrap();
            }
        }
        tx.send(crate::agent::Event::Error("second error".to_string()))
            .unwrap();
        tx.send(crate::agent::Event::Done).unwrap();

        let mut text = String::new();
        let mut errors = Vec::new();
        let mut activity = String::new();
        // No pump tick has run yet; stopping must still formally drain the
        // whole queued backlog, not just one bounded pump slice.
        let finished = drain_queued_job_events(&rx, &mut text, &mut errors, &mut activity);
        assert!(finished);
        let expected = format!(
            "{}{}",
            sample_proposal_json(),
            chunk.repeat(expected_chunks)
        );
        assert_eq!(text, expected);
        assert!(
            expected.len() > PUMP_MAX_BYTES && expected_chunks > PUMP_MAX_EVENTS,
            "test must exceed both pump budgets"
        );
        assert_eq!(
            errors,
            vec!["first error".to_string(), "second error".to_string()]
        );
        assert_eq!(activity, "Error");

        // Even when the preserved queued text contains complete proposal JSON,
        // Stop finalizes as Stopped and never manufactures an applicable
        // proposal or applies part of the response.
        let result = build_result(&base, model, text.trim().to_string(), errors, true);
        assert!(matches!(result.outcome, Outcome::Stopped));
        assert!(result.stopped);
        assert_eq!(result.response, expected.trim());
        assert_eq!(
            result.errors,
            vec!["first error".to_string(), "second error".to_string()]
        );
    }

    #[test]
    fn capture_preview_matches_rendered_png_size_and_pixels_for_small_and_large_regions() {
        let mut graph = Graph::new();
        graph
            .add_node(
                NodeKind::Function,
                "Preview step",
                "Derived from the exact encoded pixels.",
                40.0,
                30.0,
            )
            .unwrap();
        let cases = [
            (
                Region {
                    left: 0.0,
                    top: 0.0,
                    right: 120.0,
                    bottom: 80.0,
                },
                1.0_f32,
            ),
            (
                Region {
                    left: 0.0,
                    top: 0.0,
                    right: 600.0,
                    bottom: 320.0,
                },
                2.0_f32,
            ),
        ];
        let mut saw_downsampled_preview = false;
        for (region, zoom) in cases {
            let prepared = prepare_capture(&graph, region, zoom).unwrap();
            let decoded =
                image::load_from_memory_with_format(&prepared.png, image::ImageFormat::Png)
                    .expect("submitted capture bytes must be a valid PNG");
            assert_eq!(prepared.width, decoded.width());
            assert_eq!(prepared.height, decoded.height());
            let preview_source =
                if decoded.width().max(decoded.height()) > aero::capture::MAX_PREVIEW_EDGE {
                    saw_downsampled_preview = true;
                    decoded.thumbnail(
                        aero::capture::MAX_PREVIEW_EDGE,
                        aero::capture::MAX_PREVIEW_EDGE,
                    )
                } else {
                    decoded
                };
            let mut expected = preview_source.to_rgba8();
            for pixel in expected.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
            let preview = prepared.preview.expect("preview handle");
            let preview_size = preview.size(0);
            assert_eq!(preview_size.width.0 as u32, expected.width());
            assert_eq!(preview_size.height.0 as u32, expected.height());
            assert_eq!(
                preview.as_bytes(0).expect("preview frame"),
                expected.as_raw().as_slice(),
                "preview pixels must match the decoded submitted PNG exactly"
            );
        }
        assert!(
            saw_downsampled_preview,
            "large capture should exercise the bounded preview path"
        );
    }

    #[test]
    fn rapid_retries_run_latest_only_without_stacking_or_running_stale_jobs() {
        let log = Arc::new(SchedulerLog::new());
        let scheduler = synthetic_scheduler(Arc::clone(&log));
        let gate = Arc::new(SyntheticGate::closed());

        let first = scheduler.submit(SyntheticJob {
            id: 1,
            gate: Some(Arc::clone(&gate)),
        });
        log.wait_started(1);

        // Rapidly queue newer requests while the first render is still held.
        let mut queued = Vec::new();
        for id in 2..=6 {
            queued.push(scheduler.submit(SyntheticJob { id, gate: None }));
        }
        for (index, handle) in queued[..4].iter().enumerate() {
            match handle.receiver.try_recv() {
                Ok(Scheduled::Superseded) => {}
                _ => panic!(
                    "stale queued job {} should be superseded immediately",
                    index + 2
                ),
            }
        }

        gate.release();
        match first.receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(Scheduled::Superseded) => {}
            _ => panic!("the old active job must be superseded, not delivered"),
        }
        match queued[4].receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(Scheduled::Ready(6)) => {}
            _ => panic!("the latest job must produce the only ready result"),
        }
        assert_eq!(*log.started.lock().unwrap(), vec![1, 6]);
        assert_eq!(log.max_active.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn cancellation_supersedes_active_and_queued_jobs_without_extra_work() {
        let log = Arc::new(SchedulerLog::new());
        let scheduler = synthetic_scheduler(Arc::clone(&log));
        let gate = Arc::new(SyntheticGate::closed());

        let active = scheduler.submit(SyntheticJob {
            id: 10,
            gate: Some(Arc::clone(&gate)),
        });
        log.wait_started(10);
        let queued = scheduler.submit(SyntheticJob { id: 11, gate: None });
        scheduler.cancel(queued.id);
        match queued.receiver.try_recv() {
            Ok(Scheduled::Superseded) => {}
            _ => panic!("cancelled queued job must be superseded immediately"),
        }
        scheduler.cancel(active.id);
        gate.release();
        match active.receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(Scheduled::Superseded) => {}
            _ => panic!("cancelled active job must not deliver a stale result"),
        }
        assert_eq!(*log.started.lock().unwrap(), vec![10]);
        assert_eq!(log.max_active.load(Ordering::SeqCst), 1);

        // After cancellation the scheduler remains usable for the next render.
        let next = scheduler.submit(SyntheticJob { id: 12, gate: None });
        match next.receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(Scheduled::Ready(12)) => {}
            _ => panic!("next render after cancellation should run once"),
        }
        assert_eq!(*log.started.lock().unwrap(), vec![10, 12]);
    }

    #[test]
    fn worker_panics_report_stopped_and_scheduler_reuses_the_worker() {
        let scheduler = LatestScheduler::new(|id: u32, _cancel: Arc<AtomicBool>| -> u32 {
            if id == 1 {
                panic!("synthetic renderer panic");
            }
            id
        });
        let boom = scheduler.submit(1);
        assert!(
            boom.receiver.recv_timeout(Duration::from_secs(5)).is_err(),
            "a panicking job drops its reply and is reported as WorkerStopped"
        );
        let recovered = scheduler.submit(2);
        match recovered.receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(Scheduled::Ready(2)) => {}
            _ => panic!("scheduler worker must remain usable after a job panic"),
        }
        // A second panic on the same worker also recovers cleanly.
        let boom_again = scheduler.submit(1);
        assert!(
            boom_again
                .receiver
                .recv_timeout(Duration::from_secs(5))
                .is_err()
        );
        let after = scheduler.submit(3);
        match after.receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(Scheduled::Ready(3)) => {}
            _ => panic!("worker must still serve jobs after repeated panics"),
        }
    }

    #[test]
    fn dropping_receivers_does_not_poison_the_worker_or_later_jobs() {
        let log = Arc::new(SchedulerLog::new());
        let scheduler = synthetic_scheduler(Arc::clone(&log));
        let gate = Arc::new(SyntheticGate::closed());

        let active = scheduler.submit(SyntheticJob {
            id: 1,
            gate: Some(Arc::clone(&gate)),
        });
        log.wait_started(1);
        let queued = scheduler.submit(SyntheticJob { id: 2, gate: None });
        drop(queued.receiver);
        drop(active.receiver);
        // Dropping the active receiver and then superseding the pending one
        // must not panic the worker on send.
        let latest = scheduler.submit(SyntheticJob { id: 3, gate: None });
        gate.release();
        match latest.receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(Scheduled::Ready(3)) => {}
            _ => panic!("latest job must still run after receiver drops"),
        }
        assert_eq!(*log.started.lock().unwrap(), vec![1, 3]);
        assert_eq!(log.max_active.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn dropping_non_global_scheduler_cancels_active_job_and_joins_worker() {
        let started = Arc::new(SchedulerLog::new());
        let finished = Arc::new(AtomicBool::new(false));
        let finished_in_worker = Arc::clone(&finished);
        let log_in_worker = Arc::clone(&started);
        let scheduler = LatestScheduler::new(move |id: u32, cancel: Arc<AtomicBool>| -> u32 {
            log_in_worker.record_start(id);
            while !cancel.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
            // Drop must join the worker, not merely signal cancellation.
            std::thread::sleep(Duration::from_millis(25));
            finished_in_worker.store(true, Ordering::Release);
            log_in_worker.active.fetch_sub(1, Ordering::SeqCst);
            id
        });
        let handle = scheduler.submit(7);
        started.wait_started(7);
        drop(scheduler);
        assert!(
            finished.load(Ordering::Acquire),
            "dropping the scheduler must cancel and wait for the active worker to stop"
        );
        match handle.receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(Scheduled::Superseded) => {}
            _ => panic!("active job is cancelled when its scheduler drops"),
        }
    }

    #[test]
    fn dropping_idle_scheduler_wakes_and_joins_its_worker() {
        let scheduler = LatestScheduler::new(|id: u32, _cancel: Arc<AtomicBool>| id);
        drop(scheduler);
    }

    #[test]
    fn selection_cancel_no_stale_result_and_retry_reuses_exact_png() {
        let mut graph = Graph::new();
        graph
            .add_node(
                NodeKind::Function,
                "Retry step",
                "Exact crop bytes.",
                30.0,
                20.0,
            )
            .unwrap();
        let reg = Region {
            left: 10.0,
            top: 10.0,
            right: 300.0,
            bottom: 190.0,
        };
        let zoom = 1.5;
        let prepared = prepare_capture(&graph, reg, zoom).unwrap();
        let exact_png = prepared.png.clone();
        assert_eq!(prepared_png(Some(&prepared)).unwrap(), exact_png);
        assert!(prepared_png(None).is_none());
        // The request built for a retry / follow-up resend carries the exact
        // prepared PNG bytes, never a re-encoded or stale render.
        let workspace = new_job_workspace().unwrap();
        let retry = build_capture_request(
            test_model(Source::Local, "vision-local", "Local Vision"),
            local_config(),
            workspace.path(),
            &prepared_png(Some(&prepared)).unwrap(),
            "Another look at the same crop.",
        )
        .unwrap();
        assert_eq!(retry.images.len(), 1);
        assert_eq!(retry.images[0].bytes, exact_png);
        // A fresh render of the same snapshot is deterministic as well.
        let again = prepare_capture(&graph, reg, zoom).unwrap();
        assert_eq!(again.png, exact_png);

        // A cancellation predicate that fires immediately yields no stale PNG.
        let cancelled = prepare_capture_cancellable(&graph, reg, zoom, || true).unwrap();
        assert!(
            cancelled.is_none(),
            "cancelled prepare must not hand back a stale rendered image"
        );
    }

    struct SyntheticJob {
        id: u32,
        gate: Option<Arc<SyntheticGate>>,
    }

    struct SyntheticGate {
        open: Mutex<bool>,
        ready: Condvar,
    }

    impl SyntheticGate {
        fn closed() -> Self {
            Self {
                open: Mutex::new(false),
                ready: Condvar::new(),
            }
        }

        fn wait(&self) {
            let mut open = self.open.lock().unwrap();
            while !*open {
                open = self.ready.wait(open).unwrap();
            }
        }

        fn release(&self) {
            *self.open.lock().unwrap() = true;
            self.ready.notify_all();
        }
    }

    struct SchedulerLog {
        active: AtomicUsize,
        max_active: AtomicUsize,
        started: Mutex<Vec<u32>>,
        ready: Condvar,
    }

    impl SchedulerLog {
        fn new() -> Self {
            Self {
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
                started: Mutex::new(Vec::new()),
                ready: Condvar::new(),
            }
        }

        fn record_start(&self, id: u32) {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            self.started.lock().unwrap().push(id);
            self.ready.notify_all();
        }

        fn wait_started(&self, id: u32) {
            let mut started = self.started.lock().unwrap();
            while !started.contains(&id) {
                started = self.ready.wait(started).unwrap();
            }
        }
    }

    fn synthetic_scheduler(log: Arc<SchedulerLog>) -> LatestScheduler<SyntheticJob, u32> {
        LatestScheduler::new(move |job: SyntheticJob, _cancel: Arc<AtomicBool>| -> u32 {
            log.record_start(job.id);
            if let Some(gate) = &job.gate {
                gate.wait();
            }
            log.active.fetch_sub(1, Ordering::SeqCst);
            job.id
        })
    }

    #[cfg(unix)]
    #[test]
    fn selection_workspace_is_created_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let workspace = new_job_workspace().unwrap();
        let mode = workspace.path().metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "selection workspace must be 0700");
    }
}
