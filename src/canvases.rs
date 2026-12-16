//! Persistent, workspace-scoped canvas book for aero.
//!
//! Each workspace owns an ordered list of named canvases and a list of pinned
//! reusable actions. Everything lives inside the store's canonical
//! workspace directory (never in the selected project folder):
//!
//! ```text
//! <workspace_dir>/canvases.json          metadata (canvases, active id, pins)
//! <workspace_dir>/graph.json             legacy graph + first canvas graph slot
//! <workspace_dir>/canvases/<uuid>.json   additional canvas graphs (immutable)
//! ```
//!
//! The first canvas created for a workspace keeps the legacy `graph.json` path
//! so an existing workspace upgrades without touching its graph bytes and the
//! existing autosave gate can keep targeting the same file. Every other canvas
//! owns a UUID-named file that is never renamed or reused: canvas names are
//! display metadata only. Pins store references (canvas id + optional Function
//! node id + name + access mode), never executable code or copied graph data.
//!
//! Metadata is parsed strictly (`deny_unknown_fields`, version check, unique
//! ids/names, live canvas references). Malformed or inconsistent metadata is
//! reported without modifying any file on disk.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::disk;
use crate::graph::{Graph, NodeId, NodeKind};
use crate::store::{FileLockGuard, Store, lock_file_exclusive};

const BOOK_FILE: &str = "canvases.json";
const BOOK_LOCK_FILE: &str = ".canvas-book.lock";
const CANVASES_DIR: &str = "canvases";
const BOOK_VERSION: u32 = 1;
const MAX_CANVAS_NAME_CHARS: usize = 80;
const MAX_ACTION_NAME_CHARS: usize = 80;

/// Maximum accepted size of one graph JSON slot (128 MiB), matching the graph
/// domain limit enforced by `Graph::to_json` and `Graph::load_from_path`.
const MAX_GRAPH_FILE_BYTES: usize = 128 * 1024 * 1024;
/// Canvas metadata is a small index of names/references, never graph data.
const MAX_METADATA_BYTES: usize = 2 * 1024 * 1024;
const MAX_BOOK_CANVASES: usize = 1024;
const MAX_BOOK_ACTIONS: usize = 4096;

/// One named canvas in the workspace's vertical tab list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Canvas {
    /// Stable UUID; also selects the canvas's immutable graph file (unless it
    /// is the first, legacy canvas which keeps `graph.json`).
    pub id: Uuid,
    pub name: String,
}

/// A reusable action pinned to a live source canvas.
///
/// `node_id == Some(id)` targets one Function node on that canvas;
/// `node_id == None` targets the entire workflow. `build == false` means Ask
/// (the default); `build == true` means Build access was explicitly configured.
/// There is deliberately no command, script, or code field.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedAction {
    pub id: Uuid,
    pub canvas_id: Uuid,
    pub node_id: Option<NodeId>,
    pub name: String,
    /// Ask when `false` (default), Build when explicitly configured as `true`.
    #[serde(default)]
    pub build: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CanvasRecord {
    id: Uuid,
    name: String,
    /// Exactly the first/legacy canvas may be `true` and use `graph.json`.
    #[serde(default)]
    legacy: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BookFile {
    version: u32,
    canvases: Vec<CanvasRecord>,
    active: Uuid,
    #[serde(default)]
    actions: Vec<SavedAction>,
}

// ---------------------------------------------------------------------------
// Cross-process graph revision and commit authority
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
enum RevisionState {
    Missing,
    Present([u8; 32]),
}

/// Exact content identity of one immutable canvas graph slot.
///
/// Revision tokens are not timestamps: they identify the exact bytes this
/// editor loaded or last successfully committed. A commit only succeeds while
/// the slot still has that exact revision and the canvas still owns the slot
/// in the live workspace metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphRevision {
    state: RevisionState,
}

impl GraphRevision {
    pub fn missing() -> Self {
        Self {
            state: RevisionState::Missing,
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        Self {
            state: RevisionState::Present(digest),
        }
    }

    pub fn is_missing(&self) -> bool {
        matches!(self.state, RevisionState::Missing)
    }

    fn read(path: &Path) -> Result<Self> {
        let Some((mut file, metadata)) = open_regular_if_exists(path, "canvas graph")? else {
            return Ok(Self::missing());
        };
        if metadata.len() > MAX_GRAPH_FILE_BYTES as u64 {
            bail!(
                "cannot read graph file {}: file is {} bytes, exceeding the {} byte graph file limit",
                path.display(),
                metadata.len(),
                MAX_GRAPH_FILE_BYTES
            );
        }
        // Hash in fixed-size chunks so revision checks never allocate the whole
        // file. The take() bound also rejects a file that grows past the graph
        // limit while it is being hashed.
        let mut hasher = Sha256::new();
        let mut limited = file.by_ref().take(MAX_GRAPH_FILE_BYTES as u64 + 1);
        let mut buffer = [0_u8; 64 * 1024];
        let mut total = 0_u64;
        loop {
            let read = limited
                .read(&mut buffer)
                .with_context(|| format!("read canvas graph {}", path.display()))?;
            if read == 0 {
                break;
            }
            total += read as u64;
            if total > MAX_GRAPH_FILE_BYTES as u64 {
                bail!(
                    "cannot read graph file {}: file grew beyond the {} byte graph file limit while reading",
                    path.display(),
                    MAX_GRAPH_FILE_BYTES
                );
            }
            hasher.update(&buffer[..read]);
        }
        let digest: [u8; 32] = hasher.finalize().into();
        Ok(Self {
            state: RevisionState::Present(digest),
        })
    }
}

/// Read the exact revision of a regular graph file, or `Missing` when absent.
pub fn read_graph_revision(path: &Path) -> Result<GraphRevision> {
    GraphRevision::read(path)
}

/// Why a cross-process graph commit was rejected without touching the target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphConflictKind {
    /// The target file's bytes no longer match the revision this editor loaded
    /// or last committed.
    StaleRevision,
    /// The canvas was deleted (or otherwise removed from the workspace).
    CanvasRemoved,
    /// The canvas no longer maps to the same graph slot (for example a
    /// legacy-slot ownership change).
    MembershipChanged,
    /// Workspace metadata was missing, changed shape, or became unreadable.
    MetadataChanged,
}

/// A visible conflict between local edits and another workspace instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphConflict {
    kind: GraphConflictKind,
    message: String,
}

impl GraphConflict {
    fn new(kind: GraphConflictKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn kind(&self) -> GraphConflictKind {
        self.kind
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for GraphConflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GraphConflict {}

/// Failure of a guarded canvas graph commit.
#[derive(Debug)]
pub enum GraphCommitError {
    /// Another instance changed or deleted the target; nothing was written and
    /// the caller's in-memory edits remain untouched.
    Conflict(GraphConflict),
    /// The write failed before replacing the target.
    Io(anyhow::Error),
    /// The target was replaced, but the written bytes could not be verified
    /// (for example after a post-rename directory-sync failure).
    Unverified(anyhow::Error),
}

impl GraphCommitError {
    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::Conflict(_))
    }

    pub fn is_committed(&self) -> bool {
        matches!(self, Self::Unverified(_))
    }
}

impl fmt::Display for GraphCommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict(conflict) => conflict.fmt(f),
            Self::Io(error) | Self::Unverified(error) => write!(f, "{error:#}"),
        }
    }
}

impl std::error::Error for GraphCommitError {}

/// Result of a guarded commit whose target was replaced and verified.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GraphCommit {
    Committed {
        revision: GraphRevision,
    },
    CommittedWithWarning {
        revision: GraphRevision,
        warning: String,
    },
}

impl GraphCommit {
    pub fn revision(&self) -> &GraphRevision {
        match self {
            Self::Committed { revision } | Self::CommittedWithWarning { revision, .. } => revision,
        }
    }

    pub fn durability_warning(&self) -> Option<&str> {
        match self {
            Self::Committed { .. } => None,
            Self::CommittedWithWarning { warning, .. } => Some(warning),
        }
    }
}

/// Result of a checked Save As write. Any warning means the target was already
/// replaced and verified byte-for-byte, but its directory could not be synced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphSaveReport {
    pub durability_warning: Option<String>,
}

/// Failure of a checked Save As write. `committed` distinguishes an
/// uncommitted failure (the target is untouched) from a post-rename failure
/// where the file was replaced but its exact contents could not be verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphSaveError {
    pub message: String,
    pub committed: bool,
}

impl GraphSaveError {
    pub fn uncommitted(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            committed: false,
        }
    }

    pub fn committed(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            committed: true,
        }
    }
}

impl fmt::Display for GraphSaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GraphSaveError {}

/// Atomically write graph bytes to an arbitrary path while preserving the
/// distinction between a pre-rename failure and a post-rename directory-sync
/// failure. Committed bytes are always read back and verified exactly.
pub fn write_graph_file_checked(
    path: &Path,
    bytes: &[u8],
) -> std::result::Result<GraphSaveReport, GraphSaveError> {
    if path.file_name().is_none() {
        return Err(GraphSaveError::uncommitted(format!(
            "cannot save graph to {}: path has no file name",
            path.display()
        )));
    }
    if bytes.len() > MAX_GRAPH_FILE_BYTES {
        return Err(GraphSaveError::uncommitted(format!(
            "cannot save graph to {}: graph JSON is {} bytes, exceeding the {} byte graph file limit",
            path.display(),
            bytes.len(),
            MAX_GRAPH_FILE_BYTES
        )));
    }
    let prepared = disk::prepare_atomic_write(path, bytes).map_err(|error| {
        GraphSaveError::uncommitted(format!("cannot save graph to {}: {error}", path.display()))
    })?;
    match prepared.commit() {
        Ok(()) => {
            verify_exact_file_bytes(path, bytes).map_err(|reason| {
                GraphSaveError::committed(format!(
                    "the graph file {} was replaced, but its saved contents could not be verified ({reason})",
                    path.display()
                ))
            })?;
            Ok(GraphSaveReport {
                durability_warning: None,
            })
        }
        Err(error) if error.committed() => {
            verify_exact_file_bytes(path, bytes).map_err(|reason| {
                GraphSaveError::committed(format!(
                    "the graph file {} was replaced, but its saved contents could not be verified ({reason}); the folder sync also failed: {error:#}",
                    path.display()
                ))
            })?;
            Ok(GraphSaveReport {
                durability_warning: Some(format!(
                    "the graph was saved to {}, but its folder could not be synchronized ({error:#}); the save may not survive a crash or power loss",
                    path.display()
                )),
            })
        }
        Err(error) => Err(GraphSaveError::uncommitted(format!(
            "cannot save graph to {}: {error}",
            path.display()
        ))),
    }
}

/// A workspace-scoped save authority for one immutable canvas graph file.
///
/// Clones share the expected revision, so a successful commit from a worker
/// updates the same authority used by a later synchronous flush. Every commit
/// takes the workspace advisory lock, verifies that the canvas is still listed
/// with the same legacy/path membership in `canvases.json`, verifies the target
/// still holds the expected exact bytes, and only then atomically replaces it.
#[derive(Clone, Debug)]
struct GraphCommitState {
    expected: GraphRevision,
    /// Monotonic write generation, independent of the content hash, so toggling
    /// back to an identical revision still advances authority.
    generation: u64,
}

/// Frozen launch state of a [`CanvasGraph`] authority. A Save As snapshot may
/// only replace the slot while both the exact revision and the write
/// generation are still current; checks happen under the same authority lock
/// as all commits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphCommitSnapshot {
    revision: GraphRevision,
    generation: u64,
}

#[derive(Clone, Debug)]
pub struct CanvasGraph {
    store_root: PathBuf,
    book_path: PathBuf,
    lock_path: PathBuf,
    legacy_path: PathBuf,
    canvases_dir: PathBuf,
    canvas_id: Uuid,
    legacy: bool,
    path: PathBuf,
    state: Arc<Mutex<GraphCommitState>>,
    revisions: Arc<Mutex<HashMap<Uuid, GraphRevision>>>,
}

/// Prepared write to a canvas graph. Dropping it without committing removes
/// its temporary sibling without touching the destination.
pub struct PreparedCanvasGraphCommit<'a> {
    handle: &'a CanvasGraph,
    prepared: Option<disk::PreparedWrite>,
    bytes: &'a [u8],
}

impl<'a> PreparedCanvasGraphCommit<'a> {
    pub fn commit(mut self) -> Result<GraphCommit, GraphCommitError> {
        let prepared = self
            .prepared
            .take()
            .expect("prepared canvas commit always owns its temp file");
        self.handle.commit_prepared(prepared, self.bytes, None)
    }

    /// Commit only if the authority still matches the frozen launch snapshot
    /// (revision and write generation). Serialized with normal commits through
    /// the same authority mutex and workspace lock.
    pub fn commit_from_snapshot(
        mut self,
        snapshot: &GraphCommitSnapshot,
    ) -> Result<GraphCommit, GraphCommitError> {
        let prepared = self
            .prepared
            .take()
            .expect("prepared canvas commit always owns its temp file");
        self.handle
            .commit_prepared(prepared, self.bytes, Some(snapshot))
    }
}

impl CanvasGraph {
    pub fn canvas_id(&self) -> Uuid {
        self.canvas_id
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Authoritative app-data root of the store that owns this canvas slot.
    pub fn store_root(&self) -> &Path {
        &self.store_root
    }

    pub fn expected_revision(&self) -> GraphRevision {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .expected
            .clone()
    }

    /// Capture the exact revision and write generation for a guarded Save As.
    pub fn commit_snapshot(&self) -> GraphCommitSnapshot {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        GraphCommitSnapshot {
            revision: state.expected.clone(),
            generation: state.generation,
        }
    }

    /// Whether two handles share the same live save-authority state.
    pub fn shares_authority(&self, other: &CanvasGraph) -> bool {
        Arc::ptr_eq(&self.state, &other.state)
    }

    /// Whether this authority still matches a frozen launch snapshot.
    pub fn snapshot_matches(&self, snapshot: &GraphCommitSnapshot) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.generation == snapshot.generation && state.expected == snapshot.revision
    }

    /// Prepare the temporary synced file off any locks. The destination is
    /// only touched by [`PreparedCanvasGraphCommit::commit`].
    pub fn prepare_commit<'a>(
        &'a self,
        bytes: &'a [u8],
    ) -> Result<PreparedCanvasGraphCommit<'a>, GraphCommitError> {
        if bytes.len() > MAX_GRAPH_FILE_BYTES {
            return Err(GraphCommitError::Io(anyhow!(
                "cannot save graph to {}: graph JSON is {} bytes, exceeding the {} byte graph file limit",
                self.path.display(),
                bytes.len(),
                MAX_GRAPH_FILE_BYTES
            )));
        }
        let prepared = disk::prepare_atomic_write(&self.path, bytes).map_err(|error| {
            GraphCommitError::Io(anyhow!(
                "cannot save graph to {}: {error}",
                self.path.display()
            ))
        })?;
        Ok(PreparedCanvasGraphCommit {
            handle: self,
            prepared: Some(prepared),
            bytes,
        })
    }

    pub fn commit(&self, bytes: &[u8]) -> Result<GraphCommit, GraphCommitError> {
        self.prepare_commit(bytes)?.commit()
    }

    pub fn commit_from_snapshot(
        &self,
        snapshot: &GraphCommitSnapshot,
        bytes: &[u8],
    ) -> Result<GraphCommit, GraphCommitError> {
        self.prepare_commit(bytes)?.commit_from_snapshot(snapshot)
    }

    fn commit_prepared(
        &self,
        prepared: disk::PreparedWrite,
        bytes: &[u8],
        required: Option<&GraphCommitSnapshot>,
    ) -> Result<GraphCommit, GraphCommitError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let _lock = lock_file_exclusive(&self.lock_path)
            .context("lock canvas book")
            .map_err(GraphCommitError::Io)?;
        if let Some(snapshot) = required
            && (state.generation != snapshot.generation || state.expected != snapshot.revision)
        {
            return Err(GraphCommitError::Conflict(GraphConflict::new(
                GraphConflictKind::StaleRevision,
                format!(
                    "this Save As copy is from an earlier revision of canvas {} at {}. Newer edits or another save changed it while the save dialog was open, so the file was not overwritten. Your newer edits were kept; save the copy to a different file instead.",
                    self.canvas_id,
                    self.path.display()
                ),
            )));
        }
        self.verify_membership()?;
        let current = GraphRevision::read(&self.path)
            .with_context(|| format!("inspect canvas graph {}", self.path.display()))
            .map_err(GraphCommitError::Io)?;
        if current != state.expected {
            return Err(GraphCommitError::Conflict(GraphConflict::new(
                GraphConflictKind::StaleRevision,
                format!(
                    "the graph for canvas {} at {} was changed by another aero window or process since this document was opened; local edits were kept and the file was not overwritten. Use Save As to keep a copy, or reopen the workspace to load the newer graph.",
                    self.canvas_id,
                    self.path.display()
                ),
            )));
        }

        let new_revision = GraphRevision::from_bytes(bytes);
        match prepared.commit() {
            Ok(()) => {
                verify_exact_file_bytes(&self.path, bytes).map_err(|reason| {
                    GraphCommitError::Unverified(anyhow!(
                        "the graph file {} was replaced, but its saved contents could not be verified ({reason})",
                        self.path.display()
                    ))
                })?;
                state.expected = new_revision.clone();
                state.generation = state.generation.wrapping_add(1);
                self.record_revision(new_revision.clone());
                Ok(GraphCommit::Committed {
                    revision: new_revision,
                })
            }
            Err(error) if error.committed() => {
                verify_exact_file_bytes(&self.path, bytes).map_err(|reason| {
                    GraphCommitError::Unverified(anyhow!(
                        "the graph file {} was replaced, but its saved contents could not be verified ({reason}); the folder sync also failed: {error:#}",
                        self.path.display()
                    ))
                })?;
                state.expected = new_revision.clone();
                state.generation = state.generation.wrapping_add(1);
                self.record_revision(new_revision.clone());
                Ok(GraphCommit::CommittedWithWarning {
                    revision: new_revision,
                    warning: format!(
                        "the graph at {} was replaced, but its folder could not be synchronized ({error:#}); the save may not survive a crash or power loss",
                        self.path.display()
                    ),
                })
            }
            Err(error) => Err(GraphCommitError::Io(anyhow!(
                "cannot save graph to {}: {error}",
                self.path.display()
            ))),
        }
    }

    fn record_revision(&self, revision: GraphRevision) {
        let mut revisions = self
            .revisions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        revisions.insert(self.canvas_id, revision);
    }

    fn verify_membership(&self) -> Result<(), GraphCommitError> {
        let Some(metadata) = read_regular_if_exists(&self.book_path, "canvas metadata")
            .map_err(GraphCommitError::Io)?
        else {
            return Err(GraphCommitError::Conflict(GraphConflict::new(
                GraphConflictKind::MetadataChanged,
                format!(
                    "workspace canvas metadata {} disappeared or changed while this document was open; local edits were kept and the graph was not written. Use Save As to keep a copy, or reopen the workspace.",
                    self.book_path.display()
                ),
            )));
        };
        let file: BookFile = serde_json::from_slice(&metadata).map_err(|error| {
            GraphCommitError::Conflict(GraphConflict::new(
                GraphConflictKind::MetadataChanged,
                format!(
                    "workspace canvas metadata {} changed or became invalid while this document was open ({error}); local edits were kept and the graph was not written. Use Save As to keep a copy, or reopen the workspace.",
                    self.book_path.display()
                ),
            ))
        })?;
        if file.version != BOOK_VERSION {
            return Err(GraphCommitError::Conflict(GraphConflict::new(
                GraphConflictKind::MetadataChanged,
                format!(
                    "workspace canvas metadata {} uses an unexpected version; local edits were kept and the graph was not written. Use Save As to keep a copy, or reopen the workspace.",
                    self.book_path.display()
                ),
            )));
        }
        let Some(record) = file
            .canvases
            .iter()
            .find(|canvas| canvas.id == self.canvas_id)
        else {
            return Err(GraphCommitError::Conflict(GraphConflict::new(
                GraphConflictKind::CanvasRemoved,
                format!(
                    "canvas {} was deleted from this workspace by another aero window or process; its graph file was not recreated. Local edits were kept; use Save As to save a copy.",
                    self.canvas_id
                ),
            )));
        };
        if record.legacy != self.legacy {
            return Err(GraphCommitError::Conflict(GraphConflict::new(
                GraphConflictKind::MembershipChanged,
                format!(
                    "canvas {} no longer owns the graph slot {} in this workspace (another aero window or process changed the canvas list); local edits were kept and the file was not overwritten. Use Save As to keep a copy, or reopen the workspace.",
                    self.canvas_id,
                    self.path.display()
                ),
            )));
        }
        let expected_path = if record.legacy {
            self.legacy_path.clone()
        } else {
            self.canvases_dir.join(format!("{}.json", self.canvas_id))
        };
        if expected_path != self.path {
            return Err(GraphCommitError::Conflict(GraphConflict::new(
                GraphConflictKind::MembershipChanged,
                format!(
                    "canvas {} no longer maps to the graph slot {} in this workspace (another aero window or process changed the canvas list); local edits were kept and the file was not overwritten. Use Save As to keep a copy, or reopen the workspace.",
                    self.canvas_id,
                    self.path.display()
                ),
            )));
        }
        Ok(())
    }
}

