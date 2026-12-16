//! Plain data types shared by the aero application shell.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use gpui::{Entity, RenderImage, ScrollHandle, SharedString};
use gpui_component::input::InputState;

use crate::agent;
use crate::graph::Graph;
#[cfg(test)]
use crate::store::ContinuationReason;
use crate::store::{
    AppendTurnOutcome, ContinuationInfo, Conversation, ConversationId, ConversationLimits,
    ConversationSummary, Store, TranscriptEntry, transcript_entry_storage_upper_bound,
    transcript_text_storage_upper_bound,
};
use aero::canvases::GraphRevision;

/// Clear acknowledgement appended when a live reply is stopped early because
/// this chat's storage budget is full. The partial reply above is kept intact.
pub const STORAGE_LIMIT_STOP_MARKER: &str = "Stopped early: this chat reached its storage limit, so the rest of the reply was not received. The partial reply above was preserved and will be saved.";
/// Reserved headroom for stop/storage markers, coalescing and envelope
/// metadata so an accepted turn always serializes below the hard cap.
pub const STORAGE_TURN_HEADROOM_BYTES: usize = 4 * 1024;

/// Return the maximum conservative serialized cost (including the user entry)
/// and the initial cost for an accepted turn. `None` means even the user entry
/// is too large to fit safely in a fresh conversation, so the send must be
/// refused before clearing the composer/draft.
pub fn turn_storage_budget(
    user_entry: &TranscriptEntry,
    limits: ConversationLimits,
) -> Option<(usize, usize)> {
    let initial = transcript_entry_storage_upper_bound(user_entry);
    let fresh = limits.fresh_entries_budget();
    let budget = fresh.saturating_sub(STORAGE_TURN_HEADROOM_BYTES);
    if initial > budget {
        return None;
    }
    Some((budget, initial))
}

/// True when a plain user prompt's persisted transcript entry fits with
/// storage headroom in a fresh conversation.
pub fn prompt_fits_turn_storage(prompt: &str, limits: ConversationLimits) -> bool {
    let cost = transcript_text_storage_upper_bound(prompt);
    cost <= limits
        .fresh_entries_budget()
        .saturating_sub(STORAGE_TURN_HEADROOM_BYTES)
}

/// True when an expanded Action/Build persisted user entry fits with headroom.
pub fn entry_fits_turn_storage(entry: &TranscriptEntry, limits: ConversationLimits) -> bool {
    turn_storage_budget(entry, limits).is_some()
}

/// Why an expanded persisted user entry cannot be accepted into a fresh
/// conversation under the store's actual limits.
pub fn turn_entry_storage_refusal(limits: ConversationLimits, subject: &str) -> String {
    format!(
        "The {subject} is too large to store safely in a new chat (its persisted transcript entry exceeds the {} byte conversation storage budget). Nothing was sent and no chat was created; shorten the message or its expanded task and try again.",
        limits.max_bytes
    )
}

/// Preflight an expanded Graph/Action persisted entry against concrete store
/// limits before flushing, creating a dedicated chat, or changing the view.
pub fn preflight_turn_entry(
    entry: &TranscriptEntry,
    limits: ConversationLimits,
    subject: &str,
) -> Result<(), String> {
    if entry_fits_turn_storage(entry, limits) {
        Ok(())
    } else {
        Err(turn_entry_storage_refusal(limits, subject))
    }
}

/// Create a dedicated chat only after its persisted user entry is proven to
/// fit the store's actual conversation limits. A refusal never leaves an empty
/// dedicated chat behind.
pub fn create_dedicated_chat_if_entry_fits(
    store: &Store,
    workspace: &Path,
    name: &str,
    entry: &TranscriptEntry,
    subject: &str,
) -> Result<(Conversation, Option<String>), String> {
    preflight_turn_entry(entry, store.conversation_limits(), subject)?;
    store
        .create_conversation_with_warning(workspace, name)
        .map_err(|err| {
            format!(
                "The dedicated chat couldn't be created, so nothing was sent and your view was left unchanged: {err:#}"
            )
        })
}

/// Prefix used for the persisted user entry of a graph build. It lets the
/// transcript show a concise summary while keeping the exact compiled brief
/// available (and copyable) underneath.
pub const GRAPH_BUILD_PREFIX: &str = "Graph build — ";

/// Header label for a graph build that is still running in the live tail.
pub const GRAPH_BUILD_ACTIVE_LABEL: &str = "ACTIVE · BUILD ACCESS AUTHORIZED";
/// Header label for a persisted graph build once the composer is back in Ask.
pub const GRAPH_BUILD_HISTORICAL_LABEL: &str = "HISTORICAL · RAN WITH BUILD ACCESS";
/// Short note that keeps a completed build distinct from the next message's mode.
pub const GRAPH_BUILD_HISTORICAL_NOTE: &str = "Historical request: this build already ran with workspace edit access; the current Ask mode applies only to new messages.";

/// Badge shown beside a graph-build chat name in the toolbar.
pub fn graph_build_badge(running: bool) -> &'static str {
    if running {
        "BUILD RUNNING"
    } else {
        "BUILD HISTORY"
    }
}

/// Build the transcript entry that opens a graph build conversation.
pub fn graph_build_entry(summary: &str, task: &str) -> TranscriptEntry {
    TranscriptEntry::user(format!("{GRAPH_BUILD_PREFIX}{summary}\n\n{task}"))
}

/// If `text` is a graph-build user entry, return `(summary, compiled_brief)`.
pub fn split_graph_build(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix(GRAPH_BUILD_PREFIX)?;
    match rest.split_once("\n\n") {
        Some((summary, task)) => Some((summary, task)),
        None => Some((rest, "")),
    }
}

/// Prefix used for the persisted user entry of a reusable action run.
/// Ask actions use `Action — ` and are never labelled as graph builds.
pub const ACTION_ASK_PREFIX: &str = "Action — ";
/// Prefix used for a saved action that was explicitly authorized with Build
/// access. It keeps build-access history distinct from Ask actions.
pub const ACTION_BUILD_PREFIX: &str = "Action build — ";
/// Dedicated chat name prefix for an Ask action.
pub const ACTION_CHAT_PREFIX: &str = "Action · ";
/// Dedicated chat name prefix for a Build action.
pub const ACTION_BUILD_CHAT_PREFIX: &str = "Action build · ";

/// Parsed reusable-action transcript entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionEntry<'a> {
    pub build: bool,
    pub summary: &'a str,
    pub task: &'a str,
}

/// Build the transcript entry that opens a dedicated action chat.
pub fn action_entry(summary: &str, task: &str, build: bool) -> TranscriptEntry {
    let prefix = if build {
        ACTION_BUILD_PREFIX
    } else {
        ACTION_ASK_PREFIX
    };
    TranscriptEntry::user(format!("{prefix}{summary}\n\n{task}"))
}

/// Safe persisted task text for a saved action that used input values.
///
/// Only the literal `{{name}}` placeholder names from the workflow definition
/// are stored; entered values are never copied into the transcript or history.
pub fn action_placeholder_task(parameters: &[String]) -> String {
    let placeholders = parameters
        .iter()
        .map(|name| format!("{{{{{name}}}}}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "Workflow inputs: {placeholders}\n\nEntered values were used for this one run only and are not saved in this action chat's transcript or history."
    )
}

/// Split a saved-action user entry into its access mode, summary and task.
pub fn split_action_entry(text: &str) -> Option<ActionEntry<'_>> {
    let (build, rest) = if let Some(rest) = text.strip_prefix(ACTION_BUILD_PREFIX) {
        (true, rest)
    } else {
        let rest = text.strip_prefix(ACTION_ASK_PREFIX)?;
        (false, rest)
    };
    let (summary, task) = match rest.split_once("\n\n") {
        Some((summary, task)) => (summary, task),
        None => (rest, ""),
    };
    Some(ActionEntry {
        build,
        summary,
        task,
    })
}

/// Base name (before uniqueness suffixing) for a dedicated action chat.
pub fn action_chat_base(action_name: &str, build: bool) -> String {
    if build {
        format!("{ACTION_BUILD_CHAT_PREFIX}{action_name}")
    } else {
        format!("{ACTION_CHAT_PREFIX}{action_name}")
    }
}

/// True when a conversation is a dedicated Action chat (Ask or Build).
pub fn is_action_chat_name(name: &str) -> bool {
    name.starts_with(ACTION_CHAT_PREFIX) || name.starts_with(ACTION_BUILD_CHAT_PREFIX)
}

/// True when a chat carries historical Build authorization (graph build or
/// authorized Build action). Ask actions are deliberately excluded.
pub fn has_build_history(name: &str, entries: &[TranscriptEntry]) -> bool {
    name.starts_with("Graph build")
        || name.starts_with(ACTION_BUILD_CHAT_PREFIX)
        || entries.iter().any(|entry| {
            entry.text.starts_with(GRAPH_BUILD_PREFIX)
                || entry.text.starts_with(ACTION_BUILD_PREFIX)
        })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tab {
    Graph,
    Chat,
}

/// What the current main panel is showing. The model picker, Dictate and
/// Selection temporarily take over the central tab and return to
/// `return_tab` when they close.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MainView {
    Tab(Tab),
    Picker,
    Dictate,
    Selection,
    ActionPanel,
}

/// The read-only `Ask` mode versus the workspace-writing `Build` mode for chat.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ComposerMode {
    Ask,
    Build,
}

impl ComposerMode {
    pub fn access(self) -> agent::Access {
        match self {
            Self::Ask => agent::Access::Ask,
            Self::Build => agent::Access::Build,
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Self::Ask => "Next message only: Ask is read-only and won't edit this workspace.",
            Self::Build => {
                "Next message: Build may create and edit files in this folder after you confirm."
            }
        }
    }
}

/// Public, non-sensitive description of the selected model source.
pub fn source_title(source: &agent::Source) -> &'static str {
    match source {
        agent::Source::Local => "Local endpoint",
        agent::Source::OpenCode => "OpenCode",
        agent::Source::OpenAI => "OpenAI",
        agent::Source::Pi => "Pi",
    }
}

/// Two-letter badge for the source.
pub fn source_badge(source: &agent::Source) -> &'static str {
    match source {
        agent::Source::Local => "LO",
        agent::Source::OpenCode => "OC",
        agent::Source::OpenAI => "AI",
        agent::Source::Pi => "PI",
    }
}

pub fn model_display_label(model: &agent::Model) -> String {
    let label = model.label.trim();
    if label.is_empty() {
        if model.id.trim().is_empty() {
            format!("{} default", source_title(&model.source))
        } else {
            model.id.clone()
        }
    } else {
        label.to_string()
    }
}

/// A successful Save As copy of one exact graph revision. Closing may use it
/// only while it still matches the current in-memory graph and the file on
/// disk still contains exactly that exported graph.
#[derive(Debug, Clone)]
pub struct RescueCopy {
    pub path: PathBuf,
    pub graph: Graph,
}

impl RescueCopy {
    /// True only when the rescued snapshot is the exact current graph revision.
    pub fn covers(&self, current: &Graph) -> bool {
        &self.graph == current
    }
}

/// Exact ownership of a carried pre-workspace local draft. Cleanup may remove
/// the file only while its locked bytes still have this revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalDraftOwnership {
    pub path: PathBuf,
    pub revision: GraphRevision,
}

/// A validated local draft snapshot ready to adopt into a workspace.
#[derive(Debug, Clone)]
pub struct CarriedDraft {
    pub graph: Graph,
    pub ownership: LocalDraftOwnership,
}

