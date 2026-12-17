//! Graph tab: document toolbar, editor host, graph file actions, explicit
//! Build authorization and debounced per-workspace autosave.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::input::{InputEvent, InputState};

use aero::canvases::GraphRevision;
use aero::design as d;

use crate::agent::{self, Access, Attachment};
use crate::editor::EditorEvent;
use crate::graph::{CompiledBrief, CompiledImage, Graph, ImageId, ImageMediaType};
use crate::icons::UiIcon;
use crate::skin::Tone;
use crate::store::{AgentContext, ContextLimits};

use super::canvas_ops::{
    GraphSaveOutcome, PendingGraphSave, needs_graph_flush, perform_graph_save,
};
use super::chrome::{self, AeroFont as _, with_focus};
use super::persist::{self, CommitOutcome};
use super::state::*;
use super::{AeroApp, PreviewCompletionGate, preview_completion_gate};

/// Limits enforced by `crate::agent` for one request.
const AGENT_MAX_IMAGES: usize = 16;
const AGENT_MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const AGENT_MAX_TOTAL_IMAGE_BYTES: usize = 64 * 1024 * 1024;

/// Everything needed to preview and dispatch a graph build.
struct BuildPreview {
    graph_title: String,
    summary: String,
    markdown: String,
    attachments: Vec<Attachment>,
    image_infos: Vec<BuildImageInfo>,
    node_count: usize,
}

/// Snapshot a background compile must still match before its preview may open
/// or be dispatched.
struct BuildPreviewGuard {
    expected_graph: Graph,
    workspace: PathBuf,
    title: String,
    canvas_id: Option<uuid::Uuid>,
    model: agent::Model,
    local: agent::LocalConfig,
    /// Exact workspace guidance/memory frozen when preview preparation began.
    guidance: Option<String>,
    memory: String,
}

/// One queued build-preview request waiting for the single active worker.
pub(super) struct BuildPreviewRequest {
    seq: u64,
    graph: Graph,
    title: String,
    guard: BuildPreviewGuard,
}

/// The single background build-preview job currently executing.
pub(super) struct BuildPreviewRun {
    seq: u64,
    cancel: Arc<AtomicBool>,
}

impl BuildPreviewGuard {
    /// Why a completed background preview is stale, or `None` when the graph,
    /// workspace, document title, model, endpoint, frozen guidance/memory and
    /// memory-save state are all unchanged.
    #[allow(clippy::too_many_arguments)]
    fn stale_reason(
        &self,
        graph: &Graph,
        workspace: Option<&Path>,
        title: &str,
        canvas_id: Option<uuid::Uuid>,
        model: &agent::Model,
        local: &agent::LocalConfig,
        guidance: Option<&str>,
        memory: &str,
        memory_save_pending: bool,
    ) -> Option<&'static str> {
        if workspace != Some(self.workspace.as_path()) {
            return Some(
                "The workspace changed while the build preview was being prepared, so it was not opened. Press Build graph to prepare it for the current workspace.",
            );
        }
        if canvas_id != self.canvas_id {
            return Some(
                "The active canvas changed while the build preview was being prepared, so it was not opened. Press Build graph to prepare it for the current canvas.",
            );
        }
        if graph != &self.expected_graph || title != self.title {
            return Some(
                "The graph changed while the build preview was being prepared, so it was not opened. Press Build graph to prepare the updated graph.",
            );
        }
        if model != &self.model || local != &self.local {
            return Some(
                "The model or endpoint changed while the build preview was being prepared, so it was not opened. Press Build graph to try again.",
            );
        }
        if memory_save_pending {
            return Some(
                "Workspace memory is still being saved, so the build preview was not opened. Wait for the save to finish and press Build graph to try again.",
            );
        }
        if guidance != self.guidance.as_deref() {
            return Some(
                "Workspace guidance changed while the build preview was being prepared, so it was not opened. Press Build graph to try again.",
            );
        }
        if memory != self.memory {
            return Some(
                "Workspace memory changed while the build preview was being prepared, so it was not opened. Press Build graph to prepare it for the current memory.",
            );
        }
        None
    }
}

/// Reject an already-open Build dialog if the live workspace context no longer
/// matches the exact guidance/memory frozen into its preview.
fn build_dialog_context_stale_reason(
    frozen_guidance: Option<&str>,
    frozen_memory: &str,
    current_guidance: Option<&str>,
    current_memory: &str,
    memory_save_pending: bool,
) -> Option<&'static str> {
    if memory_save_pending {
        return Some(
            "Workspace memory is still being saved, so the build was not sent. Wait for the save to finish and press Build graph to review it again.",
        );
    }
    if frozen_guidance != current_guidance {
        return Some(
            "Workspace guidance changed while this dialog was open, so the build was not sent. Press Build graph to try again.",
        );
    }
    if frozen_memory != current_memory {
        return Some(
            "Workspace memory changed while this dialog was open, so the build was not sent. Press Build graph to prepare it for the current memory.",
        );
    }
    None
}

/// Return the exact reviewed prompt for dispatch only when the live
/// instructions still match the cached preview and that preview matches the
/// dialog's frozen workspace context. Never silently rebuilds with different
/// memory or instructions.
fn build_dialog_dispatch_prompt(
    task: &str,
    instructions: &str,
    frozen_guidance: Option<&str>,
    frozen_memory: &str,
    preview: &BuildDialogPreview,
) -> Result<String, &'static str> {
    let extra = instructions.trim();
    if extra != preview.extra {
        return Err(
            "The additional instructions changed after the preview was updated, so the build was not sent. Press Build graph to review the exact prompt again.",
        );
    }
    let expected = build_dialog_preview(task, extra, frozen_guidance.unwrap_or(""), frozen_memory);
    if expected.extra != preview.extra
        || expected.prompt != preview.prompt
        || expected.prompt_chars != preview.prompt_chars
    {
        return Err(
            "The build preview no longer matches the approved workspace context, so the build was not sent. Press Build graph to prepare it again.",
        );
    }
    Ok(preview.prompt.to_string())
}

/// Identity and exact content of the active graph document at the moment an
/// async Open/Save As operation started. A completion may only act on the
/// document it was launched from, never a different workspace/canvas or a
/// replacement document that happens to reuse the same IDs (A -> B -> A).
#[derive(Clone, Debug, PartialEq)]
struct DocumentSnapshot {
    workspace: Option<PathBuf>,
    canvas_id: Option<uuid::Uuid>,
    /// Editor entity id: a fresh entity is installed for every document load.
    editor_id: u64,
    /// Autosave change sequence for this document (editor edits advance it).
    change_seq: u64,
    title: String,
    graph: Graph,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DocumentMismatch {
    Workspace,
    Canvas,
    Document,
    Graph,
}

/// Lightweight document identity for interactive New/Open replacements. It
/// avoids cloning a potentially large graph on the UI thread while still
/// rejecting workspace/canvas/document/revision changes (including A -> B -> A,
/// because every replacement editor gets a fresh entity id).
#[derive(Clone, Debug, PartialEq, Eq)]
struct DocumentIdentity {
    workspace: Option<PathBuf>,
    canvas_id: Option<uuid::Uuid>,
    editor_id: u64,
    change_seq: u64,
    title: String,
}

impl DocumentSnapshot {
    fn mismatch(&self, current: &Self) -> Option<DocumentMismatch> {
        if self.workspace != current.workspace {
            return Some(DocumentMismatch::Workspace);
        }
        if self.canvas_id != current.canvas_id {
            return Some(DocumentMismatch::Canvas);
        }
        if self.editor_id != current.editor_id || self.title != current.title {
            return Some(DocumentMismatch::Document);
        }
        if self.change_seq != current.change_seq || self.graph != current.graph {
            return Some(DocumentMismatch::Graph);
        }
        None
    }

    fn same_placement(&self, current: &Self) -> bool {
        self.workspace == current.workspace && self.canvas_id == current.canvas_id
    }

    fn same_document(&self, current: &Self) -> bool {
        self.same_placement(current)
            && self.editor_id == current.editor_id
            && self.title == current.title
    }

    fn same_content(&self, current: &Self, saved_graph: &Graph) -> bool {
        saved_graph == &self.graph
            && saved_graph == &current.graph
            && self.change_seq == current.change_seq
    }

    /// True only when the original document object still shows the exact
    /// content that was exported to `saved_graph`.
    fn same_current(&self, current: &Self, saved_graph: &Graph) -> bool {
        self.same_document(current) && self.same_content(current, saved_graph)
    }
}

/// Result of applying an asynchronous graph save outcome to `GraphDoc`.
#[derive(Debug)]
pub(super) enum AsyncGraphSaveStatus {
    /// The captured graph was committed (or the document was already clean).
    Saved,
    /// A newer edit landed, or another write superseded this one. The current
    /// edits remain dirty and must be autosaved again.
    Retry,
    /// The save failed or conflicted; local edits stay in memory.
    Failed(String),
}

/// State-only result of applying one graph-save outcome to a [`GraphDoc`].
struct AppliedGraphSaveOutcome {
    status: AsyncGraphSaveStatus,
    clear_carried_draft: bool,
    notify: bool,
}

/// Apply a save outcome to document state only. Shared by autosave, transition
/// and canvas-op completion paths so cancelled/close-failed transitions settle
/// exactly like live ones without installing any transition UI.
fn apply_graph_save_outcome_to_doc(
    doc: &mut GraphDoc,
    save_seq: u64,
    saved_change_seq: u64,
    outcome: GraphSaveOutcome,
) -> AppliedGraphSaveOutcome {
    if doc.write_seq != Some(save_seq) {
        // Another save/flush replaced us. Proceed only if the graph is
        // already clean for the current revision.
        let status = if !doc.dirty && doc.write_seq.is_none() && doc.error.is_none() {
            AsyncGraphSaveStatus::Saved
        } else if let Some(err) = doc.error.clone() {
            AsyncGraphSaveStatus::Failed(err)
        } else {
            AsyncGraphSaveStatus::Retry
        };
        return AppliedGraphSaveOutcome {
            status,
            clear_carried_draft: false,
            notify: false,
        };
    }
    match outcome {
        GraphSaveOutcome::Committed => {
            doc.last_saved = Some(Instant::now());
            if doc.change_seq == saved_change_seq {
                doc.saved_seq = saved_change_seq;
                doc.dirty = false;
                doc.write_seq = None;
                doc.error = None;
                AppliedGraphSaveOutcome {
                    status: AsyncGraphSaveStatus::Saved,
                    clear_carried_draft: true,
                    notify: true,
                }
            } else {
                // An edit landed after the commit; keep the newer graph dirty
                // so it is never lost or overwritten.
                doc.write_seq = None;
                doc.dirty = true;
                AppliedGraphSaveOutcome {
                    status: AsyncGraphSaveStatus::Retry,
                    clear_carried_draft: false,
                    notify: true,
                }
            }
        }
        GraphSaveOutcome::CommittedWithWarning(warning) => {
            let message = format!(
                "Saved with a durability warning: {warning}. Your edits are on disk, but the save may not survive a crash or power loss; try saving again."
            );
            doc.last_saved = Some(Instant::now());
            doc.error = Some(message.clone());
            doc.dirty = true;
            doc.write_seq = None;
            AppliedGraphSaveOutcome {
                status: AsyncGraphSaveStatus::Failed(message),
                clear_carried_draft: false,
                notify: true,
            }
        }
        GraphSaveOutcome::Conflict(message) => {
            let message = format!("Save conflict: {message}");
            doc.error = Some(message.clone());
            doc.dirty = true;
            doc.write_seq = None;
            AppliedGraphSaveOutcome {
                status: AsyncGraphSaveStatus::Failed(message),
                clear_carried_draft: false,
                notify: true,
            }
        }
        GraphSaveOutcome::Superseded => {
            doc.write_seq = None;
            if doc.change_seq == saved_change_seq && !doc.dirty && doc.error.is_none() {
                AppliedGraphSaveOutcome {
                    status: AsyncGraphSaveStatus::Saved,
                    clear_carried_draft: false,
                    notify: false,
                }
            } else {
                doc.dirty = true;
                AppliedGraphSaveOutcome {
                    status: AsyncGraphSaveStatus::Retry,
                    clear_carried_draft: false,
                    notify: true,
                }
            }
        }
        GraphSaveOutcome::Failed(err) => {
            doc.write_seq = None;
            doc.dirty = true;
            doc.error = Some(err.clone());
            AppliedGraphSaveOutcome {
                status: AsyncGraphSaveStatus::Failed(err),
                clear_carried_draft: false,
                notify: true,
            }
        }
    }
}

/// Settle a cancelled/mismatched transition's save result only when this save
/// sequence is still the live document's outstanding write. This prevents a
/// close-failed early return from wedging `write_seq` forever while ensuring a
/// stale result can never mutate a newer document or a newer in-flight write.
fn settle_cancelled_doc_save(
    doc: &mut GraphDoc,
    save_seq: u64,
    saved_change_seq: u64,
    outcome: GraphSaveOutcome,
) -> Option<AppliedGraphSaveOutcome> {
    if doc.write_seq != Some(save_seq) {
        return None;
    }
    Some(apply_graph_save_outcome_to_doc(
        doc,
        save_seq,
        saved_change_seq,
        outcome,
    ))
}

/// One interactive New/Open graph replacement waiting for the current dirty
/// graph to be saved off the UI thread.
pub(super) struct PendingGraphReplace {
    pub(super) seq: u64,
    pub(super) detail: &'static str,
}

/// What an interactive graph-replacement transition will install once the
/// current graph has been saved asynchronously.
enum GraphReplaceTarget {
    New,
    Open { path: PathBuf, graph: Graph },
}

impl GraphReplaceTarget {
    fn busy_detail(&self) -> &'static str {
        match self {
            Self::New => "Saving the current graph before starting a new graph…",
            Self::Open { .. } => "Saving the current graph before opening another graph…",
        }
    }
}

/// Maximum edge of the small Build-preview thumbnails decoded off the UI thread.
const BUILD_THUMBNAIL_MAX_EDGE: u32 = 160;

fn decode_build_thumbnail(bytes: &[u8]) -> Option<Arc<RenderImage>> {
    let decoded = image::load_from_memory(bytes).ok()?;
    let thumb = decoded.thumbnail(BUILD_THUMBNAIL_MAX_EDGE, BUILD_THUMBNAIL_MAX_EDGE);
    let mut rgba = thumb.to_rgba8();
    // GPUI's RenderImage expects BGRA byte order.
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let frame = image::Frame::new(rgba);
    Some(Arc::new(RenderImage::new(vec![frame])))
}

/// The untouched baseline is the starter graph or an empty graph. Any ink
/// counts as content even when there are no nodes, so a graphics-only draft is
/// never treated as pristine or silently discarded.
pub(super) fn graph_is_pristine(graph: &Graph) -> bool {
    graph.strokes().is_empty() && (*graph == Graph::starter() || *graph == Graph::new())
}

pub(super) fn build_tools_note(source: &agent::Source) -> &'static str {
    match source {
        agent::Source::Pi | agent::Source::Local => {
            "Pi tools enabled: read, bash, edit, write, grep, find, ls. Commands run with your user privileges in the workspace working directory — NOT a sandbox. No per-tool approval is requested."
        }
        agent::Source::OpenCode => {
            "OpenCode Build agent enabled with auto-approve and full tool permissions. Commands run with your user privileges in the workspace working directory — NOT a sandbox. No per-tool approval is requested."
        }
        agent::Source::OpenAI => {
            "Codex runs with workspace-write sandboxing and never pauses for approval. It can still run commands and change files inside the trusted workspace — review the brief before building."
        }
    }
}

/// App-user file that preserves graph edits made before a workspace exists.
const LOCAL_DRAFT_FILE: &str = "draft-graph.json";

