//! Chat tab and workspace orchestration: sidebar of named chats, scrollable
//! transcript, composer with Ask/Build mode, workspace switching and the
//! editable per-workspace memory.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex};

use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::ActiveTheme as _;
use gpui_component::input::InputState;

use aero::canvases::{CanvasBook, CanvasGraph, GraphRevision, LoadedCanvasGraph};

use crate::agent;
use crate::graph::Graph;
use crate::skin::{self, AQUA, DEEP, EDGE, INK, LCD, LIME, MUTED, PAPER, STEEL, Tone, VIOLET};
use crate::store::{
    AgentContext, ContextLimits, Conversation, ConversationId, ConversationSummary, EntryKind,
    Store, TranscriptEntry,
};

use super::AeroApp;
use super::canvas_ops::{
    CanvasOpGuard, CanvasState, GraphSaveOutcome, perform_graph_save, stale_canvas_completion,
};
use super::chrome::{AMBER, DANGER, relative_time};
use super::graph_tab::AsyncGraphSaveStatus;
use super::persist;
use super::state::*;
use super::ui::{self, AeroStyled as _};

const TRANSCRIPT_EMPTY_HEADING: &str = "Ready when you are";
const COMPOSER_PLACEHOLDER: &str = "Ask about this workspace or describe a change…";
const MEMORY_PLACEHOLDER: &str =
    "Notes for aero about this workspace — conventions, goals, commands, what to avoid…";

/// Try remaining summaries in sidebar order, skipping any chat file that cannot
/// be opened (for example a corrupt file). If none can be opened, create a
/// fresh replacement instead of leaving the UI pointing at a missing chat.
struct SelectionRecovery {
    created: Option<Conversation>,
    opened: Option<Conversation>,
    skipped_errors: Vec<String>,
    create_warning: Option<String>,
    error: Option<String>,
}

fn recover_conversation_selection_with_warning(
    store: &Store,
    workspace: &Path,
    convs: &[ConversationSummary],
) -> SelectionRecovery {
    let create = |convs: &[ConversationSummary], skipped_errors: Vec<String>| {
        let name = persist::next_chat_name(convs);
        match store.create_conversation_with_warning(workspace, &name) {
            Ok((conversation, warning)) => SelectionRecovery {
                created: Some(conversation),
                opened: None,
                skipped_errors,
                create_warning: warning,
                error: None,
            },
            Err(err) => SelectionRecovery {
                created: None,
                opened: None,
                skipped_errors,
                create_warning: None,
                error: Some(format!("a replacement chat couldn't be created: {err:#}")),
            },
        }
    };
    if convs.is_empty() {
        return create(convs, Vec::new());
    }
    let mut skipped_errors = Vec::new();
    for chat in convs {
        match store.open_conversation(workspace, chat.id) {
            Ok(conversation) => {
                return SelectionRecovery {
                    created: None,
                    opened: Some(conversation),
                    skipped_errors,
                    create_warning: None,
                    error: None,
                };
            }
            Err(err) => skipped_errors.push(format!("“{}”: {err:#}", chat.name)),
        }
    }
    create(convs, skipped_errors)
}

#[cfg(test)]
fn recover_conversation_selection(
    store: &Store,
    workspace: &Path,
    convs: &[ConversationSummary],
) -> (
    Option<Conversation>,
    Option<Conversation>,
    Vec<String>,
    Option<String>,
) {
    let recovery = recover_conversation_selection_with_warning(store, workspace, convs);
    (
        recovery.created,
        recovery.opened,
        recovery.skipped_errors,
        recovery.error,
    )
}

/// Re-read the active conversation after a synchronous pending flush. A
/// storage-limit continuation rotates active_conv while keeping the same
/// workspace; both Ask and Build sends must bind to that new chat instead of
/// the stale id captured before flush.
fn rebind_active_conversation(
    workspace: Option<&WorkspaceState>,
    expected_workspace: &Path,
) -> Result<ConversationId, String> {
    let Some(ws) = workspace else {
        return Err(
            "No workspace is open, so the message wasn't sent. Your draft is still in the composer."
                .to_string(),
        );
    };
    if ws.path != expected_workspace {
        return Err(
            "The workspace changed, so the message wasn't sent. Your draft is still in the composer."
                .to_string(),
        );
    }
    ws.active_conv.ok_or_else(|| {
        "No chat is open, so the message wasn't sent. Your draft is still in the composer."
            .to_string()
    })
}

const MARKDOWN_CACHE_MAX_ENTRIES: usize = 96;
const MARKDOWN_CACHE_MAX_BYTES: usize = 2 * 1024 * 1024;
const SIDEBAR_ELIDE_CACHE_MAX_ENTRIES: usize = 256;

/// Stable source of one transcript row. Text is looked up in the app on
/// demand, so stored history is never cloned or reparsed per frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum RowSource {
    Stored(usize),
    Pending(usize),
    LiveUser,
    LiveSegment(usize),
    PendingIndicator,
    EmptyState,
}

/// Lightweight per-row metadata kept for the variable-height list. It never
/// owns transcript text; the virtualized list only asks for visible rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RowMeta {
    source: RowSource,
    kind: EntryKind,
    /// Live `Status` segments render as muted notes rather than tool rows.
    is_status: bool,
    timestamp_ms: Option<u64>,
    /// Part of the live tail of the active run (not persisted history yet).
    in_flight: bool,
    /// Last row of its user/assistant group (owns the divider and spacing).
    group_last: bool,
}

const PENDING_INDICATOR_ROW: RowMeta = RowMeta {
    source: RowSource::PendingIndicator,
    kind: EntryKind::Tool,
    is_status: false,
    timestamp_ms: None,
    in_flight: false,
    group_last: false,
};