/// Autosave state for the workspace graph document.
#[derive(Debug, Clone)]
pub struct GraphDoc {
    /// Human readable document title (workspace graph or imported file stem).
    pub title: String,
    /// File the graph was imported from or last exported to, if any.
    pub external_path: Option<PathBuf>,
    /// A change has not been written to the workspace autosave slot yet.
    pub dirty: bool,
    /// Sequence number of the newest change (from the autosave gate).
    pub change_seq: u64,
    /// Sequence number of the background write currently in flight, if any.
    pub write_seq: Option<u64>,
    /// Sequence number that was last committed successfully.
    pub saved_seq: u64,
    /// Monotonic time of the last successful save (for status text).
    pub last_saved: Option<Instant>,
    /// Last autosave error, cleared by the next successful write.
    pub error: Option<String>,
    /// The graph still equals the untouched starter/draft baseline.
    pub pristine: bool,
    /// A verified external Save As copy of the exact current graph, if any.
    /// Recording one never marks the workspace autosave slot as saved.
    pub rescue: Option<RescueCopy>,
    /// Exact local draft revision carried into this workspace, if any.
    pub carried_draft: Option<LocalDraftOwnership>,
}

impl GraphDoc {
    pub fn starter() -> Self {
        Self {
            title: "Starter graph".to_string(),
            external_path: None,
            dirty: false,
            change_seq: 0,
            write_seq: None,
            saved_seq: 0,
            last_saved: None,
            error: None,
            pristine: true,
            rescue: None,
            carried_draft: None,
        }
    }

    /// A fresh document with no save history. `title` names the document.
    pub fn fresh(title: impl Into<String>, external_path: Option<PathBuf>) -> Self {
        Self {
            title: title.into(),
            external_path,
            dirty: true,
            change_seq: 0,
            write_seq: None,
            saved_seq: 0,
            last_saved: None,
            error: None,
            pristine: false,
            rescue: None,
            carried_draft: None,
        }
    }

    /// Record a successful Save As only when it exported the exact current
    /// graph and the destination is not the autosave slot itself. Failed or
    /// cancelled saves never call this, and saving a rescue copy leaves the
    /// workspace/draft dirty and error state untouched.
    pub fn record_rescue_copy(
        &mut self,
        path: PathBuf,
        saved_graph: Graph,
        current: &Graph,
        is_autosave_slot: bool,
    ) -> bool {
        if is_autosave_slot || &saved_graph != current {
            return false;
        }
        self.rescue = Some(RescueCopy {
            path,
            graph: saved_graph,
        });
        true
    }

    /// Invalidate a rescue copy after the graph changes.
    pub fn clear_rescue_copy(&mut self) {
        self.rescue = None;
    }
}

/// Where one compiled image attachment came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BuildImageSource {
    /// An image attached to a node, identified by its compiled node position.
    Node { index: usize, title: String },
    /// The whole-canvas freehand drawing rendered as the final PNG.
    CanvasDrawing { strokes: usize },
}

impl BuildImageSource {
    /// Human-readable source line shown in the Build preview. Drawings are
    /// never assigned a fake node.
    pub fn label(&self) -> String {
        match self {
            Self::Node { index, title } => format!("node {index} · {title}"),
            Self::CanvasDrawing { strokes } => format!(
                "Canvas drawing · {strokes} stroke{}",
                if *strokes == 1 { "" } else { "s" }
            ),
        }
    }

    /// `true` when this attachment is the rendered canvas drawing.
    pub fn is_drawing(&self) -> bool {
        matches!(self, Self::CanvasDrawing { .. })
    }
}

/// Display information about one compiled image attachment.
#[derive(Clone)]
pub struct BuildImageInfo {
    pub reference: String,
    pub name: String,
    pub source: BuildImageSource,
    pub media: String,
    pub width: u32,
    pub height: u32,
    pub bytes: usize,
    /// Small decoded preview thumbnail (created off the UI thread).
    pub thumbnail: Option<Arc<RenderImage>>,
}

impl fmt::Debug for BuildImageInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BuildImageInfo")
            .field("reference", &self.reference)
            .field("name", &self.name)
            .field("source", &self.source)
            .field("media", &self.media)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("bytes", &self.bytes)
            .field("has_thumbnail", &self.thumbnail.is_some())
            .finish()
    }
}

/// Loaded state for the currently selected workspace.
pub struct WorkspaceState {
    pub path: PathBuf,
    pub name: String,
    pub memory: String,
    pub convs: Vec<ConversationSummary>,
    pub active_conv: Option<ConversationId>,
    pub conversation: Option<Conversation>,
    /// Entries that finished but could not be persisted yet. They stay visible
    /// and are retried before anything else touches the conversation.
    pub pending_entries: Vec<TranscriptEntry>,
    pub pending_conv: Option<ConversationId>,
}

/// Sidebar order shared with `Store::list_conversations`: newest update first,
/// then newest creation, then stable id order.
pub fn compare_conversation_summaries(
    a: &ConversationSummary,
    b: &ConversationSummary,
) -> Ordering {
    b.updated_at_ms
        .cmp(&a.updated_at_ms)
        .then_with(|| b.created_at_ms.cmp(&a.created_at_ms))
        .then_with(|| a.id.cmp(&b.id))
}

fn upsert_summary_value(convs: &mut Vec<ConversationSummary>, summary: ConversationSummary) {
    if let Some(existing) = convs.iter_mut().find(|chat| chat.id == summary.id) {
        *existing = summary;
    } else {
        convs.push(summary);
    }
    convs.sort_by(compare_conversation_summaries);
}

#[cfg(test)]
/// Update one summary in place (or insert it) without re-reading every chat
/// file in the workspace. Other summaries, including ones whose files are
/// currently unreadable, stay exactly as they were.
pub fn upsert_conversation_summary(
    convs: &mut Vec<ConversationSummary>,
    conversation: &Conversation,
) {
    upsert_summary_value(convs, ConversationSummary::from(conversation));
}

/// Remove one summary by id, returning the removed row if present.
pub fn remove_conversation_summary(
    convs: &mut Vec<ConversationSummary>,
    id: ConversationId,
) -> Option<ConversationSummary> {
    let index = convs.iter().position(|chat| chat.id == id)?;
    Some(convs.remove(index))
}

#[cfg(test)]
/// Keep the current active chat if it survived a deletion; otherwise prefer the
/// first remaining summary in sidebar order.
pub fn next_active_after_removal(
    convs: &[ConversationSummary],
    previous_active: Option<ConversationId>,
) -> Option<ConversationId> {
    previous_active
        .filter(|id| convs.iter().any(|chat| chat.id == *id))
        .or_else(|| convs.first().map(|chat| chat.id))
}

/// Result of one background delete/recovery job. A committed delete always
/// removes the row and updates selection; directory-sync warnings and skipped
/// corrupt candidates are surfaced without discarding the deletion.
#[derive(Clone, Debug)]
pub struct DeleteChatRecovery {
    pub warning: Option<String>,
    pub created: Option<Conversation>,
    pub opened: Option<Conversation>,
    pub skipped_errors: Vec<String>,
    pub create_warning: Option<String>,
    pub recovery_error: Option<String>,
}

/// One completed chat-navigation store operation. The shared cell lets close
/// and quit await a job that may already have mutated disk, and ensures its
/// outcome is applied exactly once even if the foreground completion task is
/// polled later after a failed close leaves the app open.
#[derive(Clone, Debug)]
pub enum ChatNavOutcome {
    New(Result<(Conversation, Option<String>), String>),
    Switch(Result<Conversation, String>),
    Delete {
        removed_name: String,
        result: Result<DeleteChatRecovery, String>,
    },
}

pub type ChatNavOutcomeCell = Arc<(Mutex<Option<ChatNavOutcome>>, Condvar)>;

pub fn publish_chat_nav_outcome(cell: &ChatNavOutcomeCell, outcome: ChatNavOutcome) {
    let (lock, ready) = &**cell;
    let mut guard = lock.lock().unwrap_or_else(|poison| poison.into_inner());
    *guard = Some(outcome);
    ready.notify_all();
}

pub fn take_chat_nav_outcome(cell: &ChatNavOutcomeCell) -> Option<ChatNavOutcome> {
    let (lock, _) = &**cell;
    lock.lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .take()
}

/// Block the UI thread at a synchronous close/quit boundary until the
/// background store job publishes its outcome. The background closure never
/// needs GPUI, so this cannot deadlock waiting on a foreground task.
pub fn wait_chat_nav_outcome(cell: &ChatNavOutcomeCell) -> Option<ChatNavOutcome> {
    let (lock, ready) = &**cell;
    let mut guard = lock.lock().unwrap_or_else(|poison| poison.into_inner());
    loop {
        if let Some(outcome) = guard.take() {
            return Some(outcome);
        }
        guard = ready
            .wait(guard)
            .unwrap_or_else(|poison| poison.into_inner());
    }
}

/// Why a prompt must not start a run while an interactive workspace, graph or
/// canvas transition is in flight. Shared by the composer shortcut and Build
/// confirmation so both paths apply the same guard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransitionPromptBlock {
    WorkspaceOrGraph,
    CanvasOp,
}

pub fn transition_prompt_block(
    transition_busy: bool,
    canvas_op_busy: bool,
) -> Option<TransitionPromptBlock> {
    if transition_busy {
        Some(TransitionPromptBlock::WorkspaceOrGraph)
    } else if canvas_op_busy {
        Some(TransitionPromptBlock::CanvasOp)
    } else {
        None
    }
}

/// Applying an interactive workspace/graph/canvas transition must reject the
/// transition while a reply run is active instead of silently dropping it.
pub fn transition_blocked_by_active_run(running: bool) -> bool {
    running
}

/// A guarded background chat-navigation operation. Completion handlers compare
/// the captured token with the current one so a stale create/open/delete can
/// never overwrite a newer workspace or selection.
pub struct ChatNavPending {
    pub seq: u64,
    pub workspace: PathBuf,
    pub kind: ChatNavKind,
    pub outcome: ChatNavOutcomeCell,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatNavKind {
    New,
    Switch(ConversationId),
    Delete(ConversationId),
}

impl ChatNavPending {
    #[cfg(test)]
    pub fn is_current(&self, seq: u64, workspace: &Path) -> bool {
        self.seq == seq && self.workspace == workspace
    }
}

/// An unsaved workspace-memory draft preserved after a failed save. Bound to
/// the workspace path so recovery never leaks across workspaces or replaces a
/// newer successfully saved memory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailedMemoryDraft {
    pub workspace: PathBuf,
    pub text: String,
    pub error: String,
}

/// Per-workspace unsaved memory drafts from failed background saves.
#[derive(Default, Debug)]
pub struct FailedMemoryDrafts {
    entries: HashMap<PathBuf, FailedMemoryDraft>,
}

impl FailedMemoryDrafts {
    /// Record (or replace) the newest failed save for this workspace.
    pub fn record(&mut self, workspace: &Path, text: String, error: String) {
        self.entries.insert(
            workspace.to_path_buf(),
            FailedMemoryDraft {
                workspace: workspace.to_path_buf(),
                text,
                error,
            },
        );
    }

    /// Look up the preserved draft for exactly this workspace.
    pub fn get(&self, workspace: &Path) -> Option<&FailedMemoryDraft> {
        self.entries.get(workspace)
    }

    /// Keep the latest text when a recovered dialog is closed without saving,
    /// but only for workspaces that already have a preserved failed draft.
    pub fn update_text(&mut self, workspace: &Path, text: String) {
        if let Some(draft) = self.entries.get_mut(workspace) {
            draft.text = text;
        }
    }

