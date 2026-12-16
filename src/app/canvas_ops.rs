//! Guarded background work for workspace/canvas operations.
//!
//! Canvas CRUD and pinned-action mutations used to load, validate and write
//! large graphs synchronously on the GUI thread. This module contains the
//! pure guard types and the filesystem work that may run on a background
//! worker:
//!
//! * `perform_graph_save` serialises the captured graph and commits it through
//!   the existing [`AutosaveGate`](super::persist::AutosaveGate), so stale
//!   writes are rejected exactly like autosave. Interactive workspace switches
//!   and New/Open graph replacements reuse the same worker path.
//! * `execute_canvas_mutation` applies one canvas-book operation to a cloned
//!   book (and loads any graph the operation needs) away from the UI thread.
//!
//! The UI side in `canvases.rs` snapshots the app state before starting and
//! checks it again before applying a result. Nothing in this module touches
//! GPUI state.

use std::path::{Path, PathBuf};

use aero::canvases::{Canvas, CanvasBook, CanvasGraph, GraphCommit, SavedAction};
use aero::graph::{Graph, NodeId};
use aero::store::Store;
use uuid::Uuid;

use super::persist::{AutosaveGate, CommitOutcome};

/// A user-requested canvas/action operation captured on the UI thread.
#[derive(Clone, Debug)]
pub(super) enum CanvasOpRequest {
    Select {
        canvas_id: Uuid,
    },
    Create {
        name: String,
    },
    Rename {
        canvas_id: Uuid,
        name: String,
    },
    Duplicate {
        source_id: Uuid,
        requested_name: String,
    },
    Delete {
        canvas_id: Uuid,
    },
    PinAction {
        name: String,
        node_id: Option<NodeId>,
        build: bool,
    },
    UnpinAction {
        action_id: Uuid,
    },
}

impl CanvasOpRequest {
    /// Title used by blocking error dialogs when this operation fails before
    /// changing anything.
    pub(super) fn window_title(&self) -> &'static str {
        match self {
            Self::Select { .. } => "Couldn't switch canvas",
            Self::Create { .. } => "Couldn't create canvas",
            Self::Rename { .. } => "Couldn't rename canvas",
            Self::Duplicate { .. } => "Couldn't duplicate canvas",
            Self::Delete { .. } => "Couldn't delete canvas",
            Self::PinAction { .. } => "Couldn't pin action",
            Self::UnpinAction { .. } => "Couldn't unpin action",
        }
    }

    /// Message shown when the latest chat reply could not be flushed before
    /// the operation starts.
    pub(super) fn chat_save_failure(&self, err: &str) -> String {
        match self {
            Self::PinAction { .. } => format!(
                "The latest reply in the current chat couldn't be saved ({err}), so the action was not pinned."
            ),
            _ => format!(
                "The latest reply in the current chat couldn't be saved ({err}), so nothing was changed."
            ),
        }
    }

    /// Message shown when saving the current graph fails before the operation
    /// starts.
    pub(super) fn graph_save_failure(&self, message: &str) -> String {
        match self {
            Self::PinAction { .. } => format!(
                "The active canvas graph couldn't be saved before pinning ({message}), so the action was not pinned."
            ),
            _ => format!(
                "The current canvas graph couldn't be saved ({message}), so nothing was changed."
            ),
        }
    }

    /// Banner/overlay wording while the operation is in flight.
    pub(super) fn busy_detail(&self, phase: CanvasOpPhase) -> String {
        match (self, phase) {
            (Self::Select { .. }, CanvasOpPhase::Saving) => {
                "Saving the current canvas before switching…".to_string()
            }
            (Self::Select { .. }, CanvasOpPhase::Applying) => "Opening canvas…".to_string(),
            (Self::Create { .. }, CanvasOpPhase::Saving) => {
                "Saving the current canvas before creating a canvas…".to_string()
            }
            (Self::Create { .. }, CanvasOpPhase::Applying) => "Creating canvas…".to_string(),
            (Self::Rename { .. }, CanvasOpPhase::Saving) => {
                "Saving the current canvas before renaming…".to_string()
            }
            (Self::Rename { .. }, CanvasOpPhase::Applying) => "Renaming canvas…".to_string(),
            (Self::Duplicate { .. }, CanvasOpPhase::Saving) => {
                "Saving the current canvas before duplicating…".to_string()
            }
            (Self::Duplicate { .. }, CanvasOpPhase::Applying) => "Duplicating canvas…".to_string(),
            (Self::Delete { .. }, CanvasOpPhase::Saving) => {
                "Saving the current canvas before deleting…".to_string()
            }
            (Self::Delete { .. }, CanvasOpPhase::Applying) => "Deleting canvas…".to_string(),
            (Self::PinAction { .. }, CanvasOpPhase::Saving) => {
                "Saving the current canvas before pinning…".to_string()
            }
            (Self::PinAction { .. }, CanvasOpPhase::Applying) => "Pinning action…".to_string(),
            (Self::UnpinAction { .. }, CanvasOpPhase::Saving) => {
                "Saving the current canvas before unpinning…".to_string()
            }
            (Self::UnpinAction { .. }, CanvasOpPhase::Applying) => "Unpinning action…".to_string(),
        }
    }
}

