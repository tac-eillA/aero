//! Bridge between the application shell and `crate::store`.
//!
//! All durable data (settings, conversations, workspace memory, graph slot) lives
//! in the private store directory. The only app-owned file is a small list of
//! recently used workspace folders used by the workspace switcher.

use std::fs::{self, OpenOptions};
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aero::canvases::{
    CanvasGraph, GraphCommit, GraphCommitError, GraphCommitSnapshot, GraphRevision,
    read_graph_revision,
};
pub use aero::canvases::{GraphSaveError, GraphSaveReport, write_graph_file_checked};
use anyhow::{Context as _, Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::agent::{LocalConfig, Model, Source};
use crate::disk;
use crate::store::{ConversationSummary, Settings, Store};

const RECENTS_FILE: &str = "recent-workspaces.json";
const MAX_RECENTS: usize = 8;
/// Upper bound for the small convenience recents JSON file. The file is read
/// with a bounded `take` before JSON allocation.
const MAX_RECENTS_FILE_BYTES: u64 = 128 * 1024;
/// Maximum accepted size of one graph JSON slot (128 MiB), matching the graph
/// domain and canvas-slot limit. Local-draft reads and writes are bounded by
/// this value before allocation or replacement.
pub const MAX_GRAPH_FILE_BYTES: usize = 128 * 1024 * 1024;

#[cfg(all(unix, any(target_os = "linux", target_os = "android")))]
const LOCAL_O_NOFOLLOW_FLAG: i32 = 0o400000;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
const LOCAL_O_NOFOLLOW_FLAG: i32 = 0x0100;

#[cfg(all(unix, any(target_os = "linux", target_os = "android")))]
const LOCAL_O_NONBLOCK_FLAG: i32 = 0o4000;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
const LOCAL_O_NONBLOCK_FLAG: i32 = 0x0004;

pub fn source_key(source: &Source) -> &'static str {
    match source {
        Source::Local => "local",
        Source::OpenCode => "opencode",
        Source::OpenAI => "openai",
        Source::Pi => "pi",
    }
}

pub fn source_from_key(key: &str) -> Option<Source> {
    match key.trim().to_ascii_lowercase().as_str() {
        "local" => Some(Source::Local),
        "opencode" | "open-code" => Some(Source::OpenCode),
        "openai" | "open-ai" => Some(Source::OpenAI),
        "pi" => Some(Source::Pi),
        _ => None,
    }
}

/// The model used before the user has persisted a choice. Pi's own configured
/// default is preferred on first launch; the picker can be opened to choose a
/// specific model or another source.
pub fn first_launch_model() -> Model {
    Model {
        source: Source::Pi,
        id: String::new(),
        label: String::new(),
    }
}

/// Restore the persisted model selection. Returns `None` when settings have no
/// recognisable selection yet (first launch or an unknown source id).
pub fn model_from_settings(settings: &Settings) -> Option<Model> {
    let source = source_from_key(&settings.source)?;
    let id = settings.model.trim();
    if id.is_empty() && !matches!(source, Source::Pi) {
        // A source without a model id is only meaningful for Pi's default.
        return None;
    }
    let label = if id.is_empty() {
        String::new()
    } else {
        id.to_string()
    };
    Some(Model {
        source,
        id: id.to_string(),
        label,
    })
}

pub fn local_from_settings(settings: &Settings) -> LocalConfig {
    LocalConfig {
        base_url: if settings.base_url.trim().is_empty() {
            crate::store::DEFAULT_BASE_URL.to_string()
        } else {
            settings.base_url.clone()
        },
        key_env: settings.api_key_env.clone().unwrap_or_default(),
    }
}

/// Persist the selected model, local endpoint settings and last workspace.
/// `guidance` is carried through untouched from the previously loaded settings.
pub fn save_preferences(
    store: &Store,
    model: &Model,
    local: &LocalConfig,
    workspace: Option<&Path>,
    guidance: Option<&str>,
) -> Result<()> {
    let settings = Settings {
        last_workspace: workspace.map(Path::to_path_buf),
        source: source_key(&model.source).to_string(),
        model: model.id.clone(),
        base_url: local.base_url.trim().to_string(),
        api_key_env: {
            let name = local.key_env.trim();
            if name.is_empty() {
                None
            } else {
                Some(name.to_string())
            }
        },
        guidance: guidance.map(str::to_string),
    };
    store.save_settings(&settings)
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct RecentsFile {
    #[serde(default)]
    paths: Vec<PathBuf>,
}

/// Read the managed recents file only if it is a regular file within the
/// small size bound; symlinks, directories, FIFOs/devices and oversized files
/// are rejected before any unbounded allocation.
fn read_recents_file(path: &Path) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_RECENTS_FILE_BYTES {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let opened = file.metadata().ok()?;
    if !opened.is_file() || opened.len() > MAX_RECENTS_FILE_BYTES {
        return None;
    }
    let capacity = usize::try_from(opened.len().min(MAX_RECENTS_FILE_BYTES)).ok()?;
    let mut bytes = Vec::with_capacity(capacity);
    let mut limited = file.take(MAX_RECENTS_FILE_BYTES + 1);
    limited.read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_RECENTS_FILE_BYTES {
        return None;
    }
    Some(bytes)
}

/// Best-effort load of the recent workspace list. Missing or unreadable files
/// simply yield an empty list; this is convenience state, not user content.
pub fn load_recents(store: &Store) -> Vec<PathBuf> {
    let path = store.root().join(RECENTS_FILE);
    let Some(bytes) = read_recents_file(&path) else {
        return Vec::new();
    };
    let Ok(file) = serde_json::from_slice::<RecentsFile>(&bytes) else {
        return Vec::new();
    };
    let mut seen = Vec::new();
    for raw_path in file.paths {
        if raw_path.as_os_str().is_empty() {
            continue;
        }
        let path = disk::normalize_loaded_path(&raw_path);
        if !path.as_os_str().is_empty() && !seen.contains(&path) {
            seen.push(path);
        }
    }
    seen
}

/// Best-effort save of the recent workspace list.
pub fn save_recents(store: &Store, paths: &[PathBuf]) {
    let file = RecentsFile {
        paths: paths.iter().take(MAX_RECENTS).cloned().collect(),
    };
    let path = store.root().join(RECENTS_FILE);
    let Ok(json) = serde_json::to_vec_pretty(&file) else {
        return;
    };
    if disk::atomic_write(&path, &json).is_ok() {
        // Best-effort cleanup of the legacy fixed temporary filename left by
        // older versions; new writes always use a unique sibling temp file.
        let _ = fs::remove_file(store.root().join(format!("{RECENTS_FILE}.tmp")));
    }
}

/// Add a workspace to the front of `recents`, deduplicating and capping the list.
pub fn remember_workspace(recents: &mut Vec<PathBuf>, workspace: &Path) {
    recents.retain(|path| path != workspace);
    recents.insert(0, workspace.to_path_buf());
    recents.truncate(MAX_RECENTS);
}

/// Return a path if it is an existing directory (canonicalized), otherwise a
/// friendly error suitable for a banner.
pub fn validate_workspace_folder(path: &Path) -> Result<PathBuf> {
    let canonical = disk::canonicalize(path)
        .with_context(|| format!("The folder “{}” could not be opened.", path.display()))?;
    if !canonical.is_dir() {
        anyhow::bail!("“{}” is not a folder.", canonical.display());
    }
    Ok(canonical)
}

/// Folder name for display, falling back to the full path for roots.
pub fn workspace_display_name(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| path.display().to_string())
}

/// Default name for a newly created chat, avoiding collisions with `existing`.
pub fn next_chat_name(existing: &[ConversationSummary]) -> String {
    for number in 1..=9999 {
        let candidate = format!("Chat {number}");
        if !existing.iter().any(|chat| chat.name == candidate) {
            return candidate;
        }
    }
    format!("Chat {}", existing.len() + 1)
}

/// Make `base` unique among `existing` conversation names and safe to store.
pub fn unique_conversation_name(base: &str, existing: &[ConversationSummary]) -> String {
    let base = clean_chat_name(base, 60);
    if !existing.iter().any(|chat| chat.name == base) {
        return base;
    }
    for number in 2..=9999 {
        let candidate = format!("{base} {number}");
        if !existing.iter().any(|chat| chat.name == candidate) {
            return candidate;
        }
    }
    base
}

/// Trim control characters, collapse obviously bad whitespace and cap length.
pub fn clean_chat_name(name: &str, max_chars: usize) -> String {
    let cleaned: String = name
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let mut out: String = cleaned.trim().chars().take(max_chars).collect();
    while out.ends_with(' ') {
        out.pop();
    }
    if out.is_empty() {
        out.push_str("Chat");
    }
    out
}

// ---------------------------------------------------------------------------
// Debounced graph autosave with a strict single-flight commit gate
// ---------------------------------------------------------------------------

/// Outcome of a background autosave attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitOutcome {
    /// The new contents were atomically moved into place and the folder was
    /// synchronized.
    Committed,
    /// The new contents were moved into place and verified byte-for-byte, but
    /// the post-rename directory sync failed; the save may not survive a crash
    /// or power loss.
    CommittedWithWarning(String),
    /// A newer version was requested while this write was in flight; the stale
    /// temporary file was discarded without touching the destination.
    Superseded,
    /// Another workspace instance changed or deleted the target since this
    /// document was opened. Nothing was written and local edits are preserved.
    Conflict(String),
}

fn verify_saved_bytes(path: &Path, expected: &[u8], what: &str) -> std::result::Result<(), String> {
    let actual = read_bounded_regular_bytes(path, what, MAX_GRAPH_FILE_BYTES)
        .map_err(|error| format!("{what} at {} could not be read ({error:#})", path.display()))?
        .ok_or_else(|| {
            format!(
                "{what} at {} could not be read (file is missing)",
                path.display()
            )
        })?;
    if actual != expected {
        return Err(format!(
            "{what} at {} does not contain the exact expected bytes",
            path.display()
        ));
    }
    Ok(())
}

