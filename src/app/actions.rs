//! Saved-action orchestration: resolving a pinned action on its live source
//! canvas, choosing the direct one-tap Ask path or the ActionPanel run form,
//! guarding every asynchronous result, and launching a dedicated action chat.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{AppContext as _, Context, Window};
use uuid::Uuid;

use aero::canvases::{CanvasBook, SavedAction};
use aero::workflow::{self, Prepared};

use crate::action_panel::{ActionPanel, ActionPanelEvent, ActionSpec, PreparedHandoff};
use crate::agent::{self, Access, LocalConfig, Model};
use crate::app::persist::unique_conversation_name;
use crate::graph::Graph;
use crate::store::{AgentContext, ContextLimits};

use super::AeroApp;
use super::canvas_ops::{GraphSaveOutcome, perform_graph_save};
use super::graph_tab::AsyncGraphSaveStatus;
use super::state::{
    ActionRunMeta, ComposerMode, MainView, Tab, action_chat_base, action_entry,
    action_placeholder_task, create_dedicated_chat_if_entry_fits, model_display_label,
    preflight_turn_entry,
};

/// Immutable facts captured when an action starts and checked again before a
/// panel opens, before Run is dispatched, or before a direct action is sent.
#[derive(Clone)]
pub(super) struct FrozenRun {
    pub workspace: PathBuf,
    pub memory: String,
    pub guidance: Option<String>,
    pub model: Model,
    pub local: LocalConfig,
    pub active_canvas_id: Uuid,
    pub active_graph: Graph,
}

impl FrozenRun {
    /// Why the current app state no longer matches this frozen snapshot, or
    /// `None` when every approved fact is unchanged.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn stale_reason(
        &self,
        workspace: Option<&Path>,
        memory: &str,
        guidance: Option<&str>,
        model: &Model,
        local: &LocalConfig,
        active_canvas_id: Option<Uuid>,
        active_graph: &Graph,
    ) -> Option<&'static str> {
        if workspace != Some(self.workspace.as_path()) {
            return Some(
                "The workspace changed while the action was being prepared, so it was not run.",
            );
        }
        if memory != self.memory {
            return Some(
                "Workspace memory changed while the action was being prepared, so it was not run.",
            );
        }
        if guidance != self.guidance.as_deref() {
            return Some(
                "Workspace guidance changed while the action was being prepared, so it was not run.",
            );
        }
        if model != &self.model || local != &self.local {
            return Some(
                "The model or endpoint changed while the action was being prepared, so it was not run.",
            );
        }
        if active_canvas_id != Some(self.active_canvas_id) || active_graph != &self.active_graph {
            return Some(
                "The active canvas or its graph changed while the action was being prepared, so it was not run.",
            );
        }
        None
    }
}

/// Facts frozen while the ActionPanel is open for one approved run.
///
/// Deliberately not `Clone`: each panel instance gets a unique `id`, and the
/// guard is taken once on dispatch instead of cloning graphs and prompts.
pub(super) struct ActionPanelGuard {
    pub id: Uuid,
    pub action_id: Uuid,
    pub action: SavedAction,
    pub canvas_id: Uuid,
    pub canvas_name: String,
    pub frozen: FrozenRun,
    pub access: Access,
    pub graph: Arc<Graph>,
    pub context_prefix: String,
    pub parameters: Vec<String>,
    /// One-shot token while the background live-source re-check for a claimed
    /// Run is in flight. Cancel/Escape/close clears the guard and invalidates
    /// this token; input edits are rejected by the panel's freshness check.
    pub dispatch_token: Option<Uuid>,
}

/// Why a previously reviewed panel snapshot can no longer be dispatched.
enum PanelGuardFailure {
    Stale(&'static str),
    BookMissing,
    ActionChanged,
    CanvasMissing,
    CanvasRenamed,
    AccessChanged,
    ActiveGraphChanged,
}

/// What an asynchronous initial graph flush decided for a pending action.
#[derive(Debug, PartialEq, Eq)]
enum ActionFlushDecision {
    Resolve,
    RejectStaleSnapshot(&'static str),
    Retry,
    Failed(String),
}

fn action_flush_decision(
    status: AsyncGraphSaveStatus,
    frozen_stale: Option<&'static str>,
) -> ActionFlushDecision {
    match status {
        AsyncGraphSaveStatus::Saved => match frozen_stale {
            Some(reason) => ActionFlushDecision::RejectStaleSnapshot(reason),
            None => ActionFlushDecision::Resolve,
        },
        AsyncGraphSaveStatus::Retry => ActionFlushDecision::Retry,
        AsyncGraphSaveStatus::Failed(message) => ActionFlushDecision::Failed(message),
    }
}

/// An action graph-flush, resolution, or preparation job in flight. Keeping
/// the frozen state lets completion abandon stale results instead of
/// overwriting the current graph or dispatching under a different
/// model/workspace.
pub(super) struct PendingAction {
    pub seq: u64,
    pub action_id: Uuid,
    pub requested_action: SavedAction,
    pub frozen: FrozenRun,
}

/// Background result of resolving and classifying one saved action.
pub(super) enum ResolvedAction {
    /// Zero-input Ask action: prepared and ready to run without a panel.
    Direct {
        action: SavedAction,
        prepared: Prepared,
        graph: Graph,
    },
    /// Parameters need input or Build access must be explicitly authorized in
    /// the ActionPanel.
    Panel {
        action: SavedAction,
        graph: Graph,
        parameters: Vec<String>,
    },
}

/// Exact workspace guidance/memory prefix prepended to a prepared workflow
/// prompt. Uses the same AgentContext renderer as chat/build prompts so every
/// dedicated action chat has guidance + memory once and no prior history.
///
/// Empty or whitespace-only guidance and memory produce a truly empty prefix,
/// with no `User request:` header.
pub(super) fn action_prefix(guidance: &str, memory: &str) -> String {
    if guidance.trim().is_empty() && memory.trim().is_empty() {
        return String::new();
    }
    AgentContext::build(guidance, memory, &[], "", &ContextLimits::default()).render()
}

/// Human-readable action summary stored with the transcript entry.
fn action_summary(action: &SavedAction, node_count: usize, canvas_name: &str) -> String {
    format!(
        "{} · {} node{} · canvas “{}”",
        action.name,
        node_count,
        if node_count == 1 { "" } else { "s" },
        canvas_name
    )
}

/// Safe text persisted in the dedicated action chat's user entry.
///
/// Actions without inputs keep the literal compiled workflow prompt (which
/// contains no entered values). Actions with inputs persist only their
/// placeholder names, never the substituted prompt or entered values.
fn persisted_action_task(
    prepared_prompt: &str,
    context_prefix: &str,
    parameters: &[String],
) -> Result<String, &'static str> {
    if !parameters.is_empty() {
        return Ok(action_placeholder_task(parameters));
    }
    if context_prefix.is_empty() {
        Ok(prepared_prompt.to_string())
    } else {
        prepared_prompt.strip_prefix(context_prefix).map(str::to_string).ok_or(
            "The prepared prompt did not include the approved workspace context, so it was not run. Nothing was sent.",
        )
    }
}

/// True when a resolved action needs the interactive ActionPanel. Build is
/// never automatic, even with zero parameters.
pub(super) fn needs_action_panel(action: &SavedAction, parameters: &[String]) -> bool {
    action.build || !parameters.is_empty()
}

impl AeroApp {
    /// True while an action is being resolved/prepared or its panel is open.
    pub(super) fn is_action_busy(&self) -> bool {
        self.action_pending.is_some()
            || self.action_panel.is_some()
            || self.view == MainView::ActionPanel
            || self.action_after_picker.is_some()
    }