    /// Forget a preserved draft after a newer save succeeded or the user
    /// explicitly discarded it.
    pub fn clear(&mut self, workspace: &Path) {
        self.entries.remove(workspace);
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl WorkspaceState {
    /// Entries of the active conversation plus any not-yet-persisted tail.
    pub fn pending_for_active(&self) -> &[TranscriptEntry] {
        if self.pending_conv == self.active_conv {
            &self.pending_entries
        } else {
            &[]
        }
    }

    /// Keep `combined` as the visible retryable tail before a write starts.
    pub fn remember_pending_tail(
        &mut self,
        conversation: ConversationId,
        combined: Vec<TranscriptEntry>,
    ) {
        self.pending_conv = Some(conversation);
        self.pending_entries = combined;
    }

    /// Apply a committed append without re-reading the workspace directory. The
    /// pending tail is cleared only for the conversation that was written, the
    /// active transcript is replaced only when it is still that conversation,
    /// and the sidebar summary is updated in place.
    pub fn record_appended_conversation(&mut self, conversation: Conversation) {
        let id = conversation.id;
        let summary = ConversationSummary::from(&conversation);
        if self.pending_conv == Some(id) {
            self.pending_entries.clear();
            self.pending_conv = None;
        }
        if self.active_conv == Some(id)
            || self
                .conversation
                .as_ref()
                .is_some_and(|current| current.id == id)
        {
            self.conversation = Some(conversation);
        }
        upsert_summary_value(&mut self.convs, summary);
    }

    /// Select a freshly created or opened conversation, incrementally adding
    /// its summary and clearing any old pending tail.
    pub fn activate_conversation(&mut self, conversation: Conversation) {
        let summary = ConversationSummary::from(&conversation);
        self.active_conv = Some(conversation.id);
        self.conversation = Some(conversation);
        self.pending_entries.clear();
        self.pending_conv = None;
        upsert_summary_value(&mut self.convs, summary);
    }

    /// Apply a turn that was appended into a fresh continuation conversation
    /// because the previous chat was full. The previous chat file stays
    /// untouched; if it is still active, the UI follows the continuation so
    /// the just-completed turn stays in order and visible. The pending tail is
    /// cleared exactly once, and the new continuation summary is inserted.
    pub fn record_continued_conversation(
        &mut self,
        previous: ConversationId,
        conversation: Conversation,
    ) {
        let id = conversation.id;
        let summary = ConversationSummary::from(&conversation);
        if self.pending_conv == Some(previous) || self.pending_conv == Some(id) {
            self.pending_entries.clear();
            self.pending_conv = None;
        }
        let was_active = self.active_conv == Some(previous)
            || self
                .conversation
                .as_ref()
                .is_some_and(|current| current.id == previous);
        if was_active {
            self.active_conv = Some(id);
            self.conversation = Some(conversation);
        }
        upsert_summary_value(&mut self.convs, summary);
    }

    /// Apply one committed delete/recovery outcome to the active workspace. The
    /// active conversation is replaced or cleared only when the deleted chat
    /// was selected; returns true if the selection changed so callers reset
    /// build authorization and render caches.
    pub fn apply_delete_chat_recovery(
        &mut self,
        id: ConversationId,
        recovery: &DeleteChatRecovery,
    ) -> bool {
        let previous_active = self.active_conv;
        remove_conversation_summary(&mut self.convs, id);
        self.pending_entries.clear();
        self.pending_conv = None;
        let mut changed_active = false;
        if let Some(conversation) = recovery.created.clone() {
            let next_id = conversation.id;
            self.activate_conversation(conversation);
            changed_active = previous_active != Some(next_id);
        } else if let Some(conversation) = recovery.opened.clone() {
            let next_id = conversation.id;
            self.activate_conversation(conversation);
            changed_active = previous_active != Some(next_id);
        } else if previous_active.is_none() || previous_active == Some(id) {
            // Deletion committed but no replacement could be opened or created.
            // Clear the stale selection instead of pointing at a deleted chat.
            self.active_conv = None;
            self.conversation = None;
            changed_active = previous_active.is_some();
        }
        changed_active
    }

    /// Clear a permanently unstorable tail after a full recovery copy was
    /// written. Returns true when the tail belonged to `conversation`.
    pub fn clear_pending_after_recovery(&mut self, conversation: ConversationId) -> bool {
        if self.pending_conv == Some(conversation) {
            self.pending_entries.clear();
            self.pending_conv = None;
            true
        } else {
            false
        }
    }
}

/// Build a unique continuation chat name that keeps dedicated Ask/Build chat
/// prefixes intact (`Action · …`, `Action build · …`, `Graph build · …`).
pub fn continuation_chat_name(previous_name: &str, existing: &[ConversationSummary]) -> String {
    const MAX_CHARS: usize = 60;
    let mut base = previous_name.trim();
    loop {
        if let Some(stripped) = base.strip_suffix(" (continued)") {
            base = stripped.trim_end();
            continue;
        }
        if let Some(start) = base.rfind(" (continued ") {
            let rest = &base[start + " (continued ".len()..];
            if let Some(number) = rest.strip_suffix(')')
                && !number.is_empty()
                && number.chars().all(|ch| ch.is_ascii_digit())
            {
                base = base[..start].trim_end();
                continue;
            }
        }
        break;
    }
    if base.is_empty() {
        base = "Chat";
    }
    let cleaned_base: String = base
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let candidate = |suffix: &str| {
        let max_base = MAX_CHARS.saturating_sub(suffix.chars().count());
        let mut part: String = cleaned_base.chars().take(max_base).collect();
        while part.ends_with(' ') {
            part.pop();
        }
        if part.is_empty() {
            part.push_str("Chat");
        }
        format!("{part}{suffix}")
    };
    let first = candidate(" (continued)");
    if !existing.iter().any(|chat| chat.name == first) {
        return first;
    }
    for number in 2..=9999 {
        let name = candidate(&format!(" (continued {number})"));
        if !existing.iter().any(|chat| chat.name == name) {
            return name;
        }
    }
    first
}

/// Side effects of a successful append for the app shell to surface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppendNotice {
    pub warning: Option<String>,
    /// `(continuation info, new chat name)` when the turn was rotated into a
    /// new same-workspace continuation conversation.
    pub continuation: Option<(ContinuationInfo, String)>,
}

/// Apply a structured store append outcome to workspace UI state. Continuation
/// results switch an active previous chat to the new continuation and insert
/// its summary without touching unrelated chats; ordinary results behave like
/// [`apply_append_result`]. On error the pending tail is preserved untouched.
pub fn apply_append_turn_outcome(
    ws: &mut WorkspaceState,
    requested: ConversationId,
    result: Result<AppendTurnOutcome, String>,
) -> Result<AppendNotice, String> {
    match result {
        Ok(outcome) => {
            let new_name = outcome.conversation.name.clone();
            if let Some(info) = outcome.continued_from {
                if info.previous_id != requested {
                    return Err(format!(
                        "storage continued chat {} while saving {requested}",
                        info.previous_id
                    ));
                }
                ws.record_continued_conversation(requested, outcome.conversation);
                Ok(AppendNotice {
                    warning: outcome.warning,
                    continuation: Some((info, new_name)),
                })
            } else {
                if outcome.conversation.id != requested {
                    return Err(format!(
                        "storage returned conversation {} while saving {requested}",
                        outcome.conversation.id
                    ));
                }
                ws.record_appended_conversation(outcome.conversation);
                Ok(AppendNotice {
                    warning: outcome.warning,
                    continuation: None,
                })
            }
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
/// Apply the result of an append to workspace UI state. On `Ok` the tail is
/// cleared exactly once and any committed directory-sync warning is returned
/// to the caller; on `Err` the already-recorded pending tail stays untouched so
/// a retry cannot duplicate or drop entries. A mismatched conversation id is
/// rejected as a stale/identity failure instead of overwriting the active UI.
pub fn apply_append_result(
    ws: &mut WorkspaceState,
    conversation: ConversationId,
    result: Result<(Conversation, Option<String>), String>,
) -> Result<Option<String>, String> {
    match result {
        Ok((updated, warning)) => {
            if updated.id != conversation {
                return Err(format!(
                    "storage returned conversation {} while saving {conversation}",
                    updated.id
                ));
            }
            ws.record_appended_conversation(updated);
            Ok(warning)
        }
        Err(err) => Err(err),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveSegment {
    Text(String),
    Tool(String),
    Status(String),
    Error(String),
}

impl LiveSegment {
    pub fn to_entry(&self) -> TranscriptEntry {
        match self {
            LiveSegment::Text(text) => TranscriptEntry::assistant(text.clone()),
            LiveSegment::Tool(text) => TranscriptEntry::tool(text.clone()),
            LiveSegment::Status(text) => TranscriptEntry::tool(text.clone()),
            LiveSegment::Error(text) => TranscriptEntry::error(text.clone()),
        }
    }
}

/// Metadata for a run started by a pinned reusable action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionRunMeta {
    pub action_id: uuid::Uuid,
    pub name: String,
    pub build: bool,
}

/// A running agent request. The run is owned here; dropping it cancels.
pub struct ActiveRun {
    pub id: u64,
    pub run: agent::Run,
    pub workspace: PathBuf,
    pub conversation: ConversationId,
    /// The transcript entry that opens this turn.
    pub user_entry: TranscriptEntry,
    pub segments: Vec<LiveSegment>,
    pub mode: ComposerMode,
    pub graph_build: bool,
    /// Present when this run was launched by a pinned reusable action.
    pub action: Option<ActionRunMeta>,
    pub started: Instant,
    /// Last elapsed second reported to the UI so silent runs still tick.
    pub last_tick_secs: u64,
    /// Latest human-readable progress line from the backend.
    pub activity: String,
    /// True once the user pressed Stop (or closed the window mid-run).
    pub cancelled: bool,
    /// Conservative serialized JSON cost of the user entry plus persisted
    /// (non-status) live segments accumulated so far.
    pub storage_cost_bytes: usize,
    /// Maximum conservative serialized cost allowed for this turn, leaving
    /// room for stop markers and the conversation envelope in a fresh chat.
    pub storage_budget_bytes: usize,
    /// True when the run was stopped early because its storage budget filled.
    pub storage_stopped: bool,
}

/// Result of one bounded live-event drain tick.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LiveDrainResult {
    pub changed: bool,
    pub finished: bool,
    pub disconnected_without_done: bool,
    /// True when the next event would exceed the turn's storage budget, so it
    /// was not applied and the run can stop early with a visible marker.
    pub storage_limited: bool,
}

/// Propagate a drain's storage-limit signal into the run's durable marker
/// state. Stop, pump and quit drains all route through this so the limit
/// marker cannot be lost when a background drain stops early.
pub fn note_storage_limit_drain(
    storage_stopped: &mut bool,
    activity: &mut String,
    drain: LiveDrainResult,
) -> bool {
    if drain.storage_limited {
        *storage_stopped = true;
        *activity = "Storage limit reached".to_string();
        true
    } else {
        false
    }
}

fn push_text_segment(segments: &mut Vec<LiveSegment>, chunk: &str) {
    if chunk.is_empty() {
        return;
    }
    if let Some(LiveSegment::Text(existing)) = segments.last_mut() {
        existing.push_str(chunk);
    } else {
        segments.push(LiveSegment::Text(chunk.to_string()));
    }
}

#[cfg(test)]
/// Drain at most `max_events`/`max_bytes` of agent events into the live tail.
/// Adjacent text deltas are coalesced into one in-place string append while
/// preserving ordering relative to tool/status/error segments. Any remainder
/// stays in the receiver for the next UI tick so Stop/input handling stays
/// responsive.
pub(super) fn drain_live_events(
    events: &Receiver<agent::Event>,
    segments: &mut Vec<LiveSegment>,
    activity: &mut String,
    max_events: usize,
    max_bytes: usize,
) -> LiveDrainResult {
    drain_live_events_inner(
        events,
        segments,
        activity,
        max_events,
        max_bytes,
        None,
        usize::MAX,
    )
}

fn entry_storage_cost(text: &str) -> usize {
    transcript_text_storage_upper_bound(text)
}

fn text_storage_delta(text: &str) -> usize {
    crate::store::json_escaped_text_bytes(text)
}

/// Shared bounded drain. When `storage_cost` is `Some`, the next event is
/// checked against `storage_budget` before it is applied; if it would not fit,
/// that event is not added and `storage_limited` is reported so the caller can
/// stop the run early and append a clearly visible marker with headroom.
fn drain_live_events_inner(
    events: &Receiver<agent::Event>,
    segments: &mut Vec<LiveSegment>,
    activity: &mut String,
    max_events: usize,
    max_bytes: usize,
    storage_cost: Option<&mut usize>,
    storage_budget: usize,
) -> LiveDrainResult {
    let mut result = LiveDrainResult::default();
    let mut processed_events = 0usize;
    let mut processed_bytes = 0usize;
    let mut pending_text = String::new();
    let track_storage = storage_cost.is_some();
    let mut committed_cost = storage_cost.as_deref().copied().unwrap_or(0);
    let mut pending_cost = 0usize;
    loop {
        if processed_events >= max_events || (processed_events > 0 && processed_bytes >= max_bytes)
        {
            if processed_events > 0 {
                result.changed = true;
            }
            break;
        }
        match events.try_recv() {
            Ok(agent::Event::Text(chunk)) => {
                let delta = if track_storage {
                    let extends = matches!(segments.last(), Some(LiveSegment::Text(_)));
                    if pending_text.is_empty() {
                        let overhead = if extends {
                            0
                        } else {
                            crate::store::TRANSCRIPT_ENTRY_JSON_OVERHEAD_RESERVE
                        };
                        text_storage_delta(&chunk).saturating_add(overhead)
                    } else {
                        text_storage_delta(&chunk)
                    }
                } else {
                    0
                };
                if track_storage
                    && committed_cost
                        .saturating_add(pending_cost)
                        .saturating_add(delta)
                        > storage_budget
                {
                    result.storage_limited = true;
                    break;
                }
                processed_events += 1;
                processed_bytes = processed_bytes.saturating_add(chunk.len());
                pending_text.push_str(&chunk);
                pending_cost = pending_cost.saturating_add(delta);
                *activity = "Streaming reply…".to_string();
                result.changed = true;
            }
            Ok(agent::Event::Tool(text)) => {
                let delta = if track_storage {
                    entry_storage_cost(&text)
                } else {
                    0
                };
                if track_storage
                    && committed_cost
                        .saturating_add(pending_cost)
                        .saturating_add(delta)
                        > storage_budget
                {
                    result.storage_limited = true;
                    break;
                }
                processed_events += 1;
                processed_bytes = processed_bytes.saturating_add(text.len());
                if !pending_text.is_empty() {
                    push_text_segment(segments, &pending_text);
                    committed_cost = committed_cost.saturating_add(pending_cost);
                    pending_cost = 0;
                    pending_text.clear();
                }
                *activity = super::short_activity(&text);
                segments.push(LiveSegment::Tool(text));
                committed_cost = committed_cost.saturating_add(delta);
                result.changed = true;
            }
            Ok(agent::Event::Status(text)) => {
                processed_events += 1;
                processed_bytes = processed_bytes.saturating_add(text.len());
                if !pending_text.is_empty() {
                    push_text_segment(segments, &pending_text);
                    committed_cost = committed_cost.saturating_add(pending_cost);
                    pending_cost = 0;
                    pending_text.clear();
                }
                *activity = super::short_activity(&text);
                segments.push(LiveSegment::Status(text));
                result.changed = true;
            }
            Ok(agent::Event::Error(text)) => {
                let delta = if track_storage {
                    entry_storage_cost(&text)
                } else {
                    0
                };
                if track_storage
                    && committed_cost
                        .saturating_add(pending_cost)
                        .saturating_add(delta)
                        > storage_budget
                {
                    result.storage_limited = true;
                    break;
                }
                processed_events += 1;
                processed_bytes = processed_bytes.saturating_add(text.len());
                if !pending_text.is_empty() {
                    push_text_segment(segments, &pending_text);
                    committed_cost = committed_cost.saturating_add(pending_cost);
                    pending_cost = 0;
                    pending_text.clear();
                }
                *activity = "Error".to_string();
                segments.push(LiveSegment::Error(text));
                committed_cost = committed_cost.saturating_add(delta);
                result.changed = true;
            }
            Ok(agent::Event::Done) => {
                result.finished = true;
                break;
            }
            Err(TryRecvError::Empty) => break,
            Err(TryRecvError::Disconnected) => {
                result.finished = true;
                result.disconnected_without_done = true;
                break;
            }
        }
    }
    if !pending_text.is_empty() {
        push_text_segment(segments, &pending_text);
        committed_cost = committed_cost.saturating_add(pending_cost);
        pending_text.clear();
    }
    if let Some(cost) = storage_cost {
        *cost = committed_cost;
    }
    result
}

struct StorageDrain<'a> {
    stopped: &'a mut bool,
    cost: &'a mut usize,
    budget: usize,
}

/// Storage-aware drain wrapper shared by pump and cancel drains. Once a drain
/// has reported a storage limit, that state is terminal: later drains never
/// apply more queued text/tool/status/error events, so finalized output stays
/// the exact prefix saved before the oversized event.
fn drain_live_events_tracked(
    events: &Receiver<agent::Event>,
    segments: &mut Vec<LiveSegment>,
    activity: &mut String,
    max_events: usize,
    max_bytes: usize,
    storage: StorageDrain<'_>,
) -> LiveDrainResult {
    let StorageDrain {
        stopped,
        cost,
        budget,
    } = storage;
    if *stopped {
        return LiveDrainResult::default();
    }
    let drained = drain_live_events_inner(
        events,
        segments,
        activity,
        max_events,
        max_bytes,
        Some(cost),
        budget,
    );
    note_storage_limit_drain(stopped, activity, drained);
    drained
}

#[cfg(test)]
/// Drain every event already delivered to the queue without waiting for the
/// worker or applying any per-tick budget. Used by lower-level tests;
/// ActiveRun::cancel_and_drain_queued uses the storage-aware inner drain.
fn drain_all_live_events(
    events: &Receiver<agent::Event>,
    segments: &mut Vec<LiveSegment>,
    activity: &mut String,
) -> LiveDrainResult {
    drain_live_events(events, segments, activity, usize::MAX, usize::MAX)
}

fn transcript_entries_from_segments_with_storage_marker(
    user_entry: &TranscriptEntry,
    segments: &[LiveSegment],
    stopped: bool,
    storage_stopped: bool,
) -> Vec<TranscriptEntry> {
    let mut entries = Vec::with_capacity(segments.len() + 3);
    entries.push(user_entry.clone());
    for segment in segments {
        match segment {
            LiveSegment::Status(text) => {
                // Status lines are useful live progress but are not part of
                // the finished transcript unless nothing else was produced.
                let _ = text;
            }
            other => entries.push(other.to_entry()),
        }
    }
    let has_body = segments
        .iter()
        .any(|segment| !matches!(segment, LiveSegment::Status(_)));
    if stopped {
        entries.push(TranscriptEntry::tool(if has_body {
            "Stopped by user.".to_string()
        } else {
            "Stopped by user before a reply was produced.".to_string()
        }));
    }
    if storage_stopped {
        entries.push(TranscriptEntry::tool(STORAGE_LIMIT_STOP_MARKER.to_string()));
    }
    entries
}

#[cfg(test)]
fn transcript_entries_from_segments(
    user_entry: &TranscriptEntry,
    segments: &[LiveSegment],
    stopped: bool,
) -> Vec<TranscriptEntry> {
    transcript_entries_from_segments_with_storage_marker(user_entry, segments, stopped, false)
}

impl ActiveRun {
    pub fn elapsed_secs(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    /// Drain a bounded slice of the active agent stream for one UI tick.
    pub fn drain_events(&mut self, max_events: usize, max_bytes: usize) -> LiveDrainResult {
        drain_live_events_tracked(
            &self.run.events,
            &mut self.segments,
            &mut self.activity,
            max_events,
            max_bytes,
            StorageDrain {
                stopped: &mut self.storage_stopped,
                cost: &mut self.storage_cost_bytes,
                budget: self.storage_budget_bytes,
            },
        )
    }

    /// Cancel the active request and fold every event already delivered to
    /// its queue into the live tail. Non-blocking: it never waits for the
    /// worker to finish or for events emitted after cancellation. Stop and
    /// exit call this once before finalizing so queued partial output is kept
    /// without issuing a new request or changing cancellation semantics. The
    /// queued drain also respects the turn's storage budget and reports
    /// `storage_limited` without adding excess backlog if it is too large.
    pub fn cancel_and_drain_queued(&mut self) -> LiveDrainResult {
        self.cancelled = true;
        self.run.cancel();
        drain_live_events_tracked(
            &self.run.events,
            &mut self.segments,
            &mut self.activity,
            usize::MAX,
            usize::MAX,
            StorageDrain {
                stopped: &mut self.storage_stopped,
                cost: &mut self.storage_cost_bytes,
                budget: self.storage_budget_bytes,
            },
        )
    }

    /// Entries to persist for this turn. `stopped` adds a short marker when
    /// the user cancelled and nothing else explains the end of the reply.
    pub fn transcript_entries(&self, stopped: bool) -> Vec<TranscriptEntry> {
        transcript_entries_from_segments_with_storage_marker(
            &self.user_entry,
            &self.segments,
            stopped,
            self.storage_stopped,
        )
    }

    /// True once any visible assistant text has arrived in the live tail.
    pub fn has_partial_text(&self) -> bool {
        self.segments
            .iter()
            .any(|segment| matches!(segment, LiveSegment::Text(text) if !text.trim().is_empty()))
    }

    /// Live activity line: tool/status activity if reported, otherwise a
    /// truthful streaming or waiting message based on what is on screen.
    pub fn live_activity(&self) -> &str {
        let activity = self.activity.trim();
        if !activity.is_empty() {
            activity
        } else if self.has_partial_text() {
            "Streaming reply…"
        } else {
            "Waiting for the first response…"
        }
    }

    /// Text shown on the status strip while streaming.
    pub fn pending_label(&self) -> String {
        let secs = self.elapsed_secs();
        let activity = self.live_activity();
        if activity == "Waiting for the first response…" {
            format!("Working… {secs}s")
        } else {
            format!("{activity} · {secs}s")
        }
    }
}

/// Cached exact prompt preview for the Build dialog's current instructions.
///
/// Recomputed only when the optional instructions change, never on every
/// render frame; `SharedString` makes the per-frame clone an `Arc` bump.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildDialogPreview {
    /// Trimmed additional instructions the cached prompt was rendered for.
    pub extra: String,
    /// Final prompt exactly as sent (guidance + memory + task + extra).
    pub prompt: SharedString,
    /// Unicode scalar count of `prompt`.
    pub prompt_chars: usize,
    /// "Includes: ..." note shown beneath the preview.
    pub inclusion_note: SharedString,
}

/// Modal build authorization dialog. Nothing is sent until the user confirms.
pub struct BuildDialog {
    pub workspace: PathBuf,
    pub graph_title: String,
    pub source_canvas_id: Option<uuid::Uuid>,
    pub model_label: String,
    pub source_label: String,
    /// Exact model and endpoint the preview was compiled for.
    pub model: agent::Model,
    pub local: agent::LocalConfig,
    /// Exact workspace guidance/memory frozen when this preview was prepared.
    /// Instruction edits refresh against these frozen values and authorization
    /// rejects if the live workspace context no longer matches them.
    pub guidance: Option<String>,
    pub memory: String,
    /// Exact graph revision this preview and its attachments came from.
    pub source_graph: Graph,
    pub tools_note: String,
    pub summary: String,
    /// The compiled graph brief without any additional instructions.
    pub task: String,
    pub images: Vec<agent::Attachment>,
    pub image_infos: Vec<BuildImageInfo>,
    pub node_count: usize,
    pub instructions: Entity<InputState>,
    pub scroll: ScrollHandle,
    /// Cached final prompt preview and character count for `instructions`.
    pub preview: BuildDialogPreview,
}

pub struct MemoryDialog {
    pub workspace: PathBuf,
    pub workspace_name: String,
    pub input: Entity<InputState>,
    pub error: Option<String>,
    /// True when this dialog restored a preserved failed draft; closing it
    /// keeps the latest edits recoverable until a save succeeds or the user
    /// explicitly discards them.
    pub recovered_draft: bool,
}

pub enum ConfirmKind {
    DeleteChat {
        id: ConversationId,
        name: String,
        count: usize,
    },
    NewGraph {
        current_title: String,
    },
    OpenGraph {
        path: PathBuf,
        name: String,
        current_title: String,
        /// The already-loaded replacement graph, parsed off the UI thread.
        graph: Box<crate::graph::Graph>,
    },
    /// Explicit authorization for a chat message sent in workspace Build mode.
    BuildSend {
        workspace: PathBuf,
        workspace_name: String,
        conversation: ConversationId,
        prompt: String,
        model_label: String,
        source_label: String,
        tools_note: String,
    },
}

pub struct ConfirmDialog {
    pub kind: ConfirmKind,
}

/// Blocking message dialog (used for errors such as a failed close-time save).
pub struct MessageDialog {
    pub title: String,
    pub message: String,
}

pub enum Modal {
    Build(Box<BuildDialog>),
    Memory(Box<MemoryDialog>),
    Confirm(ConfirmDialog),
    Message(MessageDialog),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BannerKind {
    Info,
    Success,
    Error,
}

#[derive(Clone)]
pub struct Banner {
    pub kind: BannerKind,
    pub text: String,
    pub seq: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rescue_copy_requires_the_exact_current_graph_outside_the_autosave_slot() {
        let graph = Graph::new();
        let other = Graph::starter();
        let path = PathBuf::from("/tmp/rescue-copy.json");
        let mut doc = GraphDoc::fresh("Workspace graph", None);

        // A Save As of an older/different revision cannot waive protection.
        assert!(!doc.record_rescue_copy(path.clone(), other.clone(), &graph, false));
        assert!(doc.rescue.is_none());

        // Saving into the workspace/draft slot is not an external rescue copy.
        assert!(!doc.record_rescue_copy(path.clone(), graph.clone(), &graph, true));
        assert!(doc.rescue.is_none());

        // A successful Save As of the exact current revision does record it.
        assert!(doc.record_rescue_copy(path.clone(), graph.clone(), &graph, false));
        let rescue = doc.rescue.as_ref().expect("rescue copy recorded");
        assert_eq!(rescue.path, path);
        assert!(rescue.covers(&graph));
        assert!(!rescue.covers(&other));
    }

    #[test]
    fn recording_a_rescue_copy_does_not_mark_the_workspace_slot_as_saved() {
        let graph = Graph::new();
        let mut doc = GraphDoc::fresh("Workspace graph", None);
        doc.error = Some("permission denied".to_string());
        doc.change_seq = 7;
        doc.saved_seq = 3;

        assert!(doc.record_rescue_copy(
            PathBuf::from("/tmp/rescue-copy.json"),
            graph.clone(),
            &graph,
            false,
        ));
        assert!(doc.dirty);
        assert_eq!(doc.error.as_deref(), Some("permission denied"));
        assert_eq!(doc.change_seq, 7);
        assert_eq!(doc.saved_seq, 3);
        assert!(doc.last_saved.is_none());

        // The next graph edit clears the rescue copy and re-arms loss protection.
        doc.clear_rescue_copy();
        assert!(doc.rescue.is_none());
    }

    #[test]
    fn a_failed_or_cancelled_save_as_leaves_no_rescue_copy() {
        let doc = GraphDoc::fresh("Workspace graph", None);
        assert!(doc.rescue.is_none());
    }

    #[test]
    fn build_image_source_labels_drawings_without_a_fake_node() {
        let node = BuildImageSource::Node {
            index: 2,
            title: "Slug generation".to_string(),
        };
        assert_eq!(node.label(), "node 2 · Slug generation");
        assert!(!node.is_drawing());

        let one = BuildImageSource::CanvasDrawing { strokes: 1 };
        assert_eq!(one.label(), "Canvas drawing · 1 stroke");
        assert!(one.is_drawing());
        assert!(!one.label().contains("node"));

        let many = BuildImageSource::CanvasDrawing { strokes: 4 };
        assert_eq!(many.label(), "Canvas drawing · 4 strokes");
        assert!(many.is_drawing());
    }

    #[test]
    fn ask_action_entries_and_chats_are_never_labelled_as_graph_builds() {
        let ask = action_entry("Release notes · canvas “Canvas 1”", "# Workflow run", false);
        let parsed = split_action_entry(&ask.text).expect("ask action entry");
        assert!(!parsed.build);
        assert_eq!(parsed.summary, "Release notes · canvas “Canvas 1”");
        assert_eq!(parsed.task, "# Workflow run");
        assert!(ask.text.starts_with(ACTION_ASK_PREFIX));
        assert!(!ask.text.starts_with(GRAPH_BUILD_PREFIX));

        let ask_chat = action_chat_base("Release notes", false);
        assert_eq!(ask_chat, "Action · Release notes");
        assert!(!ask_chat.starts_with("Graph build"));
        assert!(is_action_chat_name(&ask_chat));
        assert!(!has_build_history(&ask_chat, std::slice::from_ref(&ask)));

        let build = action_entry("Release notes", "# Workflow run", true);
        let parsed = split_action_entry(&build.text).expect("build action entry");
        assert!(parsed.build);
        assert_eq!(parsed.task, "# Workflow run");
        let build_chat = action_chat_base("Release notes", true);
        assert_eq!(build_chat, "Action build · Release notes");
        assert!(is_action_chat_name(&build_chat));
        assert!(has_build_history(&build_chat, &[build]));
        assert!(has_build_history(
            "Graph build · Canvas 1",
            &[graph_build_entry("Canvas 1", "brief")]
        ));
        assert!(!split_action_entry("plain user message").is_some());

        let placeholders = action_placeholder_task(&["topic".to_string(), "audience".to_string()]);
        assert!(placeholders.contains("{{topic}}"), "{placeholders}");
        assert!(placeholders.contains("{{audience}}"), "{placeholders}");
        assert!(placeholders.contains("not saved"), "{placeholders}");
        let safe_entry = action_entry(
            "Release notes · 1 node · canvas “Canvas 1”",
            &placeholders,
            false,
        );
        assert!(!safe_entry.text.contains("PRIVATE_INPUT_SENTINEL"));
    }
    fn sample_conversation(
        id: ConversationId,
        name: &str,
        entries: usize,
        created_at_ms: u64,
        updated_at_ms: u64,
    ) -> Conversation {
        Conversation {
            id,
            name: name.to_string(),
            created_at_ms,
            updated_at_ms,
            entries: (0..entries)
                .map(|i| TranscriptEntry::user(format!("entry {i}")))
                .collect(),
        }
    }

    fn sample_workspace(conversation: &Conversation, path: &str) -> WorkspaceState {
        WorkspaceState {
            path: PathBuf::from(path),
            name: "ws".to_string(),
            memory: String::new(),
            convs: vec![ConversationSummary::from(conversation)],
            active_conv: Some(conversation.id),
            conversation: Some(conversation.clone()),
            pending_entries: Vec::new(),
            pending_conv: None,
        }
    }

    #[test]
    fn incremental_summary_upsert_remove_and_selection_avoid_full_reparse() {
        let a = ConversationId::new();
        let b = ConversationId::new();
        let c = ConversationId::new();
        let mut convs = Vec::new();
        let conv_a = sample_conversation(a, "A", 1, 1, 10);
        let mut conv_b = sample_conversation(b, "B", 2, 2, 20);
        upsert_conversation_summary(&mut convs, &conv_a);
        upsert_conversation_summary(&mut convs, &conv_b);
        assert_eq!(
            convs.iter().map(|chat| chat.id).collect::<Vec<_>>(),
            vec![b, a]
        );

        // A newer append updates the existing row and moves it to the top
        // without touching unrelated summaries.
        let mut conv_a_updated = conv_a.clone();
        conv_a_updated
            .entries
            .push(TranscriptEntry::assistant("reply"));
        conv_a_updated.updated_at_ms = 30;
        upsert_conversation_summary(&mut convs, &conv_a_updated);
        assert_eq!(convs.len(), 2);
        assert_eq!(
            convs.iter().map(|chat| chat.id).collect::<Vec<_>>(),
            vec![a, b]
        );
        assert_eq!(convs[0].entry_count, 2);
        assert_eq!(convs[1].entry_count, 2);

        // Older/newer ordering and creation tie-break match
        // Store::list_conversations: b(35), c(30, created 3), a(30, created 1).
        conv_b.updated_at_ms = 35;
        conv_b.created_at_ms = 2;
        upsert_conversation_summary(&mut convs, &conv_b);
        let conv_c = sample_conversation(c, "C", 1, 3, 30);
        upsert_conversation_summary(&mut convs, &conv_c);
        assert_eq!(
            convs.iter().map(|chat| chat.id).collect::<Vec<_>>(),
            vec![b, c, a]
        );
        assert_eq!(convs.len(), 3);

        let removed = remove_conversation_summary(&mut convs, b).expect("removed summary");
        assert_eq!(removed.name, "B");
        assert_eq!(convs.len(), 2);
        assert!(remove_conversation_summary(&mut convs, b).is_none());

        assert_eq!(next_active_after_removal(&convs, Some(a)), Some(a));
        assert_eq!(next_active_after_removal(&convs, Some(b)), Some(c));
        assert_eq!(next_active_after_removal(&convs, None), Some(c));
        assert_eq!(next_active_after_removal(&[], Some(a)), None);
    }

    #[test]
    fn committed_warning_clears_pending_once_and_failure_preserves_tail() {
        let id = ConversationId::new();
        let original = sample_conversation(id, "Chat", 1, 1, 10);
        let mut ws = sample_workspace(&original, "/tmp/ws");
        let pending = vec![TranscriptEntry::user("new question")];
        ws.remember_pending_tail(id, pending.clone());

        // A failed write leaves the retryable tail and old snapshot untouched.
        let failed = apply_append_result(&mut ws, id, Err("disk full".to_string()));
        assert_eq!(failed, Err("disk full".to_string()));
        assert_eq!(ws.pending_entries, pending);
        assert_eq!(ws.pending_conv, Some(id));
        assert_eq!(ws.conversation.as_ref().unwrap().entries.len(), 1);
        assert_eq!(ws.convs[0].entry_count, 1);

        // A committed write with a directory-sync warning is still committed:
        // clear the tail, replace the active transcript, update the summary,
        // and return the warning for the caller to surface.
        let mut updated = original.clone();
        updated.entries.extend(pending);
        updated.updated_at_ms = 50;
        let result = apply_append_result(
            &mut ws,
            id,
            Ok((updated.clone(), Some("sync failed".to_string()))),
        );
        assert_eq!(result, Ok(Some("sync failed".to_string())));
        assert!(ws.pending_entries.is_empty());
        assert_eq!(ws.pending_conv, None);
        assert_eq!(ws.conversation.as_ref().unwrap().entries.len(), 2);
        assert_eq!(ws.convs[0].entry_count, 2);
        assert_eq!(ws.convs[0].updated_at_ms, 50);
    }

    #[test]
    fn mismatched_or_non_active_append_never_overwrites_stale_ui() {
        let active = ConversationId::new();
        let other = ConversationId::new();
        let active_conv = sample_conversation(active, "Active", 2, 1, 20);
        let mut ws = sample_workspace(&active_conv, "/tmp/ws");
        let other_conv = sample_conversation(other, "Other", 1, 1, 10);
        upsert_conversation_summary(&mut ws.convs, &other_conv);
        ws.remember_pending_tail(other, vec![TranscriptEntry::user("tail")]);

        // Storage returning a different conversation id is rejected as stale
        // identity and cannot clear the pending tail or replace the UI.
        let wrong = sample_conversation(active, "Wrong", 9, 1, 99);
        let rejected = apply_append_result(&mut ws, other, Ok((wrong, None)));
        assert!(rejected.is_err());
        assert_eq!(ws.pending_conv, Some(other));
        assert_eq!(ws.pending_entries.len(), 1);
        assert_eq!(ws.conversation.as_ref().unwrap().id, active);
        assert_eq!(ws.conversation.as_ref().unwrap().entries.len(), 2);

        // A valid commit for a non-active chat updates only its summary and
        // pending tail; the active transcript stays selected.
        let mut other_updated = other_conv.clone();
        other_updated
            .entries
            .push(TranscriptEntry::assistant("saved"));
        other_updated.updated_at_ms = 30;
        let result = apply_append_result(&mut ws, other, Ok((other_updated, None)));
        assert_eq!(result, Ok(None));
        assert!(ws.pending_entries.is_empty());
        assert_eq!(ws.conversation.as_ref().unwrap().id, active);
        assert_eq!(ws.conversation.as_ref().unwrap().entries.len(), 2);
        let row = ws.convs.iter().find(|chat| chat.id == other).unwrap();
        assert_eq!(row.entry_count, 2);
    }

    #[test]
    fn chat_navigation_identity_rejects_stale_seq_or_workspace() {
        let ws_a = PathBuf::from("/tmp/ws-a");
        let ws_b = PathBuf::from("/tmp/ws-b");
        let id = ConversationId::new();
        let pending = ChatNavPending {
            seq: 4,
            workspace: ws_a.clone(),
            kind: ChatNavKind::Delete(id),
            outcome: Arc::new((Mutex::new(None), Condvar::new())),
        };
        assert!(pending.is_current(4, &ws_a));
        assert!(!pending.is_current(3, &ws_a));
        assert!(!pending.is_current(4, &ws_b));
        assert_ne!(pending.kind, ChatNavKind::New);
    }

    #[test]
    fn failed_memory_drafts_are_workspace_scoped_and_never_clobber_newer_saves() {
        let mut drafts = FailedMemoryDrafts::default();
        let ws_a = Path::new("/tmp/ws-a");
        let ws_b = Path::new("/tmp/ws-b");
        drafts.record(ws_a, "draft A".to_string(), "disk full".to_string());
        assert_eq!(drafts.len(), 1);
        assert_eq!(drafts.get(ws_a).expect("A draft").text, "draft A");
        assert!(
            drafts.get(ws_b).is_none(),
            "no leakage to another workspace"
        );

        // Ordinary edits for a workspace with no preserved failure are not
        // silently retained as recovery drafts.
        drafts.update_text(ws_b, "ordinary B typing".to_string());
        assert!(drafts.get(ws_b).is_none());

        // Close/reopen of a recovered dialog keeps its latest edited text.
        drafts.update_text(ws_a, "newer draft A".to_string());
        assert_eq!(drafts.get(ws_a).expect("A draft").text, "newer draft A");

        // A newer failed save replaces the older draft; a successful save or
        // explicit discard clears only its own workspace.
        drafts.record(ws_a, "newest A".to_string(), "still failing".to_string());
        assert_eq!(drafts.get(ws_a).expect("A draft").text, "newest A");
        drafts.record(ws_b, "draft B".to_string(), "B failed".to_string());
        drafts.clear(ws_a);
        assert!(drafts.get(ws_a).is_none());
        assert_eq!(drafts.get(ws_b).expect("B draft").text, "draft B");
        drafts.clear(ws_b);
        assert!(drafts.is_empty());
    }

    #[test]
    fn chat_nav_outcome_is_applied_exactly_once_across_waits_and_retries() {
        let cell: ChatNavOutcomeCell = Arc::new((Mutex::new(None), Condvar::new()));
        let slot = cell.clone();
        let id = ConversationId::new();
        let conversation = sample_conversation(id, "Chat 1", 0, 1, 1);
        let handle = std::thread::spawn(move || {
            publish_chat_nav_outcome(
                &slot,
                ChatNavOutcome::Delete {
                    removed_name: "Old".to_string(),
                    result: Ok(DeleteChatRecovery {
                        warning: None,
                        created: Some(conversation),
                        opened: None,
                        skipped_errors: Vec::new(),
                        create_warning: None,
                        recovery_error: None,
                    }),
                },
            );
        });
        handle.join().expect("producer thread");

        let outcome = wait_chat_nav_outcome(&cell).expect("published outcome");
        match outcome {
            ChatNavOutcome::Delete {
                removed_name,
                result,
            } => {
                assert_eq!(removed_name, "Old");
                let recovery = result.expect("recovery");
                assert_eq!(recovery.created.map(|chat| chat.id), Some(id));
            }
            _ => panic!("expected delete outcome"),
        }
        // A retry/foreground completion after the close boundary cannot apply
        // or discard the outcome a second time.
        assert!(take_chat_nav_outcome(&cell).is_none());
        assert!(take_chat_nav_outcome(&cell).is_none());
    }

    #[test]
    fn delete_recovery_never_leaves_active_chat_pointing_at_deleted_id() {
        let deleted = ConversationId::new();
        let deleted_conv = sample_conversation(deleted, "Deleted", 1, 1, 1);
        let mut ws = sample_workspace(&deleted_conv, "/tmp/ws");
        ws.remember_pending_tail(deleted, vec![TranscriptEntry::user("tail")]);
        let replacement = sample_conversation(ConversationId::new(), "Chat 1", 0, 2, 2);
        let recovery = DeleteChatRecovery {
            warning: None,
            created: Some(replacement.clone()),
            opened: None,
            skipped_errors: Vec::new(),
            create_warning: None,
            recovery_error: None,
        };
        let changed = ws.apply_delete_chat_recovery(deleted, &recovery);
        assert!(changed);
        assert_eq!(ws.active_conv, Some(replacement.id));
        assert_eq!(
            ws.conversation.as_ref().map(|chat| chat.id),
            Some(replacement.id)
        );
        assert!(ws.convs.iter().all(|chat| chat.id != deleted));
        assert!(ws.pending_entries.is_empty());
        assert_eq!(ws.pending_conv, None);

        // If deletion commits but no replacement exists, clear stale selection
        // rather than keeping a pointer to the deleted chat file.
        let deleted = ConversationId::new();
        let deleted_conv = sample_conversation(deleted, "Deleted", 1, 1, 1);
        let mut ws = sample_workspace(&deleted_conv, "/tmp/ws");
        let recovery = DeleteChatRecovery {
            warning: None,
            created: None,
            opened: None,
            skipped_errors: Vec::new(),
            create_warning: None,
            recovery_error: Some("replacement failed".to_string()),
        };
        assert!(ws.apply_delete_chat_recovery(deleted, &recovery));
        assert_eq!(ws.active_conv, None);
        assert!(ws.conversation.is_none());
        assert!(ws.convs.is_empty());
    }

    #[test]
    fn stop_and_quit_drains_always_keep_the_storage_limit_marker() {
        let mut storage_stopped = false;
        let mut activity = String::new();
        assert!(!note_storage_limit_drain(
            &mut storage_stopped,
            &mut activity,
            LiveDrainResult::default()
        ));
        assert!(!storage_stopped);
        assert!(note_storage_limit_drain(
            &mut storage_stopped,
            &mut activity,
            LiveDrainResult {
                changed: true,
                storage_limited: true,
                ..LiveDrainResult::default()
            }
        ));
        assert!(storage_stopped);
        assert_eq!(activity, "Storage limit reached");

        // A later drain without the flag (for example the second quit drain)
        // must not clear the limit marker already recorded.
        assert!(!note_storage_limit_drain(
            &mut storage_stopped,
            &mut activity,
            LiveDrainResult::default()
        ));
        assert!(storage_stopped);
        let entries = transcript_entries_from_segments_with_storage_marker(
            &TranscriptEntry::user("question"),
            &[],
            true,
            storage_stopped,
        );
        assert_eq!(
            entries.last().expect("marker").text,
            STORAGE_LIMIT_STOP_MARKER
        );
    }

    #[test]
    fn transition_guards_block_prompt_start_and_reject_run_dropping_application() {
        assert_eq!(
            transition_prompt_block(true, true),
            Some(TransitionPromptBlock::WorkspaceOrGraph)
        );
        assert_eq!(
            transition_prompt_block(false, true),
            Some(TransitionPromptBlock::CanvasOp)
        );
        assert_eq!(transition_prompt_block(false, false), None);
        assert!(transition_blocked_by_active_run(true));
        assert!(!transition_blocked_by_active_run(false));
    }

    #[test]
    fn live_event_drain_coalesces_text_and_preserves_tool_text_order() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(agent::Event::Text("Hel".to_string())).unwrap();
        tx.send(agent::Event::Text("lo".to_string())).unwrap();
        tx.send(agent::Event::Tool("read: a.rs".to_string()))
            .unwrap();
        tx.send(agent::Event::Text(" world".to_string())).unwrap();
        tx.send(agent::Event::Status("Waiting".to_string()))
            .unwrap();
        tx.send(agent::Event::Error("failed".to_string())).unwrap();
        tx.send(agent::Event::Done).unwrap();
        let mut segments = Vec::new();
        let mut activity = String::new();
        let drained = drain_live_events(&rx, &mut segments, &mut activity, 100, 4096);
        assert!(drained.changed);
        assert!(drained.finished);
        assert!(!drained.disconnected_without_done);
        assert_eq!(activity, "Error");
        assert_eq!(
            segments,
            vec![
                LiveSegment::Text("Hello".to_string()),
                LiveSegment::Tool("read: a.rs".to_string()),
                LiveSegment::Text(" world".to_string()),
                LiveSegment::Status("Waiting".to_string()),
                LiveSegment::Error("failed".to_string()),
            ]
        );
    }

    #[test]
    fn live_event_drain_is_bounded_and_reschedules_remaining_events() {
        let (tx, rx) = std::sync::mpsc::channel();
        for _ in 0..10 {
            tx.send(agent::Event::Text("abcd".to_string())).unwrap();
        }
        tx.send(agent::Event::Done).unwrap();
        let mut segments = Vec::new();
        let mut activity = String::new();

        let first = drain_live_events(&rx, &mut segments, &mut activity, 4, 4096);
        assert!(first.changed);
        assert!(!first.finished, "bounded tick must leave remainder queued");
        // Four 4-byte deltas are coalesced into one live text segment.
        assert_eq!(
            segments,
            vec![LiveSegment::Text("abcdabcdabcdabcd".to_string())]
        );

        let mut ticks = 0;
        let mut drained = first;
        while !drained.finished && ticks < 10 {
            drained = drain_live_events(&rx, &mut segments, &mut activity, 4, 4096);
            ticks += 1;
        }
        assert!(drained.finished, "remaining queued events were not drained");
        assert_eq!(segments, vec![LiveSegment::Text("abcd".repeat(10))]);
        // Partial live text is still available before completion (the same
        // segment is what Stop folds into the transcript).
        assert!(
            matches!(segments.first(), Some(LiveSegment::Text(text)) if text == &"abcd".repeat(10))
        );
    }

    #[test]
    fn live_event_drain_byte_budget_stops_after_one_oversized_event() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(agent::Event::Text("0123456789".to_string()))
            .unwrap();
        tx.send(agent::Event::Text("tail".to_string())).unwrap();
        tx.send(agent::Event::Done).unwrap();
        let mut segments = Vec::new();
        let mut activity = String::new();
        // A single event larger than the byte budget is still applied whole,
        // then the tick stops so the next event waits for the next pump.
        let first = drain_live_events(&rx, &mut segments, &mut activity, 100, 4);
        assert!(first.changed);
        assert!(!first.finished);
        assert_eq!(segments, vec![LiveSegment::Text("0123456789".to_string())]);
        let second = drain_live_events(&rx, &mut segments, &mut activity, 100, 4);
        assert!(!second.finished);
        assert_eq!(
            segments,
            vec![LiveSegment::Text("0123456789tail".to_string())]
        );
        let third = drain_live_events(&rx, &mut segments, &mut activity, 100, 4);
        assert!(third.finished);
        assert!(!third.changed);
    }

    #[test]
    fn stop_before_first_tick_keeps_queued_text_order_status_and_one_marker() {
        let (tx, rx) = std::sync::mpsc::channel();
        // These events are already in the queue, but no pump tick has run.
        tx.send(agent::Event::Text("Hel".to_string())).unwrap();
        tx.send(agent::Event::Text("lo".to_string())).unwrap();
        tx.send(agent::Event::Tool("read: a.rs".to_string()))
            .unwrap();
        tx.send(agent::Event::Text(" world".to_string())).unwrap();
        tx.send(agent::Event::Status("Waiting".to_string()))
            .unwrap();
        tx.send(agent::Event::Error("failed".to_string())).unwrap();
        let mut segments = Vec::new();
        let mut activity = String::new();
        // Keep the sender alive: Stop must not wait for the worker or Done.
        let drained = drain_all_live_events(&rx, &mut segments, &mut activity);
        assert!(drained.changed);
        assert!(!drained.finished);
        assert!(!drained.disconnected_without_done);
        assert_eq!(activity, "Error");
        assert_eq!(
            segments,
            vec![
                LiveSegment::Text("Hello".to_string()),
                LiveSegment::Tool("read: a.rs".to_string()),
                LiveSegment::Text(" world".to_string()),
                LiveSegment::Status("Waiting".to_string()),
                LiveSegment::Error("failed".to_string()),
            ]
        );

        let user = TranscriptEntry::user("question");
        let entries = transcript_entries_from_segments(&user, &segments, true);
        assert_eq!(entries[0], user);
        assert_eq!(entries[1], TranscriptEntry::assistant("Hello"));
        assert_eq!(entries[2], TranscriptEntry::tool("read: a.rs"));
        assert_eq!(entries[3], TranscriptEntry::assistant(" world"));
        assert_eq!(entries[4], TranscriptEntry::error("failed"));
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.text == "Stopped by user.")
                .count(),
            1,
            "stop must add exactly one stopped marker: {entries:?}"
        );
        drop(tx);
    }