/// Open a regular file for a bounded local read. Missing paths yield `None`;
/// symlinks, directories, FIFOs and other non-regular entries are refused
/// before opening so they can never block or be followed.
fn open_regular_local_file(path: &Path, what: &str) -> Result<Option<(fs::File, fs::Metadata)>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(meta) => anyhow::bail!(
            "{what} at {} is not a regular file (found {}); refusing to use it",
            path.display(),
            if meta.file_type().is_symlink() {
                "a symlink"
            } else if meta.file_type().is_dir() {
                "a directory"
            } else {
                "a non-regular entry"
            }
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("inspect {what} {}", path.display()));
        }
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(LOCAL_O_NOFOLLOW_FLAG | LOCAL_O_NONBLOCK_FLAG);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("open {what} {}", path.display()));
        }
    };
    let metadata = file
        .metadata()
        .with_context(|| format!("inspect {what} {}", path.display()))?;
    if !metadata.file_type().is_file() {
        anyhow::bail!(
            "{what} at {} is not a regular file; refusing to use it",
            path.display()
        );
    }
    Ok(Some((file, metadata)))
}

/// Read a regular local file up to `max_bytes`. Metadata is checked before
/// allocation and `take(max_bytes + 1)` rejects growth past the limit; an
/// oversized file is left untouched.
fn read_bounded_regular_bytes(
    path: &Path,
    what: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>> {
    let Some((file, metadata)) = open_regular_local_file(path, what)? else {
        return Ok(None);
    };
    if metadata.len() > max_bytes as u64 {
        anyhow::bail!(
            "{what} at {} is {} bytes, exceeding the {max_bytes} byte graph file limit; the file was left untouched",
            path.display(),
            metadata.len()
        );
    }
    let capacity = usize::try_from(metadata.len().min(max_bytes as u64)).unwrap_or(0);
    let mut bytes = Vec::with_capacity(capacity);
    let mut limited = file.take(max_bytes as u64 + 1);
    limited
        .read_to_end(&mut bytes)
        .with_context(|| format!("read {what} {}", path.display()))?;
    if bytes.len() > max_bytes {
        anyhow::bail!(
            "{what} at {} grew beyond the {max_bytes} byte graph file limit while reading; the file was left untouched",
            path.display()
        );
    }
    Ok(Some(bytes))
}

fn ensure_graph_save_size(path: &Path, bytes: &[u8]) -> Result<()> {
    if bytes.len() > MAX_GRAPH_FILE_BYTES {
        anyhow::bail!(
            "cannot save graph to {}: graph JSON is {} bytes, exceeding the {MAX_GRAPH_FILE_BYTES} byte graph file limit; nothing was written",
            path.display(),
            bytes.len()
        );
    }
    Ok(())
}

const LOCAL_LOCK_RETRY: Duration = Duration::from_millis(10);
const LOCAL_LOCK_TIMEOUT: Duration = Duration::from_secs(2);

fn lock_local_file(path: &Path) -> Result<fs::File> {
    if let Some(parent) = path.parent() {
        disk::create_private_dir_all(parent)
            .with_context(|| format!("create directory {}", parent.display()))?;
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => anyhow::bail!(
            "local draft lock path {} is not a regular file",
            path.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("inspect local draft lock {}", path.display()));
        }
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(path)
        .with_context(|| format!("open local draft lock {}", path.display()))?;
    let deadline = Instant::now() + LOCAL_LOCK_TIMEOUT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    anyhow::bail!(
                        "timed out waiting for local draft lock {}; another operation is in progress",
                        path.display()
                    );
                }
                std::thread::sleep(LOCAL_LOCK_RETRY);
            }
            Err(fs::TryLockError::Error(error)) => {
                return Err(error).with_context(|| format!("lock local draft {}", path.display()));
            }
        }
    }
}

#[derive(Clone, Debug)]
struct LocalDraftState {
    expected: GraphRevision,
    generation: u64,
}

type LocalDraftAuthority = Arc<Mutex<LocalDraftState>>;

#[derive(Clone, Debug)]
struct LocalDraftSnapshot {
    expected: GraphRevision,
    generation: u64,
}

/// Result of comparing a local draft file with a frozen exact revision while
/// holding the local-draft cross-process lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalDraftLookup {
    Match {
        bytes: Vec<u8>,
        revision: GraphRevision,
    },
    Missing,
    Changed {
        revision: GraphRevision,
    },
}

/// Lock file used for cross-process local draft reads, commits and cleanup.
pub fn local_draft_lock_path(path: &Path) -> PathBuf {
    path.parent()
        .map(|parent| parent.join(".local-draft.lock"))
        .unwrap_or_else(|| PathBuf::from(".local-draft.lock"))
}

fn read_regular_graph_bytes(path: &Path) -> Result<Option<(Vec<u8>, GraphRevision)>> {
    let Some(bytes) = read_bounded_regular_bytes(path, "the local draft", MAX_GRAPH_FILE_BYTES)?
    else {
        return Ok(None);
    };
    let revision = GraphRevision::from_bytes(&bytes);
    Ok(Some((bytes, revision)))
}

/// Read the exact local draft bytes/revision under the local-draft lock.
pub fn read_local_draft_snapshot(path: &Path) -> Result<Option<(Vec<u8>, GraphRevision)>> {
    let _lock = lock_local_file(&local_draft_lock_path(path))?;
    read_regular_graph_bytes(path)
}

/// Read the local draft only if its locked revision still equals `expected`.
/// A newer draft written by another window/process is reported as `Changed`
/// and never returned as if it were the frozen snapshot.
pub fn read_local_draft_if_revision(
    path: &Path,
    expected: &GraphRevision,
) -> Result<LocalDraftLookup> {
    let _lock = lock_local_file(&local_draft_lock_path(path))?;
    let Some((bytes, revision)) = read_regular_graph_bytes(path)? else {
        return Ok(LocalDraftLookup::Missing);
    };
    if &revision != expected {
        return Ok(LocalDraftLookup::Changed { revision });
    }
    Ok(LocalDraftLookup::Match { bytes, revision })
}

/// Remove a carried local draft only while its locked bytes still match the
/// exact revision that was carried. Any newer draft is preserved untouched.
pub fn remove_local_draft_if_revision(path: &Path, expected: &GraphRevision) -> Result<bool> {
    if expected.is_missing() {
        return Ok(false);
    }
    let _lock = lock_local_file(&local_draft_lock_path(path))?;
    let Some((_bytes, current)) = read_regular_graph_bytes(path)? else {
        return Ok(false);
    };
    if &current != expected {
        return Ok(false);
    }
    match fs::remove_file(path) {
        Ok(()) => {
            if let Some(parent) = path.parent() {
                let _ = disk::sync_dir(parent);
            }
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("remove local draft {}", path.display())),
    }
}

enum LocalWriteResult {
    Committed(GraphRevision),
    CommittedWithWarning(String, GraphRevision),
    Conflict(String),
    Unverified(String),
}

fn commit_local_prepared(
    path: &Path,
    lock_path: &Path,
    state: &LocalDraftAuthority,
    required: Option<&LocalDraftSnapshot>,
    prepared: disk::PreparedWrite,
    bytes: &[u8],
) -> Result<LocalWriteResult> {
    ensure_graph_save_size(path, bytes)?;
    let mut state = state.lock().unwrap_or_else(|poison| poison.into_inner());
    if let Some(snapshot) = required
        && (state.generation != snapshot.generation || state.expected != snapshot.expected)
    {
        return Ok(LocalWriteResult::Conflict(format!(
            "this Save As copy is from an earlier revision of the local draft at {}. Newer edits or another save changed it while the save dialog was open, so the file was not overwritten. Your newer edits were kept; save the copy to a different file instead.",
            path.display()
        )));
    }
    let _lock = lock_local_file(lock_path)?;
    let current = read_graph_revision(path)
        .with_context(|| format!("inspect local draft {}", path.display()))?;
    if current != state.expected {
        return Ok(LocalWriteResult::Conflict(format!(
            "the local draft at {} was changed by another aero window or process since this document was opened; local edits were kept and the file was not overwritten. Use Save As to keep a copy.",
            path.display()
        )));
    }
    let new_revision = GraphRevision::from_bytes(bytes);
    match prepared.commit() {
        Ok(()) => {
            if let Err(reason) = verify_saved_bytes(path, bytes, "the local draft") {
                return Ok(LocalWriteResult::Unverified(format!(
                    "the local draft {} was replaced, but its saved contents could not be verified ({reason})",
                    path.display()
                )));
            }
            state.expected = new_revision.clone();
            state.generation = state.generation.wrapping_add(1);
            Ok(LocalWriteResult::Committed(new_revision))
        }
        Err(error) if error.committed() => {
            if let Err(reason) = verify_saved_bytes(path, bytes, "the local draft") {
                return Ok(LocalWriteResult::Unverified(format!(
                    "the local draft {} was replaced, but its saved contents could not be verified ({reason}); the folder sync also failed: {error:#}",
                    path.display()
                )));
            }
            state.expected = new_revision.clone();
            state.generation = state.generation.wrapping_add(1);
            Ok(LocalWriteResult::CommittedWithWarning(
                format!(
                    "the local draft at {} was replaced, but its folder could not be synchronized ({error:#}); the save may not survive a crash or power loss",
                    path.display()
                ),
                new_revision,
            ))
        }
        Err(error) => Err(anyhow!(
            "cannot save local draft to {}: {error}",
            path.display()
        )),
    }
}

fn normalized_path_identity(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return dunce::simplified(&canonical).to_path_buf();
    }
    // Find the longest existing prefix, canonicalize it (following symlink
    // parents), then append the missing tail while collapsing `.` / `..`.
    let components: Vec<Component<'_>> = path.components().collect();
    for prefix_len in (0..=components.len()).rev() {
        let candidate = if prefix_len == 0 {
            PathBuf::from(".")
        } else {
            components[..prefix_len].iter().collect::<PathBuf>()
        };
        let Ok(canonical) = fs::canonicalize(&candidate) else {
            continue;
        };
        let mut result = dunce::simplified(&canonical).to_path_buf();
        for component in &components[prefix_len..] {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    result.pop();
                }
                Component::Normal(part) => result.push(part),
                Component::RootDir | Component::Prefix(_) => {
                    result = PathBuf::from(component.as_os_str());
                }
            }
        }
        return dunce::simplified(&result).to_path_buf();
    }
    dunce::simplified(path).to_path_buf()
}