/// Append optional extra instructions after the compiled brief, exactly as the
/// dialog preview and the dispatched prompt do.
pub(super) fn compose_build_task(base: &str, extra: &str) -> String {
    let extra = extra.trim();
    if extra.is_empty() {
        base.to_string()
    } else {
        format!(
            "{}\n\n---\n\n## Additional instructions\n\n{}",
            base.trim_end(),
            extra
        )
    }
}

/// Assemble the one explicitly authorized Build request, moving the already
/// compiled attachments and prompt instead of cloning their byte buffers.
fn build_authorized_request(
    model: agent::Model,
    workspace: PathBuf,
    prompt: String,
    images: Vec<Attachment>,
    local: agent::LocalConfig,
) -> agent::Request {
    agent::Request {
        model,
        workspace,
        prompt,
        images,
        access: Access::Build,
        local,
    }
}

/// Build the exact final prompt preview once for a combination of compiled
/// brief, additional instructions, guidance and workspace memory.
pub(super) fn build_dialog_preview(
    base_task: &str,
    instructions: &str,
    guidance: &str,
    memory: &str,
) -> BuildDialogPreview {
    let extra = instructions.trim();
    let task = compose_build_task(base_task, extra);
    let rendered =
        AgentContext::build(guidance, memory, &[], &task, &ContextLimits::default()).render();
    let prompt_chars = rendered.chars().count();
    let memory_chars = memory.trim().chars().count();
    let guidance_included = !guidance.trim().is_empty();
    let instructions_included = !extra.is_empty();
    let inclusion_note = format!(
        "Includes: {} · {} · {} · chat history: none (new dedicated chat).",
        if guidance_included {
            "guidance"
        } else {
            "no extra guidance"
        },
        if memory_chars > 0 {
            format!("workspace memory ({memory_chars} chars)")
        } else {
            "workspace memory is empty (omitted)".to_string()
        },
        if instructions_included {
            "your additional instructions, appended below"
        } else {
            "no additional instructions yet"
        },
    );
    BuildDialogPreview {
        extra: extra.to_string(),
        prompt: SharedString::new(rendered),
        prompt_chars,
        inclusion_note: SharedString::new(inclusion_note),
    }
}

fn sanitize_title(title: &str) -> &str {
    let trimmed = title.trim();
    if trimmed.is_empty() { "Graph" } else { trimmed }
}

fn suggested_file_name(title: &str) -> String {
    let mut stem: String = sanitize_title(title)
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    while stem.contains("--") {
        stem = stem.replace("--", "-");
    }
    let stem = stem.trim_matches('-');
    let stem = if stem.is_empty() { "graph" } else { stem };
    format!("{stem}.json")
}

/// Produce a file name acceptable to `agent::Attachment` validation while
/// keeping the user's original name whenever it is already safe.
fn safe_image_name(original: Option<&str>, index: usize, extension: &str) -> String {
    if let Some(raw) = original {
        let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();
        let clean: String = base.chars().filter(|ch| !ch.is_control()).collect();
        if !clean.is_empty() && clean != "." && clean != ".." && clean.len() <= 200 {
            return clean;
        }
    }
    format!("image-{index:02}.{extension}")
}

pub(super) fn format_bytes(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.0} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn media_label(media: ImageMediaType) -> &'static str {
    match media {
        ImageMediaType::Png => "PNG",
        ImageMediaType::Jpeg => "JPEG",
        ImageMediaType::WebP => "WebP",
    }
}

fn save_status_text(app: &AeroApp) -> String {
    if app.graph_doc.last_saved.is_some() {
        "Autosaved".to_string()
    } else {
        String::new()
    }
}

impl AeroApp {
    /// Retry a failed autosave or open the workspace picker from the doc bar.
    fn activate_save_status(&mut self, cx: &mut Context<Self>) {
        if self.graph_doc.error.is_some() {
            self.retry_autosave(cx);
        } else if self.workspace.is_none() {
            self.workspace_menu_open = !self.workspace_menu_open;
            cx.notify();
        }
    }

    // -- Rendering ---------------------------------------------------------