    #[test]
    fn stop_with_many_queued_events_drains_every_pump_batch_in_order() {
        use super::super::{RUN_PUMP_MAX_BYTES, RUN_PUMP_MAX_EVENTS};

        let (tx, rx) = std::sync::mpsc::channel();
        let chunk = "x".repeat(512);
        let count = RUN_PUMP_MAX_EVENTS * 2 + 7;
        let mut expected_text = String::new();
        tx.send(agent::Event::Status("started".to_string()))
            .unwrap();
        for index in 0..count {
            let text = format!("{index:04}{}", &chunk[4..]);
            expected_text.push_str(&text);
            tx.send(agent::Event::Text(text)).unwrap();
            if index == count / 2 {
                tx.send(agent::Event::Tool(format!("tool {index}")))
                    .unwrap();
                tx.send(agent::Event::Status(format!("status {index}")))
                    .unwrap();
            }
        }
        tx.send(agent::Event::Done).unwrap();

        let mut segments = Vec::new();
        let mut activity = String::new();
        // A single Stop before the first tick must fold the entire backlog,
        // which is larger than both pump budgets.
        let drained = drain_all_live_events(&rx, &mut segments, &mut activity);
        assert!(drained.changed);
        assert!(drained.finished);
        assert!(!drained.disconnected_without_done);
        assert!(
            expected_text.len() > RUN_PUMP_MAX_BYTES && count > RUN_PUMP_MAX_EVENTS,
            "test must exceed both bounded pump budgets"
        );
        let streamed_text: String = segments
            .iter()
            .filter_map(|segment| match segment {
                LiveSegment::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(streamed_text, expected_text);
        let statuses: Vec<&str> = segments
            .iter()
            .filter_map(|segment| match segment {
                LiveSegment::Status(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let mid_status = format!("status {}", count / 2);
        assert_eq!(statuses, vec!["started", mid_status.as_str()]);
        let mid_tool = format!("tool {}", count / 2);
        assert!(
            segments
                .iter()
                .any(|segment| matches!(segment, LiveSegment::Tool(text) if text == &mid_tool)),
            "interleaved tool/status order must be preserved: {:?}",
            segments
        );
        assert!(
            !segments
                .iter()
                .any(|segment| matches!(segment, LiveSegment::Text(text) if text.contains("Done"))),
            "Done is a terminator and must not become a duplicate marker segment"
        );

        let entries =
            transcript_entries_from_segments(&TranscriptEntry::user("question"), &segments, true);
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.text == "Stopped by user.")
                .count(),
            1,
            "terminal drain must finalize with one stopped marker"
        );
    }

    #[test]
    fn terminal_drain_consumes_done_once_without_duplicate_markers() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(agent::Event::Text("partial".to_string())).unwrap();
        tx.send(agent::Event::Done).unwrap();
        // A second Done is not part of the agent contract; even if present,
        // the drain stops at the first terminator and never turns Done into a
        // duplicate segment or marker.
        tx.send(agent::Event::Done).unwrap();
        let mut segments = Vec::new();
        let mut activity = String::new();
        let first = drain_all_live_events(&rx, &mut segments, &mut activity);
        assert!(first.finished);
        assert_eq!(segments, vec![LiveSegment::Text("partial".to_string())]);
        assert_eq!(
            segments
                .iter()
                .filter(|segment| matches!(segment, LiveSegment::Status(text) if text == "Done"))
                .count(),
            0
        );
        let entries =
            transcript_entries_from_segments(&TranscriptEntry::user("question"), &segments, true);
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.text.starts_with("Stopped by user"))
                .count(),
            1
        );
        let second = drain_all_live_events(&rx, &mut segments, &mut activity);
        assert!(!second.changed);
        assert!(second.finished);
        assert_eq!(segments, vec![LiveSegment::Text("partial".to_string())]);
    }