const EMPTY_TRANSCRIPT_ROW: RowMeta = RowMeta {
    source: RowSource::EmptyState,
    kind: EntryKind::Assistant,
    is_status: false,
    timestamp_ms: None,
    in_flight: false,
    group_last: false,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct HistoryKey {
    stored_len: usize,
    pending_len: usize,
    stored_last: Option<(u64, usize)>,
    pending_last: Option<(u64, usize)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LiveStructure {
    run_id: u64,
    user_len: usize,
    segment_count: usize,
    last_kind: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ListMutation {
    Reset(usize),
    Splice {
        old_range: std::ops::Range<usize>,
        count: usize,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct MarkdownKey {
    source: RowSource,
    generation: u64,
}

struct CachedMarkdown {
    parsed: Rc<ParsedEntry>,
    text_len: usize,
    bytes: usize,
    last_used: u64,
}

#[derive(Default)]
struct MarkdownCache {
    entries: HashMap<MarkdownKey, CachedMarkdown>,
    bytes: usize,
    clock: u64,
}

impl MarkdownCache {
    fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }

    fn get_or_parse(&mut self, source: RowSource, generation: u64, text: &str) -> Rc<ParsedEntry> {
        let key = MarkdownKey { source, generation };
        self.clock = self.clock.wrapping_add(1);
        if let Some(slot) = self.entries.get_mut(&key) {
            if slot.text_len == text.len() {
                slot.last_used = self.clock;
                return slot.parsed.clone();
            }
            // The live tail grows in place. Replace its one cache slot instead
            // of retaining every historical prefix of the stream.
            let old_bytes = slot.bytes;
            self.bytes = self.bytes.saturating_sub(old_bytes);
            let parsed = Rc::new(parse_entry_for_display(text));
            let bytes = text.len().max(1);
            slot.parsed = parsed.clone();
            slot.text_len = text.len();
            slot.bytes = bytes;
            slot.last_used = self.clock;
            self.bytes = self.bytes.saturating_add(bytes);
            return parsed;
        }
        let parsed = Rc::new(parse_entry_for_display(text));
        let bytes = text.len().max(1);
        while !self.entries.is_empty()
            && (self.entries.len() >= MARKDOWN_CACHE_MAX_ENTRIES
                || self.bytes.saturating_add(bytes) > MARKDOWN_CACHE_MAX_BYTES)
        {
            let Some((&old_key, old_bytes)) = self
                .entries
                .iter()
                .min_by_key(|(_, slot)| slot.last_used)
                .map(|(key, slot)| (key, slot.bytes))
            else {
                break;
            };
            self.entries.remove(&old_key);
            self.bytes = self.bytes.saturating_sub(old_bytes);
        }
        self.entries.insert(
            key,
            CachedMarkdown {
                parsed: parsed.clone(),
                text_len: text.len(),
                bytes,
                last_used: self.clock,
            },
        );
        self.bytes = self.bytes.saturating_add(bytes);
        parsed
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn retained_bytes(&self) -> usize {
        self.bytes
    }
}

#[derive(Default)]
struct TranscriptRenderCache {
    initialized: bool,
    workspace: Option<PathBuf>,
    conversation: Option<ConversationId>,
    history_key: HistoryKey,
    history_rows: Vec<RowMeta>,
    live_key: Option<LiveStructure>,
    live_rows: Vec<RowMeta>,
    last_live_content: Option<(usize, usize)>,
    expanded_snapshot: HashSet<usize>,
    markdown: MarkdownCache,
    #[cfg(test)]
    work: RenderWork,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RenderWork {
    history_rows_built: usize,
    live_rows_built: usize,
}

/// A row the reader manually scrolled to, captured before a transcript sync so
/// replacement splices (live -> pending -> stored) can restore the same row
/// and intra-row offset instead of resetting to the start of the turn.
#[derive(Clone, Copy, Debug)]
struct TranscriptAnchor {
    source: RowSource,
    offset_in_item: Pixels,
    old_stored_len: usize,
    old_history_len: usize,
    live_pending_offset: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LiveRowsUpdate {
    Unchanged,
    Replaced,
    Appended { boundary: usize },
    RowChanged { live_index: usize },
}

impl TranscriptRenderCache {
    fn total_items(&self) -> usize {
        total_items_for(
            self.history_rows.len(),
            self.live_rows.len(),
            self.live_key.is_some(),
        )
    }

    fn meta_at(&self, index: usize) -> Option<RowMeta> {
        row_meta_for_list(
            &self.history_rows,
            &self.live_rows,
            self.live_key.is_some(),
            index,
        )
    }

    /// Update only the changed suffix of the history metadata. Stored rows
    /// before an append and unsaved pending rows that survive an append keep
    /// their source identity and metadata in place.
    fn sync_history_rows(&mut self, ws: Option<&WorkspaceState>, new_key: HistoryKey) -> usize {
        let stored = ws
            .and_then(|ws| ws.conversation.as_ref())
            .map(|conversation| conversation.entries.as_slice())
            .unwrap_or(&[]);
        let pending = ws.map(WorkspaceState::pending_for_active).unwrap_or(&[]);
        let old_key = self.history_key;
        let old_len = self.history_rows.len();
        let old_stored_len = old_key.stored_len.min(old_len);
        let old_pending_len = old_len.saturating_sub(old_stored_len);
        let new_stored_len = stored.len();
        let new_pending_len = pending.len();
        let new_len = new_stored_len + new_pending_len;

        let stored_prefix = if old_stored_len == old_key.stored_len
            && ((new_stored_len == old_key.stored_len
                && new_key.stored_last == old_key.stored_last)
                || (new_stored_len > old_key.stored_len
                    && (old_stored_len == 0
                        || old_key.stored_last.is_some_and(|last| {
                            let entry = &stored[old_stored_len - 1];
                            last == (entry.timestamp_ms, entry.text.len())
                        })))) {
            old_stored_len
        } else {
            0
        };

        let mut history_start = if stored_prefix == new_stored_len {
            let pending_prefix = if old_pending_len == 0 {
                0
            } else if old_pending_len == old_key.pending_len
                && ((new_pending_len == old_key.pending_len
                    && new_key.pending_last == old_key.pending_last)
                    || (new_pending_len > old_key.pending_len
                        && old_key.pending_last.is_some_and(|last| {
                            let entry = &pending[old_pending_len - 1];
                            last == (entry.timestamp_ms, entry.text.len())
                        })))
            {
                old_pending_len
            } else {
                0
            };
            new_stored_len + pending_prefix
        } else {
            stored_prefix
        };

        // If replacing the suffix changes whether the row just before it ends
        // a group, include that boundary row in the splice as well.
        if history_start > 0 {
            let old_boundary = history_start - 1;
            let desired = if history_start >= new_len {
                true
            } else {
                let next = history_start;
                let next_kind = if next < new_stored_len {
                    stored[next].kind
                } else {
                    pending[next - new_stored_len].kind
                };
                next_kind == EntryKind::User
            };
            if self
                .history_rows
                .get(old_boundary)
                .is_some_and(|row| row.group_last != desired)
            {
                history_start = old_boundary;
            }
        }

        debug_assert!(history_start <= old_len);
        let mut rebuilt = Vec::with_capacity(new_len.saturating_sub(history_start));
        for (index, (source, entry)) in stored
            .iter()
            .enumerate()
            .map(|(index, entry)| (RowSource::Stored(index), entry))
            .chain(
                pending
                    .iter()
                    .enumerate()
                    .map(|(index, entry)| (RowSource::Pending(index), entry)),
            )
            .enumerate()
            .skip(history_start)
            .take(new_len.saturating_sub(history_start))
        {
            debug_assert!(index < new_len);
            let kind = entry.kind;
            let timestamp_ms = if matches!(source, RowSource::Stored(_)) {
                Some(entry.timestamp_ms)
            } else {
                None
            };
            rebuilt.push(RowMeta {
                source,
                kind,
                is_status: false,
                timestamp_ms,
                in_flight: false,
                group_last: false,
            });
        }
        for (offset, row) in rebuilt.iter_mut().enumerate() {
            let index = history_start + offset;
            let last = index + 1 == new_len;
            let next_is_user = !last && {
                let next = index + 1;
                let next_kind = if next < new_stored_len {
                    stored[next].kind
                } else {
                    pending[next - new_stored_len].kind
                };
                next_kind == EntryKind::User
            };
            row.group_last = last || next_is_user;
        }
        self.history_rows.truncate(history_start);
        self.history_rows.extend(rebuilt);
        #[cfg(test)]
        {
            self.work.history_rows_built += new_len.saturating_sub(history_start);
        }
        history_start
    }

    fn sync_live_rows(
        &mut self,
        live_key: Option<LiveStructure>,
        live_segments: Option<&[LiveSegment]>,
    ) -> LiveRowsUpdate {
        let segments = live_segments.unwrap_or(&[]);
        let old_key = self.live_key;
        let old_len = self.live_rows.len();
        match (old_key, live_key) {
            (None, None) => LiveRowsUpdate::Unchanged,
            (None, Some(_)) => {
                self.live_rows = build_live_rows_for_segments(segments);
                #[cfg(test)]
                {
                    self.work.live_rows_built += self.live_rows.len();
                }
                LiveRowsUpdate::Replaced
            }
            (Some(_), None) => {
                self.live_rows.clear();
                LiveRowsUpdate::Replaced
            }
            (Some(old), Some(new)) => {
                let rebuild = old.run_id != new.run_id
                    || old.segment_count != old_len.saturating_sub(1)
                    || new.segment_count != segments.len()
                    || new.segment_count < old.segment_count;
                if rebuild {
                    self.live_rows = build_live_rows_for_segments(segments);
                    #[cfg(test)]
                    {
                        self.work.live_rows_built += self.live_rows.len();
                    }
                    return LiveRowsUpdate::Replaced;
                }
                if new.segment_count > old.segment_count {
                    // Only the old last row changes its group spacing and the
                    // newly appended segment rows are added; earlier live rows
                    // keep their exact source identity and cached layout.
                    let boundary = old.segment_count;
                    if let Some(row) = self.live_rows.get_mut(boundary) {
                        row.group_last = false;
                    }
                    for (index, segment) in segments
                        .iter()
                        .enumerate()
                        .skip(old.segment_count)
                        .take(new.segment_count.saturating_sub(old.segment_count))
                    {
                        let group_last = index + 1 == new.segment_count;
                        self.live_rows
                            .push(live_segment_meta(index, segment, group_last));
                        #[cfg(test)]
                        {
                            self.work.live_rows_built += 1;
                        }
                    }
                    return LiveRowsUpdate::Appended { boundary };
                }
                if new.last_kind != old.last_kind {
                    let live_index = if new.segment_count == 0 {
                        0
                    } else {
                        new.segment_count
                    };
                    let meta = if new.segment_count == 0 {
                        live_user_meta(true)
                    } else {
                        let index = new.segment_count - 1;
                        live_segment_meta(index, &segments[index], true)
                    };
                    if live_index < self.live_rows.len() {
                        self.live_rows[live_index] = meta;
                    }
                    #[cfg(test)]
                    {
                        self.work.live_rows_built += 1;
                    }
                    return LiveRowsUpdate::RowChanged { live_index };
                }
                if new.user_len != old.user_len {
                    return LiveRowsUpdate::RowChanged { live_index: 0 };
                }
                LiveRowsUpdate::Unchanged
            }
        }
    }

    fn push_live_content_mutation(
        &mut self,
        mutations: &mut Vec<ListMutation>,
        live_tail_len: Option<usize>,
    ) {
        let new_content = live_content_for(self, live_tail_len);
        if new_content != self.last_live_content
            && let Some((index, _)) = new_content
            && index < self.total_items()
        {
            mutations.push(ListMutation::Splice {
                old_range: index..index + 1,
                count: 1,
            });
        }
        self.last_live_content = new_content;
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_sync(
        &mut self,
        workspace: Option<&Path>,
        conversation: Option<ConversationId>,
        ws: Option<&WorkspaceState>,
        history_key: HistoryKey,
        live_key: Option<LiveStructure>,
        live_segments: Option<&[LiveSegment]>,
        live_tail_len: Option<usize>,
        expanded: &HashSet<usize>,
    ) -> Vec<ListMutation> {
        let identity_changed = !self.initialized
            || self.workspace.as_deref() != workspace
            || self.conversation != conversation;
        if identity_changed {
            self.initialized = true;
            self.workspace = workspace.map(Path::to_path_buf);
            self.conversation = conversation;
            self.history_key = history_key;
            self.history_rows = build_history_rows(ws);
            self.live_key = live_key;
            self.live_rows = if live_key.is_some() {
                build_live_rows_for_segments(live_segments.unwrap_or(&[]))
            } else {
                Vec::new()
            };
            #[cfg(test)]
            {
                self.work.history_rows_built += self.history_rows.len();
                self.work.live_rows_built += self.live_rows.len();
            }
            self.markdown.clear();
            self.expanded_snapshot = expanded.clone();
            self.last_live_content = live_content_for(self, live_tail_len);
            let total = self.total_items();
            return vec![ListMutation::Reset(total)];
        }

        let mut mutations = Vec::new();
        let history_changed = self.history_key != history_key;
        let live_changed = self.live_key != live_key;
        let old_history_len = self.history_rows.len();
        let old_live_len = self.live_rows.len();
        let old_total = total_items_for(old_history_len, old_live_len, self.live_key.is_some());

        let live_update = if live_changed {
            self.sync_live_rows(live_key, live_segments)
        } else {
            LiveRowsUpdate::Unchanged
        };

        if history_changed {
            let history_start = self.sync_history_rows(ws, history_key);
            self.markdown.clear();
            self.history_key = history_key;
            self.live_key = live_key;
            let new_total = self.total_items();
            if history_start < old_total || new_total > history_start {
                mutations.push(ListMutation::Splice {
                    old_range: history_start..old_total,
                    count: new_total.saturating_sub(history_start),
                });
            }
            self.last_live_content = live_content_for(self, live_tail_len);
        } else if live_changed {
            self.live_key = live_key;
            let new_total = self.total_items();
            match live_update {
                LiveRowsUpdate::Unchanged => {
                    self.push_live_content_mutation(&mut mutations, live_tail_len);
                }
                LiveRowsUpdate::Replaced => {
                    let start = self.history_rows.len();
                    mutations.push(ListMutation::Splice {
                        old_range: start..old_total,
                        count: new_total.saturating_sub(start),
                    });
                    self.last_live_content = live_content_for(self, live_tail_len);
                }
                LiveRowsUpdate::Appended { boundary } => {
                    let start = self.history_rows.len() + boundary;
                    let added = self.live_rows.len().saturating_sub(old_live_len);
                    mutations.push(ListMutation::Splice {
                        old_range: start..start + 1,
                        count: 1 + added,
                    });
                    self.last_live_content = live_content_for(self, live_tail_len);
                }
                LiveRowsUpdate::RowChanged { live_index } => {
                    let start = self.history_rows.len() + live_index;
                    if start < new_total {
                        mutations.push(ListMutation::Splice {
                            old_range: start..start + 1,
                            count: 1,
                        });
                    }
                    let old_tail = self.last_live_content;
                    let new_content = live_content_for(self, live_tail_len);
                    if new_content != old_tail
                        && let Some((index, _)) = new_content
                        && index != start
                        && index < new_total
                    {
                        mutations.push(ListMutation::Splice {
                            old_range: index..index + 1,
                            count: 1,
                        });
                    }
                    self.last_live_content = new_content;
                }
            }
        } else {
            self.push_live_content_mutation(&mut mutations, live_tail_len);
        }

        if self.expanded_snapshot.len() != expanded.len()
            || self
                .expanded_snapshot
                .iter()
                .any(|index| !expanded.contains(index))
        {
            let total = self.total_items();
            let mut changed: Vec<usize> = self
                .expanded_snapshot
                .symmetric_difference(expanded)
                .copied()
                .filter(|index| *index < total)
                .collect();
            changed.sort_unstable();
            for index in changed {
                mutations.push(ListMutation::Splice {
                    old_range: index..index + 1,
                    count: 1,
                });
            }
            self.expanded_snapshot = expanded.clone();
        }
        mutations
    }
}

fn resolve_anchor_index(cache: &TranscriptRenderCache, anchor: &TranscriptAnchor) -> Option<usize> {
    let new_hist = cache.history_rows.len();
    let new_stored = cache.history_key.stored_len.min(new_hist);
    let new_pending = new_hist.saturating_sub(new_stored);
    let new_live = cache.live_rows.len();
    let has_live = cache.live_key.is_some();
    let old_pending = anchor.old_history_len.saturating_sub(anchor.old_stored_len);
    match anchor.source {
        RowSource::Stored(index) => (index < new_stored).then_some(index),
        RowSource::Pending(index) => {
            if new_stored == anchor.old_stored_len && index < new_pending {
                Some(new_stored + index)
            } else if anchor.old_stored_len + index < new_stored {
                Some(anchor.old_stored_len + index)
            } else if index < new_pending {
                Some(new_stored + index)
            } else {
                None
            }
        }
        RowSource::LiveUser => {
            if has_live && new_live > 0 {
                Some(new_hist)
            } else {
                let index = anchor.old_stored_len + old_pending;
                if index < new_hist {
                    Some(index)
                } else {
                    (new_hist > 0).then_some(new_hist - 1)
                }
            }
        }
        RowSource::LiveSegment(segment_index) => {
            if has_live {
                let offset = 1 + segment_index;
                (offset < new_live).then_some(new_hist + offset)
            } else if let Some(pending_offset) = anchor.live_pending_offset {
                let index = anchor.old_stored_len + old_pending + pending_offset;
                if index < new_hist {
                    Some(index)
                } else {
                    (new_hist > 0).then_some(new_hist - 1)
                }
            } else {
                (new_hist > 0).then_some(new_hist - 1)
            }
        }
        RowSource::PendingIndicator => {
            if has_live && new_live > 0 {
                Some(new_hist + new_live)
            } else if new_hist > 0 {
                Some(new_hist - 1)
            } else {
                Some(0)
            }
        }
        RowSource::EmptyState => {
            if new_hist == 0 && new_live == 0 {
                Some(0)
            } else if has_live && new_live > 0 {
                Some(new_hist + new_live.saturating_sub(1))
            } else {
                Some(0)
            }
        }
    }
}

#[derive(Default)]
struct SidebarElideEntry {
    text: String,
    max_width_bits: u32,
    font_size_bits: u32,
    weight_bits: u32,
    mono: bool,
    result: String,
    last_used: u64,
}

#[derive(Clone, Copy)]
struct ElideStyle {
    max_width: Pixels,
    font_size: Pixels,
    weight: FontWeight,
    mono: bool,
}

#[derive(Default)]
struct SidebarElideCache {
    ui_family: String,
    mono_family: String,
    entries: HashMap<u64, SidebarElideEntry>,
    clock: u64,
}

impl SidebarElideCache {
    fn ensure_fonts(&mut self, ui_family: &str, mono_family: &str) {
        if self.ui_family != ui_family || self.mono_family != mono_family {
            self.ui_family = ui_family.to_string();
            self.mono_family = mono_family.to_string();
            self.entries.clear();
        }
    }

    fn get_or_elide(&mut self, window: &Window, cx: &App, text: &str, style: ElideStyle) -> String {
        let ElideStyle {
            max_width,
            font_size,
            weight,
            mono,
        } = style;
        let max_width_bits = (max_width / px(1.)).to_bits();
        let font_size_bits = (font_size / px(1.)).to_bits();
        let weight_bits = weight.0.to_bits();
        let key = elide_cache_hash(text, max_width_bits, font_size_bits, weight_bits, mono);
        self.clock = self.clock.wrapping_add(1);
        if let Some(slot) = self.entries.get_mut(&key)
            && slot.text == text
            && slot.max_width_bits == max_width_bits
            && slot.font_size_bits == font_size_bits
            && slot.weight_bits == weight_bits
            && slot.mono == mono
        {
            slot.last_used = self.clock;
            return slot.result.clone();
        }
        let result = ui::elide_text(window, cx, text, max_width, font_size, weight, mono);
        while !self.entries.is_empty()
            && self.entries.len() >= SIDEBAR_ELIDE_CACHE_MAX_ENTRIES
            && !self.entries.contains_key(&key)
        {
            let Some((&old_key, _)) = self.entries.iter().min_by_key(|(_, slot)| slot.last_used)
            else {
                break;
            };
            self.entries.remove(&old_key);
        }
        self.entries.insert(
            key,
            SidebarElideEntry {
                text: text.to_string(),
                max_width_bits,
                font_size_bits,
                weight_bits,
                mono,
                result: result.clone(),
                last_used: self.clock,
            },
        );
        result
    }
}

fn elide_cache_hash(
    text: &str,
    max_width_bits: u32,
    font_size_bits: u32,
    weight_bits: u32,
    mono: bool,
) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    max_width_bits.hash(&mut hasher);
    font_size_bits.hash(&mut hasher);
    weight_bits.hash(&mut hasher);
    mono.hash(&mut hasher);
    hasher.finish()
}

/// Bounded rendering caches for the chat tab: a variable-height virtual list,
/// lightweight row metadata and bounded parsed-markdown/sidebar-elision caches.
pub(super) struct ChatRenderState {
    transcript_list: ListState,
    transcript: RefCell<TranscriptRenderCache>,
    sidebar_elide: RefCell<SidebarElideCache>,
}

impl ChatRenderState {
    pub(super) fn new() -> Self {
        Self {
            transcript_list: ListState::new(0, ListAlignment::Bottom, px(240.)),
            transcript: RefCell::new(TranscriptRenderCache::default()),
            sidebar_elide: RefCell::new(SidebarElideCache::default()),
        }
    }

    /// Programmatically jump the real virtual transcript list to the bottom.
    /// With bottom alignment a logical top at `item_count` is the pending
    /// bottom anchor, so rows spliced afterwards keep following the tail.
    pub(super) fn scroll_transcript_to_bottom(&self) {
        let list = &self.transcript_list;
        list.scroll_to(ListOffset {
            item_ix: list.item_count(),
            offset_in_item: px(0.),
        });
    }

    /// True when the real list is anchored at the bottom or within the 80px
    /// follow zone. Unmeasured rows count as zero height until laid out; the
    /// anchor/offset subtraction below only depends on rows after the anchor.
    pub(super) fn transcript_is_near_bottom(&self) -> bool {
        let list = &self.transcript_list;
        let count = list.item_count();
        if count == 0 {
            return true;
        }
        let top = list.logical_scroll_top();
        if top.item_ix >= count {
            return true;
        }
        let max = list.max_offset_for_scrollbar().height;
        if max <= px(0.) {
            // A non-bottom anchor with no measured scroll range is not safe to
            // auto-scroll; only the explicit bottom check above may follow.
            return false;
        }
        let current = -list.scroll_px_offset_for_scrollbar().y;
        transcript_follow_within((max - current).max(px(0.)))
    }

    #[allow(clippy::too_many_arguments)]
    fn sync_transcript(
        &self,
        workspace_path: Option<&Path>,
        conversation: Option<ConversationId>,
        ws: Option<&WorkspaceState>,
        history_key: HistoryKey,
        live_key: Option<LiveStructure>,
        live_segments: Option<&[LiveSegment]>,
        live_tail_len: Option<usize>,
        expanded: &HashSet<usize>,
    ) -> usize {
        self.sync_transcript_with_mutations(
            workspace_path,
            conversation,
            ws,
            history_key,
            live_key,
            live_segments,
            live_tail_len,
            expanded,
        )
        .0
    }

    #[allow(clippy::too_many_arguments)]
    fn sync_transcript_with_mutations(
        &self,
        workspace_path: Option<&Path>,
        conversation: Option<ConversationId>,
        ws: Option<&WorkspaceState>,
        history_key: HistoryKey,
        live_key: Option<LiveStructure>,
        live_segments: Option<&[LiveSegment]>,
        live_tail_len: Option<usize>,
        expanded: &HashSet<usize>,
    ) -> (usize, Vec<ListMutation>) {
        let list = self.transcript_list.clone();
        let (mutations, anchor) = {
            let mut cache = self.transcript.borrow_mut();
            let old_scroll = list.logical_scroll_top();
            let old_count = list.item_count();
            let identity_changed = !cache.initialized
                || cache.workspace.as_deref() != workspace_path
                || cache.conversation != conversation;
            let anchor = if identity_changed || old_scroll.item_ix >= old_count {
                None
            } else {
                cache.meta_at(old_scroll.item_ix).map(|meta| {
                    let live_pending_offset = match meta.source {
                        RowSource::LiveUser => Some(0),
                        RowSource::LiveSegment(segment_index) => {
                            let before = cache
                                .live_rows
                                .iter()
                                .skip(1)
                                .take(segment_index)
                                .filter(|row| !row.is_status)
                                .count();
                            Some(1 + before)
                        }
                        _ => None,
                    };
                    TranscriptAnchor {
                        source: meta.source,
                        offset_in_item: old_scroll.offset_in_item,
                        old_stored_len: cache.history_key.stored_len,
                        old_history_len: cache.history_rows.len(),
                        live_pending_offset,
                    }
                })
            };
            let mutations = cache.plan_sync(
                workspace_path,
                conversation,
                ws,
                history_key,
                live_key,
                live_segments,
                live_tail_len,
                expanded,
            );
            (mutations, anchor)
        };
        for mutation in &mutations {
            match mutation {
                ListMutation::Reset(count) => list.reset(*count),
                ListMutation::Splice { old_range, count } => {
                    let old_count = list.item_count();
                    let logical = list.logical_scroll_top();
                    let preserve_scroll = old_range.len() == 1
                        && logical.item_ix == old_range.start
                        && logical.item_ix < old_count;
                    list.splice(old_range.clone(), *count);
                    if preserve_scroll {
                        list.scroll_to(logical);
                    }
                }
            }
        }
        if let Some(anchor) = anchor {
            let target = {
                let cache = self.transcript.borrow();
                resolve_anchor_index(&cache, &anchor)
            };
            let count = list.item_count();
            if let Some(index) = target
                && count > 0
            {
                list.scroll_to(ListOffset {
                    item_ix: index.min(count - 1),
                    offset_in_item: anchor.offset_in_item,
                });
            }
        }
        (self.transcript.borrow().total_items(), mutations)
    }

    fn elide_sidebar_text(
        &self,
        window: &Window,
        cx: &App,
        text: &str,
        style: ElideStyle,
    ) -> String {
        let theme = cx.theme();
        let mut cache = self.sidebar_elide.borrow_mut();
        cache.ensure_fonts(theme.font_family.as_ref(), theme.mono_font_family.as_ref());
        cache.get_or_elide(window, cx, text, style)
    }
}

const TRANSCRIPT_FOLLOW_THRESHOLD: Pixels = px(80.);

fn transcript_follow_within(distance_from_bottom: Pixels) -> bool {
    distance_from_bottom <= TRANSCRIPT_FOLLOW_THRESHOLD
}

fn total_items_for(history_len: usize, live_len: usize, has_live: bool) -> usize {
    if history_len == 0 && live_len == 0 {
        return 1;
    }
    history_len + live_len + usize::from(has_live && live_len > 0)
}

fn row_meta_for_list(
    history: &[RowMeta],
    live: &[RowMeta],
    has_live: bool,
    index: usize,
) -> Option<RowMeta> {
    if index < history.len() {
        return Some(history[index]);
    }
    let after_history = index - history.len();
    if after_history < live.len() {
        return Some(live[after_history]);
    }
    if has_live && !live.is_empty() && after_history == live.len() {
        return Some(PENDING_INDICATOR_ROW);
    }
    if history.is_empty() && live.is_empty() && index == 0 {
        return Some(EMPTY_TRANSCRIPT_ROW);
    }
    None
}

fn mark_group_last(rows: &mut [RowMeta]) {
    let len = rows.len();
    for index in 0..len {
        let last = index + 1 == len || rows[index + 1].kind == EntryKind::User;
        rows[index].group_last = last;
    }
}

fn build_history_rows(ws: Option<&WorkspaceState>) -> Vec<RowMeta> {
    let stored = ws
        .and_then(|ws| ws.conversation.as_ref())
        .map(|conversation| conversation.entries.as_slice())
        .unwrap_or(&[]);
    let pending = ws.map(WorkspaceState::pending_for_active).unwrap_or(&[]);
    let mut rows = Vec::with_capacity(stored.len() + pending.len());
    for (index, entry) in stored.iter().enumerate() {
        rows.push(RowMeta {
            source: RowSource::Stored(index),
            kind: entry.kind,
            is_status: false,
            timestamp_ms: Some(entry.timestamp_ms),
            in_flight: false,
            group_last: false,
        });
    }
    for (index, entry) in pending.iter().enumerate() {
        rows.push(RowMeta {
            source: RowSource::Pending(index),
            kind: entry.kind,
            is_status: false,
            timestamp_ms: None,
            in_flight: false,
            group_last: false,
        });
    }
    mark_group_last(&mut rows);
    rows
}

fn live_user_meta(group_last: bool) -> RowMeta {
    RowMeta {
        source: RowSource::LiveUser,
        kind: EntryKind::User,
        is_status: false,
        timestamp_ms: None,
        in_flight: true,
        group_last,
    }
}

fn live_segment_meta(index: usize, segment: &LiveSegment, group_last: bool) -> RowMeta {
    let (kind, is_status) = match segment {
        LiveSegment::Text(_) => (EntryKind::Assistant, false),
        LiveSegment::Tool(_) => (EntryKind::Tool, false),
        LiveSegment::Status(_) => (EntryKind::Tool, true),
        LiveSegment::Error(_) => (EntryKind::Error, false),
    };
    RowMeta {
        source: RowSource::LiveSegment(index),
        kind,
        is_status,
        timestamp_ms: None,
        in_flight: true,
        group_last,
    }
}

fn build_live_rows_for_segments(segments: &[LiveSegment]) -> Vec<RowMeta> {
    let mut rows = Vec::with_capacity(segments.len() + 1);
    let no_segments = segments.is_empty();
    rows.push(live_user_meta(no_segments));
    for (index, segment) in segments.iter().enumerate() {
        rows.push(live_segment_meta(
            index,
            segment,
            index + 1 == segments.len(),
        ));
    }
    rows
}

fn live_structure(run: &ActiveRun) -> LiveStructure {
    LiveStructure {
        run_id: run.id,
        user_len: run.user_entry.text.len(),
        segment_count: run.segments.len(),
        last_kind: run.segments.last().map(|segment| match segment {
            LiveSegment::Text(_) => 0,
            LiveSegment::Tool(_) => 1,
            LiveSegment::Status(_) => 2,
            LiveSegment::Error(_) => 3,
        }),
    }
}

/// Stop ignores only trailing clicks of a multi-click sequence (for example
/// the second click of a double-click on an action panel's Run button that
/// lands on Stop after the new chat appears). A fresh single click on Stop is
/// always honored immediately.
fn accepts_stop_click(event: &ClickEvent) -> bool {
    match event {
        ClickEvent::Mouse(mouse) => mouse.down.click_count <= 1 && mouse.up.click_count <= 1,
        ClickEvent::Keyboard(_) => true,
    }
}

fn live_tail_text_len(run: &ActiveRun) -> usize {
    match run.segments.last() {
        Some(LiveSegment::Text(text))
        | Some(LiveSegment::Tool(text))
        | Some(LiveSegment::Status(text))
        | Some(LiveSegment::Error(text)) => text.len(),
        None => run.user_entry.text.len(),
    }
}

fn history_key_for(ws: Option<&WorkspaceState>) -> HistoryKey {
    let stored = ws
        .and_then(|ws| ws.conversation.as_ref())
        .map(|conversation| conversation.entries.as_slice())
        .unwrap_or(&[]);
    let pending = ws.map(WorkspaceState::pending_for_active).unwrap_or(&[]);
    HistoryKey {
        stored_len: stored.len(),
        pending_len: pending.len(),
        stored_last: stored
            .last()
            .map(|entry| (entry.timestamp_ms, entry.text.len())),
        pending_last: pending
            .last()
            .map(|entry| (entry.timestamp_ms, entry.text.len())),
    }
}

fn live_content_for(
    cache: &TranscriptRenderCache,
    live_tail_len: Option<usize>,
) -> Option<(usize, usize)> {
    let tail_len = live_tail_len?;
    if cache.live_key.is_none() || cache.live_rows.is_empty() {
        return None;
    }
    let index = cache.history_rows.len() + cache.live_rows.len() - 1;
    Some((index, tail_len))
}

impl AeroApp {
    // -- Rendering: chat tab -----------------------------------------------

    pub(super) fn render_chat_tab(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        if self.workspace.is_none() {
            return div()
                .size_full()
                .min_h(px(0.))
                .flex()
                .child(self.render_chat_without_workspace(cx));
        }
        div()
            .size_full()
            .min_h(px(0.))
            .flex()
            .gap(px(8.))
            .child(self.render_chat_sidebar(window, cx))
            .child(self.render_chat_column(cx))
    }

    fn render_chat_without_workspace(&self, cx: &mut Context<Self>) -> impl IntoElement {
        skin::well()
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(10.))
            .p(px(28.))
            .child(ui::chip("NO WORKSPACE YET", INK, AMBER, cx))
            .child(
                div()
                    .ui_font(cx)
                    .text_size(px(18.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(ui::color(PAPER))
                    .child("Choose a workspace folder to start chatting"),
            )
            .child(
                div()
                    .max_w(px(470.))
                    .text_center()
                    .ui_font(cx)
                    .text_size(px(12.5))
                    .text_color(ui::color(MUTED))
                    .child("Chats, memory and graph autosave belong to a folder you trust. aero never falls back to a scratch folder or sends anything until you choose one and press Send."),
            )
            .child(
                div().mt(px(4.)).child(
                    skin::button("chat-empty-choose", "Choose folder…", Tone::Aqua).on_click(
                        cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.choose_workspace_folder(window, cx);
                        }),
                    ),
                ),
            )
    }

    fn render_chat_sidebar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(ws) = self.workspace.as_ref() else {
            return div();
        };
        let running = self.is_running();
        let memory_chars = ws.memory.trim().chars().count();

        let mut rows: Vec<AnyElement> = Vec::new();
        for (index, chat) in ws.convs.iter().enumerate() {
            let active = ws.active_conv == Some(chat.id);
            let is_graph_build = chat.name.starts_with("Graph build")
                || chat.name.starts_with(ACTION_BUILD_CHAT_PREFIX);
            let is_action = is_action_chat_name(&chat.name);
            let chat_id = chat.id;
            let entry_count = if active {
                self.displayed_entry_count()
            } else {
                chat.entry_count
            };
            let meta = format!(
                "{} · {} entr{}",
                relative_time(chat.updated_at_ms),
                entry_count,
                if entry_count == 1 { "y" } else { "ies" }
            );
            let title_weight = if active {
                FontWeight::BOLD
            } else {
                FontWeight::MEDIUM
            };
            // The title column is ~128px between the status glyph and the
            // fixed 22px delete button. Elide with the real font so long chat
            // names end in an ellipsis and never run under the delete control.
            let title = self.chat_render.elide_sidebar_text(
                window,
                cx,
                &chat.name,
                ElideStyle {
                    max_width: px(126.),
                    font_size: px(12.),
                    weight: title_weight,
                    mono: false,
                },
            );
            let meta = self.chat_render.elide_sidebar_text(
                window,
                cx,
                &meta,
                ElideStyle {
                    max_width: px(126.),
                    font_size: px(9.5),
                    weight: FontWeight::NORMAL,
                    mono: true,
                },
            );

            let main = div()
                .id(("chat-row", index))
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(px(2.))
                .px(px(8.))
                .py(px(6.))
                .rounded(px(4.))
                .cursor_pointer()
                .when(active, |this| {
                    this.bg(ui::color_a(AQUA, 0.16))
                        .border_l_2()
                        .border_color(ui::color(AQUA))
                })
                .when(!active, |this| {
                    this.hover(|style| style.bg(ui::color_a(PAPER, 0.07)))
                })
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.switch_chat(chat_id, window, cx);
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(9.))
                                .text_color(ui::color(if is_graph_build { LIME } else { AQUA }))
                                .child(if is_graph_build || is_action {
                                    "◆"
                                } else {
                                    "●"
                                }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .ui_font(cx)
                                .text_size(px(12.))
                                .font_weight(title_weight)
                                .text_color(ui::color(PAPER).opacity(if active {
                                    1.0
                                } else {
                                    0.88
                                }))
                                .child(title),
                        ),
                )
                .child(
                    div()
                        .pl(px(13.))
                        .mono(cx)
                        .text_size(px(9.5))
                        .text_color(ui::color(MUTED).opacity(0.9))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(meta),
                );

            let delete = ui::glyph_button(("chat-del", index), "×", MUTED, DANGER).on_click(
                cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.request_delete_chat(chat_id, window, cx);
                }),
            );

            rows.push(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(1.))
                    .when(running, |this| this.opacity(0.6))
                    .child(main)
                    .child(delete)
                    .into_any_element(),
            );
        }

        let memory_dot = ui::dot(
            if memory_chars > 0 { LIME } else { STEEL },
            px(6.),
            memory_chars > 0,
        );

        skin::panel()
            .w(px(212.))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .gap(px(7.))
            .p(px(9.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .flex_none()
                    .child(skin::label("Chats"))
                    .child(div().flex_1())
                    .child(
                        skin::button("chat-new", "+ New", Tone::Silver).on_click(cx.listener(
                            |this, _: &ClickEvent, window, cx| {
                                this.new_chat(window, cx);
                            },
                        )),
                    ),
            )
            .child(
                skin::well()
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .flex_col()
                    .p(px(4.))
                    .child(
                        div()
                            .id("chat-list-scroll")
                            .flex_1()
                            .min_h(px(0.))
                            .overflow_y_scroll()
                            .child(div().flex().flex_col().gap(px(2.)).children(rows)),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .child(skin::label("Workspace memory"))
                            .child(div().flex_1())
                            .child(memory_dot),
                    )
                    .child(
                        skin::button("chat-memory", "Edit memory…", Tone::Silver)
                            .w_full()
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.open_memory_dialog(window, cx);
                            })),
                    )
                    .child(
                        div()
                            .mono(cx)
                            .text_size(px(9.5))
                            .text_color(ui::color(INK).opacity(0.68))
                            .truncate()
                            .child(if memory_chars > 0 {
                                format!("{memory_chars} chars · added to prompts")
                            } else {
                                "Empty · not added to prompts".to_string()
                            }),
                    ),
            )
    }

    fn render_chat_column(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .h_full()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(self.render_chat_toolbar(cx))
            .child(self.render_transcript(cx))
            .child(self.render_composer(cx))
    }

    fn render_chat_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(ws) = self.workspace.as_ref() else {
            return div();
        };
        let running = self.is_running();
        let active_mode = self
            .run
            .as_ref()
            .map(|run| run.mode)
            .unwrap_or(self.composer_mode);
        let name = ws
            .conversation
            .as_ref()
            .map(|c| c.name.clone())
            .unwrap_or_else(|| "No chat".to_string());
        let is_graph_build =
            name.starts_with("Graph build") || name.starts_with(ACTION_BUILD_CHAT_PREFIX);
        let graph_build_active = self.run.as_ref().is_some_and(|run| {
            (run.graph_build || run.action.as_ref().is_some_and(|action| action.build))
                && run.workspace == ws.path
                && ws.active_conv == Some(run.conversation)
        });
        let entry_count = self.displayed_entry_count();
        let updated = ws
            .conversation
            .as_ref()
            .map(|c| relative_time(c.updated_at_ms))
            .unwrap_or_default();

        let segment = |id: &'static str,
                       mode: ComposerMode,
                       label: &'static str,
                       sub: &'static str,
                       accent: u32|
         -> Stateful<Div> {
            let active = active_mode == mode;
            div()
                .id(id)
                .flex_none()
                .h(px(32.))
                .px(px(9.))
                .flex()
                .items_center()
                .gap(px(6.))
                .rounded(px(4.))
                .border_1()
                .cursor_pointer()
                .when(active, |this| {
                    this.border_color(ui::color(accent))
                        .bg(ui::vgrad(ui::color(DEEP), ui::color(LCD)))
                        .text_color(ui::color(accent))
                        .shadow(vec![BoxShadow {
                            color: ui::color_a(accent, 0.35),
                            offset: point(px(0.), px(0.)),
                            blur_radius: px(6.),
                            spread_radius: px(0.),
                        }])
                })
                .when(!active, |this| {
                    this.border_color(ui::color_a(INK, 0.28))
                        .bg(ui::color_a(PAPER, 0.30))
                        .text_color(ui::color(INK).opacity(0.74))
                        .hover(|style| style.border_color(ui::color_a(accent, 0.8)))
                })
                .when(running && !active, |this| this.opacity(0.55))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.set_composer_mode(mode, window, cx);
                }))
                .child(ui::dot(accent, px(6.), active))
                .child(
                    div()
                        .mono(cx)
                        .text_size(px(10.5))
                        .font_weight(FontWeight::BOLD)
                        .child(label),
                )
                .child(
                    div()
                        .mono(cx)
                        .text_size(px(9.5))
                        .font_weight(FontWeight::MEDIUM)
                        .opacity(0.85)
                        .child(sub),
                )
        };

        let ask = segment("mode-ask", ComposerMode::Ask, "ASK", "read-only", AQUA);
        let build = segment(
            "mode-build",
            ComposerMode::Build,
            "BUILD",
            "workspace",
            LIME,
        );

        skin::panel()
            .flex_none()
            .h(px(46.))
            .px(px(10.))
            .flex()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.))
                    .gap(px(1.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .ui_font(cx)
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(ui::color(INK))
                                    .truncate()
                                    .child(name),
                            )
                            .when(is_graph_build, |this| {
                                this.child(
                                    div()
                                        .flex_none()
                                        .h(px(18.))
                                        .px(px(5.))
                                        .flex()
                                        .items_center()
                                        .rounded(px(3.))
                                        .bg(ui::color(INK))
                                        .text_color(ui::color(LIME))
                                        .mono(cx)
                                        .text_size(px(8.5))
                                        .font_weight(FontWeight::BOLD)
                                        .child(graph_build_badge(graph_build_active)),
                                )
                            }),
                    )
                    .child(
                        div()
                            .mono(cx)
                            .text_size(px(9.5))
                            .text_color(ui::color(INK).opacity(0.66))
                            .truncate()
                            .child(format!(
                                "{entry_count} entries · updated {updated} · dedicated history per chat"
                            )),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .child(skin::label("Next message"))
                    .child(ask)
                    .child(build),
            )
    }

    fn visible_live_run(&self) -> Option<&ActiveRun> {
        self.run.as_ref().filter(|run| {
            self.workspace.as_ref().is_some_and(|ws| {
                ws.path == run.workspace && ws.active_conv == Some(run.conversation)
            })
        })
    }

    fn sync_transcript_view(&self) -> usize {
        let ws = self.workspace.as_ref();
        let workspace_path = ws.map(|ws| ws.path.as_path());
        let conversation = ws.and_then(|ws| ws.active_conv);
        let history_key = history_key_for(ws);
        let live = self.visible_live_run();
        let live_key = live.map(live_structure);
        let live_segments = live.map(|run| run.segments.as_slice());
        let live_tail_len = live.map(live_tail_text_len);
        self.chat_render.sync_transcript(
            workspace_path,
            conversation,
            ws,
            history_key,
            live_key,
            live_segments,
            live_tail_len,
            &self.expanded,
        )
    }

    fn transcript_row_text_ref(&self, source: RowSource) -> Option<&str> {
        match source {
            RowSource::Stored(index) => self
                .workspace
                .as_ref()
                .and_then(|ws| ws.conversation.as_ref())
                .and_then(|conversation| conversation.entries.get(index))
                .map(|entry| entry.text.as_str()),
            RowSource::Pending(index) => self
                .workspace
                .as_ref()
                .and_then(|ws| ws.pending_for_active().get(index))
                .map(|entry| entry.text.as_str()),
            RowSource::LiveUser => self
                .visible_live_run()
                .map(|run| run.user_entry.text.as_str()),
            RowSource::LiveSegment(index) => self
                .visible_live_run()
                .and_then(|run| run.segments.get(index))
                .map(|segment| match segment {
                    LiveSegment::Text(text)
                    | LiveSegment::Tool(text)
                    | LiveSegment::Status(text)
                    | LiveSegment::Error(text) => text.as_str(),
                }),
            RowSource::PendingIndicator | RowSource::EmptyState => None,
        }
    }

    fn transcript_row_text_owned(&self, source: RowSource) -> Option<String> {
        self.transcript_row_text_ref(source).map(str::to_string)
    }

    fn transcript_row_generation(&self, source: RowSource) -> u64 {
        match source {
            RowSource::LiveUser | RowSource::LiveSegment(_) => {
                self.visible_live_run().map(|run| run.id).unwrap_or(0)
            }
            _ => 0,
        }
    }

    fn render_transcript_list_item(
        &self,
        index: usize,
        item_count: usize,
        weak: &WeakEntity<Self>,
        cx: &App,
    ) -> AnyElement {
        let Some(meta) = self.chat_render.transcript.borrow().meta_at(index) else {
            return div().into_any_element();
        };
        match meta.source {
            RowSource::EmptyState => {
                return div()
                    .w_full()
                    .min_w(px(0.))
                    .px(px(16.))
                    .pt(px(14.))
                    .pb(px(4.))
                    .child(self.render_transcript_empty_state(weak, cx))
                    .into_any_element();
            }
            RowSource::PendingIndicator => {
                let Some(run) = self.visible_live_run() else {
                    return div().into_any_element();
                };
                return div()
                    .w_full()
                    .min_w(px(0.))
                    .px(px(16.))
                    .pb(px(4.))
                    .child(self.render_pending_indicator(run, cx))
                    .into_any_element();
            }
            _ => {}
        }
        let text = self.transcript_row_text_ref(meta.source).unwrap_or("");
        let parsed = if meta.kind == EntryKind::Assistant {
            let generation = self.transcript_row_generation(meta.source);
            let mut cache = self.chat_render.transcript.borrow_mut();
            Some(cache.markdown.get_or_parse(meta.source, generation, text))
        } else {
            None
        };
        let content =
            self.render_transcript_row_content(&meta, text, parsed.as_deref(), index, weak, cx);
        div()
            .w_full()
            .min_w(px(0.))
            .px(px(16.))
            .when(index == 0, |this| this.pt(px(14.)))
            .when(index + 1 == item_count, |this| this.pb(px(4.)))
            .child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .when(meta.group_last, |this| {
                        this.pb(px(14.))
                            .mb(px(12.))
                            .border_b_1()
                            .border_color(ui::color_a(PAPER, 0.07))
                    })
                    .when(!meta.group_last, |this| this.pb(px(7.)))
                    .child(content),
            )
            .into_any_element()
    }

    fn render_transcript(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let item_count = self.sync_transcript_view();
        let weak = cx.entity().downgrade();
        let list_state = self.chat_render.transcript_list.clone();
        let list = list(list_state, {
            let weak = weak.clone();
            move |index, _window, cx| {
                let weak = weak.clone();
                weak.read_with(cx, |app, app_cx| {
                    app.render_transcript_list_item(index, item_count, &weak, app_cx)
                })
                .unwrap_or_else(|_| div().into_any_element())
            }
        })
        .flex_1()
        .min_h(px(0.))
        .w_full();

        skin::well()
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(list)
    }

    fn render_transcript_empty_state(&self, weak: &WeakEntity<Self>, cx: &App) -> AnyElement {
        let suggestions: [(&'static str, &'static str); 3] = [
            ("SUM", "Summarize this workspace"),
            ("MAP", "What are the main entry points?"),
            ("TIP", "Suggest a small first improvement"),
        ];
        let mut chips: Vec<AnyElement> = Vec::new();
        for (index, (tag, text)) in suggestions.into_iter().enumerate() {
            chips.push(
                div()
                    .id(("suggestion", index))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .h(px(28.))
                    .px(px(9.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(ui::color_a(PAPER, 0.16))
                    .bg(ui::color_a(PAPER, 0.05))
                    .cursor_pointer()
                    .hover(|style| {
                        style
                            .border_color(ui::color_a(AQUA, 0.7))
                            .bg(ui::color_a(AQUA, 0.10))
                    })
                    .on_click({
                        let weak = weak.clone();
                        move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                            let weak = weak.clone();
                            window.defer(cx, move |window, cx| {
                                if let Some(entity) = weak.upgrade() {
                                    entity.update(cx, |app, cx| {
                                        app.use_suggestion(text, window, cx);
                                    });
                                }
                            });
                        }
                    })
                    .child(
                        div()
                            .mono(cx)
                            .text_size(px(9.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(ui::color(AQUA))
                            .child(tag),
                    )
                    .child(
                        div()
                            .ui_font(cx)
                            .text_size(px(12.))
                            .text_color(ui::color(PAPER).opacity(0.92))
                            .child(text),
                    )
                    .into_any_element(),
            );
        }

        div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(10.))
            .py(px(78.))
            .px(px(16.))
            .child(ui::chip("NEW CONVERSATION", INK, AQUA, cx))
            .child(
                div()
                    .ui_font(cx)
                    .text_size(px(20.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(ui::color(PAPER))
                    .child(TRANSCRIPT_EMPTY_HEADING),
            )
            .child(
                div()
                    .max_w(px(520.))
                    .text_center()
                    .ui_font(cx)
                    .text_size(px(12.5))
                    .text_color(ui::color(MUTED).opacity(0.95))
                    .child("Ask a question in read-only Ask mode, switch to Build to let the agent edit this workspace, or design a graph and press “Build graph” to send its compiled brief here."),
            )
            .child(
                div()
                    .mt(px(4.))
                    .flex()
                    .flex_wrap()
                    .justify_center()
                    .gap(px(6.))
                    .children(chips),
            )
            .child(
                div()
                    .mt(px(2.))
                    .mono(cx)
                    .text_size(px(10.))
                    .text_color(ui::color(MUTED).opacity(0.8))
                    .child("Pick a starter above to fill the composer — nothing is sent until you press Send."),
            )
            .into_any_element()
    }

    fn copy_button(
        &self,
        id: (&'static str, usize),
        source: RowSource,
        weak: &WeakEntity<Self>,
        cx: &App,
    ) -> Stateful<Div> {
        div()
            .id(id)
            .flex_none()
            .h(px(20.))
            .px(px(6.))
            .flex()
            .items_center()
            .rounded(px(3.))
            .border_1()
            .border_color(ui::color_a(PAPER, 0.14))
            .text_color(ui::color_a(MUTED, 0.95))
            .mono(cx)
            .text_size(px(9.))
            .font_weight(FontWeight::BOLD)
            .cursor_pointer()
            .hover(|style| {
                style
                    .bg(ui::color_a(PAPER, 0.08))
                    .text_color(ui::color(PAPER))
            })
            .on_click({
                let weak = weak.clone();
                move |_: &ClickEvent, _window: &mut Window, cx: &mut App| {
                    let weak = weak.clone();
                    let _ = weak.update(cx, |app, cx| {
                        if let Some(text) = app.transcript_row_text_owned(source) {
                            app.copy_text(text, cx);
                        }
                    });
                }
            })
            .child("COPY")
    }

    fn render_transcript_row_content(
        &self,
        meta: &RowMeta,
        text: &str,
        markdown: Option<&ParsedEntry>,
        index: usize,
        weak: &WeakEntity<Self>,
        cx: &App,
    ) -> AnyElement {
        match meta.kind {
            EntryKind::User => self.render_user_row(meta, text, index, weak, cx),
            _ => self.render_non_user_row(meta, text, markdown, index, weak, cx),
        }
    }

    fn render_user_row(
        &self,
        meta: &RowMeta,
        text: &str,
        user_index: usize,
        weak: &WeakEntity<Self>,
        cx: &App,
    ) -> AnyElement {
        let source = meta.source;
        let mut col = div().flex().flex_col().gap(px(7.));
        let stamp = meta
            .timestamp_ms
            .map(|ms| format!(" · {}", relative_time(ms)))
            .unwrap_or_default();

        if let Some(entry) = split_action_entry(text) {
            let active_build = meta.in_flight;
            let expanded = self.expanded.contains(&user_index);
            let accent = if entry.build { LIME } else { AQUA };
            let toggle_label = if expanded {
                "HIDE ACTION PROMPT"
            } else {
                "SHOW ACTION PROMPT"
            };
            let toggle = div()
                .id(("action-toggle", user_index))
                .flex_none()
                .h(px(20.))
                .px(px(6.))
                .flex()
                .items_center()
                .gap(px(4.))
                .rounded(px(3.))
                .border_1()
                .border_color(ui::color_a(accent, 0.45))
                .bg(ui::color_a(accent, 0.10))
                .text_color(ui::color(accent))
                .mono(cx)
                .text_size(px(9.))
                .font_weight(FontWeight::BOLD)
                .cursor_pointer()
                .hover(|style| style.bg(ui::color_a(accent, 0.20)))
                .on_click({
                    let weak = weak.clone();
                    move |_: &ClickEvent, _window: &mut Window, cx: &mut App| {
                        let weak = weak.clone();
                        let _ = weak.update(cx, |app, cx| app.toggle_brief(user_index, cx));
                    }
                })
                .child(toggle_label);

            let mut header = div()
                .flex()
                .items_center()
                .gap(px(7.))
                .flex_none()
                .child(ui::chip(
                    if entry.build {
                        "ACTION BUILD"
                    } else {
                        "ACTION · ASK"
                    },
                    INK,
                    accent,
                    cx,
                ));
            if entry.build {
                header = header.child(
                    div()
                        .mono(cx)
                        .text_size(px(9.5))
                        .text_color(ui::color(LIME).opacity(if active_build { 0.9 } else { 0.74 }))
                        .flex_none()
                        .child(if active_build {
                            GRAPH_BUILD_ACTIVE_LABEL
                        } else {
                            GRAPH_BUILD_HISTORICAL_LABEL
                        }),
                );
            } else {
                header = header.child(
                    div()
                        .mono(cx)
                        .text_size(px(9.5))
                        .text_color(ui::color(AQUA).opacity(0.85))
                        .flex_none()
                        .child("READ-ONLY WORKFLOW RUN"),
                );
            }
            if !stamp.is_empty() {
                header = header.child(
                    div()
                        .mono(cx)
                        .text_size(px(9.5))
                        .text_color(ui::color(MUTED))
                        .flex_none()
                        .child(stamp.clone()),
                );
            }
            header = header
                .child(div().flex_1())
                .child(toggle)
                .child(self.copy_button(("copy", user_index), source, weak, cx));

            col = col.child(header).child(
                div()
                    .pl(px(2.))
                    .ui_font(cx)
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(ui::color(PAPER))
                    .child(entry.summary.to_string()),
            );

            if entry.build && !active_build {
                col = col.child(
                    div()
                        .pl(px(2.))
                        .ui_font(cx)
                        .text_size(px(11.))
                        .line_height(px(16.))
                        .text_color(ui::color(MUTED).opacity(0.95))
                        .child(GRAPH_BUILD_HISTORICAL_NOTE),
                );
            }

            if expanded {
                col = col.child(
                    div()
                        .rounded(px(5.))
                        .border_1()
                        .border_color(ui::color_a(PAPER, 0.12))
                        .bg(ui::color_a(DEEP, 0.72))
                        .px(px(10.))
                        .py(px(8.))
                        .child(
                            div()
                                .mono(cx)
                                .text_size(px(11.))
                                .line_height(px(17.))
                                .text_color(ui::color(PAPER).opacity(0.9))
                                .child(if entry.task.trim().is_empty() {
                                    "(empty action prompt)".to_string()
                                } else {
                                    entry.task.to_string()
                                }),
                        ),
                );
            }
        } else if let Some((summary, brief)) = split_graph_build(text) {
            let active_build = meta.in_flight;
            let expanded = self.expanded.contains(&user_index);
            let toggle = div()
                .id(("brief-toggle", user_index))
                .flex_none()
                .h(px(20.))
                .px(px(6.))
                .flex()
                .items_center()
                .gap(px(4.))
                .rounded(px(3.))
                .border_1()
                .border_color(ui::color_a(LIME, 0.45))
                .bg(ui::color_a(LIME, 0.10))
                .text_color(ui::color(LIME))
                .mono(cx)
                .text_size(px(9.))
                .font_weight(FontWeight::BOLD)
                .cursor_pointer()
                .hover(|style| style.bg(ui::color_a(LIME, 0.20)))
                .on_click({
                    let weak = weak.clone();
                    move |_: &ClickEvent, _window: &mut Window, cx: &mut App| {
                        let weak = weak.clone();
                        let _ = weak.update(cx, |app, cx| app.toggle_brief(user_index, cx));
                    }
                })
                .child(if expanded {
                    "HIDE COMPILED BRIEF"
                } else {
                    "SHOW COMPILED BRIEF"
                });

            let mut header = div()
                .flex()
                .items_center()
                .gap(px(7.))
                .flex_none()
                .child(ui::chip("GRAPH BUILD", INK, LIME, cx))
                .child(
                    div()
                        .mono(cx)
                        .text_size(px(9.5))
                        .text_color(ui::color(LIME).opacity(if active_build { 0.9 } else { 0.74 }))
                        .flex_none()
                        .child(if active_build {
                            GRAPH_BUILD_ACTIVE_LABEL
                        } else {
                            GRAPH_BUILD_HISTORICAL_LABEL
                        }),
                );
            if !stamp.is_empty() {
                header = header.child(
                    div()
                        .mono(cx)
                        .text_size(px(9.5))
                        .text_color(ui::color(MUTED))
                        .flex_none()
                        .child(stamp.clone()),
                );
            }
            header = header
                .child(div().flex_1())
                .child(toggle)
                .child(self.copy_button(("copy", user_index), source, weak, cx));

            col = col.child(header).child(
                div()
                    .pl(px(2.))
                    .ui_font(cx)
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(ui::color(PAPER))
                    .child(summary.to_string()),
            );

            if !active_build {
                col = col.child(
                    div()
                        .pl(px(2.))
                        .ui_font(cx)
                        .text_size(px(11.))
                        .line_height(px(16.))
                        .text_color(ui::color(MUTED).opacity(0.95))
                        .child(GRAPH_BUILD_HISTORICAL_NOTE),
                );
            }

            if expanded {
                col = col.child(
                    div()
                        .rounded(px(5.))
                        .border_1()
                        .border_color(ui::color_a(PAPER, 0.12))
                        .bg(ui::color_a(DEEP, 0.72))
                        .px(px(10.))
                        .py(px(8.))
                        .child(
                            div()
                                .mono(cx)
                                .text_size(px(11.))
                                .line_height(px(17.))
                                .text_color(ui::color(PAPER).opacity(0.9))
                                .child(if brief.trim().is_empty() {
                                    "(empty brief)".to_string()
                                } else {
                                    brief.to_string()
                                }),
                        ),
                );
            }
        } else {
            let mut header = div()
                .flex()
                .items_center()
                .gap(px(7.))
                .flex_none()
                .child(ui::chip("YOU", INK, AQUA, cx));
            if !stamp.is_empty() {
                header = header.child(
                    div()
                        .mono(cx)
                        .text_size(px(9.5))
                        .text_color(ui::color(MUTED))
                        .child(stamp),
                );
            }
            header = header.child(div().flex_1()).child(self.copy_button(
                ("copy", user_index),
                source,
                weak,
                cx,
            ));
            col = col.child(header).child(
                div()
                    .pl(px(2.))
                    .ui_font(cx)
                    .text_size(px(13.))
                    .line_height(px(20.))
                    .text_color(ui::color(PAPER))
                    .child(text.to_string()),
            );
        }
        col.into_any_element()
    }

    fn render_non_user_row(
        &self,
        meta: &RowMeta,
        text: &str,
        markdown: Option<&ParsedEntry>,
        index: usize,
        weak: &WeakEntity<Self>,
        cx: &App,
    ) -> AnyElement {
        match meta.kind {
            EntryKind::Assistant => {
                let mut header = div()
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .flex_none()
                    .child(ui::chip("AERO", INK, VIOLET, cx));
                if let Some(ms) = meta.timestamp_ms {
                    header = header.child(
                        div()
                            .mono(cx)
                            .text_size(px(9.5))
                            .text_color(ui::color(MUTED))
                            .child(relative_time(ms)),
                    );
                }
                header = header.child(div().flex_1()).child(self.copy_button(
                    ("copy", index),
                    meta.source,
                    weak,
                    cx,
                ));
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .child(header)
                    .child(render_transcript_markdown(markdown, text, cx))
                    .into_any_element()
            }
            EntryKind::Tool => {
                let (label, color) = if meta.is_status {
                    ("STATUS", MUTED)
                } else {
                    ("TOOL", LIME)
                };
                div()
                    .flex()
                    .items_start()
                    .gap(px(8.))
                    .pl(px(8.))
                    .py(px(2.))
                    .border_l_2()
                    .border_color(ui::color_a(color, 0.55))
                    .child(
                        div()
                            .flex_none()
                            .w(px(36.))
                            .pt(px(2.))
                            .mono(cx)
                            .text_size(px(9.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(ui::color(color))
                            .child(label),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .mono(cx)
                            .text_size(px(11.))
                            .line_height(px(17.))
                            .text_color(if meta.is_status {
                                ui::color(MUTED)
                            } else {
                                ui::color(PAPER).opacity(0.84)
                            })
                            .when(meta.is_status, |this| this.italic())
                            .child(text.to_string()),
                    )
                    .into_any_element()
            }
            EntryKind::Error => div()
                .flex()
                .flex_col()
                .gap(px(5.))
                .rounded(px(5.))
                .border_1()
                .border_color(ui::color_a(DANGER, 0.55))
                .bg(ui::color_a(DANGER, 0.09))
                .px(px(10.))
                .py(px(8.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(7.))
                        .child(ui::chip("ERROR", PAPER, 0xC24A42, cx))
                        .child(div().flex_1())
                        .child(self.copy_button(("copy", index), meta.source, weak, cx)),
                )
                .child(
                    div()
                        .ui_font(cx)
                        .text_size(px(12.5))
                        .line_height(px(19.))
                        .text_color(ui::color(PAPER))
                        .child(text.to_string()),
                )
                .into_any_element(),
            EntryKind::User => div().into_any_element(),
        }
    }

    fn render_pending_indicator(&self, run: &ActiveRun, cx: &App) -> AnyElement {
        let mut dots: Vec<AnyElement> = Vec::new();
        for phase in 0..3usize {
            let offset = phase as f32 / 3.0;
            dots.push(
                div()
                    .flex_none()
                    .child(ui::dot(LIME, px(6.), true))
                    .with_animation(
                        ("pending-dot", phase),
                        Animation::new(std::time::Duration::from_millis(1050)).repeat(),
                        move |element, delta| {
                            let t = (delta + offset) % 1.0;
                            let pulse = (t * std::f32::consts::PI).sin().max(0.0);
                            element.opacity(0.25 + 0.75 * pulse)
                        },
                    )
                    .into_any_element(),
            );
        }

        let label = if run.graph_build {
            "Building graph"
        } else if run.action.is_some() {
            "Running action"
        } else {
            "Working"
        };
        let activity = run.live_activity().to_string();

        div()
            .flex()
            .items_center()
            .gap(px(8.))
            .pb(px(6.))
            .child(div().flex().items_center().gap(px(3.)).children(dots))
            .child(
                div()
                    .mono(cx)
                    .text_size(px(10.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(ui::color(LIME))
                    .flex_none()
                    .child(format!("{label} · {}s", run.elapsed_secs())),
            )
            .child(ui::dot(MUTED, px(3.), false))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .mono(cx)
                    .text_size(px(10.5))
                    .text_color(ui::color(MUTED))
                    .child(activity),
            )
            .child(
                div()
                    .flex_none()
                    .mono(cx)
                    .text_size(px(9.5))
                    .text_color(ui::color(MUTED).opacity(0.8))
                    .child("Stop cancels safely"),
            )
            .into_any_element()
    }

    fn render_composer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.is_running();
        let has_workspace = self.workspace.is_some();
        let input_value = self.prompt_input.read(cx).value().to_string();
        let input_empty = input_value.is_empty();
        let has_text = !input_value.trim().is_empty();
        let model_ready = !self.model.id.trim().is_empty();
        let can_send = has_workspace && !running && has_text && model_ready;
        let focused = self.prompt_focused;
        let modifier = if cfg!(target_os = "macos") {
            "Cmd"
        } else {
            "Ctrl"
        };
        let mode = self
            .run
            .as_ref()
            .map(|run| run.mode)
            .unwrap_or(self.composer_mode);
        let graph_build_history = self
            .workspace
            .as_ref()
            .and_then(|ws| ws.conversation.as_ref())
            .is_some_and(|conversation| {
                has_build_history(&conversation.name, &conversation.entries)
            });
        let mode_hint = if mode == ComposerMode::Ask && graph_build_history {
            "Next message only: Ask is read-only; the build above already ran with edit access."
        } else {
            mode.hint()
        };

        let disabled_send = if !has_workspace {
            "Choose a workspace first"
        } else if !model_ready {
            "Choose a model first"
        } else if !has_text && !running {
            "Type a message to send"
        } else {
            ""
        };

        let status_line: AnyElement = if running {
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(ui::dot(LIME, px(6.), true))
                .child(
                    div()
                        .mono(cx)
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(ui::color(LIME))
                        .child(format!(
                            "{} is replying…",
                            model_display_label(&self.model)
                        )),
                )
                .child(
                    div()
                        .mono(cx)
                        .text_size(px(9.5))
                        .text_color(ui::color(MUTED))
                        .truncate()
                        .child("Chat, workspace and model are locked until the run ends or you press Stop."),
                )
                .into_any_element()
        } else if !disabled_send.is_empty() {
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(ui::dot(AMBER, px(6.), true))
                .child(
                    div()
                        .ui_font(cx)
                        .text_size(px(11.))
                        .text_color(ui::color(AMBER))
                        .child(disabled_send),
                )
                .child(
                    div()
                        .mono(cx)
                        .text_size(px(9.5))
                        .text_color(ui::color(MUTED))
                        .truncate()
                        .child(mode_hint),
                )
                .into_any_element()
        } else {
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(ui::kbd(format!("{modifier}+Enter"), cx))
                .child(
                    div()
                        .ui_font(cx)
                        .text_size(px(10.5))
                        .text_color(ui::color(MUTED))
                        .flex_none()
                        .child("send"),
                )
                .child(ui::dot(MUTED, px(3.), false))
                .child(
                    div()
                        .ui_font(cx)
                        .text_size(px(10.5))
                        .text_color(ui::color(MUTED))
                        .flex_none()
                        .child("Enter = new line"),
                )
                .child(ui::dot(MUTED, px(3.), false))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .ui_font(cx)
                        .text_size(px(10.5))
                        .text_color(ui::color(MUTED))
                        .child(mode_hint),
                )
                .into_any_element()
        };

        let send_button = skin::button("chat-send", "Send ▸", Tone::Aqua)
            .unavailable(!can_send)
            .when(can_send, |this| {
                this.on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.send_prompt(window, cx);
                }))
            });

        let stop_button = skin::button("chat-stop", "■ Stop", Tone::Danger).on_click(cx.listener(
            |this, event: &ClickEvent, _window, cx| {
                if accepts_stop_click(event) {
                    this.stop_run(cx);
                }
            },
        ));

        let input_frame = div()
            .flex()
            .flex_col()
            .px(px(10.))
            .py(px(8.))
            .gap(px(4.))
            .child(
                div()
                    .relative()
                    .w_full()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    // Draw our own placeholder behind the transparent input so
                    // it stays legible at rest and after programmatic clears.
                    .when(input_empty, |this| {
                        this.child(
                            div()
                                .absolute()
                                .top(px(8.))
                                .left(px(12.))
                                .right(px(12.))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .ui_font(cx)
                                .text_size(px(14.))
                                .line_height(px(17.5))
                                .text_color(ui::color(MUTED))
                                .child(COMPOSER_PLACEHOLDER),
                        )
                    })
                    .child(ui::lcd_input(&self.prompt_input)),
            )
            .when(focused, |this| {
                this.border_color(ui::color_a(AQUA, 0.75))
                    .shadow(vec![BoxShadow {
                        color: ui::color_a(AQUA, 0.22),
                        offset: point(px(0.), px(0.)),
                        blur_radius: px(8.),
                        spread_radius: px(0.),
                    }])
            });

        skin::well()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(7.))
            .p(px(8.))
            .child(
                input_frame
                    .rounded(px(5.))
                    .border_1()
                    .when(!focused, |this| this.border_color(ui::color_a(EDGE, 0.85)))
                    .bg(ui::color(0x0A1B24))
                    .text_color(ui::color(PAPER)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .min_h(px(28.))
                    .child(div().flex_1().min_w(px(0.)).child(status_line))
                    .when(running, |this| this.child(stop_button))
                    .child(send_button),
            )
    }

    // -- Transcript interactions -------------------------------------------

    pub(super) fn copy_text(&mut self, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.success("Copied to clipboard.", cx);
    }

    pub(super) fn toggle_brief(&mut self, index: usize, cx: &mut Context<Self>) {
        if !self.expanded.remove(&index) {
            self.expanded.insert(index);
        }
        cx.notify();
    }

    pub(super) fn use_suggestion(
        &mut self,
        text: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.prompt_input.clone();
        input.update(cx, |input, cx| {
            input.set_value(text, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub(super) fn focus_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace.is_none() || self.modal.is_some() {
            return;
        }
        let input = self.prompt_input.clone();
        input.update(cx, |input, cx| input.focus(window, cx));
    }

    // -- Composer mode & sending -------------------------------------------

    pub(super) fn set_composer_mode(
        &mut self,
        mode: ComposerMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_dictating() {
            self.info("Close Dictate before changing composer mode.", cx);
            return;
        }
        if self.is_selecting() {
            self.info(
                "Close the captured region before changing composer mode.",
                cx,
            );
            return;
        }
        if self.is_action_busy() {
            self.info("Close the action before changing composer mode.", cx);
            return;
        }
        if self.is_running() {
            self.info(
                "Stop the current reply before changing between Ask and Build mode.",
                cx,
            );
            return;
        }
        if self.composer_mode != mode {
            self.composer_mode = mode;
        }
        self.focus_prompt(window, cx);
        cx.notify();
    }

    pub(super) fn send_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal.is_some() || self.view != MainView::Tab(Tab::Chat) {
            return;
        }
        if self.rail_dialog_open(cx) {
            self.info(
                "Close the open canvas or action dialog before sending a message.",
                cx,
            );
            return;
        }
        if self.is_dictating() {
            self.info("Close Dictate before sending a message.", cx);
            return;
        }
        if self.is_selecting() {
            self.info("Close the captured region before sending a message.", cx);
            return;
        }
        if self.is_action_busy() {
            self.info("Close the action before sending a message.", cx);
            return;
        }
        if let Some(block) =
            transition_prompt_block(self.is_transition_busy(), self.is_canvas_op_busy())
        {
            self.info(
                match block {
                    TransitionPromptBlock::WorkspaceOrGraph => {
                        "A workspace or graph change is still in progress — try again in a moment."
                    }
                    TransitionPromptBlock::CanvasOp => {
                        "Wait for the current canvas operation to finish before sending a message."
                    }
                },
                cx,
            );
            return;
        }
        if self.is_running() {
            self.info(
                "A reply is still in progress. Press Stop to cancel it first.",
                cx,
            );
            return;
        }
        if self.chat_nav_pending.is_some() {
            self.info(
                "A chat change is still in progress — try again in a moment.",
                cx,
            );
            return;
        }
        if self.memory_save.is_some() {
            self.info(
                "Workspace memory is still being saved — try again in a moment.",
                cx,
            );
            return;
        }
        if self.chat_write.is_some() {
            self.info(
                "The previous reply is still being saved — try again in a moment.",
                cx,
            );
            return;
        }
        if self.store.is_none() {
            self.error(
                "Local storage is unavailable, so the message wasn't sent.",
                cx,
            );
            return;
        }
        if self.workspace.is_none() {
            self.info("Choose a workspace folder before sending a message.", cx);
            return;
        }
        if self.model.id.trim().is_empty() {
            self.model_attention = true;
            if self.model_discovering {
                self.info(
                    "Still looking for your Pi models — try again in a moment, or click the model chip to choose one.",
                    cx,
                );
            } else {
                self.info("Choose a model before sending a message.", cx);
            }
            return;
        }
        let prompt = self.prompt_input.read(cx).value().trim().to_string();
        if prompt.is_empty() {
            return;
        }
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        if ws.active_conv.is_none() {
            self.error("No chat is open. Start a new chat and try again.", cx);
            return;
        }
        let ws_path = ws.path.clone();
        let limits = self
            .store
            .as_ref()
            .map(Store::conversation_limits)
            .unwrap_or_default();
        if !prompt_fits_turn_storage(&prompt, limits) {
            self.error(
                format!(
                    "This message is too large to store safely in a local chat (the {} MiB storage budget includes JSON escaping and chat metadata). Nothing was sent; your draft is still in the composer.",
                    (limits.max_bytes / (1024 * 1024)).max(1)
                ),
                cx,
            );
            self.focus_prompt(window, cx);
            return;
        }
        if let Err(err) = self.flush_pending(cx) {
            self.error(
                format!(
                    "The previous reply still couldn't be saved ({err}), so this message was not sent. Your draft is still in the composer."
                ),
                cx,
            );
            return;
        }
        // flush_pending may have rotated this chat to a continuation. Re-read
        // the active conversation before Build confirmation or Ask dispatch,
        // while keeping the original workspace stale guard and draft intact.
        let conv_id = match rebind_active_conversation(self.workspace.as_ref(), &ws_path) {
            Ok(id) => id,
            Err(err) => {
                self.error(err, cx);
                self.focus_prompt(window, cx);
                return;
            }
        };
        let ws_name = self
            .workspace
            .as_ref()
            .map(|ws| ws.name.clone())
            .unwrap_or_default();

        if self.composer_mode == ComposerMode::Build {
            // Workspace Build is never implicit: confirm the actual folder,
            // model and command/file access before anything is dispatched.
            let conversation_id = conv_id;
            let pending = ConfirmKind::BuildSend {
                workspace: ws_path,
                workspace_name: ws_name,
                conversation: conversation_id,
                prompt,
                model_label: model_display_label(&self.model),
                source_label: source_title(&self.model.source).to_string(),
                tools_note: super::graph_tab::build_tools_note(&self.model.source).to_string(),
            };
            self.modal_sub = None;
            self.modal = Some(Modal::Confirm(ConfirmDialog { kind: pending }));
            self.workspace_menu_open = false;
            self.focus_handle.focus(window);
            cx.notify();
            return;
        }

        // Ask mode is read-only and sends directly.
        self.dispatch_prompt(ws_path, conv_id, prompt, ComposerMode::Ask, window, cx);
    }

    /// Build the real context and dispatch a chat message. Runs only after all
    /// validation and any required Build confirmation succeeded. The composer
    /// text is cleared only once the run has actually started.
    pub(super) fn dispatch_prompt(
        &mut self,
        ws_path: PathBuf,
        mut conv_id: ConversationId,
        prompt: String,
        mode: ComposerMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.modal.is_some() {
            self.error(
                "A dialog is open, so the message wasn't sent. Your draft is still in the composer.",
                cx,
            );
            self.focus_prompt(window, cx);
            return;
        }
        if self.is_dictating() {
            self.error(
                "Dictate is open, so the message wasn't sent. Your draft is still in the composer.",
                cx,
            );
            return;
        }
        if self.is_selecting() {
            self.error(
                "A captured region is open, so the message wasn't sent. Your draft is still in the composer.",
                cx,
            );
            return;
        }
        if self.is_action_busy() {
            self.error(
                "An action is open or being prepared, so the message wasn't sent. Your draft is still in the composer.",
                cx,
            );
            return;
        }
        if let Some(block) =
            transition_prompt_block(self.is_transition_busy(), self.is_canvas_op_busy())
        {
            let reason = match block {
                TransitionPromptBlock::WorkspaceOrGraph => {
                    "A workspace or graph change is still in progress"
                }
                TransitionPromptBlock::CanvasOp => "A canvas operation is still in progress",
            };
            self.error(
                format!(
                    "{reason}, so the message wasn't sent. Your draft is still in the composer."
                ),
                cx,
            );
            self.focus_prompt(window, cx);
            return;
        }
        if self.is_running() {
            self.error(
                "A reply is already in progress, so the message wasn't sent. Your draft is still in the composer.",
                cx,
            );
            return;
        }
        if self.chat_nav_pending.is_some() {
            self.error(
                "A chat change is still in progress, so the message wasn't sent. Your draft is still in the composer.",
                cx,
            );
            self.focus_prompt(window, cx);
            return;
        }
        if self.memory_save.is_some() {
            self.error(
                "Workspace memory is still being saved, so the message wasn't sent. Your draft is still in the composer.",
                cx,
            );
            self.focus_prompt(window, cx);
            return;
        }
        if self.chat_write.is_some() {
            self.error(
                "The previous reply is still being saved, so the message wasn't sent. Your draft is still in the composer.",
                cx,
            );
            self.focus_prompt(window, cx);
            return;
        }
        if self.store.is_none() {
            self.error(
                "Local storage is unavailable, so the message wasn't sent.",
                cx,
            );
            return;
        }
        let Some(ws) = self.workspace.as_ref() else {
            self.error("No workspace is open, so the message wasn't sent.", cx);
            return;
        };
        if ws.path != ws_path {
            self.error(
                "The workspace changed, so the message wasn't sent. Your draft is still in the composer.",
                cx,
            );
            self.focus_prompt(window, cx);
            return;
        }
        if ws.active_conv != Some(conv_id) {
            self.error(
                "The chat changed, so the message wasn't sent. Your draft is still in the composer.",
                cx,
            );
            self.focus_prompt(window, cx);
            return;
        }
        if self.model.id.trim().is_empty() {
            self.model_attention = true;
            self.error(
                "Choose a model before sending a message. Your draft is still in the composer.",
                cx,
            );
            self.focus_prompt(window, cx);
            return;
        }
        if let Err(err) = self.flush_pending(cx) {
            self.error(
                format!(
                    "The previous reply still couldn't be saved ({err}), so this message was not sent. Your draft is still in the composer."
                ),
                cx,
            );
            self.focus_prompt(window, cx);
            return;
        }
        // The flush may have continued this chat into a new conversation id.
        // Rebind to the current active chat after the successful flush while
        // preserving the workspace stale guard and the composer draft.
        match rebind_active_conversation(self.workspace.as_ref(), &ws_path) {
            Ok(rebound) => conv_id = rebound,
            Err(err) => {
                self.error(err, cx);
                self.focus_prompt(window, cx);
                return;
            }
        }
        let limits = self
            .store
            .as_ref()
            .map(Store::conversation_limits)
            .unwrap_or_default();
        if !prompt_fits_turn_storage(&prompt, limits) {
            self.error(
                format!(
                    "This message is too large to store safely in a local chat (the {} MiB storage budget includes JSON escaping and chat metadata). Nothing was sent; your draft is still in the composer.",
                    (limits.max_bytes / (1024 * 1024)).max(1)
                ),
                cx,
            );
            self.focus_prompt(window, cx);
            return;
        }

        // Context = guidance + saved workspace memory + compacted history of
        // this chat only + the new prompt in full. Use the already-loaded
        // in-memory transcript instead of re-reading a potentially huge chat
        // file on the UI thread; the same AgentContext/ContextLimits compaction
        // is applied.
        let context = {
            let Some(ws) = self.workspace.as_ref() else {
                self.error(
                    "No workspace is open, so the message wasn't sent. Your draft is still in the composer.",
                    cx,
                );
                self.focus_prompt(window, cx);
                return;
            };
            if ws.path != ws_path {
                self.error(
                    "The workspace changed, so the message wasn't sent. Your draft is still in the composer.",
                    cx,
                );
                self.focus_prompt(window, cx);
                return;
            }
            if ws.active_conv != Some(conv_id) {
                self.error(
                    "The chat changed, so the message wasn't sent. Your draft is still in the composer.",
                    cx,
                );
                self.focus_prompt(window, cx);
                return;
            }
            let Some(conversation) = ws
                .conversation
                .as_ref()
                .filter(|conversation| conversation.id == conv_id)
            else {
                self.error(
                    "Couldn't prepare the request: the open chat isn't loaded. Nothing was sent and your draft is still in the composer.",
                    cx,
                );
                self.focus_prompt(window, cx);
                return;
            };
            AgentContext::build(
                self.guidance.as_deref().unwrap_or(""),
                &ws.memory,
                &conversation.entries,
                &prompt,
                &ContextLimits::default(),
            )
        };
        let request = agent::Request {
            model: self.model.clone(),
            workspace: ws_path,
            prompt: context.render(),
            images: Vec::new(),
            access: mode.access(),
            local: self.local.clone(),
        };

        // Start the run first; only clear the composer once dispatch succeeded
        // so a refused send preserves the draft for recovery.
        let user_entry = TranscriptEntry::user(prompt);
        if let Err(err) = self.launch_run(request, conv_id, user_entry, mode, false, None, cx) {
            self.error(err, cx);
            self.focus_prompt(window, cx);
            return;
        }
        let input = self.prompt_input.clone();
        input.update(cx, |input, cx| input.set_value("", window, cx));
        self.focus_prompt(window, cx);
    }

    // -- Chat CRUD ---------------------------------------------------------

    pub(super) fn new_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal.is_some() {
            return;
        }
        if self.chat_nav_pending.is_some() {
            self.info(
                "A chat change is still in progress — try again in a moment.",
                cx,
            );
            return;
        }
        if self.chat_write.is_some() {
            self.info(
                "The previous reply is still being saved — try again in a moment.",
                cx,
            );
            return;
        }
        if self.rail_dialog_open(cx) {
            self.info(
                "Close the open canvas or action dialog before starting a new chat.",
                cx,
            );
            return;
        }
        if self.is_dictating() {
            self.info("Close Dictate before starting a new chat.", cx);
            return;
        }
        if self.is_selecting() {
            self.info("Close the captured region before starting a new chat.", cx);
            return;
        }
        if self.is_action_busy() {
            self.info("Close the action before starting a new chat.", cx);
            return;
        }
        if self.is_running() {
            self.info("Stop the current reply before starting a new chat.", cx);
            return;
        }
        let Some(store) = self.store.clone() else {
            return;
        };
        let Some(ws) = self.workspace.as_ref() else {
            self.info("Choose a workspace folder to start chatting.", cx);
            return;
        };
        let ws_path = ws.path.clone();
        let existing = ws.convs.clone();
        if let Err(err) = self.flush_pending(cx) {
            self.error(
                format!(
                    "The latest reply in the current chat still couldn't be saved ({err}), so a new chat was not started."
                ),
                cx,
            );
            return;
        }
        let name = persist::next_chat_name(&existing);
        let (seq, outcome_cell) = self.begin_chat_navigation(&ws_path, ChatNavKind::New);
        let task_workspace = ws_path.clone();
        let slot = outcome_cell.clone();
        let background = cx.background_spawn(async move {
            let result = store
                .create_conversation_with_warning(&task_workspace, &name)
                .map_err(|err| format!("{err:#}"));
            publish_chat_nav_outcome(&slot, ChatNavOutcome::New(result.clone()));
            result
        });
        cx.spawn_in(window, async move |weak, cx| {
            let _ = background.await;
            let _ = weak.update_in(cx, |app, window, cx| {
                app.finish_chat_navigation(
                    seq,
                    ws_path,
                    ChatNavKind::New,
                    outcome_cell,
                    Some(window),
                    cx,
                )
            });
        })
        .detach();
        cx.notify();
    }

    fn finish_chat_navigation(
        &mut self,
        seq: u64,
        workspace: PathBuf,
        kind: ChatNavKind,
        outcome_cell: ChatNavOutcomeCell,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let current = self.chat_nav_pending.as_ref().is_some_and(|pending| {
            pending.seq == seq && pending.workspace == workspace && pending.kind == kind
        });
        if !current {
            // If close/quit already applied this outcome, the cell is empty and
            // there is nothing left to do. Otherwise a superseded New create is
            // removed so no empty orphan chat appears later.
            if let Some(ChatNavOutcome::New(Ok((conversation, _)))) =
                take_chat_nav_outcome(&outcome_cell)
            {
                self.discard_orphan_chat(workspace, conversation.id, cx);
            }
            return;
        }
        self.chat_nav_pending = None;
        let Some(outcome) = take_chat_nav_outcome(&outcome_cell) else {
            return;
        };
        self.apply_chat_navigation_outcome(workspace, kind, outcome, window, cx);
    }

    /// Await any in-flight chat navigation at a synchronous close/quit
    /// boundary and apply its real outcome exactly once, even if close later
    /// fails and the app stays open. The background job never touches GPUI, so
    /// waiting on its shared outcome cannot deadlock the UI thread.
    pub(super) fn settle_chat_navigation_for_exit(&mut self, cx: &mut Context<Self>) {
        let Some(pending) = self.chat_nav_pending.take() else {
            return;
        };
        let Some(outcome) = wait_chat_nav_outcome(&pending.outcome) else {
            return;
        };
        self.apply_chat_navigation_outcome(pending.workspace, pending.kind, outcome, None, cx);
    }

    fn apply_chat_navigation_outcome(
        &mut self,
        workspace: PathBuf,
        kind: ChatNavKind,
        outcome: ChatNavOutcome,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        match (kind, outcome) {
            (ChatNavKind::New, ChatNavOutcome::New(result)) => {
                self.apply_new_chat_outcome(workspace, result, window, cx);
            }
            (ChatNavKind::Switch(id), ChatNavOutcome::Switch(result)) => {
                self.apply_switch_chat_outcome(workspace, id, result, window, cx);
            }
            (
                ChatNavKind::Delete(id),
                ChatNavOutcome::Delete {
                    removed_name,
                    result,
                },
            ) => {
                self.apply_delete_chat_outcome(workspace, id, removed_name, result, window, cx);
            }
            _ => {}
        }
    }

    fn focus_prompt_if_window(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if let Some(window) = window {
            self.focus_prompt(window, cx);
        }
    }

    fn apply_new_chat_outcome(
        &mut self,
        workspace: PathBuf,
        result: Result<(Conversation, Option<String>), String>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self
            .workspace
            .as_ref()
            .is_none_or(|ws| ws.path != workspace)
        {
            if let Ok((conversation, _warning)) = result {
                self.discard_orphan_chat(workspace, conversation.id, cx);
            }
            cx.notify();
            return;
        }
        match result {
            Ok((conversation, warning)) => {
                if let Some(ws) = self.workspace.as_mut() {
                    ws.activate_conversation(conversation);
                }
                // A new chat always starts in read-only Ask mode.
                self.composer_mode = ComposerMode::Ask;
                self.expanded.clear();
                self.workspace_menu_open = false;
                self.view = MainView::Tab(Tab::Chat);
                self.chat_render.scroll_transcript_to_bottom();
                self.focus_prompt_if_window(window, cx);
                if let Some(warning) = warning {
                    self.error(
                        format!(
                            "The new chat was created, but the folder couldn't be synced: {warning}. It is already committed; do not retry creating it."
                        ),
                        cx,
                    );
                }
                cx.notify();
            }
            Err(err) => {
                self.error(format!("Couldn't start a new chat: {err}"), cx);
                cx.notify();
            }
        }
    }

    /// A completed background create that lost its identity guard (workspace
    /// switch, close, or newer navigation) is removed so no empty orphan chat
    /// appears later. Best effort and off the UI thread.
    fn discard_orphan_chat(
        &mut self,
        workspace: PathBuf,
        id: ConversationId,
        cx: &mut Context<Self>,
    ) {
        let Some(store) = self.store.clone() else {
            return;
        };
        cx.background_spawn(async move {
            let _ = store.delete_conversation(&workspace, id);
        })
        .detach();
    }

    pub(super) fn switch_chat(
        &mut self,
        id: ConversationId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.chat_nav_pending.is_some() {
            self.info(
                "A chat change is still in progress — try again in a moment.",
                cx,
            );
            return;
        }
        if self.chat_write.is_some() {
            self.info(
                "The previous reply is still being saved — try again in a moment.",
                cx,
            );
            return;
        }
        if self.rail_dialog_open(cx) {
            self.info(
                "Close the open canvas or action dialog before switching chats.",
                cx,
            );
            return;
        }
        if self.is_dictating() {
            self.info("Close Dictate before switching chats.", cx);
            return;
        }
        if self.is_selecting() {
            self.info("Close the captured region before switching chats.", cx);
            return;
        }
        if self.is_action_busy() {
            self.info("Close the action before switching chats.", cx);
            return;
        }
        if self.is_running() {
            self.info("Stop the current reply before switching chats.", cx);
            return;
        }
        let Some(store) = self.store.clone() else {
            return;
        };
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        if ws.active_conv == Some(id) {
            self.view = MainView::Tab(Tab::Chat);
            self.focus_prompt(window, cx);
            cx.notify();
            return;
        }
        if let Err(err) = self.flush_pending(cx) {
            self.error(
                format!(
                    "The latest reply in the current chat still couldn't be saved ({err}), so the chat was not switched."
                ),
                cx,
            );
            return;
        }
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        let ws_path = ws.path.clone();
        let (seq, outcome_cell) = self.begin_chat_navigation(&ws_path, ChatNavKind::Switch(id));
        let task_workspace = ws_path.clone();
        let slot = outcome_cell.clone();
        let background = cx.background_spawn(async move {
            let result = store
                .open_conversation(&task_workspace, id)
                .map_err(|err| format!("{err:#}"));
            publish_chat_nav_outcome(&slot, ChatNavOutcome::Switch(result.clone()));
            result
        });
        cx.spawn_in(window, async move |weak, cx| {
            let _ = background.await;
            let _ = weak.update_in(cx, |app, window, cx| {
                app.finish_chat_navigation(
                    seq,
                    ws_path,
                    ChatNavKind::Switch(id),
                    outcome_cell,
                    Some(window),
                    cx,
                )
            });
        })
        .detach();
        cx.notify();
    }

    fn apply_switch_chat_outcome(
        &mut self,
        workspace: PathBuf,
        _id: ConversationId,
        result: Result<Conversation, String>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self
            .workspace
            .as_ref()
            .is_none_or(|ws| ws.path != workspace)
        {
            cx.notify();
            return;
        }
        match result {
            Ok(conversation) => {
                if let Some(ws) = self.workspace.as_mut() {
                    ws.activate_conversation(conversation);
                }
                // Build authorization is per chat; a different chat always starts in Ask.
                self.composer_mode = ComposerMode::Ask;
                self.expanded.clear();
                self.workspace_menu_open = false;
                self.view = MainView::Tab(Tab::Chat);
                self.chat_render.scroll_transcript_to_bottom();
                self.focus_prompt_if_window(window, cx);
                cx.notify();
            }
            Err(err) => {
                self.error(format!("Couldn't open that chat: {err}"), cx);
                cx.notify();
            }
        }
    }

    pub(super) fn request_delete_chat(
        &mut self,
        id: ConversationId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.chat_nav_pending.is_some() {
            self.info(
                "A chat change is still in progress — try again in a moment.",
                cx,
            );
            return;
        }
        if self.chat_write.is_some() {
            self.info(
                "The previous reply is still being saved — try again in a moment.",
                cx,
            );
            return;
        }
        if self.is_dictating() {
            self.info("Close Dictate before deleting a chat.", cx);
            return;
        }
        if self.is_selecting() {
            self.info("Close the captured region before deleting a chat.", cx);
            return;
        }
        if self.is_action_busy() {
            self.info("Close the action before deleting a chat.", cx);
            return;
        }
        if self.is_running() {
            self.info("Stop the current reply before deleting a chat.", cx);
            return;
        }
        let Some(summary) = self
            .workspace
            .as_ref()
            .and_then(|ws| ws.convs.iter().find(|chat| chat.id == id).cloned())
        else {
            return;
        };
        if self.modal.is_some() {
            return;
        }
        if self.rail_dialog_open(cx) {
            self.info(
                "Close the open canvas or action dialog before deleting a chat.",
                cx,
            );
            return;
        }
        self.workspace_menu_open = false;
        self.modal_sub = None;
        self.modal = Some(Modal::Confirm(ConfirmDialog {
            kind: ConfirmKind::DeleteChat {
                id,
                name: summary.name,
                count: summary.entry_count,
            },
        }));
        self.focus_handle.focus(window);
        cx.notify();
    }

    pub(super) fn perform_delete_chat(
        &mut self,
        id: ConversationId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.modal = None;
        self.modal_sub = None;
        if self.chat_nav_pending.is_some() {
            self.error(
                "A chat change is still in progress, so the chat was not deleted.",
                cx,
            );
            self.focus_prompt(window, cx);
            return;
        }
        if self.chat_write.is_some() {
            self.error(
                "The previous reply is still being saved, so the chat was not deleted.",
                cx,
            );
            self.focus_prompt(window, cx);
            return;
        }
        if self.is_dictating() {
            self.error("Dictate is open, so the chat was not deleted.", cx);
            self.focus_active_panel_in(window, cx);
            return;
        }
        if self.is_selecting() {
            self.error(
                "A captured region is open, so the chat was not deleted.",
                cx,
            );
            self.focus_active_panel_in(window, cx);
            return;
        }
        if self.is_action_busy() {
            self.error(
                "An action is open or being prepared, so the chat was not deleted.",
                cx,
            );
            self.focus_active_panel_in(window, cx);
            return;
        }
        if self.is_running() {
            self.error(
                "A reply started while the dialog was open, so the chat was not deleted.",
                cx,
            );
            self.focus_prompt(window, cx);
            return;
        }
        let Some(store) = self.store.clone() else {
            return;
        };
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        let ws_path = ws.path.clone();
        let removed_name = ws
            .convs
            .iter()
            .find(|chat| chat.id == id)
            .map(|chat| chat.name.clone())
            .unwrap_or_else(|| "Chat".to_string());

        // Flush any unsaved tail (of this or another chat) before deleting, so
        // nothing is silently discarded if the active chat changes.
        if let Err(err) = self.flush_pending(cx) {
            self.error(
                format!(
                    "“{removed_name}” was not deleted because the latest reply couldn't be saved first ({err})."
                ),
                cx,
            );
            self.focus_prompt(window, cx);
            cx.notify();
            return;
        }
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        if ws.path != ws_path {
            self.error("The workspace changed, so the chat was not deleted.", cx);
            self.focus_prompt(window, cx);
            cx.notify();
            return;
        }
        let previous_active = ws.active_conv;
        let remaining: Vec<ConversationSummary> = ws
            .convs
            .iter()
            .filter(|chat| chat.id != id)
            .cloned()
            .collect();
        let (seq, outcome_cell) = self.begin_chat_navigation(&ws_path, ChatNavKind::Delete(id));
        let task_workspace = ws_path.clone();
        let slot = outcome_cell.clone();
        let task_removed_name = removed_name.clone();
        let background = cx.background_spawn(async move {
            let result = (|| -> Result<DeleteChatRecovery, String> {
                let warning = store
                    .delete_conversation_with_warning(&task_workspace, id)
                    .map_err(|err| format!("{err:#}"))?;
                let still_active = previous_active
                    .filter(|active| remaining.iter().any(|chat| chat.id == *active));
                let recovery = if still_active.is_none() {
                    recover_conversation_selection_with_warning(&store, &task_workspace, &remaining)
                } else {
                    SelectionRecovery {
                        created: None,
                        opened: None,
                        skipped_errors: Vec::new(),
                        create_warning: None,
                        error: None,
                    }
                };
                Ok(DeleteChatRecovery {
                    warning,
                    created: recovery.created,
                    opened: recovery.opened,
                    skipped_errors: recovery.skipped_errors,
                    create_warning: recovery.create_warning,
                    recovery_error: recovery.error,
                })
            })();
            publish_chat_nav_outcome(
                &slot,
                ChatNavOutcome::Delete {
                    removed_name: task_removed_name,
                    result: result.clone(),
                },
            );
            result
        });
        cx.spawn_in(window, async move |weak, cx| {
            let _ = background.await;
            let _ = weak.update_in(cx, |app, window, cx| {
                app.finish_chat_navigation(
                    seq,
                    ws_path,
                    ChatNavKind::Delete(id),
                    outcome_cell,
                    Some(window),
                    cx,
                )
            });
        })
        .detach();
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_delete_chat_outcome(
        &mut self,
        workspace: PathBuf,
        id: ConversationId,
        removed_name: String,
        result: Result<DeleteChatRecovery, String>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self
            .workspace
            .as_ref()
            .is_none_or(|ws| ws.path != workspace)
        {
            cx.notify();
            return;
        }
        let recovery = match result {
            Ok(recovery) => recovery,
            Err(err) => {
                self.error(format!("Couldn't delete “{removed_name}”: {err}"), cx);
                self.focus_prompt_if_window(window, cx);
                cx.notify();
                return;
            }
        };
        let changed_active = self
            .workspace
            .as_mut()
            .is_some_and(|ws| ws.apply_delete_chat_recovery(id, &recovery));
        if changed_active {
            // Build authorization never carries over to a different chat.
            self.composer_mode = ComposerMode::Ask;
            self.expanded.clear();
            self.chat_render.scroll_transcript_to_bottom();
        }
        let create_warning_note = recovery
            .create_warning
            .as_ref()
            .map(|warning| {
                format!(
                    " The replacement chat was created, but the folder couldn't be synced: {warning}."
                )
            })
            .unwrap_or_default();
        if let Some(warning) = recovery.warning {
            let extra = recovery
                .recovery_error
                .as_ref()
                .map(|err| format!(" Also, {err}."))
                .unwrap_or_default();
            self.error(
                format!(
                    "“{removed_name}” was deleted, but the folder couldn't be synced: {warning}.{extra}{create_warning_note}"
                ),
                cx,
            );
        } else if let Some(err) = recovery.recovery_error {
            self.error(
                format!(
                    "“{removed_name}” was deleted, but the next chat couldn't be opened: {err}{create_warning_note}"
                ),
                cx,
            );
        } else if let Some(warning) = recovery.create_warning {
            self.error(
                format!(
                    "“{removed_name}” was deleted. The replacement chat was created, but the folder couldn't be synced: {warning}. It is already committed; do not retry creating it."
                ),
                cx,
            );
        } else if !recovery.skipped_errors.is_empty() {
            self.error(
                format!(
                    "Deleted chat “{removed_name}”. Some chat files couldn't be opened and were skipped: {}",
                    recovery.skipped_errors.join("; ")
                ),
                cx,
            );
        } else {
            self.success(format!("Deleted chat “{removed_name}”."), cx);
        }
        self.focus_prompt_if_window(window, cx);
        cx.notify();
    }

    // -- Workspace memory --------------------------------------------------

    pub(super) fn open_memory_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal.is_some() {
            return;
        }
        if self.memory_save.is_some() {
            self.info(
                "Workspace memory is still being saved — try again in a moment.",
                cx,
            );
            return;
        }
        if self.rail_dialog_open(cx) {
            self.info(
                "Close the open canvas or action dialog before editing workspace memory.",
                cx,
            );
            return;
        }
        if self.is_dictating() {
            self.info("Close Dictate before editing workspace memory.", cx);
            return;
        }
        if self.is_selecting() {
            self.info(
                "Close the captured region before editing workspace memory.",
                cx,
            );
            return;
        }
        if self.is_action_busy() {
            self.info("Close the action before editing workspace memory.", cx);
            return;
        }
        self.workspace_menu_open = false;
        let Some(ws) = self.workspace.as_ref() else {
            self.info("Choose a workspace folder to edit its memory.", cx);
            return;
        };
        let workspace = ws.path.clone();
        let workspace_name = ws.name.clone();
        let mut memory = ws.memory.clone();
        let mut restored_error = None;
        let mut recovered_draft = false;
        if let Some(draft) = self.failed_memory_drafts.get(&workspace) {
            memory = draft.text.clone();
            restored_error = Some(draft.error.clone());
            recovered_draft = true;
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .multi_line(true)
                .soft_wrap(true)
                .placeholder(MEMORY_PLACEHOLDER)
        });
        input.update(cx, |input, cx| {
            input.set_value(memory, window, cx);
            input.focus(window, cx);
        });
        self.modal_sub = None;
        self.modal = Some(Modal::Memory(Box::new(MemoryDialog {
            workspace,
            workspace_name,
            input,
            error: restored_error,
            recovered_draft,
        })));
        cx.notify();
    }

    pub(super) fn save_memory_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.modal, Some(Modal::Memory(_))) {
            return;
        }
        if self.memory_save.is_some() {
            return;
        }
        let Some(Modal::Memory(mut dialog)) = self.modal.take() else {
            return;
        };
        let Some(store) = self.store.clone() else {
            dialog.error = Some("Local storage is unavailable.".to_string());
            self.modal = Some(Modal::Memory(dialog));
            cx.notify();
            return;
        };
        let text = dialog.input.read(cx).value().to_string();
        let workspace = dialog.workspace.clone();
        let workspace_name = dialog.workspace_name.clone();
        self.memory_save_seq = self.memory_save_seq.wrapping_add(1);
        let token = self.memory_save_seq;
        let outcome: super::MemorySaveOutcome = Arc::new((Mutex::new(None), Condvar::new()));
        let slot = outcome.clone();
        let task_text = text.clone();
        self.memory_save = Some(super::MemorySaveFlight {
            token,
            workspace: workspace.clone(),
            workspace_name,
            text,
            outcome,
        });
        let background = cx.background_spawn(async move {
            let result = store
                .save_memory(&workspace, &task_text)
                .map_err(|err| format!("{err:#}"));
            let (lock, ready) = &*slot;
            {
                let mut guard = lock.lock().unwrap_or_else(|poison| poison.into_inner());
                *guard = Some(result.clone());
                ready.notify_all();
            }
            result
        });
        cx.spawn_in(window, async move |weak, cx| {
            let result = background.await;
            let _ = weak.update_in(cx, |app, window, cx| {
                app.finish_memory_save(token, result, window, cx)
            });
        })
        .detach();
        cx.notify();
    }

    fn finish_memory_save(
        &mut self,
        token: u64,
        result: Result<(), String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.memory_save.as_ref().map(|flight| flight.token) != Some(token) {
            return;
        }
        let Some(flight) = self.memory_save.take() else {
            return;
        };
        let same_workspace = self
            .workspace
            .as_ref()
            .is_some_and(|ws| ws.path == flight.workspace);
        match result {
            Ok(()) => {
                // A successful save is the newest memory for this workspace;
                // any older preserved failure draft must not reappear later.
                self.failed_memory_drafts.clear(&flight.workspace);
                if same_workspace {
                    let chars = flight.text.trim().chars().count();
                    if let Some(ws) = self.workspace.as_mut() {
                        ws.memory = flight.text;
                    }
                    if chars == 0 {
                        self.success(
                            "Workspace memory cleared. Future chats and builds won't include it.",
                            cx,
                        );
                    } else {
                        self.success(
                            format!(
                                "Workspace memory saved ({chars} characters). It is added to future chats and graph builds in this workspace."
                            ),
                            cx,
                        );
                    }
                    if self.modal.is_none() {
                        self.focus_prompt(window, cx);
                    }
                } else {
                    self.info(
                        format!(
                            "Workspace memory for “{}” was saved.",
                            persist::workspace_display_name(&flight.workspace)
                        ),
                        cx,
                    );
                }
                cx.notify();
            }
            Err(err) => {
                let message = format!("Couldn't save workspace memory: {err}");
                // Always preserve the exact failed draft for its workspace,
                // even when another overlay is already open or the workspace
                // changed, so it can be recovered later without leaking.
                self.failed_memory_drafts.record(
                    &flight.workspace,
                    flight.text.clone(),
                    message.clone(),
                );
                if same_workspace && self.modal.is_none() {
                    let input = cx.new(|cx| {
                        InputState::new(window, cx)
                            .multi_line(true)
                            .soft_wrap(true)
                            .placeholder(MEMORY_PLACEHOLDER)
                    });
                    input.update(cx, |input, cx| {
                        input.set_value(flight.text, window, cx);
                        input.focus(window, cx);
                    });
                    self.modal_sub = None;
                    self.modal = Some(Modal::Memory(Box::new(MemoryDialog {
                        workspace: flight.workspace,
                        workspace_name: flight.workspace_name,
                        input,
                        error: Some(message),
                        recovered_draft: true,
                    })));
                } else if same_workspace {
                    self.error(
                        format!(
                            "{message}. Your unsaved memory draft was kept for this workspace; reopen Edit memory… to recover or discard it."
                        ),
                        cx,
                    );
                } else {
                    self.error(
                        format!(
                            "Workspace memory for “{}” couldn't be saved: {err}. The unsaved draft was kept for that workspace; reopen it there to recover or discard it.",
                            persist::workspace_display_name(&flight.workspace)
                        ),
                        cx,
                    );
                }
                cx.notify();
            }
        }
    }

    /// Keep edits made to a recovered failed draft when the user closes the
    /// memory dialog without saving, so reopening still shows the latest text.
    pub(super) fn preserve_recovered_memory_draft(&mut self, cx: &mut Context<Self>) {
        let Some((workspace, text)) = self.modal.as_ref().and_then(|modal| match modal {
            Modal::Memory(dialog) if dialog.recovered_draft => Some((
                dialog.workspace.clone(),
                dialog.input.read(cx).value().to_string(),
            )),
            _ => None,
        }) else {
            return;
        };
        self.failed_memory_drafts.update_text(&workspace, text);
    }

    /// Explicitly discard a preserved failed draft for the dialog's workspace
    /// and reset the editor to the last successfully saved memory.
    pub(super) fn discard_memory_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.modal, Some(Modal::Memory(_))) {
            return;
        }
        let Some(Modal::Memory(mut dialog)) = self.modal.take() else {
            return;
        };
        self.failed_memory_drafts.clear(&dialog.workspace);
        let saved = self
            .workspace
            .as_ref()
            .filter(|ws| ws.path == dialog.workspace)
            .map(|ws| ws.memory.clone())
            .unwrap_or_default();
        dialog.input.update(cx, |input, cx| {
            input.set_value(saved, window, cx);
            input.focus(window, cx);
        });
        dialog.error = None;
        dialog.recovered_draft = false;
        self.modal = Some(Modal::Memory(dialog));
        self.info("Discarded the unsaved workspace memory draft.", cx);
        cx.notify();
    }

    // -- Workspace selection & switching -----------------------------------

    pub(super) fn toggle_workspace_menu(&mut self, cx: &mut Context<Self>) {
        if self.is_dictating() {
            self.info("Close Dictate before switching workspaces.", cx);
            return;
        }
        if self.is_selecting() {
            self.info("Close the captured region before switching workspaces.", cx);
            return;
        }
        if self.is_action_busy() {
            self.info("Close the action before switching workspaces.", cx);
            return;
        }
        if self.is_running() {
            self.info("Stop the current reply before switching workspaces.", cx);
            return;
        }
        if self.modal.is_some() {
            return;
        }
        self.workspace_menu_open = !self.workspace_menu_open;
        cx.notify();
    }

    /// Choose a workspace with a non-blocking native folder picker. Loading the
    /// workspace (graph, chats, memory) happens on a background thread.
    pub(super) fn choose_workspace_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.rail_dialog_open(cx) {
            self.info(
                "Close the open canvas or action dialog before switching workspaces.",
                cx,
            );
            return;
        }
        if self.is_dictating() {
            self.info("Close Dictate before switching workspaces.", cx);
            return;
        }
        if self.is_selecting() {
            self.info("Close the captured region before switching workspaces.", cx);
            return;
        }
        if self.is_action_busy() {
            self.info("Close the action before switching workspaces.", cx);
            return;
        }
        if self.is_running() {
            self.info("Stop the current reply before switching workspaces.", cx);
            return;
        }
        if self.modal.is_some() {
            return;
        }
        self.workspace_menu_open = false;
        cx.notify();
        let dialog =
            rfd::AsyncFileDialog::new().set_title("Choose a trusted workspace folder for aero");
        cx.spawn_in(window, async move |weak, cx| {
            let Some(folder) = dialog.pick_folder().await else {
                return;
            };
            let path = folder.path().to_path_buf();
            let _ = weak.update_in(cx, |app, window, cx| {
                app.begin_open_workspace(path, window, cx);
            });
        })
        .detach();
    }

    pub(super) fn choose_recent_workspace(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.rail_dialog_open(cx) {
            self.info(
                "Close the open canvas or action dialog before switching workspaces.",
                cx,
            );
            return;
        }
        if self.is_dictating() {
            self.info("Close Dictate before switching workspaces.", cx);
            return;
        }
        if self.is_selecting() {
            self.info("Close the captured region before switching workspaces.", cx);
            return;
        }
        if self.is_action_busy() {
            self.info("Close the action before switching workspaces.", cx);
            return;
        }
        if self.is_running() {
            self.info("Stop the current reply before switching workspaces.", cx);
            return;
        }
        if self.modal.is_some() {
            return;
        }
        self.workspace_menu_open = false;
        self.begin_open_workspace(path, window, cx);
    }

    /// Validate `path`, skip no-op reselection, then load the workspace bundle
    /// off the UI thread before switching.
    pub(super) fn begin_open_workspace(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.rail_dialog_open(cx) {
            self.info(
                "Close the open canvas or action dialog before switching workspaces.",
                cx,
            );
            return;
        }
        if self.is_dictating() {
            self.info("Close Dictate before switching workspaces.", cx);
            return;
        }
        if self.is_selecting() {
            self.info("Close the captured region before switching workspaces.", cx);
            return;
        }
        if self.is_action_busy() {
            self.info("Close the action before switching workspaces.", cx);
            return;
        }
        if self.is_running() {
            self.info("Stop the current reply before switching workspaces.", cx);
            return;
        }
        if self.modal.is_some() {
            return;
        }
        if self.is_transition_busy() {
            self.info(
                "A workspace change is still in progress — try again in a moment.",
                cx,
            );
            return;
        }
        if self.chat_nav_pending.is_some() {
            self.info(
                "A chat change is still in progress — try again in a moment.",
                cx,
            );
            return;
        }
        let Some(store) = self.store.clone() else {
            return;
        };
        let display_path = path.clone();
        match persist::validate_workspace_folder(&path) {
            Ok(canonical) => {
                if self
                    .workspace
                    .as_ref()
                    .is_some_and(|ws| ws.path == canonical)
                {
                    self.persist_prefs_best_effort(cx);
                    self.info(
                        format!(
                            "Already working in “{}”.",
                            persist::workspace_display_name(&canonical)
                        ),
                        cx,
                    );
                    cx.notify();
                    return;
                }
            }
            Err(err) => {
                self.show_message(
                    window,
                    "Couldn't open that workspace",
                    format!("{err:#}"),
                    cx,
                );
                return;
            }
        }
        self.workspace_load_seq = self.workspace_load_seq.wrapping_add(1);
        let load_seq = self.workspace_load_seq;
        self.info(
            format!(
                "Opening “{}”…",
                persist::workspace_display_name(&display_path)
            ),
            cx,
        );
        cx.spawn_in(window, async move |weak, cx| {
            let loaded = cx
                .background_spawn(async move { load_workspace_bundle(&store, &path) })
                .await;
            let _ = weak.update_in(cx, |app, window, cx| {
                app.on_workspace_loaded(load_seq, loaded, window, cx)
            });
        })
        .detach();
    }

    fn on_workspace_loaded(
        &mut self,
        load_seq: u64,
        loaded: Result<WorkspaceBundle, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if load_seq != self.workspace_load_seq {
            // A newer workspace choice superseded this load.
            return;
        }
        if self.is_canvas_op_busy() {
            self.error(
                "The workspace finished loading while a canvas operation was in progress, so it was not switched. Choose the workspace again when it finishes.",
                cx,
            );
            return;
        }
        if self.is_dictating() {
            self.error(
                "The workspace finished loading while Dictate was open, so it was not switched. Close Dictate, then choose the workspace again.",
                cx,
            );
            return;
        }
        if self.is_selecting() {
            self.error(
                "The workspace finished loading while a captured region is open, so it was not switched. Close the captured region, then choose the workspace again.",
                cx,
            );
            return;
        }
        if self.is_action_busy() {
            self.error(
                "The workspace finished loading while an action was open, so it was not switched. Finish or close the action, then choose the workspace again.",
                cx,
            );
            return;
        }
        if self.is_running() {
            self.error(
                "The workspace finished loading, but a reply is running, so it was not switched. Stop the reply, then choose the workspace again.",
                cx,
            );
            return;
        }
        if self.modal.is_some() {
            self.error(
                "The workspace finished loading while a dialog was open, so it was not switched. Close the dialog, then choose the workspace again.",
                cx,
            );
            return;
        }
        if self.rail_dialog_open(cx) {
            self.error(
                "The workspace finished loading while a canvas or action dialog was open, so it was not switched. Close the dialog, then choose the workspace again.",
                cx,
            );
            return;
        }
        match loaded {
            Ok(bundle) => {
                if let Err(message) =
                    self.start_interactive_workspace_switch(load_seq, bundle, window, cx)
                {
                    self.show_message(window, "Couldn't open that workspace", message, cx);
                }
            }
            Err(message) => {
                self.show_message(window, "Couldn't open that workspace", message, cx);
            }
        }
    }

    /// Synchronous load-and-switch used at startup (before the window is interactive).
    pub(super) fn open_workspace_internal(
        &mut self,
        path: &Path,
        from_startup: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let Some(store) = self.store.clone() else {
            return Err(
                "Local storage is unavailable, so a workspace can't be opened.".to_string(),
            );
        };
        let bundle = load_workspace_bundle(&store, path)?;
        // Startup is non-interactive; close/startup durability may remain
        // synchronous. Interactive switches use the async transition below.
        self.flush_before_workspace_switch_sync(cx)?;
        let (carried_draft, notice) = if bundle.draft_carry_eligible {
            match self.local_draft_carry_source() {
                Some((draft_path, expected)) => {
                    let loaded = load_local_draft_for_carry_path(&draft_path, &expected);
                    self.finish_local_draft_carry_load(loaded)
                }
                None => (None, None),
            }
        } else {
            (None, None)
        };
        self.finish_open_workspace(bundle, from_startup, carried_draft, window, cx)?;
        if let Some(notice) = notice {
            self.set_banner(BannerKind::Error, notice, cx);
        }
        Ok(())
    }

    /// The exact local draft revision this gate owns, retained while another
    /// workspace is active so a lingering pre-workspace draft can still be
    /// carried only if its locked bytes are unchanged.
    fn local_draft_carry_source(&self) -> Option<(PathBuf, GraphRevision)> {
        let revision = self.autosave_gate.owned_local_draft_revision()?;
        let path = self.local_draft_path()?;
        Some((path, revision))
    }

    /// Translate a locked draft-carry read into an adoptable snapshot or a
    /// visible notice. A changed draft is never adopted or deleted.
    fn finish_local_draft_carry_load(
        &mut self,
        loaded: LocalDraftCarryLoad,
    ) -> (Option<CarriedDraft>, Option<String>) {
        match loaded {
            LocalDraftCarryLoad::Ready(draft) => (Some(draft), None),
            LocalDraftCarryLoad::Changed { expected } => {
                self.autosave_gate.forget_local_draft_ownership(&expected);
                (
                    None,
                    Some(
                        "Your local draft was changed by another aero window or process while this workspace was opening, so it was not carried. The newer local draft was left untouched."
                            .to_string(),
                    ),
                )
            }
            LocalDraftCarryLoad::Failed { message } => (
                None,
                Some(format!(
                    "Your local draft couldn't be loaded for this workspace ({message}). It was left untouched and the workspace was opened without it."
                )),
            ),
            LocalDraftCarryLoad::NotCarryable => (None, None),
        }
    }

    fn workspace_guard(&self) -> CanvasOpGuard {
        CanvasOpGuard {
            workspace: self.workspace.as_ref().map(|ws| ws.path.clone()),
            active_canvas_id: self.canvas_book.as_ref().map(|book| book.active_id()),
            editor_id: self.editor.entity_id().as_u64(),
            change_seq: self.graph_doc.change_seq,
        }
    }

    fn workspace_state(&self) -> CanvasState {
        CanvasState {
            workspace: self.workspace.as_ref().map(|ws| ws.path.clone()),
            active_canvas_id: self.canvas_book.as_ref().map(|book| book.active_id()),
            editor_id: self.editor.entity_id().as_u64(),
            change_seq: self.graph_doc.change_seq,
            dirty: self.graph_doc.dirty,
            writing: self.graph_doc.write_seq.is_some(),
        }
    }

    /// Start an interactive workspace switch after its bundle loaded off the
    /// UI thread. Pending chat output is flushed first, then a dirty graph or
    /// local draft is serialised and committed on a background worker through
    /// the same AutosaveGate authority used by autosave. The caller's
    /// workspace is only replaced after that save succeeds and the captured
    /// document identity still matches.
    fn start_interactive_workspace_switch(
        &mut self,
        load_seq: u64,
        bundle: WorkspaceBundle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.check_workspace_open_allowed(cx)?;
        let previous_path = self.workspace.as_ref().map(|ws| ws.path.clone());
        if previous_path.as_ref() == Some(&bundle.canonical) {
            self.persist_prefs_best_effort(cx);
            return Ok(());
        }
        // Never switch away from unsaved chat output. This is the existing
        // pending-tail flush, not a rewrite of chat append behavior.
        if let Err(err) = self.flush_pending(cx) {
            return Err(format!(
                "The latest reply in the current chat couldn't be saved, so aero kept the current workspace open.\n\n{err}"
            ));
        }
        let in_workspace = self.workspace.is_some();
        let save_job = match self.begin_async_graph_flush(cx) {
            Ok(job) => job,
            Err(message) => {
                return Err(if in_workspace {
                    format!(
                        "The current workspace graph couldn't be autosaved, so aero kept it open.\n\n{message}"
                    )
                } else {
                    format!(
                        "Your local draft couldn't be saved, so aero left everything as it was.\n\n{message}"
                    )
                });
            }
        };
        let Some(job) = save_job else {
            return self.continue_workspace_switch_after_flush(load_seq, bundle, None, window, cx);
        };

        // The dirty graph is serialised (with image payloads), hashed and
        // fsynced on a background worker; this transition token and guard
        // reject stale completions and cross-wired canvas/document results.
        self.transition_seq = self.transition_seq.wrapping_add(1);
        let seq = self.transition_seq;
        let guard = self.workspace_guard();
        self.workspace_transition = Some(PendingWorkspaceSwitch {
            seq,
            load_seq,
            phase: WorkspaceSwitchPhase::Saving,
        });
        self.workspace_menu_open = false;
        self.focus_handle.focus(window);
        self.info("Saving the current graph before switching workspaces…", cx);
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
                app.finish_workspace_switch_saved(
                    seq,
                    load_seq,
                    guard,
                    bundle,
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
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_workspace_switch_saved(
        &mut self,
        seq: u64,
        load_seq: u64,
        guard: CanvasOpGuard,
        bundle: WorkspaceBundle,
        save_seq: u64,
        saved_change_seq: u64,
        outcome: GraphSaveOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let matches = self.workspace_transition.as_ref().is_some_and(|pending| {
            pending.seq == seq && pending.phase == WorkspaceSwitchPhase::Saving
        });
        if !matches {
            // Cancelled (for example by close before an earlier fallible
            // chat/memory flush failed) or superseded by another transition:
            // never install the switch UI, but settle this document's own
            // outstanding save so autosave cannot wedge.
            self.settle_cancelled_transition_save(save_seq, saved_change_seq, outcome, cx);
            return;
        }
        if load_seq != self.workspace_load_seq
            || self
                .workspace_transition
                .as_ref()
                .is_some_and(|pending| pending.load_seq != load_seq)
        {
            // The switch was cancelled, but the save outcome still belongs to
            // the current document; settle it (and only it) so no write
            // sequence is wedged, without installing the switch.
            self.workspace_transition = None;
            self.settle_cancelled_transition_save(save_seq, saved_change_seq, outcome, cx);
            return;
        }
        self.workspace_transition = None;
        match self.apply_async_graph_save_outcome(save_seq, saved_change_seq, outcome, cx) {
            AsyncGraphSaveStatus::Saved => {
                if let Err(message) = self.continue_workspace_switch_after_flush(
                    load_seq,
                    bundle,
                    Some(guard),
                    window,
                    cx,
                ) {
                    self.show_message(window, "Couldn't open that workspace", message, cx);
                }
            }
            AsyncGraphSaveStatus::Retry => {
                self.ensure_autosave_scheduled(cx);
                self.error(
                    "The workspace was not switched because the graph changed while it was being saved. Your edits were kept; choose the folder again.",
                    cx,
                );
                self.focus_handle.focus(window);
                cx.notify();
            }
            AsyncGraphSaveStatus::Failed(message) => {
                let text = if self.workspace.is_some() {
                    format!(
                        "The current workspace graph couldn't be autosaved, so aero kept it open.\n\n{message}"
                    )
                } else {
                    format!(
                        "Your local draft couldn't be saved, so aero left everything as it was.\n\n{message}"
                    )
                };
                self.show_message(window, "Couldn't open that workspace", text, cx);
            }
        }
    }

    /// Continue an interactive switch once the previous document is clean on
    /// disk. Reads an untouched local draft for carry off the UI thread before
    /// finally installing the new workspace.
    fn continue_workspace_switch_after_flush(
        &mut self,
        load_seq: u64,
        bundle: WorkspaceBundle,
        expected_guard: Option<CanvasOpGuard>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if load_seq != self.workspace_load_seq {
            return Ok(());
        }
        if self.modal.is_some()
            || self.is_running()
            || self.picker.is_some()
            || self.view == MainView::Picker
        {
            return Err(
                "The workspace finished loading while another dialog or view was active, so it was not switched. Choose the workspace again when it is closed."
                    .to_string(),
            );
        }
        self.check_workspace_open_allowed(cx)?;
        if let Some(expected) = expected_guard.as_ref() {
            let current = self.workspace_state();
            if let Some(reason) = stale_canvas_completion(expected, &current) {
                return Err(format!(
                    "The workspace finished loading, but the current canvas changed ({reason}) while the graph was being saved, so it was not switched. Nothing was lost; choose the folder again."
                ));
            }
        }
        let previous_path = self.workspace.as_ref().map(|ws| ws.path.clone());
        if previous_path.as_ref() == Some(&bundle.canonical) {
            self.persist_prefs_best_effort(cx);
            return Ok(());
        }
        // Compute draft carry only after any source-workspace commit, so a
        // carried draft cleared by that commit is not adopted again. The exact
        // owned revision is frozen now; the worker reads under the draft lock
        // and rejects a newer draft written after this launch.
        let carry = if bundle.draft_carry_eligible {
            self.local_draft_carry_source()
        } else {
            None
        };
        let Some((path, expected)) = carry else {
            return self.finish_open_workspace(bundle, false, None, window, cx);
        };
        self.transition_seq = self.transition_seq.wrapping_add(1);
        let seq = self.transition_seq;
        let guard = self.workspace_guard();
        self.workspace_transition = Some(PendingWorkspaceSwitch {
            seq,
            load_seq,
            phase: WorkspaceSwitchPhase::CarryingDraft,
        });
        self.workspace_menu_open = false;
        self.focus_handle.focus(window);
        self.info("Loading your local draft for the new workspace…", cx);
        cx.spawn_in(window, async move |weak, cx| {
            let draft = cx
                .background_spawn(async move { load_local_draft_for_carry_path(&path, &expected) })
                .await;
            let _ = weak.update_in(cx, |app, window, cx| {
                app.finish_workspace_draft_loaded(seq, load_seq, bundle, guard, draft, window, cx)
            });
        })
        .detach();
        cx.notify();
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_workspace_draft_loaded(
        &mut self,
        seq: u64,
        load_seq: u64,
        bundle: WorkspaceBundle,
        guard: CanvasOpGuard,
        draft: LocalDraftCarryLoad,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let matches = self.workspace_transition.as_ref().is_some_and(|pending| {
            pending.seq == seq && pending.phase == WorkspaceSwitchPhase::CarryingDraft
        });
        if !matches {
            return;
        }
        if load_seq != self.workspace_load_seq
            || self
                .workspace_transition
                .as_ref()
                .is_some_and(|pending| pending.load_seq != load_seq)
        {
            self.workspace_transition = None;
            cx.notify();
            return;
        }
        self.workspace_transition = None;
        if self.is_canvas_op_busy() {
            self.error(
                "The workspace finished loading while a canvas operation was in progress, so it was not switched. Choose the workspace again when it finishes.",
                cx,
            );
            return;
        }
        if self.modal.is_some()
            || self.is_running()
            || self.picker.is_some()
            || self.view == MainView::Picker
        {
            self.error(
                "The workspace finished loading while another dialog or view was active, so it was not switched. Choose the workspace again when it is closed.",
                cx,
            );
            return;
        }
        let state = self.workspace_state();
        let stale = stale_canvas_completion(&guard, &state).or_else(|| {
            self.graph_doc
                .error
                .as_ref()
                .map(|_| "the graph has an unsaved error")
        });
        if stale.is_some() {
            self.error(
                "The workspace finished loading, but the current canvas changed while the local draft was being loaded, so it was not switched. Nothing was lost; choose the folder again.",
                cx,
            );
            return;
        }
        let (carried, notice) = self.finish_local_draft_carry_load(draft);
        if let Err(message) = self.finish_open_workspace(bundle, false, carried, window, cx) {
            self.show_message(window, "Couldn't open that workspace", message, cx);
        } else if let Some(notice) = notice {
            self.error(notice, cx);
        }
    }

    fn check_workspace_open_allowed(&self, cx: &App) -> Result<(), String> {
        if transition_blocked_by_active_run(self.is_running()) {
            return Err(
                "A reply is still running, so the workspace was not switched. Stop the reply, then choose the workspace again."
                    .to_string(),
            );
        }
        if self.is_dictating() {
            return Err("Close Dictate before switching workspaces.".to_string());
        }
        if self.is_selecting() {
            return Err("Close the captured region before switching workspaces.".to_string());
        }
        if self.is_action_busy() {
            return Err("Close the action before switching workspaces.".to_string());
        }
        if self.rail_dialog_open(cx) {
            return Err(
                "Close the open canvas or action dialog before switching workspaces.".to_string(),
            );
        }
        if self.chat_nav_pending.is_some() {
            return Err(
                "A chat change is still in progress, so the workspace wasn't switched. Try again in a moment."
                    .to_string(),
            );
        }
        if self.memory_save.is_some() {
            return Err(
                "Workspace memory is still being saved, so the workspace wasn't switched. Try again in a moment."
                    .to_string(),
            );
        }
        if self.is_canvas_op_busy() {
            return Err(
                "Wait for the current canvas operation to finish before switching workspaces."
                    .to_string(),
            );
        }
        Ok(())
    }

    /// Non-interactive startup flush. Interactive workspace switches use
    /// `start_interactive_workspace_switch` so serialising/hashing/fsync never
    /// run on the GPUI thread.
    fn flush_before_workspace_switch_sync(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        // Never switch away from unsaved chat output or graph edits.
        if let Err(err) = self.flush_pending(cx) {
            return Err(format!(
                "The latest reply in the current chat couldn't be saved, so aero kept the current workspace open.\n\n{err}"
            ));
        }
        if self.workspace.is_some() {
            if let Err(message) = self.flush_graph(cx) {
                return Err(format!(
                    "The current workspace graph couldn't be autosaved, so aero kept it open.\n\n{message}"
                ));
            }
        } else if let Err(message) = self.flush_graph(cx) {
            // No workspace yet: make sure the local draft on disk is current so
            // it can be carried into an empty workspace without losing edits.
            return Err(format!(
                "Your local draft couldn't be saved, so aero left everything as it was.\n\n{message}"
            ));
        }
        Ok(())
    }

    /// Switch to a fully loaded workspace. Nothing fallible happens after the
    /// current state is replaced.
    fn finish_open_workspace(
        &mut self,
        bundle: WorkspaceBundle,
        from_startup: bool,
        carried_draft: Option<CarriedDraft>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.check_workspace_open_allowed(cx)?;
        let previous_path = self.workspace.as_ref().map(|ws| ws.path.clone());
        if previous_path.as_ref() == Some(&bundle.canonical) {
            self.persist_prefs_best_effort(cx);
            return Ok(());
        }

        // Remember (or restore) unsent composer text per workspace so switching
        // never discards a draft.
        if let Some(previous) = previous_path.as_ref() {
            let draft = self.prompt_input.read(cx).value().to_string();
            if draft.is_empty() {
                self.composer_drafts.remove(previous);
            } else {
                self.composer_drafts.insert(previous.clone(), draft);
            }
        }
        let restored_draft = self
            .composer_drafts
            .get(&bundle.canonical)
            .cloned()
            .unwrap_or_default();

        // Carry a pre-workspace local draft only into a genuinely untouched
        // workspace (single legacy canvas with no saved graph or workspace
        // content). In particular, an absent legacy graph on a multi-canvas
        // workspace must not adopt a lingering draft.
        let draft_file_exists = self.local_draft_path().is_some_and(|path| path.exists());
        let draft_candidate = if bundle.draft_carry_eligible {
            carried_draft
        } else {
            None
        };
        let carried_ownership = draft_candidate
            .as_ref()
            .map(|carried| carried.ownership.clone());
        let carried_draft = draft_candidate.is_some();
        let graph = draft_candidate
            .map(|carried| carried.graph)
            .unwrap_or(bundle.graph);
        let graph_loaded = bundle.graph_loaded && !carried_draft;
        let WorkspaceBundle {
            canonical,
            memory,
            convs,
            active_id,
            conversation,
            book,
            graph_handle,
            chat_warning,
            ..
        } = bundle;
        let active_canvas_name = book.active().name.clone();

        self.autosave_gate.set_workspace_authority(graph_handle);
        self.draft_to_clear_on_save = carried_draft;
        self.canvas_book = Some(book);
        self.install_editor(graph, window, cx);
        let editor_graph = self.editor.read(cx).graph();
        let mut doc = GraphDoc::starter();
        doc.pristine = super::graph_tab::graph_is_pristine(editor_graph);
        // Workspace documents are named by their active canvas tab; Open/Save
        // As display their external filename separately.
        doc.title = active_canvas_name;
        if carried_draft {
            // The draft now belongs to this workspace; do not keep labeling it
            // as a pre-workspace local draft. Remember its exact revision so
            // cleanup never removes a newer draft written by another process.
            doc.pristine = false;
            doc.dirty = true;
            doc.carried_draft = carried_ownership;
        }
        self.graph_doc = doc;
        if carried_draft {
            // Adopt the draft into this workspace; the draft file is removed
            // only after this autosave commits.
            self.mark_graph_changed(0, cx);
        }

        let display_name = persist::workspace_display_name(&canonical);
        self.invalidate_chat_navigation();
        self.workspace = Some(WorkspaceState {
            path: canonical.clone(),
            name: display_name.clone(),
            memory,
            convs,
            active_conv: Some(active_id),
            conversation: Some(conversation),
            pending_entries: Vec::new(),
            pending_conv: None,
        });
        self.expanded.clear();
        self.workspace_menu_open = false;
        debug_assert!(
            self.run.is_none(),
            "an active reply must block workspace replacement instead of being dropped"
        );
        self.action_after_picker = None;
        self.install_rail_for_active(window, cx);
        self.sync_rail(cx);
        // Build authorization never carries over into another workspace.
        self.composer_mode = ComposerMode::Ask;
        self.local_draft_loaded = carried_draft;
        self.chat_render.scroll_transcript_to_bottom();

        let input = self.prompt_input.clone();
        input.update(cx, |input, cx| input.set_value(restored_draft, window, cx));

        persist::remember_workspace(&mut self.recents, &canonical);
        if let Some(store) = self.store.as_ref() {
            persist::save_recents(store, &self.recents);
        }
        self.persist_prefs_best_effort(cx);

        if self.view == MainView::Tab(Tab::Chat) {
            self.focus_prompt(window, cx);
        } else if self.view != MainView::Picker {
            self.focus_handle.focus(window);
        }
        if !from_startup {
            if carried_draft {
                self.success(
                    format!(
                        "Workspace ready: {display_name} · your local draft was carried in and is being autosaved here"
                    ),
                    cx,
                );
            } else if graph_loaded {
                if draft_file_exists {
                    self.success(
                        format!(
                            "Workspace ready: {display_name} · saved graph restored. Your pre-workspace local draft is kept separately for a folder without a graph."
                        ),
                        cx,
                    );
                } else {
                    self.success(
                        format!("Workspace ready: {display_name} · last graph restored"),
                        cx,
                    );
                }
            } else {
                self.info(
                    format!("Workspace ready: {display_name} · starting with the starter graph"),
                    cx,
                );
            }
        }
        if let Some(warning) = chat_warning {
            self.error(
                format!(
                    "The first chat for “{display_name}” was created, but the folder couldn't be synced: {warning}. It is already committed; do not retry creating it."
                ),
                cx,
            );
        }
        cx.notify();
        Ok(())
    }

    /// True while an interactive workspace or graph-replacement transition is
    /// waiting on a background save/draft read.
    pub(super) fn is_transition_busy(&self) -> bool {
        self.workspace_transition.is_some() || self.graph_replace_transition.is_some()
    }

    /// Cancel any pending interactive transition. Used by close/quit so a
    /// late background completion can never apply after the exit boundary.
    pub(super) fn cancel_pending_transitions(&mut self) {
        self.transition_seq = self.transition_seq.wrapping_add(1);
        self.workspace_load_seq = self.workspace_load_seq.wrapping_add(1);
        self.workspace_transition = None;
        self.graph_replace_transition = None;
    }

    pub(super) fn render_transition_busy_overlay(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let detail = if let Some(pending) = self.workspace_transition.as_ref() {
            match pending.phase {
                WorkspaceSwitchPhase::Saving => {
                    "Saving the current graph before switching workspaces…".to_string()
                }
                WorkspaceSwitchPhase::CarryingDraft => {
                    "Loading your local draft for the new workspace…".to_string()
                }
            }
        } else {
            let pending = self.graph_replace_transition.as_ref()?;
            pending.detail.to_string()
        };
        Some(
            div()
                .id("transition-busy")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .occlude()
                .bg(ui::color_a(DEEP, 0.38))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                .child(
                    skin::panel()
                        .px(px(18.))
                        .py(px(14.))
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .child(skin::led(AQUA))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .child(
                                    div()
                                        .ui_font(cx)
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(ui::color(INK))
                                        .child(detail),
                                )
                                .child(
                                    div()
                                        .ui_font(cx)
                                        .text_size(px(11.))
                                        .text_color(ui::color(MUTED))
                                        .child("Writing the current graph safely on a background worker."),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }
}

// -- Lightweight transcript typography -------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct InlineStyle {
    bold: bool,
    italic: bool,
    code: bool,
    strike: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct InlinePiece {
    text: String,
    style: InlineStyle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum AssistantBlock {
    Text(Vec<String>),
    Heading { level: u8, text: String },
    Code { lines: Vec<String> },
}

fn push_piece(out: &mut Vec<InlinePiece>, text: &str, style: InlineStyle) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.style == style
    {
        last.text.push_str(text);
    } else {
        out.push(InlinePiece {
            text: text.to_string(),
            style,
        });
    }
}

fn parse_heading(line: &str) -> Option<(u8, &str)> {
    let hashes = line.chars().take_while(|c| *c == '#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &line[hashes..];
    let after_space = rest.strip_prefix(' ')?;
    let heading = after_space.trim();
    if heading.is_empty() {
        None
    } else {
        Some((hashes as u8, heading))
    }
}

/// Split model output into plain text blocks, simple headings and fenced code
/// blocks. Unclosed fences keep streaming as code, and blank lines separate
/// blocks for a little breathing room.
fn parse_assistant_blocks(text: &str) -> Vec<AssistantBlock> {
    let mut blocks = Vec::new();
    let mut text_lines: Vec<String> = Vec::new();
    let mut code_lines: Vec<String> = Vec::new();
    let mut in_code = false;

    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if in_code {
            if line.trim_start().starts_with("```") {
                blocks.push(AssistantBlock::Code {
                    lines: std::mem::take(&mut code_lines),
                });
                in_code = false;
            } else {
                code_lines.push(line.to_string());
            }
            continue;
        }
        let trimmed_start = line.trim_start();
        if trimmed_start.starts_with("```") {
            if !text_lines.is_empty() {
                blocks.push(AssistantBlock::Text(std::mem::take(&mut text_lines)));
            }
            in_code = true;
            code_lines.clear();
            continue;
        }
        if line.trim().is_empty() {
            if !text_lines.is_empty() {
                blocks.push(AssistantBlock::Text(std::mem::take(&mut text_lines)));
            }
            continue;
        }
        if let Some((level, heading)) = parse_heading(trimmed_start) {
            if !text_lines.is_empty() {
                blocks.push(AssistantBlock::Text(std::mem::take(&mut text_lines)));
            }
            blocks.push(AssistantBlock::Heading {
                level,
                text: heading.to_string(),
            });
            continue;
        }
        text_lines.push(line.to_string());
    }
    if !text_lines.is_empty() {
        blocks.push(AssistantBlock::Text(text_lines));
    }
    if in_code {
        blocks.push(AssistantBlock::Code { lines: code_lines });
    }
    blocks
}

fn find_emphasis_close(text: &str, delim: char) -> Option<usize> {
    for (index, ch) in text.char_indices() {
        if ch != delim || index == 0 {
            continue;
        }
        let before = text[..index].chars().next_back()?;
        if before.is_whitespace() {
            continue;
        }
        let after = &text[index + ch.len_utf8()..];
        if delim == '*' && after.starts_with('*') {
            continue;
        }
        if delim == '_' && after.chars().next().is_some_and(|c| c.is_alphanumeric()) {
            continue;
        }
        return Some(index);
    }
    None
}

/// Parse a small, safe subset of inline Markdown: `code`, **bold**, *italic*,
/// _italic_, __bold__ and ~~strike~~. Everything else (links, HTML, unknown
/// markers) stays literal text; no link handling or network access exists.
fn parse_inline_into(line: &str, style: InlineStyle, out: &mut Vec<InlinePiece>, depth: u8) {
    if depth > 4 {
        push_piece(out, line, style);
        return;
    }
    let mut plain = String::new();
    let mut index = 0usize;
    while index < line.len() {
        let rest = &line[index..];
        let ch = rest.chars().next().unwrap_or('\0');
        if ch == '\\' {
            let mut escaped = rest.chars();
            escaped.next();
            if let Some(next) = escaped.next()
                && matches!(next, '\\' | '`' | '*' | '_' | '~')
            {
                plain.push(next);
                index += 1 + next.len_utf8();
                continue;
            }
        }
        if ch == '`'
            && let Some(end) = rest[1..].find('`')
        {
            let code = &rest[1..1 + end];
            if !code.is_empty() {
                push_piece(out, &std::mem::take(&mut plain), style);
                let mut code_style = style;
                code_style.code = true;
                push_piece(out, code, code_style);
                index += end + 2;
                continue;
            }
        }
        if (rest.starts_with("**") || rest.starts_with("__"))
            && let Some(end) = rest[2..].find(&rest[..2])
        {
            let inner = &rest[2..2 + end];
            if !inner.is_empty() && !inner.starts_with(char::is_whitespace) {
                push_piece(out, &std::mem::take(&mut plain), style);
                let mut strong = style;
                strong.bold = true;
                parse_inline_into(inner, strong, out, depth + 1);
                index += end + 4;
                continue;
            }
        }
        if rest.starts_with("~~")
            && let Some(end) = rest[2..].find("~~")
        {
            let inner = &rest[2..2 + end];
            if !inner.is_empty() && !inner.starts_with(char::is_whitespace) {
                push_piece(out, &std::mem::take(&mut plain), style);
                let mut struck = style;
                struck.strike = true;
                parse_inline_into(inner, struck, out, depth + 1);
                index += end + 4;
                continue;
            }
        }
        if matches!(ch, '*' | '_') {
            let prev_is_word = line[..index]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric());
            let next_is_space = rest[1..].chars().next().is_none_or(|c| c.is_whitespace());
            let delimiter_ok = !next_is_space
                && !(ch == '_' && prev_is_word)
                && !(ch == '*' && rest.starts_with("**"));
            if delimiter_ok && let Some(end) = find_emphasis_close(&rest[1..], ch) {
                let inner = &rest[1..1 + end];
                push_piece(out, &std::mem::take(&mut plain), style);
                let mut italic = style;
                italic.italic = true;
                parse_inline_into(inner, italic, out, depth + 1);
                index += end + 2;
                continue;
            }
        }
        plain.push(ch);
        index += ch.len_utf8();
    }
    push_piece(out, &plain, style);
}

fn parse_inline(line: &str, style: InlineStyle) -> Vec<InlinePiece> {
    let mut pieces = Vec::new();
    parse_inline_into(line, style, &mut pieces, 0);
    pieces
}

fn inline_pieces_for_lines(lines: &[String]) -> Vec<InlinePiece> {
    let mut pieces = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            push_piece(&mut pieces, "\n", InlineStyle::default());
        }
        for piece in parse_inline(line, InlineStyle::default()) {
            push_piece(&mut pieces, &piece.text, piece.style);
        }
    }
    pieces
}

fn inline_text_runs(pieces: &[InlinePiece], cx: &App, base_weight: FontWeight) -> Vec<TextRun> {
    let theme = cx.theme();
    let ui_family = theme.font_family.clone();
    let mono_family = theme.mono_font_family.clone();
    pieces
        .iter()
        .filter(|piece| !piece.text.is_empty())
        .map(|piece| {
            let mut run_font = font(if piece.style.code {
                mono_family.clone()
            } else {
                ui_family.clone()
            });
            run_font.weight = if piece.style.bold {
                FontWeight::BOLD
            } else if piece.style.code {
                FontWeight::MEDIUM
            } else {
                base_weight
            };
            run_font.style = if piece.style.italic {
                FontStyle::Italic
            } else {
                FontStyle::Normal
            };
            TextRun {
                len: piece.text.len(),
                font: run_font,
                color: if piece.style.code {
                    ui::mix(AQUA, PAPER, 0.45)
                } else {
                    ui::color(PAPER)
                },
                background_color: piece.style.code.then(|| ui::color_a(AQUA, 0.14)),
                underline: None,
                strikethrough: piece.style.strike.then(|| StrikethroughStyle {
                    thickness: px(1.),
                    color: Some(ui::color(MUTED)),
                }),
            }
        })
        .collect()
}

enum ParsedBlockView {
    Text {
        display: SharedString,
        pieces: Vec<InlinePiece>,
    },
    Heading {
        level: u8,
        display: SharedString,
        pieces: Vec<InlinePiece>,
    },
    Code {
        joined: SharedString,
    },
}

struct ParsedEntry {
    blocks: Vec<ParsedBlockView>,
    raw_fallback: Option<SharedString>,
}

fn parse_entry_for_display(text: &str) -> ParsedEntry {
    let blocks = parse_assistant_blocks(text);
    if blocks.is_empty() {
        return ParsedEntry {
            blocks: Vec::new(),
            raw_fallback: Some(SharedString::from(text.to_string())),
        };
    }
    let mut parsed = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block {
            AssistantBlock::Text(lines) => {
                let pieces = inline_pieces_for_lines(&lines);
                let display: String = pieces.iter().map(|piece| piece.text.as_str()).collect();
                parsed.push(ParsedBlockView::Text {
                    display: SharedString::from(display),
                    pieces,
                });
            }
            AssistantBlock::Heading { level, text } => {
                let pieces = parse_inline(&text, InlineStyle::default());
                let display: String = pieces.iter().map(|piece| piece.text.as_str()).collect();
                parsed.push(ParsedBlockView::Heading {
                    level,
                    display: SharedString::from(display),
                    pieces,
                });
            }
            AssistantBlock::Code { lines } => {
                parsed.push(ParsedBlockView::Code {
                    joined: SharedString::from(lines.join("\n")),
                });
            }
        }
    }
    ParsedEntry {
        blocks: parsed,
        raw_fallback: None,
    }
}

fn render_transcript_markdown(parsed: Option<&ParsedEntry>, text: &str, cx: &App) -> AnyElement {
    if let Some(parsed) = parsed {
        return render_parsed_markdown(parsed, cx);
    }
    div()
        .w_full()
        .min_w(px(0.))
        .pl(px(2.))
        .flex()
        .flex_col()
        .gap(px(7.))
        .child(
            div()
                .ui_font(cx)
                .text_size(px(13.))
                .line_height(px(20.))
                .text_color(ui::color(PAPER))
                .child(text.to_string()),
        )
        .into_any_element()
}

fn render_parsed_markdown(entry: &ParsedEntry, cx: &App) -> AnyElement {
    let mut col = div()
        .w_full()
        .min_w(px(0.))
        .pl(px(2.))
        .flex()
        .flex_col()
        .gap(px(7.));
    if entry.blocks.is_empty() {
        col = col.child(
            div()
                .ui_font(cx)
                .text_size(px(13.))
                .line_height(px(20.))
                .text_color(ui::color(PAPER))
                .child(entry.raw_fallback.clone().unwrap_or_default()),
        );
        return col.into_any_element();
    }
    for block in &entry.blocks {
        match block {
            ParsedBlockView::Text { display, pieces } => {
                let runs = inline_text_runs(pieces, cx, FontWeight::NORMAL);
                col = col.child(
                    div()
                        .w_full()
                        .min_w(px(0.))
                        .ui_font(cx)
                        .text_size(px(13.))
                        .line_height(px(20.))
                        .text_color(ui::color(PAPER))
                        .child(StyledText::new(display.clone()).with_runs(runs)),
                );
            }
            ParsedBlockView::Heading {
                level,
                display,
                pieces,
            } => {
                let runs = inline_text_runs(pieces, cx, FontWeight::BOLD);
                let size = if *level <= 1 { px(15.) } else { px(14.) };
                let line_height = if *level <= 1 { px(22.) } else { px(20.) };
                col = col.child(
                    div()
                        .w_full()
                        .min_w(px(0.))
                        .ui_font(cx)
                        .text_size(size)
                        .line_height(line_height)
                        .text_color(ui::color(PAPER))
                        .child(StyledText::new(display.clone()).with_runs(runs)),
                );
            }
            ParsedBlockView::Code { joined } => {
                col = col.child(
                    div()
                        .w_full()
                        .min_w(px(0.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(ui::color_a(PAPER, 0.12))
                        .bg(ui::color_a(DEEP, 0.72))
                        .px(px(10.))
                        .py(px(8.))
                        .child(
                            div()
                                .w_full()
                                .min_w(px(0.))
                                .mono(cx)
                                .text_size(px(12.))
                                .line_height(px(18.))
                                .text_color(ui::color(PAPER).opacity(0.92))
                                .child(joined.clone()),
                        ),
                );
            }
        }
    }
    col.into_any_element()
}

/// Phase of an interactive workspace switch waiting off the UI thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WorkspaceSwitchPhase {
    /// Serialising/committing the current dirty graph or local draft.
    Saving,
    /// Reading an untouched local draft for carry into the new workspace.
    CarryingDraft,
}

/// An interactive workspace switch in flight. Its sequence/load tokens and
/// captured canvas/document guard reject stale completions so a late save or
/// draft read cannot cross-wire an active/deleted canvas into a new workspace.
pub(super) struct PendingWorkspaceSwitch {
    pub(super) seq: u64,
    pub(super) load_seq: u64,
    pub(super) phase: WorkspaceSwitchPhase,
}

/// Outcome of a locked local-draft read for carry into an untouched workspace.
enum LocalDraftCarryLoad {
    Ready(CarriedDraft),
    /// Another window/process wrote a newer draft after this carry launched.
    Changed {
        expected: GraphRevision,
    },
    /// Missing, pristine or otherwise not adoptable; the file is untouched.
    NotCarryable,
    Failed {
        message: String,
    },
}

/// Worker-side local-draft read for an untouched workspace. The local-draft
/// lock is held while comparing the exact frozen revision and copying bytes,
/// so a draft written by another process after launch is never adopted.
fn load_local_draft_for_carry_path(path: &Path, expected: &GraphRevision) -> LocalDraftCarryLoad {
    match persist::read_local_draft_if_revision(path, expected) {
        Ok(persist::LocalDraftLookup::Match { bytes, revision }) => {
            let graph = match std::str::from_utf8(&bytes)
                .map_err(|err| anyhow::anyhow!("invalid UTF-8 ({err})"))
                .and_then(Graph::from_json)
            {
                Ok(graph) => graph,
                Err(err) => {
                    return LocalDraftCarryLoad::Failed {
                        message: format!("{err:#}"),
                    };
                }
            };
            if super::graph_tab::graph_is_pristine(&graph) {
                return LocalDraftCarryLoad::NotCarryable;
            }
            LocalDraftCarryLoad::Ready(CarriedDraft {
                graph,
                ownership: LocalDraftOwnership {
                    path: path.to_path_buf(),
                    revision,
                },
            })
        }
        Ok(persist::LocalDraftLookup::Changed { .. }) => LocalDraftCarryLoad::Changed {
            expected: expected.clone(),
        },
        Ok(persist::LocalDraftLookup::Missing) => LocalDraftCarryLoad::NotCarryable,
        Err(err) => LocalDraftCarryLoad::Failed {
            message: format!("{err:#}"),
        },
    }
}

/// Everything loaded from disk for a workspace switch. Building this bundle
/// never mutates the visible app state, and it contains only `Send` types so it
/// can be produced on a background thread.
pub(super) struct WorkspaceBundle {
    pub canonical: PathBuf,
    pub memory: String,
    pub graph: Graph,
    pub graph_loaded: bool,
    /// True only when this is a truly untouched workspace: a single legacy
    /// canvas with no saved graph, pinned actions, workspace memory or prior
    /// conversations. Only such a workspace may adopt a pre-workspace draft.
    pub draft_carry_eligible: bool,
    pub book: CanvasBook,
    /// Save authority for the active canvas, captured with the exact graph
    /// revision loaded by this bundle. Installed into the autosave gate only
    /// after the workspace switch flushes the previous document successfully.
    pub graph_handle: CanvasGraph,
    pub convs: Vec<ConversationSummary>,
    pub active_id: ConversationId,
    pub conversation: crate::store::Conversation,
    /// Durability warning from creating the first chat of an empty workspace.
    pub chat_warning: Option<String>,
}

pub(super) fn load_workspace_bundle(store: &Store, path: &Path) -> Result<WorkspaceBundle, String> {
    let canonical = persist::validate_workspace_folder(path).map_err(|err| format!("{err:#}"))?;
    let memory = store
        .load_memory(&canonical)
        .map_err(|err| format!("{err:#}"))?;
    let book = CanvasBook::open(store, &canonical).map_err(|err| {
        format!(
            "The canvas list for this workspace couldn't be opened:\n\n{err:#}\n\nNothing was changed. Fix or move that file, then choose the folder again."
        )
    })?;
    let legacy_path = store
        .graph_path(&canonical)
        .map_err(|err| format!("{err:#}"))?;
    let active_path = book.active_path();
    let active_is_legacy = active_path == legacy_path;
    let active_canvas_name = book.active().name.clone();
    let loaded = book.open_canvas_graph(book.active_id()).map_err(|err| {
        format!(
            "The saved graph for canvas “{active_canvas_name}” couldn't be loaded from {}:\n\n{err:#}\n\nNothing was changed. Fix or move that file, then choose the folder again.",
            active_path.display()
        )
    })?;
    let LoadedCanvasGraph {
        graph: loaded_graph,
        handle: graph_handle,
        ..
    } = loaded;
    let (graph, graph_loaded) = match loaded_graph {
        Some(graph) => (graph, true),
        None if active_is_legacy => {
            // Fresh workspace or untouched legacy starter: keep showing the
            // starter until the first edit (or local-draft carry) materializes it.
            (Graph::starter(), false)
        }
        None => {
            return Err(format!(
                "The graph file for canvas “{active_canvas_name}” is missing from {}.\n\nNothing was changed. Restore that file or remove the canvas reference, then choose the folder again.",
                active_path.display()
            ));
        }
    };
    let untouched_workspace = !graph_loaded
        && active_is_legacy
        && book.canvases().len() == 1
        && book.actions().is_empty()
        && memory.trim().is_empty();

    let mut convs = store
        .list_conversations(&canonical)
        .map_err(|err| format!("The chats for this workspace couldn't be listed:\n\n{err:#}"))?;
    let had_conversations = !convs.is_empty();
    let mut chat_warning = None;
    if convs.is_empty() {
        let name = persist::next_chat_name(&convs);
        let (created, warning) = store
            .create_conversation_with_warning(&canonical, &name)
            .map_err(|err| {
                format!("Couldn't create the first chat for this workspace:\n\n{err:#}")
            })?;
        chat_warning = warning;
        // We just created the only conversation in this formerly empty
        // workspace; use it directly so a committed durability warning cannot
        // be lost in a redundant directory re-list.
        convs = vec![ConversationSummary::from(&created)];
    }
    let active_id = convs
        .first()
        .map(|chat| chat.id)
        .ok_or_else(|| "The workspace has no chats yet.".to_string())?;
    let conversation = store
        .open_conversation(&canonical, active_id)
        .map_err(|err| format!("The most recent chat couldn't be opened:\n\n{err:#}"))?;

    Ok(WorkspaceBundle {
        canonical,
        memory,
        graph,
        graph_loaded,
        draft_carry_eligible: untouched_workspace && !had_conversations,
        book,
        graph_handle,
        convs,
        active_id,
        conversation,
        chat_warning,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        AssistantBlock, ChatNavOutcome, ChatNavOutcomeCell, ComposerMode, DeleteChatRecovery,
        FailedMemoryDrafts, GRAPH_BUILD_HISTORICAL_LABEL, GRAPH_BUILD_HISTORICAL_NOTE, InlinePiece,
        InlineStyle, WorkspaceState, accepts_stop_click, apply_append_turn_outcome,
        graph_build_badge, parse_assistant_blocks, parse_inline, publish_chat_nav_outcome,
        rebind_active_conversation, recover_conversation_selection, take_chat_nav_outcome,
        wait_chat_nav_outcome,
    };
    use crate::store::{
        AppendTurnOutcome, ContinuationInfo, ContinuationReason, Conversation, ConversationId,
        ConversationSummary, Store,
    };
    use std::sync::{Arc, Condvar, Mutex};

    fn display(pieces: &[InlinePiece]) -> String {
        pieces.iter().map(|piece| piece.text.as_str()).collect()
    }

    #[test]
    fn stop_ignores_multiclick_trailing_clicks_but_accepts_single_click() {
        let mouse_click = |click_count| {
            gpui::ClickEvent::Mouse(gpui::MouseClickEvent {
                down: gpui::MouseDownEvent {
                    click_count,
                    ..Default::default()
                },
                up: gpui::MouseUpEvent {
                    click_count,
                    ..Default::default()
                },
            })
        };
        assert!(accepts_stop_click(&mouse_click(1)));
        assert!(accepts_stop_click(&gpui::ClickEvent::Keyboard(
            gpui::KeyboardClickEvent::default()
        )));
        // Second/third click of a double/triple click (for example a
        // click-through from the action panel's Run button) is ignored.
        assert!(!accepts_stop_click(&mouse_click(2)));
        assert!(!accepts_stop_click(&mouse_click(3)));
        // Both the press and release counts must be single clicks.
        assert!(!accepts_stop_click(&gpui::ClickEvent::Mouse(
            gpui::MouseClickEvent {
                down: gpui::MouseDownEvent {
                    click_count: 2,
                    ..Default::default()
                },
                up: gpui::MouseUpEvent {
                    click_count: 1,
                    ..Default::default()
                },
            }
        )));
    }

    #[test]
    fn inline_code_and_emphasis_strip_markers_and_keep_punctuation() {
        let pieces = parse_inline(
            "Run `cargo test` and **check** *this* _note_ ~~old~~.",
            InlineStyle::default(),
        );
        assert_eq!(display(&pieces), "Run cargo test and check this note old.");
        assert!(
            pieces
                .iter()
                .any(|p| p.text == "cargo test" && p.style.code)
        );
        assert!(pieces.iter().any(|p| p.text == "check" && p.style.bold));
        assert!(pieces.iter().any(|p| p.text == "this" && p.style.italic));
        assert!(pieces.iter().any(|p| p.text == "note" && p.style.italic));
        assert!(pieces.iter().any(|p| p.text == "old" && p.style.strike));
    }

    #[test]
    fn inline_code_keeps_trailing_period_attached_in_display_text() {
        let pieces = parse_inline("returns `None`.", InlineStyle::default());
        assert_eq!(display(&pieces), "returns None.");
        // The period remains in the same display text stream as `None`, so it
        // cannot wrap onto a line by itself even though it has its own run.
        let joined = pieces.iter().map(|p| p.text.as_str()).collect::<String>();
        assert!(joined.ends_with("None."));
    }

    #[test]
    fn unmatched_markers_and_word_underscores_stay_literal() {
        assert_eq!(
            display(&parse_inline("a `b and *c", InlineStyle::default())),
            "a `b and *c"
        );
        assert_eq!(
            display(&parse_inline("snake_case_name", InlineStyle::default())),
            "snake_case_name"
        );
        assert_eq!(
            display(&parse_inline(r"\*not italic\*", InlineStyle::default())),
            "*not italic*"
        );
    }

    #[test]
    fn links_and_html_are_plain_untrusted_text() {
        let input = "<b onclick=x>hi</b> [docs](https://example.com/a_b) <script>alert(1)</script>";
        let pieces = parse_inline(input, InlineStyle::default());
        assert_eq!(display(&pieces), input);
        assert!(pieces.iter().all(|p| p.style == InlineStyle::default()));
    }

    #[test]
    fn fenced_code_blocks_and_headings_split_into_blocks() {
        let blocks = parse_assistant_blocks(
            "# Title\nIntro\n\n```rust\nlet x = 1;\nlet y = 2;\n```\n## Next\n**Done**.",
        );
        assert_eq!(
            blocks,
            vec![
                AssistantBlock::Heading {
                    level: 1,
                    text: "Title".to_string()
                },
                AssistantBlock::Text(vec!["Intro".to_string()]),
                AssistantBlock::Code {
                    lines: vec!["let x = 1;".to_string(), "let y = 2;".to_string()]
                },
                AssistantBlock::Heading {
                    level: 2,
                    text: "Next".to_string()
                },
                AssistantBlock::Text(vec!["**Done**.".to_string()]),
            ]
        );
    }

    #[test]
    fn unclosed_code_fence_streams_as_code_until_it_closes() {
        let blocks = parse_assistant_blocks("Before\n```\nlet x = 1;");
        assert_eq!(
            blocks,
            vec![
                AssistantBlock::Text(vec!["Before".to_string()]),
                AssistantBlock::Code {
                    lines: vec!["let x = 1;".to_string()]
                },
            ]
        );
    }

    #[test]
    fn graph_build_history_labels_do_not_claim_ask_protects_the_build() {
        assert!(GRAPH_BUILD_HISTORICAL_LABEL.contains("HISTORICAL"));
        assert!(GRAPH_BUILD_HISTORICAL_LABEL.contains("RAN WITH BUILD ACCESS"));
        assert!(GRAPH_BUILD_HISTORICAL_NOTE.contains("already ran"));
        assert!(GRAPH_BUILD_HISTORICAL_NOTE.contains("only to new messages"));
        assert_eq!(graph_build_badge(false), "BUILD HISTORY");
        assert_eq!(graph_build_badge(true), "BUILD RUNNING");
        assert!(ComposerMode::Ask.hint().contains("Next message only"));
    }
    fn conversation_file(store: &Store, id: ConversationId) -> std::path::PathBuf {
        for entry in std::fs::read_dir(store.root().join("workspaces")).unwrap() {
            let path = entry
                .unwrap()
                .path()
                .join("conversations")
                .join(format!("{id}.json"));
            if path.exists() {
                return path;
            }
        }
        panic!("conversation file not found for {id}");
    }

    #[test]
    fn selection_recovery_skips_a_corrupt_sibling_and_falls_back_to_a_fresh_chat() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let store = Store::open_at(data.path()).unwrap();
        let corrupt = store
            .create_conversation(workspace.path(), "Corrupt")
            .unwrap();
        let good = store.create_conversation(workspace.path(), "Good").unwrap();
        std::fs::write(conversation_file(&store, corrupt.id), b"{not json").unwrap();

        let convs = vec![
            ConversationSummary::from(&corrupt),
            ConversationSummary::from(&good),
        ];
        let (created, opened, skipped, error) =
            recover_conversation_selection(&store, workspace.path(), &convs);
        assert!(created.is_none());
        assert_eq!(opened.as_ref().map(|chat| chat.id), Some(good.id));
        assert!(error.is_none());
        assert_eq!(skipped.len(), 1);
        assert!(skipped[0].contains("Corrupt"), "{:?}", skipped);

        // If every remaining file is unreadable, create a fresh replacement
        // instead of leaving active selection pointing at a vanished or broken
        // chat. The corrupt file itself is left untouched.
        let only_corrupt = vec![ConversationSummary::from(&corrupt)];
        let (created, opened, skipped, error) =
            recover_conversation_selection(&store, workspace.path(), &only_corrupt);
        assert!(opened.is_none());
        assert!(error.is_none());
        assert_eq!(skipped.len(), 1);
        let created = created.expect("replacement chat");
        assert_eq!(created.name, "Chat 1");
        assert!(created.entries.is_empty());

        // Empty workspace after deleting the last chat also creates a replacement.
        let (created, opened, skipped, error) =
            recover_conversation_selection(&store, workspace.path(), &[]);
        assert!(opened.is_none());
        assert!(error.is_none());
        assert!(skipped.is_empty());
        assert_eq!(created.expect("replacement").name, "Chat 1");
    }

    #[test]
    fn failed_memory_save_draft_recovers_across_interfaces_without_cross_workspace_leak() {
        let data = tempfile::tempdir().unwrap();
        let store = Store::open_at(data.path()).unwrap();
        let ws_a = tempfile::tempdir().unwrap();
        let ws_b = tempfile::tempdir().unwrap();
        let draft_text = "x".repeat(1024 * 1024 + 1);
        let err = store
            .save_memory(ws_a.path(), &draft_text)
            .expect_err("oversized memory must fail deterministically")
            .to_string();
        assert!(err.contains("exceeding"), "{err}");
        let message = format!("Couldn't save workspace memory: {err}");

        // Simulate a background failure completing while another overlay is
        // already up (or after the workspace switched): the draft is kept
        // bound only to workspace A.
        let mut drafts = FailedMemoryDrafts::default();
        drafts.record(ws_a.path(), draft_text.clone(), message);
        assert!(store.load_memory(ws_a.path()).unwrap().is_empty());
        assert!(drafts.get(ws_b.path()).is_none());

        // A failed draft's newest edits survive close/reopen of its dialog,
        // while typing in a workspace with no failed draft is not retained.
        drafts.update_text(ws_a.path(), "edited recovery A".to_string());
        assert_eq!(
            drafts.get(ws_a.path()).expect("A recovery draft").text,
            "edited recovery A"
        );
        drafts.update_text(ws_b.path(), "ordinary B typing".to_string());
        assert!(drafts.get(ws_b.path()).is_none());

        // A newer successful save clears A's old failure draft so reopening
        // cannot clobber the newer memory; B's draft (if any) is untouched.
        drafts.record(ws_b.path(), "draft B".to_string(), "B failed".to_string());
        store.save_memory(ws_a.path(), "newer saved A").unwrap();
        drafts.clear(ws_a.path());
        assert!(drafts.get(ws_a.path()).is_none());
        assert_eq!(
            drafts.get(ws_b.path()).expect("B recovery draft").text,
            "draft B"
        );

        // Explicit discard clears only the selected workspace's draft.
        drafts.clear(ws_b.path());
        assert!(drafts.get(ws_b.path()).is_none());
    }

    #[test]
    fn committed_delete_outcome_is_applied_after_close_settle_and_retry_is_noop() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let store = Store::open_at(data.path()).unwrap();
        let old = store
            .create_conversation(workspace.path(), "Old active")
            .unwrap();
        let keep = store
            .create_conversation(workspace.path(), "Keep sibling")
            .unwrap();
        let old_id = old.id;
        let keep_id = keep.id;
        let ws_path = workspace.path().to_path_buf();
        let mut ws = WorkspaceState {
            path: ws_path.clone(),
            name: "ws".to_string(),
            memory: String::new(),
            convs: vec![
                ConversationSummary::from(&old),
                ConversationSummary::from(&keep),
            ],
            active_conv: Some(old_id),
            conversation: Some(old),
            pending_entries: Vec::new(),
            pending_conv: None,
        };

        // Background delete commits on disk and prepares the replacement before
        // close/quit settles the shared outcome.
        let cell: ChatNavOutcomeCell = Arc::new((Mutex::new(None), Condvar::new()));
        let slot = cell.clone();
        let job_store = store.clone();
        let job_ws = ws_path.clone();
        let producer = std::thread::spawn(move || {
            let warning = job_store
                .delete_conversation_with_warning(&job_ws, old_id)
                .expect("delete commits");
            let opened = Some(
                job_store
                    .open_conversation(&job_ws, keep_id)
                    .expect("replacement opens"),
            );
            publish_chat_nav_outcome(
                &slot,
                ChatNavOutcome::Delete {
                    removed_name: "Old active".to_string(),
                    result: Ok(DeleteChatRecovery {
                        warning,
                        created: None,
                        opened,
                        skipped_errors: Vec::new(),
                        create_warning: None,
                        recovery_error: None,
                    }),
                },
            );
        });
        producer.join().expect("delete worker");

        let outcome = wait_chat_nav_outcome(&cell).expect("delete outcome");
        let ChatNavOutcome::Delete {
            result: Ok(recovery),
            ..
        } = outcome
        else {
            panic!("expected successful delete recovery");
        };
        assert!(ws.apply_delete_chat_recovery(old_id, &recovery));
        assert_eq!(ws.active_conv, Some(keep_id));
        assert_eq!(ws.conversation.as_ref().map(|chat| chat.id), Some(keep_id));
        assert!(ws.convs.iter().all(|chat| chat.id != old_id));
        assert!(
            store.open_conversation(workspace.path(), old_id).is_err(),
            "the deletion already committed on disk"
        );
        // A foreground completion or later close retry cannot apply/discard it
        // again, and a live app kept open by a later close failure stays on the
        // replacement rather than pointing at the deleted file.
        assert!(take_chat_nav_outcome(&cell).is_none());
        assert!(take_chat_nav_outcome(&cell).is_none());
        assert_eq!(ws.active_conv, Some(keep_id));

        // Failed delete outcomes leave the active selection untouched.
        let failed_cell: ChatNavOutcomeCell = Arc::new((Mutex::new(None), Condvar::new()));
        publish_chat_nav_outcome(
            &failed_cell,
            ChatNavOutcome::Delete {
                removed_name: "Keep sibling".to_string(),
                result: Err("permission denied".to_string()),
            },
        );
        let failed = wait_chat_nav_outcome(&failed_cell).expect("failed delete outcome");
        assert!(matches!(
            failed,
            ChatNavOutcome::Delete { result: Err(_), .. }
        ));
        assert_eq!(ws.active_conv, Some(keep_id));
        assert!(take_chat_nav_outcome(&failed_cell).is_none());
    }

    #[test]
    fn continuation_flush_rebinds_active_chat_for_ask_build_and_keeps_stale_guards() {
        let old = ConversationId::new();
        let original = Conversation {
            id: old,
            name: "Chat 1".to_string(),
            created_at_ms: 1,
            updated_at_ms: 1,
            entries: Vec::new(),
        };
        let ws_path = std::path::PathBuf::from("/tmp/ws");
        let mut ws = WorkspaceState {
            path: ws_path.clone(),
            name: "ws".to_string(),
            memory: String::new(),
            convs: vec![ConversationSummary::from(&original)],
            active_conv: Some(old),
            conversation: Some(original.clone()),
            pending_entries: Vec::new(),
            pending_conv: None,
        };
        ws.remember_pending_tail(old, vec![crate::store::TranscriptEntry::user("pending")]);

        // A synchronous flush writes the pending turn into a continuation and
        // rotates active_conv away from the id captured before flush.
        let new_id = ConversationId::new();
        let continuation = Conversation {
            id: new_id,
            name: "Chat 1 (continued)".to_string(),
            created_at_ms: 2,
            updated_at_ms: 2,
            entries: vec![
                crate::store::TranscriptEntry::user("pending"),
                crate::store::TranscriptEntry::assistant("reply"),
            ],
        };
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
        assert!(notice.continuation.is_some());
        assert_eq!(ws.active_conv, Some(new_id));

        let rebound = rebind_active_conversation(Some(&ws), &ws_path).expect("rebound chat");
        assert_eq!(rebound, new_id);
        assert_ne!(rebound, old);
        // The original stale guards remain active for other workspaces and a
        // missing active chat; helpers never clear the composer draft.
        assert!(rebind_active_conversation(Some(&ws), std::path::Path::new("/tmp/other")).is_err());
        assert!(rebind_active_conversation(None, &ws_path).is_err());
        ws.active_conv = None;
        ws.conversation = None;
        assert!(rebind_active_conversation(Some(&ws), &ws_path).is_err());
    }
}

#[cfg(test)]
mod render_cache_tests {
    use super::{
        ChatRenderState, Conversation, ConversationId, EntryKind, HashSet, ListMutation,
        LiveSegment, LiveStructure, MARKDOWN_CACHE_MAX_BYTES, MARKDOWN_CACHE_MAX_ENTRIES,
        MarkdownCache, ParsedBlockView, PathBuf, Rc, RowMeta, RowSource, SidebarElideCache,
        SidebarElideEntry, TranscriptEntry, WorkspaceState, build_history_rows, elide_cache_hash,
        history_key_for, parse_entry_for_display, transcript_follow_within,
    };
    use gpui::{ListOffset, px};
    use std::time::Instant;

    fn synthetic_workspace(entry_count: usize) -> WorkspaceState {
        let id = ConversationId::new();
        let entries = (0..entry_count)
            .map(|index| {
                if index % 2 == 0 {
                    TranscriptEntry::user(format!("Question {index}: summarize the workspace"))
                } else {
                    TranscriptEntry::assistant(format!(
                        "## Reply {index}\nParagraph with `inline` and **bold** text.\n\n```rust\nfn row_{index}() -> usize {{ {index} }}\n```"
                    ))
                }
            })
            .collect::<Vec<_>>();
        WorkspaceState {
            path: PathBuf::from("/tmp/aero-render-test"),
            name: "Render test".to_string(),
            memory: String::new(),
            convs: Vec::new(),
            active_conv: Some(id),
            conversation: Some(Conversation {
                id,
                name: "Synthetic history".to_string(),
                created_at_ms: 1,
                updated_at_ms: 2,
                entries,
            }),
            pending_entries: Vec::new(),
            pending_conv: None,
        }
    }

    fn live_key_for(run_id: u64, segments: &[LiveSegment]) -> LiveStructure {
        LiveStructure {
            run_id,
            user_len: 8,
            segment_count: segments.len(),
            last_kind: segments.last().map(|segment| match segment {
                LiveSegment::Text(_) => 0,
                LiveSegment::Tool(_) => 1,
                LiveSegment::Status(_) => 2,
                LiveSegment::Error(_) => 3,
            }),
        }
    }

    fn live_tail_len(segments: &[LiveSegment]) -> usize {
        match segments.last() {
            Some(LiveSegment::Text(text))
            | Some(LiveSegment::Tool(text))
            | Some(LiveSegment::Status(text))
            | Some(LiveSegment::Error(text)) => text.len(),
            None => 8,
        }
    }

    fn sync_transcript(
        state: &ChatRenderState,
        ws: &WorkspaceState,
        run_id: u64,
        segments: Option<&[LiveSegment]>,
        expanded: &HashSet<usize>,
    ) -> (usize, Vec<ListMutation>) {
        let live_key = segments.map(|segments| live_key_for(run_id, segments));
        let live_tail = segments.map(live_tail_len);
        state.sync_transcript_with_mutations(
            Some(ws.path.as_path()),
            ws.active_conv,
            Some(ws),
            history_key_for(Some(ws)),
            live_key,
            segments,
            live_tail,
            expanded,
        )
    }

    fn meta(state: &ChatRenderState, index: usize) -> Option<RowMeta> {
        state.transcript.borrow().meta_at(index)
    }

    fn scroll_top(state: &ChatRenderState) -> ListOffset {
        state.transcript_list.logical_scroll_top()
    }

    fn work_counts(state: &ChatRenderState) -> (usize, usize) {
        let cache = state.transcript.borrow();
        (cache.work.history_rows_built, cache.work.live_rows_built)
    }

    fn transcript_entries_for_turn(
        segments: &[LiveSegment],
        stopped: bool,
    ) -> Vec<TranscriptEntry> {
        let mut entries = vec![TranscriptEntry::user("prompt")];
        for segment in segments {
            match segment {
                LiveSegment::Status(_) => {}
                LiveSegment::Text(text) => entries.push(TranscriptEntry::assistant(text.clone())),
                LiveSegment::Tool(text) => entries.push(TranscriptEntry::tool(text.clone())),
                LiveSegment::Error(text) => entries.push(TranscriptEntry::error(text.clone())),
            }
        }
        if stopped {
            let has_body = segments
                .iter()
                .any(|segment| !matches!(segment, LiveSegment::Status(_)));
            entries.push(TranscriptEntry::tool(if has_body {
                "Stopped by user.".to_string()
            } else {
                "Stopped by user before a reply was produced.".to_string()
            }));
        }
        entries
    }

    fn commit_turn(ws: &mut WorkspaceState, segments: &[LiveSegment], stopped: bool) {
        let id = ws.active_conv.expect("active conversation");
        ws.pending_conv = Some(id);
        ws.pending_entries = transcript_entries_for_turn(segments, stopped);
    }

    #[test]
    fn large_history_metadata_keeps_every_entry_and_groups() {
        let ws = synthetic_workspace(2_000);
        let rows = build_history_rows(Some(&ws));
        assert_eq!(rows.len(), 2_000);
        assert_eq!(rows[0].source, RowSource::Stored(0));
        assert_eq!(rows[1].source, RowSource::Stored(1));
        assert_eq!(rows[1_999].source, RowSource::Stored(1_999));
        assert!(!rows[0].group_last, "user row is followed by its reply");
        assert!(
            rows[1].group_last,
            "reply ends the turn before the next user row"
        );
        assert!(rows[1_999].group_last);
        let key = history_key_for(Some(&ws));
        assert_eq!(key.stored_len, 2_000);
        assert_eq!(key.pending_len, 0);
        assert!(key.stored_last.is_some());
    }

    #[test]
    fn markdown_cache_is_bounded_and_reuses_parsed_entries() {
        let mut cache = MarkdownCache::default();
        let text = "# Heading\nBody with `code` and **bold**.\n\n```rust\nfn main() {}\n```";
        let first = cache.get_or_parse(RowSource::Stored(0), 0, text);
        let second = cache.get_or_parse(RowSource::Stored(0), 0, text);
        assert!(Rc::ptr_eq(&first, &second));
        assert_eq!(cache.len(), 1);
        assert_eq!(first.blocks.len(), 3);
        match &first.blocks[2] {
            ParsedBlockView::Code { joined } => assert_eq!(joined.as_ref(), "fn main() {}"),
            _ => panic!("expected fenced code block"),
        }
        for index in 1..500 {
            let large = format!("Reply {index}\n{}", "line of text\n".repeat(20));
            cache.get_or_parse(RowSource::Stored(index), 0, &large);
        }
        assert!(cache.len() <= MARKDOWN_CACHE_MAX_ENTRIES);
        assert!(cache.retained_bytes() <= MARKDOWN_CACHE_MAX_BYTES);
        assert!(cache.len() > 0);

        // Growing live text replaces one slot instead of hoarding every
        // streamed prefix in the cache.
        let mut live_cache = MarkdownCache::default();
        live_cache.get_or_parse(RowSource::LiveSegment(0), 1, "first");
        let grown = live_cache.get_or_parse(RowSource::LiveSegment(0), 1, "first plus more");
        assert_eq!(live_cache.len(), 1);
        match &grown.blocks[0] {
            ParsedBlockView::Text { display, .. } => {
                assert_eq!(display.as_ref(), "first plus more")
            }
            _ => panic!("expected a text block"),
        }

        // Repainting an unchanged huge live row must reuse the parsed entry,
        // not reparse or retain a second copy of the growing text.
        let mut huge_cache = MarkdownCache::default();
        let huge = "a long unchanged streaming line with `code` and **bold**\n".repeat(6_000);
        let first = huge_cache.get_or_parse(RowSource::LiveSegment(3), 9, &huge);
        for _ in 0..100 {
            let again = huge_cache.get_or_parse(RowSource::LiveSegment(3), 9, &huge);
            assert!(
                Rc::ptr_eq(&first, &again),
                "unchanged huge live row repaint must reuse the parsed Rc"
            );
        }
        assert_eq!(huge_cache.len(), 1);
        assert!(huge_cache.retained_bytes() <= MARKDOWN_CACHE_MAX_BYTES);
    }

    #[test]
    fn synthetic_live_updates_touch_only_boundary_and_new_rows() {
        let ws = synthetic_workspace(2_000);
        let state = ChatRenderState::new();
        let empty = HashSet::new();

        // Initial render: one reset for 2,000 history rows.
        let (total, initial) = sync_transcript(&state, &ws, 1, None, &empty);
        assert_eq!(total, 2_000);
        assert_eq!(initial, vec![ListMutation::Reset(2_000)]);
        assert_eq!(work_counts(&state), (2_000, 0));

        // A live run starts: only the new live rows + indicator are appended.
        let mut segments = vec![LiveSegment::Text("hello".to_string())];
        let (total, started) = sync_transcript(&state, &ws, 1, Some(&segments), &empty);
        assert_eq!(total, 2_003);
        assert_eq!(
            started,
            vec![ListMutation::Splice {
                old_range: 2_000..2_000,
                count: 3
            }]
        );
        assert_eq!(work_counts(&state), (2_000, 2));
        assert_eq!(meta(&state, 2_000).unwrap().source, RowSource::LiveUser);
        assert!(!meta(&state, 2_000).unwrap().group_last);
        assert_eq!(
            meta(&state, 2_001).unwrap().source,
            RowSource::LiveSegment(0)
        );
        assert!(meta(&state, 2_001).unwrap().group_last);
        assert_eq!(
            meta(&state, 2_002).unwrap().source,
            RowSource::PendingIndicator
        );

        // Streaming token growth: only the last live row is invalidated.
        segments[0] = LiveSegment::Text("hello world".to_string());
        let (total, grown) = sync_transcript(&state, &ws, 1, Some(&segments), &empty);
        assert_eq!(total, 2_003);
        assert_eq!(
            grown,
            vec![ListMutation::Splice {
                old_range: 2_001..2_002,
                count: 1
            }]
        );
        assert_eq!(work_counts(&state), (2_000, 2));

        // A tool segment is appended: only the previous last row changes its
        // group spacing and the one new row is inserted.
        segments.push(LiveSegment::Tool("ls".to_string()));
        let (total, tool) = sync_transcript(&state, &ws, 1, Some(&segments), &empty);
        assert_eq!(total, 2_004);
        assert_eq!(
            tool,
            vec![ListMutation::Splice {
                old_range: 2_001..2_002,
                count: 2
            }]
        );
        assert_eq!(work_counts(&state), (2_000, 3));
        let assistant = meta(&state, 2_001).unwrap();
        assert_eq!(assistant.source, RowSource::LiveSegment(0));
        assert_eq!(assistant.kind, EntryKind::Assistant);
        assert!(!assistant.group_last);
        let tool_row = meta(&state, 2_002).unwrap();
        assert_eq!(tool_row.source, RowSource::LiveSegment(1));
        assert_eq!(tool_row.kind, EntryKind::Tool);
        assert!(tool_row.group_last);

        // A status segment is a muted Tool row; only boundary + new row splice.
        segments.push(LiveSegment::Status("thinking".to_string()));
        let (total, status) = sync_transcript(&state, &ws, 1, Some(&segments), &empty);
        assert_eq!(total, 2_005);
        assert_eq!(
            status,
            vec![ListMutation::Splice {
                old_range: 2_002..2_003,
                count: 2
            }]
        );
        assert_eq!(work_counts(&state), (2_000, 4));
        assert!(!meta(&state, 2_002).unwrap().group_last);
        let status_row = meta(&state, 2_003).unwrap();
        assert_eq!(status_row.source, RowSource::LiveSegment(2));
        assert_eq!(status_row.kind, EntryKind::Tool);
        assert!(status_row.is_status);
        assert!(status_row.group_last);

        // Error segments keep their Error kind and source identity.
        segments.push(LiveSegment::Error("backend failed".to_string()));
        let (total, error) = sync_transcript(&state, &ws, 1, Some(&segments), &empty);
        assert_eq!(total, 2_006);
        assert_eq!(
            error,
            vec![ListMutation::Splice {
                old_range: 2_003..2_004,
                count: 2
            }]
        );
        assert_eq!(work_counts(&state), (2_000, 5));
        assert!(!meta(&state, 2_003).unwrap().group_last);
        let error_row = meta(&state, 2_004).unwrap();
        assert_eq!(error_row.source, RowSource::LiveSegment(3));
        assert_eq!(error_row.kind, EntryKind::Error);
        assert!(!error_row.is_status);
        assert!(error_row.group_last);
        assert_eq!(
            meta(&state, 2_005).unwrap().source,
            RowSource::PendingIndicator
        );

        // Expanding an action entry invalidates only that row, not history.
        let expanded = HashSet::from([2_000usize]);
        let (total, toggled) = sync_transcript(&state, &ws, 1, Some(&segments), &expanded);
        assert_eq!(total, 2_006);
        assert_eq!(
            toggled,
            vec![ListMutation::Splice {
                old_range: 2_000..2_001,
                count: 1
            }]
        );
        assert_eq!(meta(&state, 2_000).unwrap().source, RowSource::LiveUser);
        assert_eq!(work_counts(&state), (2_000, 5));

        // The next tick without a toggle is a complete no-op.
        let (_, idle) = sync_transcript(&state, &ws, 1, Some(&segments), &expanded);
        assert!(idle.is_empty());

        // Appending while expanded keeps the expansion anchored to the same
        // live user row and does not re-splice or rebuild earlier live rows.
        segments.push(LiveSegment::Tool("final".to_string()));
        let (total, appended) = sync_transcript(&state, &ws, 1, Some(&segments), &expanded);
        assert_eq!(total, 2_007);
        assert_eq!(
            appended,
            vec![ListMutation::Splice {
                old_range: 2_004..2_005,
                count: 2
            }]
        );
        assert_eq!(work_counts(&state), (2_000, 6));
        for (segment_index, segment) in segments.iter().enumerate() {
            let row = meta(&state, 2_001 + segment_index).unwrap();
            assert_eq!(row.source, RowSource::LiveSegment(segment_index));
            assert_eq!(
                row.kind,
                match segment {
                    LiveSegment::Text(_) => EntryKind::Assistant,
                    LiveSegment::Tool(_) | LiveSegment::Status(_) => EntryKind::Tool,
                    LiveSegment::Error(_) => EntryKind::Error,
                }
            );
            assert_eq!(row.group_last, segment_index + 1 == segments.len());
        }
        assert_eq!(meta(&state, 2_000).unwrap().source, RowSource::LiveUser);
        assert_eq!(
            meta(&state, 2_006).unwrap().source,
            RowSource::PendingIndicator
        );

        // Switching chats resets the list/cache once and clears parsed markdown.
        let empty_ws = synthetic_workspace(0);
        let (total, switched) = sync_transcript(&state, &empty_ws, 2, None, &HashSet::new());
        assert_eq!(total, 1);
        assert_eq!(switched, vec![ListMutation::Reset(1)]);
        assert_eq!(state.transcript.borrow().markdown.len(), 0);
    }

    #[test]
    fn real_list_anchor_survives_large_live_additions_finalize_and_commit() {
        let mut ws = synthetic_workspace(2_000);
        let state = ChatRenderState::new();
        let empty = HashSet::new();
        let (_, initial) = sync_transcript(&state, &ws, 1, None, &empty);
        assert_eq!(initial, vec![ListMutation::Reset(2_000)]);
        let history_len = 2_000usize;

        let mut segments = vec![
            LiveSegment::Status("thinking".to_string()),
            LiveSegment::Text("streaming".to_string()),
            LiveSegment::Tool("t0".to_string()),
        ];
        let (total, _) = sync_transcript(&state, &ws, 1, Some(&segments), &empty);
        assert_eq!(total, history_len + (1 + segments.len()) + 1);
        let work_before_loop = work_counts(&state);

        // Manually anchor inside the live turn on the assistant row (after a
        // status row that will be dropped when the turn persists).
        let anchor_index = history_len + 2;
        state.transcript_list.scroll_to(ListOffset {
            item_ix: anchor_index,
            offset_in_item: px(17.),
        });
        assert_eq!(scroll_top(&state).item_ix, anchor_index);
        assert_eq!(scroll_top(&state).offset_in_item, px(17.));

        for step in 0..200usize {
            let old_segment_count = segments.len();
            let boundary_abs = history_len + old_segment_count;
            segments.push(LiveSegment::Tool(format!("tool step {step}")));
            let (total, mutations) = sync_transcript(&state, &ws, 1, Some(&segments), &empty);
            assert_eq!(total, history_len + (1 + segments.len()) + 1);
            assert_eq!(
                mutations,
                vec![ListMutation::Splice {
                    old_range: boundary_abs..boundary_abs + 1,
                    count: 2
                }],
                "append-only live update must splice only the boundary row + new row"
            );
            let top = scroll_top(&state);
            assert_eq!(top.item_ix, anchor_index);
            assert_eq!(top.offset_in_item, px(17.));
            assert_eq!(
                state.transcript_list.item_count(),
                history_len + (1 + segments.len()) + 1
            );
            assert_eq!(
                meta(&state, boundary_abs).unwrap().source,
                RowSource::LiveSegment(old_segment_count - 1)
            );
            assert!(!meta(&state, boundary_abs).unwrap().group_last);
            let added = meta(&state, boundary_abs + 1).unwrap();
            assert_eq!(added.source, RowSource::LiveSegment(old_segment_count));
            assert_eq!(added.kind, EntryKind::Tool);
            assert!(added.group_last);
        }

        // Across 200 tool rows only the 200 new rows were built, and no
        // history metadata was rebuilt or spliced.
        let work_after_loop = work_counts(&state);
        assert_eq!(
            work_after_loop.0 - work_before_loop.0,
            0,
            "history rows must not be rebuilt during live updates"
        );
        assert_eq!(
            work_after_loop.1 - work_before_loop.1,
            200,
            "each appended tool/status segment builds only its own RowMeta"
        );
        for (segment_index, _segment) in segments.iter().enumerate() {
            let row = meta(&state, history_len + 1 + segment_index).unwrap();
            assert_eq!(row.source, RowSource::LiveSegment(segment_index));
            assert_eq!(row.group_last, segment_index + 1 == segments.len());
            if segment_index == 0 {
                assert!(row.is_status);
            } else {
                assert!(!row.is_status);
            }
        }
        assert_eq!(scroll_top(&state).item_ix, anchor_index);
        assert_eq!(scroll_top(&state).offset_in_item, px(17.));

        // Finalize normally: the live tail becomes pending entries with status
        // rows removed, preserving the manual anchor/offset on the same row.
        commit_turn(&mut ws, &segments, false);
        let pending_len = ws.pending_entries.len();
        let old_total = history_len + (1 + segments.len()) + 1;
        let (total, finalized) = sync_transcript(&state, &ws, 1, None, &empty);
        assert_eq!(total, history_len + pending_len);
        assert_eq!(
            finalized,
            vec![ListMutation::Splice {
                old_range: history_len..old_total,
                count: pending_len
            }]
        );
        let work_after_finalize = work_counts(&state);
        assert_eq!(
            work_after_finalize.0 - work_after_loop.0,
            pending_len,
            "finalize builds only new pending rows, never the 2,000 stored rows"
        );
        assert_eq!(work_after_finalize.1, work_after_loop.1);
        // Live assistant was segment 1 (after the dropped status) -> Pending(1).
        assert_eq!(scroll_top(&state).item_ix, history_len + 1);
        assert_eq!(scroll_top(&state).offset_in_item, px(17.));
        let anchored = meta(&state, history_len + 1).unwrap();
        assert_eq!(anchored.source, RowSource::Pending(1));
        assert_eq!(anchored.kind, EntryKind::Assistant);
        assert!(!anchored.in_flight);
        assert!(!anchored.group_last);
        let first_pending = meta(&state, history_len).unwrap();
        assert_eq!(first_pending.source, RowSource::Pending(0));
        assert_eq!(first_pending.kind, EntryKind::User);
        assert!(!first_pending.group_last);
        let last_pending = meta(&state, total - 1).unwrap();
        assert!(last_pending.group_last);
        assert_eq!(ws.pending_entries[1].kind, EntryKind::Assistant);
        assert_eq!(ws.pending_entries[1].text, "streaming");
        assert_eq!(state.transcript_list.item_count(), total);

        // Committing pending to stored rewrites only the converted tail and
        // keeps both the anchor index and its intra-row pixel offset.
        let pending = std::mem::take(&mut ws.pending_entries);
        ws.pending_conv = None;
        if let Some(conversation) = ws.conversation.as_mut() {
            conversation.entries.extend(pending);
        }
        let (total, committed) = sync_transcript(&state, &ws, 1, None, &empty);
        assert_eq!(total, history_len + pending_len);
        assert_eq!(
            committed,
            vec![ListMutation::Splice {
                old_range: history_len..history_len + pending_len,
                count: pending_len
            }]
        );
        let work_after_commit = work_counts(&state);
        assert_eq!(
            work_after_commit.0 - work_after_finalize.0,
            pending_len,
            "commit rebuilds only converted pending rows, not stored prefix"
        );
        assert_eq!(scroll_top(&state).item_ix, history_len + 1);
        assert_eq!(scroll_top(&state).offset_in_item, px(17.));
        let stored = meta(&state, history_len + 1).unwrap();
        assert_eq!(stored.source, RowSource::Stored(history_len + 1));
        assert!(stored.timestamp_ms.is_some());
        assert!(!stored.group_last);
        assert_eq!(
            meta(&state, history_len).unwrap().source,
            RowSource::Stored(history_len)
        );
        assert!(!meta(&state, history_len).unwrap().group_last);
        assert!(meta(&state, total - 1).unwrap().group_last);
    }

    #[test]
    fn stopped_and_error_transition_preserves_anchor_sources_and_groups() {
        let mut ws = synthetic_workspace(5);
        let state = ChatRenderState::new();
        let empty = HashSet::new();
        let history_len = 5usize;
        sync_transcript(&state, &ws, 1, None, &empty);

        let segments = vec![
            LiveSegment::Status("working".to_string()),
            LiveSegment::Error("backend failed".to_string()),
        ];
        let (total, _) = sync_transcript(&state, &ws, 1, Some(&segments), &empty);
        assert_eq!(total, history_len + (1 + segments.len()) + 1);
        // Anchor on the live Error row after a Status row.
        let anchor_index = history_len + 2;
        state.transcript_list.scroll_to(ListOffset {
            item_ix: anchor_index,
            offset_in_item: px(13.),
        });
        assert_eq!(meta(&state, anchor_index).unwrap().kind, EntryKind::Error);

        commit_turn(&mut ws, &segments, true);
        assert_eq!(ws.pending_entries.len(), 3);
        let old_total = history_len + (1 + segments.len()) + 1;
        let (total, mutations) = sync_transcript(&state, &ws, 1, None, &empty);
        assert_eq!(total, history_len + 3);
        assert_eq!(
            mutations,
            vec![ListMutation::Splice {
                old_range: history_len..old_total,
                count: 3
            }]
        );
        // Status is dropped: live Error row at H+2 maps to Pending(1) at H+1.
        assert_eq!(scroll_top(&state).item_ix, history_len + 1);
        assert_eq!(scroll_top(&state).offset_in_item, px(13.));
        let error_row = meta(&state, history_len + 1).unwrap();
        assert_eq!(error_row.source, RowSource::Pending(1));
        assert_eq!(error_row.kind, EntryKind::Error);
        assert!(!error_row.is_status);
        assert!(!error_row.group_last);
        assert_eq!(ws.pending_entries[1].text, "backend failed");
        let stopped_row = meta(&state, history_len + 2).unwrap();
        assert_eq!(stopped_row.source, RowSource::Pending(2));
        assert_eq!(stopped_row.kind, EntryKind::Tool);
        assert!(stopped_row.group_last);
        let user_row = meta(&state, history_len).unwrap();
        assert_eq!(user_row.source, RowSource::Pending(0));
        assert_eq!(user_row.kind, EntryKind::User);
        assert!(!user_row.group_last);
        assert_eq!(state.transcript_list.item_count(), total);
    }

    #[test]
    fn real_list_send_from_scrolled_up_jumps_to_bottom_and_follows_tail() {
        let mut ws = synthetic_workspace(500);
        let state = ChatRenderState::new();
        let empty = HashSet::new();
        let (total, _) = sync_transcript(&state, &ws, 1, None, &empty);
        assert_eq!(total, 500);

        // Manual far-up anchor in history.
        state.transcript_list.scroll_to(ListOffset {
            item_ix: 120,
            offset_in_item: px(24.),
        });
        assert_eq!(scroll_top(&state).item_ix, 120);
        assert_eq!(scroll_top(&state).offset_in_item, px(24.));
        assert!(!state.transcript_is_near_bottom());

        // A streaming tick does not follow while manually scrolled far up.
        if state.transcript_is_near_bottom() {
            state.scroll_transcript_to_bottom();
        }
        assert_eq!(scroll_top(&state).item_ix, 120);
        assert_eq!(scroll_top(&state).offset_in_item, px(24.));

        // Send programmatically scrolls the real ListState to the bottom even
        // when the reader was scrolled up.
        state.scroll_transcript_to_bottom();
        assert_eq!(scroll_top(&state).item_ix, 500);
        assert_eq!(scroll_top(&state).offset_in_item, px(0.));
        assert!(state.transcript_is_near_bottom());

        let mut segments = vec![LiveSegment::Text("answer".to_string())];
        let (total, started) = sync_transcript(&state, &ws, 7, Some(&segments), &empty);
        assert_eq!(total, 503);
        assert_eq!(
            started,
            vec![ListMutation::Splice {
                old_range: 500..500,
                count: 3
            }]
        );
        assert_eq!(scroll_top(&state).item_ix, 503);
        assert!(state.transcript_is_near_bottom());

        // Text growth keeps the bottom anchor pinned.
        segments[0] = LiveSegment::Text("answer grows".to_string());
        let (total, grown) = sync_transcript(&state, &ws, 7, Some(&segments), &empty);
        assert_eq!(total, 503);
        assert_eq!(
            grown,
            vec![ListMutation::Splice {
                old_range: 501..502,
                count: 1
            }]
        );
        assert_eq!(scroll_top(&state).item_ix, 503);

        // Appending a tool row keeps following the bottom.
        segments.push(LiveSegment::Tool("t".to_string()));
        let (total, appended) = sync_transcript(&state, &ws, 7, Some(&segments), &empty);
        assert_eq!(total, 504);
        assert_eq!(
            appended,
            vec![ListMutation::Splice {
                old_range: 501..502,
                count: 2
            }]
        );
        assert_eq!(scroll_top(&state).item_ix, 504);

        // Finalization keeps the bottom anchor at the new bottom.
        commit_turn(&mut ws, &segments, false);
        let pending_len = ws.pending_entries.len();
        let (total, finalized) = sync_transcript(&state, &ws, 7, None, &empty);
        assert_eq!(total, 500 + pending_len);
        assert_eq!(
            finalized,
            vec![ListMutation::Splice {
                old_range: 500..504,
                count: pending_len
            }]
        );
        assert_eq!(scroll_top(&state).item_ix, total);
        assert!(state.transcript_is_near_bottom());

        // The intended follow threshold is inclusive at 80px.
        assert!(transcript_follow_within(px(0.)));
        assert!(transcript_follow_within(px(79.5)));
        assert!(transcript_follow_within(px(80.)));
        assert!(!transcript_follow_within(px(80.5)));
        assert!(!transcript_follow_within(px(240.)));
    }

    #[test]
    fn synthetic_history_tick_work_is_bounded() {
        let ws = synthetic_workspace(2_000);
        let history_rows = build_history_rows(Some(&ws));
        let entries = &ws.conversation.as_ref().unwrap().entries;

        let started = Instant::now();
        let mut fresh_parsed = 0usize;
        for entry in entries.iter() {
            if entry.kind == EntryKind::Assistant {
                let parsed = parse_entry_for_display(&entry.text);
                fresh_parsed += parsed.blocks.len();
            }
        }
        let old_per_frame = started.elapsed();

        let mut cache = MarkdownCache::default();
        for (index, entry) in entries.iter().enumerate() {
            if entry.kind == EntryKind::Assistant {
                cache.get_or_parse(RowSource::Stored(index), 0, &entry.text);
            }
        }
        let mut live_text = String::new();
        let started = Instant::now();
        let mut cached_blocks = 0usize;
        for frame in 0..100 {
            // A tick only asks for the visible stored row(s) near the live tail;
            // history hits reuse the bounded cache. The live row grows by one
            // streaming chunk and only its own cache slot is reparsed.
            let visible_index =
                entries
                    .iter()
                    .enumerate()
                    .rev()
                    .take(4)
                    .find_map(|(index, entry)| {
                        (entry.kind == EntryKind::Assistant).then_some((index, entry))
                    });
            if let Some((index, entry)) = visible_index {
                let parsed = cache.get_or_parse(RowSource::Stored(index), 0, &entry.text);
                cached_blocks += parsed.blocks.len();
            }
            live_text.push_str(&format!("streaming token {frame}: a short reply line\n"));
            let live = cache.get_or_parse(RowSource::LiveSegment(0), 1, &live_text);
            cached_blocks += live.blocks.len();
        }
        let new_per_100_frames = started.elapsed();
        assert!(cache.len() <= MARKDOWN_CACHE_MAX_ENTRIES);
        assert!(cache.retained_bytes() <= MARKDOWN_CACHE_MAX_BYTES);

        assert_eq!(history_rows.len(), 2_000);
        assert!(fresh_parsed > 0 && cached_blocks > 0);
        // Compare a single old-style full-history parse against 100 cached
        // live-update frames (amortized per frame is far cheaper).
        assert!(
            new_per_100_frames < old_per_frame * 20,
            "cached updates should be dramatically cheaper: old={old_per_frame:?} new100={new_per_100_frames:?}"
        );
        eprintln!(
            "synthetic 2000-row history: full parse {old_per_frame:?}; 100 virtualized/cached frames {new_per_100_frames:?}"
        );
    }

    #[test]
    fn sidebar_elide_cache_clears_when_fonts_change() {
        let mut cache = SidebarElideCache::default();
        cache.ensure_fonts("UI A", "Mono A");
        let key = elide_cache_hash("chat title", 1, 2, 3, false);
        cache.entries.insert(
            key,
            SidebarElideEntry {
                text: "chat title".to_string(),
                max_width_bits: 1,
                font_size_bits: 2,
                weight_bits: 3,
                mono: false,
                result: "chat ti…".to_string(),
                last_used: 1,
            },
        );
        cache.ensure_fonts("UI A", "Mono A");
        assert_eq!(cache.entries.len(), 1);
        cache.ensure_fonts("UI B", "Mono A");
        assert!(cache.entries.is_empty());
    }
}

#[cfg(test)]
mod workspace_transition_tests {
    use super::{LocalDraftCarryLoad, load_local_draft_for_carry_path, load_workspace_bundle};
    use crate::graph::{Graph, NodeKind};
    use crate::store::Store;
    use aero::canvases::GraphRevision;

    fn revision_of(path: &std::path::Path) -> GraphRevision {
        GraphRevision::from_bytes(&std::fs::read(path).expect("read draft bytes"))
    }

    #[test]
    fn untouched_draft_carry_loads_exact_draft_without_touching_used_workspaces() {
        let data = tempfile::tempdir().expect("data dir");
        let fresh_workspace = tempfile::tempdir().expect("fresh workspace");
        let used_workspace = tempfile::tempdir().expect("used workspace");
        let store = Store::open_at(data.path()).expect("open store");
        let draft_path = store.root().join("draft-graph.json");
        let mut draft = Graph::new();
        draft
            .add_node(
                NodeKind::Function,
                "Pre-workspace edit",
                "Carry this untouched draft.",
                0.0,
                0.0,
            )
            .expect("add draft node");
        draft.save_to_path(&draft_path).expect("save local draft");
        let expected = revision_of(&draft_path);

        let fresh =
            load_workspace_bundle(&store, fresh_workspace.path()).expect("fresh workspace bundle");
        assert!(!fresh.graph_loaded);
        assert!(
            fresh.draft_carry_eligible,
            "a truly untouched workspace may adopt the local draft"
        );
        let LocalDraftCarryLoad::Ready(carried) =
            load_local_draft_for_carry_path(&draft_path, &expected)
        else {
            panic!("the background draft read returns the exact saved graph");
        };
        assert_eq!(carried.graph, draft);
        assert_eq!(carried.ownership.path, draft_path);
        assert_eq!(carried.ownership.revision, expected);

        store
            .save_memory(used_workspace.path(), "Existing workspace memory")
            .expect("save memory");
        let used =
            load_workspace_bundle(&store, used_workspace.path()).expect("used workspace bundle");
        assert!(
            !used.draft_carry_eligible,
            "a workspace with memory must not adopt the local draft"
        );
        let LocalDraftCarryLoad::Ready(carried) =
            load_local_draft_for_carry_path(&draft_path, &expected)
        else {
            panic!("a non-eligible workspace leaves the draft file untouched");
        };
        assert_eq!(carried.graph, draft);
        assert_eq!(
            std::fs::read(&draft_path).unwrap(),
            draft.to_json().unwrap().as_bytes()
        );

        Graph::starter()
            .save_to_path(&draft_path)
            .expect("save pristine draft");
        assert!(matches!(
            load_local_draft_for_carry_path(&draft_path, &revision_of(&draft_path)),
            LocalDraftCarryLoad::NotCarryable
        ));
        std::fs::remove_file(&draft_path).expect("remove draft");
        assert!(matches!(
            load_local_draft_for_carry_path(&draft_path, &expected),
            LocalDraftCarryLoad::NotCarryable
        ));
    }

    #[test]
    fn concurrent_local_draft_write_after_carry_launch_is_not_adopted_or_deleted() {
        let data = tempfile::tempdir().expect("data dir");
        let store = Store::open_at(data.path()).expect("open store");
        let draft_path = store.root().join("draft-graph.json");
        let mut v1 = Graph::new();
        v1.add_node(NodeKind::Function, "Draft v1", "A edits", 0.0, 0.0)
            .expect("v1 node");
        v1.save_to_path(&draft_path).expect("save v1 draft");
        let expected_v1 = revision_of(&draft_path);

        // Simulate A launching the carry (freezing the exact locked revision)
        // before another process B commits a newer draft to the same slot.
        let mut v2 = Graph::new();
        v2.add_node(NodeKind::Function, "Draft v2", "B edits", 0.0, 0.0)
            .expect("v2 node");
        let v2_json = v2.to_json().expect("v2 json");
        let gate_b = std::sync::Arc::new(crate::app::persist::AutosaveGate::new());
        gate_b.set_local_draft_authority(
            draft_path.clone(),
            crate::app::persist::local_draft_lock_path(&draft_path),
            expected_v1.clone(),
        );
        let seq_b = gate_b.begin();
        assert_eq!(
            gate_b
                .commit(seq_b, &draft_path, &v2_json)
                .expect("write v2"),
            crate::app::persist::CommitOutcome::Committed
        );
        assert_eq!(std::fs::read_to_string(&draft_path).unwrap(), v2_json);

        // A's locked read with the frozen v1 revision refuses to adopt B's v2.
        assert!(matches!(
            load_local_draft_for_carry_path(&draft_path, &expected_v1),
            LocalDraftCarryLoad::Changed { expected } if expected == expected_v1
        ));
        // Cleanup of A's predicted carried v1 must not delete B's v2.
        assert!(
            !crate::app::persist::remove_local_draft_if_revision(&draft_path, &expected_v1)
                .expect("cleanup check")
        );
        assert_eq!(std::fs::read_to_string(&draft_path).unwrap(), v2_json);

        // B's exact revised draft can only be carried/deleted with its own revision.
        let expected_v2 = revision_of(&draft_path);
        let LocalDraftCarryLoad::Ready(carried) =
            load_local_draft_for_carry_path(&draft_path, &expected_v2)
        else {
            panic!("v2 matches its own exact revision");
        };
        assert_eq!(carried.graph, v2);
        assert!(
            crate::app::persist::remove_local_draft_if_revision(&draft_path, &expected_v2)
                .expect("remove exact v2")
        );
        assert!(!draft_path.exists());
    }
}