    pub(super) fn render_graph_tab(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let compact = window.viewport_size().width < px(d::COMPACT_WIDTH);
        let gutter = if compact { 12. } else { 16. };
        let doc_gap = if compact { 8. } else { 10. };
        let has_workspace = self.workspace.is_some();
        let running = self.is_running();
        let preparing_build = self.build_preview_pending;
        let model_ready = !self.model.id.trim().is_empty();

        let is_local_draft = !has_workspace
            && (self.graph_doc.title == "Local draft"
                || self.local_draft_loaded
                || !self.graph_doc.pristine);
        let (save_dot, save_fg, save_text) = if let Some(error) = self.graph_doc.error.as_deref() {
            if error.starts_with("Autosave conflict:") || error.starts_with("Save conflict:") {
                (
                    d::DANGER,
                    d::DANGER,
                    "Save conflict — local edits kept · use Save As".to_string(),
                )
            } else if error.starts_with("Autosaved with a durability warning")
                || error.starts_with("Saved with a durability warning")
            {
                (
                    d::WARNING,
                    d::WARNING,
                    "Autosaved — durability warning · click to retry".to_string(),
                )
            } else {
                (
                    d::DANGER,
                    d::DANGER,
                    if has_workspace {
                        "Autosave failed — click to retry".to_string()
                    } else {
                        "Draft save failed — retry".to_string()
                    },
                )
            }
        } else if self.graph_doc.write_seq.is_some() {
            (
                d::WARNING,
                d::SECONDARY,
                if has_workspace {
                    "Saving…".to_string()
                } else {
                    "Saving local draft…".to_string()
                },
            )
        } else if self.graph_doc.dirty {
            (d::WARNING, d::SECONDARY, "Saving shortly…".to_string())
        } else if !has_workspace {
            if is_local_draft {
                (
                    d::SUCCESS,
                    d::SECONDARY,
                    "Local draft saved — choose a workspace to build".to_string(),
                )
            } else {
                (
                    d::WARNING,
                    d::SECONDARY,
                    "Starter preview — edits kept as a local draft".to_string(),
                )
            }
        } else if self.graph_doc.last_saved.is_some() {
            (d::SUCCESS, d::SECONDARY, save_status_text(self))
        } else if self.graph_doc.pristine {
            (
                d::SUCCESS,
                d::SECONDARY,
                format!("{} · saved in workspace", self.graph_doc.title),
            )
        } else {
            (d::SUCCESS, d::SECONDARY, "Saved in workspace".to_string())
        };

        // Save state: inline dot + mono text, no bordered chip; clickable to
        // retry a failed autosave or open the workspace picker without one.
        let save_actionable = self.graph_doc.error.is_some() || self.workspace.is_none();
        let save_state = div()
            .id("graph-save-status")
            .flex_1()
            .min_w(px(0.))
            .h(px(28.))
            .pl(px(4.))
            .pr(px(4.))
            .flex()
            .items_center()
            .gap(px(6.))
            .rounded(px(4.))
            .when(save_actionable, |this| {
                this.cursor_pointer()
                    .hover(|style| style.bg(chrome::col(d::HOVER)))
            })
            .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                this.activate_save_status(cx);
            }))
            .child(chrome::dot(save_dot, 6.))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .mono(cx)
                    .text_size(px(11.))
                    .line_height(px(16.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(chrome::col(save_fg))
                    .child(save_text),
            );
        let save_state = if save_actionable {
            with_focus(save_state, &self.focus_doc_save_status)
        } else {
            save_state
        };

        let title = self.graph_doc.title.clone();
        let export_note = self
            .graph_doc
            .external_path
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().to_string());

        let new_button = with_focus(
            chrome::button("graph-new", "New", None, Tone::Secondary, true, 30.).on_click(
                cx.listener(|this, _: &ClickEvent, window, cx| {
                    if this.workspace.is_some() {
                        this.new_graph_flow(window, cx);
                    } else {
                        this.choose_workspace_folder(window, cx);
                    }
                }),
            ),
            &self.focus_doc_new,
        );
        let open_button = with_focus(
            chrome::button("graph-open", "Open", None, Tone::Secondary, true, 30.).on_click(
                cx.listener(|this, _: &ClickEvent, window, cx| {
                    if this.workspace.is_some() {
                        this.open_graph_file(window, cx);
                    } else {
                        this.choose_workspace_folder(window, cx);
                    }
                }),
            ),
            &self.focus_doc_open,
        );
        let save_as_button = with_focus(
            chrome::button("graph-save-as", "Save As", None, Tone::Secondary, true, 30.).on_click(
                cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.save_graph_as(window, cx);
                }),
            ),
            &self.focus_doc_save_as,
        );

        let dictate_ready = !running && !preparing_build && !self.is_action_busy();
        let dictate_button = chrome::button(
            "graph-dictate",
            "Dictate",
            None,
            Tone::Secondary,
            dictate_ready,
            30.,
        );
        let dictate_button = if dictate_ready {
            with_focus(dictate_button, &self.focus_doc_dictate).on_click(cx.listener(
                |this, _: &ClickEvent, window, cx| {
                    this.open_dictate(window, cx);
                },
            ))
        } else {
            dictate_button
        };

        let build_ready =
            has_workspace && !running && model_ready && !preparing_build && !self.is_action_busy();
        let build_button = chrome::button(
            "graph-build",
            if preparing_build {
                "Preparing preview…"
            } else {
                "Build graph"
            },
            Some((UiIcon::ArrowRight, true)),
            Tone::Primary,
            build_ready,
            30.,
        );
        let build_button = if build_ready {
            with_focus(build_button, &self.focus_doc_build).on_click(cx.listener(
                |this, _: &ClickEvent, window, cx| {
                    this.open_build_dialog(window, cx);
                },
            ))
        } else {
            build_button
        };

        let doc_bar = div()
            .flex_none()
            .h(px(44.))
            .mb(px(doc_gap))
            .flex()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(
                        div()
                            .mono(cx)
                            .text_size(px(11.))
                            .line_height(px(14.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(chrome::col(d::TERTIARY))
                            .truncate()
                            .child("GRAPH DOCUMENT"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .min_w(px(0.))
                            .child(
                                div()
                                    .flex_none()
                                    .max_w(px(200.))
                                    .truncate()
                                    .ui_font(cx)
                                    .text_size(px(13.5))
                                    .line_height(px(19.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(chrome::col(d::TEXT))
                                    .child(title),
                            )
                            .when_some(export_note, |this, name| {
                                this.child(
                                    div()
                                        .flex_none()
                                        .max_w(px(110.))
                                        .truncate()
                                        .mono(cx)
                                        .text_size(px(11.))
                                        .line_height(px(16.))
                                        .text_color(chrome::col(d::TERTIARY))
                                        .child(format!("· {name}")),
                                )
                            })
                            .child(save_state),
                    ),
            )
            .child(new_button)
            .child(open_button)
            .child(save_as_button)
            .child(dictate_button)
            .child(build_button);

        div()
            .size_full()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .px(px(gutter))
            .pt(px(12.))
            .pb(px(8.))
            .child(doc_bar)
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .min_w(px(0.))
                    .flex()
                    .gap(px(6.))
                    .overflow_hidden()
                    .child(self.render_rail_area(cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .min_h(px(0.))
                            .relative()
                            .overflow_hidden()
                            .child(self.editor.clone()),
                    ),
            )
    }

    // -- Editor events & autosave -------------------------------------------

    pub(super) fn on_editor_event(&mut self, event: &EditorEvent, cx: &mut Context<Self>) {
        // The selection workflow starts only from the editor's actual Capture
        // event (double tap inside a recognized rectangle), never from drawing
        // or marquee movement.
        if let Some(region) = crate::selection::capture_region_from_event(event) {
            let zoom = self.editor.read(cx).viewport_zoom();
            self.on_editor_capture(region, zoom, cx);
            return;
        }
        match event {
            EditorEvent::Changed => {
                let graph = self.editor.read(cx).graph();
                self.graph_doc.pristine = graph_is_pristine(graph);
                // Any edit after Save As invalidates the rescue copy until the
                // current revision is exported again.
                self.graph_doc.clear_rescue_copy();
                // A pending background build preview is for an older graph.
                self.invalidate_build_preview();
                if self.workspace.is_none()
                    && !self.graph_doc.pristine
                    && self.graph_doc.title != "Local draft"
                {
                    self.graph_doc.title = "Local draft".to_string();
                }
                self.mark_graph_changed(super::AUTOSAVE_DEBOUNCE_MS, cx);
                self.sync_rail(cx);
            }
            EditorEvent::Message(text) => {
                let text = text.trim().to_string();
                if !text.is_empty() {
                    self.info(text, cx);
                }
            }
            _ => {}
        }
    }

    /// File used to keep pre-workspace edits safe until a workspace takes over.
    pub(super) fn local_draft_path(&self) -> Option<PathBuf> {
        self.store
            .as_ref()
            .map(|store| store.root().join(LOCAL_DRAFT_FILE))
    }

    /// Where the next autosave write must go: the workspace graph slot, or the
    /// local draft file when no workspace is open.
    fn autosave_target(&self) -> Result<PathBuf, String> {
        let Some(store) = self.store.as_ref() else {
            return Err("local storage is unavailable".to_string());
        };
        if let Some(ws) = self.workspace.as_ref() {
            if let Some(book) = self.canvas_book.as_ref() {
                return Ok(book.active_path());
            }
            store.graph_path(&ws.path).map_err(|err| format!("{err:#}"))
        } else {
            Ok(store.root().join(LOCAL_DRAFT_FILE))
        }
    }

    /// Restore a pre-workspace local draft on startup (before any workspace is opened).
    pub(super) fn restore_local_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.local_draft_path() else {
            return;
        };
        let lock_path = persist::local_draft_lock_path(&path);
        let snapshot = persist::read_local_draft_snapshot(&path);
        let (bytes, expected) = match snapshot {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => {
                self.autosave_gate.set_local_draft_authority(
                    path,
                    lock_path,
                    GraphRevision::missing(),
                );
                return;
            }
            Err(err) => {
                self.autosave_gate.set_local_draft_authority(
                    path.clone(),
                    lock_path,
                    GraphRevision::missing(),
                );
                self.set_banner(
                    BannerKind::Error,
                    format!(
                        "A saved local draft couldn't be inspected at {}: {err:#}. It was left untouched.",
                        path.display()
                    ),
                    cx,
                );
                return;
            }
        };
        self.autosave_gate
            .set_local_draft_authority(path.clone(), lock_path, expected);
        let graph = match std::str::from_utf8(&bytes)
            .map_err(|err| anyhow::anyhow!("invalid UTF-8 ({err})"))
            .and_then(Graph::from_json)
        {
            Ok(graph) => graph,
            Err(err) => {
                self.set_banner(
                    BannerKind::Error,
                    format!(
                        "A saved local draft couldn't be loaded from {}: {err:#}. It was left untouched.",
                        path.display()
                    ),
                    cx,
                );
                return;
            }
        };
        if graph_is_pristine(&graph) {
            return;
        }
        self.install_editor(graph, window, cx);
        let mut doc = GraphDoc::fresh("Local draft", None);
        doc.dirty = false;
        self.graph_doc = doc;
        self.local_draft_loaded = true;
    }

    /// Delete the carried draft once the workspace autosave has committed it.
    /// Deletion requires the locked file to still equal the exact carried
    /// revision; a newer draft from another window/process is preserved.
    pub(super) fn clear_carried_draft(&mut self) {
        if !self.draft_to_clear_on_save {
            return;
        }
        self.draft_to_clear_on_save = false;
        self.local_draft_loaded = false;
        let Some(carried) = self.graph_doc.carried_draft.take() else {
            return;
        };
        let _ = persist::remove_local_draft_if_revision(&carried.path, &carried.revision);
        self.autosave_gate
            .forget_local_draft_ownership(&carried.revision);
    }

    /// Discard any in-flight background build preview (graph, workspace,
    /// document, New/Open or editor replacement changed the snapshot).
    ///
    /// The active worker is signalled to stop at its next stage boundary and
    /// any queued request is dropped. The running slot itself is released only
    /// by that worker's own completion, so a stale completion can never clear
    /// a newer preparation's lock.
    pub(super) fn invalidate_build_preview(&mut self) {
        self.build_preview_seq = self.build_preview_seq.wrapping_add(1);
        self.build_preview_pending = false;
        self.build_preview_queued = None;
        if let Some(run) = self.build_preview_running.as_ref() {
            run.cancel.store(true, Ordering::Relaxed);
        }
    }

    pub(super) fn mark_graph_changed(&mut self, delay_ms: u64, cx: &mut Context<Self>) {
        if self.store.is_none() {
            return;
        }
        let seq = self.autosave_gate.begin();
        self.graph_doc.change_seq = seq;
        self.graph_doc.dirty = true;
        self.graph_doc.error = None;
        self.spawn_autosave(seq, delay_ms, cx);
        cx.notify();
    }

    fn spawn_autosave(&mut self, seq: u64, delay_ms: u64, cx: &mut Context<Self>) {
        let gate = self.autosave_gate.clone();
        cx.spawn(async move |weak, cx| {
            if delay_ms > 0 {
                cx.background_executor()
                    .timer(Duration::from_millis(delay_ms))
                    .await;
            }
            let payload = weak
                .update(cx, |app, cx| app.begin_autosave(seq, cx))
                .ok()
                .flatten();
            let Some((path, graph)) = payload else {
                return;
            };
            let write_gate = gate.clone();
            // Serialising (with base64 image payloads) and fsync both happen off
            // the UI thread; the commit gate rejects stale writes.
            let result = cx
                .background_spawn(async move {
                    let json = graph.to_json()?;
                    write_gate.commit(seq, &path, &json)
                })
                .await;
            let _ = weak.update(cx, |app, cx| app.finish_autosave(seq, result, cx));
        })
        .detach();
    }

    /// Called by a debounce task once its timer elapsed. Clones the graph on
    /// the UI thread and hands it to a background task for serialisation.
    fn begin_autosave(&mut self, seq: u64, cx: &mut Context<Self>) -> Option<(PathBuf, Graph)> {
        self.store.as_ref()?;
        if self.graph_doc.change_seq != seq || self.graph_doc.saved_seq == seq {
            return None;
        }
        if self.graph_doc.write_seq.is_some() {
            // A write is in flight; `finish_autosave` will reschedule if needed.
            return None;
        }
        let path = match self.autosave_target() {
            Ok(path) => path,
            Err(err) => {
                self.graph_doc.error = Some(err);
                cx.notify();
                return None;
            }
        };
        let graph = self.editor.read(cx).graph().clone();
        self.graph_doc.write_seq = Some(seq);
        cx.notify();
        Some((path, graph))
    }

    fn finish_autosave(
        &mut self,
        seq: u64,
        result: anyhow::Result<CommitOutcome>,
        cx: &mut Context<Self>,
    ) {
        if self.graph_doc.write_seq != Some(seq) {
            // A newer transition, close flush or autosave superseded us.
            return;
        }
        self.graph_doc.write_seq = None;
        let superseded = matches!(result, Ok(CommitOutcome::Superseded));
        let mut committed_current = false;
        let mut banner: Option<String> = None;
        match result {
            Ok(CommitOutcome::Committed) => {
                self.graph_doc.last_saved = Some(Instant::now());
                if self.graph_doc.change_seq == seq {
                    self.graph_doc.saved_seq = seq;
                    self.graph_doc.dirty = false;
                    self.graph_doc.error = None;
                    committed_current = true;
                }
            }
            Ok(CommitOutcome::CommittedWithWarning(warning)) => {
                // The exact bytes are on disk, but the directory sync failed.
                // Warn honestly and keep the document dirty so a retry can make
                // the save durable; never mark newer edits as saved.
                self.graph_doc.last_saved = Some(Instant::now());
                if self.graph_doc.change_seq == seq {
                    self.graph_doc.saved_seq = seq;
                    self.graph_doc.dirty = true;
                    let message = format!(
                        "Autosaved with a durability warning: {warning}. Your edits are on disk, but the save may not survive a crash or power loss; click to retry a durable save."
                    );
                    self.graph_doc.error = Some(message.clone());
                    banner = Some(message);
                }
            }
            Ok(CommitOutcome::Conflict(message)) => {
                // Another workspace instance changed or deleted this canvas.
                // Keep every local edit and leave the document dirty; Save As
                // remains available while a retry cannot overwrite the winner.
                self.graph_doc.dirty = true;
                let banner_message = format!("Autosave conflict: {message}");
                self.graph_doc.error = Some(banner_message.clone());
                banner = Some(banner_message);
            }
            Ok(CommitOutcome::Superseded) => {}
            Err(err) => {
                self.graph_doc.error = Some(format!("{err:#}"));
                self.graph_doc.dirty = true;
            }
        }
        if committed_current {
            self.clear_carried_draft();
        }

        if self.graph_doc.dirty
            && self.graph_doc.error.is_none()
            && self.graph_doc.write_seq.is_none()
            && self.store.is_some()
            && (self.graph_doc.change_seq != seq || superseded)
        {
            let latest = self.graph_doc.change_seq;
            if latest != seq {
                self.spawn_autosave(latest, 140, cx);
            }
        }
        if let Some(message) = banner {
            self.error(message, cx);
        }
        cx.notify();
    }

    pub(super) fn retry_autosave(&mut self, cx: &mut Context<Self>) {
        if self.store.is_none() {
            return;
        }
        let seq = self.autosave_gate.begin();
        self.graph_doc.change_seq = seq;
        self.graph_doc.dirty = true;
        self.graph_doc.error = None;
        self.spawn_autosave(seq, 0, cx);
        cx.notify();
    }

    /// Start an asynchronous flush of the active graph when it is dirty, has
    /// a pending write or a previous error. Serialising (with image payloads)
    /// and the guarded fsync happen on a background worker; the returned job
    /// carries the fresh gate sequence and exact change revision it captured.
    /// Returns `Ok(None)` when the graph is already clean.
    pub(super) fn begin_async_graph_flush(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<Option<PendingGraphSave>, String> {
        self.begin_async_graph_flush_impl(false, cx)
    }

    /// Start an asynchronous flush for an action run, also materializing a
    /// missing active graph target (matching `materialize_current_graph`).
    pub(super) fn begin_async_action_graph_flush(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<Option<PendingGraphSave>, String> {
        self.begin_async_graph_flush_impl(true, cx)
    }

    fn begin_async_graph_flush_impl(
        &mut self,
        materialize: bool,
        cx: &mut Context<Self>,
    ) -> Result<Option<PendingGraphSave>, String> {
        let dirty = self.graph_doc.dirty;
        let writing = self.graph_doc.write_seq.is_some();
        let has_error = self.graph_doc.error.is_some();
        let materialize_path = if materialize {
            Some(self.autosave_target()?)
        } else {
            None
        };
        let target_exists = materialize_path.as_ref().is_some_and(|path| path.exists());
        if !needs_graph_flush(dirty, writing, has_error, materialize, target_exists) {
            return Ok(None);
        }
        let path = match materialize_path {
            Some(path) => path,
            None => self.autosave_target()?,
        };
        // A fresh sequence makes any older debounce/autosave or transition
        // write stale before it can touch the destination.
        let save_seq = self.autosave_gate.begin();
        let change_seq = self.graph_doc.change_seq;
        let graph = self.editor.read(cx).graph().clone();
        self.graph_doc.write_seq = Some(save_seq);
        self.graph_doc.dirty = true;
        self.graph_doc.error = None;
        cx.notify();
        Ok(Some(PendingGraphSave {
            save_seq,
            change_seq,
            path,
            graph,
        }))
    }

    /// Apply the outcome of one asynchronous graph save to the live document.
    /// Mirrors the existing autosave/canvas-op semantics: never clear newer
    /// edits, keep conflict/failure edits local and dirty, clear a carried
    /// local draft only after a durable commit of its exact revision.
    pub(super) fn apply_async_graph_save_outcome(
        &mut self,
        save_seq: u64,
        saved_change_seq: u64,
        outcome: GraphSaveOutcome,
        cx: &mut Context<Self>,
    ) -> AsyncGraphSaveStatus {
        let applied = apply_graph_save_outcome_to_doc(
            &mut self.graph_doc,
            save_seq,
            saved_change_seq,
            outcome,
        );
        if applied.clear_carried_draft {
            self.clear_carried_draft();
        }
        if applied.notify {
            cx.notify();
        }
        applied.status
    }

    /// Settle a save that finished after its transition was cancelled (for
    /// example by close before an earlier chat/memory flush failed). Never
    /// installs transition UI; only clears/settles the document's own matching
    /// in-flight write and keeps autosave retries live.
    pub(super) fn settle_cancelled_transition_save(
        &mut self,
        save_seq: u64,
        saved_change_seq: u64,
        outcome: GraphSaveOutcome,
        cx: &mut Context<Self>,
    ) {
        let Some(applied) =
            settle_cancelled_doc_save(&mut self.graph_doc, save_seq, saved_change_seq, outcome)
        else {
            return;
        };
        if applied.clear_carried_draft {
            self.clear_carried_draft();
        }
        if matches!(applied.status, AsyncGraphSaveStatus::Retry) {
            self.ensure_autosave_scheduled(cx);
        }
        cx.notify();
    }

    /// Ensure a dirty graph whose transition save was superseded still gets a
    /// debounced autosave, without overwriting a conflict/error state.
    pub(super) fn ensure_autosave_scheduled(&mut self, cx: &mut Context<Self>) {
        if self.store.is_none()
            || !self.graph_doc.dirty
            || self.graph_doc.error.is_some()
            || self.graph_doc.write_seq.is_some()
        {
            return;
        }
        let latest = self.graph_doc.change_seq;
        if latest != self.graph_doc.saved_seq {
            self.spawn_autosave(latest, 140, cx);
        }
    }

    /// Write the graph synchronously. Used when the window is closing (and for
    /// non-interactive startup/action materialization).
    pub(super) fn flush_graph(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        if !self.graph_doc.dirty
            && self.graph_doc.write_seq.is_none()
            && self.graph_doc.error.is_none()
        {
            return Ok(());
        }
        self.write_active_graph_now(cx)
    }

    fn write_active_graph_now(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let path = self.autosave_target()?;
        let json = self
            .editor
            .read(cx)
            .graph()
            .to_json()
            .map_err(|err| format!("{err:#}"))?;
        match self.autosave_gate.flush(&path, &json) {
            Ok(CommitOutcome::Committed) => {
                let seq = self.graph_doc.change_seq;
                self.graph_doc.dirty = false;
                self.graph_doc.write_seq = None;
                self.graph_doc.saved_seq = seq;
                self.graph_doc.error = None;
                self.graph_doc.last_saved = Some(Instant::now());
                self.clear_carried_draft();
                cx.notify();
                Ok(())
            }
            Ok(CommitOutcome::CommittedWithWarning(warning)) => {
                // New bytes are on disk and verified, but not durably synced.
                // Keep the document dirty so a retry can finish the job, and
                // do not clear a carried draft until a durable commit succeeds.
                let message = format!(
                    "Saved with a durability warning: {warning}. Your edits are on disk, but the save may not survive a crash or power loss; try saving again."
                );
                self.graph_doc.last_saved = Some(Instant::now());
                self.graph_doc.error = Some(message.clone());
                self.graph_doc.dirty = true;
                self.graph_doc.write_seq = None;
                cx.notify();
                Err(message)
            }
            Ok(CommitOutcome::Conflict(message)) => {
                let message = format!("Save conflict: {message}");
                self.graph_doc.error = Some(message.clone());
                self.graph_doc.dirty = true;
                self.graph_doc.write_seq = None;
                cx.notify();
                Err(message)
            }
            Ok(CommitOutcome::Superseded) => {
                let message =
                    "The save was superseded by a newer write; your edits were kept.".to_string();
                self.graph_doc.error = Some(message.clone());
                self.graph_doc.dirty = true;
                self.graph_doc.write_seq = None;
                cx.notify();
                Err(message)
            }
            Err(err) => {
                let message = format!("{err:#}");
                self.graph_doc.error = Some(message.clone());
                self.graph_doc.dirty = true;
                self.graph_doc.write_seq = None;
                cx.notify();
                Err(message)
            }
        }
    }

    // -- Graph document actions ---------------------------------------------

    fn graph_has_content(&self, cx: &Context<Self>) -> bool {
        let graph = self.editor.read(cx).graph();
        !graph_is_pristine(graph)
    }

    fn default_graph_dir(&self) -> Option<PathBuf> {
        if let Some(path) = self.graph_doc.external_path.as_ref()
            && let Some(parent) = path.parent()
            && parent.is_dir()
        {
            return Some(parent.to_path_buf());
        }
        self.workspace.as_ref().map(|ws| ws.path.clone())
    }

    fn document_snapshot(&self, cx: &Context<Self>) -> DocumentSnapshot {
        DocumentSnapshot {
            workspace: self.workspace.as_ref().map(|ws| ws.path.clone()),
            canvas_id: self.canvas_book.as_ref().map(|book| book.active_id()),
            editor_id: self.editor.entity_id().as_u64(),
            change_seq: self.graph_doc.change_seq,
            title: self.graph_doc.title.clone(),
            graph: self.editor.read(cx).graph().clone(),
        }
    }

    fn document_identity(&self) -> DocumentIdentity {
        DocumentIdentity {
            workspace: self.workspace.as_ref().map(|ws| ws.path.clone()),
            canvas_id: self.canvas_book.as_ref().map(|book| book.active_id()),
            editor_id: self.editor.entity_id().as_u64(),
            change_seq: self.graph_doc.change_seq,
            title: self.graph_doc.title.clone(),
        }
    }

    pub(super) fn install_editor(
        &mut self,
        graph: Graph,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.invalidate_build_preview();
        let editor = cx.new(|cx| crate::editor::Editor::new(graph, window, cx));
        let sub = cx.subscribe(&editor, |this, _editor, event: &EditorEvent, cx| {
            this.on_editor_event(event, cx);
        });
        self.editor = editor;
        self.editor_sub = sub;
    }

    pub(super) fn new_graph_flow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.rail_dialog_open(cx) {
            self.info(
                "Close the open canvas or action dialog before starting a new graph.",
                cx,
            );
            return;
        }
        if self.is_dictating() {
            self.info("Close Dictate before starting a new graph.", cx);
            return;
        }
        if self.is_action_busy() {
            self.info("Close the action before starting a new graph.", cx);
            return;
        }
        if self.is_selecting() {
            self.info("Close the captured region before starting a new graph.", cx);
            return;
        }
        if self.workspace.is_none() {
            self.info("Choose a workspace folder before starting a new graph.", cx);
            return;
        }
        self.close_workspace_menu_with_focus(window, cx);
        if self.graph_has_content(cx) {
            self.modal_sub = None;
            self.modal = Some(Modal::Confirm(ConfirmDialog {
                kind: ConfirmKind::NewGraph {
                    current_title: self.graph_doc.title.clone(),
                },
            }));
            self.focus_handle.focus(window);
            cx.notify();
        } else {
            self.start_new_graph(window, cx);
        }
    }

    pub(super) fn start_new_graph(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_transition_busy() {
            self.info(
                "A graph change is still in progress — try again in a moment.",
                cx,
            );
            return;
        }
        if self.is_canvas_op_busy() {
            self.info(
                "Wait for the current canvas operation to finish before starting a new graph.",
                cx,
            );
            return;
        }
        if self.rail_dialog_open(cx) {
            self.info(
                "Close the open canvas or action dialog before starting a new graph.",
                cx,
            );
            return;
        }
        if self.is_dictating() {
            self.info("Close Dictate before starting a new graph.", cx);
            return;
        }
        if self.is_action_busy() {
            self.info("Close the action before starting a new graph.", cx);
            return;
        }
        if self.is_selecting() {
            self.info("Close the captured region before starting a new graph.", cx);
            return;
        }
        self.begin_graph_replacement(GraphReplaceTarget::New, window, cx);
    }

    fn begin_graph_replacement(
        &mut self,
        target: GraphReplaceTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let origin = self.document_identity();
        let save_job = match self.begin_async_graph_flush(cx) {
            Ok(job) => job,
            Err(message) => {
                self.show_message(
                    window,
                    "Couldn't replace the current graph",
                    format!(
                        "The current workspace graph couldn't be autosaved first, so it was left open.\n\n{message}"
                    ),
                    cx,
                );
                return;
            }
        };
        let Some(job) = save_job else {
            if let Err(message) = self.apply_graph_replacement_now(target, window, cx) {
                self.show_message(window, "Couldn't replace the current graph", message, cx);
            }
            return;
        };
        // The dirty graph is serialised and committed on a background worker;
        // this transition token and origin snapshot reject any stale result.
        self.transition_seq = self.transition_seq.wrapping_add(1);
        let seq = self.transition_seq;
        let detail = target.busy_detail();
        self.graph_replace_transition = Some(PendingGraphReplace { seq, detail });
        self.workspace_menu_open = false;
        self.focus_handle.focus(window);
        self.info(detail.to_string(), cx);
        let gate = self.autosave_gate.clone();
        let save_seq = job.save_seq;
        let saved_change_seq = job.change_seq;
        let path = job.path;
        let graph = job.graph;
        cx.spawn_in(window, async move |weak, cx| {
            let outcome = cx
                .background_spawn(async move {
                    perform_graph_save(gate.as_ref(), save_seq, &path, &graph)
                })
                .await;
            let _ = weak.update_in(cx, |app, window, cx| {
                app.finish_graph_replacement(
                    seq,
                    origin,
                    target,
                    save_seq,
                    saved_change_seq,
                    outcome,
                    window,
                    cx,
                )
            });
        })
        .detach();
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_graph_replacement(
        &mut self,
        seq: u64,
        origin: DocumentIdentity,
        target: GraphReplaceTarget,
        save_seq: u64,
        saved_change_seq: u64,
        outcome: GraphSaveOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .graph_replace_transition
            .as_ref()
            .map(|pending| pending.seq)
            != Some(seq)
        {
            // Cancelled (for example by close) or superseded by another
            // transition: never install replacement UI, but settle this
            // document's own outstanding save so autosave cannot wedge.
            self.settle_cancelled_transition_save(save_seq, saved_change_seq, outcome, cx);
            return;
        }
        self.graph_replace_transition = None;
        let status = self.apply_async_graph_save_outcome(save_seq, saved_change_seq, outcome, cx);
        match status {
            AsyncGraphSaveStatus::Saved => {
                if self.rail_dialog_open(cx)
                    || self.is_dictating()
                    || self.is_action_busy()
                    || self.is_selecting()
                    || self.is_running()
                    || self.picker.is_some()
                    || self.view == MainView::Picker
                    || self.modal.is_some()
                {
                    self.info(
                        "The current graph was saved, but the replacement wasn't applied because another view or dialog became active. Try again.",
                        cx,
                    );
                    self.focus_handle.focus(window);
                    cx.notify();
                    return;
                }
                if origin != self.document_identity() {
                    self.info(
                        "The graph changed while it was being saved, so it was not replaced. Nothing was lost.",
                        cx,
                    );
                    self.focus_handle.focus(window);
                    cx.notify();
                    return;
                }
                if let Err(message) = self.apply_graph_replacement_now(target, window, cx) {
                    self.show_message(window, "Couldn't replace the current graph", message, cx);
                }
            }
            AsyncGraphSaveStatus::Retry => {
                self.ensure_autosave_scheduled(cx);
                self.info(
                    "The graph changed while it was being saved, so it was not replaced. Your edits were kept.",
                    cx,
                );
                self.focus_handle.focus(window);
                cx.notify();
            }
            AsyncGraphSaveStatus::Failed(message) => {
                self.show_message(
                    window,
                    "Couldn't replace the current graph",
                    format!(
                        "The current workspace graph couldn't be autosaved first, so it was left open.\n\n{message}"
                    ),
                    cx,
                );
            }
        }
    }

    fn apply_graph_replacement_now(
        &mut self,
        target: GraphReplaceTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        match target {
            GraphReplaceTarget::New => {
                let graph = Graph::new();
                self.install_editor(graph, window, cx);
                let title = self
                    .canvas_book
                    .as_ref()
                    .map(|book| book.active().name.clone())
                    .unwrap_or_else(|| "Untitled graph".to_string());
                self.graph_doc = GraphDoc::fresh(title, None);
                self.graph_doc.pristine = true;
                self.mark_graph_changed(super::AUTOSAVE_DEBOUNCE_MS, cx);
                self.sync_rail(cx);
                self.focus_handle.focus(window);
                self.success(
                    "Started a new empty graph. Add nodes in the editor — it is autosaved to this workspace.",
                    cx,
                );
                Ok(())
            }
            GraphReplaceTarget::Open { path, graph } => {
                let file_name = path
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_else(|| "graph.json".to_string());
                if self.workspace.is_none() {
                    return Err(format!(
                        "No workspace is open any more. “{file_name}” was not applied and nothing was changed."
                    ));
                }
                let stem = Path::new(&file_name)
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .filter(|stem| !stem.trim().is_empty())
                    .unwrap_or("Opened graph")
                    .to_string();
                let title = self
                    .canvas_book
                    .as_ref()
                    .map(|book| book.active().name.clone())
                    .unwrap_or(stem);
                self.draft_to_clear_on_save = false;
                self.install_editor(graph, window, cx);
                let empty = graph_is_pristine(self.editor.read(cx).graph());
                self.graph_doc = GraphDoc::fresh(title, Some(path));
                self.graph_doc.pristine = empty;
                self.mark_graph_changed(super::AUTOSAVE_DEBOUNCE_MS, cx);
                self.sync_rail(cx);
                self.focus_handle.focus(window);
                self.success(
                    format!("Opened “{file_name}”. It is being autosaved into this workspace."),
                    cx,
                );
                Ok(())
            }
        }
    }

    /// Choose a graph file with a non-blocking native dialog, then load and
    /// validate it on a background thread before touching the editor.
    pub(super) fn open_graph_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal.is_some() {
            return;
        }
        self.close_workspace_menu_with_focus(window, cx);
        if self.is_transition_busy() {
            self.info(
                "A graph change is still in progress — try again in a moment.",
                cx,
            );
            return;
        }
        if self.is_canvas_op_busy() {
            self.info(
                "Wait for the current canvas operation to finish before opening another graph.",
                cx,
            );
            return;
        }
        if self.is_dictating() {
            self.info("Close Dictate before opening another graph.", cx);
            return;
        }
        if self.is_action_busy() {
            self.info("Close the action before opening another graph.", cx);
            return;
        }
        if self.is_selecting() {
            self.info(
                "Close the captured region before opening another graph.",
                cx,
            );
            return;
        }
        if self.is_running() {
            self.info(
                "A reply is already in progress. Stop it before opening another graph.",
                cx,
            );
            return;
        }
        if self.picker.is_some() || self.view != MainView::Tab(Tab::Graph) {
            self.info("Return to the Graph tab before opening another graph.", cx);
            return;
        }
        if self.build_preview_pending {
            self.info(
                "Wait for the build preview to finish before opening another graph.",
                cx,
            );
            return;
        }
        if self.rail_dialog_open(cx) {
            self.info(
                "Close the open canvas or action dialog before opening another graph.",
                cx,
            );
            return;
        }
        if self.workspace.is_none() {
            self.info("Choose a workspace folder before opening a graph file.", cx);
            return;
        }
        let origin = self.document_snapshot(cx);
        let mut dialog = rfd::AsyncFileDialog::new()
            .set_title("Open aero graph")
            .add_filter("aero graph", &["json"]);
        if let Some(dir) = self.default_graph_dir() {
            dialog = dialog.set_directory(dir);
        }
        cx.spawn_in(window, async move |weak, cx| {
            let Some(file) = dialog.pick_file().await else {
                return;
            };
            let path = file.path().to_path_buf();
            let load_path = path.clone();
            let loaded = cx
                .background_spawn(async move { Graph::load_from_path(&load_path) })
                .await;
            let _ = weak.update_in(cx, |app, window, cx| {
                app.on_graph_file_loaded(origin, path, loaded, window, cx)
            });
        })
        .detach();
    }

    fn on_graph_file_loaded(
        &mut self,
        origin: DocumentSnapshot,
        path: PathBuf,
        loaded: anyhow::Result<Graph>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "graph.json".to_string());
        if self.modal.is_some() {
            self.info(
                format!("Loaded “{file_name}”, but a dialog is open. Close it and open the file again; nothing was changed."),
                cx,
            );
            return;
        }
        if self.is_dictating() {
            self.info(
                format!("Loaded “{file_name}”, but Dictate is open. Close Dictate and open the file again; nothing was changed."),
                cx,
            );
            return;
        }
        if self.is_action_busy() {
            self.info(
                format!("Loaded “{file_name}”, but an action is open. Close it and open the file again; nothing was changed."),
                cx,
            );
            return;
        }
        if self.is_selecting() {
            self.info(
                format!("Loaded “{file_name}”, but a captured region is open. Close it and open the file again; nothing was changed."),
                cx,
            );
            return;
        }
        if self.is_running() {
            self.info(
                format!("Loaded “{file_name}”, but a reply is running. Stop it and open the file again; nothing was changed."),
                cx,
            );
            return;
        }
        if self.picker.is_some() || self.view != MainView::Tab(Tab::Graph) {
            self.info(
                format!("Loaded “{file_name}”, but another view is open. Return to Graph and open the file again; nothing was changed."),
                cx,
            );
            return;
        }
        if self.build_preview_pending {
            self.info(
                format!("Loaded “{file_name}”, but the build preview is still being prepared. Wait for it and open the file again; nothing was changed."),
                cx,
            );
            return;
        }
        if self.rail_dialog_open(cx) {
            self.info(
                format!("Loaded “{file_name}”, but a canvas or action dialog is open. Close it and open the file again; nothing was changed."),
                cx,
            );
            return;
        }
        if self.workspace.is_none() {
            self.error(
                format!(
                    "“{file_name}” was loaded, but no workspace is open any more. Nothing was changed."
                ),
                cx,
            );
            return;
        }
        let current = self.document_snapshot(cx);
        if let Some(mismatch) = origin.mismatch(&current) {
            let detail = match mismatch {
                DocumentMismatch::Workspace => {
                    "the workspace changed while the file dialog was open"
                }
                DocumentMismatch::Canvas => {
                    "the active canvas changed while the file dialog was open"
                }
                DocumentMismatch::Document => {
                    "the graph document changed while the file dialog was open"
                }
                DocumentMismatch::Graph => "the graph changed while the file dialog was open",
            };
            self.info(
                format!(
                    "Loaded “{file_name}”, but {detail}, so it was not applied. Nothing was changed; open the file again for the current graph."
                ),
                cx,
            );
            return;
        }
        let graph = match loaded {
            Ok(graph) => graph,
            Err(err) => {
                self.error(
                    format!("Couldn't open “{file_name}”: {err:#}. Nothing was changed."),
                    cx,
                );
                return;
            }
        };
        let name = file_name.clone();
        if self.graph_has_content(cx) {
            self.modal_sub = None;
            self.modal = Some(Modal::Confirm(ConfirmDialog {
                kind: ConfirmKind::OpenGraph {
                    path,
                    name,
                    current_title: self.graph_doc.title.clone(),
                    graph: Box::new(graph),
                },
            }));
            self.focus_handle.focus(window);
            cx.notify();
        } else {
            self.apply_opened_graph(path, graph, window, cx);
        }
    }

    /// Replace the workspace graph with an already validated graph and queue
    /// its autosave into the workspace slot. The current dirty graph is saved
    /// off the UI thread before the replacement is installed.
    pub(super) fn apply_opened_graph(
        &mut self,
        path: PathBuf,
        graph: Graph,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_transition_busy() {
            self.info(
                "A graph change is still in progress — try again in a moment.",
                cx,
            );
            return;
        }
        if self.is_canvas_op_busy() {
            self.info(
                "Wait for the current canvas operation to finish before opening another graph.",
                cx,
            );
            return;
        }
        if self.is_dictating() {
            self.info("Close Dictate before opening another graph.", cx);
            return;
        }
        if self.is_action_busy() {
            self.info("Close the action before opening another graph.", cx);
            return;
        }
        if self.is_selecting() {
            self.info(
                "Close the captured region before opening another graph.",
                cx,
            );
            return;
        }
        if self.rail_dialog_open(cx) {
            self.info(
                "Close the open canvas or action dialog before opening another graph.",
                cx,
            );
            return;
        }
        self.begin_graph_replacement(GraphReplaceTarget::Open { path, graph }, window, cx);
    }

    /// Export the current graph with a non-blocking save dialog. Serialisation
    /// and fsync run on a background thread.
    pub(super) fn save_graph_as(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal.is_some() {
            return;
        }
        self.close_workspace_menu_with_focus(window, cx);
        if self.is_dictating() {
            self.info("Close Dictate before saving a copy of the graph.", cx);
            return;
        }
        if self.is_action_busy() {
            self.info("Close the action before saving a copy of the graph.", cx);
            return;
        }
        if self.is_selecting() {
            self.info(
                "Close the captured region before saving a copy of the graph.",
                cx,
            );
            return;
        }
        if self.rail_dialog_open(cx) {
            self.info(
                "Close the open canvas or action dialog before saving a copy of the graph.",
                cx,
            );
            return;
        }
        // Snapshot the document identity and its exact graph together, before
        // the async picker can run. Whatever happens while the dialog or write
        // is pending, this export belongs only to this launch snapshot.
        let origin = self.document_snapshot(cx);
        let copy_guard = self.autosave_gate.save_copy_guard();
        let suggested = suggested_file_name(&self.graph_doc.title);
        let mut dialog = rfd::AsyncFileDialog::new()
            .set_title("Save graph as")
            .add_filter("aero graph", &["json"])
            .set_file_name(&suggested);
        if let Some(dir) = self.default_graph_dir() {
            dialog = dialog.set_directory(dir);
        }
        cx.spawn_in(window, async move |weak, cx| {
            let Some(file) = dialog.save_file().await else {
                return;
            };
            let mut path = file.path().to_path_buf();
            if path.extension().is_none() {
                path.set_extension("json");
            }
            let graph = origin.graph.clone();
            let save_path = path.clone();
            let (saved_graph, result) = cx
                .background_spawn(async move {
                    let result = graph
                        .to_json()
                        .map_err(|err| persist::GraphSaveError {
                            message: format!("{err:#}"),
                            committed: false,
                        })
                        .and_then(|json| copy_guard.write(&save_path, json.as_bytes()));
                    (graph, result)
                })
                .await;
            let _ = weak.update_in(cx, |app, _window, cx| {
                app.on_graph_saved_as(origin, path, saved_graph, result, cx)
            });
        })
        .detach();
    }

    fn on_graph_saved_as(
        &mut self,
        origin: DocumentSnapshot,
        path: PathBuf,
        saved_graph: Graph,
        result: Result<persist::GraphSaveReport, persist::GraphSaveError>,
        cx: &mut Context<Self>,
    ) {
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "graph.json".to_string());
        match result {
            Ok(report) => {
                let durability_warning = report.durability_warning;
                let current = self.document_snapshot(cx);
                let same_placement = origin.same_placement(&current);
                let same_document = origin.same_document(&current);
                let same_content = origin.same_content(&current, &saved_graph);
                let exact_current = origin.same_current(&current, &saved_graph);
                let rail_busy = self.rail_dialog_open(cx);
                let can_record = exact_current && !rail_busy;
                if self.workspace.is_some() && can_record {
                    let stem = path
                        .file_stem()
                        .and_then(|stem| stem.to_str())
                        .filter(|stem| !stem.trim().is_empty())
                        .unwrap_or("Graph")
                        .to_string();
                    self.graph_doc.external_path = Some(path.clone());
                    // Named canvases keep their tab name; the exported file
                    // name is shown beside it rather than replacing it.
                    self.graph_doc.title = self
                        .canvas_book
                        .as_ref()
                        .map(|book| book.active().name.clone())
                        .unwrap_or(stem);
                    self.graph_doc.pristine = !self.graph_has_content(cx);
                }
                let in_autosave_slot = self
                    .autosave_target()
                    .ok()
                    .is_some_and(|slot| persist::same_file_path(&slot, &path));
                let rescued = can_record
                    && self.graph_doc.record_rescue_copy(
                        path.clone(),
                        saved_graph,
                        &current.graph,
                        in_autosave_slot,
                    );
                let autosave_pending = self.graph_doc.dirty
                    || self.graph_doc.error.is_some()
                    || self.graph_doc.write_seq.is_some();
                let mut warning_message = None;
                let mut info_only = false;
                let message = if rescued && autosave_pending {
                    let slot = if self.workspace.is_some() {
                        "workspace autosave slot"
                    } else {
                        "local draft slot"
                    };
                    format!(
                        "Saved “{file_name}” to {}. The saved copy must be reopened; the original {slot} was not updated.",
                        path.display()
                    )
                } else if rail_busy && exact_current {
                    info_only = true;
                    format!(
                        "Saved “{file_name}” to {}. A canvas or action dialog is open, so this copy wasn't attached to the current document; reopen it to use the copy.",
                        path.display()
                    )
                } else if !same_document {
                    format!(
                        "Saved “{file_name}” to {}. {} while saving, so this copy belongs to the earlier document.",
                        path.display(),
                        if same_placement {
                            "The graph document was replaced"
                        } else {
                            "The active canvas or workspace changed"
                        }
                    )
                } else if !same_content {
                    format!(
                        "Saved “{file_name}” to {}. The graph changed while saving, so this copy is of an earlier revision and does not cover the latest edits.",
                        path.display()
                    )
                } else {
                    format!("Saved “{file_name}” to {}", path.display())
                };
                if let Some(warning) = durability_warning {
                    warning_message = Some(format!(
                        "{message}\n\nDurability warning: {warning}. The saved copy was verified byte-for-byte; your current edits were kept."
                    ));
                }
                match warning_message {
                    Some(message) => self.error(message, cx),
                    None if info_only => self.info(message, cx),
                    None => self.success(message, cx),
                }
            }
            Err(err) => {
                if err.committed {
                    self.error(
                        format!(
                            "The file at {} was replaced while saving “{file_name}”, but the saved copy couldn't be verified: {}. Your current edits were kept; save again or choose another path.",
                            path.display(),
                            err.message
                        ),
                        cx,
                    );
                } else {
                    self.error(
                        format!(
                            "Couldn't save “{file_name}”: {}. Nothing was changed.",
                            err.message
                        ),
                        cx,
                    );
                }
            }
        }
        cx.notify();
    }

    /// Closing may bypass an unwritable autosave slot only when a successful
    /// Save As copy of the exact current graph is still intact on disk.
    pub(super) fn rescue_copy_is_intact(&self, cx: &Context<Self>) -> Result<(), String> {
        let Some(rescue) = self.graph_doc.rescue.as_ref() else {
            return Err("no external copy of this graph has been saved yet".to_string());
        };
        let current = self.editor.read(cx).graph();
        if !rescue.covers(current) {
            return Err(
                "the saved copy is from a different graph revision than the current edits"
                    .to_string(),
            );
        }
        let expected = current
            .to_json()
            .map_err(|err| format!("the current graph could not be serialized: {err:#}"))?;
        persist::verify_rescue_copy_bytes(&rescue.path, &expected)
    }

    // -- Build authorization ------------------------------------------------

    pub(super) fn open_build_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal.is_some() {
            return;
        }
        if self.rail_dialog_open(cx) {
            self.info(
                "Close the open canvas or action dialog before starting a graph build.",
                cx,
            );
            return;
        }
        if self.picker.is_some() || self.view == MainView::Picker {
            self.info("Close the model picker before starting a graph build.", cx);
            return;
        }
        if self.is_dictating() {
            self.info("Close Dictate before starting a graph build.", cx);
            return;
        }
        if self.is_selecting() {
            self.info(
                "Close the captured region before starting a graph build.",
                cx,
            );
            return;
        }
        if self.is_action_busy() {
            self.info("Close the action before starting a graph build.", cx);
            return;
        }
        if self.is_running() {
            self.info(
                "A reply is already in progress. Stop it before starting a graph build.",
                cx,
            );
            return;
        }
        if self.build_preview_pending {
            self.info("Preparing the build preview…", cx);
            return;
        }
        if self.memory_save.is_some() {
            self.info(
                "Workspace memory is still being saved — try again in a moment.",
                cx,
            );
            return;
        }
        self.close_workspace_menu_with_focus(window, cx);
        let Some(ws) = self.workspace.as_ref() else {
            self.info(
                "Choose a trusted workspace folder before building the graph.",
                cx,
            );
            return;
        };
        let workspace = ws.path.clone();
        let memory = ws.memory.clone();
        if self.model.id.trim().is_empty() {
            self.model_attention = true;
            self.info("Choose a model before building the graph.", cx);
            return;
        }

        let title = self.graph_doc.title.clone();
        let snapshot_graph = self.editor.read(cx).graph().clone();
        let canvas_id = self.canvas_book.as_ref().map(|book| book.active_id());
        let guard = BuildPreviewGuard {
            expected_graph: snapshot_graph.clone(),
            workspace,
            title: title.clone(),
            canvas_id,
            model: self.model.clone(),
            local: self.local.clone(),
            guidance: self.guidance.clone(),
            memory,
        };
        self.build_preview_seq = self.build_preview_seq.wrapping_add(1);
        let seq = self.build_preview_seq;
        self.build_preview_pending = true;
        let request = BuildPreviewRequest {
            seq,
            graph: snapshot_graph,
            title,
            guard,
        };
        // At most one heavy preparation runs at a time. If an invalidated
        // worker is still finishing its current stage, cancel it and keep only
        // this newest request; the worker's completion starts it immediately.
        if self.build_preview_running.is_some() {
            if let Some(run) = self.build_preview_running.as_ref() {
                run.cancel.store(true, Ordering::Relaxed);
            }
            self.build_preview_queued = Some(request);
        } else {
            self.start_build_preview(request, window, cx);
        }
        cx.notify();
    }

    /// Start the single background build-preview worker for `request`.
    ///
    /// Rendering the canvas drawing into a PNG, copying attachments and
    /// decoding preview thumbnails can be expensive, so they run off the UI
    /// thread with cancellation checks between stages. The guard and sequence
    /// reject results superseded by edits, New/Open/switch, model changes or
    /// another dialog.
    fn start_build_preview(
        &mut self,
        request: BuildPreviewRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let BuildPreviewRequest {
            seq,
            graph,
            title,
            guard,
        } = request;
        let cancel = Arc::new(AtomicBool::new(false));
        self.build_preview_running = Some(BuildPreviewRun {
            seq,
            cancel: Arc::clone(&cancel),
        });
        cx.spawn_in(window, async move |weak, cx| {
            let result = cx
                .background_spawn(async move {
                    let cancelled = || cancel.load(Ordering::Relaxed);
                    compile_graph_preview_cancellable(&graph, &title, &cancelled)
                })
                .await;
            let _ = weak.update_in(cx, |app, window, cx| {
                app.finish_build_preview(seq, guard, result, window, cx)
            });
        })
        .detach();
    }

    fn finish_build_preview(
        &mut self,
        seq: u64,
        guard: BuildPreviewGuard,
        result: Result<Option<BuildPreview>, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Only the worker that owns the current running slot may release it.
        // A stale completion must never clear or mutate a newer preparation.
        if self.build_preview_running.as_ref().map(|run| run.seq) != Some(seq) {
            return;
        }
        self.build_preview_running = None;

        // Coalesced latest-only retry: the invalidated worker finished, so
        // start the one newest request that replaced it, if still current.
        if let Some(queued) = self.build_preview_queued.take()
            && queued.seq == self.build_preview_seq
            && self.build_preview_pending
        {
            self.start_build_preview(queued, window, cx);
            return;
        }
        // Stale queued request: drop it and evaluate this completion below.
        if seq != self.build_preview_seq || !self.build_preview_pending {
            return;
        }
        self.build_preview_pending = false;
        cx.notify();
        // A cancelled preparation (normally already superseded above) has no
        // result to show and must not open a dialog or error.
        if matches!(result, Ok(None)) {
            return;
        }
        match preview_completion_gate(
            self.modal.is_some(),
            self.rail_dialog_open(cx),
            self.picker.is_some(),
            self.view == MainView::Picker,
            self.is_dictating(),
            self.is_selecting(),
            self.is_action_busy(),
            self.is_running(),
        ) {
            PreviewCompletionGate::ModalOpen => return,
            PreviewCompletionGate::Occupied => {
                self.info(
                    "The build preview wasn't opened because another dialog or view became active. Close it and press Build graph to try again.",
                    cx,
                );
                return;
            }
            PreviewCompletionGate::Running => {
                self.info(
                    "A reply started while the build preview was being prepared, so it was not opened. Stop it and press Build graph to try again.",
                    cx,
                );
                return;
            }
            PreviewCompletionGate::Proceed => {}
        }
        if let Some(reason) = guard.stale_reason(
            self.editor.read(cx).graph(),
            self.workspace.as_ref().map(|ws| ws.path.as_path()),
            &self.graph_doc.title,
            self.canvas_book.as_ref().map(|book| book.active_id()),
            &self.model,
            &self.local,
            self.guidance.as_deref(),
            self.workspace
                .as_ref()
                .map(|ws| ws.memory.as_str())
                .unwrap_or(""),
            self.memory_save.is_some(),
        ) {
            self.info(reason, cx);
            return;
        }
        if self.model.id.trim().is_empty() {
            self.model_attention = true;
            self.info("Choose a model before building the graph.", cx);
            return;
        }
        match result {
            Ok(Some(preview)) => self.open_build_dialog_with_preview(
                preview,
                guard.expected_graph,
                guard.canvas_id,
                guard.model,
                guard.local,
                guard.guidance,
                guard.memory,
                window,
                cx,
            ),
            Ok(None) => {}
            Err(message) => {
                self.show_message(window, "This graph isn't ready to build yet", message, cx);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_build_dialog_with_preview(
        &mut self,
        preview: BuildPreview,
        source_graph: Graph,
        source_canvas_id: Option<uuid::Uuid>,
        model: agent::Model,
        local: agent::LocalConfig,
        guidance: Option<String>,
        memory: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.modal.is_some()
            || self.rail_dialog_open(cx)
            || self.picker.is_some()
            || self.view == MainView::Picker
            || self.is_dictating()
            || self.is_selecting()
            || self.is_action_busy()
            || self.memory_save.is_some()
        {
            return;
        }
        let Some(ws) = self.workspace.as_ref() else {
            self.info(
                "Choose a trusted workspace folder before building the graph.",
                cx,
            );
            return;
        };
        let workspace = ws.path.clone();
        let instructions = cx.new(|cx| {
            InputState::new(window, cx).auto_grow(2, 4).placeholder(
                "Optional: extra guidance for this build (appended after the compiled brief)…",
            )
        });
        // The cached preview follows live instruction edits without rebuilding
        // the final prompt on every render frame, always against the frozen
        // workspace guidance/memory captured when preparation began.
        let preview_cache = build_dialog_preview(
            &preview.markdown,
            "",
            guidance.as_deref().unwrap_or(""),
            &memory,
        );
        let sub = cx.subscribe(&instructions, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                let value = input.read(cx).value().to_string();
                this.refresh_build_dialog_preview(&value);
                cx.notify();
            }
        });
        let mut tools_note = build_tools_note(&model.source).to_string();
        if !preview.attachments.is_empty() && matches!(model.source, agent::Source::Pi) {
            tools_note.push_str(
                " Image note: this build includes image attachments (including any canvas drawing). Pi default cannot verify image input, so pick an explicit vision-capable Pi model (or a Local vision endpoint) if the run reports images are unsupported.",
            );
        }
        let dialog = BuildDialog {
            workspace,
            graph_title: preview.graph_title,
            source_canvas_id,
            model_label: model_display_label(&model),
            source_label: source_title(&model.source).to_string(),
            model,
            local,
            guidance,
            memory,
            source_graph,
            tools_note,
            summary: preview.summary,
            task: preview.markdown,
            images: preview.attachments,
            image_infos: preview.image_infos,
            node_count: preview.node_count,
            instructions,
            scroll: ScrollHandle::new(),
            preview: preview_cache,
        };
        self.modal_sub = Some(sub);
        self.modal = Some(Modal::Build(Box::new(dialog)));
        self.focus_handle.focus(window);
        cx.notify();
    }

    fn refresh_build_dialog_preview(&mut self, instructions: &str) {
        let Some(Modal::Build(dialog)) = self.modal.as_mut() else {
            return;
        };
        // Instruction edits refresh only the additional-instructions portion:
        // the guidance/memory frozen into this dialog never silently change.
        let preview = build_dialog_preview(
            &dialog.task,
            instructions,
            dialog.guidance.as_deref().unwrap_or(""),
            &dialog.memory,
        );
        dialog.preview = preview;
    }

    /// Called only from the explicit confirmation button in the Build dialog.
    pub(super) fn authorize_build(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.modal, Some(Modal::Build(_))) {
            return;
        }
        let Some(Modal::Build(dialog)) = self.modal.take() else {
            return;
        };
        self.modal_sub = None;
        // Defense in depth: the build dialog and picker are mutually exclusive,
        // but never leave a picker entity/view behind if one was somehow open.
        if self.picker.is_some() || self.picker_sub.is_some() || self.view == MainView::Picker {
            if self.view == MainView::Picker {
                self.view = MainView::Tab(self.return_tab);
            }
            self.discard_picker();
        }

        if self.is_running() {
            self.error(
                "A reply started while this dialog was open, so the build was not sent. Press Build graph to try again.",
                cx,
            );
            self.focus_prompt(window, cx);
            return;
        }
        let Some(store) = self.store.clone() else {
            self.show_message(
                window,
                "Couldn't start the build",
                "Local storage is unavailable, so the build chat couldn't be created. Nothing was sent.",
                cx,
            );
            return;
        };
        let Some(ws) = self.workspace.as_ref() else {
            self.error("No workspace is open, so the build was not sent.", cx);
            return;
        };
        if ws.path != dialog.workspace {
            self.error(
                "The workspace changed while this dialog was open, so the build was not sent.",
                cx,
            );
            return;
        }
        if self.model.id.trim().is_empty() {
            self.error("No model is selected, so the build was not sent.", cx);
            return;
        }
        if self.model != dialog.model || self.local != dialog.local {
            self.error(
                "The model or endpoint changed while this dialog was open, so the build was not sent. Press Build graph to try again.",
                cx,
            );
            self.focus_prompt(window, cx);
            return;
        }
        if self.canvas_book.as_ref().map(|book| book.active_id()) != dialog.source_canvas_id {
            self.error(
                "The active canvas changed while this dialog was open, so the build was not sent. Press Build graph to try again.",
                cx,
            );
            self.focus_prompt(window, cx);
            return;
        }
        if self.editor.read(cx).graph() != &dialog.source_graph
            || self.graph_doc.title != dialog.graph_title
        {
            self.error(
                "The graph changed while this dialog was open, so the build was not sent. Press Build graph to try again.",
                cx,
            );
            self.focus_prompt(window, cx);
            return;
        }
        if let Some(reason) = build_dialog_context_stale_reason(
            dialog.guidance.as_deref(),
            &dialog.memory,
            self.guidance.as_deref(),
            ws.memory.as_str(),
            self.memory_save.is_some(),
        ) {
            self.error(reason, cx);
            self.focus_prompt(window, cx);
            return;
        }

        let extra = dialog.instructions.read(cx).value().trim().to_string();
        let summary = if extra.is_empty() {
            dialog.summary.clone()
        } else {
            format!("{} · plus extra instructions", dialog.summary)
        };
        let rendered_prompt = match build_dialog_dispatch_prompt(
            &dialog.task,
            &extra,
            dialog.guidance.as_deref(),
            &dialog.memory,
            &dialog.preview,
        ) {
            Ok(prompt) => prompt,
            Err(reason) => {
                self.error(reason, cx);
                self.focus_prompt(window, cx);
                return;
            }
        };
        let ws_path = ws.path.clone();
        let existing = ws.convs.clone();
        // Preflight the exact persisted entry with the store's concrete
        // limits before any chat is created, any state is flushed, or the view
        // changes.
        let user_entry = graph_build_entry(&summary, &dialog.task);
        if let Err(err) =
            preflight_turn_entry(&user_entry, store.conversation_limits(), "graph build")
        {
            self.error(err, cx);
            self.focus_prompt(window, cx);
            return;
        }
        let drawing_note = if dialog
            .image_infos
            .iter()
            .any(|info| info.source.is_drawing())
        {
            " (including canvas drawing)"
        } else {
            ""
        };
        let base_name = format!("Graph build · {}", dialog.graph_title);
        let name = persist::unique_conversation_name(&base_name, &existing);

        // The build switches to a new dedicated chat, so first make sure any
        // unsaved reply in the current chat is written to disk.
        if let Err(err) = self.flush_pending(cx) {
            self.show_message(
                window,
                "Couldn't start the build",
                format!(
                    "The latest reply in the current chat still couldn't be saved ({err}), so the build was not started. Nothing was sent, and your graph and draft are unchanged."
                ),
                cx,
            );
            return;
        }

        // The dialog's cached preview was checked above to be the exact prompt
        // for the frozen guidance/memory and current instructions; the live
        // workspace context was separately proven unchanged. Move the prepared
        // images out of the dialog exactly once — never clone their bytes.
        let (conversation, create_warning) = match create_dedicated_chat_if_entry_fits(
            &store,
            &ws_path,
            &name,
            &user_entry,
            "graph build",
        ) {
            Ok(created) => created,
            Err(err) => {
                self.show_message(window, "Couldn't start the build", err, cx);
                return;
            }
        };
        let BuildDialog {
            graph_title,
            model,
            local,
            images,
            node_count,
            ..
        } = *dialog;
        let image_count = images.len();
        let model_label_text = model_display_label(&model);
        let request =
            build_authorized_request(model, ws_path.clone(), rendered_prompt, images, local);
        let conversation_id = conversation.id;

        // Start exactly one request before activating the new chat. The
        // preflight above guarantees the storage check inside launch_run
        // passes; if a dispatch failure is still reported, remove the just-
        // created empty chat and surface the refusal instead of the sent
        // banner or an empty chat.
        if let Err(err) = self.launch_run(
            request,
            conversation_id,
            user_entry,
            ComposerMode::Build,
            true,
            None,
            cx,
        ) {
            let cleanup = match store.delete_conversation(&ws_path, conversation_id) {
                Ok(()) => String::new(),
                Err(cleanup_err) => {
                    format!(" The empty build chat also couldn't be removed: {cleanup_err:#}.")
                }
            };
            self.error(format!("The build was not sent: {err}{cleanup}"), cx);
            self.focus_prompt(window, cx);
            return;
        }

        if let Some(ws) = self.workspace.as_mut() {
            // Incremental summary update: avoid reparsing every other chat
            // file when creating a dedicated build chat, and never let a
            // corrupt sibling block the list refresh.
            ws.activate_conversation(conversation);
        }
        self.composer_mode = ComposerMode::Ask;
        if self.picker.is_some() || self.picker_sub.is_some() {
            self.discard_picker();
        }
        self.view = MainView::Tab(Tab::Chat);
        self.return_tab = Tab::Chat;
        self.expanded.clear();
        self.workspace_menu_open = false;
        self.focus_prompt(window, cx);
        self.info(
            format!(
                "Building “{}” — {} node(s) and {} image(s){} sent to {}. Stop cancels at any time.",
                graph_title, node_count, image_count, drawing_note, model_label_text
            ),
            cx,
        );
        if let Some(warning) = create_warning {
            self.error(
                format!(
                    "The build chat was created, but the folder couldn't be synced: {warning}. It is already committed; do not retry creating it."
                ),
                cx,
            );
        }
    }
}