    pub(super) fn is_action_panel_open(&self) -> bool {
        self.action_panel.is_some() || self.view == MainView::ActionPanel
    }

    fn frozen_stale(&self, frozen: &FrozenRun, cx: &Context<Self>) -> Option<&'static str> {
        let workspace = self.workspace.as_ref().map(|ws| ws.path.as_path());
        let memory = self
            .workspace
            .as_ref()
            .map(|ws| ws.memory.as_str())
            .unwrap_or("");
        let active_canvas_id = self.canvas_book.as_ref().map(|book| book.active_id());
        let active_graph = self.editor.read(cx).graph();
        frozen.stale_reason(
            workspace,
            memory,
            self.guidance.as_deref(),
            &self.model,
            &self.local,
            active_canvas_id,
            active_graph,
        )
    }

    /// Resolve and run a saved action, or first send the user through the
    /// model picker when no model is selected yet.
    pub(super) fn begin_run_action(
        &mut self,
        action_id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.modal.is_some() {
            return;
        }
        if self.rail_dialog_open(cx) {
            self.info(
                "Close the open canvas or action dialog before running a saved action.",
                cx,
            );
            return;
        }
        if self.is_dictating() {
            self.info("Close Dictate before running a saved action.", cx);
            return;
        }
        if self.is_selecting() {
            self.info(
                "Close the captured region before running a saved action.",
                cx,
            );
            return;
        }
        if self.is_running() {
            self.info(
                "A reply is already in progress. Stop it before running a saved action.",
                cx,
            );
            return;
        }
        if self.is_action_panel_open() {
            self.info("Close the current action before running another one.", cx);
            return;
        }
        if self.action_pending.is_some() {
            self.info("An action is already being prepared.", cx);
            return;
        }
        if self.picker.is_some() || self.view == MainView::Picker {
            return;
        }
        if self.build_preview_pending {
            self.info(
                "Wait for the build preview to finish before running a saved action.",
                cx,
            );
            return;
        }
        self.workspace_menu_open = false;
        if self.store.is_none() {
            self.error(
                "Local storage is unavailable, so the action wasn't run.",
                cx,
            );
            return;
        }
        if self.workspace.is_none() {
            self.info(
                "Choose a workspace folder before running a saved action.",
                cx,
            );
            return;
        }
        let Some(book) = self.canvas_book.as_ref() else {
            self.info(
                "Choose a workspace folder before running a saved action.",
                cx,
            );
            return;
        };
        let Some(saved) = book.action(action_id).cloned() else {
            self.error(
                "That pinned action no longer exists. Refresh the rail and try again.",
                cx,
            );
            self.sync_rail(cx);
            return;
        };
        if !book
            .canvases()
            .iter()
            .any(|canvas| canvas.id == saved.canvas_id)
        {
            self.error(
                format!(
                    "Action “{}” references a canvas that no longer exists, so it wasn't run.",
                    saved.name
                ),
                cx,
            );
            self.sync_rail(cx);
            return;
        }
        if self.model.id.trim().is_empty() {
            self.model_attention = true;
            self.open_picker(window, cx);
            if self.view == MainView::Picker {
                self.action_after_picker = Some(action_id);
                self.info(
                    "Choose a model to run this action. Cancel keeps the graph unchanged.",
                    cx,
                );
            } else {
                self.action_after_picker = None;
            }
            return;
        }

        // Flush the active chat, then start an off-thread save of the live
        // active graph when it is dirty, has a pending/error write, or its
        // target has not been materialized yet. The pending action token and
        // frozen snapshot reject stale completions and edits made during the
        // save, so no full graph I/O blocks the UI during initial dispatch.
        if let Err(err) = self.flush_pending(cx) {
            self.show_message(
                window,
                "Couldn't run this action",
                format!(
                    "The latest reply in the current chat couldn't be saved ({err}), so the action was not run. Nothing was sent and your graph is unchanged."
                ),
                cx,
            );
            return;
        }
        let (frozen, requested_action, book_clone) = {
            let Some(ws) = self.workspace.as_ref() else {
                return;
            };
            let Some(book) = self.canvas_book.as_ref() else {
                return;
            };
            let frozen = FrozenRun {
                workspace: ws.path.clone(),
                memory: ws.memory.clone(),
                guidance: self.guidance.clone(),
                model: self.model.clone(),
                local: self.local.clone(),
                active_canvas_id: book.active_id(),
                active_graph: self.editor.read(cx).graph().clone(),
            };
            let requested_action = book.action(action_id).cloned().unwrap_or(saved);
            (frozen, requested_action, book.clone())
        };
        let save_job = match self.begin_async_action_graph_flush(cx) {
            Ok(job) => job,
            Err(message) => {
                self.show_message(
                    window,
                    "Couldn't run this action",
                    format!(
                        "The current canvas graph couldn't be saved first ({message}), so the action was not run. Nothing was sent and your graph is unchanged."
                    ),
                    cx,
                );
                return;
            }
        };
        self.action_seq = self.action_seq.wrapping_add(1);
        let seq = self.action_seq;
        self.action_pending = Some(PendingAction {
            seq,
            action_id,
            requested_action,
            frozen,
        });
        cx.notify();

        let Some(job) = save_job else {
            self.spawn_action_resolve(seq, action_id, book_clone, window, cx);
            return;
        };
        // The dirty graph is serialised (with image payloads), hashed and
        // fsynced on a background worker; the pending action token and frozen
        // snapshot reject any stale or conflicted result.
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
                app.finish_action_graph_flush(
                    seq,
                    action_id,
                    book_clone,
                    save_seq,
                    saved_change_seq,
                    outcome,
                    window,
                    cx,
                )
            });
        })
        .detach();
    }

    /// Continue resolving a pinned action on a background worker once its
    /// active graph has been materialized (or immediately when already clean).
    fn spawn_action_resolve(
        &mut self,
        seq: u64,
        action_id: Uuid,
        book_clone: CanvasBook,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.spawn_in(window, async move |weak, cx| {
            let result = cx
                .background_spawn(async move {
                    let (action, graph) = book_clone
                        .resolve_action(action_id)
                        .map_err(|err| format!("{err:#}"))?;
                    let parameters = workflow::parameters(&graph, action.node_id)
                        .map_err(|err| format!("{err:#}"))?;
                    if needs_action_panel(&action, &parameters) {
                        Ok(ResolvedAction::Panel {
                            action,
                            graph,
                            parameters,
                        })
                    } else {
                        let prepared = workflow::prepare(
                            &graph,
                            action.node_id,
                            &BTreeMap::new(),
                            Access::Ask,
                        )
                        .map_err(|err| format!("{err:#}"))?;
                        Ok(ResolvedAction::Direct {
                            action,
                            prepared,
                            graph,
                        })
                    }
                })
                .await;
            let _ = weak.update_in(cx, |app, window, cx| {
                app.finish_action_resolve(seq, result, window, cx)
            });
        })
        .detach();
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_action_graph_flush(
        &mut self,
        seq: u64,
        action_id: Uuid,
        book_clone: CanvasBook,
        save_seq: u64,
        saved_change_seq: u64,
        outcome: GraphSaveOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.action_pending.as_ref().map(|pending| pending.seq) != Some(seq) {
            // Cancelled (e.g. close/quit) or superseded: never dispatch the
            // action. Still settle the outcome only if this is the document's
            // current write, so a close aborted before graph flush cannot
            // leave `write_seq` wedged; `apply_async_graph_save_outcome` is a
            // no-op for a save that no longer owns the live document.
            let status =
                self.apply_async_graph_save_outcome(save_seq, saved_change_seq, outcome, cx);
            if matches!(status, AsyncGraphSaveStatus::Retry) {
                self.ensure_autosave_scheduled(cx);
            }
            return;
        }
        let status = self.apply_async_graph_save_outcome(save_seq, saved_change_seq, outcome, cx);
        // Re-check the frozen identity/model/memory/active-graph snapshot
        // after the save completes but before resolving the live source graph;
        // newer edits or workspace changes win.
        let stale = self
            .action_pending
            .as_ref()
            .and_then(|pending| self.frozen_stale(&pending.frozen, cx));
        match action_flush_decision(status, stale) {
            ActionFlushDecision::Resolve => {
                self.spawn_action_resolve(seq, action_id, book_clone, window, cx);
            }
            ActionFlushDecision::RejectStaleSnapshot(reason) => {
                self.cancel_pending_action(cx);
                self.show_message(
                    window,
                    "Couldn't run this action",
                    format!("{reason}\n\nNothing was sent and your workspace was left unchanged."),
                    cx,
                );
            }
            ActionFlushDecision::Retry => {
                self.cancel_pending_action(cx);
                self.ensure_autosave_scheduled(cx);
                self.info(
                    "The graph changed while the action was being saved, so it was not run. Nothing was sent; your edits were kept.",
                    cx,
                );
            }
            ActionFlushDecision::Failed(message) => {
                self.cancel_pending_action(cx);
                self.show_message(
                    window,
                    "Couldn't run this action",
                    format!(
                        "The current canvas graph couldn't be saved first ({message}), so the action was not run. Nothing was sent and your graph is unchanged."
                    ),
                    cx,
                );
            }
        }
    }

    fn finish_action_resolve(
        &mut self,
        seq: u64,
        result: Result<ResolvedAction, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.action_pending.as_ref().map(|pending| pending.seq) != Some(seq) {
            return;
        }
        let Some(pending) = self.action_pending.take() else {
            return;
        };
        cx.notify();

        if self.modal.is_some()
            || self.is_dictating()
            || self.is_selecting()
            || self.is_running()
            || self.is_action_panel_open()
            || self.view == MainView::Picker
            || self.rail_dialog_open(cx)
        {
            self.info(
                "The action wasn't run because another view or dialog became active while it was being prepared.",
                cx,
            );
            return;
        }
        if let Some(reason) = self.frozen_stale(&pending.frozen, cx) {
            self.show_message(
                window,
                "Couldn't run this action",
                format!("{reason}\n\nNothing was sent and your workspace was left unchanged."),
                cx,
            );
            return;
        }
        let Some(book) = self.canvas_book.as_ref() else {
            self.error(
                "No workspace canvas book is open, so the action wasn't run.",
                cx,
            );
            return;
        };
        if book.action(pending.action_id) != Some(&pending.requested_action) {
            self.show_message(
                window,
                "Couldn't run this action",
                "The pinned action changed or was removed while it was being prepared, so it was not run. Nothing was sent."
                    .to_string(),
                cx,
            );
            self.sync_rail(cx);
            return;
        }
        let result = match result {
            Ok(result) => result,
            Err(err) => {
                self.show_message(
                    window,
                    "Couldn't run this action",
                    format!("{err}\n\nNothing was sent and the current canvas was left unchanged."),
                    cx,
                );
                return;
            }
        };

        match result {
            ResolvedAction::Direct {
                action,
                prepared,
                graph,
            } => {
                if action != pending.requested_action {
                    self.show_message(
                        window,
                        "Couldn't run this action",
                        "The saved action changed while its live graph was loading, so it was not run. Nothing was sent."
                            .to_string(),
                        cx,
                    );
                    return;
                }
                let Some(canvas_name) = book
                    .canvases()
                    .iter()
                    .find(|canvas| canvas.id == action.canvas_id)
                    .map(|canvas| canvas.name.clone())
                else {
                    self.show_message(
                        window,
                        "Couldn't run this action",
                        "Its source canvas no longer exists, so it was not run. Nothing was sent."
                            .to_string(),
                        cx,
                    );
                    self.sync_rail(cx);
                    return;
                };
                if action.canvas_id == pending.frozen.active_canvas_id
                    && graph != pending.frozen.active_graph
                {
                    self.show_message(
                        window,
                        "Couldn't run this action",
                        "The live source graph changed while the action was loading, so it was not run. Nothing was sent. Try again."
                            .to_string(),
                        cx,
                    );
                    return;
                }
                let prefix = action_prefix(
                    pending.frozen.guidance.as_deref().unwrap_or(""),
                    &pending.frozen.memory,
                );
                let Prepared {
                    prompt: workflow_prompt,
                    images,
                    node_count,
                } = prepared;
                let prompt = if prefix.is_empty() {
                    workflow_prompt
                } else {
                    format!("{prefix}{workflow_prompt}")
                };
                let prefixed = Prepared {
                    prompt,
                    images,
                    node_count,
                };
                if let Err(err) = self.launch_action_chat(
                    &action,
                    prefixed,
                    &[],
                    &prefix,
                    &pending.frozen,
                    Access::Ask,
                    &canvas_name,
                    window,
                    cx,
                ) {
                    self.show_message(
                        window,
                        "Couldn't start this action",
                        format!("{err}\n\nNothing was sent and your workspace was left unchanged."),
                        cx,
                    );
                }
            }
            ResolvedAction::Panel {
                action,
                graph,
                parameters,
            } => {
                if action != pending.requested_action {
                    self.show_message(
                        window,
                        "Couldn't run this action",
                        "The saved action changed while its live graph was loading, so it was not run. Nothing was sent."
                            .to_string(),
                        cx,
                    );
                    return;
                }
                let Some(canvas_name) = book
                    .canvases()
                    .iter()
                    .find(|canvas| canvas.id == action.canvas_id)
                    .map(|canvas| canvas.name.clone())
                else {
                    self.show_message(
                        window,
                        "Couldn't run this action",
                        "Its source canvas no longer exists, so it was not run. Nothing was sent."
                            .to_string(),
                        cx,
                    );
                    self.sync_rail(cx);
                    return;
                };
                if action.canvas_id == pending.frozen.active_canvas_id
                    && graph != pending.frozen.active_graph
                {
                    self.show_message(
                        window,
                        "Couldn't run this action",
                        "The live source graph changed while the action was loading, so it was not run. Nothing was sent. Try again."
                            .to_string(),
                        cx,
                    );
                    return;
                }
                if !needs_action_panel(&action, &parameters) {
                    self.show_message(
                        window,
                        "Couldn't run this action",
                        "The action was misclassified while loading, so it was not run. Nothing was sent. Try again."
                            .to_string(),
                        cx,
                    );
                    return;
                }
                self.open_action_panel(
                    action,
                    graph,
                    parameters,
                    pending.frozen,
                    canvas_name,
                    window,
                    cx,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_action_panel(
        &mut self,
        action: SavedAction,
        graph: Graph,
        parameters: Vec<String>,
        frozen: FrozenRun,
        canvas_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let access = if action.build {
            Access::Build
        } else {
            Access::Ask
        };
        let context_prefix =
            action_prefix(frozen.guidance.as_deref().unwrap_or(""), &frozen.memory);
        let graph = Arc::new(graph);
        let guard_id = Uuid::new_v4();
        let spec = ActionSpec {
            name: action.name.clone(),
            canvas_name: canvas_name.clone(),
            target: action.node_id,
            graph: Arc::clone(&graph),
            parameters: parameters.clone(),
            access,
            workspace: frozen.workspace.clone(),
            model: frozen.model.clone(),
            context_prefix: context_prefix.clone(),
        };
        if let MainView::Tab(tab) = self.view {
            self.return_tab = tab;
        }
        let panel = cx.new(|cx| ActionPanel::new(spec, window, cx));
        let sub = cx.subscribe(&panel, move |this, _panel, event: &ActionPanelEvent, cx| {
            this.on_action_panel_event(guard_id, event, cx);
        });
        let canvas_id = action.canvas_id;
        let action_id = action.id;
        self.action_panel = Some(panel.clone());
        self.action_panel_sub = Some(sub);
        self.action_panel_guard = Some(ActionPanelGuard {
            id: guard_id,
            action_id,
            action,
            canvas_id,
            canvas_name,
            frozen,
            access,
            graph,
            context_prefix,
            parameters,
            dispatch_token: None,
        });
        self.view = MainView::ActionPanel;
        self.workspace_menu_open = false;
        panel.update(cx, |panel, cx| panel.focus(window, cx));
        cx.notify();
    }

    fn on_action_panel_event(
        &mut self,
        guard_id: Uuid,
        event: &ActionPanelEvent,
        cx: &mut Context<Self>,
    ) {
        if self.action_panel_guard.as_ref().map(|guard| guard.id) != Some(guard_id) {
            return;
        }
        match event {
            ActionPanelEvent::Run {
                prepared,
                generation,
            } => {
                if self.view != MainView::ActionPanel || self.action_panel.is_none() {
                    return;
                }
                let prepared = prepared.clone();
                let generation = *generation;
                self.defer_to_window(cx, move |app, window, cx| {
                    app.finish_action_panel_run(guard_id, generation, prepared, window, cx);
                });
            }
            ActionPanelEvent::Close => {
                if self.view == MainView::ActionPanel || self.action_panel.is_some() {
                    self.close_action_panel(cx);
                    self.refocus_active_panel(cx);
                    self.info(
                        "Closed the action without sending. The graph was not changed.",
                        cx,
                    );
                }
            }
        }
    }

    fn panel_guard_failure(
        &self,
        guard: &ActionPanelGuard,
        cx: &Context<Self>,
    ) -> Option<PanelGuardFailure> {
        if let Some(reason) = self.frozen_stale(&guard.frozen, cx) {
            return Some(PanelGuardFailure::Stale(reason));
        }
        let Some(book) = self.canvas_book.as_ref() else {
            return Some(PanelGuardFailure::BookMissing);
        };
        if book.action(guard.action_id) != Some(&guard.action) {
            return Some(PanelGuardFailure::ActionChanged);
        }
        let Some(canvas) = book
            .canvases()
            .iter()
            .find(|canvas| canvas.id == guard.canvas_id)
        else {
            return Some(PanelGuardFailure::CanvasMissing);
        };
        if canvas.name != guard.canvas_name {
            return Some(PanelGuardFailure::CanvasRenamed);
        }
        let expected_access = if guard.action.build {
            Access::Build
        } else {
            Access::Ask
        };
        if guard.access != expected_access {
            return Some(PanelGuardFailure::AccessChanged);
        }
        if guard.action.canvas_id == guard.frozen.active_canvas_id
            && guard.graph.as_ref() != &guard.frozen.active_graph
        {
            return Some(PanelGuardFailure::ActiveGraphChanged);
        }
        None
    }

    fn reject_action_panel_guard(
        &mut self,
        failure: PanelGuardFailure,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match failure {
            PanelGuardFailure::Stale(reason) => self.fail_action_panel_run(reason, window, cx),
            PanelGuardFailure::BookMissing => self.fail_action_panel_run(
                "No workspace canvas book is open, so the action wasn't run.",
                window,
                cx,
            ),
            PanelGuardFailure::ActionChanged => {
                self.close_action_panel(cx);
                self.show_message(
                    window,
                    "Couldn't run this action",
                    "The pinned action changed or was removed while the panel was open, so it was not run. Nothing was sent."
                        .to_string(),
                    cx,
                );
                self.sync_rail(cx);
            }
            PanelGuardFailure::CanvasMissing => {
                self.close_action_panel(cx);
                self.show_message(
                    window,
                    "Couldn't run this action",
                    "Its source canvas no longer exists, so it was not run. Nothing was sent."
                        .to_string(),
                    cx,
                );
                self.sync_rail(cx);
            }
            PanelGuardFailure::CanvasRenamed => {
                self.close_action_panel(cx);
                self.show_message(
                    window,
                    "Couldn't run this action",
                    "Its source canvas was renamed while the action panel was open, so it was not run. Nothing was sent."
                        .to_string(),
                    cx,
                );
            }
            PanelGuardFailure::AccessChanged => {
                self.close_action_panel(cx);
                self.show_message(
                    window,
                    "Couldn't run this action",
                    "The action's access mode changed while the panel was open, so it was not run. Nothing was sent."
                        .to_string(),
                    cx,
                );
            }
            PanelGuardFailure::ActiveGraphChanged => {
                self.close_action_panel(cx);
                self.show_message(
                    window,
                    "Couldn't run this action",
                    "The source graph changed while the panel was open, so it was not run. Nothing was sent."
                        .to_string(),
                    cx,
                );
            }
        }
    }

    fn finish_action_panel_run(
        &mut self,
        guard_id: Uuid,
        generation: u64,
        handoff: PreparedHandoff,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.view != MainView::ActionPanel || self.action_panel.is_none() {
            return;
        }
        if self.action_panel_guard.as_ref().map(|guard| guard.id) != Some(guard_id) {
            return;
        }
        // Claim this exact authorization once. A repeated event, an edited
        // input, or a cancelled panel is rejected without touching the panel.
        let Some(panel) = self.action_panel.clone() else {
            return;
        };
        let claimed = panel.update(cx, |panel, _cx| panel.claim_dispatch(generation));
        if !claimed {
            return;
        }
        // Consume the guard for this dispatch attempt. If any check below
        // fails, the panel is closed and this authorization cannot be reused.
        let Some(mut guard) = self.action_panel_guard.take() else {
            return;
        };
        if let Some(failure) = self.panel_guard_failure(&guard, cx) {
            self.reject_action_panel_guard(failure, window, cx);
            return;
        }
        let Some(book) = self.canvas_book.clone() else {
            self.fail_action_panel_run(
                "No workspace canvas book is open, so the action wasn't run.",
                window,
                cx,
            );
            return;
        };
        let Some(prepared) = handoff.take() else {
            self.fail_action_panel_run(
                "The prepared prompt was already handed off, so it was not run.",
                window,
                cx,
            );
            return;
        };
        if !guard.context_prefix.is_empty() && !prepared.prompt.starts_with(&guard.context_prefix) {
            self.close_action_panel(cx);
            self.show_message(
                window,
                "Couldn't run this action",
                "The prepared prompt did not include the approved workspace context, so it was not run. Nothing was sent."
                    .to_string(),
                cx,
            );
            return;
        }
        // Re-resolve the pinned action against its live source canvas off the
        // UI thread (full file load + validation + lock/hash). The fresh
        // source check still runs after authorization, and its result is only
        // accepted while this exact guard, token, and input generation remain
        // current.
        let token = Uuid::new_v4();
        guard.dispatch_token = Some(token);
        let action_id = guard.action_id;
        self.action_panel_guard = Some(guard);
        cx.notify();
        cx.spawn_in(window, async move |weak, cx| {
            let result = cx
                .background_spawn(async move {
                    book.resolve_action(action_id)
                        .map_err(|err| format!("{err:#}"))
                })
                .await;
            let _ = weak.update_in(cx, |app, window, cx| {
                app.finish_action_panel_resolve(
                    guard_id, token, generation, prepared, result, window, cx,
                );
            });
        })
        .detach();
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_action_panel_resolve(
        &mut self,
        guard_id: Uuid,
        token: Uuid,
        generation: u64,
        prepared: Prepared,
        result: Result<(SavedAction, Graph), String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.view != MainView::ActionPanel || self.action_panel.is_none() {
            return;
        }
        let token_matches = self
            .action_panel_guard
            .as_ref()
            .is_some_and(|guard| guard.id == guard_id && guard.dispatch_token == Some(token));
        if !token_matches {
            return;
        }
        // Cancel/Escape/close clears the guard or closes the panel above; an
        // input edit advances the panel generation and drops the prepared
        // handoff. In that case the background result must launch nothing and
        // the panel stays usable for a fresh Run.
        let Some(panel) = self.action_panel.clone() else {
            return;
        };
        let still_valid = panel.update(cx, |panel, _cx| panel.dispatch_still_valid(generation));
        if !still_valid {
            if let Some(guard) = self.action_panel_guard.as_mut() {
                guard.dispatch_token = None;
            }
            if self.view == MainView::ActionPanel && self.action_panel.is_some() {
                self.info(
                    "Inputs changed while the action was being prepared, so it was not run. Nothing was sent.",
                    cx,
                );
            }
            return;
        }
        // One-shot: consume the guard before any completion path can run.
        let Some(guard) = self.action_panel_guard.take() else {
            return;
        };
        if let Some(failure) = self.panel_guard_failure(&guard, cx) {
            self.reject_action_panel_guard(failure, window, cx);
            return;
        }
        let (live_action, live_graph) = match result {
            Ok(live) => live,
            Err(err) => {
                self.close_action_panel(cx);
                self.show_message(
                    window,
                    "Couldn't run this action",
                    format!(
                        "The live source graph couldn't be reloaded ({err}), so it was not run. Nothing was sent."
                    ),
                    cx,
                );
                return;
            }
        };
        if live_action != guard.action {
            self.close_action_panel(cx);
            self.show_message(
                window,
                "Couldn't run this action",
                "The pinned action changed or was removed while the panel was open, so it was not run. Nothing was sent."
                    .to_string(),
                cx,
            );
            self.sync_rail(cx);
            return;
        }
        if &live_graph != guard.graph.as_ref() {
            self.close_action_panel(cx);
            self.show_message(
                window,
                "Couldn't run this action",
                "The live source graph changed while the panel was open, so it was not run. Nothing was sent."
                    .to_string(),
                cx,
            );
            return;
        }
        if let Err(err) = self.launch_action_chat(
            &guard.action,
            prepared,
            &guard.parameters,
            &guard.context_prefix,
            &guard.frozen,
            guard.access,
            &guard.canvas_name,
            window,
            cx,
        ) {
            self.close_action_panel(cx);
            self.focus_active_panel_in(window, cx);
            self.error(
                format!(
                    "Couldn't start action “{}”: {err}. Nothing was sent and your graph was left unchanged.",
                    guard.action.name
                ),
                cx,
            );
        }
    }

    fn fail_action_panel_run(
        &mut self,
        message: impl AsRef<str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_action_panel(cx);
        self.show_message(
            window,
            "Couldn't run this action",
            format!(
                "{}\n\nNothing was sent and your graph was left unchanged.",
                message.as_ref()
            ),
            cx,
        );
    }

    /// Create the dedicated action chat, persist the turn through the existing
    /// run engine, and clear any ActionPanel state. All validation and chat
    /// creation happens before the run starts; nothing is sent on error.
    #[allow(clippy::too_many_arguments)]
    fn launch_action_chat(
        &mut self,
        action: &SavedAction,
        prepared: Prepared,
        parameters: &[String],
        context_prefix: &str,
        frozen: &FrozenRun,
        access: Access,
        canvas_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if self.is_dictating() {
            return Err("Dictate is open, so the action wasn't started.".to_string());
        }
        if self.is_selecting() {
            return Err("A captured region is open, so the action wasn't started.".to_string());
        }
        if self.is_running() {
            return Err(
                "A reply is already in progress, so the action wasn't started.".to_string(),
            );
        }
        if let Some(reason) = self.frozen_stale(frozen, cx) {
            return Err(reason.to_string());
        }
        let Some(store) = self.store.clone() else {
            return Err("Local storage is unavailable.".to_string());
        };
        let Some(ws) = self.workspace.as_ref() else {
            return Err("No workspace is open.".to_string());
        };
        if ws.path != frozen.workspace {
            return Err("The workspace changed before the action could start.".to_string());
        }
        let persisted_task = persisted_action_task(&prepared.prompt, context_prefix, parameters)
            .map_err(str::to_string)?;
        let build = access == Access::Build;
        let summary = action_summary(action, prepared.node_count, canvas_name);
        let node_count = prepared.node_count;
        let image_count = prepared.images.len();
        let user_entry = action_entry(&summary, &persisted_task, build);
        // Preflight the exact persisted user entry against the store's actual
        // limits before flushing, creating the dedicated chat, or changing the
        // view. Input values were already reduced to placeholders above, so no
        // entered value can leak into the refusal or transcript.
        preflight_turn_entry(&user_entry, store.conversation_limits(), "action")?;
        let existing = ws.convs.clone();
        let base_name = action_chat_base(&action.name, build);
        let name = unique_conversation_name(&base_name, &existing);
        if let Err(err) = self.flush_pending(cx) {
            return Err(format!(
                "The latest reply in the current chat still couldn't be saved ({err}), so the action was not started."
            ));
        }
        let (conversation, create_warning) = create_dedicated_chat_if_entry_fits(
            &store,
            &frozen.workspace,
            &name,
            &user_entry,
            "action",
        )?;
        let request = agent::Request {
            model: frozen.model.clone(),
            workspace: frozen.workspace.clone(),
            prompt: prepared.prompt,
            images: prepared.images,
            access,
            local: frozen.local.clone(),
        };
        let conversation_id = conversation.id;
        // Start exactly one request before activating the new chat or
        // switching views. If dispatch reports a failure, remove the just-
        // created empty chat and return the refusal without a sent banner.
        if let Err(err) = self.launch_run(
            request,
            conversation_id,
            user_entry,
            if build {
                ComposerMode::Build
            } else {
                ComposerMode::Ask
            },
            false,
            Some(ActionRunMeta {
                action_id: action.id,
                name: action.name.clone(),
                build,
            }),
            cx,
        ) {
            let cleanup = match store.delete_conversation(&frozen.workspace, conversation_id) {
                Ok(()) => String::new(),
                Err(cleanup_err) => {
                    format!(" The empty action chat also couldn't be removed: {cleanup_err:#}.")
                }
            };
            return Err(format!("{err}{cleanup}"));
        }
        if let Some(ws) = self.workspace.as_mut() {
            // Incremental summary update: never re-parse every other chat file
            // just because a new dedicated chat was created (a corrupt sibling
            // must not block or stale this transition).
            ws.activate_conversation(conversation);
        }
        // Drop the action panel/guard before switching to the new chat. Its
        // entity owns background preparation work that is no longer needed.
        self.action_panel_sub = None;
        self.action_panel = None;
        self.action_panel_guard = None;
        self.composer_mode = ComposerMode::Ask;
        self.view = MainView::Tab(Tab::Chat);
        self.return_tab = Tab::Chat;
        self.expanded.clear();
        self.workspace_menu_open = false;
        self.focus_prompt(window, cx);
        let model_label = model_display_label(&frozen.model);
        if build {
            self.info(
                format!(
                    "Authorized action Build “{}” — {} node(s) and {} image(s) sent to {} with workspace edit access. Stop cancels at any time.",
                    action.name, node_count, image_count, model_label
                ),
                cx,
            );
        } else {
            self.info(
                format!(
                    "Running action “{}” — {} node(s) and {} image(s) sent to {} in read-only Ask mode. Stop cancels at any time.",
                    action.name, node_count, image_count, model_label
                ),
                cx,
            );
        }
        if let Some(warning) = create_warning {
            self.error(
                format!(
                    "The dedicated action chat was created, but the folder couldn't be synced: {warning}. It is already committed; do not retry creating it."
                ),
                cx,
            );
        }
        Ok(())
    }

    /// Close the ActionPanel without sending anything, restoring the graph.
    pub(super) fn close_action_panel(&mut self, cx: &mut Context<Self>) {
        self.action_panel_sub = None;
        self.action_panel = None;
        self.action_panel_guard = None;
        if self.view == MainView::ActionPanel {
            self.view = MainView::Tab(self.return_tab);
        }
        self.focus_active_panel(cx);
        cx.notify();
    }

    pub(super) fn cancel_pending_action(&mut self, cx: &mut Context<Self>) {
        if self.action_pending.take().is_some() {
            self.action_seq = self.action_seq.wrapping_add(1);
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Source;
    use crate::graph::NodeKind;

    fn model(id: &str) -> Model {
        Model {
            source: Source::Pi,
            id: id.to_string(),
            label: id.to_string(),
        }
    }

    fn local() -> LocalConfig {
        LocalConfig {
            base_url: "http://127.0.0.1:11434/v1".to_string(),
            key_env: String::new(),
        }
    }

    fn action(build: bool) -> SavedAction {
        SavedAction {
            id: Uuid::new_v4(),
            canvas_id: Uuid::new_v4(),
            node_id: None,
            name: "Release notes".to_string(),
            build,
        }
    }

    #[test]
    fn context_prefix_matches_agent_context_and_prepends_exactly_once() {
        let mut graph = Graph::new();
        graph
            .add_node(
                NodeKind::Function,
                "Write notes",
                "Produce release notes from the workspace.",
                0.0,
                0.0,
            )
            .expect("add Function");
        let prepared =
            workflow::prepare(&graph, None, &BTreeMap::new(), Access::Ask).expect("prepare Ask");
        let original = prepared.prompt.clone();
        assert!(original.starts_with("# Workflow run"));

        let guidance = "Follow the house style.";
        let memory = "Use short headings.";
        let prefix = action_prefix(guidance, memory);
        let expected_full =
            AgentContext::build(guidance, memory, &[], &original, &ContextLimits::default())
                .render();
        assert_eq!(format!("{prefix}{original}"), expected_full);
        assert_eq!(expected_full.matches(guidance).count(), 1);
        assert_eq!(expected_full.matches(memory).count(), 1);
        assert!(!prefix.contains("# Workflow run"));

        // Empty and whitespace-only guidance/memory are truly empty: no
        // `User request:` header is prepended to the workflow prompt.
        assert_eq!(action_prefix("", ""), "");
        assert_eq!(action_prefix("  \n\t", "   "), "");
        assert!(!action_prefix("\t", "\n").contains("User request:"));
        let guidance_only = action_prefix("Follow the house style.", "");
        assert!(guidance_only.starts_with("Guidance:\nFollow the house style."));
        assert!(guidance_only.contains("User request:\n"));
        assert_eq!(
            guidance_only,
            AgentContext::build(
                "Follow the house style.",
                "",
                &[],
                "",
                &ContextLimits::default(),
            )
            .render()
        );
        assert!(action_prefix("", "Use short headings.").starts_with("Workspace memory:\n"));
    }

    fn assert_no_sentinel_in_tree(root: &Path, sentinel: &str) {
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries {
                let entry = entry.expect("read directory entry");
                let path = entry.path();
                let file_type = entry.file_type().expect("read file type");
                if file_type.is_dir() {
                    stack.push(path);
                } else if file_type.is_file() {
                    let bytes = std::fs::read(&path).expect("read persisted file");
                    let text = String::from_utf8_lossy(&bytes);
                    assert!(
                        !text.contains(sentinel),
                        "sentinel leaked into {}",
                        path.display()
                    );
                }
            }
        }
    }

    #[test]
    fn action_input_values_reach_only_the_live_request_not_persisted_history() {
        use aero::canvases::CanvasBook;
        use aero::store::{Store, TranscriptEntry};

        const SENTINEL: &str = "AERO_PRIVATE_INPUT_SENTINEL_7f3c9a2e";
        let data = tempfile::tempdir().expect("temp data dir");
        let workspace = tempfile::tempdir().expect("temp workspace dir");
        let data_root = data.path();
        let workspace_path = workspace.path();
        let store = Store::open_at(data_root).expect("open store");

        let mut graph = Graph::new();
        let node = graph
            .add_node(
                NodeKind::Function,
                "Write {{topic}}",
                "Address {{topic}} using the workspace.",
                0.0,
                0.0,
            )
            .expect("add Function");
        let mut book = CanvasBook::open(&store, workspace_path).expect("open canvas book");
        let canvas_id = book.active_id();
        graph
            .save_to_path(book.canvas_path(canvas_id).expect("canvas path"))
            .expect("save canvas graph");
        let ask_pin = book
            .pin_action(canvas_id, Some(node), "Pinned Ask")
            .expect("pin Ask action");
        let build_pin = book
            .pin_build_action(canvas_id, Some(node), "Pinned Build")
            .expect("pin Build action");

        let guidance = "Keep answers concise.";
        let memory = "Synthetic workspace memory.";
        let prefix = action_prefix(guidance, memory);
        assert_eq!(
            prefix,
            AgentContext::build(guidance, memory, &[], "", &ContextLimits::default()).render()
        );
        let parameters = workflow::parameters(&graph, Some(node)).expect("parameters");
        assert_eq!(parameters, vec!["topic".to_string()]);
        let inputs = BTreeMap::from([("topic".to_string(), SENTINEL.to_string())]);

        for (build, pin) in [(false, &ask_pin), (true, &build_pin)] {
            let access = if build { Access::Build } else { Access::Ask };
            let prepared =
                workflow::prepare(&graph, Some(node), &inputs, access).expect("prepare workflow");
            // The actual reviewed request sent to the model is exact and does
            // contain the user's sentinel where the workflow placeholder was.
            let live_request = format!("{prefix}{}", prepared.prompt);
            assert!(live_request.contains(SENTINEL));
            assert!(!live_request.contains("{{topic}}"));
            assert_eq!(
                workflow::prepare(&graph, Some(node), &inputs, access)
                    .expect("re-prepare exact request")
                    .prompt,
                prepared.prompt
            );

            let persisted_task =
                persisted_action_task(&live_request, &prefix, &parameters).expect("safe task");
            assert!(!persisted_task.contains(SENTINEL), "{persisted_task}");
            assert!(persisted_task.contains("{{topic}}"), "{persisted_task}");
            let summary = action_summary(pin, prepared.node_count, "Canvas 1");
            assert!(!summary.contains(SENTINEL), "{summary}");
            let user_entry = action_entry(&summary, &persisted_task, build);
            assert!(!user_entry.text.contains(SENTINEL), "{}", user_entry.text);

            // Success, cancel/stop, and quit all persist the same ActiveRun
            // user_entry. No path stores the substituted prompt.
            for stopped in [false, true] {
                let name = format!(
                    "Action {} {}",
                    if build { "build" } else { "ask" },
                    if stopped { "cancelled" } else { "success" }
                );
                let conversation = store
                    .create_conversation(workspace_path, &name)
                    .expect("create action chat");
                let mut entries = vec![user_entry.clone()];
                if stopped {
                    entries.push(TranscriptEntry::tool(
                        "Stopped by user before a reply was produced.",
                    ));
                } else {
                    entries.push(TranscriptEntry::assistant(
                        "Completed without echoing the user-supplied value.",
                    ));
                }
                store
                    .append_turn(workspace_path, conversation.id, &entries)
                    .expect("persist action turn");
                let stored = store
                    .open_conversation(workspace_path, conversation.id)
                    .expect("reopen action chat");
                for entry in &stored.entries {
                    assert!(
                        !entry.text.contains(SENTINEL),
                        "stored entry leaked sentinel: {}",
                        entry.text
                    );
                }
                let context = store
                    .build_context(
                        workspace_path,
                        conversation.id,
                        "follow-up question",
                        &ContextLimits::default(),
                    )
                    .expect("build follow-up context");
                let rendered = context.render();
                assert!(!rendered.contains(SENTINEL), "{rendered}");
                assert!(rendered.contains("{{topic}}"), "{rendered}");
            }
        }

        // Actions without inputs preserve the existing literal workflow prompt
        // as their persisted task.
        let mut plain_graph = Graph::new();
        plain_graph
            .add_node(NodeKind::Function, "Plain task", "Plain body.", 0.0, 0.0)
            .expect("add plain Function");
        let plain = workflow::prepare(&plain_graph, None, &BTreeMap::new(), Access::Ask)
            .expect("prepare plain workflow");
        let prefixed_plain = format!("{prefix}{}", plain.prompt);
        assert_eq!(
            persisted_action_task(&prefixed_plain, &prefix, &[]).expect("plain task"),
            plain.prompt
        );
        assert_eq!(
            persisted_action_task(&plain.prompt, "", &[]).expect("unprefixed plain task"),
            plain.prompt
        );

        // The pin metadata, graph, conversations and follow-up history files
        // contain no sentinel anywhere in app data or the workspace.
        drop(book);
        assert_no_sentinel_in_tree(data_root, SENTINEL);
        assert_no_sentinel_in_tree(workspace_path, SENTINEL);
        let reopened = CanvasBook::open(&store, workspace_path).expect("reopen canvas book");
        assert_eq!(reopened.actions().len(), 2);
        assert!(reopened.action(ask_pin.id).is_some());
        assert!(reopened.action(build_pin.id).is_some());
    }

    #[test]
    fn action_panel_is_required_for_parameters_and_any_build() {
        assert!(!needs_action_panel(&action(false), &[]));
        assert!(needs_action_panel(&action(false), &["topic".to_string()]));
        assert!(needs_action_panel(&action(true), &[]));
        assert!(needs_action_panel(&action(true), &["topic".to_string()]));
    }

    #[test]
    fn frozen_run_guard_rejects_workspace_memory_model_canvas_or_graph_changes() {
        let graph = Graph::new();
        let frozen = FrozenRun {
            workspace: PathBuf::from("/tmp/workspace-a"),
            memory: "memory".to_string(),
            guidance: Some("guidance".to_string()),
            model: model("model-a"),
            local: local(),
            active_canvas_id: Uuid::new_v4(),
            active_graph: graph.clone(),
        };
        let workspace = Path::new("/tmp/workspace-a");
        let check = |workspace: Option<&Path>,
                     memory: &str,
                     guidance: Option<&str>,
                     model: &Model,
                     local: &LocalConfig,
                     canvas: Option<Uuid>,
                     graph: &Graph| {
            frozen.stale_reason(workspace, memory, guidance, model, local, canvas, graph)
        };
        assert_eq!(
            check(
                Some(workspace),
                "memory",
                Some("guidance"),
                &model("model-a"),
                &local(),
                Some(frozen.active_canvas_id),
                &graph
            ),
            None
        );
        assert!(
            check(
                Some(Path::new("/tmp/workspace-b")),
                "memory",
                Some("guidance"),
                &model("model-a"),
                &local(),
                Some(frozen.active_canvas_id),
                &graph
            )
            .is_some()
        );
        assert!(
            check(
                Some(workspace),
                "changed",
                Some("guidance"),
                &model("model-a"),
                &local(),
                Some(frozen.active_canvas_id),
                &graph
            )
            .is_some()
        );
        assert!(
            check(
                Some(workspace),
                "memory",
                Some("changed"),
                &model("model-a"),
                &local(),
                Some(frozen.active_canvas_id),
                &graph
            )
            .is_some()
        );
        assert!(
            check(
                Some(workspace),
                "memory",
                Some("guidance"),
                &model("model-b"),
                &local(),
                Some(frozen.active_canvas_id),
                &graph
            )
            .is_some()
        );
        assert!(
            check(
                Some(workspace),
                "memory",
                Some("guidance"),
                &model("model-a"),
                &local(),
                Some(Uuid::new_v4()),
                &graph
            )
            .is_some()
        );
        let edited = Graph::starter();
        assert!(
            check(
                Some(workspace),
                "memory",
                Some("guidance"),
                &model("model-a"),
                &local(),
                Some(frozen.active_canvas_id),
                &edited
            )
            .is_some()
        );
    }

    #[test]
    fn action_storage_preflight_refuses_oversized_entries_without_creating_empty_chats_or_leaking_inputs()
     {
        use aero::store::{ConversationLimits, Store};

        const SENTINEL: &str = "AERO_PRIVATE_ACTION_INPUT_2d8e4b91";
        let limits = ConversationLimits {
            max_bytes: 8 * 1024,
            max_entries: 100,
        };
        let data = tempfile::tempdir().expect("temp data dir");
        let workspace = tempfile::tempdir().expect("temp workspace dir");
        let store = Store::open_at_with_limits(data.path(), limits).expect("open store");
        let action = action(false);

        // Action inputs are persisted only as placeholder names, so even a huge
        // live input value stays storable and never appears in the entry.
        let parameters = vec!["topic".to_string()];
        let prepared = Prepared {
            prompt: format!("Expanded prompt {}", SENTINEL.repeat(1_000)),
            images: Vec::new(),
            node_count: 1,
        };
        let persisted =
            persisted_action_task(&prepared.prompt, "", &parameters).expect("safe task");
        let summary = action_summary(&action, prepared.node_count, "Canvas 1");
        let entry = action_entry(&summary, &persisted, false);
        assert!(!entry.text.contains(SENTINEL));
        assert!(preflight_turn_entry(&entry, store.conversation_limits(), "action").is_ok());

        // A parameterless expanded action entry that exceeds the configured
        // store budget is refused before any dedicated chat is created.
        let oversized_task = "x".repeat(4_000);
        let oversized_summary = action_summary(&action, 1, "Canvas 1");
        let oversized_entry = action_entry(&oversized_summary, &oversized_task, true);
        let refusal = preflight_turn_entry(&oversized_entry, store.conversation_limits(), "action")
            .expect_err("oversized action entry must be refused");
        assert!(refusal.contains("8192"), "{refusal}");
        assert!(refusal.contains("no chat was created"), "{refusal}");
        let helper_refusal = create_dedicated_chat_if_entry_fits(
            &store,
            workspace.path(),
            "Action build · Oversized",
            &oversized_entry,
            "action",
        )
        .expect_err("dedicated action chat helper must refuse before creation");
        assert!(helper_refusal.contains("8192"), "{helper_refusal}");
        assert!(
            store
                .list_conversations(workspace.path())
                .expect("list conversations")
                .is_empty(),
            "refused action dispatch must not leave an empty chat"
        );

        // At the exact boundary the same helper creates exactly one chat.
        let exact_budget =
            limits.fresh_entries_budget() - super::super::state::STORAGE_TURN_HEADROOM_BYTES;
        let base_entry = action_entry(&oversized_summary, "", true);
        let base_cost = crate::store::transcript_entry_storage_upper_bound(&base_entry);
        let exact_len = exact_budget - base_cost;
        let boundary_entry = action_entry(&oversized_summary, &"x".repeat(exact_len), true);
        assert_eq!(
            crate::store::transcript_entry_storage_upper_bound(&boundary_entry),
            exact_budget
        );
        assert!(preflight_turn_entry(&boundary_entry, limits, "action").is_ok());
        let created = create_dedicated_chat_if_entry_fits(
            &store,
            workspace.path(),
            "Action build · Boundary",
            &boundary_entry,
            "action",
        )
        .expect("exact boundary creates the single action chat");
        assert!(created.1.is_none());
        let chats = store
            .list_conversations(workspace.path())
            .expect("list conversations");
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].id, created.0.id);
    }

    #[test]
    fn action_graph_flush_resolves_only_a_current_clean_save() {
        assert_eq!(
            action_flush_decision(AsyncGraphSaveStatus::Saved, None),
            ActionFlushDecision::Resolve
        );
        // The save committed, but model/workspace/memory/canvas/graph state
        // changed while it was in flight: no dispatch.
        assert_eq!(
            action_flush_decision(
                AsyncGraphSaveStatus::Saved,
                Some(
                    "The model or endpoint changed while the action was being prepared, so it was not run."
                )
            ),
            ActionFlushDecision::RejectStaleSnapshot(
                "The model or endpoint changed while the action was being prepared, so it was not run."
            )
        );
        // A newer edit landed during save; edits stay dirty and are retried
        // rather than running the action against an older snapshot.
        assert_eq!(
            action_flush_decision(AsyncGraphSaveStatus::Retry, None),
            ActionFlushDecision::Retry
        );
        // Conflict or save failure keeps local edits and sends nothing.
        assert_eq!(
            action_flush_decision(
                AsyncGraphSaveStatus::Failed("Save conflict: disk changed".to_string()),
                None
            ),
            ActionFlushDecision::Failed("Save conflict: disk changed".to_string())
        );
    }
}