fn verify_exact_file_bytes(path: &Path, expected: &[u8]) -> Result<(), String> {
    if expected.len() > MAX_GRAPH_FILE_BYTES {
        return Err(format!(
            "the saved graph file would be {} bytes, exceeding the {} byte graph file limit",
            expected.len(),
            MAX_GRAPH_FILE_BYTES
        ));
    }
    let (mut file, metadata) = open_regular_if_exists(path, "saved graph file")
        .map_err(|error| {
            format!(
                "the saved file at {} could not be read ({error:#})",
                path.display()
            )
        })?
        .ok_or_else(|| {
            format!(
                "the saved file at {} could not be read (file is missing)",
                path.display()
            )
        })?;
    if metadata.len() > MAX_GRAPH_FILE_BYTES as u64 {
        return Err(format!(
            "the saved file at {} is {} bytes, exceeding the {} byte graph file limit",
            path.display(),
            metadata.len(),
            MAX_GRAPH_FILE_BYTES
        ));
    }
    if metadata.len() != expected.len() as u64 {
        return Err(format!(
            "the saved file at {} does not contain the exact expected bytes",
            path.display()
        ));
    }
    let mut limited = file.by_ref().take(MAX_GRAPH_FILE_BYTES as u64 + 1);
    let mut buffer = [0_u8; 64 * 1024];
    let mut offset = 0_usize;
    let mut total = 0_u64;
    loop {
        let read = limited.read(&mut buffer).map_err(|error| {
            format!(
                "the saved file at {} could not be read ({error})",
                path.display()
            )
        })?;
        if read == 0 {
            break;
        }
        total += read as u64;
        if total > MAX_GRAPH_FILE_BYTES as u64 {
            return Err(format!(
                "the saved file at {} grew beyond the {} byte graph file limit",
                path.display(),
                MAX_GRAPH_FILE_BYTES
            ));
        }
        if offset + read > expected.len() || buffer[..read] != expected[offset..offset + read] {
            return Err(format!(
                "the saved file at {} does not contain the exact expected bytes",
                path.display()
            ));
        }
        offset += read;
    }
    if offset != expected.len() {
        return Err(format!(
            "the saved file at {} does not contain the exact expected bytes",
            path.display()
        ));
    }
    Ok(())
}

/// Result of loading one canvas graph together with its save authority.
#[derive(Debug)]
pub struct LoadedCanvasGraph {
    /// `None` when the legacy first-canvas slot is still absent (untouched
    /// starter state). Non-legacy slots are repaired on open, so a missing one
    /// is reported by the caller as an error.
    pub graph: Option<Graph>,
    pub handle: CanvasGraph,
    pub revision: GraphRevision,
}

/// Report returned by a committed canvas deletion. `durability_warning` means
/// the metadata change and/or graph unlink succeeded but a directory sync
/// failed; the in-memory book and on-disk metadata already reflect the delete.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanvasDeleteReport {
    pub durability_warning: Option<String>,
}

impl CanvasDeleteReport {
    pub fn warning(&self) -> Option<&str> {
        self.durability_warning.as_deref()
    }
}

/// Result of a committed canvas metadata mutation (select, rename, unpin).
/// A durability warning means the metadata file was already replaced but its
/// directory sync failed; the in-memory book and on-disk metadata both reflect
/// the committed change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanvasMutationReport {
    pub durability_warning: Option<String>,
}

impl CanvasMutationReport {
    pub fn warning(&self) -> Option<&str> {
        self.durability_warning.as_deref()
    }
}

/// Result of a committed canvas create or duplicate. On a durability warning
/// the graph file and metadata are both already committed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanvasCreateReport {
    pub canvas: Canvas,
    pub durability_warning: Option<String>,
}

impl CanvasCreateReport {
    pub fn warning(&self) -> Option<&str> {
        self.durability_warning.as_deref()
    }
}

/// Result of a committed canvas duplicate. On a durability warning the copied
/// graph file and metadata are both already committed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanvasDuplicateReport {
    pub canvas: Canvas,
    pub durability_warning: Option<String>,
}

impl CanvasDuplicateReport {
    pub fn warning(&self) -> Option<&str> {
        self.durability_warning.as_deref()
    }
}

/// Result of a committed pinned-action mutation. On a durability warning the
/// action metadata is already on disk and reflected in the book.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedActionReport {
    pub action: SavedAction,
    pub durability_warning: Option<String>,
}

impl SavedActionReport {
    pub fn warning(&self) -> Option<&str> {
        self.durability_warning.as_deref()
    }
}

/// Ordered canvases, active selection and pinned actions for one workspace.
#[derive(Clone, Debug)]
pub struct CanvasBook {
    store_root: PathBuf,
    legacy_path: PathBuf,
    book_path: PathBuf,
    canvases_dir: PathBuf,
    canvases: Vec<Canvas>,
    /// The single canvas that owns the legacy `graph.json` path, if still present.
    legacy_id: Option<Uuid>,
    active_id: Uuid,
    actions: Vec<SavedAction>,
    /// Exact metadata bytes this handle last read or successfully wrote.
    snapshot: Vec<u8>,
    /// Last graph revision this book observed (or that a granted
    /// [`CanvasGraph`] committed). Shared with handles so autosaves update the
    /// book's own delete conflict check.
    revisions: Arc<Mutex<HashMap<Uuid, GraphRevision>>>,
}

impl CanvasBook {
    /// Open (or initialize/upgrade) the canvas book for `workspace`.
    ///
    /// * Existing legacy `graph.json` without metadata becomes the first canvas
    ///   at the same legacy path; its bytes are validated and left untouched.
    /// * A workspace with neither metadata nor `graph.json` starts with one
    ///   canvas named `Canvas 1` on the legacy path. The graph file is left
    ///   absent so the existing app can keep showing starter/local-draft state
    ///   until its autosave writes the first edit.
    /// * Metadata is strictly validated. Malformed metadata or an invalid
    ///   legacy graph returns an error without changing any existing file.
    /// * Listed non-legacy canvas files missing at startup are recreated as
    ///   blank graphs at their immutable paths; a missing legacy file is left
    ///   missing (fresh/unsaved workspace state).
    pub fn open(store: &Store, workspace: &Path) -> Result<Self> {
        // Reuse Store's canonical workspace-scoped directory resolution.
        let legacy_path = store
            .graph_path(workspace)
            .context("resolve workspace canvas storage")?;
        let store_root = store.root().to_path_buf();
        let workspace_dir = legacy_path
            .parent()
            .ok_or_else(|| {
                anyhow!(
                    "workspace graph path has no directory: {}",
                    legacy_path.display()
                )
            })?
            .to_path_buf();
        require_real_dir(&workspace_dir, "canvas workspace directory")?;
        let book_path = workspace_dir.join(BOOK_FILE);
        let canvases_dir = workspace_dir.join(CANVASES_DIR);
        let lock_path = workspace_dir.join(BOOK_LOCK_FILE);

        let metadata_missing = match fs::symlink_metadata(&book_path) {
            Ok(meta) if meta.file_type().is_file() => false,
            Ok(meta) => bail!(
                "canvas metadata {} is {}; refusing to use non-regular metadata",
                book_path.display(),
                describe_file_type(&meta)
            ),
            Err(error) if error.kind() == ErrorKind::NotFound => true,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect canvas metadata {}", book_path.display()));
            }
        };
        let _lock = lock_file_exclusive(&lock_path).with_context(|| {
            if metadata_missing {
                "create canvas metadata".to_string()
            } else {
                format!("lock canvas metadata {}", book_path.display())
            }
        })?;