fn check_image_count(count: usize) -> Result<(), String> {
    if count > AGENT_MAX_IMAGES {
        Err(format!(
            "This graph compiles to {count} image attachments (including any canvas drawing), but the agent can receive at most {AGENT_MAX_IMAGES} per build. Detach {} image(s) or clear drawing strokes and try again — no image was dropped or sent.",
            count - AGENT_MAX_IMAGES
        ))
    } else {
        Ok(())
    }
}

fn check_image_size(label: &str, bytes: usize) -> Result<(), String> {
    if bytes > AGENT_MAX_IMAGE_BYTES {
        Err(format!(
            "The attached image {label} is {} — more than the {} MiB per-image limit the agent accepts in one build. Resize or compress it and try again — no image was dropped or sent.",
            format_bytes(bytes),
            AGENT_MAX_IMAGE_BYTES / (1024 * 1024)
        ))
    } else {
        Ok(())
    }
}

fn check_image_total(total: usize) -> Result<(), String> {
    if total > AGENT_MAX_TOTAL_IMAGE_BYTES {
        Err(format!(
            "The attached images (including any canvas drawing) total {} — more than the {} MiB the agent accepts per build. Remove or compress some images or clear drawing strokes and try again. Nothing was sent.",
            format_bytes(total),
            AGENT_MAX_TOTAL_IMAGE_BYTES / (1024 * 1024)
        ))
    } else {
        Ok(())
    }
}