/// Which half of a two-phase canvas operation is running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CanvasOpPhase {
    /// Serialising/committing the current dirty graph off the UI thread.
    Saving,
    /// Loading/validating/mutating the canvas book off the UI thread.
    Applying,
}

/// State snapshotted before a canvas operation starts and checked again
/// before a background result is applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CanvasOpGuard {
    pub workspace: Option<PathBuf>,
    pub active_canvas_id: Option<Uuid>,
    pub editor_id: u64,
    pub change_seq: u64,
}

/// Live app state checked against a [`CanvasOpGuard`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CanvasState {
    pub workspace: Option<PathBuf>,
    pub active_canvas_id: Option<Uuid>,
    pub editor_id: u64,
    pub change_seq: u64,
    pub dirty: bool,
    pub writing: bool,
}

/// Why a completed canvas mutation must not be applied to the current state.
///
/// Genesis: a result may only touch the exact workspace, active canvas and
/// editor graph revision it was prepared against, and the graph must still be
/// clean (the save phase completed for that revision). This is intentionally
/// pure so stale-result cases can be regression-tested without a window.
pub(super) fn stale_canvas_completion(
    expected: &CanvasOpGuard,
    current: &CanvasState,
) -> Option<&'static str> {
    if current.workspace != expected.workspace {
        return Some("the workspace changed");
    }
    if current.active_canvas_id != expected.active_canvas_id {
        return Some("the active canvas changed");
    }
    if current.editor_id != expected.editor_id {
        return Some("the graph editor was replaced");
    }
    if current.change_seq != expected.change_seq || current.dirty || current.writing {
        return Some("the graph changed");
    }
    None
}

/// An in-flight canvas operation owned by the UI state.
#[derive(Clone, Debug)]
pub(super) struct PendingCanvasOp {
    pub seq: u64,
    pub request: CanvasOpRequest,
    pub phase: CanvasOpPhase,
    pub materialize_graph: bool,
    pub guard: CanvasOpGuard,
}

/// Captured work for saving the active graph before a canvas mutation.
pub(super) struct PendingGraphSave {
    pub save_seq: u64,
    pub change_seq: u64,
    pub path: PathBuf,
    pub graph: Graph,
}

/// Whether the save phase must write the active graph before a canvas
/// operation. Mirrors `flush_graph` (dirty/pending/error) and
/// `materialize_current_graph` (also a missing target file).
pub(super) fn needs_graph_flush(
    dirty: bool,
    writing: bool,
    has_error: bool,
    materialize: bool,
    target_exists: bool,
) -> bool {
    let pending = dirty || writing || has_error;
    if materialize {
        !target_exists || pending
    } else {
        pending
    }
}

/// Outcome of the background graph-save phase.
#[derive(Debug)]
pub(super) enum GraphSaveOutcome {
    Committed,
    CommittedWithWarning(String),
    Superseded,
    Conflict(String),
    Failed(String),
}

/// Serialise `graph` and commit it through the single-flight autosave gate.
/// Both the JSON encoding and fsync happen on the caller's (background)
/// thread; a stale sequence is rejected without touching the destination.
pub(super) fn perform_graph_save(
    gate: &AutosaveGate,
    save_seq: u64,
    path: &Path,
    graph: &Graph,
) -> GraphSaveOutcome {
    match graph.to_json() {
        Ok(json) => match gate.commit(save_seq, path, &json) {
            Ok(CommitOutcome::Committed) => GraphSaveOutcome::Committed,
            Ok(CommitOutcome::CommittedWithWarning(warning)) => {
                GraphSaveOutcome::CommittedWithWarning(warning)
            }
            Ok(CommitOutcome::Superseded) => GraphSaveOutcome::Superseded,
            Ok(CommitOutcome::Conflict(message)) => GraphSaveOutcome::Conflict(message),
            Err(err) => GraphSaveOutcome::Failed(format!("{err:#}")),
        },
        Err(err) => GraphSaveOutcome::Failed(format!("{err:#}")),
    }
}

/// Filesystem handles needed by background canvas operations.
#[derive(Clone)]
pub(super) struct CanvasWorkContext {
    pub store: Option<Store>,
    pub workspace: Option<PathBuf>,
}

impl CanvasWorkContext {
    fn store(&self) -> Result<&Store, String> {
        self.store
            .as_ref()
            .ok_or_else(|| "local storage is unavailable".to_string())
    }

    fn workspace(&self) -> Result<&Path, String> {
        self.workspace
            .as_deref()
            .ok_or_else(|| "no workspace is open".to_string())
    }
}

/// Load a listed canvas graph and its save authority from its immutable
/// file. A missing legacy `graph.json` is the untouched starter (with a
/// missing-revision handle); a missing non-legacy file is an error (never
/// silently replaced here).
pub(super) fn load_canvas_graph(
    context: &CanvasWorkContext,
    book: &CanvasBook,
    canvas_id: Uuid,
) -> Result<(Graph, CanvasGraph), String> {
    let store = context.store()?;
    let workspace = context.workspace()?;
    let loaded = book
        .open_canvas_graph(canvas_id)
        .map_err(|err| format!("{err:#}"))?;
    let graph = match loaded.graph {
        Some(graph) => graph,
        None => {
            let path = book
                .canvas_path(canvas_id)
                .map_err(|err| format!("{err:#}"))?;
            let legacy = store
                .graph_path(workspace)
                .map_err(|err| format!("{err:#}"))?;
            if path == legacy {
                Graph::starter()
            } else {
                return Err(format!("graph file {} is missing", path.display()));
            }
        }
    };
    Ok((graph, loaded.handle))
}