/// Absolute lexical path normalization without following symlinks. Used to
/// reject paths spelled inside the managed tree even if an intermediate
/// managed symlink points back outside.
fn lexical_path_identity(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut result = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            Component::RootDir | Component::Prefix(_) => {
                result = PathBuf::from(component.as_os_str());
            }
            Component::Normal(part) => result.push(part),
        }
    }
    result
}

fn path_is_within(left: &Path, root: &Path, case_insensitive: bool) -> bool {
    let mut left = left.components();
    let mut root = root.components();
    loop {
        match root.next() {
            None => return true,
            Some(root_component) => match left.next() {
                Some(left_component) => {
                    if case_insensitive {
                        if left_component.as_os_str().to_string_lossy().to_lowercase()
                            != root_component.as_os_str().to_string_lossy().to_lowercase()
                        {
                            return false;
                        }
                    } else if left_component != root_component {
                        return false;
                    }
                }
                None => return false,
            },
        }
    }
}

/// Whether `path` names an entry inside the managed app-data root, directly or
/// through a symlinked parent / missing tail / platform case alias. Both the
/// fully resolved target and the entry's own location are checked so a
/// symlink inside the root can't be replaced either.
fn path_is_in_managed_root(path: &Path, root: &Path) -> bool {
    let case_insensitive = cfg!(any(windows, target_os = "macos"));
    let root_identity = normalized_path_identity(root);
    if path_is_within(
        &normalized_path_identity(path),
        &root_identity,
        case_insensitive,
    ) {
        return true;
    }
    // Also catch a path spelled inside the managed root that traverses a
    // symlinked managed directory to somewhere outside.
    if path_is_within(
        &lexical_path_identity(path),
        &lexical_path_identity(root),
        case_insensitive,
    ) {
        return true;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        let entry = normalized_path_identity(parent).join(name);
        if path_is_within(&entry, &root_identity, case_insensitive) {
            return true;
        }
    }
    false
}