/// Cheap metadata-only budget preflight before `Graph::compile`.
///
/// Counts every compiled image reference (including the drawing entry when the
/// graph has ink) and sums the stored encoded lengths without rendering,
/// copying, decoding or hashing image payloads.
fn preflight_build_images(graph: &Graph) -> Result<(), String> {
    let mut count = usize::from(!graph.strokes().is_empty());
    for node in graph.nodes() {
        count = count.saturating_add(node.image_ids.len());
    }
    check_image_count(count)?;

    let mut total = 0usize;
    for node in graph.nodes() {
        for image_id in &node.image_ids {
            let Some(stored) = graph.image(*image_id) else {
                // Missing references are reported by Graph::compile validation.
                continue;
            };
            let bytes = stored.byte_len();
            let label = match stored.file_name.as_deref() {
                Some(name) => format!("`{name}`"),
                None => "on a node".to_string(),
            };
            check_image_size(&label, bytes)?;
            total = total.saturating_add(bytes);
        }
    }
    check_image_total(total)
}

/// Check compiled image metadata (count, per-image and total encoded bytes)
/// before any preview thumbnail is decoded.
fn validate_compiled_image_budget(images: &[CompiledImage]) -> Result<(), String> {
    check_image_count(images.len())?;
    let mut total = 0usize;
    for image in images {
        let bytes = image.bytes();
        let name = safe_image_name(
            image.file_name.as_deref(),
            image.index,
            image.media_type.extension(),
        );
        check_image_size(&format!("`{name}` ({})", image.reference), bytes.len())?;
        total = total.saturating_add(bytes.len());
    }
    check_image_total(total)
}