/// Materialize a missing legacy starter graph for `canvas_id`. Non-legacy
/// missing source files are errors and are never silently replaced. A
/// committed-with-warning starter write returns the warning and continues.
fn materialize_canvas_source(
    context: &CanvasWorkContext,
    book: &CanvasBook,
    canvas_id: Uuid,
) -> Result<Option<String>, String> {
    let path = book
        .canvas_path(canvas_id)
        .map_err(|err| format!("{err:#}"))?;
    if path.exists() {
        return Ok(None);
    }
    let store = context.store()?;
    let workspace = context.workspace()?;
    let legacy = store
        .graph_path(workspace)
        .map_err(|err| format!("{err:#}"))?;
    if path == legacy {
        let loaded = book
            .open_canvas_graph(canvas_id)
            .map_err(|err| format!("{err:#}"))?;
        let json = Graph::starter()
            .to_json()
            .map_err(|err| format!("{err:#}"))?;
        match loaded.handle.commit(json.as_bytes()) {
            Ok(GraphCommit::Committed { .. }) => Ok(None),
            Ok(GraphCommit::CommittedWithWarning { warning, .. }) => Ok(Some(warning)),
            Err(err) => Err(format!(
                "the starter graph could not be materialized at {}: {err}",
                path.display()
            )),
        }
    } else {
        Err(format!(
            "the source canvas graph file is missing from {}",
            path.display()
        ))
    }
}

fn push_warning(warnings: &mut Vec<String>, warning: Option<String>) {
    if let Some(warning) = warning
        && !warning.is_empty()
    {
        warnings.push(warning);
    }
}

fn joined_warning(warnings: Vec<String>) -> Option<String> {
    if warnings.is_empty() {
        None
    } else {
        Some(warnings.join("; "))
    }
}

pub(super) struct SelectResult {
    pub book: CanvasBook,
    pub outcome: SelectOutcome,
    pub durability_warning: Option<String>,
}

pub(super) enum SelectOutcome {
    Selected {
        selected_name: String,
        graph: Box<Graph>,
        graph_handle: Box<CanvasGraph>,
    },
    LoadFailed(String),
    SelectFailed(String),
}

pub(super) struct CreateResult {
    pub book: CanvasBook,
    pub outcome: CreateOutcome,
    pub durability_warning: Option<String>,
}

pub(super) enum CreateOutcome {
    Created {
        created: Canvas,
        selected_name: Option<String>,
        selected_graph: Option<Box<Graph>>,
        selected_handle: Option<Box<CanvasGraph>>,
        select_error: Option<String>,
    },
    CreateFailed(String),
}

pub(super) struct RenameResult {
    pub book: CanvasBook,
    pub outcome: Result<RenameSuccess, String>,
    pub durability_warning: Option<String>,
}

pub(super) struct RenameSuccess {
    pub active_renamed: bool,
    pub new_name: String,
}

pub(super) struct DuplicateResult {
    pub book: CanvasBook,
    pub outcome: DuplicateOutcome,
    pub durability_warning: Option<String>,
}

pub(super) enum DuplicateOutcome {
    ReadyToSwitch {
        final_name: String,
        selected_name: String,
        graph: Box<Graph>,
        graph_handle: Box<CanvasGraph>,
    },
    SelectFailed {
        final_name: String,
        message: String,
        active_matches: bool,
    },
    SelectLoadFailed(String),
    SourcePrepFailed(String),
    DuplicateFailed(String),
}

pub(super) struct DeleteResult {
    pub book: CanvasBook,
    pub canvas_id: Uuid,
    pub target_name: String,
    pub pinned_removed: Vec<String>,
    pub active_before: Uuid,
    pub preflight_next: Option<Box<(Uuid, Graph, CanvasGraph)>>,
    pub outcome: DeleteOutcome,
}

pub(super) enum DeleteOutcome {
    Deleted,
    DeletedWithWarning(String),
    PreflightLoadFailed(String),
    DeleteFailed(String),
}

pub(super) struct PinResult {
    pub book: CanvasBook,
    pub active_name: String,
    pub outcome: Result<SavedAction, String>,
    pub durability_warning: Option<String>,
}

pub(super) struct UnpinResult {
    pub book: CanvasBook,
    pub name: String,
    pub outcome: Result<(), String>,
    pub durability_warning: Option<String>,
}

pub(super) enum CanvasMutationResult {
    Select(SelectResult),
    Create(CreateResult),
    Rename(RenameResult),
    Duplicate(DuplicateResult),
    Delete(DeleteResult),
    Pin(PinResult),
    Unpin(UnpinResult),
}