        let Some(bytes) = read_regular_if_exists(&book_path, "canvas metadata")? else {
            return Self::initialize(store_root, legacy_path, book_path, canvases_dir);
        };
        let file: BookFile = serde_json::from_slice(&bytes).map_err(|error| {
            anyhow!(
                "malformed canvas metadata in {}: {error}",
                book_path.display()
            )
        })?;
        let context_path = book_path.clone();
        let mut book = Self::from_file(store_root, legacy_path, book_path, canvases_dir, file)
            .with_context(|| format!("invalid canvas metadata in {}", context_path.display()))?;
        book.validate_storage_and_slots()?;
        book.repair_missing_canvas_files()?;
        book.snapshot = bytes;
        // The metadata/repair phase is done; hash graph files without holding
        // the cross-process workspace lock while potentially large images are
        // read.
        drop(_lock);
        {
            let mut revisions = book
                .revisions
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            for canvas in &book.canvases {
                let path = book.path_for_id(canvas.id);
                if let Ok(revision) = GraphRevision::read(&path) {
                    revisions.insert(canvas.id, revision);
                }
            }
        }
        Ok(book)
    }

    /// Initialize a fresh workspace or upgrade a legacy workspace graph.
    fn initialize(
        store_root: PathBuf,
        legacy_path: PathBuf,
        book_path: PathBuf,
        canvases_dir: PathBuf,
    ) -> Result<Self> {
        require_real_dir_if_exists(&canvases_dir, "canvas storage directory")?;
        match fs::symlink_metadata(&legacy_path) {
            Ok(meta) if meta.file_type().is_file() => {
                // Validate before adopting; never rewrite legacy bytes.
                Graph::load_from_path(&legacy_path).with_context(|| {
                    format!(
                        "existing workspace graph {} couldn't be loaded; canvas metadata was not created",
                        legacy_path.display()
                    )
                })?;
            }
            Ok(meta) => {
                bail!(
                    "existing workspace graph path {} is not a regular file (found {}); canvas metadata was not created",
                    legacy_path.display(),
                    describe_file_type(&meta)
                );
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                // Fresh workspace: keep the file absent so existing starter /
                // local-draft carry behaviour is preserved until first save.
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect workspace graph {}", legacy_path.display()));
            }
        }

        let id = Uuid::new_v4();
        let mut book = Self {
            store_root,
            legacy_path,
            book_path,
            canvases_dir,
            canvases: vec![Canvas {
                id,
                name: "Canvas 1".to_string(),
            }],
            legacy_id: Some(id),
            active_id: id,
            actions: Vec::new(),
            snapshot: Vec::new(),
            revisions: Arc::new(Mutex::new(HashMap::from([(id, GraphRevision::missing())]))),
        };
        let bytes = encode_book(&book.to_file())?;
        write_book_bytes(&book.book_path, &bytes)
            .map_err(|error| anyhow::Error::new(error).context("create canvas metadata"))?;
        book.snapshot = bytes;
        Ok(book)
    }

    fn from_file(
        store_root: PathBuf,
        legacy_path: PathBuf,
        book_path: PathBuf,
        canvases_dir: PathBuf,
        file: BookFile,
    ) -> Result<Self> {
        if file.version != BOOK_VERSION {
            bail!(
                "unsupported canvas metadata version {} (expected {BOOK_VERSION})",
                file.version
            );
        }
        if file.canvases.is_empty() {
            bail!("canvas list cannot be empty");
        }
        if file.canvases.len() > MAX_BOOK_CANVASES {
            bail!(
                "canvas list has {} entries, exceeding the {MAX_BOOK_CANVASES} canvas limit",
                file.canvases.len()
            );
        }
        if file.actions.len() > MAX_BOOK_ACTIONS {
            bail!(
                "action list has {} entries, exceeding the {MAX_BOOK_ACTIONS} action limit",
                file.actions.len()
            );
        }

        let mut canvases: Vec<Canvas> = Vec::with_capacity(file.canvases.len());
        let mut legacy_id = None;
        for (index, record) in file.canvases.iter().enumerate() {
            if record.id.is_nil() {
                bail!("canvas id must not be nil");
            }
            if canvases.iter().any(|canvas| canvas.id == record.id) {
                bail!("duplicate canvas id {}", record.id);
            }
            validate_stored_name("canvas", &record.name, MAX_CANVAS_NAME_CHARS)?;
            if canvases
                .iter()
                .any(|canvas| same_name(&canvas.name, &record.name))
            {
                bail!("duplicate canvas name {:?}", record.name);
            }
            if record.legacy {
                if index != 0 {
                    bail!("the legacy graph slot must be the first canvas");
                }
                if legacy_id.is_some() {
                    bail!("more than one canvas claims the legacy graph slot");
                }
                legacy_id = Some(record.id);
            }
            canvases.push(Canvas {
                id: record.id,
                name: record.name.clone(),
            });
        }
        if !canvases.iter().any(|canvas| canvas.id == file.active) {
            bail!("active canvas {} is not in the canvas list", file.active);
        }

        let mut actions: Vec<SavedAction> = Vec::with_capacity(file.actions.len());
        for action in file.actions {
            if action.id.is_nil() {
                bail!("action id must not be nil");
            }
            if actions.iter().any(|existing| existing.id == action.id) {
                bail!("duplicate action id {}", action.id);
            }
            if !canvases.iter().any(|canvas| canvas.id == action.canvas_id) {
                bail!(
                    "action {} references canvas {} which is not in the canvas list",
                    action.id,
                    action.canvas_id
                );
            }
            validate_stored_name("action", &action.name, MAX_ACTION_NAME_CHARS)?;
            if actions
                .iter()
                .any(|existing| same_name(&existing.name, &action.name))
            {
                bail!("duplicate action name {:?}", action.name);
            }
            if let Some(node_id) = action.node_id
                && node_id.is_nil()
            {
                bail!("action {} has a nil node id", action.id);
            }
            actions.push(action);
        }

        Ok(Self {
            store_root,
            legacy_path,
            book_path,
            canvases_dir,
            canvases,
            legacy_id,
            active_id: file.active,
            actions,
            snapshot: Vec::new(),
            revisions: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Reject symlinked/non-regular metadata, canvas directory, and slots.
    fn validate_storage_and_slots(&self) -> Result<()> {
        if let Some(parent) = self.book_path.parent() {
            require_real_dir(parent, "canvas workspace directory")?;
        }
        require_regular_if_exists(&self.book_path, "canvas metadata")?;
        require_real_dir_if_exists(&self.canvases_dir, "canvas storage directory")?;
        self.validate_canvas_slots()
    }

    fn validate_canvas_slots(&self) -> Result<()> {
        for canvas in &self.canvases {
            let path = self.path_for_id(canvas.id);
            require_regular_if_exists(&path, "canvas graph")?;
        }
        Ok(())
    }

    fn lock_path(&self) -> PathBuf {
        self.book_path
            .parent()
            .map(|dir| dir.join(BOOK_LOCK_FILE))
            .unwrap_or_else(|| PathBuf::from(BOOK_LOCK_FILE))
    }

    fn stale_error(&self) -> anyhow::Error {
        anyhow!(
            "canvas metadata {} changed on disk since this canvas book was opened; reload or reopen the workspace before retrying",
            self.book_path.display()
        )
    }

    /// Hold the advisory canvas lock and verify the on-disk state still
    /// matches this handle before any mutation or run reads its pins.
    fn lock_for_update(&self) -> Result<FileLockGuard> {
        if let Some(parent) = self.book_path.parent() {
            require_real_dir(parent, "canvas workspace directory")?;
        }
        let guard = lock_file_exclusive(&self.lock_path()).context("lock canvas book")?;
        let current = read_regular_if_exists(&self.book_path, "canvas metadata")?;
        match current {
            Some(bytes) if bytes == self.snapshot => {}
            _ => return Err(self.stale_error()),
        }
        require_real_dir_if_exists(&self.canvases_dir, "canvas storage directory")?;
        self.validate_canvas_slots()?;
        Ok(guard)
    }

    /// Repair non-legacy canvases whose immutable graph file vanished.
    ///
    /// Every slot is validated before any repair begins, all blank graphs are
    /// prepared before committing, and newly created files are removed if a
    /// later repair fails so a partial repair never lingers.
    fn repair_missing_canvas_files(&mut self) -> Result<()> {
        let ids: Vec<Uuid> = self
            .canvases
            .iter()
            .filter(|canvas| self.legacy_id != Some(canvas.id))
            .map(|canvas| canvas.id)
            .collect();
        let mut missing = Vec::new();
        for id in ids {
            let path = self.path_for_id(id);
            if !require_regular_if_exists(&path, "canvas graph")? {
                missing.push(path);
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        ensure_canvases_dir(&self.canvases_dir)?;
        let json = Graph::new()
            .to_json()
            .context("serialize blank canvas graph")?;
        let mut created: Vec<PathBuf> = Vec::new();
        for path in missing {
            let display = path.display().to_string();
            if let Err(error) = ensure_new_file_absent(&path) {
                rollback_created_graphs(&created);
                return Err(error);
            }
            match disk::atomic_write(&path, json.as_bytes()) {
                Ok(()) => created.push(path),
                Err(error) => {
                    if error.committed() {
                        created.push(path);
                    }
                    rollback_created_graphs(&created);
                    return Err(anyhow::Error::new(error)
                        .context(format!("recreate missing blank canvas graph {display}")));
                }
            }
        }
        Ok(())
    }

    // -- Accessors ----------------------------------------------------------

    /// Immutable graph file path for the currently active canvas.
    ///
    /// Point the existing autosave gate at this path rather than always using
    /// `store.graph_path(workspace)`: the latter is only correct while the
    /// legacy first canvas is active.
    pub fn active_path(&self) -> PathBuf {
        self.path_for_id(self.active_id)
    }

    /// Load a listed canvas graph and return its cross-process save authority.
    ///
    /// The returned [`CanvasGraph`] remembers the exact bytes revision that
    /// was read. Later commits through it verify both that revision and live
    /// workspace membership, so a stale instance cannot overwrite another
    /// instance's newer graph or resurrect a deleted canvas file.
    pub fn open_canvas_graph(&self, canvas_id: Uuid) -> Result<LoadedCanvasGraph> {
        let _lock = self.lock_for_update()?;
        if !self.canvases.iter().any(|canvas| canvas.id == canvas_id) {
            bail!("canvas {canvas_id} does not exist");
        }
        let path = self.path_for_id(canvas_id);
        let (bytes, revision) = read_graph_bytes_and_revision(&path)?;
        let graph = match bytes {
            Some(bytes) => Some(parse_graph_bytes(&path, &bytes)?),
            None => None,
        };
        let handle = self.make_graph_handle(canvas_id, path, revision.clone());
        Ok(LoadedCanvasGraph {
            graph,
            handle,
            revision,
        })
    }

    /// Create a save authority for a listed canvas based on its current file
    /// state. Used after creating a new canvas whose blank graph was just
    /// written under the book lock.
    pub fn graph_handle(&self, canvas_id: Uuid) -> Result<CanvasGraph> {
        let _lock = self.lock_for_update()?;
        if !self.canvases.iter().any(|canvas| canvas.id == canvas_id) {
            bail!("canvas {canvas_id} does not exist");
        }
        let path = self.path_for_id(canvas_id);
        let revision = read_graph_revision(&path)?;
        Ok(self.make_graph_handle(canvas_id, path, revision))
    }

    fn make_graph_handle(
        &self,
        canvas_id: Uuid,
        path: PathBuf,
        revision: GraphRevision,
    ) -> CanvasGraph {
        self.record_revision(canvas_id, revision.clone());
        CanvasGraph {
            store_root: self.store_root.clone(),
            book_path: self.book_path.clone(),
            lock_path: self.lock_path(),
            legacy_path: self.legacy_path.clone(),
            canvases_dir: self.canvases_dir.clone(),
            canvas_id,
            legacy: self.legacy_id == Some(canvas_id),
            path,
            state: Arc::new(Mutex::new(GraphCommitState {
                expected: revision,
                generation: 0,
            })),
            revisions: Arc::clone(&self.revisions),
        }
    }

    fn record_revision(&self, canvas_id: Uuid, revision: GraphRevision) {
        let mut revisions = self
            .revisions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        revisions.insert(canvas_id, revision);
    }

    fn recorded_revision(&self, canvas_id: Uuid) -> Option<GraphRevision> {
        self.revisions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&canvas_id)
            .cloned()
    }

    fn forget_revision(&self, canvas_id: Uuid) {
        let mut revisions = self
            .revisions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        revisions.remove(&canvas_id);
    }

    /// The currently active canvas.
    pub fn active(&self) -> &Canvas {
        self.canvases
            .iter()
            .find(|canvas| canvas.id == self.active_id)
            .unwrap_or(&self.canvases[0])
    }

    /// Stable id of the currently active canvas.
    pub fn active_id(&self) -> Uuid {
        self.active().id
    }

    /// Ordered canvases as shown in the vertical tab strip.
    pub fn canvases(&self) -> &[Canvas] {
        &self.canvases
    }

    /// All pinned reusable actions, in pinned order.
    pub fn actions(&self) -> &[SavedAction] {
        &self.actions
    }

    /// Look up one pinned action by id.
    pub fn action(&self, action_id: Uuid) -> Option<&SavedAction> {
        self.actions.iter().find(|action| action.id == action_id)
    }

    /// Immutable graph file path for a listed canvas.
    pub fn canvas_path(&self, canvas_id: Uuid) -> Result<PathBuf> {
        if self.canvases.iter().any(|canvas| canvas.id == canvas_id) {
            Ok(self.path_for_id(canvas_id))
        } else {
            bail!("canvas {canvas_id} does not exist")
        }
    }

    /// Next default canvas name, e.g. `Canvas 2`, not colliding with existing names.
    pub fn suggest_canvas_name(&self) -> String {
        self.free_name(|number| format!("Canvas {number}"), "Canvas")
    }

    // -- Canvas lifecycle ---------------------------------------------------

    /// Create and append a new blank canvas (`Graph::new()`).
    ///
    /// The new canvas is materialized at its own immutable path and is **not**
    /// selected automatically; flush the current graph, then call
    /// [`Self::select_canvas`] when ready to switch.
    ///
    /// A post-rename directory-sync failure is reported as an error here for
    /// compatibility, but the in-memory state and on-disk metadata already
    /// reflect the committed canvas. Callers that need to distinguish that
    /// warning from a rollback failure should use
    /// [`Self::create_canvas_with_report`].
    pub fn create_canvas(&mut self, name: &str) -> Result<Canvas> {
        let report = self.create_canvas_with_report(name)?;
        if let Some(warning) = report.durability_warning {
            return Err(anyhow!("{warning}"));
        }
        Ok(report.canvas)
    }

    /// Create a new blank canvas and return any post-commit directory-sync
    /// warning separately. On warning the graph file and metadata are already
    /// committed and the book already lists the new canvas.
    pub fn create_canvas_with_report(&mut self, name: &str) -> Result<CanvasCreateReport> {
        let name = clean_name("canvas", name, MAX_CANVAS_NAME_CHARS)?;
        let _lock = self.lock_for_update()?;
        if self.name_taken(&name, None) {
            bail!("a canvas named {name:?} already exists");
        }
        if self.canvases.len() >= MAX_BOOK_CANVASES {
            bail!(
                "cannot create canvas: the workspace already has the maximum of {MAX_BOOK_CANVASES} canvases"
            );
        }
        ensure_canvases_dir(&self.canvases_dir)?;
        let id = self.fresh_canvas_id()?;
        let canvas = Canvas {
            id,
            name: name.clone(),
        };
        let path = self.path_for_id(id);
        let json = Graph::new()
            .to_json()
            .context("serialize blank canvas graph")?;

        let mut next_canvases = self.canvases.clone();
        next_canvases.push(canvas.clone());
        let next_file = self.to_file_with(&next_canvases, self.active_id, &self.actions);
        let next_bytes = encode_book(&next_file)?;
        ensure_new_file_absent(&path)?;
        let mut warnings = Vec::new();
        match disk::atomic_write(&path, json.as_bytes()) {
            Ok(()) => {}
            Err(error) if error.committed() => push_warning(
                &mut warnings,
                format!(
                    "new canvas graph {} was created, but its directory sync failed: {error:#}",
                    path.display()
                ),
            ),
            Err(error) => {
                return Err(anyhow::Error::new(error)
                    .context(format!("create canvas graph {}", path.display())));
            }
        }
        let revision = GraphRevision::from_bytes(json.as_bytes());
        match write_book_bytes(&self.book_path, &next_bytes) {
            Ok(()) => {
                self.record_revision(id, revision);
                self.canvases = next_canvases;
                self.snapshot = next_bytes;
                Ok(CanvasCreateReport {
                    canvas,
                    durability_warning: joined_warning(warnings),
                })
            }
            Err(error) => {
                if error.committed() {
                    // Metadata is already on disk; keep the graph file and memory
                    // in agreement with it instead of rolling back one side.
                    self.record_revision(id, revision);
                    self.canvases = next_canvases;
                    self.snapshot = next_bytes;
                    push_warning(
                        &mut warnings,
                        format!(
                            "canvas metadata was updated, but its directory sync failed: {error:#}"
                        ),
                    );
                    Ok(CanvasCreateReport {
                        canvas,
                        durability_warning: joined_warning(warnings),
                    })
                } else {
                    let _ = fs::remove_file(&path);
                    let _ = disk::sync_dir(&self.canvases_dir);
                    Err(anyhow::Error::new(error.context("create canvas")))
                }
            }
        }
    }

    /// Rename a canvas. Names are trimmed, validated, unique (case-insensitive)
    /// and never used in paths, so renaming never moves any file.
    ///
    /// A post-rename directory-sync failure is reported as an error here for
    /// compatibility; use [`Self::rename_canvas_with_report`] to distinguish it.
    pub fn rename_canvas(&mut self, canvas_id: Uuid, name: &str) -> Result<()> {
        let report = self.rename_canvas_with_report(canvas_id, name)?;
        if let Some(warning) = report.durability_warning {
            return Err(anyhow!("{warning}"));
        }
        Ok(())
    }

    /// Rename a canvas and return any post-commit directory-sync warning
    /// separately. On warning the new name is already persisted and in memory.
    pub fn rename_canvas_with_report(
        &mut self,
        canvas_id: Uuid,
        name: &str,
    ) -> Result<CanvasMutationReport> {
        let name = clean_name("canvas", name, MAX_CANVAS_NAME_CHARS)?;
        let _lock = self.lock_for_update()?;
        let index = self
            .canvases
            .iter()
            .position(|canvas| canvas.id == canvas_id)
            .ok_or_else(|| anyhow!("canvas {canvas_id} does not exist"))?;
        if self.name_taken(&name, Some(canvas_id)) {
            bail!("a canvas named {name:?} already exists");
        }
        if self.canvases[index].name == name {
            return Ok(CanvasMutationReport {
                durability_warning: None,
            });
        }
        let mut next_canvases = self.canvases.clone();
        next_canvases[index].name = name;
        let next_file = self.to_file_with(&next_canvases, self.active_id, &self.actions);
        let next_bytes = encode_book(&next_file)?;
        match write_book_bytes(&self.book_path, &next_bytes) {
            Ok(()) => {
                self.canvases = next_canvases;
                self.snapshot = next_bytes;
                Ok(CanvasMutationReport {
                    durability_warning: None,
                })
            }
            Err(error) => {
                if error.committed() {
                    self.canvases = next_canvases;
                    self.snapshot = next_bytes;
                    Ok(CanvasMutationReport {
                        durability_warning: Some(format!(
                            "canvas metadata was updated, but its directory sync failed: {error:#}"
                        )),
                    })
                } else {
                    Err(anyhow::Error::new(error.context("rename canvas")))
                }
            }
        }
    }

    /// Duplicate a canvas's complete graph (nodes, edges, embedded images and
    /// vector ink) into a new canvas with a fresh UUID and unique `… copy` name.
    ///
    /// The source is loaded from its live graph file, so flush pending editor
    /// edits to the source canvas before duplicating. Pinned actions are not
    /// copied. The duplicate is appended and not selected automatically.
    ///
    /// A post-rename directory-sync failure is reported as an error here for
    /// compatibility; use [`Self::duplicate_canvas_with_report`] to distinguish
    /// it from a failure before commit.
    pub fn duplicate_canvas(&mut self, canvas_id: Uuid) -> Result<Canvas> {
        let report = self.duplicate_canvas_with_report(canvas_id)?;
        if let Some(warning) = report.durability_warning {
            return Err(anyhow!("{warning}"));
        }
        Ok(report.canvas)
    }

    /// Duplicate a canvas and return any post-commit directory-sync warning
    /// separately. On warning the copied graph file and metadata are already
    /// committed and the duplicate is listed in memory.
    pub fn duplicate_canvas_with_report(
        &mut self,
        canvas_id: Uuid,
    ) -> Result<CanvasDuplicateReport> {
        let _lock = self.lock_for_update()?;
        let source = self
            .canvases
            .iter()
            .find(|canvas| canvas.id == canvas_id)
            .cloned()
            .ok_or_else(|| anyhow!("canvas {canvas_id} does not exist"))?;
        if self.canvases.len() >= MAX_BOOK_CANVASES {
            bail!(
                "cannot duplicate canvas: the workspace already has the maximum of {MAX_BOOK_CANVASES} canvases"
            );
        }
        let source_path = self.path_for_id(canvas_id);
        let (bytes, source_revision) =
            read_graph_bytes_and_revision(&source_path).with_context(|| {
                format!(
                    "duplicate canvas {:?}: source graph {} couldn't be loaded",
                    source.name,
                    source_path.display()
                )
            })?;
        let Some(bytes) = bytes else {
            bail!(
                "duplicate canvas {:?}: source graph {} is missing",
                source.name,
                source_path.display()
            );
        };
        let graph = parse_graph_bytes(&source_path, &bytes).with_context(|| {
            format!(
                "duplicate canvas {:?}: source graph {} couldn't be loaded",
                source.name,
                source_path.display()
            )
        })?;
        self.record_revision(source.id, source_revision);
        ensure_canvases_dir(&self.canvases_dir)?;
        let name = self.copy_name(&source.name);
        let id = self.fresh_canvas_id()?;
        let canvas = Canvas { id, name };
        let path = self.path_for_id(id);
        let json = graph
            .to_json()
            .context("serialize duplicated canvas graph")?;

        let mut next_canvases = self.canvases.clone();
        next_canvases.push(canvas.clone());
        let next_file = self.to_file_with(&next_canvases, self.active_id, &self.actions);
        let next_bytes = encode_book(&next_file)?;
        ensure_new_file_absent(&path)?;
        let mut warnings = Vec::new();
        match disk::atomic_write(&path, json.as_bytes()) {
            Ok(()) => {}
            Err(error) if error.committed() => push_warning(
                &mut warnings,
                format!(
                    "duplicated canvas graph {} was created, but its directory sync failed: {error:#}",
                    path.display()
                ),
            ),
            Err(error) => {
                return Err(anyhow::Error::new(error)
                    .context(format!("write duplicated canvas graph {}", path.display())));
            }
        }
        let revision = GraphRevision::from_bytes(json.as_bytes());
        match write_book_bytes(&self.book_path, &next_bytes) {
            Ok(()) => {
                self.record_revision(id, revision);
                self.canvases = next_canvases;
                self.snapshot = next_bytes;
                Ok(CanvasDuplicateReport {
                    canvas,
                    durability_warning: joined_warning(warnings),
                })
            }
            Err(error) => {
                if error.committed() {
                    // Metadata is already on disk; keep the duplicated graph file
                    // and memory in agreement with it.
                    self.record_revision(id, revision);
                    self.canvases = next_canvases;
                    self.snapshot = next_bytes;
                    push_warning(
                        &mut warnings,
                        format!(
                            "canvas metadata was updated, but its directory sync failed: {error:#}"
                        ),
                    );
                    Ok(CanvasDuplicateReport {
                        canvas,
                        durability_warning: joined_warning(warnings),
                    })
                } else {
                    let _ = fs::remove_file(&path);
                    let _ = disk::sync_dir(&self.canvases_dir);
                    Err(anyhow::Error::new(error.context("duplicate canvas")))
                }
            }
        }
    }

    /// Delete a canvas, its immutable graph file, and every pin sourced from it.
    ///
    /// The last remaining canvas cannot be deleted (an error leaves everything
    /// untouched). If the active canvas is deleted, the next tab becomes active
    /// (or the previous one when deleting the last tab). The first/legacy canvas
    /// is deletable once another canvas exists; its retired `graph.json` slot
    /// is never reassigned, so every surviving canvas keeps its path.
    ///
    /// A post-rename directory-sync failure is reported as an error here for
    /// compatibility, but the in-memory state and on-disk metadata already
    /// reflect the committed deletion. Callers that need to distinguish that
    /// warning from a rollback failure should use
    /// [`Self::delete_canvas_with_report`].
    pub fn delete_canvas(&mut self, canvas_id: Uuid) -> Result<()> {
        let report = self.delete_canvas_with_report(canvas_id)?;
        if let Some(warning) = report.durability_warning {
            return Err(anyhow!("{warning}"));
        }
        Ok(())
    }

    /// Delete a canvas and return a committed deletion separately from any
    /// post-rename directory-sync warning. On warning the book already reflects
    /// the deletion (the graph file is unlinked and metadata is updated).
    pub fn delete_canvas_with_report(&mut self, canvas_id: Uuid) -> Result<CanvasDeleteReport> {
        let _lock = self.lock_for_update()?;
        let index = self
            .canvases
            .iter()
            .position(|canvas| canvas.id == canvas_id)
            .ok_or_else(|| anyhow!("canvas {canvas_id} does not exist"))?;
        if self.canvases.len() == 1 {
            bail!(
                "cannot delete the last canvas {:?}; create another canvas first",
                self.canvases[index].name
            );
        }

        let target_path = self.path_for_id(canvas_id);
        require_regular_if_exists(&target_path, "canvas graph")?;
        if let Some(recorded) = self.recorded_revision(canvas_id) {
            let current = GraphRevision::read(&target_path)
                .with_context(|| format!("inspect canvas graph {}", target_path.display()))?;
            if current != recorded {
                bail!(
                    "canvas graph {} changed on disk since this canvas book last loaded it; another aero window or process may have edited it. Reopen the workspace before deleting this canvas.",
                    target_path.display()
                );
            }
        }
        let old_bytes = self.snapshot.clone();
        let next_canvases: Vec<Canvas> = self
            .canvases
            .iter()
            .filter(|canvas| canvas.id != canvas_id)
            .cloned()
            .collect();
        let next_actions: Vec<SavedAction> = self
            .actions
            .iter()
            .filter(|action| action.canvas_id != canvas_id)
            .cloned()
            .collect();
        let next_active = if self.active_id == canvas_id {
            let neighbor = index.min(next_canvases.len() - 1);
            next_canvases[neighbor].id
        } else {
            self.active_id
        };
        let next_legacy = if self.legacy_id == Some(canvas_id) {
            None
        } else {
            self.legacy_id
        };
        let next_file = self.to_file_with(&next_canvases, next_active, &next_actions);
        let next_bytes = encode_book(&next_file)?;

        let mut warnings: Vec<String> = Vec::new();
        // Commit metadata first: a failed commit leaves every graph file intact.
        // If the metadata file was actually replaced but its directory sync
        // failed, continue deleting the graph file and keep memory on the new
        // state, then surface the durability warning.
        match write_book_bytes(&self.book_path, &next_bytes) {
            Ok(()) => {
                self.snapshot = next_bytes.clone();
            }
            Err(error) if error.committed() => {
                self.snapshot = next_bytes.clone();
                warnings.push(format!(
                    "canvas metadata was updated but its directory sync failed: {error:#}"
                ));
            }
            Err(error) => {
                return Err(anyhow::Error::new(error.context("delete canvas")));
            }
        }
        match fs::remove_file(&target_path) {
            Ok(()) => {
                self.forget_revision(canvas_id);
                self.canvases = next_canvases;
                self.actions = next_actions;
                self.active_id = next_active;
                self.legacy_id = next_legacy;
                if let Some(parent) = target_path.parent()
                    && let Err(error) = disk::sync_dir(parent)
                {
                    // The unlink already succeeded; keep the committed deletion
                    // in memory/metadata and report the post-commit warning.
                    warnings.push(format!(
                        "canvas graph {} was deleted, but syncing directory {} failed: {error}",
                        target_path.display(),
                        parent.display()
                    ));
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                self.forget_revision(canvas_id);
                self.canvases = next_canvases;
                self.actions = next_actions;
                self.active_id = next_active;
                self.legacy_id = next_legacy;
            }
            Err(remove_error) => {
                // Put the old metadata back so the book still points at the
                // graph file we could not remove.
                match write_book_bytes(&self.book_path, &old_bytes) {
                    Ok(()) => {
                        self.snapshot = old_bytes;
                        return Err(anyhow!(
                            "couldn't delete canvas graph {}: {remove_error}; the canvas was kept",
                            target_path.display()
                        ));
                    }
                    Err(rollback_error) if rollback_error.committed() => {
                        // The old metadata was restored on disk even though
                        // its directory sync failed; keep the canvas in memory.
                        self.snapshot = old_bytes;
                        return Err(anyhow!(
                            "couldn't delete canvas graph {}: {remove_error}; the canvas was kept, but restoring the old canvas list reported a durability warning: {rollback_error:#}",
                            target_path.display()
                        ));
                    }
                    Err(rollback_error) => {
                        // Metadata on disk is the new state; match it in memory.
                        self.forget_revision(canvas_id);
                        self.snapshot = next_bytes;
                        self.canvases = next_canvases;
                        self.actions = next_actions;
                        self.active_id = next_active;
                        self.legacy_id = next_legacy;
                        return Err(anyhow!(
                            "couldn't delete canvas graph {}: {remove_error}; the canvas was removed from the list but its file remains, and restoring the old canvas list also failed: {rollback_error:#}",
                            target_path.display()
                        ));
                    }
                }
            }
        }

        let durability_warning = if warnings.is_empty() {
            None
        } else {
            Some(format!(
                "durability warning while deleting canvas {canvas_id}: {}",
                warnings.join("; ")
            ))
        };
        Ok(CanvasDeleteReport { durability_warning })
    }

    /// Select the active canvas and persist that choice for the workspace.
    ///
    /// Only the selection pointer changes; no graph file is read or written.
    /// A post-rename directory-sync failure is reported as an error here for
    /// compatibility; use [`Self::select_canvas_with_report`] to distinguish
    /// it from a failure before commit.
    pub fn select_canvas(&mut self, canvas_id: Uuid) -> Result<()> {
        let report = self.select_canvas_with_report(canvas_id)?;
        if let Some(warning) = report.durability_warning {
            return Err(anyhow!("{warning}"));
        }
        Ok(())
    }

    /// Select the active canvas and return any post-commit directory-sync
    /// warning separately. On warning the book and on-disk metadata already
    /// point at the selected canvas.
    pub fn select_canvas_with_report(&mut self, canvas_id: Uuid) -> Result<CanvasMutationReport> {
        let _lock = self.lock_for_update()?;
        if !self.canvases.iter().any(|canvas| canvas.id == canvas_id) {
            bail!("canvas {canvas_id} does not exist");
        }
        if self.active_id == canvas_id {
            return Ok(CanvasMutationReport {
                durability_warning: None,
            });
        }
        let next_file = self.to_file_with(&self.canvases, canvas_id, &self.actions);
        let next_bytes = encode_book(&next_file)?;
        match write_book_bytes(&self.book_path, &next_bytes) {
            Ok(()) => {
                self.active_id = canvas_id;
                self.snapshot = next_bytes;
                Ok(CanvasMutationReport {
                    durability_warning: None,
                })
            }
            Err(error) => {
                if error.committed() {
                    self.active_id = canvas_id;
                    self.snapshot = next_bytes;
                    Ok(CanvasMutationReport {
                        durability_warning: Some(format!(
                            "canvas metadata was updated, but its directory sync failed: {error:#}"
                        )),
                    })
                } else {
                    Err(anyhow::Error::new(error.context("select canvas")))
                }
            }
        }
    }

    // -- Pinned reusable actions -------------------------------------------

    /// Pin the whole workflow (`node_id == None`) or one Function node
    /// (`node_id == Some`) of a canvas as a reusable action with Ask access
    /// (the default).
    pub fn pin_action(
        &mut self,
        canvas_id: Uuid,
        node_id: Option<NodeId>,
        name: &str,
    ) -> Result<SavedAction> {
        self.pin_action_with_access(canvas_id, node_id, name, false)
    }

    /// Pin an action that was explicitly configured with Build access.
    pub fn pin_build_action(
        &mut self,
        canvas_id: Uuid,
        node_id: Option<NodeId>,
        name: &str,
    ) -> Result<SavedAction> {
        self.pin_action_with_access(canvas_id, node_id, name, true)
    }

    /// Pin the whole workflow with Ask access and return any post-commit
    /// directory-sync warning separately.
    pub fn pin_action_with_report(
        &mut self,
        canvas_id: Uuid,
        node_id: Option<NodeId>,
        name: &str,
    ) -> Result<SavedActionReport> {
        self.pin_action_with_access_report(canvas_id, node_id, name, false)
    }

    /// Pin an action with Build access and return any post-commit
    /// directory-sync warning separately.
    pub fn pin_build_action_with_report(
        &mut self,
        canvas_id: Uuid,
        node_id: Option<NodeId>,
        name: &str,
    ) -> Result<SavedActionReport> {
        self.pin_action_with_access_report(canvas_id, node_id, name, true)
    }

    /// Pin an action with an explicit access mode (`false` = Ask, `true` = Build).
    ///
    /// Validates the live source graph: the canvas must exist, its graph must
    /// load, and a specific `node_id` must be an existing `Function` node.
    ///
    /// A post-rename directory-sync failure is reported as an error here for
    /// compatibility; use [`Self::pin_action_with_access_report`] to distinguish
    /// it from a failure before commit.
    pub fn pin_action_with_access(
        &mut self,
        canvas_id: Uuid,
        node_id: Option<NodeId>,
        name: &str,
        build: bool,
    ) -> Result<SavedAction> {
        let report = self.pin_action_with_access_report(canvas_id, node_id, name, build)?;
        if let Some(warning) = report.durability_warning {
            return Err(anyhow!("{warning}"));
        }
        Ok(report.action)
    }

    /// Pin an action with an explicit access mode and return any post-commit
    /// directory-sync warning separately. On warning the pin is already in the
    /// in-memory book and persisted metadata.
    pub fn pin_action_with_access_report(
        &mut self,
        canvas_id: Uuid,
        node_id: Option<NodeId>,
        name: &str,
        build: bool,
    ) -> Result<SavedActionReport> {
        let name = clean_name("action", name, MAX_ACTION_NAME_CHARS)?;
        let _lock = self.lock_for_update()?;
        if self
            .actions
            .iter()
            .any(|existing| same_name(&existing.name, &name))
        {
            bail!("an action named {name:?} already exists");
        }
        if self.actions.len() >= MAX_BOOK_ACTIONS {
            bail!(
                "cannot pin action: the workspace already has the maximum of {MAX_BOOK_ACTIONS} actions"
            );
        }
        let source_path = self
            .canvas_path(canvas_id)
            .with_context(|| format!("pin action {name:?}"))?;
        let (bytes, revision) = read_graph_bytes_and_revision(&source_path).with_context(|| {
            format!(
                "pin action {name:?}: source graph {} couldn't be loaded",
                source_path.display()
            )
        })?;
        let Some(bytes) = bytes else {
            bail!(
                "pin action {name:?}: source graph {} is missing",
                source_path.display()
            );
        };
        let graph = parse_graph_bytes(&source_path, &bytes).with_context(|| {
            format!(
                "pin action {name:?}: source graph {} couldn't be loaded",
                source_path.display()
            )
        })?;
        self.record_revision(canvas_id, revision);
        if let Some(node_id) = node_id {
            let node = graph.node(node_id).ok_or_else(|| {
                anyhow!("pin action {name:?}: node {node_id} does not exist on canvas {canvas_id}")
            })?;
            if node.kind != NodeKind::Function {
                bail!(
                    "pin action {name:?}: node {node_id} is a {}; only Function nodes can be pinned (pin the whole workflow instead)",
                    node.kind.label()
                );
            }
        }

        let id = self.fresh_action_id()?;
        let action = SavedAction {
            id,
            canvas_id,
            node_id,
            name,
            build,
        };
        let mut next_actions = self.actions.clone();
        next_actions.push(action.clone());
        let next_file = self.to_file_with(&self.canvases, self.active_id, &next_actions);
        let next_bytes = encode_book(&next_file)?;
        match write_book_bytes(&self.book_path, &next_bytes) {
            Ok(()) => {
                self.actions = next_actions;
                self.snapshot = next_bytes;
                Ok(SavedActionReport {
                    action,
                    durability_warning: None,
                })
            }
            Err(error) => {
                if error.committed() {
                    self.actions = next_actions;
                    self.snapshot = next_bytes;
                    Ok(SavedActionReport {
                        action,
                        durability_warning: Some(format!(
                            "canvas metadata was updated, but its directory sync failed: {error:#}"
                        )),
                    })
                } else {
                    Err(anyhow::Error::new(error.context("pin action")))
                }
            }
        }
    }

    /// Explicitly unpin an action. Unknown/already-removed ids are errors and
    /// leave metadata untouched.
    pub fn unpin_action(&mut self, action_id: Uuid) -> Result<()> {
        let report = self.unpin_action_with_report(action_id)?;
        if let Some(warning) = report.durability_warning {
            return Err(anyhow!("{warning}"));
        }
        Ok(())
    }

    /// Explicitly unpin an action and return any post-commit directory-sync
    /// warning separately. On warning the pin is already removed from the book
    /// and persisted metadata.
    pub fn unpin_action_with_report(&mut self, action_id: Uuid) -> Result<CanvasMutationReport> {
        let _lock = self.lock_for_update()?;
        let index = self
            .actions
            .iter()
            .position(|action| action.id == action_id)
            .ok_or_else(|| anyhow!("action {action_id} does not exist"))?;
        let mut next_actions = self.actions.clone();
        next_actions.remove(index);
        let next_file = self.to_file_with(&self.canvases, self.active_id, &next_actions);
        let next_bytes = encode_book(&next_file)?;
        match write_book_bytes(&self.book_path, &next_bytes) {
            Ok(()) => {
                self.actions = next_actions;
                self.snapshot = next_bytes;
                Ok(CanvasMutationReport {
                    durability_warning: None,
                })
            }
            Err(error) => {
                if error.committed() {
                    self.actions = next_actions;
                    self.snapshot = next_bytes;
                    Ok(CanvasMutationReport {
                        durability_warning: Some(format!(
                            "canvas metadata was updated, but its directory sync failed: {error:#}"
                        )),
                    })
                } else {
                    Err(anyhow::Error::new(error.context("unpin action")))
                }
            }
        }
    }

    /// Change an action's access mode (`false` = Ask, `true` = explicitly Build).
    pub fn set_action_build(&mut self, action_id: Uuid, build: bool) -> Result<SavedAction> {
        let report = self.set_action_build_with_report(action_id, build)?;
        if let Some(warning) = report.durability_warning {
            return Err(anyhow!("{warning}"));
        }
        Ok(report.action)
    }

    /// Change an action's access mode and return any post-commit directory-sync
    /// warning separately. On warning the updated mode is already persisted
    /// and reflected in memory.
    pub fn set_action_build_with_report(
        &mut self,
        action_id: Uuid,
        build: bool,
    ) -> Result<SavedActionReport> {
        let _lock = self.lock_for_update()?;
        let index = self
            .actions
            .iter()
            .position(|action| action.id == action_id)
            .ok_or_else(|| anyhow!("action {action_id} does not exist"))?;
        if self.actions[index].build == build {
            return Ok(SavedActionReport {
                action: self.actions[index].clone(),
                durability_warning: None,
            });
        }
        let mut next_actions = self.actions.clone();
        next_actions[index].build = build;
        let updated = next_actions[index].clone();
        let next_file = self.to_file_with(&self.canvases, self.active_id, &next_actions);
        let next_bytes = encode_book(&next_file)?;
        match write_book_bytes(&self.book_path, &next_bytes) {
            Ok(()) => {
                self.actions = next_actions;
                self.snapshot = next_bytes;
                Ok(SavedActionReport {
                    action: updated,
                    durability_warning: None,
                })
            }
            Err(error) => {
                if error.committed() {
                    self.actions = next_actions;
                    self.snapshot = next_bytes;
                    Ok(SavedActionReport {
                        action: updated,
                        durability_warning: Some(format!(
                            "canvas metadata was updated, but its directory sync failed: {error:#}"
                        )),
                    })
                } else {
                    Err(anyhow::Error::new(
                        error.context("update action access mode"),
                    ))
                }
            }
        }
    }

    /// Resolve a pin against its live source graph for click/pen triggering.
    ///
    /// Returns the saved action and a freshly loaded copy of its canvas graph.
    /// Fails for an unknown action id, a stale canvas book or access mode, a
    /// missing/corrupt/non-regular source graph, or a stale `node_id` that no
    /// longer exists as a Function node on that canvas.
    pub fn resolve_action(&self, action_id: Uuid) -> Result<(SavedAction, Graph)> {
        let _lock = self.lock_for_update()?;
        let action = self
            .action(action_id)
            .cloned()
            .ok_or_else(|| anyhow!("action {action_id} does not exist"))?;
        let canvas = self
            .canvases
            .iter()
            .find(|canvas| canvas.id == action.canvas_id)
            .ok_or_else(|| {
                anyhow!(
                    "action {:?} references missing canvas {}",
                    action.name,
                    action.canvas_id
                )
            })?;
        let path = self.path_for_id(action.canvas_id);
        let load_context = || {
            format!(
                "action {:?}: live source graph for canvas {:?} couldn't be loaded from {}",
                action.name,
                canvas.name,
                path.display()
            )
        };
        let (bytes, revision) = read_graph_bytes_and_revision(&path).with_context(load_context)?;
        let Some(bytes) = bytes else {
            bail!(
                "action {:?}: live source graph for canvas {:?} is missing at {}",
                action.name,
                canvas.name,
                path.display()
            );
        };
        let graph = parse_graph_bytes(&path, &bytes).with_context(load_context)?;
        self.record_revision(action.canvas_id, revision);
        if let Some(node_id) = action.node_id {
            match graph.node(node_id) {
                Some(node) if node.kind == NodeKind::Function => {}
                Some(node) => bail!(
                    "action {:?} is stale: node {node_id} on canvas {:?} is now a {}, not a Function",
                    action.name,
                    canvas.name,
                    node.kind.label()
                ),
                None => bail!(
                    "action {:?} is stale: node {node_id} no longer exists on canvas {:?}",
                    action.name,
                    canvas.name
                ),
            }
        }
        Ok((action, graph))
    }

    // -- Internal helpers ---------------------------------------------------

    fn path_for_id(&self, canvas_id: Uuid) -> PathBuf {
        if self.legacy_id == Some(canvas_id) {
            self.legacy_path.clone()
        } else {
            self.canvases_dir.join(format!("{canvas_id}.json"))
        }
    }

    fn to_file(&self) -> BookFile {
        self.to_file_with(&self.canvases, self.active_id, &self.actions)
    }

    fn to_file_with(&self, canvases: &[Canvas], active: Uuid, actions: &[SavedAction]) -> BookFile {
        BookFile {
            version: BOOK_VERSION,
            canvases: canvases
                .iter()
                .map(|canvas| CanvasRecord {
                    id: canvas.id,
                    name: canvas.name.clone(),
                    legacy: self.legacy_id == Some(canvas.id),
                })
                .collect(),
            active,
            actions: actions.to_vec(),
        }
    }

    fn name_taken(&self, name: &str, except: Option<Uuid>) -> bool {
        self.canvases
            .iter()
            .any(|canvas| Some(canvas.id) != except && same_name(&canvas.name, name))
    }

    fn fresh_canvas_id(&self) -> Result<Uuid> {
        for _ in 0..32 {
            let id = Uuid::new_v4();
            if id.is_nil() || self.canvases.iter().any(|canvas| canvas.id == id) {
                continue;
            }
            let path = self.canvases_dir.join(format!("{id}.json"));
            match fs::symlink_metadata(&path) {
                Ok(_) => continue,
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(id),
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("inspect canvas path {}", path.display()));
                }
            }
        }
        bail!("couldn't allocate a unique canvas id")
    }

    fn fresh_action_id(&self) -> Result<Uuid> {
        for _ in 0..32 {
            let id = Uuid::new_v4();
            if !id.is_nil() && self.actions.iter().all(|action| action.id != id) {
                return Ok(id);
            }
        }
        bail!("couldn't allocate a unique action id")
    }

    fn free_name(&self, make: impl Fn(usize) -> String, fallback: &str) -> String {
        for number in 1..=9999 {
            let candidate = make(number);
            if !self.name_taken(&candidate, None) {
                return candidate;
            }
        }
        format!("{fallback} {}", self.canvases.len() + 1)
    }

    fn copy_name(&self, base: &str) -> String {
        let base: String = base
            .chars()
            .take(MAX_CANVAS_NAME_CHARS.saturating_sub(32))
            .collect();
        let base = base.trim_end();
        for number in 1..=9999usize {
            let suffix = if number == 1 {
                " copy".to_string()
            } else {
                format!(" copy {number}")
            };
            let max_base = MAX_CANVAS_NAME_CHARS.saturating_sub(suffix.chars().count());
            let mut shortened: String = base.chars().take(max_base).collect();
            while shortened.ends_with(' ') {
                shortened.pop();
            }
            if shortened.is_empty() {
                shortened.push_str("Canvas");
            }
            let candidate = format!("{shortened}{suffix}");
            if !self.name_taken(&candidate, None) {
                return candidate;
            }
        }
        format!("Canvas copy {}", self.canvases.len() + 1)
    }
}

fn same_name(left: &str, right: &str) -> bool {
    left.to_lowercase() == right.to_lowercase()
}

/// Validate a user-supplied display name and return its trimmed form.
///
/// Names are never used in filesystem paths, but control characters and path
/// separators are still rejected so they cannot confuse UI or logs.
fn clean_name(kind: &str, raw: &str, max_chars: usize) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("{kind} name cannot be empty");
    }
    if trimmed.chars().count() > max_chars {
        bail!("{kind} name must be at most {max_chars} characters");
    }
    if trimmed.chars().any(char::is_control) {
        bail!("{kind} name cannot contain control characters");
    }
    if trimmed.contains(['/', '\\']) || trimmed == "." || trimmed == ".." {
        bail!("{kind} name cannot contain path separators");
    }
    Ok(trimmed.to_owned())
}