    #[test]
    fn storage_budgets_account_for_control_escaping_and_keep_draft_fit() {
        let limits = ConversationLimits {
            max_bytes: 32 * 1024,
            max_entries: 100,
        };
        assert!(prompt_fits_turn_storage(&"a".repeat(5_000), limits));
        // Raw text is smaller than the budget, but U+0001 expands 6x in JSON.
        assert!(!prompt_fits_turn_storage(&"\u{0001}".repeat(5_000), limits));
        let huge = TranscriptEntry::user("\u{0001}".repeat(5_000));
        assert!(turn_storage_budget(&huge, limits).is_none());
        assert!(!entry_fits_turn_storage(&huge, limits));
        let normal = TranscriptEntry::user("hello");
        let (budget, initial) = turn_storage_budget(&normal, limits).unwrap();
        assert!(budget > initial);
        assert!(budget >= transcript_entry_storage_upper_bound(&normal));

        // Exact boundary under small configurable limits: one byte over the
        // fresh-conversation headroom is refused, exact fit is accepted.
        let small = ConversationLimits {
            max_bytes: 8 * 1024,
            max_entries: 100,
        };
        let exact_budget = small.fresh_entries_budget() - STORAGE_TURN_HEADROOM_BYTES;
        let exact_text_len = exact_budget - crate::store::TRANSCRIPT_ENTRY_JSON_OVERHEAD_RESERVE;
        let fit = TranscriptEntry::user("a".repeat(exact_text_len));
        let over = TranscriptEntry::user("a".repeat(exact_text_len + 1));
        assert!(entry_fits_turn_storage(&fit, small));
        assert!(preflight_turn_entry(&fit, small, "action run").is_ok());
        assert!(!entry_fits_turn_storage(&over, small));
        let refusal = preflight_turn_entry(&over, small, "action run")
            .expect_err("one byte over must be refused");
        assert!(refusal.contains("8192"), "{refusal}");
        assert!(refusal.contains("no chat was created"), "{refusal}");
    }