fn paths_equal(left: &Path, right: &Path, case_insensitive: bool) -> bool {
    let mut left = left.components();
    let mut right = right.components();
    loop {
        match (left.next(), right.next()) {
            (None, None) => return true,
            (Some(a), Some(b)) => {
                if case_insensitive {
                    if a.as_os_str().to_string_lossy().to_lowercase()
                        != b.as_os_str().to_string_lossy().to_lowercase()
                    {
                        return false;
                    }
                } else if a != b {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

fn same_file_path_impl(left: &Path, right: &Path, case_insensitive: bool) -> bool {
    if paths_equal(left, right, case_insensitive) {
        return true;
    }
    let left = normalized_path_identity(left);
    let right = normalized_path_identity(right);
    paths_equal(&left, &right, case_insensitive)
}

/// Alias-aware path identity for managed graph slots: resolves symlink parents
/// and missing tails, and compares names case-insensitively where macOS and
/// Windows filesystems normally do.
pub fn same_file_path(left: &Path, right: &Path) -> bool {
    same_file_path_impl(left, right, cfg!(any(windows, target_os = "macos")))
}

#[derive(Clone)]
enum Authority {
    Workspace {
        handle: CanvasGraph,
    },
    LocalDraft {
        path: PathBuf,
        lock_path: PathBuf,
        state: LocalDraftAuthority,
    },
}

impl Authority {
    fn path(&self) -> &Path {
        match self {
            Self::Workspace { handle } => handle.path(),
            Self::LocalDraft { path, .. } => path,
        }
    }
}

/// Launch snapshot for an explicit Save As. The authority revision and write
/// generation are frozen here; a newer autosave or edit (even one that writes
/// identical bytes) makes same-slot export stale.
#[derive(Clone)]
enum FrozenAuthority {
    Workspace {
        handle: CanvasGraph,
        snapshot: GraphCommitSnapshot,
    },
    LocalDraft {
        path: PathBuf,
        lock_path: PathBuf,
        state: LocalDraftAuthority,
        snapshot: LocalDraftSnapshot,
    },
}

impl FrozenAuthority {
    fn capture(authority: &Authority) -> Self {
        match authority {
            Authority::Workspace { handle } => Self::Workspace {
                handle: handle.clone(),
                snapshot: handle.commit_snapshot(),
            },
            Authority::LocalDraft {
                path,
                lock_path,
                state,
            } => {
                let state_guard = state.lock().unwrap_or_else(|poison| poison.into_inner());
                Self::LocalDraft {
                    path: path.clone(),
                    lock_path: lock_path.clone(),
                    state: Arc::clone(state),
                    snapshot: LocalDraftSnapshot {
                        expected: state_guard.expected.clone(),
                        generation: state_guard.generation,
                    },
                }
            }
        }
    }

    fn path(&self) -> &Path {
        match self {
            Self::Workspace { handle, .. } => handle.path(),
            Self::LocalDraft { path, .. } => path,
        }
    }

    fn matches_current(&self, current: &Authority) -> bool {
        match (self, current) {
            (Self::Workspace { handle, .. }, Authority::Workspace { handle: current }) => {
                handle.shares_authority(current) && same_file_path(handle.path(), current.path())
            }
            (
                Self::LocalDraft { path, state, .. },
                Authority::LocalDraft {
                    path: current_path,
                    state: current_state,
                    ..
                },
            ) => Arc::ptr_eq(state, current_state) && same_file_path(path, current_path),
            _ => false,
        }
    }

    fn snapshot_matches(&self, current: &Authority) -> bool {
        match (self, current) {
            (Self::Workspace { handle, snapshot }, Authority::Workspace { handle: current }) => {
                handle.shares_authority(current) && handle.snapshot_matches(snapshot)
            }
            (
                Self::LocalDraft {
                    state, snapshot, ..
                },
                Authority::LocalDraft {
                    state: current_state,
                    ..
                },
            ) => {
                if !Arc::ptr_eq(state, current_state) {
                    return false;
                }
                let current_state = current_state
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                current_state.generation == snapshot.generation
                    && current_state.expected == snapshot.expected
            }
            _ => false,
        }
    }
}

/// Frozen authority for an explicit Save As completion. If the user chooses
/// the active autosave slot as the destination, the write still goes through
/// the same revision/membership/generation checks instead of bypassing them.
#[derive(Clone)]
pub struct SaveCopyGuard {
    state: Arc<Mutex<GateState>>,
    latest: Arc<AtomicU64>,
    launch_latest: u64,
    authority: Option<FrozenAuthority>,
}

impl SaveCopyGuard {
    fn is_managed_path(&self, path: &Path) -> bool {
        let gate = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.authority
            .as_ref()
            .is_some_and(|authority| same_file_path(authority.path(), path))
            || gate
                .authority
                .as_ref()
                .is_some_and(|authority| same_file_path(authority.path(), path))
            || gate
                .local_draft_path
                .as_ref()
                .is_some_and(|draft| same_file_path(draft, path))
            || gate
                .managed_root
                .as_ref()
                .is_some_and(|root| path_is_in_managed_root(path, root))
    }

    fn validate_managed_locked(
        &self,
        gate: &GateState,
        path: &Path,
    ) -> std::result::Result<(), GraphSaveError> {
        let Some(frozen) = self.authority.as_ref() else {
            return Err(GraphSaveError::uncommitted(format!(
                "{} is inside aero's managed local data, but this Save As copy was started without that document authority. Nothing was overwritten; choose a different file instead.",
                path.display()
            )));
        };
        if !same_file_path(frozen.path(), path) {
            return Err(GraphSaveError::uncommitted(format!(
                "{} is inside aero's managed local data for another canvas or state file. Save As cannot overwrite or recreate managed aero data; choose a different file instead.",
                path.display()
            )));
        }
        if self.latest.load(Ordering::SeqCst) != self.launch_latest {
            return Err(GraphSaveError::uncommitted(format!(
                "this Save As copy is from an earlier revision of {}. The document changed while the save dialog was open, so the managed slot was not overwritten. Your newer edits were kept; save the copy to a different file instead.",
                path.display()
            )));
        }
        let Some(current) = gate.authority.as_ref() else {
            return Err(GraphSaveError::uncommitted(format!(
                "{} was a managed aero save slot, but that document is no longer active. Nothing was overwritten; save the copy to a different file instead.",
                path.display()
            )));
        };
        if !frozen.matches_current(current) {
            return Err(GraphSaveError::uncommitted(format!(
                "{} is still a managed aero save slot for another document or revision. Save As cannot overwrite it; choose a different file instead.",
                path.display()
            )));
        }
        if !frozen.snapshot_matches(current) {
            return Err(GraphSaveError::uncommitted(format!(
                "this Save As copy is from an earlier revision of {}. A newer save changed the managed slot while the save dialog was open, so it was not overwritten. Your newer edits were kept; save the copy to a different file instead.",
                path.display()
            )));
        }
        Ok(())
    }

    fn validate_managed(&self, path: &Path) -> std::result::Result<(), GraphSaveError> {
        let gate = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.validate_managed_locked(&gate, path)
    }

    pub fn write(
        &self,
        path: &Path,
        bytes: &[u8],
    ) -> std::result::Result<GraphSaveReport, GraphSaveError> {
        if !self.is_managed_path(path) {
            return write_graph_file_checked(path, bytes);
        }
        self.validate_managed(path)?;
        match self.authority.as_ref() {
            Some(FrozenAuthority::Workspace { handle, snapshot }) => {
                let prepared = handle.prepare_commit(bytes).map_err(|error| match error {
                    GraphCommitError::Conflict(conflict) => {
                        GraphSaveError::uncommitted(conflict.to_string())
                    }
                    GraphCommitError::Io(error) | GraphCommitError::Unverified(error) => {
                        GraphSaveError::uncommitted(format!("{error:#}"))
                    }
                })?;
                let gate = self
                    .state
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                self.validate_managed_locked(&gate, path)?;
                match prepared.commit_from_snapshot(snapshot) {
                    Ok(GraphCommit::Committed { .. }) => Ok(GraphSaveReport {
                        durability_warning: None,
                    }),
                    Ok(GraphCommit::CommittedWithWarning { warning, .. }) => Ok(GraphSaveReport {
                        durability_warning: Some(warning),
                    }),
                    Err(GraphCommitError::Conflict(conflict)) => {
                        Err(GraphSaveError::uncommitted(conflict.to_string()))
                    }
                    Err(GraphCommitError::Io(error)) => {
                        Err(GraphSaveError::uncommitted(format!("{error:#}")))
                    }
                    Err(GraphCommitError::Unverified(error)) => {
                        Err(GraphSaveError::committed(format!("{error:#}")))
                    }
                }
            }
            Some(FrozenAuthority::LocalDraft {
                path: auth_path,
                lock_path,
                state,
                snapshot,
            }) => {
                ensure_graph_save_size(auth_path, bytes)
                    .map_err(|error| GraphSaveError::uncommitted(format!("{error:#}")))?;
                let prepared = disk::prepare_atomic_write(auth_path, bytes).map_err(|error| {
                    GraphSaveError::uncommitted(format!(
                        "cannot save graph to {}: {error}",
                        auth_path.display()
                    ))
                })?;
                let mut gate = self
                    .state
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                self.validate_managed_locked(&gate, path)?;
                let result = commit_local_prepared(
                    auth_path,
                    lock_path,
                    state,
                    Some(snapshot),
                    prepared,
                    bytes,
                );
                note_local_write(&mut gate, &result);
                match result {
                    Ok(LocalWriteResult::Committed(_)) => Ok(GraphSaveReport {
                        durability_warning: None,
                    }),
                    Ok(LocalWriteResult::CommittedWithWarning(warning, _)) => Ok(GraphSaveReport {
                        durability_warning: Some(warning),
                    }),
                    Ok(LocalWriteResult::Conflict(message)) => {
                        Err(GraphSaveError::uncommitted(message))
                    }
                    Ok(LocalWriteResult::Unverified(message)) => {
                        Err(GraphSaveError::committed(message))
                    }
                    Err(error) => Err(GraphSaveError::uncommitted(format!("{error:#}"))),
                }
            }
            None => Err(GraphSaveError::uncommitted(format!(
                "{} is inside aero's managed local data, but this Save As copy was started without that document authority. Nothing was overwritten; choose a different file instead.",
                path.display()
            ))),
        }
    }
}

fn graph_commit_outcome(
    result: std::result::Result<GraphCommit, GraphCommitError>,
) -> Result<CommitOutcome> {
    match result {
        Ok(GraphCommit::Committed { .. }) => Ok(CommitOutcome::Committed),
        Ok(GraphCommit::CommittedWithWarning { warning, .. }) => {
            Ok(CommitOutcome::CommittedWithWarning(warning))
        }
        Err(GraphCommitError::Conflict(conflict)) => {
            Ok(CommitOutcome::Conflict(conflict.to_string()))
        }
        Err(GraphCommitError::Io(error)) | Err(GraphCommitError::Unverified(error)) => Err(error),
    }
}

fn local_outcome(result: Result<LocalWriteResult>) -> Result<CommitOutcome> {
    match result? {
        LocalWriteResult::Committed(_) => Ok(CommitOutcome::Committed),
        LocalWriteResult::CommittedWithWarning(warning, _) => {
            Ok(CommitOutcome::CommittedWithWarning(warning))
        }
        LocalWriteResult::Conflict(message) => Ok(CommitOutcome::Conflict(message)),
        LocalWriteResult::Unverified(message) => Err(anyhow!(message)),
    }
}

fn note_local_write(gate: &mut GateState, result: &Result<LocalWriteResult>) {
    if let Ok(
        LocalWriteResult::Committed(revision) | LocalWriteResult::CommittedWithWarning(_, revision),
    ) = result
    {
        gate.local_draft_owned = Some(revision.clone());
    }
}

/// Serialises graph autosave commits, binds each write to the active
/// document's save authority, and guarantees that a stale background write can
/// never overwrite newer contents (including a synchronous flush done while
/// switching workspaces or closing the window). Workspace commits additionally
/// verify cross-process membership and exact revisions under the workspace
/// advisory lock.
pub struct AutosaveGate {
    latest: Arc<AtomicU64>,
    lock: Arc<Mutex<GateState>>,
}

#[derive(Default)]
struct GateState {
    authority: Option<Authority>,
    /// Authoritative app-data root for the open store. Any path inside this
    /// tree (including missing tails and aliases) is managed state and may
    /// never be used as a free external Save As destination.
    managed_root: Option<PathBuf>,
    /// Managed local draft slot path, retained across workspace switches so a
    /// Save As aimed at a lingering draft is still treated as a managed slot.
    local_draft_path: Option<PathBuf>,
    /// Exact local draft revision last loaded/committed by this gate. Kept
    /// across workspace switches so a lingering pre-workspace draft can still
    /// be carried, while a newer draft written by another process is never
    /// adopted or deleted.
    local_draft_owned: Option<GraphRevision>,
}

impl AutosaveGate {
    pub fn new() -> Self {
        Self {
            latest: Arc::new(AtomicU64::new(0)),
            lock: Arc::new(Mutex::new(GateState::default())),
        }
    }

    /// Register a new desired version. Older in-flight writers become stale.
    pub fn begin(&self) -> u64 {
        self.latest.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Bind autosaves to one workspace canvas save authority. Any in-flight
    /// write from the previous document becomes stale.
    pub fn set_workspace_authority(&self, handle: CanvasGraph) {
        let store_root = handle.store_root().to_path_buf();
        let mut state = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.latest.fetch_add(1, Ordering::SeqCst);
        if !store_root.as_os_str().is_empty() {
            state.managed_root = Some(normalized_path_identity(&store_root));
        }
        state.authority = Some(Authority::Workspace { handle });
    }

    /// Bind the gate to the authoritative app-data root used by its `Store`.
    /// All managed state (canvases, metadata, memory, conversations, draft,
    /// settings and legacy graph slots) lives under this root.
    pub fn set_managed_root(&self, root: impl AsRef<Path>) {
        let mut state = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.managed_root = Some(normalized_path_identity(root.as_ref()));
    }

    /// Bind autosaves to the local draft file (no workspace open) with the
    /// exact revision loaded at startup.
    pub fn set_local_draft_authority(
        &self,
        path: PathBuf,
        lock_path: PathBuf,
        expected: GraphRevision,
    ) {
        let mut state = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.latest.fetch_add(1, Ordering::SeqCst);
        if state.managed_root.is_none()
            && path.file_name().and_then(|name| name.to_str()) == Some("draft-graph.json")
            && let Some(parent) = path.parent()
        {
            state.managed_root = Some(normalized_path_identity(parent));
        }
        state.local_draft_path = Some(path.clone());
        state.local_draft_owned = if expected.is_missing() {
            None
        } else {
            Some(expected.clone())
        };
        state.authority = Some(Authority::LocalDraft {
            path,
            lock_path,
            state: Arc::new(Mutex::new(LocalDraftState {
                expected,
                generation: 0,
            })),
        });
    }

    /// Drop the active authority (for example after a successful close) so a
    /// detached background worker cannot write into the closed document.
    pub fn clear_authority(&self) {
        let mut state = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.latest.fetch_add(1, Ordering::SeqCst);
        state.authority = None;
    }

    /// Exact local draft revision this gate last loaded or committed, even
    /// while another workspace is active. Missing/unknown drafts yield `None`.
    pub fn owned_local_draft_revision(&self) -> Option<GraphRevision> {
        let state = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state
            .local_draft_owned
            .as_ref()
            .filter(|revision| !revision.is_missing())
            .cloned()
    }

    /// Release local draft ownership after it was carried and cleaned up (or
    /// superseded by a newer draft from another process).
    pub fn forget_local_draft_ownership(&self, revision: &GraphRevision) {
        let mut state = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if state.local_draft_owned.as_ref() == Some(revision) {
            state.local_draft_owned = None;
        }
    }

    pub fn save_copy_guard(&self) -> SaveCopyGuard {
        let state = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let launch_latest = self.latest.load(Ordering::SeqCst);
        SaveCopyGuard {
            state: Arc::clone(&self.lock),
            latest: Arc::clone(&self.latest),
            launch_latest,
            authority: state.authority.as_ref().map(FrozenAuthority::capture),
        }
    }

    /// Write `json` to `path` unless a newer version was begun or flushed.
    pub fn commit(&self, seq: u64, path: &Path, json: &str) -> Result<CommitOutcome> {
        if self.latest.load(Ordering::SeqCst) != seq {
            return Ok(CommitOutcome::Superseded);
        }
        let authority = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .authority
            .clone();
        match authority {
            Some(Authority::Workspace { handle }) => {
                if !same_file_path(handle.path(), path) {
                    return Ok(CommitOutcome::Conflict(format!(
                        "autosave target {} does not match the active workspace canvas slot {}; local edits were kept",
                        path.display(),
                        handle.path().display()
                    )));
                }
                let prepared = handle
                    .prepare_commit(json.as_bytes())
                    .map_err(|error| anyhow!(error))?;
                let _guard = self
                    .lock
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                if self.latest.load(Ordering::SeqCst) != seq {
                    return Ok(CommitOutcome::Superseded);
                }
                graph_commit_outcome(prepared.commit())
            }
            Some(Authority::LocalDraft {
                path: auth_path,
                lock_path,
                state: local_state,
            }) => {
                if !same_file_path(&auth_path, path) {
                    return Ok(CommitOutcome::Conflict(format!(
                        "autosave target {} does not match the local draft slot {}; local edits were kept",
                        path.display(),
                        auth_path.display()
                    )));
                }
                ensure_graph_save_size(&auth_path, json.as_bytes())?;
                let prepared = disk::prepare_atomic_write(&auth_path, json.as_bytes())?;
                let mut guard = self
                    .lock
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                if self.latest.load(Ordering::SeqCst) != seq {
                    return Ok(CommitOutcome::Superseded);
                }
                let result = commit_local_prepared(
                    &auth_path,
                    &lock_path,
                    &local_state,
                    None,
                    prepared,
                    json.as_bytes(),
                );
                note_local_write(&mut guard, &result);
                local_outcome(result)
            }
            None => {
                ensure_graph_save_size(path, json.as_bytes())?;
                let prepared = disk::prepare_atomic_write(path, json.as_bytes())?;
                let _guard = self
                    .lock
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                if self.latest.load(Ordering::SeqCst) != seq {
                    return Ok(CommitOutcome::Superseded);
                }
                commit_direct_prepared(prepared, path, json.as_bytes())
            }
        }
    }

    /// Write the newest contents synchronously, invalidating any in-flight
    /// background writer so it cannot overwrite this flush.
    pub fn flush(&self, path: &Path, json: &str) -> Result<CommitOutcome> {
        let mut gate = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.latest.fetch_add(1, Ordering::SeqCst);
        let authority = gate.authority.clone();
        match authority {
            Some(Authority::Workspace { handle }) => {
                if !same_file_path(handle.path(), path) {
                    return Ok(CommitOutcome::Conflict(format!(
                        "save target {} does not match the active workspace canvas slot {}; local edits were kept",
                        path.display(),
                        handle.path().display()
                    )));
                }
                graph_commit_outcome(handle.commit(json.as_bytes()))
            }
            Some(Authority::LocalDraft {
                path: auth_path,
                lock_path,
                state: local_state,
            }) => {
                if !same_file_path(&auth_path, path) {
                    return Ok(CommitOutcome::Conflict(format!(
                        "save target {} does not match the local draft slot {}; local edits were kept",
                        path.display(),
                        auth_path.display()
                    )));
                }
                ensure_graph_save_size(&auth_path, json.as_bytes())?;
                let prepared = disk::prepare_atomic_write(&auth_path, json.as_bytes())?;
                let result = commit_local_prepared(
                    &auth_path,
                    &lock_path,
                    &local_state,
                    None,
                    prepared,
                    json.as_bytes(),
                );
                note_local_write(&mut gate, &result);
                local_outcome(result)
            }
            None => {
                ensure_graph_save_size(path, json.as_bytes())?;
                let prepared = disk::prepare_atomic_write(path, json.as_bytes())?;
                commit_direct_prepared(prepared, path, json.as_bytes())
            }
        }
    }
}

fn commit_direct_prepared(
    prepared: disk::PreparedWrite,
    path: &Path,
    bytes: &[u8],
) -> Result<CommitOutcome> {
    match prepared.commit() {
        Ok(()) => Ok(CommitOutcome::Committed),
        Err(error) if error.committed() => {
            verify_saved_bytes(path, bytes, "the saved graph file")
                .map_err(|reason| anyhow!("{reason}; the folder sync also failed: {error:#}"))?;
            Ok(CommitOutcome::CommittedWithWarning(format!(
                "the graph at {} was replaced, but its folder could not be synchronized ({error:#}); the save may not survive a crash or power loss",
                path.display()
            )))
        }
        Err(error) => Err(anyhow!("cannot save graph to {}: {error}", path.display())),
    }
}

impl Default for AutosaveGate {
    fn default() -> Self {
        Self::new()
    }
}

/// Verify that an external Save As rescue copy still exists and contains
/// exactly the expected graph bytes. Deletion or any modification makes the
/// rescue copy unusable for close protection.
pub fn verify_rescue_copy_bytes(path: &Path, expected_json: &str) -> Result<(), String> {
    let actual = read_bounded_regular_bytes(path, "the saved copy", MAX_GRAPH_FILE_BYTES)
        .map_err(|err| {
            format!(
                "the saved copy at {} could not be read ({err:#})",
                path.display()
            )
        })?
        .ok_or_else(|| {
            format!(
                "the saved copy at {} could not be read (file is missing)",
                path.display()
            )
        })?;
    if actual != expected_json.as_bytes() {
        return Err(format!(
            "the saved copy at {} was changed after it was saved",
            path.display()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::Graph;

    #[test]
    fn rescue_copy_file_matches_exact_export_and_rejects_prior_revision() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("rescue.json");
        let graph = Graph::new();
        let json = graph.to_json().expect("serialize graph");
        graph.save_to_path(&path).expect("save rescue copy");

        assert!(verify_rescue_copy_bytes(&path, &json).is_ok());

        // A prior/different revision's bytes do not match the current graph.
        let other = Graph::starter().to_json().expect("serialize starter");
        assert!(verify_rescue_copy_bytes(&path, &other).is_err());
    }

    #[test]
    fn rescue_copy_file_rejects_modified_or_deleted_export() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("rescue.json");
        let graph = Graph::new();
        let json = graph.to_json().expect("serialize graph");
        graph.save_to_path(&path).expect("save rescue copy");

        let mut modified = json.clone().into_bytes();
        modified.push(b'\n');
        fs::write(&path, modified).expect("modify export");
        assert!(verify_rescue_copy_bytes(&path, &json).is_err());

        // Restore the exact copy, then delete it: both states behave correctly.
        graph.save_to_path(&path).expect("restore rescue copy");
        assert!(verify_rescue_copy_bytes(&path, &json).is_ok());
        fs::remove_file(&path).expect("delete export");
        assert!(verify_rescue_copy_bytes(&path, &json).is_err());
    }

    #[test]
    fn recents_save_uses_unique_temp_and_load_normalizes_workspace_paths() {
        use crate::store::Store;

        let data = tempfile::tempdir().expect("data dir");
        let workspace = tempfile::tempdir().expect("workspace dir");
        let store = Store::open_at(data.path()).expect("open store");
        let legacy_tmp = store.root().join(format!("{RECENTS_FILE}.tmp"));
        fs::write(&legacy_tmp, b"stale fixed temp").expect("seed legacy temp");

        let alias = {
            #[cfg(windows)]
            {
                std::fs::canonicalize(workspace.path()).expect("verbatim alias")
            }
            #[cfg(not(windows))]
            {
                workspace.path().join(".")
            }
        };
        save_recents(&store, &[alias.clone(), alias.clone()]);

        assert!(
            !legacy_tmp.exists(),
            "legacy fixed temp should be cleaned up"
        );
        let expected = disk::canonicalize(workspace.path()).unwrap();
        assert_eq!(load_recents(&store), vec![expected.clone()]);
        assert_eq!(validate_workspace_folder(&alias).unwrap(), expected);
        for entry in fs::read_dir(store.root()).unwrap() {
            let path = entry.unwrap().path();
            assert_ne!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("tmp"),
                "no temporary files may remain: {}",
                path.display()
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(store.root().join(RECENTS_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn autosave_gate_commits_flushes_and_rejects_stale_writes() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("draft-graph.json");
        let gate = AutosaveGate::new();
        let first = gate.begin();
        assert_eq!(
            gate.commit(first, &path, "{\"v\":1}").unwrap(),
            CommitOutcome::Committed
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"v\":1}");

        let stale = gate.begin();
        let _newest = gate.begin();
        assert_eq!(
            gate.commit(stale, &path, "{\"v\":2}").unwrap(),
            CommitOutcome::Superseded
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"v\":1}");

        let stale_after_flush = gate.begin();
        gate.flush(&path, "{\"v\":3}").unwrap();
        assert_eq!(
            gate.commit(stale_after_flush, &path, "{\"v\":4}").unwrap(),
            CommitOutcome::Superseded
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"v\":3}");
        assert!(fs::read_dir(dir.path()).unwrap().all(|entry| {
            entry
                .unwrap()
                .path()
                .extension()
                .and_then(|ext| ext.to_str())
                != Some("tmp")
        }));
    }

    #[test]
    fn workspace_authority_gate_keeps_conflicting_local_edits_and_allows_save_copy() {
        use crate::store::Store;
        use aero::canvases::CanvasBook;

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
        let graph_a = Graph::starter();
        let graph_a_json = graph_a.to_json().expect("serialize graph a");
        let graph_b = Graph::new();
        let graph_b_json = graph_b.to_json().expect("serialize graph b");
        assert_ne!(graph_a_json, graph_b_json);

        let gate_a = AutosaveGate::new();
        let gate_b = AutosaveGate::new();
        gate_a.set_workspace_authority(handle_a.clone());
        gate_b.set_workspace_authority(handle_b.clone());
        let seq_a = gate_a.begin();
        let seq_b = gate_b.begin();
        assert_eq!(
            gate_a
                .commit(seq_a, handle_a.path(), &graph_a_json)
                .expect("commit a"),
            CommitOutcome::Committed
        );

        // B's stale commit is a visible conflict and leaves both A's file and
        // B's in-memory edits untouched.
        let conflict = gate_b
            .commit(seq_b, handle_b.path(), &graph_b_json)
            .expect("conflict is an outcome, not an I/O error");
        let CommitOutcome::Conflict(message) = conflict else {
            panic!("expected visible conflict outcome");
        };
        assert!(message.contains("changed"), "{message}");
        assert_eq!(fs::read(handle_a.path()).unwrap(), graph_a_json.as_bytes());

        // Save As remains available and writes B's local edits to a new path.
        let copy_path = workspace.path().join("rescued-graph.json");
        let guard = gate_b.save_copy_guard();
        let report = guard
            .write(&copy_path, graph_b_json.as_bytes())
            .expect("external Save As copy succeeds during conflict");
        assert_eq!(report.durability_warning, None);
        assert_eq!(fs::read(&copy_path).unwrap(), graph_b_json.as_bytes());

        // Choosing the workspace slot for Save As still goes through the same
        // authority check instead of bypassing the conflict.
        let error = guard
            .write(handle_b.path(), graph_b_json.as_bytes())
            .expect_err("slot Save As must also report the conflict");
        assert!(!error.committed, "{error:?}");
        assert_eq!(fs::read(handle_a.path()).unwrap(), graph_a_json.as_bytes());

        // Changing authority invalidates an older worker sequence.
        let stale_seq = gate_b.begin();
        gate_b.clear_authority();
        assert_eq!(
            gate_b
                .commit(stale_seq, &copy_path, &graph_b_json)
                .expect("stale after authority change"),
            CommitOutcome::Superseded
        );
    }

    #[test]
    fn local_draft_authority_blocks_cross_instance_stale_overwrite() {
        let dir = tempfile::tempdir().expect("temp dir");
        let draft = dir.path().join("draft-graph.json");
        let lock = dir.path().join(".local-draft.lock");
        let gate_a = AutosaveGate::new();
        let gate_b = AutosaveGate::new();
        gate_a.set_local_draft_authority(draft.clone(), lock.clone(), GraphRevision::missing());
        gate_b.set_local_draft_authority(draft.clone(), lock.clone(), GraphRevision::missing());
        let seq_a = gate_a.begin();
        let seq_b = gate_b.begin();
        assert_eq!(
            gate_a
                .commit(seq_a, &draft, "{\"from\":\"a\"}")
                .expect("draft commit a"),
            CommitOutcome::Committed
        );
        let conflict = gate_b
            .commit(seq_b, &draft, "{\"from\":\"b\"}")
            .expect("draft conflict is an outcome");
        assert!(matches!(conflict, CommitOutcome::Conflict(_)));
        assert_eq!(fs::read_to_string(&draft).unwrap(), "{\"from\":\"a\"}");

        // A reopened draft authority can continue from the current bytes.
        let expected = read_graph_revision(&draft).expect("read draft revision");
        let gate_c = AutosaveGate::new();
        gate_c.set_local_draft_authority(draft.clone(), lock, expected);
        let seq_c = gate_c.begin();
        assert_eq!(
            gate_c
                .commit(seq_c, &draft, "{\"from\":\"c\"}")
                .expect("draft commit c"),
            CommitOutcome::Committed
        );
        assert_eq!(fs::read_to_string(&draft).unwrap(), "{\"from\":\"c\"}");
    }

    #[test]
    fn recents_load_rejects_nonregular_and_oversized_managed_files() {
        use crate::store::Store;

        let data = tempfile::tempdir().expect("data dir");
        let store = Store::open_at(data.path()).expect("open store");
        let path = store.root().join(RECENTS_FILE);

        // A directory where the convenience file belongs is not read.
        fs::create_dir(&path).expect("seed directory");
        assert!(load_recents(&store).is_empty());
        fs::remove_dir(&path).expect("remove directory");

        // Oversized valid JSON is rejected from metadata before allocating it.
        let huge = format!(
            "{{\"paths\":[\"{}\"]}}",
            "a".repeat((MAX_RECENTS_FILE_BYTES + 32) as usize)
        );
        fs::write(&path, huge).expect("seed oversized recents");
        assert!(load_recents(&store).is_empty());
        fs::remove_file(&path).expect("remove oversized recents");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let target = store.root().join("other-recents.json");
            let workspace = tempfile::tempdir().expect("workspace dir");
            let json = serde_json::to_vec(&RecentsFile {
                paths: vec![workspace.path().to_path_buf()],
            })
            .expect("encode recents");
            fs::write(&target, &json).expect("write recents target");
            symlink(&target, &path).expect("seed recents symlink");
            assert!(
                load_recents(&store).is_empty(),
                "symlinked recents must be rejected"
            );
            fs::remove_file(&path).expect("remove symlink");
            fs::remove_file(&target).expect("remove target");
        }
    }

    #[test]
    fn stale_save_copy_guard_cannot_overwrite_newer_workspace_slot_commit() {
        use crate::store::Store;

        let data = tempfile::tempdir().expect("data dir");
        let workspace = tempfile::tempdir().expect("workspace dir");
        let store = Store::open_at(data.path()).expect("open store");
        let book = aero::canvases::CanvasBook::open(&store, workspace.path()).expect("open book");
        let handle = book
            .open_canvas_graph(book.active_id())
            .expect("load handle")
            .handle;
        let gate = AutosaveGate::new();
        gate.set_workspace_authority(handle.clone());
        let v1 = crate::graph::Graph::new().to_json().expect("v1 json");
        let v2 = crate::graph::Graph::starter().to_json().expect("v2 json");
        assert_ne!(v1, v2);

        let seq1 = gate.begin();
        assert_eq!(
            gate.commit(seq1, handle.path(), &v1).expect("commit v1"),
            CommitOutcome::Committed
        );
        let stale_copy = gate.save_copy_guard();
        let seq2 = gate.begin();
        assert_eq!(
            gate.commit(seq2, handle.path(), &v2).expect("commit v2"),
            CommitOutcome::Committed
        );
        assert_eq!(fs::read(handle.path()).unwrap(), v2.as_bytes());

        let err = stale_copy
            .write(handle.path(), v1.as_bytes())
            .expect_err("stale same-slot Save As must be rejected");
        assert!(!err.committed, "{err:?}");
        assert!(err.message.contains("earlier revision"), "{err}");
        assert_eq!(
            fs::read(handle.path()).unwrap(),
            v2.as_bytes(),
            "newer autosave must be preserved"
        );

        // Ordinary Save As elsewhere still succeeds and does not sweep temps.
        let elsewhere = tempfile::tempdir().expect("external dir");
        let external = elsewhere.path().join("copy.json");
        let unrelated_temp = elsewhere
            .path()
            .join(".copy.json.0123456789abcdef0123456789abcdef.tmp");
        fs::write(&unrelated_temp, b"unrelated old temp").expect("seed temp");
        let report = stale_copy
            .write(&external, v1.as_bytes())
            .expect("external Save As succeeds");
        assert_eq!(report.durability_warning, None);
        assert_eq!(fs::read(&external).unwrap(), v1.as_bytes());
        assert!(
            unrelated_temp.exists(),
            "external Save As must not sweep unrelated temp files"
        );
    }

    #[test]
    fn stale_save_copy_guard_cannot_overwrite_newer_local_draft_commit() {
        let dir = tempfile::tempdir().expect("temp dir");
        let draft = dir.path().join("draft-graph.json");
        let lock = local_draft_lock_path(&draft);
        let gate = AutosaveGate::new();
        gate.set_local_draft_authority(draft.clone(), lock, GraphRevision::missing());
        let v1 = crate::graph::Graph::new().to_json().expect("v1 json");
        let v2 = crate::graph::Graph::starter().to_json().expect("v2 json");
        assert_ne!(v1, v2);

        let seq1 = gate.begin();
        assert_eq!(
            gate.commit(seq1, &draft, &v1).expect("commit v1"),
            CommitOutcome::Committed
        );
        let stale_copy = gate.save_copy_guard();
        let seq2 = gate.begin();
        assert_eq!(
            gate.commit(seq2, &draft, &v2).expect("commit v2"),
            CommitOutcome::Committed
        );
        assert_eq!(fs::read_to_string(&draft).unwrap(), v2);

        let err = stale_copy
            .write(&draft, v1.as_bytes())
            .expect_err("stale local-draft Save As must be rejected");
        assert!(!err.committed, "{err:?}");
        assert_eq!(
            fs::read_to_string(&draft).unwrap(),
            v2,
            "newer local draft must be preserved"
        );
    }

    #[test]
    fn save_copy_guard_rejects_stale_identical_content_generation() {
        use crate::store::Store;

        let data = tempfile::tempdir().expect("data dir");
        let workspace = tempfile::tempdir().expect("workspace dir");
        let store = Store::open_at(data.path()).expect("open store");
        let book = aero::canvases::CanvasBook::open(&store, workspace.path()).expect("open book");
        let handle = book
            .open_canvas_graph(book.active_id())
            .expect("load handle")
            .handle;
        let gate = AutosaveGate::new();
        gate.set_workspace_authority(handle.clone());
        let same = crate::graph::Graph::new().to_json().expect("json");

        // A Save As launched during the same edit sequence as a pending
        // autosave of identical bytes must still become stale once that commit
        // lands, even though the stored revision hash is unchanged.
        let seq = gate.begin();
        let stale_copy = gate.save_copy_guard();
        assert_eq!(
            gate.commit(seq, handle.path(), &same)
                .expect("identical commit"),
            CommitOutcome::Committed
        );
        let err = stale_copy
            .write(handle.path(), same.as_bytes())
            .expect_err("older snapshot must be stale even with equal bytes");
        assert!(!err.committed, "{err:?}");
        assert!(err.message.contains("earlier revision"), "{err}");
        assert_eq!(fs::read(handle.path()).unwrap(), same.as_bytes());

        // A fresh Save As after that commit still works for the same slot.
        let fresh_copy = gate.save_copy_guard();
        fresh_copy
            .write(handle.path(), same.as_bytes())
            .expect("fresh same-slot Save As succeeds");

        // A newer edit generation also rejects a same-slot export even before
        // that edit commits.
        let before_edit = gate.save_copy_guard();
        let _new_edit = gate.begin();
        let err = before_edit
            .write(handle.path(), same.as_bytes())
            .expect_err("slot export from before a newer edit must be rejected");
        assert!(!err.committed, "{err:?}");
        assert!(err.message.contains("earlier revision"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn save_copy_guard_treats_symlink_parent_alias_of_missing_and_existing_slot_as_managed() {
        use crate::store::Store;
        use std::os::unix::fs::symlink;

        let data = tempfile::tempdir().expect("data dir");
        let workspace = tempfile::tempdir().expect("workspace dir");
        let aliases = tempfile::tempdir().expect("alias dir");
        let store = Store::open_at(data.path()).expect("open store");
        let book = aero::canvases::CanvasBook::open(&store, workspace.path()).expect("open book");
        let handle = book
            .open_canvas_graph(book.active_id())
            .expect("load handle")
            .handle;
        let actual_parent = handle.path().parent().expect("slot parent");
        let alias_parent = aliases.path().join("slot-alias");
        symlink(actual_parent, &alias_parent).expect("symlink parent");
        let alias_path = alias_parent.join(handle.path().file_name().unwrap());
        assert!(same_file_path(handle.path(), &alias_path));
        assert!(!handle.path().exists(), "slot file starts missing");

        let gate = AutosaveGate::new();
        gate.set_workspace_authority(handle.clone());
        let v1 = crate::graph::Graph::new().to_json().expect("v1 json");
        let v2 = crate::graph::Graph::starter().to_json().expect("v2 json");

        // Missing-slot alias: a fresh same-slot Save As writes the exact slot.
        let fresh_copy = gate.save_copy_guard();
        fresh_copy
            .write(&alias_path, v1.as_bytes())
            .expect("alias Save As into fresh slot");
        assert_eq!(fs::read(handle.path()).unwrap(), v1.as_bytes());

        // Existing-slot alias: stale Save As is still detected as the slot.
        let stale_copy = gate.save_copy_guard();
        let seq = gate.begin();
        assert_eq!(
            gate.commit(seq, &alias_path, &v2).expect("alias autosave"),
            CommitOutcome::Committed
        );
        assert_eq!(fs::read(handle.path()).unwrap(), v2.as_bytes());
        let err = stale_copy
            .write(&alias_path, v1.as_bytes())
            .expect_err("stale alias Save As into existing slot rejected");
        assert!(!err.committed, "{err:?}");
        assert_eq!(fs::read(handle.path()).unwrap(), v2.as_bytes());
    }

    #[test]
    fn path_identity_handles_case_aliases_for_missing_and_existing_slots() {
        let dir = tempfile::tempdir().expect("temp dir");
        let lower = dir.path().join("graph.json");
        let upper = dir.path().join("GRAPH.JSON");
        assert!(!same_file_path_impl(&lower, &upper, false));
        assert!(same_file_path_impl(&lower, &upper, true));
        fs::write(&lower, b"{}").expect("write existing slot");
        assert!(same_file_path_impl(&lower, &upper, true));
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn platform_case_alias_of_missing_and_existing_local_draft_is_managed() {
        let dir = tempfile::tempdir().expect("temp dir");
        let draft = dir.path().join("draft-graph.json");
        let alias = dir.path().join("DRAFT-GRAPH.JSON");
        assert!(same_file_path(&draft, &alias));

        let gate = AutosaveGate::new();
        gate.set_local_draft_authority(
            draft.clone(),
            local_draft_lock_path(&draft),
            GraphRevision::missing(),
        );
        let v1 = crate::graph::Graph::new().to_json().expect("v1 json");
        let v2 = crate::graph::Graph::starter().to_json().expect("v2 json");
        let fresh_copy = gate.save_copy_guard();
        fresh_copy
            .write(&alias, v1.as_bytes())
            .expect("case-alias Save As into missing slot");
        assert_eq!(fs::read_to_string(&draft).unwrap(), v1);

        let stale_copy = gate.save_copy_guard();
        let seq = gate.begin();
        assert_eq!(
            gate.commit(seq, &alias, &v2).expect("case-alias commit"),
            CommitOutcome::Committed
        );
        let err = stale_copy
            .write(&alias, v1.as_bytes())
            .expect_err("stale case-alias Save As rejected");
        assert!(!err.committed, "{err:?}");
        assert_eq!(fs::read_to_string(&draft).unwrap(), v2);
    }

    #[test]
    fn local_draft_locked_read_and_cleanup_require_exact_revision() {
        let dir = tempfile::tempdir().expect("temp dir");
        let draft = dir.path().join("draft-graph.json");
        let lock = local_draft_lock_path(&draft);
        let gate_a = AutosaveGate::new();
        gate_a.set_local_draft_authority(draft.clone(), lock, GraphRevision::missing());
        let v1 = "{\"v\":1}";
        let v2 = "{\"v\":2}";
        let seq_a = gate_a.begin();
        assert_eq!(
            gate_a.commit(seq_a, &draft, v1).expect("write v1"),
            CommitOutcome::Committed
        );
        let snapshot = read_local_draft_snapshot(&draft)
            .expect("snapshot")
            .unwrap();
        assert_eq!(snapshot.0, v1.as_bytes());
        let rev_v1 = snapshot.1;
        assert_eq!(
            read_local_draft_if_revision(&draft, &rev_v1).expect("read v1"),
            LocalDraftLookup::Match {
                bytes: v1.as_bytes().to_vec(),
                revision: rev_v1.clone(),
            }
        );

        // Another process writes v2 after A froze v1.
        fs::write(&draft, v2).expect("simulate concurrent v2");
        assert!(matches!(
            read_local_draft_if_revision(&draft, &rev_v1).expect("lookup v1"),
            LocalDraftLookup::Changed { .. }
        ));
        assert!(!remove_local_draft_if_revision(&draft, &rev_v1).expect("cleanup v1"));
        assert_eq!(fs::read_to_string(&draft).unwrap(), v2);

        let rev_v2 = read_graph_revision(&draft).expect("v2 revision");
        assert!(remove_local_draft_if_revision(&draft, &rev_v2).expect("cleanup v2"));
        assert!(!draft.exists());
        assert!(!remove_local_draft_if_revision(&draft, &rev_v2).expect("already gone"));
    }

    #[test]
    fn save_copy_guard_rejects_managed_slot_when_authority_is_gone_or_changed() {
        use crate::store::Store;

        let data = tempfile::tempdir().expect("data dir");
        let workspace = tempfile::tempdir().expect("workspace dir");
        let store = Store::open_at(data.path()).expect("open store");
        let book = aero::canvases::CanvasBook::open(&store, workspace.path()).expect("open book");
        let handle = book
            .open_canvas_graph(book.active_id())
            .expect("load handle")
            .handle;
        let gate = AutosaveGate::new();
        gate.set_workspace_authority(handle.clone());
        let copy = gate.save_copy_guard();
        gate.clear_authority();
        let v1 = crate::graph::Graph::new().to_json().expect("json");
        let err = copy
            .write(handle.path(), v1.as_bytes())
            .expect_err("managed slot is rejected after its authority disappears");
        assert!(!err.committed, "{err:?}");
        assert!(!handle.path().exists());
    }

    fn conversation_files_under(root: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let Ok(workspaces) = fs::read_dir(root.join("workspaces")) else {
            return found;
        };
        for workspace in workspaces.flatten() {
            let Ok(conversations) = fs::read_dir(workspace.path().join("conversations")) else {
                continue;
            };
            for entry in conversations.flatten() {
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) == Some("json") {
                    found.push(path);
                }
            }
        }
        found
    }

    #[test]
    fn save_copy_guard_blocks_all_managed_store_state_except_active_slot() {
        use crate::store::Store;

        let data = tempfile::tempdir().expect("data dir");
        let workspace = tempfile::tempdir().expect("workspace dir");
        let outside = tempfile::tempdir().expect("outside dir");
        let store = Store::open_at(data.path()).expect("open store");
        let mut book =
            aero::canvases::CanvasBook::open(&store, workspace.path()).expect("open book");
        let active_id = book.active_id();
        let active_path = book.active_path();
        let metadata_path = active_path.parent().unwrap().join("canvases.json");
        let second = book.create_canvas("Second").expect("create second");
        let second_path = book.canvas_path(second.id).expect("second path");
        let third = book.create_canvas("Third").expect("create third");
        let deleted_path = book.canvas_path(third.id).expect("third path");
        book.delete_canvas_with_report(third.id)
            .expect("delete third");
        let _conversation = store
            .create_conversation(workspace.path(), "Chat")
            .expect("create conversation");
        let conversation_path = conversation_files_under(store.root())
            .into_iter()
            .next()
            .expect("conversation path");
        let settings_path = store.root().join("settings.json");
        let missing_managed = store.root().join("missing-managed.json");
        let missing_workspace = active_path
            .parent()
            .unwrap()
            .join("missing-in-workspace.json");
        let draft_path = store.root().join("draft-graph.json");
        fs::write(&draft_path, b"lingering draft sentinel").expect("seed draft");
        let handle = book
            .open_canvas_graph(active_id)
            .expect("load active handle")
            .handle;
        let gate = AutosaveGate::new();
        gate.set_workspace_authority(handle.clone());
        assert!(!handle.path().exists(), "active legacy slot starts missing");

        let metadata_before = fs::read(&metadata_path).expect("metadata bytes");
        let second_before = fs::read(&second_path).expect("second bytes");
        let conversation_before = fs::read(&conversation_path).expect("conversation bytes");
        let draft_before = fs::read(&draft_path).expect("draft bytes");
        let graph = crate::graph::Graph::new();
        let json = graph.to_json().expect("json");
        let guard = gate.save_copy_guard();

        for (label, path) in [
            ("other canvas slot", second_path.clone()),
            ("deleted canvas slot", deleted_path.clone()),
            ("canvas metadata", metadata_path.clone()),
            ("conversation", conversation_path.clone()),
            ("settings", settings_path.clone()),
            ("missing managed file", missing_managed.clone()),
            ("missing workspace file", missing_workspace.clone()),
            ("lingering local draft", draft_path.clone()),
        ] {
            let err = guard.write(&path, json.as_bytes()).expect_err(label);
            assert!(!err.committed, "{label}: {err:?}");
            assert!(
                err.message.contains("managed") && err.message.contains("different file"),
                "{label}: unexpected error {err}"
            );
        }
        assert_eq!(fs::read(&metadata_path).unwrap(), metadata_before);
        assert_eq!(fs::read(&second_path).unwrap(), second_before);
        assert_eq!(fs::read(&conversation_path).unwrap(), conversation_before);
        assert_eq!(fs::read(&draft_path).unwrap(), draft_before);
        assert!(!deleted_path.exists(), "deleted slot must not resurrect");
        assert!(!settings_path.exists(), "settings must not be created");
        assert!(
            !missing_managed.exists() && !missing_workspace.exists(),
            "missing managed paths must not be created"
        );

        // The exact current active slot is still allowed under its frozen
        // authority, and an ordinary export outside the store still works.
        guard
            .write(&active_path, json.as_bytes())
            .expect("fresh active-slot Save As succeeds");
        assert_eq!(fs::read(&active_path).unwrap(), json.as_bytes());
        let export = outside.path().join("export.json");
        guard
            .write(&export, json.as_bytes())
            .expect("external Save As succeeds");
        assert_eq!(fs::read(&export).unwrap(), json.as_bytes());
        assert_eq!(fs::read(&metadata_path).unwrap(), metadata_before);
        assert_eq!(fs::read(&draft_path).unwrap(), draft_before);
    }

    #[test]
    fn save_copy_guard_blocks_legacy_deleted_and_draft_paths_when_another_canvas_is_active() {
        use crate::store::Store;

        let data = tempfile::tempdir().expect("data dir");
        let workspace = tempfile::tempdir().expect("workspace dir");
        let store = Store::open_at(data.path()).expect("open store");
        let mut book =
            aero::canvases::CanvasBook::open(&store, workspace.path()).expect("open book");
        let first = book.active_id();
        let legacy_path = book.canvas_path(first).expect("legacy path");
        let second = book.create_canvas("Second").expect("second");
        let third = book.create_canvas("Third").expect("third");
        let deleted_path = book.canvas_path(third.id).expect("deleted path");
        book.delete_canvas_with_report(third.id)
            .expect("delete third");
        book.select_canvas(second.id).expect("select second");
        let legacy_sentinel = b"legacy slot sentinel";
        fs::write(&legacy_path, legacy_sentinel).expect("seed legacy bytes");
        let draft_path = store.root().join("draft-graph.json");
        fs::write(&draft_path, b"draft sentinel").expect("seed draft");
        let handle = book
            .open_canvas_graph(second.id)
            .expect("load active nonlegacy handle")
            .handle;
        let gate = AutosaveGate::new();
        gate.set_workspace_authority(handle);
        let guard = gate.save_copy_guard();
        let json = crate::graph::Graph::new().to_json().expect("json");

        let legacy_err = guard
            .write(&legacy_path, json.as_bytes())
            .expect_err("legacy slot is managed even without the legacy canvas active");
        assert!(!legacy_err.committed, "{legacy_err:?}");
        assert!(legacy_err.message.contains("managed"), "{legacy_err}");
        assert_eq!(fs::read(&legacy_path).unwrap(), legacy_sentinel);

        let deleted_err = guard
            .write(&deleted_path, json.as_bytes())
            .expect_err("deleted canvas slot must not be recreated");
        assert!(!deleted_err.committed, "{deleted_err:?}");
        assert!(!deleted_path.exists());

        let draft_err = guard
            .write(&draft_path, json.as_bytes())
            .expect_err("lingering local draft is managed");
        assert!(!draft_err.committed, "{draft_err:?}");
        assert_eq!(fs::read(&draft_path).unwrap(), b"draft sentinel");
    }

    #[test]
    fn local_draft_guard_blocks_other_managed_state_and_allows_exact_draft() {
        use crate::store::Store;

        let data = tempfile::tempdir().expect("data dir");
        let store = Store::open_at(data.path()).expect("open store");
        let draft = store.root().join("draft-graph.json");
        let settings = store.root().join("settings.json");
        let missing = store.root().join("missing-managed.json");
        fs::write(&settings, b"settings sentinel").expect("seed settings");
        let gate = AutosaveGate::new();
        gate.set_local_draft_authority(
            draft.clone(),
            local_draft_lock_path(&draft),
            GraphRevision::missing(),
        );
        let guard = gate.save_copy_guard();
        let json = crate::graph::Graph::new().to_json().expect("json");

        for path in [&settings, &missing] {
            let err = guard
                .write(path, json.as_bytes())
                .expect_err("other managed state is not an external Save As target");
            assert!(!err.committed, "{err:?}");
            assert!(err.message.contains("managed"), "{err}");
        }
        assert_eq!(fs::read(&settings).unwrap(), b"settings sentinel");
        assert!(!missing.exists());

        gate.save_copy_guard()
            .write(&draft, json.as_bytes())
            .expect("exact active local draft Save As succeeds");
        assert_eq!(fs::read_to_string(&draft).unwrap(), json);
    }

    #[cfg(unix)]
    #[test]
    fn save_copy_guard_blocks_managed_symlink_aliases_and_inside_links() {
        use crate::store::Store;
        use std::os::unix::fs::symlink;

        let data = tempfile::tempdir().expect("data dir");
        let workspace = tempfile::tempdir().expect("workspace dir");
        let aliases = tempfile::tempdir().expect("alias dir");
        let outside = tempfile::tempdir().expect("outside dir");
        let store = Store::open_at(data.path()).expect("open store");
        let mut book =
            aero::canvases::CanvasBook::open(&store, workspace.path()).expect("open book");
        let active_id = book.active_id();
        let active_path = book.active_path();
        let workspace_dir = active_path.parent().unwrap().to_path_buf();
        let metadata_path = workspace_dir.join("canvases.json");
        book.create_canvas("Second").expect("second canvas");
        let handle = book
            .open_canvas_graph(active_id)
            .expect("load active handle")
            .handle;
        let gate = AutosaveGate::new();
        gate.set_workspace_authority(handle);
        let guard = gate.save_copy_guard();
        let json = crate::graph::Graph::new().to_json().expect("json");

        let root_alias = aliases.path().join("store-root-link");
        symlink(store.root(), &root_alias).expect("symlink store root");
        let rel_workspace = workspace_dir.strip_prefix(store.root()).unwrap();
        let alias_metadata = root_alias.join(rel_workspace).join("canvases.json");
        let alias_missing = root_alias.join("new-missing-alias.json");
        let metadata_before = fs::read(&metadata_path).expect("metadata bytes");
        for path in [&alias_metadata, &alias_missing] {
            let err = guard
                .write(path, json.as_bytes())
                .expect_err("symlink-parent alias of managed state is rejected");
            assert!(!err.committed, "{err:?}");
            assert!(err.message.contains("managed"), "{err}");
        }
        assert_eq!(fs::read(&metadata_path).unwrap(), metadata_before);
        assert!(!alias_missing.exists() && !store.root().join("new-missing-alias.json").exists());

        // A symlink entry inside the managed tree (even pointing outside) must
        // not be replaced as a free external destination.
        let outside_target = outside.path().join("outside.json");
        fs::write(&outside_target, b"outside sentinel").expect("seed outside target");
        let inside_link = store.root().join("escape-link.json");
        symlink(&outside_target, &inside_link).expect("symlink inside managed tree");
        let err = guard
            .write(&inside_link, json.as_bytes())
            .expect_err("managed symlink entry is rejected");
        assert!(!err.committed, "{err:?}");
        assert!(
            fs::symlink_metadata(&inside_link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read(&outside_target).unwrap(),
            b"outside sentinel",
            "external symlink target must be untouched"
        );

        // Exact active slot through a symlinked parent is still allowed fresh.
        let workspace_alias = aliases.path().join("workspace-link");
        symlink(&workspace_dir, &workspace_alias).expect("symlink workspace dir");
        let active_alias = workspace_alias.join(active_path.file_name().unwrap());
        gate.save_copy_guard()
            .write(&active_alias, json.as_bytes())
            .expect("fresh alias of exact active slot succeeds");
        assert_eq!(fs::read(&active_path).unwrap(), json.as_bytes());
        assert_eq!(fs::read(&metadata_path).unwrap(), metadata_before);
    }

    #[test]
    fn local_draft_reads_cleanup_and_commits_reject_oversized_sparse_file_untouched() {
        let dir = tempfile::tempdir().expect("temp dir");
        let draft = dir.path().join("draft-graph.json");
        let oversized = MAX_GRAPH_FILE_BYTES as u64 + 1;
        {
            let file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&draft)
                .expect("create sparse draft");
            file.set_len(oversized)
                .expect("make sparse oversized draft");
        }
        let expected = GraphRevision::from_bytes(b"{}");
        assert!(
            read_local_draft_snapshot(&draft).is_err(),
            "snapshot must reject oversized sparse draft before reading"
        );
        assert!(
            read_local_draft_if_revision(&draft, &expected).is_err(),
            "revision lookup must reject oversized sparse draft"
        );
        assert!(
            remove_local_draft_if_revision(&draft, &expected).is_err(),
            "cleanup must reject oversized sparse draft"
        );

        let gate = AutosaveGate::new();
        gate.set_local_draft_authority(
            draft.clone(),
            local_draft_lock_path(&draft),
            GraphRevision::missing(),
        );
        let json = crate::graph::Graph::new().to_json().expect("json");
        let seq = gate.begin();
        assert!(
            gate.commit(seq, &draft, &json).is_err(),
            "autosave commit must reject oversized target"
        );
        let _seq = gate.begin();
        assert!(
            gate.flush(&draft, &json).is_err(),
            "sync flush must reject oversized target"
        );
        let err = gate
            .save_copy_guard()
            .write(&draft, json.as_bytes())
            .expect_err("Save As into oversized local draft must be rejected");
        assert!(!err.committed, "{err:?}");

        assert_eq!(
            fs::metadata(&draft).expect("draft still present").len(),
            oversized,
            "oversized sparse draft must remain byte-for-byte length untouched"
        );
        for entry in fs::read_dir(dir.path()).unwrap() {
            let path = entry.unwrap().path();
            assert_ne!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("tmp"),
                "no temporary files may remain: {}",
                path.display()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn local_draft_reads_cleanup_and_commits_refuse_symlink_and_nonregular_targets() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("temp dir");
        let outside = tempfile::tempdir().expect("outside dir");
        let target = outside.path().join("target.json");
        let valid = crate::graph::Graph::new().to_json().expect("json");
        fs::write(&target, &valid).expect("seed outside target");
        let draft = dir.path().join("draft-graph.json");
        symlink(&target, &draft).expect("seed draft symlink");
        let expected = GraphRevision::from_bytes(valid.as_bytes());
        assert!(read_local_draft_snapshot(&draft).is_err());
        assert!(read_local_draft_if_revision(&draft, &expected).is_err());
        assert!(remove_local_draft_if_revision(&draft, &expected).is_err());

        let gate = AutosaveGate::new();
        gate.set_local_draft_authority(
            draft.clone(),
            local_draft_lock_path(&draft),
            GraphRevision::missing(),
        );
        let json = crate::graph::Graph::new().to_json().expect("json");
        let seq = gate.begin();
        assert!(gate.commit(seq, &draft, &json).is_err());
        let _seq = gate.begin();
        assert!(gate.flush(&draft, &json).is_err());
        let err = gate
            .save_copy_guard()
            .write(&draft, json.as_bytes())
            .expect_err("symlink local draft must be refused");
        assert!(!err.committed, "{err:?}");
        assert!(
            fs::symlink_metadata(&draft)
                .unwrap()
                .file_type()
                .is_symlink(),
            "symlink target must not be replaced"
        );
        assert_eq!(fs::read(&target).unwrap(), valid.as_bytes());

        let dir_draft = dir.path().join("directory-draft");
        fs::create_dir(&dir_draft).expect("seed directory draft");
        assert!(read_local_draft_snapshot(&dir_draft).is_err());
        assert!(remove_local_draft_if_revision(&dir_draft, &expected).is_err());
        let gate = AutosaveGate::new();
        gate.set_local_draft_authority(
            dir_draft.clone(),
            local_draft_lock_path(&dir_draft),
            GraphRevision::missing(),
        );
        let seq = gate.begin();
        assert!(gate.commit(seq, &dir_draft, &json).is_err());
        assert!(dir_draft.is_dir());
    }
}