fn validate_stored_name(kind: &str, name: &str, max_chars: usize) -> Result<()> {
    let cleaned = clean_name(kind, name, max_chars)?;
    if cleaned != name {
        bail!("{kind} name has leading or trailing whitespace");
    }
    Ok(())
}

fn describe_file_type(meta: &fs::Metadata) -> &'static str {
    let kind = meta.file_type();
    if kind.is_symlink() {
        "a symlink"
    } else if kind.is_dir() {
        "a directory"
    } else if kind.is_file() {
        "a regular file"
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            if kind.is_fifo() {
                return "a FIFO";
            }
            if kind.is_socket() {
                return "a socket";
            }
            if kind.is_block_device() {
                return "a block device";
            }
            if kind.is_char_device() {
                return "a character device";
            }
        }
        "a non-regular file"
    }
}

/// Reject existing symlinks, directories, FIFOs, sockets, and other non-regular
/// entries. Missing paths return `Ok(false)`.
fn require_regular_if_exists(path: &Path, what: &str) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => Ok(true),
        Ok(meta) => bail!(
            "{what} {} is {}; refusing to use a non-regular file",
            path.display(),
            describe_file_type(&meta)
        ),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("inspect {what} {}", path.display())),
    }
}

/// Open an existing regular file only. Missing paths return `Ok(None)`;
/// symlinks, directories, FIFOs, sockets, devices and other non-regular forms
/// are rejected before reading or allocating from their reported size.
fn open_regular_if_exists(path: &Path, what: &str) -> Result<Option<(fs::File, fs::Metadata)>> {
    if !require_regular_if_exists(path, what)? {
        return Ok(None);
    }
    let file = fs::File::open(path).with_context(|| format!("open {what} {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("inspect {what} {}", path.display()))?;
    if !metadata.file_type().is_file() {
        bail!(
            "{what} {} is {}; refusing to use a non-regular file",
            path.display(),
            describe_file_type(&metadata)
        );
    }
    Ok(Some((file, metadata)))
}

/// Read a regular file up to `max_bytes`. The metadata length is checked
/// before allocating, and a bounded `take` rejects growth past the limit while
/// reading.
fn read_regular_if_exists_limited(
    path: &Path,
    what: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>> {
    let Some((file, metadata)) = open_regular_if_exists(path, what)? else {
        return Ok(None);
    };
    if metadata.len() > max_bytes as u64 {
        bail!(
            "{what} {} is {} bytes, exceeding the {} byte limit for {what}",
            path.display(),
            metadata.len(),
            max_bytes
        );
    }
    let capacity = usize::try_from(metadata.len()).unwrap_or(0);
    let mut bytes = Vec::with_capacity(capacity);
    let mut limited = file.take(max_bytes as u64 + 1);
    limited
        .read_to_end(&mut bytes)
        .with_context(|| format!("read {what} {}", path.display()))?;
    if bytes.len() > max_bytes {
        bail!(
            "{what} {} grew beyond the {} byte limit for {what} while reading",
            path.display(),
            max_bytes
        );
    }
    Ok(Some(bytes))
}

fn read_regular_if_exists(path: &Path, what: &str) -> Result<Option<Vec<u8>>> {
    read_regular_if_exists_limited(path, what, MAX_METADATA_BYTES)
}

fn read_graph_bytes_and_revision(path: &Path) -> Result<(Option<Vec<u8>>, GraphRevision)> {
    let Some((file, metadata)) = open_regular_if_exists(path, "canvas graph")? else {
        return Ok((None, GraphRevision::missing()));
    };
    if metadata.len() > MAX_GRAPH_FILE_BYTES as u64 {
        bail!(
            "cannot load graph from {}: invalid graph JSON: graph JSON input is {} bytes, exceeding the {} byte graph file limit; remove content or images to reduce its size",
            path.display(),
            metadata.len(),
            MAX_GRAPH_FILE_BYTES
        );
    }
    let capacity = usize::try_from(metadata.len()).unwrap_or(0);
    let mut bytes = Vec::with_capacity(capacity);
    let mut limited = file.take(MAX_GRAPH_FILE_BYTES as u64 + 1);
    limited
        .read_to_end(&mut bytes)
        .with_context(|| format!("read canvas graph {}", path.display()))?;
    if bytes.len() > MAX_GRAPH_FILE_BYTES {
        bail!(
            "cannot load graph from {}: invalid graph JSON: graph JSON input grew beyond the {} byte graph file limit; remove content or images to reduce its size",
            path.display(),
            MAX_GRAPH_FILE_BYTES
        );
    }
    let revision = GraphRevision::from_bytes(&bytes);
    Ok((Some(bytes), revision))
}

fn parse_graph_bytes(path: &Path, bytes: &[u8]) -> Result<Graph> {
    let json = std::str::from_utf8(bytes).map_err(|err| {
        anyhow!(
            "cannot load graph from {}: invalid UTF-8 ({err})",
            path.display()
        )
    })?;
    Graph::from_json(json)
        .map_err(|err| anyhow!("cannot load graph from {}: {err:#}", path.display()))
}

/// Reject symlinks and non-directories for managed storage directories.
/// Missing paths return `Ok(false)`.
fn require_real_dir_if_exists(path: &Path, what: &str) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => Ok(true),
        Ok(meta) => bail!(
            "{what} {} is {}; refusing to use a non-directory path",
            path.display(),
            describe_file_type(&meta)
        ),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("inspect {what} {}", path.display())),
    }
}

fn require_real_dir(path: &Path, what: &str) -> Result<()> {
    if require_real_dir_if_exists(path, what)? {
        Ok(())
    } else {
        bail!("{what} {} does not exist", path.display())
    }
}

fn ensure_canvases_dir(path: &Path) -> Result<()> {
    if require_real_dir_if_exists(path, "canvas storage directory")? {
        return Ok(());
    }
    disk::create_private_dir_all(path)
        .with_context(|| format!("create canvas storage directory {}", path.display()))?;
    if !require_real_dir_if_exists(path, "canvas storage directory")? {
        bail!(
            "canvas storage directory {} is not a directory",
            path.display()
        );
    }
    Ok(())
}