    #[test]
    fn dedicated_chat_preflight_refuses_without_creating_an_empty_chat() {
        let data = tempfile::tempdir().expect("temp data dir");
        let workspace = tempfile::tempdir().expect("temp workspace dir");
        let limits = ConversationLimits {
            max_bytes: 8 * 1024,
            max_entries: 100,
        };
        let store = Store::open_at_with_limits(data.path(), limits).expect("open store");
        assert_eq!(store.conversation_limits(), limits);

        let exact_budget = limits.fresh_entries_budget() - STORAGE_TURN_HEADROOM_BYTES;
        let exact_text_len = exact_budget - crate::store::TRANSCRIPT_ENTRY_JSON_OVERHEAD_RESERVE;
        let over = TranscriptEntry::user("a".repeat(exact_text_len + 1));
        let err = create_dedicated_chat_if_entry_fits(
            &store,
            workspace.path(),
            "Action build · Too large",
            &over,
            "action run",
        )
        .expect_err("oversized dedicated turn must be refused before chat creation");
        assert!(err.contains("8192"), "{err}");
        assert!(
            store
                .list_conversations(workspace.path())
                .expect("list conversations")
                .is_empty(),
            "a refused preflight must not create an empty dedicated chat"
        );

        // Exact boundary is accepted and creates exactly one chat, ready for
        // the single turn that was preflighted.
        let fit = TranscriptEntry::user("a".repeat(exact_text_len));
        let (conversation, warning) = create_dedicated_chat_if_entry_fits(
            &store,
            workspace.path(),
            "Action build · Boundary",
            &fit,
            "action run",
        )
        .expect("exact boundary fits");
        assert!(warning.is_none());
        let chats = store
            .list_conversations(workspace.path())
            .expect("list conversations");
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].id, conversation.id);
        assert_eq!(chats[0].entry_count, 0);
    }

    #[test]
    fn continuation_names_preserve_dedicated_ask_build_prefixes_and_uniqueness() {
        let mk = |name: &str| {
            let id = ConversationId::new();
            let conversation = sample_conversation(id, name, 0, 1, 1);
            ConversationSummary::from(&conversation)
        };
        let existing = vec![
            mk("Chat 1"),
            mk("Chat 1 (continued)"),
            mk("Action build · Release notes"),
            mk("Action build · Release notes (continued)"),
            mk("Action · Triage"),
            mk("Graph build · Canvas 1"),
        ];
        assert_eq!(
            continuation_chat_name("Action build · Release notes", &existing),
            "Action build · Release notes (continued 2)"
        );
        assert_eq!(
            continuation_chat_name("Action build · Release notes (continued 2)", &existing),
            "Action build · Release notes (continued 2)"
        );
        let ask = continuation_chat_name("Action · Triage", &existing);
        assert_eq!(ask, "Action · Triage (continued)");
        assert!(is_action_chat_name(&ask));
        let graph = continuation_chat_name("Graph build · Canvas 1", &existing);
        assert!(graph.starts_with("Graph build"));
        let chat = continuation_chat_name("Chat 1", &existing);
        assert_eq!(chat, "Chat 1 (continued 2)");
        assert!(chat.chars().count() <= 60);
    }

    #[test]
    fn continuation_outcome_switches_active_chat_and_preserves_order_and_tail_rules() {
        let old = ConversationId::new();
        let original = sample_conversation(old, "Action build · Build notes", 0, 1, 1);
        let mut ws = sample_workspace(&original, "/tmp/ws");
        ws.remember_pending_tail(old, vec![TranscriptEntry::user("pending")]);
        let new_id = ConversationId::new();
        let mut continuation =
            sample_conversation(new_id, "Action build · Build notes (continued)", 0, 2, 2);
        continuation.entries = vec![
            TranscriptEntry::user("question"),
            TranscriptEntry::assistant("reply"),
        ];
        let outcome = AppendTurnOutcome {
            conversation: continuation.clone(),
            warning: None,
            continued_from: Some(ContinuationInfo {
                previous_id: old,
                previous_name: original.name.clone(),
                reason: ContinuationReason::PreviousChatFull,
            }),
        };
        let notice = apply_append_turn_outcome(&mut ws, old, Ok(outcome)).unwrap();
        assert!(notice.warning.is_none());
        assert_eq!(
            notice.continuation.as_ref().map(|(_, name)| name.as_str()),
            Some("Action build · Build notes (continued)")
        );
        assert_eq!(ws.active_conv, Some(new_id));
        assert_eq!(ws.conversation.as_ref(), Some(&continuation));
        assert!(ws.pending_entries.is_empty());
        assert_eq!(ws.pending_conv, None);
        assert_eq!(ws.convs.len(), 2);
        assert!(
            ws.convs
                .iter()
                .any(|chat| chat.id == old && chat.entry_count == 0)
        );
        assert!(
            ws.convs
                .iter()
                .any(|chat| chat.id == new_id && chat.entry_count == 2)
        );
        assert!(has_build_history(
            &ws.convs[0].name,
            &ws.conversation.as_ref().unwrap().entries
        ));

        // Continuation of a non-active chat inserts its summary but never
        // overwrites the chat the user is currently viewing.
        let active = ConversationId::new();
        let current = sample_conversation(active, "Current", 0, 1, 1);
        let mut ws = sample_workspace(&current, "/tmp/ws");
        let other = ConversationId::new();
        let other_conv = sample_conversation(other, "Other", 0, 1, 1);
        let outcome = AppendTurnOutcome {
            conversation: continuation.clone(),
            warning: Some("sync failed".to_string()),
            continued_from: Some(ContinuationInfo {
                previous_id: other,
                previous_name: other_conv.name,
                reason: ContinuationReason::PreviousChatFull,
            }),
        };
        let notice = apply_append_turn_outcome(&mut ws, other, Ok(outcome)).unwrap();
        assert_eq!(notice.warning.as_deref(), Some("sync failed"));
        assert_eq!(ws.active_conv, Some(active));
        assert_eq!(ws.conversation.as_ref().unwrap().id, active);
        assert!(ws.convs.iter().any(|chat| chat.id == new_id));
    }

    #[test]
    fn retryable_failure_keeps_tail_and_recovered_permanent_tail_unblocks_new_chat() {
        let id = ConversationId::new();
        let original = sample_conversation(id, "Chat", 0, 1, 1);
        let mut ws = sample_workspace(&original, "/tmp/ws");
        let pending = vec![TranscriptEntry::user("keep me")];
        ws.remember_pending_tail(id, pending.clone());
        let failed = apply_append_turn_outcome(&mut ws, id, Err("disk full".to_string()));
        assert_eq!(failed, Err("disk full".to_string()));
        assert_eq!(ws.pending_entries, pending);
        assert_eq!(ws.pending_conv, Some(id));

        // A successful retry clears the tail exactly once.
        let mut updated = original.clone();
        updated.entries.extend(pending.clone());
        updated.updated_at_ms = 10;
        let ok = AppendTurnOutcome {
            conversation: updated,
            warning: None,
            continued_from: None,
        };
        apply_append_turn_outcome(&mut ws, id, Ok(ok)).unwrap();
        assert!(ws.pending_entries.is_empty());
        assert_eq!(ws.pending_conv, None);
        assert_eq!(ws.conversation.as_ref().unwrap().entries.len(), 1);

        // A permanent storage-limit tail that was exported to a recovery copy
        // can be cleared without blocking new-chat navigation.
        let permanent = vec![TranscriptEntry::user("recovered text")];
        ws.remember_pending_tail(id, permanent);
        assert!(ws.clear_pending_after_recovery(id));
        assert!(!ws.clear_pending_after_recovery(id));
        assert!(ws.pending_entries.is_empty());
        let next = sample_conversation(ConversationId::new(), "Chat 2", 0, 2, 2);
        ws.activate_conversation(next.clone());
        assert_eq!(ws.active_conv, Some(next.id));
        assert_eq!(ws.conversation.as_ref().map(|c| c.id), Some(next.id));
        assert!(ws.convs.iter().any(|chat| chat.id == next.id));
    }

    #[test]
    fn storage_limited_drain_is_terminal_across_repeated_cancel_drains() {
        let limits = ConversationLimits {
            max_bytes: 16 * 1024,
            max_entries: 100,
        };
        let user = TranscriptEntry::user("ask");
        let (budget, mut cost) = turn_storage_budget(&user, limits).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(agent::Event::Text("kept".to_string())).unwrap();
        tx.send(agent::Event::Tool("\u{0001}".repeat(4000)))
            .unwrap();
        tx.send(agent::Event::Text("after-gap".to_string()))
            .unwrap();
        tx.send(agent::Event::Tool("read: later".to_string()))
            .unwrap();
        tx.send(agent::Event::Done).unwrap();
        let mut segments = Vec::new();
        let mut activity = String::new();
        let mut storage_stopped = false;

        let first = drain_live_events_tracked(
            &rx,
            &mut segments,
            &mut activity,
            usize::MAX,
            usize::MAX,
            StorageDrain {
                stopped: &mut storage_stopped,
                cost: &mut cost,
                budget,
            },
        );
        assert!(first.changed);
        assert!(first.storage_limited);
        assert!(storage_stopped);
        assert_eq!(activity, "Storage limit reached");
        let cost_after_limit = cost;

        // A repeated drain (as in finalize_for_exit) must be terminal: the
        // oversized event is already consumed, and later smaller events must
        // never be applied after the gap.
        let second = drain_live_events_tracked(
            &rx,
            &mut segments,
            &mut activity,
            usize::MAX,
            usize::MAX,
            StorageDrain {
                stopped: &mut storage_stopped,
                cost: &mut cost,
                budget,
            },
        );
        assert!(!second.changed);
        assert!(!second.storage_limited);
        assert_eq!(cost, cost_after_limit);
        assert_eq!(activity, "Storage limit reached");
        assert_eq!(segments, vec![LiveSegment::Text("kept".to_string())]);

        let entries = transcript_entries_from_segments_with_storage_marker(
            &user,
            &segments,
            true,
            storage_stopped,
        );
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.text.as_str())
                .collect::<Vec<_>>(),
            vec![
                user.text.as_str(),
                "kept",
                "Stopped by user.",
                STORAGE_LIMIT_STOP_MARKER,
            ]
        );
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.text == "Stopped by user.")
                .count(),
            1
        );
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.text == STORAGE_LIMIT_STOP_MARKER)
                .count(),
            1
        );
        assert!(
            !entries
                .iter()
                .any(|entry| entry.text.contains("after-gap") || entry.text == "read: later")
        );
    }

    #[test]
    fn storage_budget_drain_stops_before_overflow_with_headroom_and_marker() {
        let limits = ConversationLimits {
            max_bytes: 16 * 1024,
            max_entries: 100,
        };
        let user = TranscriptEntry::user("ask");
        let (budget, mut cost) = turn_storage_budget(&user, limits).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(agent::Event::Text("a".repeat(100))).unwrap();
        tx.send(agent::Event::Tool("\u{0001}".repeat(1000)))
            .unwrap();
        tx.send(agent::Event::Status("s".repeat(50_000))).unwrap();
        tx.send(agent::Event::Text("b".repeat(500))).unwrap();
        tx.send(agent::Event::Text("c".repeat(4000))).unwrap();
        tx.send(agent::Event::Done).unwrap();
        let mut segments = Vec::new();
        let mut activity = String::new();
        let drained = drain_live_events_inner(
            &rx,
            &mut segments,
            &mut activity,
            100,
            1024 * 1024,
            Some(&mut cost),
            budget,
        );
        assert!(drained.storage_limited);
        assert!(!drained.finished);
        assert!(cost <= budget);
        assert_eq!(
            segments,
            vec![
                LiveSegment::Text("a".repeat(100)),
                LiveSegment::Tool("\u{0001}".repeat(1000)),
                LiveSegment::Status("s".repeat(50_000)),
                LiveSegment::Text("b".repeat(500)),
            ]
        );
        // The oversized event was not added; the terminator still follows it.
        assert!(
            !segments
                .iter()
                .any(|segment| matches!(segment, LiveSegment::Text(text) if text.contains('c')))
        );
        assert!(matches!(rx.try_recv(), Ok(agent::Event::Done)));

        let entries =
            transcript_entries_from_segments_with_storage_marker(&user, &segments, false, true);
        assert_eq!(entries.last().unwrap().text, STORAGE_LIMIT_STOP_MARKER);
        assert_eq!(entries[1].text, "a".repeat(100));
        assert_eq!(entries[2].text, "\u{0001}".repeat(1000));
        assert_eq!(entries[3].text, "b".repeat(500));

        // A huge status line carries no persisted cost and does not trigger
        // the storage budget by itself.
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(agent::Event::Status("s".repeat(100_000))).unwrap();
        tx.send(agent::Event::Done).unwrap();
        let mut segments = Vec::new();
        let mut activity = String::new();
        let mut cost = 0usize;
        let drained = drain_live_events_inner(
            &rx,
            &mut segments,
            &mut activity,
            100,
            1024 * 1024,
            Some(&mut cost),
            budget,
        );
        assert!(!drained.storage_limited);
        assert!(drained.finished);
        assert_eq!(cost, 0);
    }
}