/// Compile one graph snapshot into a build preview. Runs on a background
/// worker; keeps compiled images (including the final canvas drawing) in the
/// exact order and bytes produced by `Graph::compile`.
#[cfg(test)]
fn compile_graph_preview(graph: &Graph, title: &str) -> Result<BuildPreview, String> {
    compile_graph_preview_cancellable(graph, title, &|| false)
        .map(|preview| preview.expect("an uncancelled build preview always completes"))
}

/// Cancellable build-preview preparation. `Ok(None)` means a cancellation was
/// observed between stages and no result (and no thumbnail decode) is kept.
fn compile_graph_preview_cancellable(
    graph: &Graph,
    title: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<BuildPreview>, String> {
    if cancelled() {
        return Ok(None);
    }
    let stroke_count = graph.strokes().len();
    // Reject metadata over-budget graphs before Graph::compile renders ink,
    // copies image bytes or builds the Markdown brief.
    preflight_build_images(graph)?;
    if cancelled() {
        return Ok(None);
    }
    let compiled = graph.compile().map_err(|err| format!("{err:#}"))?;
    if cancelled() {
        return Ok(None);
    }
    build_preview_from_compiled_cancellable(title.to_string(), stroke_count, compiled, cancelled)
}

#[cfg(test)]
fn build_preview_from_compiled(
    title: String,
    stroke_count: usize,
    compiled: CompiledBrief,
) -> Result<BuildPreview, String> {
    build_preview_from_compiled_cancellable(title, stroke_count, compiled, &|| false)
        .map(|preview| preview.expect("an uncancelled build preview always completes"))
}

fn build_preview_from_compiled_cancellable(
    title: String,
    stroke_count: usize,
    compiled: CompiledBrief,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<BuildPreview>, String> {
    if cancelled() {
        return Ok(None);
    }
    // Validate the final compiled metadata (including the rendered drawing)
    // before decoding any thumbnail or retaining any copied attachment bytes.
    validate_compiled_image_budget(&compiled.images)?;
    if cancelled() {
        return Ok(None);
    }

    let mut attachments = Vec::with_capacity(compiled.images.len());
    let mut infos = Vec::with_capacity(compiled.images.len());
    let mut thumbnails: HashMap<ImageId, Option<Arc<RenderImage>>> = HashMap::new();
    for image in &compiled.images {
        if cancelled() {
            return Ok(None);
        }
        let bytes = image.bytes();
        let is_drawing = image.is_drawing();
        let name = safe_image_name(
            image.file_name.as_deref(),
            image.index,
            image.media_type.extension(),
        );
        attachments.push(Attachment {
            name: name.clone(),
            mime: image.media_type.mime_type().to_string(),
            bytes: bytes.to_vec(),
        });
        if cancelled() {
            return Ok(None);
        }
        let source = if is_drawing {
            BuildImageSource::CanvasDrawing {
                strokes: stroke_count,
            }
        } else {
            BuildImageSource::Node {
                index: image.node_index,
                title: image.node_title.clone(),
            }
        };
        // Decode each distinct stored image only once; repeated attachments
        // of the same bytes share the same thumbnail Arc.
        let thumbnail = if is_drawing {
            decode_build_thumbnail(bytes)
        } else if let Some(cached) = thumbnails.get(&image.image_id) {
            cached.clone()
        } else {
            let decoded = decode_build_thumbnail(bytes);
            thumbnails.insert(image.image_id, decoded.clone());
            decoded
        };
        if cancelled() {
            return Ok(None);
        }
        infos.push(BuildImageInfo {
            reference: image.reference.clone(),
            name,
            source,
            media: media_label(image.media_type).to_string(),
            width: image.width,
            height: image.height,
            bytes: bytes.len(),
            thumbnail,
        });
    }

    let node_count = compiled.node_order.len();
    let image_count = compiled.images.len();
    let drawing_count = compiled
        .images
        .iter()
        .filter(|image| image.is_drawing())
        .count();
    let drawing_note = if drawing_count > 0 {
        format!(
            " · {stroke_count} ink stroke{} drawn",
            if stroke_count == 1 { "" } else { "s" }
        )
    } else {
        String::new()
    };
    let summary = format!(
        "{title} · {node_count} node{} · {image_count} image{}{drawing_note}",
        if node_count == 1 { "" } else { "s" },
        if image_count == 1 { "" } else { "s" }
    );

    if cancelled() {
        return Ok(None);
    }
    Ok(Some(BuildPreview {
        graph_title: title,
        summary,
        markdown: compiled.markdown,
        attachments,
        image_infos: infos,
        node_count,
    }))
}

#[cfg(test)]
mod tests {
    use super::{
        AGENT_MAX_IMAGE_BYTES, AGENT_MAX_IMAGES, AGENT_MAX_TOTAL_IMAGE_BYTES, AsyncGraphSaveStatus,
        BuildImageSource, BuildPreviewGuard, DocumentMismatch, DocumentSnapshot,
        build_authorized_request, build_dialog_context_stale_reason, build_dialog_dispatch_prompt,
        build_dialog_preview, check_image_count, check_image_size, check_image_total,
        compile_graph_preview, compile_graph_preview_cancellable, graph_build_entry,
        graph_is_pristine, preflight_turn_entry, settle_cancelled_doc_save,
    };
    use crate::agent;
    use crate::app::canvas_ops::GraphSaveOutcome;
    use crate::app::state::GraphDoc;
    use crate::graph::{Graph, InkPoint, NodeKind, Stroke};
    use crate::store::{AgentContext, ContextLimits, ConversationLimits};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn test_png() -> Vec<u8> {
        let image = image::RgbImage::from_fn(3, 2, |x, y| {
            image::Rgb([(x * 70) as u8, (y * 90) as u8, 0xA0])
        });
        let mut cursor = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .expect("encode valid PNG");
        cursor.into_inner()
    }

    fn sample_stroke() -> Stroke {
        Stroke {
            points: vec![
                InkPoint {
                    x: 5.0,
                    y: 5.0,
                    pressure: 1.0,
                },
                InkPoint {
                    x: 35.0,
                    y: 25.0,
                    pressure: 1.0,
                },
            ],
            color: 0x00E6_3946,
            width: 8.0,
        }
    }

    fn sample_model(id: &str) -> agent::Model {
        agent::Model {
            source: agent::Source::Local,
            id: id.to_string(),
            label: "Mock Model".to_string(),
        }
    }

    fn sample_local() -> agent::LocalConfig {
        agent::LocalConfig {
            base_url: "http://127.0.0.1:1/v1".to_string(),
            key_env: String::new(),
        }
    }

    #[test]
    fn build_preview_keeps_image_then_drawing_order_and_labels_drawing() {
        let png = test_png();
        let mut graph = Graph::new();
        let function = graph
            .add_node(
                NodeKind::Function,
                "Sketch feature",
                "Read the attached diagram and the freehand drawing.",
                0.0,
                0.0,
            )
            .expect("add Function node");
        graph
            .attach_image_bytes(function, Some("diagram.png".to_string()), &png)
            .expect("attach ordinary PNG");
        graph
            .add_stroke(sample_stroke())
            .expect("add canvas ink stroke");

        let preview = compile_graph_preview(&graph, "Sketch graph").expect("compile preview");
        assert_eq!(preview.node_count, 1);
        assert_eq!(
            preview.attachments.len(),
            2,
            "ordinary image and drawing must both be attached"
        );
        assert_eq!(preview.attachments[0].name, "diagram.png");
        assert_eq!(preview.attachments[0].mime, "image/png");
        assert_eq!(preview.attachments[0].bytes, png);
        assert_eq!(preview.attachments[1].name, "drawing.png");
        assert_eq!(preview.attachments[1].mime, "image/png");
        assert_eq!(
            preview.attachments[1].bytes,
            graph.drawing_png().expect("render drawing PNG")
        );
        assert_ne!(preview.attachments[0].bytes, preview.attachments[1].bytes);

        assert_eq!(preview.image_infos.len(), 2);
        assert_eq!(preview.image_infos[0].reference, "{{image:1}}");
        assert_eq!(
            preview.image_infos[0].source,
            BuildImageSource::Node {
                index: 1,
                title: "Sketch feature".to_string(),
            }
        );
        assert_eq!(preview.image_infos[1].reference, "{{image:2}}");
        assert_eq!(
            preview.image_infos[1].source,
            BuildImageSource::CanvasDrawing { strokes: 1 }
        );
        assert_eq!(
            preview.image_infos[1].source.label(),
            "Canvas drawing · 1 stroke"
        );
        assert!(
            preview.image_infos[0].thumbnail.is_some()
                && preview.image_infos[1].thumbnail.is_some(),
            "preview thumbnails should be decoded off the UI thread"
        );
        assert!(preview.markdown.contains("{{image:1}}"));
        assert!(preview.markdown.contains("{{image:2}}"));
        assert!(preview.markdown.contains("## Freehand drawing"));
        assert!(preview.summary.contains("1 node"));
        assert!(preview.summary.contains("2 images"));
        assert!(preview.summary.contains("1 ink stroke drawn"));

        // The compiled-metadata preparation stage keeps the same exact
        // ordered bytes for the normal preview path.
        let compiled = graph.compile().expect("compile brief");
        let direct = super::build_preview_from_compiled(
            "Sketch graph".to_string(),
            graph.strokes().len(),
            compiled,
        )
        .expect("preview from compiled metadata");
        assert_eq!(direct.attachments, preview.attachments);
        assert_eq!(direct.summary, preview.summary);
    }

    #[test]
    fn build_attachment_limit_counts_the_compiled_drawing() {
        let png = test_png();
        let mut graph = Graph::new();
        let mut first_node = None;
        for index in 0..AGENT_MAX_IMAGES {
            let node = graph
                .add_node(
                    NodeKind::Function,
                    format!("Node {index}"),
                    "Valid body for compilation.",
                    index as f32 * 10.0,
                    0.0,
                )
                .expect("add Function node");
            if first_node.is_none() {
                first_node = Some(node);
            }
            graph
                .attach_image_bytes(node, Some(format!("image-{index}.png")), &png)
                .expect("attach node image");
        }
        assert!(
            compile_graph_preview(&graph, "At limit").is_ok(),
            "exactly the maximum node images must fit"
        );

        // Make the graph fail build validation (blank title) as well: the
        // count preflight must reject before graph.compile gets to that error.
        graph
            .edit_node(
                first_node.expect("first node"),
                crate::graph::NodeEdit {
                    title: Some(String::new()),
                    ..crate::graph::NodeEdit::default()
                },
            )
            .expect("blank title");
        graph
            .add_stroke(sample_stroke())
            .expect("add canvas ink stroke");
        let error = compile_graph_preview(&graph, "Over limit")
            .err()
            .expect("drawing pushes the build over the image limit");
        assert!(
            error.contains("17 image attachments"),
            "error should count the drawing: {error}"
        );
        assert!(
            error.contains("canvas drawing"),
            "error should explain that drawings count: {error}"
        );
        assert!(
            error.contains("at most 16"),
            "error should state the agent limit: {error}"
        );
    }

    #[test]
    fn build_preview_rejects_encoded_byte_budgets_before_compile_or_decode() {
        assert!(check_image_count(AGENT_MAX_IMAGES).is_ok());
        let count_error =
            check_image_count(AGENT_MAX_IMAGES + 1).expect_err("count over limit must fail");
        assert!(count_error.contains("at most 16"), "{count_error}");

        assert!(check_image_size("exact.png", AGENT_MAX_IMAGE_BYTES).is_ok());
        let size_error = check_image_size("big.png", AGENT_MAX_IMAGE_BYTES + 1)
            .expect_err("single image over limit must fail");
        assert!(size_error.contains("20 MiB"), "{size_error}");
        assert!(size_error.contains("big.png"), "{size_error}");

        assert!(check_image_total(AGENT_MAX_TOTAL_IMAGE_BYTES).is_ok());
        let total_error = check_image_total(AGENT_MAX_TOTAL_IMAGE_BYTES + 1)
            .expect_err("total over limit must fail");
        assert!(total_error.contains("64 MiB"), "{total_error}");
        assert!(total_error.contains("Nothing was sent"), "{total_error}");

        // One valid encoded PNG padded to 17 MiB is stored once (under the
        // 20 MiB per-image cap) and referenced four times = 68 MiB of compiled
        // image bytes. The preflight must reject from metadata before compile
        // or any drawing/copy work; the blank title would fail only in compile.
        let mut padded = test_png();
        padded.resize(17 * 1024 * 1024, 0);
        let mut graph = Graph::new();
        for index in 0..4 {
            let node = graph
                .add_node(
                    NodeKind::Function,
                    if index == 3 { "" } else { "Use image" },
                    "Valid body.",
                    index as f32 * 10.0,
                    0.0,
                )
                .expect("add Function node");
            graph
                .attach_image_bytes(node, Some("big.png".to_string()), &padded)
                .expect("attach padded PNG");
        }
        graph
            .add_stroke(sample_stroke())
            .expect("add ink so the drawing would render if compile ran");
        let error = compile_graph_preview(&graph, "Over bytes")
            .err()
            .expect("68 MiB exceeds the 64 MiB build budget");
        assert!(error.contains("64 MiB"), "{error}");
        assert!(error.contains("total"), "{error}");
    }

    #[test]
    fn build_preview_reuses_thumbnails_for_repeated_stored_images() {
        let png = test_png();
        let mut graph = Graph::new();
        for index in 0..4 {
            let node = graph
                .add_node(
                    NodeKind::Function,
                    format!("Node {index}"),
                    "Read the repeated image.",
                    index as f32 * 10.0,
                    0.0,
                )
                .expect("add Function node");
            graph
                .attach_image_bytes(node, Some("same.png".to_string()), &png)
                .expect("attach same PNG to another node");
        }
        assert_eq!(graph.image_count(), 1, "identical bytes deduplicate");
        let preview = compile_graph_preview(&graph, "Repeated").expect("compile preview");
        assert_eq!(preview.attachments.len(), 4);
        assert_eq!(preview.image_infos.len(), 4);
        let first_thumbnail = preview.image_infos[0]
            .thumbnail
            .as_ref()
            .expect("first thumbnail decoded");
        for info in &preview.image_infos[1..] {
            let thumbnail = info.thumbnail.as_ref().expect("reused thumbnail");
            assert!(
                Arc::ptr_eq(first_thumbnail, thumbnail),
                "the same stored image must decode its thumbnail once"
            );
        }
        for attachment in &preview.attachments {
            assert_eq!(attachment.bytes, png, "bytes stay exact and ordered");
        }
    }

    #[test]
    fn cancelled_build_preview_stops_between_stages_and_rerun_succeeds() {
        let png = test_png();
        let mut graph = Graph::new();
        for index in 0..3 {
            let node = graph
                .add_node(
                    NodeKind::Function,
                    format!("Cancelable {index}"),
                    "Inspect the image.",
                    index as f32 * 10.0,
                    0.0,
                )
                .expect("add Function node");
            graph
                .attach_image_bytes(node, Some("same.png".to_string()), &png)
                .expect("attach image");
        }
        graph
            .add_stroke(sample_stroke())
            .expect("add canvas ink stroke");

        assert!(
            compile_graph_preview_cancellable(&graph, "Now", &|| true)
                .expect("cancellation is not an error")
                .is_none(),
            "pre-cancelled preparation must return no preview"
        );

        // Cancel between preflight and compile: two checks only.
        let checks = AtomicUsize::new(0);
        let cancelled = || checks.fetch_add(1, Ordering::Relaxed) >= 1;
        let first = compile_graph_preview_cancellable(&graph, "Stop early", &cancelled)
            .expect("cancellation is not an error");
        assert!(first.is_none());
        assert_eq!(checks.load(Ordering::Relaxed), 2);

        // Cancel after compile but before any preview metadata/thumbnail work.
        let checks = AtomicUsize::new(0);
        let cancelled = || checks.fetch_add(1, Ordering::Relaxed) >= 2;
        let second = compile_graph_preview_cancellable(&graph, "Stop after compile", &cancelled)
            .expect("cancellation is not an error");
        assert!(second.is_none());
        assert_eq!(checks.load(Ordering::Relaxed), 3);

        // A normal rerun after cancellation produces the complete preview.
        let preview = compile_graph_preview(&graph, "Rerun").expect("rerun preview");
        assert_eq!(preview.attachments.len(), 4);
        assert_eq!(preview.image_infos.len(), 4);
        assert!(preview.summary.contains("4 images"));
        assert!(preview.summary.contains("1 ink stroke drawn"));
    }

    #[test]
    fn build_dialog_preview_is_cached_exact_and_tracks_instructions() {
        let base = "# Coding brief\n\n## Body\n\nDo the work.";
        let guidance = "Follow the repository style.";
        let memory = "Use the existing test command.";
        let initial = build_dialog_preview(base, "", guidance, memory);
        let expected_initial =
            AgentContext::build(guidance, memory, &[], base, &ContextLimits::default()).render();
        assert_eq!(initial.prompt.as_ref(), expected_initial);
        assert_eq!(initial.prompt_chars, expected_initial.chars().count());
        assert_eq!(initial.extra, "");
        assert!(
            initial
                .inclusion_note
                .contains("no additional instructions yet")
        );

        let updated = build_dialog_preview(base, "  Focus on edge cases.  ", guidance, memory);
        let expected_task = super::compose_build_task(base, "Focus on edge cases.");
        let expected_updated = AgentContext::build(
            guidance,
            memory,
            &[],
            &expected_task,
            &ContextLimits::default(),
        )
        .render();
        assert_eq!(updated.extra, "Focus on edge cases.");
        assert_eq!(updated.prompt.as_ref(), expected_updated);
        assert_eq!(updated.prompt_chars, expected_updated.chars().count());
        assert!(
            updated
                .inclusion_note
                .contains("your additional instructions, appended below")
        );

        // Explicit per-run authorization moves the exact image bytes into the
        // Build request without cloning or reordering them.
        let bytes = vec![0x89u8, b'P', b'N', b'G', 1, 2, 3, 4];
        let bytes_ptr = bytes.as_ptr();
        let images = vec![agent::Attachment {
            name: "diagram.png".to_string(),
            mime: "image/png".to_string(),
            bytes,
        }];
        let model = sample_model("model-a");
        let local = sample_local();
        let request = build_authorized_request(
            model.clone(),
            PathBuf::from("/tmp/workspace-a"),
            expected_updated.clone(),
            images,
            local.clone(),
        );
        assert_eq!(request.prompt, expected_updated);
        assert_eq!(request.access, agent::Access::Build);
        assert_eq!(request.model, model);
        assert_eq!(request.local, local);
        assert_eq!(request.workspace, PathBuf::from("/tmp/workspace-a"));
        assert_eq!(request.images.len(), 1);
        assert_eq!(request.images[0].name, "diagram.png");
        assert_eq!(request.images[0].bytes.as_ptr(), bytes_ptr);
        assert_eq!(
            request.images[0].bytes,
            vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4]
        );
    }

    #[test]
    fn graphics_only_ink_is_content_and_round_trips_through_save_format() {
        let mut graph = Graph::new();
        assert!(graph_is_pristine(&graph));
        graph
            .add_stroke(sample_stroke())
            .expect("add canvas ink stroke");
        assert!(
            !graph_is_pristine(&graph),
            "an ink-only graph is not pristine and must not be silently replaced"
        );
        assert_eq!(graph.strokes().len(), 1);

        let json = graph.to_json().expect("serialize ink-only graph");
        let restored = Graph::from_json(&json).expect("restore ink-only graph");
        assert_eq!(restored, graph);
        assert_eq!(restored.strokes(), graph.strokes());
        assert!(!graph_is_pristine(&restored));

        let dir = tempfile::tempdir().expect("create temp dir");
        let path = dir.path().join("draft-graph.json");
        graph.save_to_path(&path).expect("save ink-only draft");
        let loaded = Graph::load_from_path(&path).expect("load ink-only draft");
        assert_eq!(loaded, graph);
        assert!(!graph_is_pristine(&loaded));
    }

    #[test]
    fn stale_build_preview_guard_rejects_graph_workspace_and_target_changes() {
        let mut graph = Graph::new();
        graph
            .add_stroke(sample_stroke())
            .expect("add canvas ink stroke");
        let guard = BuildPreviewGuard {
            expected_graph: graph.clone(),
            workspace: PathBuf::from("/tmp/workspace-a"),
            title: "Graph A".to_string(),
            canvas_id: None,
            model: sample_model("model-a"),
            local: sample_local(),
            guidance: Some("guidance-a".to_string()),
            memory: "memory-a".to_string(),
        };
        let workspace_a = Path::new("/tmp/workspace-a");
        assert_eq!(
            guard.stale_reason(
                &graph,
                Some(workspace_a),
                "Graph A",
                None,
                &sample_model("model-a"),
                &sample_local(),
                Some("guidance-a"),
                "memory-a",
                false,
            ),
            None
        );

        let workspace_reason = guard
            .stale_reason(
                &graph,
                Some(Path::new("/tmp/workspace-b")),
                "Graph A",
                None,
                &sample_model("model-a"),
                &sample_local(),
                Some("guidance-a"),
                "memory-a",
                false,
            )
            .expect("workspace change must stale the preview");
        assert!(workspace_reason.contains("workspace"));

        let mut edited = graph.clone();
        edited
            .add_stroke(Stroke {
                points: vec![InkPoint {
                    x: 80.0,
                    y: 80.0,
                    pressure: 1.0,
                }],
                color: 0x002E_C4F1,
                width: 4.0,
            })
            .expect("edit stroke");
        let graph_reason = guard
            .stale_reason(
                &edited,
                Some(workspace_a),
                "Graph A",
                None,
                &sample_model("model-a"),
                &sample_local(),
                Some("guidance-a"),
                "memory-a",
                false,
            )
            .expect("graph edit must stale the preview");
        assert!(graph_reason.contains("graph"));
        assert!(
            guard
                .stale_reason(
                    &graph,
                    Some(workspace_a),
                    "Renamed graph",
                    None,
                    &sample_model("model-a"),
                    &sample_local(),
                    Some("guidance-a"),
                    "memory-a",
                    false,
                )
                .is_some(),
            "document title change must stale the preview"
        );
        assert!(
            guard
                .stale_reason(
                    &graph,
                    Some(workspace_a),
                    "Graph A",
                    Some(uuid::Uuid::new_v4()),
                    &sample_model("model-a"),
                    &sample_local(),
                    Some("guidance-a"),
                    "memory-a",
                    false,
                )
                .is_some(),
            "canvas change must stale the preview"
        );

        let model_reason = guard
            .stale_reason(
                &graph,
                Some(workspace_a),
                "Graph A",
                None,
                &sample_model("model-b"),
                &sample_local(),
                Some("guidance-a"),
                "memory-a",
                false,
            )
            .expect("model change must stale the preview");
        assert!(model_reason.contains("model"));

        let mut other_local = sample_local();
        other_local.base_url = "http://127.0.0.1:2/v1".to_string();
        let local_reason = guard
            .stale_reason(
                &graph,
                Some(workspace_a),
                "Graph A",
                None,
                &sample_model("model-a"),
                &other_local,
                Some("guidance-a"),
                "memory-a",
                false,
            )
            .expect("endpoint change must stale the preview");
        assert!(local_reason.contains("endpoint"));

        let memory_reason = guard
            .stale_reason(
                &graph,
                Some(workspace_a),
                "Graph A",
                None,
                &sample_model("model-a"),
                &sample_local(),
                Some("guidance-a"),
                "memory-b",
                false,
            )
            .expect("workspace memory change must stale the preview");
        assert!(memory_reason.contains("memory"), "{memory_reason}");
        let guidance_reason = guard
            .stale_reason(
                &graph,
                Some(workspace_a),
                "Graph A",
                None,
                &sample_model("model-a"),
                &sample_local(),
                Some("guidance-b"),
                "memory-a",
                false,
            )
            .expect("workspace guidance change must stale the preview");
        assert!(guidance_reason.contains("guidance"), "{guidance_reason}");
        let pending_reason = guard
            .stale_reason(
                &graph,
                Some(workspace_a),
                "Graph A",
                None,
                &sample_model("model-a"),
                &sample_local(),
                Some("guidance-a"),
                "memory-a",
                true,
            )
            .expect("pending memory save must stale the preview");
        assert!(pending_reason.contains("saved"), "{pending_reason}");
    }

    #[test]
    fn build_dialog_rejects_pending_or_changed_workspace_context_and_dispatches_exact_prompt() {
        let guidance = "Follow the repository style.";
        let frozen_memory = "Use the old verified memory.";
        let current_memory = "Use the new changed memory.";
        let base = "# Coding brief\n\nDo the work.";

        // Authorization is rejected while memory is saving, or if guidance or
        // memory changed after the preview was shown.
        assert!(
            build_dialog_context_stale_reason(
                Some(guidance),
                frozen_memory,
                Some(guidance),
                frozen_memory,
                true,
            )
            .expect("pending memory save must reject authorization")
            .contains("saved")
        );
        assert!(
            build_dialog_context_stale_reason(
                Some(guidance),
                frozen_memory,
                Some("Changed guidance"),
                frozen_memory,
                false,
            )
            .expect("changed guidance must reject authorization")
            .contains("guidance")
        );
        assert!(
            build_dialog_context_stale_reason(
                Some(guidance),
                frozen_memory,
                Some(guidance),
                current_memory,
                false,
            )
            .expect("changed memory must reject authorization")
            .contains("memory")
        );
        assert_eq!(
            build_dialog_context_stale_reason(
                Some(guidance),
                frozen_memory,
                Some(guidance),
                frozen_memory,
                false,
            ),
            None
        );

        // The initial preview is exact for the frozen context and instructions.
        let initial = build_dialog_preview(base, "", guidance, frozen_memory);
        assert_eq!(
            build_dialog_dispatch_prompt(base, "", Some(guidance), frozen_memory, &initial,)
                .expect("unchanged preview dispatches exact prompt"),
            initial.prompt.to_string()
        );
        assert!(initial.prompt.contains(frozen_memory));
        assert!(!initial.prompt.contains(current_memory));

        // Changing instructions refreshes only against the frozen memory and
        // never silently swaps in current workspace memory.
        let updated =
            build_dialog_preview(base, "  Focus on edge cases.  ", guidance, frozen_memory);
        assert!(updated.prompt.contains(frozen_memory));
        assert!(!updated.prompt.contains(current_memory));
        let exact = build_dialog_dispatch_prompt(
            base,
            "Focus on edge cases.",
            Some(guidance),
            frozen_memory,
            &updated,
        )
        .expect("updated preview dispatches exact frozen-context prompt");
        assert_eq!(exact, updated.prompt.to_string());

        // A stale cache or mismatched live instructions is rejected instead of
        // being silently rebuilt with different memory/instructions.
        assert!(
            build_dialog_dispatch_prompt(base, "", Some(guidance), current_memory, &initial,)
                .is_err()
        );
        assert!(
            build_dialog_dispatch_prompt(
                base,
                "Different instructions",
                Some(guidance),
                frozen_memory,
                &initial,
            )
            .is_err()
        );
    }

    #[test]
    fn graph_build_storage_preflight_uses_small_store_limits_before_dispatch() {
        let limits = ConversationLimits {
            max_bytes: 8 * 1024,
            max_entries: 100,
        };
        let oversized = graph_build_entry("Large graph", &"x".repeat(4_000));
        let refusal = preflight_turn_entry(&oversized, limits, "graph build")
            .expect_err("oversized graph build entry must be refused");
        assert!(refusal.contains("8192"), "{refusal}");
        assert!(refusal.contains("no chat was created"), "{refusal}");

        let mut task = String::new();
        let mut accepted = None;
        for _ in 0..2_000 {
            task.push('x');
            let entry = graph_build_entry("Graph", &task);
            if preflight_turn_entry(&entry, limits, "graph build").is_ok() {
                accepted = Some(entry);
            } else {
                break;
            }
        }
        let accepted = accepted.expect("small graph build entry should fit");
        assert!(preflight_turn_entry(&accepted, limits, "graph build").is_ok());
        let over = graph_build_entry("Graph", &task);
        assert!(preflight_turn_entry(&over, limits, "graph build").is_err());
    }

    fn snapshot_for(
        workspace: &str,
        canvas: u64,
        editor: u64,
        change_seq: u64,
        title: &str,
        graph: &Graph,
    ) -> DocumentSnapshot {
        DocumentSnapshot {
            workspace: Some(PathBuf::from(workspace)),
            canvas_id: Some(uuid::Uuid::from_u128(canvas as u128)),
            editor_id: editor,
            change_seq,
            title: title.to_string(),
            graph: graph.clone(),
        }
    }

    #[test]
    fn stale_open_snapshot_rejects_workspace_canvas_document_and_graph_changes() {
        let graph = Graph::starter();
        let origin = snapshot_for("/tmp/ws-a", 1, 10, 3, "Canvas 1", &graph);
        assert_eq!(origin.mismatch(&origin), None);

        let other_workspace = snapshot_for("/tmp/ws-b", 1, 11, 3, "Canvas 1", &graph);
        assert_eq!(
            origin.mismatch(&other_workspace),
            Some(DocumentMismatch::Workspace)
        );

        let other_canvas = snapshot_for("/tmp/ws-a", 2, 11, 3, "Canvas 1", &graph);
        assert_eq!(
            origin.mismatch(&other_canvas),
            Some(DocumentMismatch::Canvas)
        );

        // A -> B -> A: workspace, canvas, title and even graph match again,
        // but the replacement document has a fresh editor/change identity.
        let replacement_same_ids = snapshot_for("/tmp/ws-a", 1, 12, 3, "Canvas 1", &graph);
        assert_eq!(
            origin.mismatch(&replacement_same_ids),
            Some(DocumentMismatch::Document)
        );

        let renamed = snapshot_for("/tmp/ws-a", 1, 10, 3, "Renamed", &graph);
        assert_eq!(origin.mismatch(&renamed), Some(DocumentMismatch::Document));

        let mut edited_graph = graph.clone();
        edited_graph
            .add_stroke(sample_stroke())
            .expect("edit stroke");
        let edited = snapshot_for("/tmp/ws-a", 1, 10, 4, "Canvas 1", &edited_graph);
        assert_eq!(origin.mismatch(&edited), Some(DocumentMismatch::Graph));

        // Edit then undo: the graph bytes match, but the document revision
        // advanced, so the stale open still cannot apply.
        let edit_cycle = snapshot_for("/tmp/ws-a", 1, 10, 5, "Canvas 1", &graph);
        assert_eq!(origin.mismatch(&edit_cycle), Some(DocumentMismatch::Graph));
    }

    #[test]
    fn async_replacement_identity_rejects_a_b_a_and_edits_without_cloning_graph() {
        let origin = super::DocumentIdentity {
            workspace: Some(PathBuf::from("/tmp/ws-a")),
            canvas_id: Some(uuid::Uuid::from_u128(1)),
            editor_id: 10,
            change_seq: 3,
            title: "Canvas 1".to_string(),
        };
        assert_eq!(origin, origin.clone());

        let mut replacement = origin.clone();
        replacement.editor_id = 12;
        assert_ne!(origin, replacement, "A -> B -> A must not match");

        let mut edited = origin.clone();
        edited.change_seq = 4;
        assert_ne!(origin, edited, "an edit during the save must stale it");

        let mut other_canvas = origin.clone();
        other_canvas.canvas_id = Some(uuid::Uuid::from_u128(2));
        assert_ne!(origin, other_canvas);

        let mut renamed = origin.clone();
        renamed.title = "Renamed".to_string();
        assert_ne!(origin, renamed);
    }

    #[test]
    fn save_as_only_matches_original_document_and_exact_content() {
        let first = Graph::new();
        let mut second = first.clone();
        second
            .add_stroke(sample_stroke())
            .expect("add distinguishing stroke");
        let origin = snapshot_for("/tmp/ws-a", 1, 10, 3, "Canvas 1", &first);

        // Normal unchanged completion matches document and content.
        let same = origin.clone();
        assert!(origin.same_placement(&same));
        assert!(origin.same_document(&same));
        assert!(origin.same_content(&same, &first));

        // A new edit during Save As is preserved; the earlier export cannot
        // attach itself to or rescue the edited document.
        let edited = snapshot_for("/tmp/ws-a", 1, 10, 4, "Canvas 1", &second);
        assert!(origin.same_placement(&edited));
        assert!(origin.same_document(&edited));
        assert!(!origin.same_content(&edited, &first));
        assert!(!origin.same_content(&edited, &second));

        // Even if edits return the graph to the same bytes, its revision
        // advanced during the save, so the earlier copy is not current.
        let edit_cycle = snapshot_for("/tmp/ws-a", 1, 10, 5, "Canvas 1", &first);
        assert!(!origin.same_content(&edit_cycle, &first));

        // Another canvas/workspace while saving is never the original target.
        let other_canvas = snapshot_for("/tmp/ws-a", 2, 11, 3, "Canvas 1", &first);
        assert!(!origin.same_placement(&other_canvas));
        assert!(!origin.same_document(&other_canvas));
        let other_workspace = snapshot_for("/tmp/ws-b", 1, 11, 3, "Canvas 1", &first);
        assert!(!origin.same_placement(&other_workspace));
        assert!(!origin.same_document(&other_workspace));

        // A -> B -> A returns the same workspace/canvas/graph, but it is a
        // replacement document and must not receive the earlier save.
        let returned = snapshot_for("/tmp/ws-a", 1, 12, 3, "Canvas 1", &first);
        assert!(origin.same_placement(&returned));
        assert!(!origin.same_document(&returned));
        assert!(!origin.same_current(&returned, &first));

        // The graph changed after launch but before the picker resolved: the
        // launch snapshot is still what gets saved, and it is no longer the
        // current content, so no external/rescue state is recorded.
        assert!(!origin.same_content(&same, &second));
        assert!(origin.same_content(&same, &first));
    }

    #[test]
    fn close_failure_cancelled_transition_settles_conflict_and_failure_without_wedging() {
        // Replay: a transition started an async flush (write_seq Some), close
        // cancelled the transition, then an earlier chat/memory flush failed
        // and kept the window open. Its late completion must still settle the
        // document's outstanding write, including conflicts/failures, while
        // installing no transition UI.
        let mut doc = GraphDoc::starter();
        doc.dirty = true;
        doc.change_seq = 7;
        doc.saved_seq = 5;
        doc.write_seq = Some(41);

        let conflict = settle_cancelled_doc_save(
            &mut doc,
            41,
            7,
            GraphSaveOutcome::Conflict("remote changed".to_string()),
        )
        .expect("cancelled transition still owns the live write");
        let AsyncGraphSaveStatus::Failed(message) = conflict.status else {
            panic!("conflict must surface as a failed settle status");
        };
        assert!(
            message.contains("Save conflict: remote changed"),
            "{message}"
        );
        assert_eq!(doc.write_seq, None, "write_seq must be cleared");
        assert!(doc.dirty, "local edits stay dirty for retry");
        assert!(
            doc.error.is_some(),
            "conflict remains visible for manual retry"
        );
        assert!(!conflict.clear_carried_draft);

        // A failure outcome likewise clears the in-flight slot rather than
        // wedging begin_autosave forever.
        doc.error = None;
        doc.write_seq = Some(42);
        let failed = settle_cancelled_doc_save(
            &mut doc,
            42,
            7,
            GraphSaveOutcome::Failed("disk full".to_string()),
        )
        .expect("cancelled transition failure settles");
        assert!(matches!(failed.status, AsyncGraphSaveStatus::Failed(_)));
        assert_eq!(doc.write_seq, None);
        assert!(doc.dirty);
        assert!(
            doc.error
                .as_deref()
                .is_some_and(|e| e.contains("disk full")),
            "{:?}",
            doc.error
        );
    }

    #[test]
    fn cancelled_transition_settles_newer_edits_for_retry_and_ignores_mismatched_write() {
        let mut doc = GraphDoc::starter();
        doc.dirty = true;
        doc.change_seq = 9;
        doc.saved_seq = 6;
        doc.write_seq = Some(50);

        // The saved revision committed, but a newer edit landed; the old
        // outcome must keep the newer graph dirty and make autosave retry live.
        let committed = settle_cancelled_doc_save(&mut doc, 50, 6, GraphSaveOutcome::Committed)
            .expect("same document+write sequence settles");
        assert!(matches!(committed.status, AsyncGraphSaveStatus::Retry));
        assert_eq!(doc.write_seq, None);
        assert!(doc.dirty);
        assert_eq!(doc.change_seq, 9);
        assert!(doc.error.is_none());

        // Superseded with newer dirty edits also yields a retryable state.
        doc.write_seq = Some(51);
        let superseded = settle_cancelled_doc_save(&mut doc, 51, 6, GraphSaveOutcome::Superseded)
            .expect("matching superseded write settles");
        assert!(matches!(superseded.status, AsyncGraphSaveStatus::Retry));
        assert_eq!(doc.write_seq, None);
        assert!(doc.dirty);
        assert!(doc.error.is_none());

        // An older outcome arriving while a newer write owns write_seq must be
        // ignored entirely: no state, error, or write-sequence mutation.
        doc.write_seq = Some(52);
        doc.dirty = true;
        doc.error = None;
        let stale = settle_cancelled_doc_save(
            &mut doc,
            51,
            6,
            GraphSaveOutcome::Failed("stale failure".to_string()),
        );
        assert!(stale.is_none());
        assert_eq!(doc.write_seq, Some(52));
        assert!(doc.dirty);
        assert!(doc.error.is_none());

        // Exact current commit clears dirty and authorizes carried-draft cleanup.
        doc.change_seq = 10;
        doc.saved_seq = 9;
        doc.write_seq = Some(53);
        let clean = settle_cancelled_doc_save(&mut doc, 53, 10, GraphSaveOutcome::Committed)
            .expect("exact current commit settles");
        assert!(matches!(clean.status, AsyncGraphSaveStatus::Saved));
        assert!(clean.clear_carried_draft);
        assert_eq!(doc.write_seq, None);
        assert!(!doc.dirty);
        assert_eq!(doc.saved_seq, 10);
        assert!(doc.error.is_none());
    }
}