fn push_warning(warnings: &mut Vec<String>, warning: impl Into<String>) {
    let warning = warning.into();
    if !warning.is_empty() {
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

fn encode_book(file: &BookFile) -> Result<Vec<u8>> {
    if file.canvases.len() > MAX_BOOK_CANVASES {
        bail!(
            "canvas list has {} entries, exceeding the {MAX_BOOK_CANVASES} canvas limit",
            file.canvases.len()
        );
    }
    if file.actions.len() > MAX_BOOK_ACTIONS {
        bail!(
            "action list has {} entries, exceeding the {MAX_BOOK_ACTIONS} action limit",
            file.actions.len()
        );
    }
    let mut bytes = serde_json::to_vec_pretty(file).context("serialize canvas metadata")?;
    if bytes.len() + 1 > MAX_METADATA_BYTES {
        bail!(
            "canvas metadata would be {} bytes, exceeding the {} byte metadata limit",
            bytes.len() + 1,
            MAX_METADATA_BYTES
        );
    }
    bytes.push(b'\n');
    Ok(bytes)
}

fn write_book_bytes(path: &Path, bytes: &[u8]) -> Result<(), disk::WriteError> {
    if bytes.len() > MAX_METADATA_BYTES {
        return Err(disk::WriteError::uncommitted(anyhow!(
            "canvas metadata {} would be {} bytes, exceeding the {} byte metadata limit",
            path.display(),
            bytes.len(),
            MAX_METADATA_BYTES
        )));
    }
    disk::atomic_write(path, bytes)
        .map_err(|error| error.context(format!("write canvas metadata {}", path.display())))
}

fn rollback_created_graphs(paths: &[PathBuf]) {
    for path in paths.iter().rev() {
        let _ = fs::remove_file(path);
    }
    if let Some(parent) = paths.first().and_then(|path| path.parent()) {
        let _ = disk::sync_dir(parent);
    }
}

fn ensure_new_file_absent(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => bail!(
            "refusing to overwrite existing file at new canvas path {}",
            path.display()
        ),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("inspect canvas path {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::io::Cursor;
    use tempfile::tempdir;

    const WORKSPACES_DIR: &str = "workspaces";

    fn setup() -> (tempfile::TempDir, tempfile::TempDir, Store) {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let store = Store::open_at(data.path()).unwrap();
        (data, workspace, store)
    }

    fn metadata_path(book: &CanvasBook) -> PathBuf {
        book.book_path.clone()
    }

    fn png_bytes(seed: u8) -> Vec<u8> {
        let mut image = image::RgbaImage::new(3, 2);
        for (index, pixel) in image.pixels_mut().enumerate() {
            *pixel = image::Rgba([seed.wrapping_add(index as u8), 40, 90, 255]);
        }
        let mut out = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    fn full_graph() -> (Graph, NodeId) {
        let mut graph = Graph::new();
        let function = graph
            .add_node(
                NodeKind::Function,
                "Build report",
                "Generate a report.",
                10.0,
                20.0,
            )
            .unwrap();
        let system = graph
            .add_node(NodeKind::System, "Tone", "Be concise.", 0.0, 120.0)
            .unwrap();
        let note = graph
            .add_node(NodeKind::Note, "Check", "Verify output.", 200.0, 120.0)
            .unwrap();
        graph.connect(system, function).unwrap();
        graph
            .attach_image_bytes(function, Some("diagram.png".to_string()), &png_bytes(7))
            .unwrap();
        graph
            .add_stroke(crate::graph::Stroke {
                points: vec![
                    crate::graph::InkPoint {
                        x: 0.0,
                        y: 0.0,
                        pressure: 1.0,
                    },
                    crate::graph::InkPoint {
                        x: 12.0,
                        y: 6.0,
                        pressure: 0.5,
                    },
                ],
                color: 0xFFAA33,
                width: 4.0,
            })
            .unwrap();
        let _ = note;
        (graph, function)
    }

    fn graph_with_function(title: &str) -> (Graph, NodeId) {
        let mut graph = Graph::new();
        let function = graph
            .add_node(NodeKind::Function, title, format!("Run {title}."), 0.0, 0.0)
            .unwrap();
        (graph, function)
    }

    fn save_graph(path: &Path, graph: &Graph) {
        graph.save_to_path(path).unwrap();
    }

    fn files_under(dir: &Path) -> BTreeSet<PathBuf> {
        let mut files = BTreeSet::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    files.insert(
                        path.strip_prefix(dir.parent().unwrap())
                            .unwrap()
                            .to_path_buf(),
                    );
                }
            }
        }
        files
    }

    fn all_files(dir: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    files.push(path);
                }
            }
        }
        files
    }

    #[test]
    fn fresh_book_has_one_legacy_canvas_and_persists_selection_lifecycle() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let mut book = CanvasBook::open(&store, ws).unwrap();
        let legacy = store.graph_path(ws).unwrap();

        assert_eq!(book.canvases().len(), 1);
        assert_eq!(book.canvases()[0].name, "Canvas 1");
        assert_eq!(book.active().id, book.canvases()[0].id);
        assert_eq!(book.active_id(), book.canvases()[0].id);
        assert_eq!(book.active_path(), legacy);
        assert!(book.actions().is_empty());
        assert_eq!(book.suggest_canvas_name(), "Canvas 2");
        assert!(
            !legacy.exists(),
            "fresh open must not materialize the legacy graph so starter/local-draft carry still works"
        );
        assert!(metadata_path(&book).exists());
        assert!(!book.canvases_dir.exists());

        // Fresh first canvas persists across a restart, including selection state.
        let first_id = book.active_id();
        let second = book.create_canvas("  Second canvas  ").unwrap();
        assert_eq!(second.name, "Second canvas");
        assert_eq!(
            book.active_id(),
            first_id,
            "create must not switch active behind UI"
        );
        assert_eq!(book.canvases().len(), 2);
        assert_eq!(book.active_path(), legacy);
        assert_eq!(
            Graph::load_from_path(book.canvas_path(second.id).unwrap()).unwrap(),
            Graph::new()
        );
        assert_eq!(
            book.canvas_path(second.id).unwrap(),
            book.canvases_dir.join(format!("{}.json", second.id))
        );
        assert!(
            book.canvas_path(second.id)
                .unwrap()
                .starts_with(store.root())
        );

        book.rename_canvas(first_id, "Main").unwrap();
        assert_eq!(book.canvases()[0].name, "Main");
        book.rename_canvas(second.id, "  Sketch  ").unwrap();
        assert_eq!(book.canvases()[1].name, "Sketch");

        book.select_canvas(second.id).unwrap();
        assert_eq!(book.active_id(), second.id);
        assert_eq!(book.active_path(), book.canvas_path(second.id).unwrap());
        assert!(book.active_path().exists());

        let reopened = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(reopened.canvases(), book.canvases());
        assert_eq!(reopened.active_id(), second.id);
        assert_eq!(reopened.active().name, "Sketch");
        assert_eq!(reopened.active_path(), book.canvas_path(second.id).unwrap());

        // Selecting unknown ids never changes state or metadata.
        let before = fs::read(metadata_path(&book)).unwrap();
        assert!(book.select_canvas(Uuid::new_v4()).is_err());
        assert!(book.rename_canvas(Uuid::new_v4(), "Nope").is_err());
        assert_eq!(fs::read(metadata_path(&book)).unwrap(), before);
        assert_eq!(book.active_id(), second.id);

        // Files stay inside the store; the workspace folder itself is untouched.
        assert!(workspace.path().read_dir().unwrap().next().is_none());
        assert!(
            all_files(store.root())
                .iter()
                .all(|path| path.extension().and_then(|ext| ext.to_str()) != Some("tmp"))
        );
    }

    #[test]
    fn legacy_graph_imports_as_first_canvas_without_changing_bytes() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let legacy = store.graph_path(ws).unwrap();
        let (graph, _) = full_graph();
        save_graph(&legacy, &graph);
        let original_bytes = fs::read(&legacy).unwrap();
        assert!(!metadata_path_for(&store, ws).exists());

        let book = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(book.canvases().len(), 1);
        let first = book.canvases()[0].clone();
        assert_eq!(first.name, "Canvas 1");
        assert_eq!(book.active_id(), first.id);
        assert_eq!(book.active_path(), legacy);
        assert_eq!(fs::read(&legacy).unwrap(), original_bytes);
        assert_eq!(Graph::load_from_path(book.active_path()).unwrap(), graph);
        assert!(book.actions().is_empty());
        assert!(metadata_path(&book).exists());

        // A second open reuses the persisted stable UUID and does not rewrite
        // or re-import the legacy graph.
        let restarted = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(restarted.canvases(), book.canvases());
        assert_eq!(restarted.active_path(), legacy);
        assert_eq!(fs::read(&legacy).unwrap(), original_bytes);

        // Adding a canvas after upgrade leaves the first slot on the legacy path.
        let extra = restarted_extra(&store, ws);
        assert_ne!(extra.id, first.id);
        assert!(extra.name.starts_with("Canvas 1 copy"));
        let after = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(after.canvases()[0], first);
        assert_eq!(after.active_path(), legacy);
        assert_eq!(fs::read(&legacy).unwrap(), original_bytes);
        assert_eq!(Graph::load_from_path(after.active_path()).unwrap(), graph);
        assert_eq!(
            after.canvas_path(extra.id).unwrap(),
            after.canvases_dir.join(format!("{}.json", extra.id))
        );
    }

    fn metadata_path_for(store: &Store, ws: &Path) -> PathBuf {
        store
            .graph_path(ws)
            .unwrap()
            .parent()
            .unwrap()
            .join(BOOK_FILE)
    }

    fn restarted_extra(store: &Store, ws: &Path) -> Canvas {
        let mut book = CanvasBook::open(store, ws).unwrap();
        book.duplicate_canvas(book.active_id()).unwrap()
    }

    #[test]
    fn malformed_or_invalid_legacy_graph_never_creates_metadata_or_overwrites_bytes() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let legacy = store.graph_path(ws).unwrap();
        let corrupt = br#"{"version":1,"nodes":["#;
        fs::write(&legacy, corrupt).unwrap();

        let error = CanvasBook::open(&store, ws).unwrap_err();
        assert!(format!("{error:#}").contains("couldn't be loaded"));
        assert_eq!(fs::read(&legacy).unwrap(), corrupt);
        assert!(!metadata_path_for(&store, ws).exists());

        // Unknown graph fields are invalid too and remain untouched.
        let unknown = br#"{"version":1,"nodes":[],"edges":[],"images":[],"extra":true}"#;
        fs::write(&legacy, unknown).unwrap();
        assert!(CanvasBook::open(&store, ws).is_err());
        assert_eq!(fs::read(&legacy).unwrap(), unknown);
        assert!(!metadata_path_for(&store, ws).exists());

        // The failure doesn't block later repair once the graph is valid again.
        let (graph, _) = graph_with_function("Recovered");
        save_graph(&legacy, &graph);
        let valid_bytes = fs::read(&legacy).unwrap();
        let book = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(book.canvases().len(), 1);
        assert_eq!(fs::read(&legacy).unwrap(), valid_bytes);
    }

    #[test]
    fn startup_missing_graphs_are_handled_without_resets() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let mut book = CanvasBook::open(&store, ws).unwrap();
        let first_id = book.active_id();
        let legacy = book.active_path();

        // Fresh legacy slot missing is normal; reopening stays stable and does
        // not invent a blank graph over the starter/local-draft flow.
        let again = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(again.active_id(), first_id);
        assert!(!legacy.exists());

        // Save a real graph on the first canvas, add a blank second canvas.
        let (first_graph, _) = graph_with_function("First");
        save_graph(&legacy, &first_graph);
        let second = book.create_canvas("Second").unwrap();
        let second_path = book.canvas_path(second.id).unwrap();
        let first_bytes = fs::read(&legacy).unwrap();

        // A missing non-legacy canvas graph is recreated blank at its immutable
        // path; metadata and every other canvas stay untouched.
        fs::remove_file(&second_path).unwrap();
        let meta_before = fs::read(metadata_path(&book)).unwrap();
        let repaired = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(repaired.active_id(), first_id);
        assert_eq!(repaired.canvases(), book.canvases());
        assert_eq!(fs::read(metadata_path(&repaired)).unwrap(), meta_before);
        assert_eq!(fs::read(&legacy).unwrap(), first_bytes);
        assert_eq!(Graph::load_from_path(&second_path).unwrap(), Graph::new());

        // A missing legacy file with metadata present is left missing (like a
        // fresh unsaved workspace) rather than overwritten with a "repair".
        fs::remove_file(&legacy).unwrap();
        let still = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(still.active_id(), first_id);
        assert_eq!(still.canvases(), book.canvases());
        assert!(!legacy.exists());
        assert_eq!(Graph::load_from_path(&second_path).unwrap(), Graph::new());

        // Non-existent workspace folders and plain files are rejected.
        assert!(CanvasBook::open(&store, &ws.join("missing")).is_err());
        let not_dir = workspace.path().join("file.txt");
        fs::write(&not_dir, "x").unwrap();
        assert!(CanvasBook::open(&store, &not_dir).is_err());
    }

    #[test]
    fn duplicate_copies_full_graph_images_and_ink_into_isolated_files() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let mut book = CanvasBook::open(&store, ws).unwrap();
        let first_id = book.active_id();
        let (graph, function) = full_graph();
        save_graph(&book.active_path(), &graph);
        let original_bytes = fs::read(book.active_path()).unwrap();

        book.select_canvas(first_id).unwrap();
        let copy = book.duplicate_canvas(first_id).unwrap();
        assert_eq!(copy.name, "Canvas 1 copy");
        assert_eq!(
            book.active_id(),
            first_id,
            "duplicate must not switch active"
        );
        let copy_path = book.canvas_path(copy.id).unwrap();
        let original_path = book.canvas_path(first_id).unwrap();
        assert_ne!(copy_path, original_path);
        assert!(copy_path.starts_with(book.canvases_dir.clone()));

        let copied = Graph::load_from_path(&copy_path).unwrap();
        assert_eq!(copied, graph);
        assert_eq!(copied.images().len(), 1);
        assert_eq!(copied.image_count(), 1);
        assert_eq!(copied.strokes().len(), 1);
        assert!(copied.node(function).unwrap().image_count() == 1);
        assert_eq!(fs::read(&original_path).unwrap(), original_bytes);

        // Additional duplicates pick non-colliding names.
        let copy2 = book.duplicate_canvas(first_id).unwrap();
        let copy3 = book.duplicate_canvas(first_id).unwrap();
        assert_eq!(copy2.name, "Canvas 1 copy 2");
        assert_eq!(copy3.name, "Canvas 1 copy 3");
        let names: BTreeSet<String> = book.canvases().iter().map(|c| c.name.clone()).collect();
        assert_eq!(names.len(), book.canvases().len());

        // Editing the original (ink, image, node) never leaks into the copy.
        let mut edited = graph.clone();
        edited.clear_strokes();
        edited
            .add_stroke(crate::graph::Stroke {
                points: vec![crate::graph::InkPoint {
                    x: 99.0,
                    y: 99.0,
                    pressure: 1.0,
                }],
                color: 0x00FF00,
                width: 8.0,
            })
            .unwrap();
        edited
            .edit_node(
                function,
                crate::graph::NodeEdit {
                    title: Some("Changed".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let copy_bytes = fs::read(&copy_path).unwrap();
        save_graph(&original_path, &edited);
        assert_eq!(Graph::load_from_path(&copy_path).unwrap(), graph);
        assert_eq!(fs::read(&copy_path).unwrap(), copy_bytes);
        let reloaded = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(
            Graph::load_from_path(reloaded.canvas_path(copy.id).unwrap()).unwrap(),
            graph
        );
        assert_eq!(reloaded.canvases().len(), 4);

        // Duplicating a corrupt or missing source fails without adding a tab/file.
        let third = book.create_canvas("Corrupt").unwrap();
        let third_path = book.canvas_path(third.id).unwrap();
        fs::write(&third_path, b"not json").unwrap();
        let meta_before = fs::read(metadata_path(&book)).unwrap();
        let files_before = files_under(book.book_path.parent().unwrap());
        assert!(book.duplicate_canvas(third.id).is_err());
        assert_eq!(book.canvases().len(), 5);
        assert_eq!(fs::read(metadata_path(&book)).unwrap(), meta_before);
        assert_eq!(files_under(book.book_path.parent().unwrap()), files_before);

        fs::remove_file(&third_path).unwrap();
        let files_before = files_under(book.book_path.parent().unwrap());
        assert!(book.duplicate_canvas(third.id).is_err());
        assert_eq!(book.canvases().len(), 5);
        assert_eq!(files_under(book.book_path.parent().unwrap()), files_before);
        assert_eq!(fs::read(metadata_path(&book)).unwrap(), meta_before);
    }

    #[test]
    fn pins_default_to_ask_validate_function_nodes_and_resolve_live_graphs() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let mut book = CanvasBook::open(&store, ws).unwrap();
        let canvas = book.active_id();
        let (graph, function) = full_graph();
        let system = graph
            .nodes()
            .iter()
            .find(|node| node.kind == NodeKind::System)
            .unwrap()
            .id;
        let note = graph
            .nodes()
            .iter()
            .find(|node| node.kind == NodeKind::Note)
            .unwrap()
            .id;
        save_graph(&book.active_path(), &graph);

        let ask = book
            .pin_action(canvas, Some(function), "Build report")
            .unwrap();
        assert!(!ask.build, "pin_action defaults to Ask");
        assert_eq!(ask.canvas_id, canvas);
        assert_eq!(ask.node_id, Some(function));

        let build = book
            .pin_build_action(canvas, None, "Whole workflow")
            .unwrap();
        assert!(build.build, "pin_build_action explicitly configures Build");
        assert_eq!(build.node_id, None);

        let configured = book
            .pin_action_with_access(canvas, Some(function), "Configured build", true)
            .unwrap();
        assert!(configured.build);
        assert_ne!(ask.id, build.id);
        assert_ne!(build.id, configured.id);
        assert_eq!(
            book.actions(),
            &[ask.clone(), build.clone(), configured.clone()]
        );
        assert_eq!(book.action(ask.id), Some(&ask));
        assert!(book.action(Uuid::new_v4()).is_none());

        // Serialized pins are pure references with safe access mode, no code.
        let json: serde_json::Value =
            serde_json::from_slice(&fs::read(metadata_path(&book)).unwrap()).unwrap();
        let actions_json = json["actions"].as_array().unwrap();
        assert_eq!(actions_json.len(), 3);
        for action in actions_json {
            let keys: BTreeSet<&str> = action
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(
                keys,
                BTreeSet::from(["build", "canvas_id", "id", "name", "node_id"])
            );
            assert!(action["build"].is_boolean());
            let text = action.to_string();
            for forbidden in ["command", "script", "code", "exec", "shell"] {
                assert!(
                    !text.contains(forbidden),
                    "unexpected executable field {forbidden}"
                );
            }
        }
        assert_eq!(actions_json[0]["build"], serde_json::json!(false));
        assert_eq!(actions_json[1]["build"], serde_json::json!(true));
        assert_eq!(actions_json[1]["node_id"], serde_json::Value::Null);

        // Invalid/stale pin targets and names are rejected without writing.
        let meta_before = fs::read(metadata_path(&book)).unwrap();
        assert!(
            book.pin_action(Uuid::new_v4(), None, "Missing canvas")
                .is_err()
        );
        assert!(
            book.pin_action(canvas, Some(Uuid::new_v4()), "Missing node")
                .is_err()
        );
        assert!(
            book.pin_action(canvas, Some(system), "System node")
                .is_err()
        );
        assert!(book.pin_action(canvas, Some(note), "Note node").is_err());
        assert!(book.pin_action(canvas, None, "   ").is_err());
        assert!(book.pin_action(canvas, None, "bad/name").is_err());
        assert!(book.pin_action(canvas, None, "../escape").is_err());
        assert!(book.pin_action(canvas, None, "build report").is_err());
        assert!(book.pin_action(canvas, None, "line\nbreak").is_err());
        assert_eq!(fs::read(metadata_path(&book)).unwrap(), meta_before);
        assert_eq!(book.actions().len(), 3);

        // Resolve reads the live source graph and returns the pin.
        let (resolved, live) = book.resolve_action(ask.id).unwrap();
        assert_eq!(resolved, ask);
        assert_eq!(live, graph);
        let (workflow, live_workflow) = book.resolve_action(build.id).unwrap();
        assert_eq!(workflow, build);
        assert_eq!(live_workflow, graph);

        // Explicit access-mode change persists and round-trips.
        let changed = book.set_action_build(ask.id, true).unwrap();
        assert!(changed.build);
        assert!(book.action(ask.id).unwrap().build);
        let reopened = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(reopened.actions(), book.actions());
        assert!(reopened.action(ask.id).unwrap().build);
        assert_eq!(reopened.action(ask.id).unwrap().node_id, Some(function));

        // Explicit unpin; stale/unknown unpin ids are errors with no side effects.
        let mut reopened = reopened;
        reopened.unpin_action(build.id).unwrap();
        assert!(reopened.action(build.id).is_none());
        let meta_after_unpin = fs::read(metadata_path(&reopened)).unwrap();
        assert!(reopened.unpin_action(build.id).is_err());
        assert!(reopened.unpin_action(Uuid::new_v4()).is_err());
        assert!(reopened.set_action_build(build.id, false).is_err());
        assert_eq!(
            fs::read(metadata_path(&reopened)).unwrap(),
            meta_after_unpin
        );
        assert_eq!(
            CanvasBook::open(&store, ws).unwrap().actions(),
            reopened.actions()
        );
        let live_workflow = reopened.pin_action(canvas, None, "Live workflow").unwrap();

        // Removing the Function node makes both node pins stale at trigger
        // time, while they stay listed until explicitly unpinned. Whole-workflow
        // pins keep resolving against the edited live graph.
        let mut edited = graph.clone();
        edited.remove_node(function).unwrap();
        save_graph(&reopened.active_path(), &edited);
        for stale_id in [ask.id, configured.id] {
            let stale_error = reopened.resolve_action(stale_id).unwrap_err();
            assert!(format!("{stale_error:#}").contains("stale"));
            assert!(reopened.action(stale_id).is_some());
        }
        let (workflow_after, live_after) = reopened.resolve_action(live_workflow.id).unwrap();
        assert_eq!(workflow_after, live_workflow);
        assert_eq!(live_after, edited);
        assert!(reopened.resolve_action(Uuid::new_v4()).is_err());
        reopened.unpin_action(ask.id).unwrap();
        assert!(reopened.action(ask.id).is_none());
    }

    #[test]
    fn deleting_canvases_cleans_pins_reassigns_active_and_keeps_paths_immutable() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let mut book = CanvasBook::open(&store, ws).unwrap();
        let legacy_path = book.active_path();
        let a_id = book.active_id();
        let (graph_a, _) = graph_with_function("A");
        save_graph(&legacy_path, &graph_a);
        let legacy_bytes_before = fs::read(&legacy_path).unwrap();
        let action_a = book.pin_action(a_id, None, "A workflow").unwrap();

        let b = book.create_canvas("B").unwrap();
        let (graph_b, fn_b) = graph_with_function("B");
        save_graph(&book.canvas_path(b.id).unwrap(), &graph_b);
        let action_b = book.pin_action(b.id, Some(fn_b), "B function").unwrap();

        let c = book.create_canvas("C").unwrap();
        let c_path = book.canvas_path(c.id).unwrap();
        let action_c = book.pin_action(c.id, None, "C workflow").unwrap();
        let c_bytes_before = fs::read(&c_path).unwrap();

        // Unrelated files must never be deleted.
        let root_dir = book.book_path.parent().unwrap().to_path_buf();
        fs::write(root_dir.join("notes.txt"), "keep").unwrap();
        fs::write(root_dir.join("graph.backup.json"), "keep").unwrap();
        fs::write(root_dir.join("canvases").join("unrelated.json"), "keep").unwrap();

        // Delete a non-active canvas with pins: its file and pins vanish, active stays.
        book.select_canvas(c.id).unwrap();
        let b_path = book.canvas_path(b.id).unwrap();
        book.delete_canvas(b.id).unwrap();
        assert!(!b_path.exists());
        assert_eq!(book.active_id(), c.id);
        assert_eq!(
            book.canvases().iter().map(|c| c.id).collect::<Vec<_>>(),
            vec![a_id, c.id]
        );
        assert_eq!(book.actions(), &[action_a.clone(), action_c.clone()]);
        assert!(book.action(action_b.id).is_none());
        assert_eq!(fs::read(&c_path).unwrap(), c_bytes_before);
        assert_eq!(fs::read(&legacy_path).unwrap(), legacy_bytes_before);
        assert_eq!(Graph::load_from_path(&legacy_path).unwrap(), graph_a);
        assert_eq!(
            fs::read_to_string(root_dir.join("notes.txt")).unwrap(),
            "keep"
        );
        assert_eq!(
            fs::read_to_string(root_dir.join("graph.backup.json")).unwrap(),
            "keep"
        );
        assert_eq!(
            fs::read_to_string(root_dir.join("canvases").join("unrelated.json")).unwrap(),
            "keep"
        );

        // Deleting the active last-positioned tab activates the previous one.
        book.delete_canvas(c.id).unwrap();
        assert!(!c_path.exists());
        assert_eq!(book.active_id(), a_id);
        assert_eq!(book.canvases(), &[book.canvases()[0].clone()]);
        assert_eq!(book.actions(), std::slice::from_ref(&action_a));
        let reopened = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(reopened.active_id(), a_id);
        assert_eq!(reopened.actions(), std::slice::from_ref(&action_a));

        // Last canvas cannot be deleted; state and files remain identical.
        let mut book = reopened;
        let meta_before = fs::read(metadata_path(&book)).unwrap();
        let error = book.delete_canvas(a_id).unwrap_err();
        assert!(format!("{error:#}").contains("last canvas"));
        assert_eq!(book.canvases().len(), 1);
        assert_eq!(book.active_id(), a_id);
        assert_eq!(fs::read(&legacy_path).unwrap(), legacy_bytes_before);
        assert!(legacy_path.exists());
        assert_eq!(fs::read(metadata_path(&book)).unwrap(), meta_before);
        assert!(book.delete_canvas(Uuid::new_v4()).is_err());
        assert_eq!(book.canvases().len(), 1);

        // Deleting the active legacy canvas retires graph.json permanently; a
        // new canvas never reuses that path, and surviving paths stay unchanged.
        let d = book.create_canvas("D").unwrap();
        let d_path = book.canvas_path(d.id).unwrap();
        save_graph(&d_path, &graph_with_function("D").0);
        let action_d = book.pin_action(d.id, None, "D workflow").unwrap();
        assert_eq!(book.active_id(), a_id);
        book.delete_canvas(a_id).unwrap();
        assert!(
            !legacy_path.exists(),
            "legacy canvas file is removed with its canvas"
        );
        assert_eq!(book.active_id(), d.id);
        assert_eq!(book.canvases(), std::slice::from_ref(&d));
        assert_eq!(book.actions(), std::slice::from_ref(&action_d));
        assert_eq!(book.canvas_path(d.id).unwrap(), d_path);
        assert!(d_path.exists());

        let e = book.create_canvas("E").unwrap();
        let e_path = book.canvas_path(e.id).unwrap();
        assert_eq!(e_path, book.canvases_dir.join(format!("{}.json", e.id)));
        assert!(!legacy_path.exists());
        assert_eq!(book.canvases(), &[d.clone(), e.clone()]);

        // Even if an unrelated file reappears at the legacy path, valid metadata
        // stays authoritative and leaves it untouched (no mixed/extra tab).
        fs::write(&legacy_path, b"unrelated legacy-looking file").unwrap();
        let reopened = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(reopened.canvases(), &[d.clone(), e.clone()]);
        assert_eq!(reopened.active_id(), d.id);
        assert_eq!(
            fs::read(&legacy_path).unwrap(),
            b"unrelated legacy-looking file"
        );
        assert_eq!(reopened.canvas_path(d.id).unwrap(), d_path);
        assert_eq!(reopened.canvas_path(e.id).unwrap(), e_path);
        assert_eq!(reopened.actions(), &[action_d]);
        assert!(root_dir.join("notes.txt").exists());
    }

    #[test]
    fn malformed_metadata_is_reported_and_never_overwritten() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let mut book = CanvasBook::open(&store, ws).unwrap();
        let first = book.active_id();
        let (graph, function) = graph_with_function("Valid");
        save_graph(&book.active_path(), &graph);
        let second = book.create_canvas("Second").unwrap();
        book.pin_action(first, Some(function), "Run").unwrap();
        let meta_path = metadata_path(&book);
        let valid_bytes = fs::read(&meta_path).unwrap();
        let valid_value: serde_json::Value = serde_json::from_slice(&valid_bytes).unwrap();
        let graph_files_before = all_files(book.book_path.parent().unwrap());

        let mut variants: Vec<(&str, Vec<u8>)> = Vec::new();
        variants.push(("truncated", br#"{"version":1,"canvases":["#.to_vec()));

        let mut value = valid_value.clone();
        value["extra"] = serde_json::json!(true);
        variants.push(("unknown top field", serde_json::to_vec(&value).unwrap()));

        let mut value = valid_value.clone();
        value["version"] = serde_json::json!(2);
        variants.push(("wrong version", serde_json::to_vec(&value).unwrap()));

        let mut value = valid_value.clone();
        value["canvases"] = serde_json::json!([]);
        variants.push(("empty canvas list", serde_json::to_vec(&value).unwrap()));

        let mut value = valid_value.clone();
        value["active"] = serde_json::json!(Uuid::new_v4().to_string());
        variants.push(("active not listed", serde_json::to_vec(&value).unwrap()));

        let mut value = valid_value.clone();
        let duplicate_id = value["canvases"][0].clone();
        value["canvases"].as_array_mut().unwrap().push(duplicate_id);
        variants.push(("duplicate canvas id", serde_json::to_vec(&value).unwrap()));

        let mut value = valid_value.clone();
        let mut duplicate_name = value["canvases"][0].clone();
        duplicate_name["id"] = serde_json::json!(Uuid::new_v4().to_string());
        duplicate_name["legacy"] = serde_json::json!(false);
        duplicate_name["name"] = serde_json::json!("canvas 1");
        value["canvases"]
            .as_array_mut()
            .unwrap()
            .push(duplicate_name);
        variants.push(("duplicate canvas name", serde_json::to_vec(&value).unwrap()));

        let mut value = valid_value.clone();
        value["canvases"][0]["legacy"] = serde_json::json!(true);
        value["canvases"][1]["legacy"] = serde_json::json!(true);
        variants.push(("two legacy slots", serde_json::to_vec(&value).unwrap()));

        let mut value = valid_value.clone();
        value["canvases"][1]["extra"] = serde_json::json!(1);
        variants.push(("unknown canvas field", serde_json::to_vec(&value).unwrap()));

        let mut value = valid_value.clone();
        value["canvases"][1]["name"] = serde_json::json!("../escape");
        variants.push(("path canvas name", serde_json::to_vec(&value).unwrap()));

        let mut value = valid_value.clone();
        value["actions"][0]["canvas_id"] = serde_json::json!(Uuid::new_v4().to_string());
        variants.push(("action missing canvas", serde_json::to_vec(&value).unwrap()));

        let mut value = valid_value.clone();
        value["actions"][0]["command"] = serde_json::json!("rm -rf /");
        variants.push(("unknown action field", serde_json::to_vec(&value).unwrap()));

        let mut value = valid_value.clone();
        let mut dup_action = value["actions"][0].clone();
        dup_action["name"] = serde_json::json!("Other name");
        value["actions"].as_array_mut().unwrap().push(dup_action);
        variants.push(("duplicate action id", serde_json::to_vec(&value).unwrap()));

        let mut value = valid_value.clone();
        let mut second_action = value["actions"][0].clone();
        second_action["id"] = serde_json::json!(Uuid::new_v4().to_string());
        second_action["name"] = serde_json::json!("RUN");
        value["actions"].as_array_mut().unwrap().push(second_action);
        variants.push(("duplicate action name", serde_json::to_vec(&value).unwrap()));

        let mut value = valid_value.clone();
        value["actions"][0]["node_id"] = serde_json::json!(Uuid::nil().to_string());
        variants.push(("nil action node id", serde_json::to_vec(&value).unwrap()));

        for (label, bytes) in variants {
            fs::write(&meta_path, &bytes).unwrap();
            let result = CanvasBook::open(&store, ws);
            assert!(result.is_err(), "{label} should be rejected");
            assert_eq!(
                fs::read(&meta_path).unwrap(),
                bytes,
                "{label} must not overwrite metadata"
            );
            assert_eq!(
                all_files(book.book_path.parent().unwrap()),
                graph_files_before,
                "{label} must not touch graph files"
            );
        }

        // Restore the exact valid metadata: the original book opens again.
        fs::write(&meta_path, &valid_bytes).unwrap();
        let reopened = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(reopened.canvases(), book.canvases());
        assert_eq!(reopened.actions(), book.actions());
        assert_eq!(reopened.active_id(), first);
        assert_eq!(
            reopened.canvas_path(second.id).unwrap(),
            book.canvas_path(second.id).unwrap()
        );

        // A metadata path that is a directory is an error, not replaced.
        fs::remove_file(&meta_path).unwrap();
        fs::create_dir(&meta_path).unwrap();
        assert!(CanvasBook::open(&store, ws).is_err());
        assert!(meta_path.is_dir());
    }

    #[test]
    fn names_cannot_traverse_and_never_affect_paths() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let mut book = CanvasBook::open(&store, ws).unwrap();
        let first = book.active_id();
        let second = book.create_canvas("Second").unwrap();
        let first_path = book.active_path();
        let second_path = book.canvas_path(second.id).unwrap();

        let meta_before = fs::read(metadata_path(&book)).unwrap();
        for bad in [
            "",
            "   ",
            ".",
            "..",
            "../escape",
            "a/b",
            "a\\b",
            "line\nbreak",
            "tab\tname",
            "nul\0name",
        ] {
            assert!(
                book.create_canvas(bad).is_err(),
                "create should reject {bad:?}"
            );
            assert!(
                book.rename_canvas(second.id, bad).is_err(),
                "rename should reject {bad:?}"
            );
        }
        let too_long = "x".repeat(MAX_CANVAS_NAME_CHARS + 1);
        assert!(book.create_canvas(&too_long).is_err());
        assert!(book.rename_canvas(second.id, &too_long).is_err());

        // Case-insensitive canvas-name collisions are rejected for create/rename.
        assert!(book.create_canvas("second").is_err());
        assert!(book.rename_canvas(second.id, "canvas 1").is_err());
        assert!(book.rename_canvas(first, "Second").is_err());
        assert!(book.rename_canvas(second.id, "Second").is_ok());
        assert_eq!(fs::read(metadata_path(&book)).unwrap(), meta_before);
        assert_eq!(book.canvases()[0].name, "Canvas 1");
        assert_eq!(book.canvases()[1].name, "Second");

        // Path traversal attempts via names never create files outside the book
        // directory and never change the immutable graph paths.
        assert!(
            !book
                .book_path
                .parent()
                .unwrap()
                .join("escape.json")
                .exists()
        );
        assert!(!book.book_path.parent().unwrap().join("escape").exists());
        assert_eq!(book.canvas_path(first).unwrap(), first_path);
        assert_eq!(book.canvas_path(second.id).unwrap(), second_path);
        assert!(second_path.starts_with(book.canvases_dir.clone()));
        let file_name = second_path.file_name().unwrap().to_str().unwrap();
        assert_eq!(file_name, format!("{}.json", second.id));
        assert!(!file_name.contains("Second"));

        // Renaming never moves or rewrites graph files.
        let bytes = fs::read(&second_path).unwrap();
        book.rename_canvas(second.id, "A completely different display name")
            .unwrap();
        assert_eq!(book.canvas_path(second.id).unwrap(), second_path);
        assert_eq!(fs::read(&second_path).unwrap(), bytes);

        // Trimmed display names round-trip; duplicates never collide.
        let third = book.create_canvas("  Trimmed  ").unwrap();
        assert_eq!(third.name, "Trimmed");
        let duplicated = book.duplicate_canvas(second.id).unwrap();
        assert!(
            !book
                .canvases()
                .iter()
                .any(|c| c.id != duplicated.id && c.name == duplicated.name)
        );
        let reopened = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(reopened.canvases(), book.canvases());
    }

    #[test]
    fn workspaces_are_isolated_and_aliases_share_one_book() {
        let data = tempdir().unwrap();
        let ws_a = tempdir().unwrap();
        let ws_b = tempdir().unwrap();
        let store = Store::open_at(data.path()).unwrap();

        let mut a = CanvasBook::open(&store, ws_a.path()).unwrap();
        let mut b = CanvasBook::open(&store, ws_b.path()).unwrap();
        assert_ne!(a.active_path(), b.active_path());
        assert_ne!(a.active_id(), b.active_id());
        assert_eq!(a.canvases()[0].name, "Canvas 1");
        assert_eq!(b.canvases()[0].name, "Canvas 1");

        let (graph_a, _) = graph_with_function("Workspace A");
        let (graph_b, _) = graph_with_function("Workspace B");
        save_graph(&a.active_path(), &graph_a);
        save_graph(&b.active_path(), &graph_b);
        let b_legacy_bytes = fs::read(b.active_path()).unwrap();

        // Same canvas/action names are allowed in different workspaces.
        let a_second = a.create_canvas("Shared").unwrap();
        let b_second = b.create_canvas("Shared").unwrap();
        assert_ne!(
            a.canvas_path(a_second.id).unwrap(),
            b.canvas_path(b_second.id).unwrap()
        );
        let a_action = a.pin_action(a.active_id(), None, "Shared action").unwrap();
        let b_action = b.pin_action(b.active_id(), None, "Shared action").unwrap();
        assert_ne!(a_action.id, b_action.id);

        // Mutating A leaves B's metadata, graphs and pins untouched.
        let b_meta_path = metadata_path(&b);
        let b_meta_before = fs::read(&b_meta_path).unwrap();
        a.rename_canvas(a_second.id, "Only A").unwrap();
        a.select_canvas(a_second.id).unwrap();
        a.unpin_action(a_action.id).unwrap();
        a.delete_canvas(a.active_id()).unwrap();
        assert_eq!(fs::read(&b_meta_path).unwrap(), b_meta_before);
        let b_reopened = CanvasBook::open(&store, ws_b.path()).unwrap();
        assert_eq!(b_reopened.canvases(), b.canvases());
        assert_eq!(b_reopened.active_id(), b.active_id());
        assert_eq!(b_reopened.actions(), std::slice::from_ref(&b_action));
        assert_eq!(fs::read(b.active_path()).unwrap(), b_legacy_bytes);
        assert_eq!(Graph::load_from_path(b.active_path()).unwrap(), graph_b);
        assert_eq!(
            Graph::load_from_path(b.canvas_path(b_second.id).unwrap()).unwrap(),
            Graph::new()
        );

        // A's own state is still valid and independent.
        let a_reopened = CanvasBook::open(&store, ws_a.path()).unwrap();
        assert_eq!(a_reopened.canvases().len(), 1);
        assert_eq!(a_reopened.canvases()[0].name, "Canvas 1");
        assert!(a_reopened.actions().is_empty());
        assert_eq!(
            Graph::load_from_path(a_reopened.active_path()).unwrap(),
            graph_a
        );

        // A different spelling of the same workspace shares the same book.
        let a_alias = ws_a.path().join(".");
        let mut alias_book = CanvasBook::open(&store, &a_alias).unwrap();
        assert_eq!(alias_book.canvases(), a_reopened.canvases());
        assert_eq!(alias_book.active_path(), a_reopened.active_path());
        let alias_canvas = alias_book.create_canvas("Via alias").unwrap();
        let check = CanvasBook::open(&store, ws_a.path()).unwrap();
        assert_eq!(check.canvases().last().unwrap(), &alias_canvas);

        // Workspace folder contents are untouched; store holds both workspaces.
        assert!(ws_a.path().read_dir().unwrap().next().is_none());
        assert!(ws_b.path().read_dir().unwrap().next().is_none());
        assert!(
            a.active_path()
                .starts_with(store.root().join(WORKSPACES_DIR))
        );
        assert!(
            b.active_path()
                .starts_with(store.root().join(WORKSPACES_DIR))
        );
        // No cross-workspace action resolution or deletion.
        assert!(alias_book.resolve_action(b_action.id).is_err());
        assert!(alias_book.unpin_action(b_action.id).is_err());
    }

    #[cfg(unix)]
    struct DirModeGuard {
        path: PathBuf,
        mode: u32,
    }

    #[cfg(unix)]
    impl Drop for DirModeGuard {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.mode));
        }
    }

    #[cfg(unix)]
    fn lock_dir(dir: &Path) -> Option<DirModeGuard> {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(dir).unwrap().permissions().mode() & 0o777;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o500)).unwrap();
        let probe = dir.join(".permission-probe");
        if fs::write(&probe, b"probe").is_ok() {
            let _ = fs::remove_file(&probe);
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(mode));
            return None;
        }
        Some(DirModeGuard {
            path: dir.to_path_buf(),
            mode,
        })
    }

    #[cfg(unix)]
    #[test]
    fn failed_metadata_commits_leave_state_files_and_cleanup_intact() {
        use std::os::unix::fs::PermissionsExt;

        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let mut book = CanvasBook::open(&store, ws).unwrap();
        let first_id = book.active_id();
        let (graph, function) = graph_with_function("Stable");
        save_graph(&book.active_path(), &graph);
        let second = book.create_canvas("Second").unwrap();
        let second_path = book.canvas_path(second.id).unwrap();
        let action = book
            .pin_action(first_id, Some(function), "Run stable")
            .unwrap();

        let book_dir = book.book_path.parent().unwrap().to_path_buf();
        assert_eq!(
            fs::metadata(&book.book_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&book_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&book.canvases_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&second_path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let meta_before = fs::read(metadata_path(&book)).unwrap();
        let files_before = files_under(&book_dir);
        let canvases_before = book.canvases().to_vec();
        let actions_before = book.actions().to_vec();
        let active_before = book.active_id();

        let Some(guard) = lock_dir(&book_dir) else {
            return; // running with privileges that bypass directory permissions
        };
        // Nothing can write metadata while the workspace directory is read-only.
        assert!(book.select_canvas(second.id).is_err());
        assert!(book.rename_canvas(second.id, "Renamed").is_err());
        assert!(book.create_canvas("Blocked").is_err());
        assert!(book.duplicate_canvas(first_id).is_err());
        assert!(book.pin_action(first_id, None, "Blocked action").is_err());
        assert!(book.unpin_action(action.id).is_err());
        assert!(book.set_action_build(action.id, true).is_err());
        assert!(book.delete_canvas(second.id).is_err());

        // In-memory state, metadata bytes and all graph files are unchanged;
        // newly created/duplicated graph files were cleaned up.
        assert_eq!(book.canvases(), canvases_before.as_slice());
        assert_eq!(book.actions(), actions_before.as_slice());
        assert_eq!(book.active_id(), active_before);
        assert_eq!(fs::read(metadata_path(&book)).unwrap(), meta_before);
        assert_eq!(files_under(&book_dir), files_before);
        assert_eq!(Graph::load_from_path(&second_path).unwrap(), Graph::new());
        assert_eq!(
            Graph::load_from_path(book.canvas_path(first_id).unwrap()).unwrap(),
            graph
        );
        drop(guard);

        // Once writable again the same book commits normally.
        book.select_canvas(second.id).unwrap();
        assert_eq!(book.active_id(), second.id);
        let reopened = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(reopened.active_id(), second.id);
        assert_eq!(reopened.actions(), actions_before.as_slice());
    }

    #[cfg(unix)]
    #[test]
    fn failed_initial_commit_preserves_legacy_graph_and_recovers_on_next_open() {
        use std::os::unix::fs::PermissionsExt;

        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let legacy = store.graph_path(ws).unwrap();
        let (graph, _) = graph_with_function("Legacy");
        save_graph(&legacy, &graph);
        let legacy_bytes = fs::read(&legacy).unwrap();
        let book_dir = legacy.parent().unwrap().to_path_buf();
        let meta_path = book_dir.join(BOOK_FILE);

        let Some(guard) = lock_dir(&book_dir) else {
            return;
        };
        let error = CanvasBook::open(&store, ws).unwrap_err();
        assert!(format!("{error:#}").contains("create canvas metadata"));
        assert_eq!(fs::read(&legacy).unwrap(), legacy_bytes);
        assert!(!meta_path.exists());
        assert!(
            all_files(&book_dir)
                .iter()
                .all(|path| path.extension().and_then(|ext| ext.to_str()) != Some("tmp"))
        );
        drop(guard);

        let book = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(book.canvases().len(), 1);
        assert_eq!(book.active_path(), legacy);
        assert_eq!(fs::read(&legacy).unwrap(), legacy_bytes);
        assert_eq!(fs::read(&meta_path).unwrap().first(), Some(&b'{'));
        let _ = fs::metadata(&meta_path).unwrap().permissions().mode();
    }

    #[test]
    fn action_build_defaults_to_ask_when_omitted_in_metadata() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let mut book = CanvasBook::open(&store, ws).unwrap();
        let canvas = book.active_id();
        let (graph, function) = graph_with_function("Pin");
        save_graph(&book.active_path(), &graph);
        let action = book.pin_action(canvas, Some(function), "Ask pin").unwrap();
        let meta_path = metadata_path(&book);
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
        value["actions"][0].as_object_mut().unwrap().remove("build");
        let bytes = serde_json::to_vec(&value).unwrap();
        fs::write(&meta_path, &bytes).unwrap();

        let reopened = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(reopened.actions().len(), 1);
        assert_eq!(reopened.actions()[0].id, action.id);
        assert!(
            !reopened.actions()[0].build,
            "missing build flag must mean Ask"
        );
        assert_eq!(reopened.actions()[0].node_id, Some(function));
    }

    #[test]
    fn metadata_directory_sync_warning_keeps_new_canvas_and_graph() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let mut book = CanvasBook::open(&store, ws).unwrap();
        let first_id = book.active_id();
        let (graph, _) = graph_with_function("Stable");
        save_graph(&book.active_path(), &graph);

        // Let the new canvas graph's directory sync succeed, then fail the
        // metadata file's parent-directory sync after its rename committed.
        crate::disk::fail_dir_sync_after(1);
        let error = book.create_canvas("Committed").unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("syncing directory"), "{message}");

        // The metadata now references the new canvas, so neither the graph
        // file nor the in-memory book may be rolled back or deleted.
        assert_eq!(book.canvases().len(), 2);
        let new_id = book.canvases()[1].id;
        let new_path = book.canvas_path(new_id).unwrap();
        assert!(new_path.exists(), "metadata-referenced graph was deleted");
        assert_eq!(Graph::load_from_path(&new_path).unwrap(), Graph::new());
        assert_eq!(
            Graph::load_from_path(book.canvas_path(first_id).unwrap()).unwrap(),
            graph
        );

        let reopened = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(reopened.canvases(), book.canvases());
        assert!(
            all_files(book.book_path.parent().unwrap())
                .iter()
                .all(|path| path.extension().and_then(|ext| ext.to_str()) != Some("tmp"))
        );
    }

    #[test]
    fn simultaneous_books_reject_stale_mutations_with_reload_guidance() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let mut a = CanvasBook::open(&store, ws).unwrap();
        let mut b = CanvasBook::open(&store, ws).unwrap();
        let book_dir = a.book_path.parent().unwrap().to_path_buf();

        let from_a = a.create_canvas("From A").unwrap();
        let from_a_path = a.canvas_path(from_a.id).unwrap();
        assert!(from_a_path.exists());
        let files_after_a = files_under(&book_dir);

        let error = b.create_canvas("From B").unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("reload") || message.contains("reopen"),
            "{message}"
        );
        assert!(message.contains("changed on disk"), "{message}");
        assert_eq!(
            b.canvases().len(),
            1,
            "stale book memory must stay unchanged"
        );
        assert_eq!(
            files_under(&book_dir),
            files_after_a,
            "a rejected stale create must not leave an orphan graph"
        );

        let reopened = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(reopened.canvases().len(), 2);
        assert_eq!(reopened.canvases()[1], from_a);

        // Pins from a stale handle are rejected without touching metadata.
        let mut c = CanvasBook::open(&store, ws).unwrap();
        let mut d = CanvasBook::open(&store, ws).unwrap();
        let (graph, _) = graph_with_function("Pin source");
        save_graph(&c.active_path(), &graph);
        let pinned = c.pin_action(c.active_id(), None, "From C").unwrap();
        let meta_after_c = fs::read(metadata_path(&c)).unwrap();
        let error = d.pin_action(d.active_id(), None, "From D").unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("reload") || message.contains("reopen"),
            "{message}"
        );
        assert_eq!(fs::read(metadata_path(&c)).unwrap(), meta_after_c);
        let reopened = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(reopened.actions(), &[pinned]);
    }

    #[test]
    fn stale_book_cannot_run_with_a_stale_build_flag() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let mut author = CanvasBook::open(&store, ws).unwrap();
        let (graph, _) = graph_with_function("Build target");
        save_graph(&author.active_path(), &graph);
        let action = author
            .pin_build_action(author.active_id(), None, "Authorized build")
            .unwrap();
        assert!(action.build);

        let mut runner = CanvasBook::open(&store, ws).unwrap();
        assert!(runner.action(action.id).unwrap().build);
        // The authoring handle revokes Build after the runner opened.
        author.set_action_build(action.id, false).unwrap();
        let error = runner.resolve_action(action.id).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("reload") || message.contains("reopen"),
            "{message}"
        );
        assert!(message.contains("changed on disk"), "{message}");
        // A stale build-mode toggle is rejected too.
        assert!(runner.set_action_build(action.id, true).is_err());
        assert!(author.set_action_build(action.id, true).is_ok());

        let fresh = CanvasBook::open(&store, ws).unwrap();
        let (resolved, resolved_graph) = fresh.resolve_action(action.id).unwrap();
        assert!(resolved.build);
        assert_eq!(resolved_graph, graph);
        assert_eq!(
            fs::read(metadata_path(&fresh)).unwrap(),
            fs::read(metadata_path(&author)).unwrap()
        );
    }

    #[test]
    fn simultaneous_opens_serialize_fresh_initialization_and_upgrade() {
        use std::sync::{Arc, Barrier};

        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let legacy = store.graph_path(ws).unwrap();
        let (graph, _) = graph_with_function("Legacy");
        save_graph(&legacy, &graph);
        let original = fs::read(&legacy).unwrap();

        let barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let store = store.clone();
            let ws = ws.to_path_buf();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                CanvasBook::open(&store, &ws)
            }));
        }
        let mut books = Vec::new();
        for handle in handles {
            books.push(handle.join().unwrap().unwrap());
        }
        let first = &books[0];
        for book in &books[1..] {
            assert_eq!(book.canvases(), first.canvases());
            assert_eq!(book.active_id(), first.active_id());
            assert_eq!(book.active_path(), legacy);
        }
        assert_eq!(fs::read(&legacy).unwrap(), original);
        let reopened = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(reopened.canvases(), first.canvases());
    }

    #[test]
    fn legacy_slot_must_be_first_when_present() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let mut book = CanvasBook::open(&store, ws).unwrap();
        book.create_canvas("Second").unwrap();
        let meta_path = metadata_path(&book);
        let valid_bytes = fs::read(&meta_path).unwrap();
        let mut value: serde_json::Value = serde_json::from_slice(&valid_bytes).unwrap();
        value["canvases"][0]["legacy"] = serde_json::json!(false);
        value["canvases"][1]["legacy"] = serde_json::json!(true);
        let misplaced = serde_json::to_vec(&value).unwrap();
        fs::write(&meta_path, &misplaced).unwrap();

        let error = CanvasBook::open(&store, ws).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("legacy"), "{message}");
        assert!(message.contains("first"), "{message}");
        assert_eq!(fs::read(&meta_path).unwrap(), misplaced);
    }

    #[test]
    fn corrupt_non_legacy_graph_is_reported_without_being_repaired() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let mut book = CanvasBook::open(&store, ws).unwrap();
        let second = book.create_canvas("Second").unwrap();
        let second_path = book.canvas_path(second.id).unwrap();
        let corrupt = br#"{"version":1,"nodes":["#;
        fs::write(&second_path, corrupt).unwrap();
        let meta_before = fs::read(metadata_path(&book)).unwrap();

        let mut reopened = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(fs::read(&second_path).unwrap(), corrupt);
        assert_eq!(fs::read(metadata_path(&reopened)).unwrap(), meta_before);
        let error = reopened.duplicate_canvas(second.id).unwrap_err();
        assert!(
            format!("{error:#}").contains("couldn't be loaded"),
            "{error:#}"
        );
        assert_eq!(fs::read(&second_path).unwrap(), corrupt);
        let error = reopened
            .pin_action(second.id, None, "Corrupt pin")
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("couldn't be loaded"),
            "{error:#}"
        );
        assert_eq!(fs::read(&second_path).unwrap(), corrupt);
        assert_eq!(fs::read(metadata_path(&reopened)).unwrap(), meta_before);
        assert!(reopened.actions().is_empty());
    }

    #[cfg(unix)]
    fn remove_any(path: &Path) {
        if let Ok(meta) = fs::symlink_metadata(path) {
            if meta.file_type().is_dir() {
                fs::remove_dir_all(path).unwrap();
            } else {
                fs::remove_file(path).unwrap();
            }
        }
    }

    #[cfg(unix)]
    fn create_non_regular(
        path: &Path,
        kind: &str,
        external: &Path,
    ) -> Option<std::os::unix::net::UnixListener> {
        use std::os::unix::fs::symlink;
        match kind {
            "symlink" => {
                symlink(external, path).unwrap();
                None
            }
            "broken symlink" => {
                symlink(external.with_file_name("missing-external.json"), path).unwrap();
                None
            }
            "directory" => {
                fs::create_dir(path).unwrap();
                None
            }
            "fifo" => {
                let status = std::process::Command::new("mkfifo")
                    .arg(path)
                    .status()
                    .expect("mkfifo should run");
                assert!(status.success(), "mkfifo failed");
                None
            }
            "socket" => Some(std::os::unix::net::UnixListener::bind(path).unwrap()),
            other => panic!("unknown non-regular kind {other}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_regular_canvas_slots_are_rejected_before_repair_and_loading() {
        // Keep the canonical data root and workspace slug very short so the
        // UUID canvas-slot path fits macOS's 104-byte sun_path (including NUL),
        // and avoid tempfile's long default TMPDIR (/var/folders/... on macOS).
        let data = tempfile::Builder::new()
            .prefix("a")
            .tempdir_in("/tmp")
            .unwrap();
        let workspace_root = tempfile::Builder::new()
            .prefix("w")
            .tempdir_in("/tmp")
            .unwrap();
        let ws = workspace_root.path().join("w");
        fs::create_dir(&ws).unwrap();
        let store = Store::open_at(data.path()).unwrap();
        let mut book = CanvasBook::open(&store, &ws).unwrap();
        let legacy = book.active_path();
        let (graph, _) = graph_with_function("Legacy");
        save_graph(&legacy, &graph);
        let second = book.create_canvas("Second").unwrap();
        let third = book.create_canvas("Third").unwrap();
        let second_path = book.canvas_path(second.id).unwrap();
        let third_path = book.canvas_path(third.id).unwrap();
        assert!(
            second_path.as_os_str().len() <= 103,
            "socket test path must fit macOS sun_path (got {} bytes): {}",
            second_path.as_os_str().len(),
            second_path.display()
        );
        let meta_before = fs::read(metadata_path(&book)).unwrap();
        let external_dir = tempfile::Builder::new()
            .prefix("e")
            .tempdir_in("/tmp")
            .unwrap();
        let external_graph = external_dir.path().join("external.json");
        save_graph(&external_graph, &graph);
        let external_bytes = fs::read(&external_graph).unwrap();

        for kind in ["symlink", "broken symlink", "directory", "fifo", "socket"] {
            remove_any(&legacy);
            let listener = create_non_regular(&legacy, kind, &external_graph);
            let error = CanvasBook::open(&store, &ws).unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains("non-regular"), "{kind}: {message}");
            assert_eq!(fs::read(metadata_path(&book)).unwrap(), meta_before);
            assert_eq!(fs::read(&external_graph).unwrap(), external_bytes);
            drop(listener);
            remove_any(&legacy);
        }
        save_graph(&legacy, &graph);

        for kind in ["symlink", "broken symlink", "directory", "fifo", "socket"] {
            remove_any(&second_path);
            let listener = create_non_regular(&second_path, kind, &external_graph);
            let error = CanvasBook::open(&store, &ws).unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains("non-regular"), "{kind}: {message}");
            assert_eq!(fs::read(metadata_path(&book)).unwrap(), meta_before);
            assert_eq!(fs::read(&external_graph).unwrap(), external_bytes);
            drop(listener);
            remove_any(&second_path);
        }

        // A missing non-legacy slot plus an invalid slot must not partially
        // repair the missing one before rejecting the invalid slot.
        remove_any(&second_path);
        fs::remove_file(&third_path).unwrap();
        let _listener = create_non_regular(&second_path, "broken symlink", &external_graph);
        let error = CanvasBook::open(&store, &ws).unwrap_err();
        assert!(format!("{error:#}").contains("non-regular"), "{error:#}");
        assert!(!third_path.exists(), "repair ran before slot validation");
        assert_eq!(fs::read(metadata_path(&book)).unwrap(), meta_before);
        remove_any(&second_path);
        let repaired = CanvasBook::open(&store, &ws).unwrap();
        assert_eq!(
            Graph::load_from_path(repaired.canvas_path(second.id).unwrap()).unwrap(),
            Graph::new()
        );
        assert_eq!(
            Graph::load_from_path(repaired.canvas_path(third.id).unwrap()).unwrap(),
            Graph::new()
        );
    }

    #[cfg(unix)]
    #[test]
    fn metadata_and_canvas_directory_symlinks_are_never_followed() {
        use std::os::unix::fs::symlink;

        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let mut book = CanvasBook::open(&store, ws).unwrap();
        let second = book.create_canvas("Second").unwrap();
        let second_path = book.canvas_path(second.id).unwrap();
        let (graph, _) = graph_with_function("Live");
        save_graph(&second_path, &graph);
        let action = book.pin_action(second.id, None, "Live pin").unwrap();
        let meta_bytes = fs::read(metadata_path(&book)).unwrap();
        let meta_path = metadata_path(&book);

        let external_dir = tempdir().unwrap();
        let external_meta = external_dir.path().join("external-canvases.json");
        fs::write(&external_meta, b"external metadata").unwrap();
        fs::remove_file(&meta_path).unwrap();
        symlink(&external_meta, &meta_path).unwrap();
        let error = CanvasBook::open(&store, ws).unwrap_err();
        assert!(format!("{error:#}").contains("symlink"), "{error:#}");
        assert_eq!(fs::read(&external_meta).unwrap(), b"external metadata");
        assert!(book.select_canvas(second.id).is_err());
        assert_eq!(fs::read(&external_meta).unwrap(), b"external metadata");
        fs::remove_file(&meta_path).unwrap();
        fs::write(&meta_path, &meta_bytes).unwrap();

        let moved_canvases = external_dir.path().join("moved-canvases");
        fs::rename(&book.canvases_dir, &moved_canvases).unwrap();
        symlink(&moved_canvases, &book.canvases_dir).unwrap();
        let error = CanvasBook::open(&store, ws).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("symlink") || message.contains("non-directory"),
            "{message}"
        );
        assert_eq!(fs::read(metadata_path(&book)).unwrap(), meta_bytes);
        let graph_bytes = fs::read(moved_canvases.join(format!("{}.json", second.id))).unwrap();
        assert!(book.create_canvas("Blocked").is_err());
        assert!(book.pin_action(second.id, None, "Blocked pin").is_err());
        assert!(book.duplicate_canvas(second.id).is_err());
        assert!(book.resolve_action(action.id).is_err());
        assert!(book.delete_canvas(second.id).is_err());
        assert!(book.select_canvas(second.id).is_err());
        assert_eq!(
            fs::read(moved_canvases.join(format!("{}.json", second.id))).unwrap(),
            graph_bytes
        );
        assert_eq!(fs::read(metadata_path(&book)).unwrap(), meta_bytes);

        fs::remove_file(&book.canvases_dir).unwrap();
        fs::rename(&moved_canvases, &book.canvases_dir).unwrap();
        let reopened = CanvasBook::open(&store, ws).unwrap();
        let (resolved, live) = reopened.resolve_action(action.id).unwrap();
        assert_eq!(resolved, action);
        assert_eq!(live, graph);
    }

    #[cfg(unix)]
    #[test]
    fn legacy_upgrade_rejects_symlinks_and_non_regular_graphs_without_metadata() {
        use std::os::unix::fs::symlink;

        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let legacy = store.graph_path(ws).unwrap();
        let external_dir = tempdir().unwrap();
        let external_graph = external_dir.path().join("external.json");
        let (graph, _) = graph_with_function("External");
        save_graph(&external_graph, &graph);
        let external_bytes = fs::read(&external_graph).unwrap();

        symlink(&external_graph, &legacy).unwrap();
        let error = CanvasBook::open(&store, ws).unwrap_err();
        assert!(format!("{error:#}").contains("symlink"), "{error:#}");
        assert!(!metadata_path_for(&store, ws).exists());
        assert_eq!(fs::read(&external_graph).unwrap(), external_bytes);
        remove_any(&legacy);

        fs::create_dir(&legacy).unwrap();
        let error = CanvasBook::open(&store, ws).unwrap_err();
        assert!(format!("{error:#}").contains("directory"), "{error:#}");
        assert!(!metadata_path_for(&store, ws).exists());
        remove_any(&legacy);

        let missing = external_dir.path().join("missing.json");
        symlink(&missing, &legacy).unwrap();
        assert!(CanvasBook::open(&store, ws).is_err());
        assert!(!metadata_path_for(&store, ws).exists());
        remove_any(&legacy);

        // A genuinely missing legacy graph still initializes a fresh book.
        let book = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(book.canvases().len(), 1);
        assert!(!legacy.exists());
    }

    #[test]
    fn independent_handles_reject_stale_commits_and_deleted_canvas_resurrection() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let mut a = CanvasBook::open(&store, ws).unwrap();
        let second = a.create_canvas("Second").unwrap();
        let second_path = a.canvas_path(second.id).unwrap();

        // Materialize an initial graph and open two independent handles from
        // separate CanvasBook instances that both saw that exact revision.
        let initial = graph_with_function("Initial").0;
        let initial_json = initial.to_json().unwrap();
        a.open_canvas_graph(second.id)
            .unwrap()
            .handle
            .commit(initial_json.as_bytes())
            .unwrap();
        let b = CanvasBook::open(&store, ws).unwrap();
        let handle_a = a.open_canvas_graph(second.id).unwrap().handle;
        let handle_b = b.open_canvas_graph(second.id).unwrap().handle;
        assert_eq!(
            handle_a.expected_revision(),
            GraphRevision::from_bytes(initial_json.as_bytes())
        );

        let from_a = graph_with_function("From A").0;
        let from_a_json = from_a.to_json().unwrap();
        assert!(matches!(
            handle_a.commit(from_a_json.as_bytes()).unwrap(),
            GraphCommit::Committed { .. }
        ));
        assert_eq!(fs::read(&second_path).unwrap(), from_a_json.as_bytes());

        let from_b = graph_with_function("From B stale").0;
        let from_b_json = from_b.to_json().unwrap();
        let error = handle_b
            .commit(from_b_json.as_bytes())
            .expect_err("stale handle must not overwrite A's newer graph");
        assert!(error.is_conflict(), "{error}");
        assert_eq!(fs::read(&second_path).unwrap(), from_a_json.as_bytes());
        assert_eq!(
            handle_b.expected_revision(),
            GraphRevision::from_bytes(initial_json.as_bytes()),
            "a conflict must not advance the stale handle's expected revision"
        );

        // Reopening the workspace sees A's committed revision and can commit.
        let reopened = CanvasBook::open(&store, ws).unwrap();
        let fresh_handle = reopened.open_canvas_graph(second.id).unwrap().handle;
        let after_reopen = graph_with_function("After reopen").0;
        let after_reopen_json = after_reopen.to_json().unwrap();
        fresh_handle
            .commit(after_reopen_json.as_bytes())
            .expect("reopened handle must commit against the current revision");
        assert_eq!(
            fs::read(&second_path).unwrap(),
            after_reopen_json.as_bytes()
        );

        // A separate workspace with its own book is unaffected by A's state.
        let other_ws = tempdir().unwrap();
        let other_book = CanvasBook::open(&store, other_ws.path()).unwrap();
        let other_handle = other_book
            .open_canvas_graph(other_book.active_id())
            .unwrap()
            .handle;
        let other_graph = graph_with_function("Other workspace").0;
        other_handle
            .commit(other_graph.to_json().unwrap().as_bytes())
            .expect("separate workspace commits must remain allowed");

        // A book whose recorded graph revision is stale cannot delete a newer
        // graph written by another instance either.
        let stale_delete_error = a
            .delete_canvas_with_report(second.id)
            .expect_err("stale canvas book must not delete a newer graph");
        assert!(
            format!("{stale_delete_error:#}").contains("changed on disk"),
            "{stale_delete_error:#}"
        );
        assert!(second_path.exists());

        // A stale handle cannot resurrect a canvas deleted by another handle.
        // Open a book/handle that still has the canvas membership snapshot while
        // a fresh book deletes it.
        let b_for_delete = CanvasBook::open(&store, ws).unwrap();
        let stale_handle = b_for_delete.open_canvas_graph(second.id).unwrap().handle;
        let mut deleter = CanvasBook::open(&store, ws).unwrap();
        let report = deleter.delete_canvas_with_report(second.id).unwrap();
        assert_eq!(report.durability_warning, None);
        assert!(!second_path.exists());
        let resurrect = graph_with_function("Resurrected").0;
        let error = stale_handle
            .commit(resurrect.to_json().unwrap().as_bytes())
            .expect_err("deleted canvas must reject stale commits");
        assert!(error.is_conflict(), "{error}");
        assert!(
            !second_path.exists(),
            "stale commit must not recreate the deleted canvas file"
        );
        let reopened = CanvasBook::open(&store, ws).unwrap();
        assert!(reopened.canvases().iter().all(|c| c.id != second.id));
    }

    #[test]
    fn graph_commit_post_rename_sync_failure_is_verified_and_advances_revision() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let book = CanvasBook::open(&store, ws).unwrap();
        let handle = book.open_canvas_graph(book.active_id()).unwrap().handle;
        let first = graph_with_function("Committed then warning").0;
        let first_json = first.to_json().unwrap();

        crate::disk::fail_dir_sync_after(0);
        let outcome = handle
            .commit(first_json.as_bytes())
            .expect("post-rename directory sync failure must preserve committed outcome");
        let GraphCommit::CommittedWithWarning { revision, warning } = outcome else {
            panic!("expected committed-with-warning outcome");
        };
        assert_eq!(revision, GraphRevision::from_bytes(first_json.as_bytes()));
        assert!(
            warning.contains("synchronized") || warning.contains("syncing directory"),
            "{warning}"
        );
        assert_eq!(fs::read(handle.path()).unwrap(), first_json.as_bytes());
        assert_eq!(handle.expected_revision(), revision);

        let second = graph_with_function("Next durable save").0;
        let second_json = second.to_json().unwrap();
        handle
            .commit(second_json.as_bytes())
            .expect("next commit must use the advanced revision and succeed");
        assert_eq!(fs::read(handle.path()).unwrap(), second_json.as_bytes());
    }

    #[test]
    fn delete_canvas_unlink_sync_failure_reflects_committed_state_with_warning() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let mut book = CanvasBook::open(&store, ws).unwrap();
        let second = book.create_canvas("Second").unwrap();
        let second_path = book.canvas_path(second.id).unwrap();

        // Metadata commit's directory sync succeeds, then the directory sync
        // after unlinking the canvas graph fails.
        crate::disk::fail_dir_sync_after(1);
        let report = book
            .delete_canvas_with_report(second.id)
            .expect("unlink already committed; warning is returned as a report");
        let warning = report
            .durability_warning
            .expect("post-unlink directory sync failure must warn");
        assert!(
            warning.contains("deleted") && warning.contains("syncing directory"),
            "{warning}"
        );
        assert!(!second_path.exists());
        assert!(book.canvas_path(second.id).is_err());
        assert!(book.canvases().iter().all(|c| c.id != second.id));

        let reopened = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(reopened.canvases(), book.canvases());
        assert!(reopened.canvases().iter().all(|c| c.id != second.id));

        // The compatibility wrapper reports the same warning as an error while
        // keeping the committed state in memory.
        let third = book.create_canvas("Third").unwrap();
        let third_path = book.canvas_path(third.id).unwrap();
        crate::disk::fail_dir_sync_after(1);
        let error = book.delete_canvas(third.id).unwrap_err();
        assert!(
            format!("{error:#}").contains("durability warning"),
            "{error:#}"
        );
        assert!(!third_path.exists());
        assert!(book.canvas_path(third.id).is_err());
    }

    #[test]
    fn checked_graph_save_preserves_post_rename_warning_and_verifies_exact_bytes() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("copy.json");
        fs::write(&target, b"old").unwrap();
        let bytes = b"{\"exact\":true}\n";

        crate::disk::fail_dir_sync_after(0);
        let report = write_graph_file_checked(&target, bytes)
            .expect("rename succeeded, so a directory-sync failure is a warning");
        let warning = report
            .durability_warning
            .expect("durability warning must be preserved");
        assert!(
            warning.contains("synchronized") || warning.contains("syncing directory"),
            "{warning}"
        );
        assert_eq!(fs::read(&target).unwrap(), bytes);

        // A pre-rename failure stays uncommitted and leaves the old file alone.
        let blocked = dir.path().join("blocked");
        fs::create_dir_all(blocked.join("child")).unwrap();
        let error = write_graph_file_checked(&blocked, bytes).unwrap_err();
        assert!(!error.committed, "{error}");
        assert!(blocked.join("child").is_dir());
        assert_eq!(fs::read(&target).unwrap(), bytes);
    }

    #[test]
    fn cross_process_worker_helper() {
        if std::env::var("AERO_CANVAS_PROCESS_WORKER").as_deref() != Ok("1") {
            return;
        }
        let data = std::env::var("AERO_CANVAS_PROCESS_DATA").unwrap();
        let ws = std::env::var("AERO_CANVAS_PROCESS_WORKSPACE").unwrap();
        let ready = PathBuf::from(std::env::var("AERO_CANVAS_PROCESS_READY").unwrap());
        let go = PathBuf::from(std::env::var("AERO_CANVAS_PROCESS_GO").unwrap());
        let result = PathBuf::from(std::env::var("AERO_CANVAS_PROCESS_RESULT").unwrap());
        let store = Store::open_at(&data).unwrap();
        let book = CanvasBook::open(&store, Path::new(&ws)).unwrap();
        let handle = book.open_canvas_graph(book.active_id()).unwrap().handle;
        fs::write(&ready, b"ready").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !go.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(go.exists(), "parent did not release child process");
        let child_graph = graph_with_function("Child stale").0;
        let child_json = child_graph.to_json().unwrap();
        let report = match handle.commit(child_json.as_bytes()) {
            Ok(outcome) => format!("ok:{outcome:?}"),
            Err(error) => format!("err:{error:?}"),
        };
        fs::write(&result, report).unwrap();
    }

    #[test]
    fn stale_instance_in_another_process_cannot_overwrite_committed_graph() {
        use std::process::Command;

        let (_data, workspace, store) = setup();
        let ws = workspace.path().to_path_buf();
        let data_dir = store.root().to_path_buf();
        let book = CanvasBook::open(&store, ws.as_path()).unwrap();
        let parent_handle = book.open_canvas_graph(book.active_id()).unwrap().handle;
        let initial = graph_with_function("Parent initial").0;
        let initial_json = initial.to_json().unwrap();
        parent_handle
            .commit(initial_json.as_bytes())
            .expect("seed parent graph");

        let sync_dir = tempdir().unwrap();
        let ready = sync_dir.path().join("ready");
        let go = sync_dir.path().join("go");
        let result = sync_dir.path().join("result");
        let exe = std::env::current_exe().unwrap();
        let mut child = Command::new(exe)
            .args([
                "--exact",
                "canvases::tests::cross_process_worker_helper",
                "--nocapture",
            ])
            .env("AERO_CANVAS_PROCESS_WORKER", "1")
            .env("AERO_CANVAS_PROCESS_DATA", &data_dir)
            .env("AERO_CANVAS_PROCESS_WORKSPACE", &ws)
            .env("AERO_CANVAS_PROCESS_READY", &ready)
            .env("AERO_CANVAS_PROCESS_GO", &go)
            .env("AERO_CANVAS_PROCESS_RESULT", &result)
            .spawn()
            .expect("spawn independent aero test process");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !ready.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(ready.exists(), "child process did not open the workspace");

        let parent_next = graph_with_function("Parent newer").0;
        let parent_next_json = parent_next.to_json().unwrap();
        parent_handle
            .commit(parent_next_json.as_bytes())
            .expect("parent commit must win before child commit");
        fs::write(&go, b"go").unwrap();

        while !result.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            result.exists(),
            "child process did not report commit result"
        );
        let status = child.wait().expect("wait for child process");
        assert!(status.success(), "child process failed: {status}");
        let child_report = fs::read_to_string(&result).unwrap();
        assert!(
            child_report.starts_with("err:Conflict"),
            "child commit must be rejected as a conflict: {child_report}"
        );
        assert_eq!(
            fs::read(parent_handle.path()).unwrap(),
            parent_next_json.as_bytes(),
            "child process must not overwrite the parent's newer graph"
        );
    }

    #[test]
    fn committed_select_warning_reports_committed_selection_and_next_autosave() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let mut book = CanvasBook::open(&store, ws).unwrap();
        let first = book.active_id();
        let second = book.create_canvas("Second").unwrap();
        let second_path = book.canvas_path(second.id).unwrap();

        crate::disk::fail_dir_sync_after(0);
        let report = book.select_canvas_with_report(second.id).unwrap();
        let warning = report.warning().expect("select warning must be reported");
        assert!(warning.contains("syncing"), "{warning}");
        assert_eq!(book.active_id(), second.id);
        assert_eq!(book.active_path(), second_path);
        let reopened = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(reopened.active_id(), second.id);
        assert_eq!(reopened.active_path(), second_path);
        assert_ne!(first, second.id);

        let handle = reopened.open_canvas_graph(second.id).unwrap().handle;
        let next = graph_with_function("Next after select warning").0;
        let next_json = next.to_json().unwrap();
        let outcome = handle.commit(next_json.as_bytes()).unwrap();
        assert!(
            matches!(outcome, GraphCommit::Committed { .. }),
            "{outcome:?}"
        );
        assert_eq!(fs::read(&second_path).unwrap(), next_json.as_bytes());
        assert_eq!(Graph::load_from_path(&second_path).unwrap(), next);

        // The compatibility wrapper still reports the warning as an error,
        // while the committed state remains authoritative.
        let third = book.create_canvas("Third").unwrap();
        crate::disk::fail_dir_sync_after(0);
        let error = book.select_canvas(third.id).unwrap_err();
        assert!(format!("{error:#}").contains("syncing"), "{error:#}");
        assert_eq!(book.active_id(), third.id);
    }

    #[test]
    fn create_and_duplicate_committed_warnings_keep_valid_files_and_state() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let mut book = CanvasBook::open(&store, ws).unwrap();
        let first = book.active_id();
        let (graph, _) = graph_with_function("Source");
        save_graph(&book.active_path(), &graph);
        let source_bytes = fs::read(book.canvas_path(first).unwrap()).unwrap();

        // Metadata directory-sync failure after the blank graph committed.
        crate::disk::fail_dir_sync_after(1);
        let report = book.create_canvas_with_report("Second").unwrap();
        assert!(report.warning().unwrap().contains("syncing"));
        let second_id = report.canvas.id;
        let second_path = book.canvas_path(second_id).unwrap();
        assert_eq!(Graph::load_from_path(&second_path).unwrap(), Graph::new());
        assert_eq!(book.canvases().len(), 2);

        // New graph directory-sync failure still proceeds to commit metadata.
        crate::disk::fail_dir_sync_after(0);
        let report = book.create_canvas_with_report("Third").unwrap();
        assert!(report.warning().unwrap().contains("syncing"));
        assert_eq!(book.canvases().len(), 3);
        let third_path = book.canvas_path(report.canvas.id).unwrap();
        assert_eq!(Graph::load_from_path(&third_path).unwrap(), Graph::new());
        let third_handle = book.open_canvas_graph(report.canvas.id).unwrap().handle;
        let next_after_create = graph_with_function("Autosave after create warning").0;
        let next_after_create_json = next_after_create.to_json().unwrap();
        assert!(matches!(
            third_handle
                .commit(next_after_create_json.as_bytes())
                .unwrap(),
            GraphCommit::Committed { .. }
        ));
        assert_eq!(
            fs::read(&third_path).unwrap(),
            next_after_create_json.as_bytes()
        );
        let reopened = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(reopened.canvases(), book.canvases());

        // Duplicate graph write warning: keep the copy and metadata.
        crate::disk::fail_dir_sync_after(0);
        let duplicate = book.duplicate_canvas_with_report(first).unwrap();
        let warning = duplicate.warning().expect("duplicate warning");
        assert!(warning.contains("syncing"), "{warning}");
        assert_eq!(duplicate.canvas.name, "Canvas 1 copy");
        let copy_path = book.canvas_path(duplicate.canvas.id).unwrap();
        assert_eq!(Graph::load_from_path(&copy_path).unwrap(), graph);
        assert_eq!(
            fs::read(book.canvas_path(first).unwrap()).unwrap(),
            source_bytes
        );

        // Duplicate metadata warning: copy file and state remain committed.
        crate::disk::fail_dir_sync_after(1);
        let duplicate2 = book.duplicate_canvas_with_report(first).unwrap();
        assert!(duplicate2.warning().unwrap().contains("syncing"));
        let copy2_path = book.canvas_path(duplicate2.canvas.id).unwrap();
        assert!(copy2_path.exists());
        assert_eq!(Graph::load_from_path(&copy2_path).unwrap(), graph);
        assert_eq!(
            fs::read(book.canvas_path(first).unwrap()).unwrap(),
            source_bytes
        );
        let copy_handle = book.open_canvas_graph(duplicate2.canvas.id).unwrap().handle;
        let next_after_duplicate = graph_with_function("Autosave after duplicate warning").0;
        let next_after_duplicate_json = next_after_duplicate.to_json().unwrap();
        assert!(matches!(
            copy_handle
                .commit(next_after_duplicate_json.as_bytes())
                .unwrap(),
            GraphCommit::Committed { .. }
        ));
        assert_eq!(
            fs::read(&copy2_path).unwrap(),
            next_after_duplicate_json.as_bytes()
        );
        assert_eq!(
            fs::read(book.canvas_path(first).unwrap()).unwrap(),
            source_bytes
        );
        let reopened = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(reopened.canvases(), book.canvases());
        assert_eq!(reopened.canvases().len(), 5);
        assert!(
            all_files(book.book_path.parent().unwrap())
                .iter()
                .all(|path| path.extension().and_then(|ext| ext.to_str()) != Some("tmp"))
        );
    }

    #[test]
    fn rename_and_action_committed_warnings_report_committed_state() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let mut book = CanvasBook::open(&store, ws).unwrap();
        let canvas_id = book.active_id();
        let (graph, _) = graph_with_function("Pin source");
        save_graph(&book.active_path(), &graph);

        crate::disk::fail_dir_sync_after(0);
        let report = book
            .rename_canvas_with_report(canvas_id, "Renamed despite warning")
            .unwrap();
        assert!(report.warning().unwrap().contains("syncing"));
        assert_eq!(book.active().name, "Renamed despite warning");
        let reopened = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(reopened.active().name, "Renamed despite warning");

        crate::disk::fail_dir_sync_after(0);
        let report = book
            .pin_action_with_report(canvas_id, None, "Pinned with warning")
            .unwrap();
        assert!(report.warning().unwrap().contains("syncing"));
        let action = report.action;
        assert!(!action.build);
        assert_eq!(book.action(action.id), Some(&action));
        let reopened = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(reopened.action(action.id), Some(&action));

        crate::disk::fail_dir_sync_after(0);
        let report = book.unpin_action_with_report(action.id).unwrap();
        assert!(report.warning().unwrap().contains("syncing"));
        assert!(book.action(action.id).is_none());
        let reopened = CanvasBook::open(&store, ws).unwrap();
        assert!(reopened.action(action.id).is_none());

        let pinned = book
            .pin_action_with_report(canvas_id, None, "Build pin")
            .unwrap();
        crate::disk::fail_dir_sync_after(0);
        let report = book
            .set_action_build_with_report(pinned.action.id, true)
            .unwrap();
        assert!(report.warning().unwrap().contains("syncing"));
        assert!(report.action.build);
        assert!(book.action(pinned.action.id).unwrap().build);
        let reopened = CanvasBook::open(&store, ws).unwrap();
        assert!(reopened.action(pinned.action.id).unwrap().build);
    }

    #[test]
    fn sparse_oversized_inactive_slot_does_not_obscure_active_work() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let mut book = CanvasBook::open(&store, ws).unwrap();
        let first = book.active_id();
        let (graph, _) = graph_with_function("Active survives");
        save_graph(&book.active_path(), &graph);
        let second = book.create_canvas("Huge inactive").unwrap();
        let huge_path = book.canvas_path(second.id).unwrap();
        let huge_len = MAX_GRAPH_FILE_BYTES as u64 + 1;
        let file = fs::OpenOptions::new().write(true).open(&huge_path).unwrap();
        file.set_len(huge_len).unwrap();
        drop(file);

        // Opening the book must still succeed despite the damaged inactive
        // slot, leaving it untouched and keeping the active canvas usable.
        let mut reopened = CanvasBook::open(&store, ws).unwrap();
        assert_eq!(reopened.active_id(), first);
        assert_eq!(reopened.canvases().len(), 2);
        let active = reopened.open_canvas_graph(first).unwrap();
        assert_eq!(active.graph, Some(graph));
        let error = reopened.open_canvas_graph(second.id).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("invalid graph JSON"), "{message}");
        assert!(
            message.contains("exceeding the 134217728 byte graph file limit"),
            "{message}"
        );
        let revision_error = read_graph_revision(&huge_path).unwrap_err();
        assert!(
            format!("{revision_error:#}").contains("134217728"),
            "{revision_error:#}"
        );
        assert_eq!(fs::metadata(&huge_path).unwrap().len(), huge_len);

        // Unrelated mutations still work while the inactive slot is damaged.
        let third = reopened.create_canvas("Third").unwrap();
        assert_eq!(reopened.canvases().len(), 3);
        assert!(reopened.canvas_path(third.id).unwrap().exists());
        assert_eq!(fs::metadata(&huge_path).unwrap().len(), huge_len);
    }

    #[test]
    fn oversized_metadata_reads_and_writes_are_bounded_and_never_overwrite() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let mut book = CanvasBook::open(&store, ws).unwrap();
        let first = book.active_id();
        let second = book.create_canvas("Second").unwrap();
        let meta_path = metadata_path(&book);
        let valid_bytes = fs::read(&meta_path).unwrap();

        // Writes larger than the metadata cap are rejected before touching the
        // existing file, even through the private writer used by all commits.
        let too_big = vec![b' '; MAX_METADATA_BYTES + 1];
        let error = write_book_bytes(&meta_path, &too_big).unwrap_err();
        assert!(!error.committed());
        assert!(format!("{error:#}").contains("metadata limit"));
        assert_eq!(fs::read(&meta_path).unwrap(), valid_bytes);

        // Sparse oversized metadata is rejected from its length before any
        // allocation or parsing, leaves existing book memory unchanged, and
        // remains byte-length untouched.
        let oversized_len = MAX_METADATA_BYTES as u64 + 1;
        let file = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&meta_path)
            .unwrap();
        file.set_len(oversized_len).unwrap();
        drop(file);
        let error = book.select_canvas_with_report(second.id).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("exceeding") && message.contains("limit"),
            "{message}"
        );
        assert_eq!(book.active_id(), first);
        assert_eq!(fs::metadata(&meta_path).unwrap().len(), oversized_len);

        let error = CanvasBook::open(&store, ws).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("canvas metadata"), "{message}");
        assert!(message.contains("limit"), "{message}");
        assert_eq!(fs::metadata(&meta_path).unwrap().len(), oversized_len);
    }

    #[test]
    fn metadata_entry_counts_are_bounded() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let book = CanvasBook::open(&store, ws).unwrap();
        let meta_path = metadata_path(&book);
        let active = book.active_id();

        let too_many_canvases = BookFile {
            version: BOOK_VERSION,
            canvases: (0..=MAX_BOOK_CANVASES)
                .map(|index| CanvasRecord {
                    id: Uuid::new_v4(),
                    name: format!("Canvas {index}"),
                    legacy: false,
                })
                .collect(),
            active,
            actions: Vec::new(),
        };
        let bytes = serde_json::to_vec(&too_many_canvases).unwrap();
        assert!(bytes.len() < MAX_METADATA_BYTES);
        fs::write(&meta_path, &bytes).unwrap();
        let error = CanvasBook::open(&store, ws).unwrap_err();
        assert!(format!("{error:#}").contains("canvas limit"), "{error:#}");
        assert_eq!(fs::read(&meta_path).unwrap(), bytes);

        let too_many_actions = BookFile {
            version: BOOK_VERSION,
            canvases: vec![CanvasRecord {
                id: active,
                name: "Canvas 1".to_string(),
                legacy: true,
            }],
            active,
            actions: (0..=MAX_BOOK_ACTIONS)
                .map(|_| SavedAction {
                    id: Uuid::new_v4(),
                    canvas_id: active,
                    node_id: None,
                    name: "Action".to_string(),
                    build: false,
                })
                .collect(),
        };
        let bytes = serde_json::to_vec(&too_many_actions).unwrap();
        assert!(bytes.len() < MAX_METADATA_BYTES);
        fs::write(&meta_path, &bytes).unwrap();
        let error = CanvasBook::open(&store, ws).unwrap_err();
        assert!(format!("{error:#}").contains("action limit"), "{error:#}");
        assert_eq!(fs::read(&meta_path).unwrap(), bytes);
    }

    #[cfg(unix)]
    #[test]
    fn revision_reads_reject_symlinks_and_directories() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let external = dir.path().join("external.json");
        fs::write(&external, b"{}").unwrap();
        let link = dir.path().join("slot.json");
        symlink(&external, &link).unwrap();
        let error = read_graph_revision(&link).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("non-regular"), "{message}");
        assert!(message.contains("symlink"), "{message}");
        assert_eq!(fs::read(&external).unwrap(), b"{}");

        let directory = dir.path().join("directory.json");
        fs::create_dir(&directory).unwrap();
        let error = read_graph_revision(&directory).unwrap_err();
        assert!(format!("{error:#}").contains("directory"), "{error:#}");
    }
}