/// Execute one canvas-book mutation away from the UI thread.
pub(super) fn execute_canvas_mutation(
    context: &CanvasWorkContext,
    mut book: CanvasBook,
    request: CanvasOpRequest,
) -> CanvasMutationResult {
    match request {
        CanvasOpRequest::Select { canvas_id } => {
            let mut warnings = Vec::new();
            let outcome = match load_canvas_graph(context, &book, canvas_id) {
                Ok((graph, graph_handle)) => match book.select_canvas_with_report(canvas_id) {
                    Ok(report) => {
                        push_warning(&mut warnings, report.durability_warning);
                        SelectOutcome::Selected {
                            selected_name: book.active().name.clone(),
                            graph: Box::new(graph),
                            graph_handle: Box::new(graph_handle),
                        }
                    }
                    Err(err) => SelectOutcome::SelectFailed(format!("{err:#}")),
                },
                Err(err) => SelectOutcome::LoadFailed(err),
            };
            CanvasMutationResult::Select(SelectResult {
                book,
                outcome,
                durability_warning: joined_warning(warnings),
            })
        }
        CanvasOpRequest::Create { name } => {
            let mut warnings = Vec::new();
            let outcome = match book.create_canvas_with_report(&name) {
                Ok(report) => {
                    push_warning(&mut warnings, report.durability_warning);
                    let created = report.canvas;
                    match book.open_canvas_graph(created.id) {
                        Ok(loaded) => {
                            let graph = loaded.graph.unwrap_or_else(Graph::new);
                            match book.select_canvas_with_report(created.id) {
                                Ok(selected) => {
                                    push_warning(&mut warnings, selected.durability_warning);
                                    CreateOutcome::Created {
                                        created,
                                        selected_name: Some(book.active().name.clone()),
                                        selected_graph: Some(Box::new(graph)),
                                        selected_handle: Some(Box::new(loaded.handle)),
                                        select_error: None,
                                    }
                                }
                                Err(err) => CreateOutcome::Created {
                                    created,
                                    selected_name: None,
                                    selected_graph: None,
                                    selected_handle: None,
                                    select_error: Some(format!("{err:#}")),
                                },
                            }
                        }
                        Err(err) => CreateOutcome::Created {
                            created,
                            selected_name: None,
                            selected_graph: None,
                            selected_handle: None,
                            select_error: Some(format!("{err:#}")),
                        },
                    }
                }
                Err(err) => CreateOutcome::CreateFailed(format!("{err:#}")),
            };
            CanvasMutationResult::Create(CreateResult {
                book,
                outcome,
                durability_warning: joined_warning(warnings),
            })
        }
        CanvasOpRequest::Rename { canvas_id, name } => {
            let mut warning = None;
            let outcome = match book.rename_canvas_with_report(canvas_id, &name) {
                Ok(report) => {
                    warning = report.durability_warning;
                    let active_renamed = book.active_id() == canvas_id;
                    let new_name = book
                        .canvases()
                        .iter()
                        .find(|canvas| canvas.id == canvas_id)
                        .map(|canvas| canvas.name.clone())
                        .unwrap_or(name);
                    Ok(RenameSuccess {
                        active_renamed,
                        new_name,
                    })
                }
                Err(err) => Err(format!("{err:#}")),
            };
            CanvasMutationResult::Rename(RenameResult {
                book,
                outcome,
                durability_warning: warning,
            })
        }
        CanvasOpRequest::Duplicate {
            source_id,
            requested_name,
        } => {
            let mut warnings = Vec::new();
            let outcome = match materialize_canvas_source(context, &book, source_id) {
                Ok(warning) => {
                    push_warning(&mut warnings, warning);
                    match super::canvases::duplicate_named_canvas_with_report(
                        &mut book,
                        source_id,
                        &requested_name,
                    ) {
                        Ok(duplicate) => {
                            push_warning(&mut warnings, duplicate.durability_warning);
                            let created = duplicate.canvas;
                            let final_name = created.name.clone();
                            match load_canvas_graph(context, &book, created.id) {
                                Ok((graph, graph_handle)) => {
                                    match book.select_canvas_with_report(created.id) {
                                        Ok(selected) => {
                                            push_warning(
                                                &mut warnings,
                                                selected.durability_warning,
                                            );
                                            DuplicateOutcome::ReadyToSwitch {
                                                final_name,
                                                selected_name: book.active().name.clone(),
                                                graph: Box::new(graph),
                                                graph_handle: Box::new(graph_handle),
                                            }
                                        }
                                        Err(err) => DuplicateOutcome::SelectFailed {
                                            final_name,
                                            message: format!("{err:#}"),
                                            active_matches: book.active_id() == created.id,
                                        },
                                    }
                                }
                                Err(err) => DuplicateOutcome::SelectLoadFailed(err),
                            }
                        }
                        Err(message) => DuplicateOutcome::DuplicateFailed(message),
                    }
                }
                Err(message) => DuplicateOutcome::SourcePrepFailed(message),
            };
            CanvasMutationResult::Duplicate(DuplicateResult {
                book,
                outcome,
                durability_warning: joined_warning(warnings),
            })
        }
        CanvasOpRequest::Delete { canvas_id } => {
            let Some(target) = book
                .canvases()
                .iter()
                .find(|canvas| canvas.id == canvas_id)
                .cloned()
            else {
                return CanvasMutationResult::Delete(DeleteResult {
                    target_name: "Canvas".to_string(),
                    pinned_removed: Vec::new(),
                    active_before: book.active_id(),
                    preflight_next: None,
                    outcome: DeleteOutcome::DeleteFailed(format!(
                        "canvas {canvas_id} does not exist"
                    )),
                    book,
                    canvas_id,
                });
            };
            let target_name = target.name.clone();
            let pinned_removed: Vec<String> = book
                .actions()
                .iter()
                .filter(|action| action.canvas_id == canvas_id)
                .map(|action| action.name.clone())
                .collect();
            let active_before = book.active_id();
            let preflight_next = if active_before == canvas_id {
                let canvases = book.canvases();
                let index = canvases.iter().position(|c| c.id == canvas_id).unwrap_or(0);
                let remaining_len = canvases.len().saturating_sub(1);
                let neighbor = if remaining_len == 0 {
                    0
                } else {
                    index.min(remaining_len - 1)
                };
                let next_id = canvases
                    .iter()
                    .filter(|c| c.id != canvas_id)
                    .nth(neighbor)
                    .map(|c| c.id);
                match next_id {
                    Some(next_id) => match load_canvas_graph(context, &book, next_id) {
                        Ok((graph, graph_handle)) => Some(Box::new((next_id, graph, graph_handle))),
                        Err(err) => {
                            return CanvasMutationResult::Delete(DeleteResult {
                                book,
                                canvas_id,
                                target_name,
                                pinned_removed,
                                active_before,
                                preflight_next: None,
                                outcome: DeleteOutcome::PreflightLoadFailed(err),
                            });
                        }
                    },
                    None => None,
                }
            } else {
                None
            };
            let outcome = match book.delete_canvas_with_report(canvas_id) {
                Ok(report) => match report.durability_warning {
                    Some(warning) => DeleteOutcome::DeletedWithWarning(warning),
                    None => DeleteOutcome::Deleted,
                },
                Err(err) => DeleteOutcome::DeleteFailed(format!("{err:#}")),
            };
            CanvasMutationResult::Delete(DeleteResult {
                book,
                canvas_id,
                target_name,
                pinned_removed,
                active_before,
                preflight_next,
                outcome,
            })
        }
        CanvasOpRequest::PinAction {
            name,
            node_id,
            build,
        } => {
            let active_id = book.active_id();
            let active_name = book.active().name.clone();
            let (outcome, durability_warning) =
                match book.pin_action_with_access_report(active_id, node_id, &name, build) {
                    Ok(report) => (Ok(report.action), report.durability_warning),
                    Err(err) => (Err(format!("{err:#}")), None),
                };
            CanvasMutationResult::Pin(PinResult {
                book,
                active_name,
                outcome,
                durability_warning,
            })
        }
        CanvasOpRequest::UnpinAction { action_id } => {
            let name = book
                .action(action_id)
                .map(|action| action.name.clone())
                .unwrap_or_else(|| "Action".to_string());
            let (outcome, durability_warning) = match book.unpin_action_with_report(action_id) {
                Ok(report) => (Ok(()), report.durability_warning),
                Err(err) => (Err(format!("{err:#}")), None),
            };
            CanvasMutationResult::Unpin(UnpinResult {
                book,
                name,
                outcome,
                durability_warning,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aero::graph::NodeKind;

    fn guard() -> CanvasOpGuard {
        CanvasOpGuard {
            workspace: Some(PathBuf::from("/tmp/workspace")),
            active_canvas_id: None,
            editor_id: 7,
            change_seq: 11,
        }
    }

    fn state() -> CanvasState {
        CanvasState {
            workspace: Some(PathBuf::from("/tmp/workspace")),
            active_canvas_id: None,
            editor_id: 7,
            change_seq: 11,
            dirty: false,
            writing: false,
        }
    }

    #[test]
    fn stale_completion_is_rejected_for_workspace_canvas_editor_and_graph_changes() {
        let expected = guard();
        assert_eq!(stale_canvas_completion(&expected, &state()), None);

        let mut changed = state();
        changed.workspace = Some(PathBuf::from("/tmp/other"));
        assert_eq!(
            stale_canvas_completion(&expected, &changed),
            Some("the workspace changed")
        );

        let mut changed = state();
        changed.active_canvas_id = Some(Uuid::new_v4());
        assert_eq!(
            stale_canvas_completion(&expected, &changed),
            Some("the active canvas changed")
        );

        let mut changed = state();
        changed.editor_id = 8;
        assert_eq!(
            stale_canvas_completion(&expected, &changed),
            Some("the graph editor was replaced")
        );

        let mut changed = state();
        changed.change_seq = 12;
        assert_eq!(
            stale_canvas_completion(&expected, &changed),
            Some("the graph changed")
        );

        // A late dirty/writing graph is never replaced by a stale result.
        let mut changed = state();
        changed.dirty = true;
        assert_eq!(
            stale_canvas_completion(&expected, &changed),
            Some("the graph changed")
        );
        let mut changed = state();
        changed.writing = true;
        assert_eq!(
            stale_canvas_completion(&expected, &changed),
            Some("the graph changed")
        );
    }

    #[test]
    fn graph_save_uses_the_existing_gate_and_rejects_stale_sequences() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("graph.json");
        let graph = Graph::new();
        let gate = AutosaveGate::new();

        let stale = gate.begin();
        let newest = gate.begin();
        assert!(matches!(
            perform_graph_save(&gate, stale, &path, &graph),
            GraphSaveOutcome::Superseded
        ));
        assert!(!path.exists(), "stale save must not touch the destination");

        assert!(matches!(
            perform_graph_save(&gate, newest, &path, &graph),
            GraphSaveOutcome::Committed
        ));
        assert_eq!(
            std::fs::read_to_string(&path).expect("saved graph"),
            graph.to_json().expect("expected json")
        );
    }

    #[test]
    fn busy_detail_names_the_phase_and_operation() {
        let select = CanvasOpRequest::Select {
            canvas_id: Uuid::new_v4(),
        };
        assert!(select.busy_detail(CanvasOpPhase::Saving).contains("Saving"));
        assert!(
            select
                .busy_detail(CanvasOpPhase::Applying)
                .contains("Opening")
        );
        let pin = CanvasOpRequest::PinAction {
            name: "Run".to_string(),
            node_id: None,
            build: false,
        };
        assert!(
            pin.chat_save_failure("disk full")
                .contains("action was not pinned")
        );
        assert!(
            select
                .graph_save_failure("disk full")
                .contains("nothing was changed")
        );
    }

    #[test]
    fn missing_legacy_source_materializes_starter_but_non_legacy_missing_fails() {
        let data = tempfile::tempdir().expect("data dir");
        let workspace = tempfile::tempdir().expect("workspace dir");
        let store = Store::open_at(data.path()).expect("open store");
        let mut book = CanvasBook::open(&store, workspace.path()).expect("open book");
        let legacy_id = book.active_id();
        let context = CanvasWorkContext {
            store: Some(store.clone()),
            workspace: Some(workspace.path().to_path_buf()),
        };
        // Fresh legacy file is absent; copying it materializes the starter.
        let warning =
            materialize_canvas_source(&context, &book, legacy_id).expect("materialize starter");
        assert!(warning.is_none());
        assert_eq!(
            Graph::load_from_path(book.canvas_path(legacy_id).unwrap()).unwrap(),
            Graph::starter()
        );
        let second = book.create_canvas("Second").expect("create canvas");
        let second_path = book.canvas_path(second.id).unwrap();
        std::fs::remove_file(&second_path).expect("remove source file");
        let err = materialize_canvas_source(&context, &book, second.id)
            .expect_err("missing non-legacy source must not be replaced");
        assert!(err.contains("missing"));
        assert!(!second_path.exists());
    }

    #[test]
    fn select_load_failure_leaves_the_book_untouched() {
        let data = tempfile::tempdir().expect("data dir");
        let workspace = tempfile::tempdir().expect("workspace dir");
        let store = Store::open_at(data.path()).expect("open store");
        let mut book = CanvasBook::open(&store, workspace.path()).expect("open book");
        let first = book.active_id();
        let second = book.create_canvas("Broken").expect("create canvas");
        std::fs::write(book.canvas_path(second.id).unwrap(), "{not json").expect("corrupt graph");
        let context = CanvasWorkContext {
            store: Some(store),
            workspace: Some(workspace.path().to_path_buf()),
        };
        let result = execute_canvas_mutation(
            &context,
            book.clone(),
            CanvasOpRequest::Select {
                canvas_id: second.id,
            },
        );
        let CanvasMutationResult::Select(result) = result else {
            panic!("expected select result");
        };
        assert!(matches!(result.outcome, SelectOutcome::LoadFailed(_)));
        assert_eq!(result.book.active_id(), first);
        assert_eq!(result.book.canvases(), book.canvases());
    }

    #[test]
    fn dirty_clean_and_materialize_switch_cases_choose_the_right_save_phase() {
        // Clean existing graph: nothing to save, switch proceeds directly.
        assert!(!needs_graph_flush(false, false, false, false, true));
        // Dirty graph, pending write or previous error must be flushed before
        // switching/creating/renaming/deleting/pinning.
        assert!(needs_graph_flush(true, false, false, false, true));
        assert!(needs_graph_flush(false, true, false, false, true));
        assert!(needs_graph_flush(false, false, true, false, true));
        // Materialize (pin/duplicate active) also writes a missing starter.
        assert!(needs_graph_flush(false, false, false, true, false));
        assert!(!needs_graph_flush(false, false, false, true, true));
    }

    #[test]
    fn select_mutation_persists_active_tab_and_returns_new_authority() {
        let data = tempfile::tempdir().expect("data dir");
        let workspace = tempfile::tempdir().expect("workspace dir");
        let store = Store::open_at(data.path()).expect("open store");
        let mut book = CanvasBook::open(&store, workspace.path()).expect("open book");
        let first = book.active_id();
        let second = book.create_canvas("Second").expect("create canvas");
        let context = CanvasWorkContext {
            store: Some(store.clone()),
            workspace: Some(workspace.path().to_path_buf()),
        };
        let result = execute_canvas_mutation(
            &context,
            book.clone(),
            CanvasOpRequest::Select {
                canvas_id: second.id,
            },
        );
        let CanvasMutationResult::Select(result) = result else {
            panic!("expected select result");
        };
        let SelectOutcome::Selected {
            selected_name,
            graph,
            graph_handle,
        } = result.outcome
        else {
            panic!("expected selected canvas");
        };
        assert_eq!(selected_name, "Second");
        assert_eq!(*graph, Graph::new());
        assert_eq!(graph_handle.canvas_id(), second.id);
        assert_eq!(result.book.active_id(), second.id);
        // The persisted active tab matches and revision authority is valid.
        let reopened = CanvasBook::open(&store, workspace.path()).expect("reopen book");
        assert_eq!(reopened.active_id(), second.id);
        assert_ne!(reopened.active_id(), first);
        assert!(
            graph_handle.expected_revision()
                == aero::canvases::read_graph_revision(graph_handle.path()).unwrap()
        );
    }

    #[test]
    fn failed_delete_preflight_keeps_source_canvas_and_metadata() {
        let data = tempfile::tempdir().expect("data dir");
        let workspace = tempfile::tempdir().expect("workspace dir");
        let store = Store::open_at(data.path()).expect("open store");
        let mut book = CanvasBook::open(&store, workspace.path()).expect("open book");
        let first = book.active_id();
        let second = book.create_canvas("Broken next").expect("create canvas");
        let second_path = book.canvas_path(second.id).unwrap();
        std::fs::write(&second_path, "{not json").expect("corrupt next graph");
        // Keep the active canvas first; deleting it would preflight the broken
        // next canvas and must leave the book untouched.
        let context = CanvasWorkContext {
            store: Some(store.clone()),
            workspace: Some(workspace.path().to_path_buf()),
        };
        let result = execute_canvas_mutation(
            &context,
            book.clone(),
            CanvasOpRequest::Delete { canvas_id: first },
        );
        let CanvasMutationResult::Delete(result) = result else {
            panic!("expected delete result");
        };
        assert!(matches!(
            result.outcome,
            DeleteOutcome::PreflightLoadFailed(_)
        ));
        assert_eq!(result.book.active_id(), first);
        assert_eq!(result.book.canvases(), book.canvases());
        assert!(book.canvas_path(first).unwrap().exists() || first == book.active_id());
        // Persisted metadata still lists both canvases and first is active.
        let reopened = CanvasBook::open(&store, workspace.path()).expect("reopen book");
        assert_eq!(reopened.active_id(), first);
        assert_eq!(reopened.canvases().len(), 2);
    }

    #[test]
    fn slow_dirty_transition_save_runs_off_thread_and_cancel_or_close_supersedes_it() {
        use std::sync::{Arc, mpsc};
        use std::thread;

        let data = tempfile::tempdir().expect("data dir");
        let workspace = tempfile::tempdir().expect("workspace dir");
        let store = Store::open_at(data.path()).expect("open store");
        let book = CanvasBook::open(&store, workspace.path()).expect("open book");
        let handle = book
            .open_canvas_graph(book.active_id())
            .expect("open handle")
            .handle;
        let path = handle.path().to_path_buf();
        let gate = Arc::new(AutosaveGate::new());
        gate.set_workspace_authority(handle);

        let mut dirty_graph = Graph::new();
        dirty_graph
            .add_node(
                NodeKind::Function,
                "Edited before switch",
                "Keep this edit.",
                0.0,
                0.0,
            )
            .expect("add node");
        let dirty_json = dirty_graph.to_json().expect("dirty json");
        let save_seq = gate.begin();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker_gate = Arc::clone(&gate);
        let worker_path = path.clone();
        let worker_graph = dirty_graph.clone();
        let worker = thread::spawn(move || {
            started_tx.send(()).expect("started");
            release_rx.recv().expect("release slow worker");
            perform_graph_save(worker_gate.as_ref(), save_seq, &worker_path, &worker_graph)
        });
        started_rx.recv().expect("worker started");
        // While the slow worker is parked, the UI thread is free and the
        // destination still has not been touched.
        assert!(!path.exists());
        release_tx.send(()).expect("release worker");
        assert!(matches!(
            worker.join().expect("worker result"),
            GraphSaveOutcome::Committed
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), dirty_json);

        let mut cancelled_graph = Graph::new();
        cancelled_graph
            .add_node(
                NodeKind::Function,
                "Cancelled switch",
                "Must not overwrite.",
                10.0,
                0.0,
            )
            .expect("add node");
        let cancelled_seq = gate.begin();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker_gate = Arc::clone(&gate);
        let worker_path = path.clone();
        let worker = thread::spawn(move || {
            started_tx.send(()).expect("started");
            release_rx.recv().expect("release");
            perform_graph_save(
                worker_gate.as_ref(),
                cancelled_seq,
                &worker_path,
                &cancelled_graph,
            )
        });
        started_rx.recv().expect("worker started");
        // A newer workspace selection/cancel begins a newer sequence; the
        // stale worker must not touch the file.
        let _newer_seq = gate.begin();
        release_tx.send(()).expect("release");
        assert!(matches!(
            worker.join().expect("worker result"),
            GraphSaveOutcome::Superseded
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), dirty_json);

        let mut busy_graph = Graph::new();
        busy_graph
            .add_node(
                NodeKind::Function,
                "Busy transition",
                "Close sync flush must win.",
                20.0,
                0.0,
            )
            .expect("add node");
        let busy_seq = gate.begin();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker_gate = Arc::clone(&gate);
        let worker_path = path.clone();
        let worker = thread::spawn(move || {
            started_tx.send(()).expect("started");
            release_rx.recv().expect("release");
            perform_graph_save(worker_gate.as_ref(), busy_seq, &worker_path, &busy_graph)
        });
        started_rx.recv().expect("worker started");
        // Close/quit remains synchronous: its flush invalidates the in-flight
        // background save and writes the exact current revision.
        let mut close_graph = Graph::new();
        close_graph
            .add_node(
                NodeKind::Function,
                "Latest on close",
                "Critical durability.",
                30.0,
                0.0,
            )
            .expect("add node");
        let close_json = close_graph.to_json().expect("close json");
        assert_eq!(
            gate.flush(&path, &close_json).expect("sync close flush"),
            CommitOutcome::Committed
        );
        release_tx.send(()).expect("release");
        assert!(matches!(
            worker.join().expect("worker result"),
            GraphSaveOutcome::Superseded
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), close_json);
    }

    #[test]
    fn workspace_transition_conflict_preserves_remote_file_and_local_edits() {
        let data = tempfile::tempdir().expect("data dir");
        let workspace = tempfile::tempdir().expect("workspace dir");
        let store = Store::open_at(data.path()).expect("open store");
        let book_a = CanvasBook::open(&store, workspace.path()).expect("open book a");
        let book_b = CanvasBook::open(&store, workspace.path()).expect("open book b");
        let canvas_id = book_a.active_id();
        let handle_a = book_a
            .open_canvas_graph(canvas_id)
            .expect("load handle a")
            .handle;
        let handle_b = book_b
            .open_canvas_graph(canvas_id)
            .expect("load handle b")
            .handle;
        let path = handle_a.path().to_path_buf();
        let remote = Graph::starter();
        let remote_json = remote.to_json().expect("remote json");
        let mut local = Graph::new();
        local
            .add_node(
                NodeKind::Function,
                "Local draft edit",
                "Never overwritten by conflict.",
                0.0,
                0.0,
            )
            .expect("add local node");
        let local_json = local.to_json().expect("local json");
        assert_ne!(local_json, remote_json);

        let gate_a = AutosaveGate::new();
        let gate_b = AutosaveGate::new();
        gate_a.set_workspace_authority(handle_a);
        gate_b.set_workspace_authority(handle_b);
        let seq_b = gate_b.begin();
        assert!(matches!(
            perform_graph_save(&gate_b, seq_b, &path, &remote),
            GraphSaveOutcome::Committed
        ));

        let seq_a = gate_a.begin();
        let conflict = perform_graph_save(&gate_a, seq_a, &path, &local);
        let GraphSaveOutcome::Conflict(message) = conflict else {
            panic!("expected a visible transition conflict, got {conflict:?}");
        };
        assert!(message.contains("changed"), "{message}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), remote_json);

        // The local edits are still intact and Save As rescue remains possible.
        let rescue = workspace.path().join("rescued-local.json");
        gate_a
            .save_copy_guard()
            .write(&rescue, local_json.as_bytes())
            .expect("Save As copy during conflict");
        assert_eq!(std::fs::read_to_string(&rescue).unwrap(), local_json);
    }

    #[test]
    fn workspace_transition_save_failure_keeps_target_untouched() {
        let dir = tempfile::tempdir().expect("temp dir");
        let draft = dir.path().join("draft-graph.json");
        // A directory at the lock path makes the local-draft commit fail
        // before touching the destination.
        let bad_lock = dir.path().join("not-a-lock");
        std::fs::create_dir(&bad_lock).expect("seed directory lock");
        let gate = AutosaveGate::new();
        gate.set_local_draft_authority(
            draft.clone(),
            bad_lock,
            aero::canvases::GraphRevision::missing(),
        );
        let mut local = Graph::new();
        local
            .add_node(
                NodeKind::Function,
                "Keep on failure",
                "Local edit.",
                0.0,
                0.0,
            )
            .expect("add node");
        let seq = gate.begin();
        let outcome = perform_graph_save(&gate, seq, &draft, &local);
        let GraphSaveOutcome::Failed(message) = outcome else {
            panic!("expected failed transition save, got {outcome:?}");
        };
        assert!(
            message.contains("not a regular file"),
            "unexpected failure: {message}"
        );
        assert!(!draft.exists(), "failed save must not create the target");
        assert_eq!(
            local.to_json().expect("local edits remain serialisable"),
            local.to_json().expect("same local edits")
        );
    }

    #[test]
    fn stale_transition_completion_rejects_a_b_a_canvas_and_document_identity() {
        let canvas = Uuid::new_v4();
        let mut expected = guard();
        expected.active_canvas_id = Some(canvas);
        let mut current = state();
        current.active_canvas_id = Some(canvas);
        assert_eq!(stale_canvas_completion(&expected, &current), None);

        // A -> B -> A: same workspace/canvas/change but a fresh editor entity.
        let mut replacement = current.clone();
        replacement.editor_id = 12;
        assert_eq!(
            stale_canvas_completion(&expected, &replacement),
            Some("the graph editor was replaced")
        );

        // The active canvas was deleted (or switched) while the save was busy.
        let mut deleted = current.clone();
        deleted.active_canvas_id = Some(Uuid::new_v4());
        assert_eq!(
            stale_canvas_completion(&expected, &deleted),
            Some("the active canvas changed")
        );
        let mut no_canvas = current.clone();
        no_canvas.active_canvas_id = None;
        assert_eq!(
            stale_canvas_completion(&expected, &no_canvas),
            Some("the active canvas changed")
        );

        // A newer edit (even if the user undoes back) changes change_seq.
        let mut edited = current;
        edited.change_seq = 12;
        assert_eq!(
            stale_canvas_completion(&expected, &edited),
            Some("the graph changed")
        );
    }
}
