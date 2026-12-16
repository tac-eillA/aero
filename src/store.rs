//! Local persistence for aero.
//!
//! Every piece of state lives in a private app-data directory
//! (`dirs::data_local_dir()/aero` by default), never in the selected workspace:
//!
//! ```text
//! <root>/settings.json
//! <root>/workspaces/<slug>-<hash>/memory.md
//! <root>/workspaces/<slug>-<hash>/graph.json   (owned by the graph module)
//! <root>/workspaces/<slug>-<hash>/conversations/<uuid>.json
//! ```
//!
//! Writes use a unique temporary file in the destination directory, `fsync`, an
//! atomic replacement, and a directory `fsync` (see [`crate::disk`]). State
//! files are parsed strictly: errors are returned to the caller and the on-disk
//! file is left untouched, so corrupt or credential-bearing state is never
//! silently replaced with defaults.

use std::collections::VecDeque;
use std::fmt;
use std::fs;
use std::io::{BufReader, ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde::de::{self, DeserializeOwned, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

use crate::disk;

/// Default local, OpenAI-compatible endpoint.
pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:11434/v1";

/// Maximum accepted on-disk and serialized size of `settings.json` (1 MiB).
pub const MAX_SETTINGS_BYTES: usize = 1024 * 1024;
/// Maximum accepted workspace memory/instructions size (1 MiB).
pub const MAX_MEMORY_BYTES: usize = 1024 * 1024;
/// Maximum accepted on-disk and serialized JSON size of one conversation
/// (64 MiB). A single ordinary chat turn is capped by the runner at 8 MiB of
/// payload; even if every byte needs a six-byte JSON escape (`U+0000`..`U+001F`)
/// that is 48 MiB, plus per-entry JSON metadata for the 65,536-event runner
/// ceiling, so one complete accepted turn always fits in a fresh conversation.
pub const MAX_CONVERSATION_BYTES: usize = 64 * 1024 * 1024;
/// Maximum accepted number of entries in one conversation. The ordinary runner
/// permits 65,536 events; persisted transcript entries are at most one per
/// event plus the turn's user entry and stop/storage markers.
pub const MAX_CONVERSATION_ENTRIES: usize = 65_536 + 16;

/// Conservative JSON metadata allowance for the conversation envelope (id,
/// escaped name, timestamps, `entries` array brackets and whitespace).
pub const CONVERSATION_JSON_METADATA_RESERVE: usize = 2_048;
/// Conservative per-entry JSON metadata allowance (indentation, kind,
/// timestamp, commas, quotes). Actual pretty-printed metadata is smaller.
pub const TRANSCRIPT_ENTRY_JSON_OVERHEAD_RESERVE: usize = 128;

/// Configurable conversation storage budgets. The defaults match the public
/// `MAX_CONVERSATION_*` constants; tests and portable setups may lower or raise
/// them without changing the file format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConversationLimits {
    pub max_bytes: usize,
    pub max_entries: usize,
}

impl Default for ConversationLimits {
    fn default() -> Self {
        Self {
            max_bytes: MAX_CONVERSATION_BYTES,
            max_entries: MAX_CONVERSATION_ENTRIES,
        }
    }
}

impl ConversationLimits {
    /// Upper bound for the JSON cost of all entries of a fresh conversation,
    /// leaving the envelope metadata allowance unused.
    pub fn fresh_entries_budget(&self) -> usize {
        self.max_bytes
            .saturating_sub(CONVERSATION_JSON_METADATA_RESERVE)
    }
}

const APP_DIR: &str = "aero";
const SETTINGS_FILE: &str = "settings.json";
const WORKSPACES_DIR: &str = "workspaces";
const CONVERSATIONS_DIR: &str = "conversations";
const MEMORY_FILE: &str = "memory.md";
const GRAPH_FILE: &str = "graph.json";
const WORKSPACE_LOCK_FILE: &str = ".aero-store.lock";
const LOCK_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);
const LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
const CANVASES_DIR: &str = "canvases";

/// RAII guard for an advisory lock on a regular state lock file.
pub(crate) struct FileLockGuard {
    file: fs::File,
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Acquire an exclusive advisory lock, waiting briefly for another process or
/// handle and failing with guidance instead of hanging the caller forever.
pub(crate) fn lock_file_exclusive(path: &Path) -> Result<FileLockGuard> {
    let file = disk::open_private_lock_file(path)
        .with_context(|| format!("lock state file {}", path.display()))?;
    let deadline = std::time::Instant::now() + LOCK_TIMEOUT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(FileLockGuard { file }),
            Err(fs::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    bail!(
                        "timed out waiting for state lock {}; another operation is in progress, try again",
                        path.display()
                    );
                }
                std::thread::sleep(LOCK_RETRY_INTERVAL);
            }
            Err(fs::TryLockError::Error(error)) => {
                return Err(error).with_context(|| format!("lock state file {}", path.display()));
            }
        }
    }
}

/// User preferences persisted in `<root>/settings.json`.
///
/// Only the *name* of an environment variable is stored for authentication;
/// credential values and URLs with embedded credentials are rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Last workspace directory chosen by the user.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_workspace: Option<PathBuf>,
    /// Selected backend/source identifier.
    pub source: String,
    /// Selected model identifier.
    pub model: String,
    /// Base URL of the local OpenAI-compatible server.
    pub base_url: String,
    /// Name of the environment variable holding the API key, e.g. `OPENAI_API_KEY`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Optional user guidance/instructions applied to future prompts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guidance: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            last_workspace: None,
            source: String::new(),
            model: String::new(),
            base_url: DEFAULT_BASE_URL.to_owned(),
            api_key_env: None,
            guidance: None,
        }
    }
}

/// Stable, validated identifier for a conversation (UUID v4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ConversationId(Uuid);

impl ConversationId {
    /// Generate a new random conversation identifier.
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for ConversationId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for ConversationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for ConversationId {
    type Err = uuid::Error;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        Uuid::parse_str(value).map(Self)
    }
}

/// Author of a transcript entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    User,
    Assistant,
    Tool,
    Error,
}

/// One piece of a conversation transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptEntry {
    pub kind: EntryKind,
    /// Unix timestamp in milliseconds.
    pub timestamp_ms: u64,
    pub text: String,
}

impl TranscriptEntry {
    /// Create an entry stamped with the current time.
    pub fn new(kind: EntryKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            timestamp_ms: now_ms(),
            text: text.into(),
        }
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self::new(EntryKind::User, text)
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self::new(EntryKind::Assistant, text)
    }

    pub fn tool(text: impl Into<String>) -> Self {
        Self::new(EntryKind::Tool, text)
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self::new(EntryKind::Error, text)
    }
}

/// A named conversation and its complete transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Conversation {
    pub id: ConversationId,
    pub name: String,
    /// Unix timestamp in milliseconds.
    pub created_at_ms: u64,
    /// Unix timestamp in milliseconds.
    pub updated_at_ms: u64,
    pub entries: Vec<TranscriptEntry>,
}

/// Lightweight conversation row for the UI sidebar; newest update first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationSummary {
    pub id: ConversationId,
    pub name: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub entry_count: usize,
}

impl From<&Conversation> for ConversationSummary {
    fn from(conversation: &Conversation) -> Self {
        Self {
            id: conversation.id,
            name: conversation.name.clone(),
            created_at_ms: conversation.created_at_ms,
            updated_at_ms: conversation.updated_at_ms,
            entry_count: conversation.entries.len(),
        }
    }
}

/// Why a completed turn was written to a new continuation conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinuationReason {
    /// The previous conversation was already near its byte or entry budget.
    PreviousChatFull,
    /// The completed turn itself was too large for one conversation until
    /// adjacent same-kind entries were coalesced into bounded entries.
    TurnCoalesced,
}

/// Details about a continuation conversation created for one appended turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinuationInfo {
    pub previous_id: ConversationId,
    pub previous_name: String,
    pub reason: ContinuationReason,
}

/// Result of appending one turn, possibly into a fresh continuation chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppendTurnOutcome {
    pub conversation: Conversation,
    pub warning: Option<String>,
    pub continued_from: Option<ContinuationInfo>,
}

/// A completed turn cannot fit even an empty conversation after bounded
/// coalescing. The caller must preserve/recover the tail instead of retrying
/// the same write forever.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnStorageLimitError {
    pub message: String,
    pub required_entries: usize,
    pub required_bytes: usize,
    pub max_entries: usize,
    pub max_bytes: usize,
}

impl fmt::Display for TurnStorageLimitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TurnStorageLimitError {}

/// Exact UTF-8 length serde_json adds for the *contents* of a JSON string,
/// excluding the surrounding quotes. Control characters below U+0020 use
/// short escapes when available and six-byte `\u00XX` escapes otherwise;
/// quotes and backslashes are escaped; all other valid UTF-8 bytes stay raw.
pub fn json_escaped_text_bytes(text: &str) -> usize {
    let mut bytes = 0usize;
    for &byte in text.as_bytes() {
        bytes = bytes.saturating_add(match byte {
            b'"' | b'\\' => 2,
            0x08 | 0x09 | 0x0a | 0x0c | 0x0d => 2,
            0x00..=0x1f => 6,
            _ => 1,
        });
    }
    bytes
}

/// Conservative upper bound on one pretty-printed transcript entry's JSON
/// bytes including its text escaping, metadata, indentation and separators.
pub fn transcript_text_storage_upper_bound(text: &str) -> usize {
    TRANSCRIPT_ENTRY_JSON_OVERHEAD_RESERVE.saturating_add(json_escaped_text_bytes(text))
}

/// Conservative upper bound for a persisted transcript entry.
pub fn transcript_entry_storage_upper_bound(entry: &TranscriptEntry) -> usize {
    transcript_text_storage_upper_bound(&entry.text)
}

/// Merge adjacent same-kind non-user entries into one entry without dropping
/// any text. A newline separates merged texts only when both sides are
/// non-empty. Callers decide when this bounded representation is needed.
pub fn coalesce_adjacent_entries_preserving_text(
    entries: &[TranscriptEntry],
) -> Vec<TranscriptEntry> {
    let mut out: Vec<TranscriptEntry> = Vec::with_capacity(entries.len());
    for entry in entries {
        if let Some(last) = out.last_mut()
            && last.kind == entry.kind
            && entry.kind != EntryKind::User
        {
            if !last.text.is_empty() && !entry.text.is_empty() {
                last.text.push('\n');
            }
            last.text.push_str(&entry.text);
            last.timestamp_ms = last.timestamp_ms.min(entry.timestamp_ms);
        } else {
            out.push(entry.clone());
        }
    }
    out
}

/// Character budgets for [`AgentContext`]. Limits are measured in Unicode
/// scalar values, not model-specific tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextLimits {
    /// Maximum number of recent transcript entries included.
    pub max_history_entries: usize,
    /// Maximum total characters of history lines, including `"Role: "` prefixes.
    pub max_history_chars: usize,
    /// Maximum characters of text kept from any single history entry.
    pub max_entry_chars: usize,
}

impl Default for ContextLimits {
    fn default() -> Self {
        Self {
            max_history_entries: 12,
            max_history_chars: 6000,
            max_entry_chars: 2000,
        }
    }
}

/// One prior transcript entry selected for the model context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextMessage {
    pub kind: EntryKind,
    pub text: String,
}

/// Model-independent input for a stateless agent backend.
///
/// Guidance, workspace memory, and the new user prompt are never truncated.
/// History is compacted newest-first, then restored to chronological order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentContext {
    pub guidance: String,
    pub memory: String,
    pub history: Vec<ContextMessage>,
    /// The new user prompt, always supplied in full.
    pub prompt: String,
    /// Number of prior entries left out entirely due to the context limits.
    pub omitted_history: usize,
}

impl AgentContext {
    /// Build a context from its parts. Long history entries are clipped and end
    /// with `…`; oldest entries are omitted first.
    pub fn build(
        guidance: &str,
        memory: &str,
        history: &[TranscriptEntry],
        prompt: &str,
        limits: &ContextLimits,
    ) -> Self {
        let (history, omitted_history) = compact_history(history, limits);
        Self {
            guidance: guidance.to_owned(),
            memory: memory.to_owned(),
            history,
            prompt: prompt.to_owned(),
            omitted_history,
        }
    }

    /// Render a plain-text prompt suitable for any stateless backend.
    pub fn render(&self) -> String {
        let mut sections = Vec::new();
        let guidance = self.guidance.trim();
        if !guidance.is_empty() {
            sections.push(format!("Guidance:\n{guidance}"));
        }
        let memory = self.memory.trim();
        if !memory.is_empty() {
            sections.push(format!("Workspace memory:\n{memory}"));
        }
        if !self.history.is_empty() {
            let mut section = String::from("Recent conversation:");
            for message in &self.history {
                section.push('\n');
                section.push_str(kind_label(message.kind));
                section.push_str(": ");
                section.push_str(&message.text);
            }
            sections.push(section);
        }
        sections.push(format!("User request:\n{}", self.prompt));
        sections.join("\n\n")
    }
}

/// Handle to aero's private local state directory.
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
    limits: ConversationLimits,
}

impl Store {
    /// Open the default store at `dirs::data_local_dir()/aero`.
    pub fn open() -> Result<Self> {
        let data = dirs::data_local_dir()
            .ok_or_else(|| anyhow!("local app data directory is unavailable"))?;
        Self::open_at(data.join(APP_DIR))
    }

    /// Open a store at an explicit app-data root (used by tests and portable setups).
    pub fn open_at(root: impl Into<PathBuf>) -> Result<Self> {
        Self::open_at_with_limits(root, ConversationLimits::default())
    }

    /// Open a store with explicit conversation storage budgets. Other state
    /// (`settings.json`, workspace memory) keeps its public bounded limits.
    pub fn open_at_with_limits(
        root: impl Into<PathBuf>,
        limits: ConversationLimits,
    ) -> Result<Self> {
        if limits.max_bytes == 0 || limits.max_entries == 0 {
            bail!("conversation limits must be non-zero");
        }
        let root = root.into();
        if root.as_os_str().is_empty() {
            bail!("app data root cannot be empty");
        }
        match fs::symlink_metadata(&root) {
            Ok(_) => disk::ensure_private_dir(&root)
                .with_context(|| format!("prepare private app data root {}", root.display()))?,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                disk::create_private_dir_all(&root)
                    .with_context(|| format!("create directory {}", root.display()))?;
                disk::ensure_private_dir(&root)
                    .with_context(|| format!("prepare private app data root {}", root.display()))?;
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect app data root {}", root.display()));
            }
        }
        let root = disk::canonicalize(&root)
            .with_context(|| format!("resolve app data root {}", root.display()))?;
        let store = Self { root, limits };
        reap_managed_temp_snapshots(&store.root);
        Ok(store)
    }

    /// Canonical app-data root used by this store.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Conversation storage budgets used by this handle.
    pub fn conversation_limits(&self) -> ConversationLimits {
        self.limits
    }

    /// Builder-style override for conversation storage budgets.
    pub fn with_conversation_limits(mut self, limits: ConversationLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Load settings. A missing file yields defaults; malformed or invalid
    /// settings are reported without modifying the file.
    pub fn load_settings(&self) -> Result<Settings> {
        let path = self.root.join(SETTINGS_FILE);
        let _ = disk::reap_stale_atomic_temps(&self.root);
        match read_optional_json::<Settings>(&path, MAX_SETTINGS_BYTES)? {
            Some(mut settings) => {
                validate_settings(&settings)
                    .with_context(|| format!("invalid settings in {}", path.display()))?;
                if let Some(last_workspace) = settings.last_workspace.as_mut() {
                    *last_workspace = disk::normalize_loaded_path(last_workspace);
                }
                Ok(settings)
            }
            None => Ok(Settings::default()),
        }
    }

    /// Validate and atomically persist settings. On error, previous settings
    /// remain untouched.
    pub fn save_settings(&self, settings: &Settings) -> Result<()> {
        validate_settings(settings)?;
        let path = self.root.join(SETTINGS_FILE);
        let _ = disk::reap_stale_atomic_temps(&self.root);
        write_state_json(
            &path,
            settings,
            MAX_SETTINGS_BYTES,
            "settings",
            "Shorten the guidance or other settings fields before retrying.",
        )
        .map(|_warning| ())
    }

    /// Path of the plain-text memory/instructions file for a workspace.
    fn memory_path(&self, workspace: &Path) -> Result<PathBuf> {
        Ok(self.workspace_dir(workspace)?.join(MEMORY_FILE))
    }

    /// Load workspace-scoped plain-text memory. Missing memory is an empty string;
    /// unreadable or non-UTF-8 files are errors.
    pub fn load_memory(&self, workspace: &Path) -> Result<String> {
        let path = self.memory_path(workspace)?;
        if let Some(parent) = path.parent() {
            let _ = disk::reap_stale_atomic_temps(parent);
        }
        let Some(bytes) = read_private_bytes(
            &path,
            MAX_MEMORY_BYTES,
            "workspace memory",
            "Shorten the memory file before retrying.",
        )?
        else {
            return Ok(String::new());
        };
        String::from_utf8(bytes)
            .with_context(|| format!("read workspace memory {} (invalid UTF-8)", path.display()))
    }

    /// Atomically persist workspace-scoped plain-text memory/instructions.
    pub fn save_memory(&self, workspace: &Path, text: &str) -> Result<()> {
        let path = self.memory_path(workspace)?;
        if text.len() > MAX_MEMORY_BYTES {
            bail!(
                "workspace memory {} is {} bytes, exceeding the {MAX_MEMORY_BYTES} byte limit; nothing was written and the existing file was left untouched. Shorten the memory before saving.",
                path.display(),
                text.len()
            );
        }
        if let Some(parent) = path.parent() {
            let _ = disk::reap_stale_atomic_temps(parent);
        }
        commit_bytes(&path, text.as_bytes(), "workspace memory").map(|_warning| ())
    }

    /// Path reserved for the workspace's graph file. The store only creates the
    /// containing directory; the graph module owns the file itself.
    pub fn graph_path(&self, workspace: &Path) -> Result<PathBuf> {
        Ok(self.workspace_dir(workspace)?.join(GRAPH_FILE))
    }

    /// Create and persist a new empty conversation in the workspace.
    pub fn create_conversation(&self, workspace: &Path, name: &str) -> Result<Conversation> {
        self.create_conversation_with_warning(workspace, name)
            .map(|(conversation, _warning)| conversation)
    }

    /// Create and persist a new empty conversation, returning an optional
    /// durability warning when the file committed but its directory could not
    /// be synced. A `Some` warning still means the create committed once and
    /// must not be retried.
    pub fn create_conversation_with_warning(
        &self,
        workspace: &Path,
        name: &str,
    ) -> Result<(Conversation, Option<String>)> {
        let name = name.trim();
        if name.is_empty() {
            bail!("conversation name cannot be empty");
        }
        let now = now_ms();
        let conversation = Conversation {
            id: ConversationId::new(),
            name: name.to_owned(),
            created_at_ms: now,
            updated_at_ms: now,
            entries: Vec::new(),
        };
        let path = self.conversation_path(workspace, conversation.id)?;
        let warning = write_conversation(&path, &conversation, self.limits)?;
        Ok((conversation, warning))
    }

    /// List conversation summaries, most recently updated first. Corrupt state
    /// files fail the whole listing rather than silently disappearing.
    pub fn list_conversations(&self, workspace: &Path) -> Result<Vec<ConversationSummary>> {
        let dir = self.conversations_dir(workspace)?;
        let _ = disk::reap_stale_atomic_temps(&dir);
        let mut summaries = Vec::new();
        let entries = fs::read_dir(&dir)
            .with_context(|| format!("read conversations directory {}", dir.display()))?;
        for entry in entries {
            let entry = entry.with_context(|| format!("read entry in {}", dir.display()))?;
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let id = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| stem.parse::<ConversationId>().ok())
                .ok_or_else(|| anyhow!("unexpected conversation file {}", path.display()))?;
            let summary = load_conversation_summary_file(&path, self.limits)?
                .ok_or_else(|| anyhow!("conversation file vanished: {}", path.display()))?;
            if summary.id != id {
                bail!(
                    "conversation file {} contains id {} instead of {id}",
                    path.display(),
                    summary.id
                );
            }
            summaries.push(summary);
        }
        summaries.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| b.created_at_ms.cmp(&a.created_at_ms))
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(summaries)
    }

    /// Load one conversation from the workspace.
    pub fn open_conversation(&self, workspace: &Path, id: ConversationId) -> Result<Conversation> {
        let path = self.conversation_path(workspace, id)?;
        if let Some(parent) = path.parent() {
            let _ = disk::reap_stale_atomic_temps(parent);
        }
        self.read_conversation(&path, id)
    }

    /// Append a completed turn's entries and persist them in one atomic write.
    /// Returns the updated conversation; on failure the stored transcript is
    /// unchanged and the error should be surfaced by the UI.
    pub fn append_turn(
        &self,
        workspace: &Path,
        id: ConversationId,
        entries: &[TranscriptEntry],
    ) -> Result<Conversation> {
        self.append_turn_with_warning(workspace, id, entries)
            .map(|(conversation, _warning)| conversation)
    }

    /// Append a completed turn's entries and persist them in one atomic write,
    /// returning an optional durability warning when the replacement committed
    /// but the directory could not be synced. A `Some` warning still means the
    /// turn was saved once and must not be retried.
    pub fn append_turn_with_warning(
        &self,
        workspace: &Path,
        id: ConversationId,
        entries: &[TranscriptEntry],
    ) -> Result<(Conversation, Option<String>)> {
        let outcome = self.append_turn_continuing_with_warning(workspace, id, entries, None)?;
        Ok((outcome.conversation, outcome.warning))
    }

    /// Append a completed turn, atomically continuing into a new conversation
    /// in the same workspace when the existing conversation is already near
    /// its byte or entry budget.
    ///
    /// The previous conversation is left untouched. Continuation naming is
    /// supplied by the caller when available (preserving dedicated Ask/Build
    /// chat prefixes); otherwise a safe ` (continued)` name derived from the
    /// previous chat is used. Only the supplied transcript entries are written:
    /// callers never pass an expanded or value-bearing request prompt here.
    /// If `entries` alone cannot fit a fresh conversation, adjacent same-kind
    /// entries are coalesced without dropping text; if that still cannot fit, a
    /// typed [`TurnStorageLimitError`] is returned so the app can recover the
    /// tail rather than retry forever.
    pub fn append_turn_continuing_with_warning(
        &self,
        workspace: &Path,
        id: ConversationId,
        entries: &[TranscriptEntry],
        continuation_name: Option<&str>,
    ) -> Result<AppendTurnOutcome> {
        if entries.is_empty() {
            bail!("cannot persist an empty turn");
        }
        let _lock = lock_file_exclusive(&self.workspace_lock_path(workspace)?)?;
        let path = self.conversation_path(workspace, id)?;
        let conversation = self.read_conversation(&path, id)?;
        let updated_at = now_ms().max(conversation.updated_at_ms);

        if append_fits(&conversation, entries, updated_at, self.limits)? {
            let mut updated = conversation.clone();
            updated.entries.extend_from_slice(entries);
            updated.updated_at_ms = updated_at;
            let warning = write_conversation(&path, &updated, self.limits)?;
            return Ok(AppendTurnOutcome {
                conversation: updated,
                warning,
                continued_from: None,
            });
        }

        // Try the exact turn as-is in a fresh continuation first, then bounded
        // coalescing if needed. The turn is never truncated.
        let derived_name = continuation_name
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| default_continuation_name(&conversation.name));
        let now = now_ms();
        let fresh = |name: String, entries: &[TranscriptEntry]| Conversation {
            id: ConversationId::new(),
            name,
            created_at_ms: now,
            updated_at_ms: now,
            entries: entries.to_vec(),
        };

        let mut candidate_entries: Vec<TranscriptEntry> = entries.to_vec();
        let mut reason = ContinuationReason::PreviousChatFull;
        let mut candidate = fresh(derived_name.clone(), &candidate_entries);
        if !conversation_fits(&candidate, self.limits)? {
            candidate_entries = coalesce_adjacent_entries_preserving_text(entries);
            reason = ContinuationReason::TurnCoalesced;
            candidate = fresh(derived_name, &candidate_entries);
            if !conversation_fits(&candidate, self.limits)? {
                let required_bytes = measure_conversation_bytes(&candidate)?;
                let required_entries = candidate.entries.len();
                return Err(anyhow::Error::new(TurnStorageLimitError {
                    message: format!(
                        "this turn needs {required_entries} entries and {required_bytes} serialized bytes, exceeding the per-conversation entry limit of {} entries and {} byte limit even in a new chat; nothing was written and existing chats were left untouched. A full recovery copy can be saved instead",
                        self.limits.max_entries, self.limits.max_bytes
                    ),
                    required_entries,
                    required_bytes,
                    max_entries: self.limits.max_entries,
                    max_bytes: self.limits.max_bytes,
                }));
            }
        }

        let new_path = self.conversation_path(workspace, candidate.id)?;
        let warning = write_conversation(&new_path, &candidate, self.limits)?;
        Ok(AppendTurnOutcome {
            conversation: candidate,
            warning,
            continued_from: Some(ContinuationInfo {
                previous_id: id,
                previous_name: conversation.name,
                reason,
            }),
        })
    }

    /// Write a complete human-readable copy of a turn that could not be stored
    /// in a conversation (exceptional permanent storage-limit case). The copy
    /// lives under the private app-data root, never in the workspace, and
    /// preserves every entry's exact text without truncation. Returns the path
    /// and any committed durability warning.
    pub fn save_exceptional_tail_copy(
        &self,
        conversation_id: ConversationId,
        entries: &[TranscriptEntry],
    ) -> Result<(PathBuf, Option<String>)> {
        let dir = self.root.join("recovered-turns");
        disk::create_private_dir_all(&dir)
            .with_context(|| format!("create recovered turn directory {}", dir.display()))?;
        disk::ensure_private_dir(&dir)
            .with_context(|| format!("prepare recovered turn directory {}", dir.display()))?;
        let path = dir.join(format!("{conversation_id}-{}.txt", now_ms()));
        let mut text = String::from(
            "aero recovered an exceptional unsaved chat turn.\nThis copy preserves the exact text; nothing was truncated.\n\n",
        );
        for (index, entry) in entries.iter().enumerate() {
            text.push_str(&format!(
                "--- entry {} · {:?} · timestamp_ms={} ---\n",
                index + 1,
                entry.kind,
                entry.timestamp_ms
            ));
            text.push_str(&entry.text);
            text.push_str("\n\n");
        }
        let warning = commit_bytes(&path, text.as_bytes(), "recovered chat turn")?;
        Ok((path, warning))
    }

    /// Delete one conversation. Missing conversations are reported as errors;
    /// all other conversations and workspace memory are untouched.
    pub fn delete_conversation(&self, workspace: &Path, id: ConversationId) -> Result<()> {
        self.delete_conversation_with_warning(workspace, id)
            .map(|_warning| ())
    }

    /// Delete one conversation, returning an optional durability warning when
    /// the removal committed but the directory could not be synced. A `Some`
    /// warning still means the conversation was removed once and must not be
    /// retried as a fresh delete.
    pub fn delete_conversation_with_warning(
        &self,
        workspace: &Path,
        id: ConversationId,
    ) -> Result<Option<String>> {
        let _lock = lock_file_exclusive(&self.workspace_lock_path(workspace)?)?;
        let path = self.conversation_path(workspace, id)?;
        match disk::open_private_file_if_exists(&path) {
            Ok(Some(_file)) => {}
            Ok(None) => return Err(anyhow!("conversation {id} not found")),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect conversation {}", path.display()));
            }
        }
        match fs::remove_file(&path) {
            Ok(()) => {
                let parent = path.parent().ok_or_else(|| {
                    anyhow!("conversation path has no parent: {}", path.display())
                })?;
                match disk::sync_dir(parent) {
                    Ok(()) => Ok(None),
                    Err(error) => Ok(Some(format!(
                        "conversation {id} at {} was deleted, but syncing directory {} failed ({error}); the deletion is already committed on disk, so do not retry it, though it may not survive a sudden power loss.",
                        path.display(),
                        parent.display()
                    ))),
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                Err(anyhow!("conversation {id} not found"))
            }
            Err(error) => {
                Err(error).with_context(|| format!("delete conversation {}", path.display()))
            }
        }
    }

    /// Build a model-independent context for a new prompt from persisted state:
    /// settings guidance, workspace memory, compacted recent transcript entries,
    /// and the new user prompt in full.
    pub fn build_context(
        &self,
        workspace: &Path,
        conversation_id: ConversationId,
        new_prompt: &str,
        limits: &ContextLimits,
    ) -> Result<AgentContext> {
        let settings = self.load_settings()?;
        let path = self.conversation_path(workspace, conversation_id)?;
        let retain = tail_retention(limits);
        let tail = read_conversation_tail(&path, conversation_id, retain, self.limits)?;
        let memory = self.load_memory(workspace)?;
        let entries: Vec<TranscriptEntry> = tail.entries.into_iter().collect();
        let mut context = AgentContext::build(
            settings.guidance.as_deref().unwrap_or(""),
            &memory,
            &entries,
            new_prompt,
            limits,
        );
        context.omitted_history = tail.total.saturating_sub(context.history.len());
        Ok(context)
    }

    fn workspace_dir(&self, workspace: &Path) -> Result<PathBuf> {
        let canonical = disk::canonicalize(workspace)
            .with_context(|| format!("resolve workspace {}", workspace.display()))?;
        if !canonical.is_dir() {
            bail!("workspace is not a directory: {}", canonical.display());
        }
        // Hash the historical canonical spelling so existing Windows workspace
        // identities (which used the verbatim `\\?\` form) keep resolving.
        let identity = disk::workspace_identity_path(workspace)
            .with_context(|| format!("resolve workspace {}", workspace.display()))?;
        let dir = self
            .root
            .join(WORKSPACES_DIR)
            .join(workspace_key(&identity));
        self.ensure_managed_dir(&dir)?;
        Ok(dir)
    }

    fn conversations_dir(&self, workspace: &Path) -> Result<PathBuf> {
        let dir = self.workspace_dir(workspace)?.join(CONVERSATIONS_DIR);
        self.ensure_managed_dir(&dir)?;
        Ok(dir)
    }

    fn ensure_managed_dir(&self, dir: &Path) -> Result<()> {
        let relative = dir.strip_prefix(&self.root).map_err(|_| {
            anyhow!(
                "managed directory {} is outside app data root {}",
                dir.display(),
                self.root.display()
            )
        })?;
        let mut current = self.root.clone();
        for component in relative.components() {
            match component {
                Component::Normal(part) => {
                    current.push(part);
                    disk::ensure_private_dir(&current).with_context(|| {
                        format!("prepare private directory {}", current.display())
                    })?;
                }
                Component::CurDir => {}
                _ => bail!(
                    "invalid path component in managed directory {}",
                    dir.display()
                ),
            }
        }
        Ok(())
    }

    fn workspace_lock_path(&self, workspace: &Path) -> Result<PathBuf> {
        Ok(self.workspace_dir(workspace)?.join(WORKSPACE_LOCK_FILE))
    }

    fn conversation_path(&self, workspace: &Path, id: ConversationId) -> Result<PathBuf> {
        Ok(self
            .conversations_dir(workspace)?
            .join(format!("{id}.json")))
    }

    fn read_conversation(&self, path: &Path, id: ConversationId) -> Result<Conversation> {
        let conversation = load_conversation_file(path, self.limits)?
            .ok_or_else(|| anyhow!("conversation {id} not found"))?;
        if conversation.id != id {
            bail!(
                "conversation file {} contains id {} instead of {id}",
                path.display(),
                conversation.id
            );
        }
        Ok(conversation)
    }
}

fn validate_settings(settings: &Settings) -> Result<()> {
    validate_base_url(&settings.base_url)?;
    if let Some(name) = &settings.api_key_env {
        validate_env_name(name)
            .context("api_key_env must hold an environment variable NAME, not a credential")?;
    }
    Ok(())
}

fn validate_base_url(url: &str) -> Result<()> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .ok_or_else(|| anyhow!("base_url must start with http:// or https://"))?;
    if rest.is_empty() || rest.starts_with('/') || url.chars().any(char::is_whitespace) {
        bail!("base_url must be an http:// or https:// URL without whitespace");
    }
    if rest.contains(['?', '#']) {
        bail!("base_url must not contain a query string or fragment");
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        bail!("base_url must include a host");
    }
    if authority.contains('@') {
        bail!("base_url must not embed credentials");
    }
    Ok(())
}

fn validate_env_name(name: &str) -> Result<()> {
    if name.is_empty() || name.trim() != name {
        bail!(
            "expected an ASCII environment variable name such as OPENAI_API_KEY, without whitespace"
        );
    }
    let validated =
        crate::agent::validate_key_env_name(name).map_err(|message| anyhow!("{message}"))?;
    if validated != name {
        bail!("expected an ASCII environment variable name such as OPENAI_API_KEY");
    }
    Ok(())
}

fn kind_label(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::User => "User",
        EntryKind::Assistant => "Assistant",
        EntryKind::Tool => "Tool",
        EntryKind::Error => "Error",
    }
}

fn compact_history(
    entries: &[TranscriptEntry],
    limits: &ContextLimits,
) -> (Vec<ContextMessage>, usize) {
    let mut newest_first = Vec::new();
    let mut remaining = limits.max_history_chars;
    if limits.max_entry_chars > 0 {
        for entry in entries.iter().rev() {
            if newest_first.len() >= limits.max_history_entries {
                break;
            }
            let prefix_chars = kind_label(entry.kind).chars().count() + 2; // "Role: "
            if remaining <= prefix_chars {
                break;
            }
            let available = (remaining - prefix_chars).min(limits.max_entry_chars);
            let text = clip_chars(&entry.text, available);
            remaining -= prefix_chars + text.chars().count();
            newest_first.push(ContextMessage {
                kind: entry.kind,
                text,
            });
        }
    }
    let omitted_history = entries.len().saturating_sub(newest_first.len());
    newest_first.reverse();
    (newest_first, omitted_history)
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    if max_chars == 0 {
        return String::new();
    }
    let mut clipped: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    clipped.push('…');
    clipped
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

struct BoundedWriter {
    bytes: Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl BoundedWriter {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
            exceeded: false,
        }
    }
}

impl Write for BoundedWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.len() > self.limit.saturating_sub(self.bytes.len()) {
            self.exceeded = true;
            return Err(std::io::Error::other(
                "state serialization size limit exceeded",
            ));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct CountingWriter {
    bytes: usize,
    limit: usize,
    exceeded: bool,
}

impl CountingWriter {
    fn new(limit: usize) -> Self {
        Self {
            bytes: 0,
            limit,
            exceeded: false,
        }
    }
}

impl Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.len() > self.limit.saturating_sub(self.bytes) {
            self.exceeded = true;
            return Err(std::io::Error::other(
                "state serialization size limit exceeded",
            ));
        }
        self.bytes = self.bytes.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Borrowed view of a conversation with a pending turn appended. Serializing
/// this through [`CountingWriter`] accounts exact JSON escaping, pretty
/// indentation, metadata and per-entry bytes without materializing giant JSON
/// on the UI thread.
struct ConversationAppendView<'a> {
    conversation: &'a Conversation,
    entries: &'a [TranscriptEntry],
    updated_at_ms: u64,
}

struct ChainedEntries<'a> {
    first: &'a [TranscriptEntry],
    second: &'a [TranscriptEntry],
}

impl Serialize for ChainedEntries<'_> {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut seq = serializer.serialize_seq(Some(self.first.len() + self.second.len()))?;
        for entry in self.first.iter().chain(self.second.iter()) {
            seq.serialize_element(entry)?;
        }
        seq.end()
    }
}

impl Serialize for ConversationAppendView<'_> {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut map = serializer.serialize_map(Some(5))?;
        map.serialize_entry("id", &self.conversation.id)?;
        map.serialize_entry("name", &self.conversation.name)?;
        map.serialize_entry("created_at_ms", &self.conversation.created_at_ms)?;
        map.serialize_entry("updated_at_ms", &self.updated_at_ms)?;
        map.serialize_entry(
            "entries",
            &ChainedEntries {
                first: &self.conversation.entries,
                second: self.entries,
            },
        )?;
        map.end()
    }
}

/// Count the exact serialized file bytes (including the trailing newline) of a
/// conversation, stopping early with `Ok(None)` once `limit` is exceeded.
fn conversation_serialized_bytes(
    conversation: &Conversation,
    limit: usize,
) -> Result<Option<usize>> {
    let mut writer = CountingWriter::new(limit);
    let result = serde_json::to_writer_pretty(&mut writer, conversation);
    if writer.exceeded {
        return Ok(None);
    }
    result.context("serialize conversation")?;
    if writer.write_all(b"\n").is_err() || writer.exceeded {
        return Ok(None);
    }
    Ok(Some(writer.bytes))
}

fn append_serialized_bytes(
    conversation: &Conversation,
    entries: &[TranscriptEntry],
    updated_at_ms: u64,
    limit: usize,
) -> Result<Option<usize>> {
    let view = ConversationAppendView {
        conversation,
        entries,
        updated_at_ms,
    };
    let mut writer = CountingWriter::new(limit);
    let result = serde_json::to_writer_pretty(&mut writer, &view);
    if writer.exceeded {
        return Ok(None);
    }
    result.context("serialize conversation")?;
    if writer.write_all(b"\n").is_err() || writer.exceeded {
        return Ok(None);
    }
    Ok(Some(writer.bytes))
}

fn measure_conversation_bytes(conversation: &Conversation) -> Result<usize> {
    let mut writer = CountingWriter::new(usize::MAX);
    serde_json::to_writer_pretty(&mut writer, conversation).context("serialize conversation")?;
    writer.write_all(b"\n").context("serialize conversation")?;
    Ok(writer.bytes)
}

fn conversation_fits(conversation: &Conversation, limits: ConversationLimits) -> Result<bool> {
    if conversation.entries.len() > limits.max_entries {
        return Ok(false);
    }
    Ok(conversation_serialized_bytes(conversation, limits.max_bytes)?.is_some())
}

fn append_fits(
    conversation: &Conversation,
    entries: &[TranscriptEntry],
    updated_at_ms: u64,
    limits: ConversationLimits,
) -> Result<bool> {
    let Some(new_count) = conversation.entries.len().checked_add(entries.len()) else {
        return Ok(false);
    };
    if new_count > limits.max_entries {
        return Ok(false);
    }
    Ok(append_serialized_bytes(conversation, entries, updated_at_ms, limits.max_bytes)?.is_some())
}

fn default_continuation_name(previous: &str) -> String {
    const SUFFIX: &str = " (continued)";
    const MAX_CHARS: usize = 60;
    let mut base = previous.trim();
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
    let max_base_chars = MAX_CHARS.saturating_sub(SUFFIX.chars().count());
    let mut clipped: String = base
        .chars()
        .filter(|ch| !ch.is_control())
        .take(max_base_chars)
        .collect();
    while clipped.ends_with(' ') {
        clipped.pop();
    }
    if clipped.is_empty() {
        clipped.push_str("Chat");
    }
    format!("{clipped}{SUFFIX}")
}

fn serialize_state_bounded<T: Serialize>(
    value: &T,
    max_bytes: usize,
    what: &str,
    guidance: &str,
) -> Result<Vec<u8>> {
    let mut writer = BoundedWriter::new(max_bytes);
    let result = serde_json::to_writer_pretty(&mut writer, value);
    if writer.exceeded {
        bail!(
            "{what} is too large: it exceeds the {max_bytes} byte limit; nothing was written and the existing state was left untouched. {guidance}"
        );
    }
    result.with_context(|| format!("serialize {what}"))?;
    if writer.write_all(b"\n").is_err() || writer.exceeded {
        bail!(
            "{what} is too large: it exceeds the {max_bytes} byte limit; nothing was written and the existing state was left untouched. {guidance}"
        );
    }
    Ok(writer.bytes)
}

fn commit_bytes(path: &Path, bytes: &[u8], what: &str) -> Result<Option<String>> {
    if let Some(_file) = disk::open_private_file_if_exists(path)
        .with_context(|| format!("inspect {what} {}", path.display()))?
    {}
    match disk::atomic_write(path, bytes)
        .map_err(|error| error.context(format!("write {what} {}", path.display())))
    {
        Ok(()) => Ok(None),
        Err(error) if error.committed() => Ok(Some(format!(
            "{what} at {} was written, but syncing its directory failed ({error}); the change is already committed on disk, so do not retry it, though it may not survive a sudden power loss.",
            path.display()
        ))),
        Err(error) => Err(anyhow::Error::new(error)),
    }
}

fn write_state_json<T: Serialize>(
    path: &Path,
    value: &T,
    max_bytes: usize,
    what: &str,
    guidance: &str,
) -> Result<Option<String>> {
    let bytes = serialize_state_bounded(value, max_bytes, what, guidance)?;
    commit_bytes(path, &bytes, what)
}

fn validate_conversation_for_write(
    path: &Path,
    conversation: &Conversation,
    limits: ConversationLimits,
) -> Result<()> {
    if conversation.entries.len() > limits.max_entries {
        bail!(
            "conversation {} has {} entries, exceeding the {} entry limit; nothing was written and the existing conversation was left untouched. Start a new conversation to continue.",
            path.display(),
            conversation.entries.len(),
            limits.max_entries
        );
    }
    if conversation_serialized_bytes(conversation, limits.max_bytes)?.is_none() {
        bail!(
            "conversation {} is too large: serialized JSON exceeds the {} byte conversation limit; nothing was written and the existing conversation was left untouched. Start a new conversation or continue in a new chat before retrying.",
            path.display(),
            limits.max_bytes
        );
    }
    Ok(())
}

fn write_conversation(
    path: &Path,
    conversation: &Conversation,
    limits: ConversationLimits,
) -> Result<Option<String>> {
    validate_conversation_for_write(path, conversation, limits)?;
    write_state_json(
        path,
        conversation,
        limits.max_bytes,
        "conversation",
        "Start a new conversation or remove older entries before retrying.",
    )
}

fn read_private_bytes(
    path: &Path,
    max_bytes: usize,
    what: &str,
    guidance: &str,
) -> Result<Option<Vec<u8>>> {
    let Some(file) = disk::open_private_file_if_exists(path)
        .with_context(|| format!("inspect {what} {}", path.display()))?
    else {
        return Ok(None);
    };
    let metadata = file
        .metadata()
        .with_context(|| format!("inspect {what} {}", path.display()))?;
    if metadata.len() > max_bytes as u64 {
        bail!(
            "{what} {} is {} bytes, exceeding the {max_bytes} byte limit; the file was left untouched. {guidance}",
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
        bail!(
            "{what} {} is larger than the {max_bytes} byte limit; the file was left untouched. {guidance}",
            path.display()
        );
    }
    Ok(Some(bytes))
}

fn read_optional_json<T: DeserializeOwned>(path: &Path, max_bytes: usize) -> Result<Option<T>> {
    let Some(bytes) = read_private_bytes(
        path,
        max_bytes,
        "state file",
        "Shorten the file or move it aside before retrying.",
    )?
    else {
        return Ok(None);
    };
    let value = serde_json::from_slice(&bytes)
        .with_context(|| format!("malformed state file {} (left untouched)", path.display()))?;
    Ok(Some(value))
}

struct BoundedReader<R> {
    inner: R,
    limit: u64,
    consumed: u64,
}

impl<R: Read> BoundedReader<R> {
    fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            limit,
            consumed: 0,
        }
    }
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let remaining = self.limit.saturating_sub(self.consumed);
        if remaining == 0 {
            let mut probe = [0u8; 1];
            let read = self.inner.read(&mut probe)?;
            if read == 0 {
                return Ok(0);
            }
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "conversation exceeds the size limit",
            ));
        }
        let max = usize::try_from(remaining)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        let read = self.inner.read(&mut buf[..max])?;
        self.consumed = self.consumed.saturating_add(read as u64);
        Ok(read)
    }
}

fn conversation_reader(
    path: &Path,
    limits: ConversationLimits,
) -> Result<Option<BufReader<BoundedReader<fs::File>>>> {
    let Some(file) = disk::open_private_file_if_exists(path)
        .with_context(|| format!("inspect conversation state file {}", path.display()))?
    else {
        return Ok(None);
    };
    let metadata = file
        .metadata()
        .with_context(|| format!("inspect conversation state file {}", path.display()))?;
    if metadata.len() > limits.max_bytes as u64 {
        bail!(
            "conversation state file {} is {} bytes, exceeding the {} byte conversation limit; the file was left untouched. Start a new conversation or move the oversized file aside before retrying.",
            path.display(),
            metadata.len(),
            limits.max_bytes
        );
    }
    Ok(Some(BufReader::new(BoundedReader::new(
        file,
        limits.max_bytes as u64,
    ))))
}

fn entry_limit_error(limit: usize) -> String {
    format!(
        "conversation has more than {limit} entries, exceeding the {limit} entry limit; the file was left untouched. Start a new conversation or remove older entries."
    )
}

struct BoundedEntries(Vec<TranscriptEntry>);

struct BoundedEntriesSeed {
    limit: usize,
}

impl<'de> DeserializeSeed<'de> for BoundedEntriesSeed {
    type Value = BoundedEntries;

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct EntriesVisitor {
            limit: usize,
        }

        impl<'de> Visitor<'de> for EntriesVisitor {
            type Value = BoundedEntries;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a list of transcript entries")
            }

            fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut entries = Vec::new();
                while let Some(entry) = seq.next_element::<TranscriptEntry>()? {
                    if entries.len() >= self.limit {
                        return Err(de::Error::custom(entry_limit_error(self.limit)));
                    }
                    entries.push(entry);
                }
                Ok(BoundedEntries(entries))
            }
        }

        deserializer.deserialize_seq(EntriesVisitor { limit: self.limit })
    }
}

struct StoredConversation {
    id: ConversationId,
    name: String,
    created_at_ms: u64,
    updated_at_ms: u64,
    entries: BoundedEntries,
}

struct StoredConversationSeed {
    limit: usize,
}

impl<'de> DeserializeSeed<'de> for StoredConversationSeed {
    type Value = StoredConversation;

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct StoredConversationVisitor {
            limit: usize,
        }

        impl<'de> Visitor<'de> for StoredConversationVisitor {
            type Value = StoredConversation;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a conversation")
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut id = None;
                let mut name = None;
                let mut created_at_ms = None;
                let mut updated_at_ms = None;
                let mut entries = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "id" => {
                            if id.is_some() {
                                return Err(de::Error::duplicate_field("id"));
                            }
                            id = Some(map.next_value::<ConversationId>()?);
                        }
                        "name" => {
                            if name.is_some() {
                                return Err(de::Error::duplicate_field("name"));
                            }
                            name = Some(map.next_value::<String>()?);
                        }
                        "created_at_ms" => {
                            if created_at_ms.is_some() {
                                return Err(de::Error::duplicate_field("created_at_ms"));
                            }
                            created_at_ms = Some(map.next_value::<u64>()?);
                        }
                        "updated_at_ms" => {
                            if updated_at_ms.is_some() {
                                return Err(de::Error::duplicate_field("updated_at_ms"));
                            }
                            updated_at_ms = Some(map.next_value::<u64>()?);
                        }
                        "entries" => {
                            if entries.is_some() {
                                return Err(de::Error::duplicate_field("entries"));
                            }
                            entries = Some(
                                map.next_value_seed(BoundedEntriesSeed { limit: self.limit })?,
                            );
                        }
                        other => {
                            return Err(de::Error::unknown_field(
                                other,
                                &["id", "name", "created_at_ms", "updated_at_ms", "entries"],
                            ));
                        }
                    }
                }
                Ok(StoredConversation {
                    id: id.ok_or_else(|| de::Error::missing_field("id"))?,
                    name: name.ok_or_else(|| de::Error::missing_field("name"))?,
                    created_at_ms: created_at_ms
                        .ok_or_else(|| de::Error::missing_field("created_at_ms"))?,
                    updated_at_ms: updated_at_ms
                        .ok_or_else(|| de::Error::missing_field("updated_at_ms"))?,
                    entries: entries.ok_or_else(|| de::Error::missing_field("entries"))?,
                })
            }
        }

        deserializer.deserialize_map(StoredConversationVisitor { limit: self.limit })
    }
}

impl From<StoredConversation> for Conversation {
    fn from(stored: StoredConversation) -> Self {
        Self {
            id: stored.id,
            name: stored.name,
            created_at_ms: stored.created_at_ms,
            updated_at_ms: stored.updated_at_ms,
            entries: stored.entries.0,
        }
    }
}

struct SkipString;

impl<'de> Deserialize<'de> for SkipString {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct SkipStringVisitor;

        impl<'de> Visitor<'de> for SkipStringVisitor {
            type Value = SkipString;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a string")
            }

            fn visit_str<E>(self, _value: &str) -> std::result::Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(SkipString)
            }

            fn visit_string<E>(self, _value: String) -> std::result::Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(SkipString)
            }
        }

        deserializer.deserialize_string(SkipStringVisitor)
    }
}

struct SummaryEntry;

impl<'de> Deserialize<'de> for SummaryEntry {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct SummaryEntryVisitor;

        impl<'de> Visitor<'de> for SummaryEntryVisitor {
            type Value = SummaryEntry;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a transcript entry")
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut kind = None;
                let mut timestamp = None;
                let mut text = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "kind" => {
                            if kind.is_some() {
                                return Err(de::Error::duplicate_field("kind"));
                            }
                            let _: EntryKind = map.next_value()?;
                            kind = Some(());
                        }
                        "timestamp_ms" => {
                            if timestamp.is_some() {
                                return Err(de::Error::duplicate_field("timestamp_ms"));
                            }
                            let _: u64 = map.next_value()?;
                            timestamp = Some(());
                        }
                        "text" => {
                            if text.is_some() {
                                return Err(de::Error::duplicate_field("text"));
                            }
                            let _: SkipString = map.next_value()?;
                            text = Some(());
                        }
                        other => {
                            return Err(de::Error::unknown_field(
                                other,
                                &["kind", "timestamp_ms", "text"],
                            ));
                        }
                    }
                }
                kind.ok_or_else(|| de::Error::missing_field("kind"))?;
                timestamp.ok_or_else(|| de::Error::missing_field("timestamp_ms"))?;
                text.ok_or_else(|| de::Error::missing_field("text"))?;
                Ok(SummaryEntry)
            }
        }

        deserializer.deserialize_map(SummaryEntryVisitor)
    }
}

struct EntryCountSeed {
    limit: usize,
}

impl<'de> DeserializeSeed<'de> for EntryCountSeed {
    type Value = usize;

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct EntryCountVisitor {
            limit: usize,
        }

        impl<'de> Visitor<'de> for EntryCountVisitor {
            type Value = usize;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a list of transcript entries")
            }

            fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut count = 0usize;
                while seq.next_element::<SummaryEntry>()?.is_some() {
                    if count >= self.limit {
                        return Err(de::Error::custom(entry_limit_error(self.limit)));
                    }
                    count += 1;
                }
                Ok(count)
            }
        }

        deserializer.deserialize_seq(EntryCountVisitor { limit: self.limit })
    }
}

struct SummaryConversationFile {
    id: ConversationId,
    name: String,
    created_at_ms: u64,
    updated_at_ms: u64,
    entries: usize,
}

struct SummaryConversationSeed {
    limit: usize,
}

impl<'de> DeserializeSeed<'de> for SummaryConversationSeed {
    type Value = SummaryConversationFile;

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct SummaryConversationVisitor {
            limit: usize,
        }

        impl<'de> Visitor<'de> for SummaryConversationVisitor {
            type Value = SummaryConversationFile;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a conversation")
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut id = None;
                let mut name = None;
                let mut created_at_ms = None;
                let mut updated_at_ms = None;
                let mut entries = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "id" => {
                            if id.is_some() {
                                return Err(de::Error::duplicate_field("id"));
                            }
                            id = Some(map.next_value::<ConversationId>()?);
                        }
                        "name" => {
                            if name.is_some() {
                                return Err(de::Error::duplicate_field("name"));
                            }
                            name = Some(map.next_value::<String>()?);
                        }
                        "created_at_ms" => {
                            if created_at_ms.is_some() {
                                return Err(de::Error::duplicate_field("created_at_ms"));
                            }
                            created_at_ms = Some(map.next_value::<u64>()?);
                        }
                        "updated_at_ms" => {
                            if updated_at_ms.is_some() {
                                return Err(de::Error::duplicate_field("updated_at_ms"));
                            }
                            updated_at_ms = Some(map.next_value::<u64>()?);
                        }
                        "entries" => {
                            if entries.is_some() {
                                return Err(de::Error::duplicate_field("entries"));
                            }
                            entries =
                                Some(map.next_value_seed(EntryCountSeed { limit: self.limit })?);
                        }
                        other => {
                            return Err(de::Error::unknown_field(
                                other,
                                &["id", "name", "created_at_ms", "updated_at_ms", "entries"],
                            ));
                        }
                    }
                }
                Ok(SummaryConversationFile {
                    id: id.ok_or_else(|| de::Error::missing_field("id"))?,
                    name: name.ok_or_else(|| de::Error::missing_field("name"))?,
                    created_at_ms: created_at_ms
                        .ok_or_else(|| de::Error::missing_field("created_at_ms"))?,
                    updated_at_ms: updated_at_ms
                        .ok_or_else(|| de::Error::missing_field("updated_at_ms"))?,
                    entries: entries.ok_or_else(|| de::Error::missing_field("entries"))?,
                })
            }
        }

        deserializer.deserialize_map(SummaryConversationVisitor { limit: self.limit })
    }
}

fn validate_loaded_conversation_fields(
    path: &Path,
    name: &str,
    created_at_ms: u64,
    updated_at_ms: u64,
) -> Result<()> {
    if name.trim().is_empty() {
        bail!("conversation {} has an empty name", path.display());
    }
    if updated_at_ms < created_at_ms {
        bail!(
            "conversation {} has updated_at_ms before created_at_ms",
            path.display()
        );
    }
    Ok(())
}

fn load_conversation_file(path: &Path, limits: ConversationLimits) -> Result<Option<Conversation>> {
    let Some(reader) = conversation_reader(path, limits)? else {
        return Ok(None);
    };
    let mut deserializer = serde_json::Deserializer::from_reader(reader);
    let stored = StoredConversationSeed {
        limit: limits.max_entries,
    }
    .deserialize(&mut deserializer)
    .with_context(|| format!("malformed state file {} (left untouched)", path.display()))?;
    deserializer
        .end()
        .with_context(|| format!("malformed state file {} (left untouched)", path.display()))?;
    let conversation: Conversation = stored.into();
    if conversation.entries.len() > limits.max_entries {
        bail!("{}", entry_limit_error(limits.max_entries));
    }
    validate_loaded_conversation_fields(
        path,
        &conversation.name,
        conversation.created_at_ms,
        conversation.updated_at_ms,
    )?;
    Ok(Some(conversation))
}

fn load_conversation_summary_file(
    path: &Path,
    limits: ConversationLimits,
) -> Result<Option<ConversationSummary>> {
    let Some(reader) = conversation_reader(path, limits)? else {
        return Ok(None);
    };
    let mut deserializer = serde_json::Deserializer::from_reader(reader);
    let file = SummaryConversationSeed {
        limit: limits.max_entries,
    }
    .deserialize(&mut deserializer)
    .with_context(|| format!("malformed state file {} (left untouched)", path.display()))?;
    deserializer
        .end()
        .with_context(|| format!("malformed state file {} (left untouched)", path.display()))?;
    if file.entries > limits.max_entries {
        bail!("{}", entry_limit_error(limits.max_entries));
    }
    validate_loaded_conversation_fields(path, &file.name, file.created_at_ms, file.updated_at_ms)?;
    Ok(Some(ConversationSummary {
        id: file.id,
        name: file.name,
        created_at_ms: file.created_at_ms,
        updated_at_ms: file.updated_at_ms,
        entry_count: file.entries,
    }))
}

struct TailEntries {
    total: usize,
    entries: VecDeque<TranscriptEntry>,
}

struct TailEntrySeed {
    keep: bool,
}

impl<'de> DeserializeSeed<'de> for TailEntrySeed {
    type Value = Option<TranscriptEntry>;

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        if self.keep {
            TranscriptEntry::deserialize(deserializer).map(Some)
        } else {
            SummaryEntry::deserialize(deserializer).map(|_| None)
        }
    }
}

struct TailEntriesSeed {
    retain: usize,
    limit: usize,
}

impl<'de> DeserializeSeed<'de> for TailEntriesSeed {
    type Value = TailEntries;

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct TailEntriesVisitor {
            retain: usize,
            limit: usize,
        }

        impl<'de> Visitor<'de> for TailEntriesVisitor {
            type Value = TailEntries;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a list of transcript entries")
            }

            fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut total = 0usize;
                let keep = self.retain > 0;
                let mut entries = VecDeque::new();
                while let Some(entry) = seq.next_element_seed(TailEntrySeed { keep })? {
                    total = total
                        .checked_add(1)
                        .ok_or_else(|| de::Error::custom(entry_limit_error(self.limit)))?;
                    if total > self.limit {
                        return Err(de::Error::custom(entry_limit_error(self.limit)));
                    }
                    if let Some(entry) = entry {
                        if entries.len() >= self.retain {
                            entries.pop_front();
                        }
                        entries.push_back(entry);
                    }
                }
                Ok(TailEntries { total, entries })
            }
        }

        deserializer.deserialize_seq(TailEntriesVisitor {
            retain: self.retain,
            limit: self.limit,
        })
    }
}

struct TailConversationFile {
    id: ConversationId,
    name: String,
    created_at_ms: u64,
    updated_at_ms: u64,
    entries: TailEntries,
}

struct TailConversationSeed {
    retain: usize,
    limit: usize,
}

impl<'de> DeserializeSeed<'de> for TailConversationSeed {
    type Value = TailConversationFile;

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct TailConversationVisitor {
            retain: usize,
            limit: usize,
        }

        impl<'de> Visitor<'de> for TailConversationVisitor {
            type Value = TailConversationFile;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a conversation")
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut id = None;
                let mut name = None;
                let mut created_at_ms = None;
                let mut updated_at_ms = None;
                let mut entries = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "id" => {
                            if id.is_some() {
                                return Err(de::Error::duplicate_field("id"));
                            }
                            id = Some(map.next_value::<ConversationId>()?);
                        }
                        "name" => {
                            if name.is_some() {
                                return Err(de::Error::duplicate_field("name"));
                            }
                            name = Some(map.next_value::<String>()?);
                        }
                        "created_at_ms" => {
                            if created_at_ms.is_some() {
                                return Err(de::Error::duplicate_field("created_at_ms"));
                            }
                            created_at_ms = Some(map.next_value::<u64>()?);
                        }
                        "updated_at_ms" => {
                            if updated_at_ms.is_some() {
                                return Err(de::Error::duplicate_field("updated_at_ms"));
                            }
                            updated_at_ms = Some(map.next_value::<u64>()?);
                        }
                        "entries" => {
                            if entries.is_some() {
                                return Err(de::Error::duplicate_field("entries"));
                            }
                            entries = Some(map.next_value_seed(TailEntriesSeed {
                                retain: self.retain,
                                limit: self.limit,
                            })?);
                        }
                        other => {
                            return Err(de::Error::unknown_field(
                                other,
                                &["id", "name", "created_at_ms", "updated_at_ms", "entries"],
                            ));
                        }
                    }
                }
                Ok(TailConversationFile {
                    id: id.ok_or_else(|| de::Error::missing_field("id"))?,
                    name: name.ok_or_else(|| de::Error::missing_field("name"))?,
                    created_at_ms: created_at_ms
                        .ok_or_else(|| de::Error::missing_field("created_at_ms"))?,
                    updated_at_ms: updated_at_ms
                        .ok_or_else(|| de::Error::missing_field("updated_at_ms"))?,
                    entries: entries.ok_or_else(|| de::Error::missing_field("entries"))?,
                })
            }
        }

        deserializer.deserialize_map(TailConversationVisitor {
            retain: self.retain,
            limit: self.limit,
        })
    }
}

fn tail_retention(limits: &ContextLimits) -> usize {
    if limits.max_entry_chars == 0 {
        return 0;
    }
    // `compact_history` stops once the remaining budget cannot fit the
    // shortest `"Role: "` prefix (6 chars), so no more than
    // `max_history_chars / 6` entries can ever be selected.
    limits.max_history_entries.min(limits.max_history_chars / 6)
}

fn read_conversation_tail(
    path: &Path,
    id: ConversationId,
    retain: usize,
    limits: ConversationLimits,
) -> Result<TailEntries> {
    let Some(reader) = conversation_reader(path, limits)? else {
        return Err(anyhow!("conversation {id} not found"));
    };
    let mut deserializer = serde_json::Deserializer::from_reader(reader);
    let file = TailConversationSeed {
        retain,
        limit: limits.max_entries,
    }
    .deserialize(&mut deserializer)
    .with_context(|| format!("malformed state file {} (left untouched)", path.display()))?;
    deserializer
        .end()
        .with_context(|| format!("malformed state file {} (left untouched)", path.display()))?;
    if file.id != id {
        bail!(
            "conversation file {} contains id {} instead of {id}",
            path.display(),
            file.id
        );
    }
    if file.entries.total > limits.max_entries {
        bail!("{}", entry_limit_error(limits.max_entries));
    }
    validate_loaded_conversation_fields(path, &file.name, file.created_at_ms, file.updated_at_ms)?;
    Ok(file.entries)
}

fn reap_managed_temp_snapshots(root: &Path) {
    let _ = disk::reap_stale_atomic_temps(root);
    let workspaces = root.join(WORKSPACES_DIR);
    if !disk::is_owned_real_dir(&workspaces) {
        return;
    }
    let _ = disk::reap_stale_atomic_temps(&workspaces);
    let Ok(entries) = fs::read_dir(&workspaces) else {
        return;
    };
    for entry in entries.flatten() {
        let workspace_dir = entry.path();
        if !disk::is_owned_real_dir(&workspace_dir) {
            continue;
        }
        let _ = disk::reap_stale_atomic_temps(&workspace_dir);
        for subdir in [CONVERSATIONS_DIR, CANVASES_DIR] {
            let path = workspace_dir.join(subdir);
            if disk::is_owned_real_dir(&path) {
                let _ = disk::reap_stale_atomic_temps(&path);
            }
        }
    }
}

fn workspace_key(canonical_path: &Path) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        hash = fnv1a(hash, canonical_path.as_os_str().as_bytes());
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        for unit in canonical_path.as_os_str().encode_wide() {
            hash = fnv1a(hash, &unit.to_le_bytes());
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        hash = fnv1a(hash, canonical_path.to_string_lossy().as_bytes());
    }
    format!("{}-{hash:016x}", workspace_slug(canonical_path))
}

fn fnv1a(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn workspace_slug(path: &Path) -> String {
    let raw = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("workspace");
    let mut slug = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.len() >= 24 {
            break;
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        "workspace".to_owned()
    } else {
        slug.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use tempfile::tempdir;

    fn setup() -> (tempfile::TempDir, tempfile::TempDir, Store) {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let store = Store::open_at(data.path()).unwrap();
        (data, workspace, store)
    }

    fn write_file_with_age(path: &Path, bytes: &[u8], age: std::time::Duration) {
        fs::write(path, bytes).unwrap();
        if !age.is_zero() {
            let file = fs::OpenOptions::new().write(true).open(path).unwrap();
            let modified = SystemTime::now() - age;
            file.set_times(fs::FileTimes::new().set_modified(modified))
                .unwrap();
        }
    }

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    fn unix_mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        unsafe extern "C" {
            fn mkfifo(pathname: *const std::ffi::c_char, mode: u32) -> i32;
        }
        let path = CString::new(path.as_os_str().as_bytes()).unwrap();
        let result = unsafe { mkfifo(path.as_ptr(), 0o600) };
        assert_eq!(
            result,
            0,
            "mkfifo failed: {}",
            std::io::Error::last_os_error()
        );
    }

    fn conversation_file(store: &Store, id: ConversationId) -> PathBuf {
        let workspaces = store.root().join(WORKSPACES_DIR);
        for workspace in fs::read_dir(workspaces).unwrap() {
            let path = workspace
                .unwrap()
                .path()
                .join(CONVERSATIONS_DIR)
                .join(format!("{id}.json"));
            if path.exists() {
                return path;
            }
        }
        panic!("conversation file for {id} not found");
    }

    fn files_under(dir: &Path) -> Vec<PathBuf> {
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
    fn settings_defaults_and_round_trip() {
        let (_data, _workspace, store) = setup();
        let defaults = store.load_settings().unwrap();
        assert_eq!(defaults, Settings::default());
        assert_eq!(defaults.base_url, "http://127.0.0.1:11434/v1");
        assert_eq!(defaults.source, "");
        assert_eq!(defaults.model, "");
        assert!(defaults.api_key_env.is_none());
        assert!(defaults.guidance.is_none());
        assert!(defaults.last_workspace.is_none());

        let settings = Settings {
            last_workspace: Some("/tmp/aero-project".into()),
            source: "local".into(),
            model: "qwen3-coder".into(),
            base_url: "http://localhost:8080/v1".into(),
            api_key_env: Some("OPENAI_API_KEY".into()),
            guidance: Some("Answer concisely.".into()),
        };
        store.save_settings(&settings).unwrap();
        assert_eq!(store.load_settings().unwrap(), settings);

        let raw = fs::read_to_string(store.root().join(SETTINGS_FILE)).unwrap();
        assert!(raw.contains("\"source\": \"local\""));
        assert!(raw.contains("\"api_key_env\": \"OPENAI_API_KEY\""));
        assert!(!raw.contains("\"api_key\":"));

        // Older/partial files pick up defaults for missing fields.
        fs::write(
            store.root().join(SETTINGS_FILE),
            r#"{"source":"local","model":"llama"}"#,
        )
        .unwrap();
        let partial = store.load_settings().unwrap();
        assert_eq!(partial.source, "local");
        assert_eq!(partial.model, "llama");
        assert_eq!(partial.base_url, DEFAULT_BASE_URL);
        assert!(partial.api_key_env.is_none());
        assert!(partial.guidance.is_none());
    }

    #[test]
    fn settings_never_store_credentials() {
        let (_data, _workspace, store) = setup();
        let valid = Settings {
            last_workspace: Some("/tmp/aero-project".into()),
            source: "local".into(),
            model: "qwen3-coder".into(),
            api_key_env: Some("OPENAI_API_KEY".into()),
            guidance: Some("Keep it short.".into()),
            ..Settings::default()
        };
        store.save_settings(&valid).unwrap();
        let settings_path = store.root().join(SETTINGS_FILE);
        let before = fs::read(&settings_path).unwrap();

        for bad_name in [
            "sk-live-secret",
            "sk_live_secret",
            "ghp_abcdef1234567890",
            "abcdef0123456789abcdef0123456789",
            "0123456789abcdef0123456789abcdef01234567",
            "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
            "dGhpcyBpcyBhIHNlY3JldCB0b2tlbg==",
        ] {
            let mut bad_env = valid.clone();
            bad_env.api_key_env = Some(bad_name.into());
            let error = store.save_settings(&bad_env).unwrap_err();
            let message = format!("{error:#}");
            assert!(
                !message.contains(bad_name),
                "error echoed {bad_name}: {message}"
            );
            assert_eq!(fs::read(&settings_path).unwrap(), before);
        }
        // An ordinary name remains valid even when the variable is not set.
        let mut valid_other = valid.clone();
        valid_other.api_key_env = Some("LOCAL_API_KEY".into());
        store.save_settings(&valid_other).unwrap();
        assert_eq!(store.load_settings().unwrap(), valid_other);
        store.save_settings(&valid).unwrap();
        let before = fs::read(&settings_path).unwrap();

        let mut bad_env = valid.clone();
        bad_env.api_key_env = Some("sk-live-secret".into());
        assert!(store.save_settings(&bad_env).is_err());
        assert_eq!(fs::read(&settings_path).unwrap(), before);

        let bad_url = Settings {
            base_url: "http://user:password@127.0.0.1:11434/v1".into(),
            ..valid.clone()
        };
        assert!(store.save_settings(&bad_url).is_err());
        assert_eq!(fs::read(&settings_path).unwrap(), before);

        for url in [
            "",
            "ftp://127.0.0.1/v1",
            "http://",
            "http:///v1",
            "http://127.0.0.1:11434/v1 ",
            "http://127.0.0.1:11434/v1?key=secret",
            "http://127.0.0.1:11434/v1#secret",
        ] {
            let bad = Settings {
                base_url: url.into(),
                ..valid.clone()
            };
            assert!(
                store.save_settings(&bad).is_err(),
                "url should fail: {url:?}"
            );
        }
        assert_eq!(store.load_settings().unwrap(), valid);
    }

    #[test]
    fn malformed_settings_are_reported_and_preserved() {
        let (_data, _workspace, store) = setup();
        let path = store.root().join(SETTINGS_FILE);

        let truncated = br#"{"source":"local","model":"#;
        fs::write(&path, truncated).unwrap();
        let error = store.load_settings().unwrap_err();
        assert!(format!("{error:#}").contains("malformed state file"));
        assert_eq!(fs::read(&path).unwrap(), truncated);

        // A raw credential field must not be silently dropped on load.
        let with_secret = br#"{"source":"local","api_key":"sk-secret"}"#;
        fs::write(&path, with_secret).unwrap();
        let error = store.load_settings().unwrap_err();
        assert!(format!("{error:#}").contains("api_key"));
        assert_eq!(fs::read(&path).unwrap(), with_secret);

        for bad_env in [
            br#"{"api_key_env":"sk-live-secret"}"#.as_slice(),
            br#"{"source":"local","model":"keep-me","guidance":"keep guidance","api_key_env":"abcdef0123456789abcdef0123456789"}"#.as_slice(),
            br#"{"source":"pi","api_key_env":"dGhpcyBpcyBhIHNlY3JldCB0b2tlbg=="}"#.as_slice(),
        ] {
            fs::write(&path, bad_env).unwrap();
            let error = store.load_settings().unwrap_err();
            assert!(
                format!("{error:#}").contains("api_key_env"),
                "unexpected error: {error:#}"
            );
            assert_eq!(fs::read(&path).unwrap(), bad_env);
        }
        // An ordinary changed or unchanged env name loads even when unset.
        let good_env = br#"{"source":"local","model":"keep-me","guidance":"keep guidance","api_key_env":"OPENAI_API_KEY"}"#;
        fs::write(&path, good_env).unwrap();
        let loaded = store.load_settings().unwrap();
        assert_eq!(loaded.source, "local");
        assert_eq!(loaded.model, "keep-me");
        assert_eq!(loaded.guidance.as_deref(), Some("keep guidance"));
        assert_eq!(loaded.api_key_env.as_deref(), Some("OPENAI_API_KEY"));
        assert_eq!(fs::read(&path).unwrap(), good_env);

        let cred_url = br#"{"base_url":"http://user:pass@localhost/v1"}"#;
        fs::write(&path, cred_url).unwrap();
        assert!(store.load_settings().is_err());
        assert_eq!(fs::read(&path).unwrap(), cred_url);

        // Query strings/fragments are rejected so base_url cannot smuggle a token.
        let query_url = br#"{"base_url":"http://host/v1?token=abc"}"#;
        fs::write(&path, query_url).unwrap();
        assert!(store.load_settings().is_err());
        assert_eq!(fs::read(&path).unwrap(), query_url);
    }

    #[test]
    fn conversations_round_trip_append_list_and_validate() {
        let (_data, workspace, store) = setup();
        let workspace = workspace.path();
        let first = store
            .create_conversation(workspace, "  First chat  ")
            .unwrap();
        assert_eq!(first.name, "First chat");
        assert!(first.entries.is_empty());
        assert!(first.created_at_ms > 0);
        assert_eq!(first.created_at_ms, first.updated_at_ms);
        assert_eq!(
            first.id.to_string().parse::<ConversationId>().unwrap(),
            first.id
        );
        let second = store.create_conversation(workspace, "Second chat").unwrap();
        assert_ne!(first.id, second.id);
        assert_eq!(ConversationId::default().to_string().len(), 36);

        let turn = [
            TranscriptEntry::user("hello"),
            TranscriptEntry::tool("tool result"),
            TranscriptEntry::assistant("hi there"),
            TranscriptEntry::error("warning"),
        ];
        let updated = store.append_turn(workspace, first.id, &turn).unwrap();
        assert_eq!(updated.entries.len(), 4);
        assert_eq!(
            updated
                .entries
                .iter()
                .map(|entry| entry.kind)
                .collect::<Vec<_>>(),
            vec![
                EntryKind::User,
                EntryKind::Tool,
                EntryKind::Assistant,
                EntryKind::Error,
            ]
        );
        assert_eq!(updated.entries[0].text, "hello");
        assert!(updated.entries.iter().all(|entry| entry.timestamp_ms > 0));
        assert!(updated.updated_at_ms >= first.updated_at_ms);

        let opened = store.open_conversation(workspace, first.id).unwrap();
        assert_eq!(opened, updated);

        let list = store.list_conversations(workspace).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(
            list.iter()
                .map(|summary| summary.id)
                .collect::<HashSet<_>>(),
            HashSet::from([first.id, second.id])
        );
        let summary = list.iter().find(|item| item.id == first.id).unwrap();
        assert_eq!(summary.name, "First chat");
        assert_eq!(summary.entry_count, 4);
        assert_eq!(summary.created_at_ms, first.created_at_ms);
        assert_eq!(summary.updated_at_ms, updated.updated_at_ms);
        let second_summary = list.iter().find(|item| item.id == second.id).unwrap();
        assert_eq!(second_summary.entry_count, 0);

        // Invalid mutations are rejected without changing stored state.
        assert!(store.create_conversation(workspace, " \t ").is_err());
        assert!(
            store
                .append_turn(workspace, second.id, &[TranscriptEntry::user("follow-up")])
                .is_ok()
        );
        assert!(store.append_turn(workspace, second.id, &[]).is_err());
        assert_eq!(
            store
                .open_conversation(workspace, second.id)
                .unwrap()
                .entries
                .len(),
            1
        );

        // State stays in the app-data root, never in the workspace.
        assert!(workspace.read_dir().unwrap().next().is_none());
        assert!(
            files_under(store.root())
                .iter()
                .all(|path| path.extension().and_then(|ext| ext.to_str()) != Some("tmp"))
        );
    }

    #[test]
    fn malformed_conversations_are_reported_and_preserved() {
        let (_data, workspace, store) = setup();
        let workspace = workspace.path();
        let healthy = store.create_conversation(workspace, "Healthy").unwrap();
        let broken = store.create_conversation(workspace, "Broken").unwrap();
        let path = conversation_file(&store, broken.id);

        let truncated = br#"{"id":"00000000-0000-4000-8000-000000000000","name":"#;
        fs::write(&path, truncated).unwrap();
        assert!(store.open_conversation(workspace, broken.id).is_err());
        assert!(store.list_conversations(workspace).is_err());
        let error = store
            .append_turn(workspace, broken.id, &[TranscriptEntry::user("new")])
            .unwrap_err();
        assert!(format!("{error:#}").contains("malformed state file"));
        assert_eq!(fs::read(&path).unwrap(), truncated);
        assert_eq!(
            store.open_conversation(workspace, healthy.id).unwrap().name,
            "Healthy"
        );

        // Valid JSON with a mismatched id is rejected instead of being trusted.
        let mismatched = serde_json::to_vec(&Conversation {
            id: ConversationId::new(),
            name: "Moved".into(),
            created_at_ms: 1,
            updated_at_ms: 1,
            entries: Vec::new(),
        })
        .unwrap();
        fs::write(&path, &mismatched).unwrap();
        assert!(store.open_conversation(workspace, broken.id).is_err());
        assert!(store.list_conversations(workspace).is_err());
        assert!(
            store
                .append_turn(workspace, broken.id, &[TranscriptEntry::user("new")])
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), mismatched);

        // Semantically invalid state and unknown fields are corruption too.
        let empty_name = serde_json::to_vec(&Conversation {
            id: broken.id,
            name: "   ".into(),
            created_at_ms: 1,
            updated_at_ms: 1,
            entries: Vec::new(),
        })
        .unwrap();
        fs::write(&path, &empty_name).unwrap();
        assert!(store.open_conversation(workspace, broken.id).is_err());
        assert!(store.list_conversations(workspace).is_err());
        assert_eq!(fs::read(&path).unwrap(), empty_name);

        let unknown_field = format!(
            r#"{{"id":"{}","name":"X","created_at_ms":1,"updated_at_ms":1,"entries":[],"extra":true}}"#,
            broken.id
        );
        fs::write(&path, &unknown_field).unwrap();
        assert!(store.open_conversation(workspace, broken.id).is_err());
        assert!(store.list_conversations(workspace).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), unknown_field);
    }

    #[test]
    fn workspaces_are_isolated_and_aliases_share_storage() {
        let data = tempdir().unwrap();
        let ws_a = tempdir().unwrap();
        let ws_b = tempdir().unwrap();
        let store = Store::open_at(data.path()).unwrap();
        let a = ws_a.path();
        let b = ws_b.path();

        let conversation_a = store.create_conversation(a, "Same name").unwrap();
        let conversation_b = store.create_conversation(b, "Same name").unwrap();
        store
            .append_turn(a, conversation_a.id, &[TranscriptEntry::user("A only")])
            .unwrap();
        store
            .append_turn(b, conversation_b.id, &[TranscriptEntry::user("B only")])
            .unwrap();
        store.save_memory(a, "memory A").unwrap();
        store.save_memory(b, "memory B").unwrap();

        assert_eq!(store.load_memory(a).unwrap(), "memory A");
        assert_eq!(store.load_memory(b).unwrap(), "memory B");
        assert_eq!(store.list_conversations(a).unwrap().len(), 1);
        assert_eq!(store.list_conversations(b).unwrap().len(), 1);
        assert!(store.open_conversation(b, conversation_a.id).is_err());
        assert!(
            store
                .append_turn(b, conversation_a.id, &[TranscriptEntry::user("intrusion")])
                .is_err()
        );
        assert!(store.delete_conversation(b, conversation_a.id).is_err());
        assert_eq!(
            store
                .open_conversation(a, conversation_a.id)
                .unwrap()
                .entries[0]
                .text,
            "A only"
        );
        assert_eq!(
            store
                .open_conversation(b, conversation_b.id)
                .unwrap()
                .entries[0]
                .text,
            "B only"
        );
        assert_ne!(store.graph_path(a).unwrap(), store.graph_path(b).unwrap());

        // Canonicalization makes equivalent path spellings share one store.
        let alias = a.join(".");
        assert_eq!(
            store.list_conversations(&alias).unwrap()[0].id,
            conversation_a.id
        );
        assert_eq!(
            store
                .open_conversation(&alias, conversation_a.id)
                .unwrap()
                .entries[0]
                .text,
            "A only"
        );
        store.save_memory(&alias, "memory A2").unwrap();
        assert_eq!(store.load_memory(a).unwrap(), "memory A2");
        assert_eq!(store.load_memory(b).unwrap(), "memory B");

        // Missing paths and files are not valid workspaces.
        assert!(store.list_conversations(&a.join("missing")).is_err());
        let file = a.join("not-a-directory");
        fs::write(&file, "x").unwrap();
        assert!(store.create_conversation(&file, "Nope").is_err());
    }

    #[test]
    fn memory_and_graph_are_workspace_scoped_and_graph_is_untouched() {
        let (data, workspace, store) = setup();
        let workspace = workspace.path();
        let memory = "Remember: café ☕\nline two\n";
        store.save_memory(workspace, memory).unwrap();
        assert_eq!(store.load_memory(workspace).unwrap(), memory);
        let memory_path = store.memory_path(workspace).unwrap();
        assert_eq!(fs::read_to_string(&memory_path).unwrap(), memory);
        assert!(memory_path.starts_with(store.root()));

        let graph = store.graph_path(workspace).unwrap();
        assert_eq!(graph.file_name().unwrap(), "graph.json");
        assert!(graph.starts_with(store.root().join(WORKSPACES_DIR)));
        assert!(!graph.exists(), "graph_path must not create graph.json");

        let graph_contents = br#"{"nodes":[{"id":"n1"}],"edges":[]}"#;
        fs::write(&graph, graph_contents).unwrap();
        let conversation = store.create_conversation(workspace, "chat").unwrap();
        store
            .append_turn(workspace, conversation.id, &[TranscriptEntry::user("hi")])
            .unwrap();
        store.save_memory(workspace, "new memory").unwrap();
        assert_eq!(store.load_memory(workspace).unwrap(), "new memory");
        store
            .delete_conversation(workspace, conversation.id)
            .unwrap();
        assert_eq!(store.graph_path(workspace).unwrap(), graph);
        assert_eq!(fs::read(&graph).unwrap(), graph_contents);

        // Invalid UTF-8 memory is an error, not silently treated as empty.
        fs::write(&memory_path, [0xff, 0xfe, 0xfd]).unwrap();
        assert!(store.load_memory(workspace).is_err());
        assert_eq!(fs::read(&memory_path).unwrap(), vec![0xff, 0xfe, 0xfd]);

        assert!(workspace.read_dir().unwrap().next().is_none());
        assert!(
            files_under(store.root())
                .iter()
                .all(|path| path.extension().and_then(|ext| ext.to_str()) != Some("tmp"))
        );
        assert!(data.path().exists());
    }

    #[test]
    fn delete_removes_only_the_selected_conversation() {
        let (_data, workspace, store) = setup();
        let workspace = workspace.path();
        let first = store.create_conversation(workspace, "First").unwrap();
        let second = store.create_conversation(workspace, "Second").unwrap();
        store
            .append_turn(workspace, first.id, &[TranscriptEntry::user("first")])
            .unwrap();
        store
            .append_turn(workspace, second.id, &[TranscriptEntry::user("second")])
            .unwrap();
        store.save_memory(workspace, "keep memory").unwrap();
        let first_path = conversation_file(&store, first.id);

        store.delete_conversation(workspace, first.id).unwrap();
        assert!(!first_path.exists());
        assert!(store.open_conversation(workspace, first.id).is_err());
        assert!(store.delete_conversation(workspace, first.id).is_err());
        assert!(
            store
                .append_turn(workspace, first.id, &[TranscriptEntry::user("gone")])
                .is_err()
        );

        let summaries = store.list_conversations(workspace).unwrap();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].id, second.id);
        let remaining = store.open_conversation(workspace, second.id).unwrap();
        assert_eq!(remaining.entries.len(), 1);
        assert_eq!(remaining.entries[0].text, "second");
        assert_eq!(store.load_memory(workspace).unwrap(), "keep memory");
        assert!(workspace.read_dir().unwrap().next().is_none());
        assert!(!store.graph_path(workspace).unwrap().exists());
    }

    #[test]
    fn context_contains_guidance_memory_history_and_prompt() {
        let (_data, workspace, store) = setup();
        let workspace = workspace.path();
        let conversation = store.create_conversation(workspace, "Context").unwrap();
        store
            .append_turn(
                workspace,
                conversation.id,
                &[
                    TranscriptEntry::user("first question"),
                    TranscriptEntry::tool("tool output"),
                    TranscriptEntry::assistant("first answer"),
                ],
            )
            .unwrap();
        store
            .save_settings(&Settings {
                guidance: Some("Prefer concise answers.".into()),
                ..Settings::default()
            })
            .unwrap();
        store.save_memory(workspace, "Project uses Rust.").unwrap();

        let context = store
            .build_context(
                workspace,
                conversation.id,
                "new question",
                &ContextLimits::default(),
            )
            .unwrap();
        assert_eq!(context.guidance, "Prefer concise answers.");
        assert_eq!(context.memory, "Project uses Rust.");
        assert_eq!(context.prompt, "new question");
        assert_eq!(context.omitted_history, 0);
        assert_eq!(
            context.history,
            vec![
                ContextMessage {
                    kind: EntryKind::User,
                    text: "first question".into()
                },
                ContextMessage {
                    kind: EntryKind::Tool,
                    text: "tool output".into()
                },
                ContextMessage {
                    kind: EntryKind::Assistant,
                    text: "first answer".into()
                },
            ]
        );

        let rendered = context.render();
        let guidance_at = rendered.find("Guidance:\nPrefer concise answers.").unwrap();
        let memory_at = rendered
            .find("Workspace memory:\nProject uses Rust.")
            .unwrap();
        let first_at = rendered.find("User: first question").unwrap();
        let tool_at = rendered.find("Tool: tool output").unwrap();
        let answer_at = rendered.find("Assistant: first answer").unwrap();
        let prompt_at = rendered.find("User request:\nnew question").unwrap();
        assert!(guidance_at < memory_at);
        assert!(memory_at < first_at);
        assert!(first_at < tool_at && tool_at < answer_at && answer_at < prompt_at);
        assert!(rendered.ends_with("User request:\nnew question"));
    }

    #[test]
    fn context_truncates_old_and_long_history_but_not_the_prompt() {
        let (_data, workspace, store) = setup();
        let workspace = workspace.path();
        let conversation = store.create_conversation(workspace, "Truncate").unwrap();
        store
            .append_turn(
                workspace,
                conversation.id,
                &[
                    TranscriptEntry::user("oldest question"),
                    TranscriptEntry::assistant("oldest answer"),
                    TranscriptEntry::user("middle question"),
                    TranscriptEntry::assistant("é".repeat(50)),
                    TranscriptEntry::user("newest question"),
                ],
            )
            .unwrap();
        let prompt = "P".repeat(500);

        // Per-entry and entry-count limits: the newest 2 entries fit, the older
        // 3 are dropped, and the long entry is clipped to 20 chars including `…`.
        let limits = ContextLimits {
            max_history_entries: 2,
            max_history_chars: 60,
            max_entry_chars: 20,
        };
        let context = store
            .build_context(workspace, conversation.id, &prompt, &limits)
            .unwrap();
        assert_eq!(context.guidance, "");
        assert_eq!(context.memory, "");
        assert_eq!(context.omitted_history, 3);
        assert_eq!(context.history.len(), 2);
        assert_eq!(context.history[0].kind, EntryKind::Assistant);
        assert_eq!(context.history[0].text.chars().count(), 20);
        assert!(context.history[0].text.ends_with('…'));
        assert!(context.history[0].text.starts_with("éé"));
        assert_eq!(
            context.history[1],
            ContextMessage {
                kind: EntryKind::User,
                text: "newest question".into()
            }
        );
        let history_chars: usize = context
            .history
            .iter()
            .map(|message| {
                kind_label(message.kind).chars().count() + 2 + message.text.chars().count()
            })
            .sum();
        assert!(history_chars <= limits.max_history_chars);
        assert_eq!(history_chars, 52);
        assert_eq!(context.prompt, prompt);
        let rendered = context.render();
        assert!(rendered.ends_with(&format!("User request:\n{prompt}")));
        assert!(!rendered.contains("oldest"));
        assert!(!rendered.contains("middle"));
        assert!(!rendered.contains("Guidance:"));
        assert!(!rendered.contains("Workspace memory:"));

        // Total-character budget clips even the second-newest entry: 21 chars
        // for the newest line, 14 for the older line ("Assistant: " + 3 chars).
        let tight = ContextLimits {
            max_history_entries: 10,
            max_history_chars: 35,
            max_entry_chars: 100,
        };
        let context = store
            .build_context(workspace, conversation.id, "short", &tight)
            .unwrap();
        assert_eq!(context.history.len(), 2);
        assert_eq!(context.omitted_history, 3);
        assert_eq!(context.history[0].text, "éé…");
        let history_chars: usize = context
            .history
            .iter()
            .map(|message| {
                kind_label(message.kind).chars().count() + 2 + message.text.chars().count()
            })
            .sum();
        assert_eq!(history_chars, 35);
        assert!(history_chars <= tight.max_history_chars);

        // A zero budget yields no history but still delivers the full prompt.
        let none = ContextLimits {
            max_history_entries: 0,
            ..ContextLimits::default()
        };
        let context = store
            .build_context(workspace, conversation.id, "still here", &none)
            .unwrap();
        assert!(context.history.is_empty());
        assert_eq!(context.omitted_history, 5);
        assert_eq!(context.prompt, "still here");
        assert_eq!(context.render(), "User request:\nstill here");
    }

    #[test]
    fn context_reports_corrupt_settings_and_missing_conversations() {
        let (_data, workspace, store) = setup();
        let workspace = workspace.path();
        let conversation = store.create_conversation(workspace, "Chat").unwrap();
        let other = store.create_conversation(workspace, "Other").unwrap();
        store.delete_conversation(workspace, other.id).unwrap();
        assert!(
            store
                .build_context(workspace, other.id, "hello", &ContextLimits::default())
                .is_err()
        );

        let settings_path = store.root().join(SETTINGS_FILE);
        let corrupt = br#"{"guidance":"unfinished"#;
        fs::write(&settings_path, corrupt).unwrap();
        let error = store
            .build_context(
                workspace,
                conversation.id,
                "hello",
                &ContextLimits::default(),
            )
            .unwrap_err();
        assert!(format!("{error:#}").contains("malformed state file"));
        assert_eq!(fs::read(&settings_path).unwrap(), corrupt);
    }

    #[cfg(unix)]
    #[test]
    fn state_directories_and_files_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let root = data.path().join("nested").join("aero");
        let store = Store::open_at(&root).unwrap();
        store.save_settings(&Settings::default()).unwrap();
        store.save_memory(workspace.path(), "memory").unwrap();
        let conversation = store
            .create_conversation(workspace.path(), "Private")
            .unwrap();

        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(store.root()), 0o700);
        assert_eq!(store.root(), fs::canonicalize(&root).unwrap());
        assert_eq!(mode(&store.root().join(SETTINGS_FILE)), 0o600);
        let workspace_dir = store.workspace_dir(workspace.path()).unwrap();
        assert_eq!(mode(&workspace_dir), 0o700);
        assert_eq!(mode(&workspace_dir.join(CONVERSATIONS_DIR)), 0o700);
        assert_eq!(mode(&workspace_dir.join(MEMORY_FILE)), 0o600);
        assert_eq!(mode(&conversation_file(&store, conversation.id)), 0o600);
    }

    #[test]
    fn concurrent_appends_from_shared_store_handles_preserve_every_turn() {
        use std::sync::{Arc, Barrier};

        let (_data, workspace, store) = setup();
        let workspace = workspace.path();
        let conversation = store
            .create_conversation(workspace, "Concurrent appends")
            .unwrap();
        let threads = 4;
        let turns_per_thread = 5;
        let barrier = Arc::new(Barrier::new(threads));
        let mut handles = Vec::new();
        for thread_index in 0..threads {
            let store = store.clone();
            let workspace = workspace.to_path_buf();
            let barrier = Arc::clone(&barrier);
            let id = conversation.id;
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for turn_index in 0..turns_per_thread {
                    store
                        .append_turn(
                            &workspace,
                            id,
                            &[TranscriptEntry::user(format!(
                                "thread-{thread_index}-turn-{turn_index}"
                            ))],
                        )
                        .unwrap();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }

        let saved = store.open_conversation(workspace, conversation.id).unwrap();
        assert_eq!(saved.entries.len(), threads * turns_per_thread);
        let texts: HashSet<&str> = saved
            .entries
            .iter()
            .map(|entry| entry.text.as_str())
            .collect();
        for thread_index in 0..threads {
            for turn_index in 0..turns_per_thread {
                let expected = format!("thread-{thread_index}-turn-{turn_index}");
                assert!(texts.contains(expected.as_str()), "missing {expected}");
            }
        }
        assert_eq!(texts.len(), threads * turns_per_thread);
    }

    #[test]
    fn concurrent_delete_and_append_never_resurrect_a_conversation() {
        use std::sync::{Arc, Barrier};

        let (_data, workspace, store) = setup();
        let workspace = workspace.path();
        let conversation = store.create_conversation(workspace, "Delete race").unwrap();
        let path = store.conversation_path(workspace, conversation.id).unwrap();
        let barrier = Arc::new(Barrier::new(2));

        let deleter = {
            let store = store.clone();
            let workspace = workspace.to_path_buf();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                store.delete_conversation(&workspace, conversation.id)
            })
        };
        let appender = {
            let store = store.clone();
            let workspace = workspace.to_path_buf();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                let mut outcomes = Vec::new();
                for index in 0..8 {
                    outcomes.push(store.append_turn(
                        &workspace,
                        conversation.id,
                        &[TranscriptEntry::user(format!("late-{index}"))],
                    ));
                }
                outcomes
            })
        };

        let delete_result = deleter.join().unwrap();
        let append_results = appender.join().unwrap();
        assert!(
            delete_result.is_ok(),
            "delete should remove the conversation"
        );
        for result in append_results {
            if let Err(error) = result {
                assert!(
                    format!("{error:#}").contains("not found"),
                    "only not-found errors are expected after deletion: {error:#}"
                );
            }
        }
        assert!(
            !path.exists(),
            "delete must remain final, with no resurrected file"
        );
        assert!(store.open_conversation(workspace, conversation.id).is_err());
        assert!(
            store
                .delete_conversation(workspace, conversation.id)
                .is_err()
        );
    }

    #[test]
    fn loaded_settings_normalize_last_workspace_without_rewriting_the_file() {
        let (_data, workspace, store) = setup();
        let raw_path = {
            #[cfg(windows)]
            {
                // Legacy settings may contain the verbatim std canonical form.
                fs::canonicalize(workspace.path()).unwrap()
            }
            #[cfg(not(windows))]
            {
                workspace.path().join(".")
            }
        };
        let settings = Settings {
            last_workspace: Some(raw_path),
            source: "local".into(),
            model: "qwen3-coder".into(),
            base_url: "http://localhost:8080/v1".into(),
            api_key_env: Some("OPENAI_API_KEY".into()),
            guidance: Some("Keep it concise.".into()),
        };
        let path = store.root().join(SETTINGS_FILE);
        let raw_bytes = serde_json::to_vec_pretty(&settings).unwrap();
        fs::write(&path, &raw_bytes).unwrap();

        let loaded = store.load_settings().unwrap();
        let expected = disk::canonicalize(workspace.path()).unwrap();
        assert_eq!(loaded.last_workspace.as_deref(), Some(expected.as_path()));
        assert_eq!(loaded.source, "local");
        assert_eq!(fs::read(&path).unwrap(), raw_bytes);
        #[cfg(windows)]
        assert!(
            !loaded
                .last_workspace
                .unwrap()
                .as_os_str()
                .to_string_lossy()
                .starts_with(r"\\?\")
        );
    }

    #[test]
    fn workspace_identity_hash_keeps_legacy_canonical_representation() {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let store = Store::open_at(data.path()).unwrap();
        let legacy_canonical = fs::canonicalize(workspace.path()).unwrap();
        let expected = store
            .root()
            .join(WORKSPACES_DIR)
            .join(workspace_key(&legacy_canonical));

        assert_eq!(store.workspace_dir(workspace.path()).unwrap(), expected);
        assert_eq!(
            store.workspace_dir(&workspace.path().join(".")).unwrap(),
            expected
        );
    }

    #[test]
    fn append_turn_warning_reports_committed_sync_failure_without_duplicates() {
        let (_data, workspace, store) = setup();
        let workspace = workspace.path();
        let conversation = store.create_conversation(workspace, "Sync append").unwrap();

        disk::fail_dir_sync_after(0);
        let (updated, warning) = store
            .append_turn_with_warning(workspace, conversation.id, &[TranscriptEntry::user("once")])
            .unwrap();
        assert_eq!(updated.entries.len(), 1);
        let warning = warning.expect("committed sync failure must surface a warning");
        assert!(warning.contains("written"), "{warning}");
        assert!(warning.contains("syncing"), "{warning}");
        assert_eq!(
            store
                .open_conversation(workspace, conversation.id)
                .unwrap()
                .entries
                .len(),
            1
        );

        // The legacy API treats a committed replacement as success too, so
        // callers do not keep a pending tail and append it a second time.
        disk::fail_dir_sync_after(0);
        let updated = store
            .append_turn(
                workspace,
                conversation.id,
                &[TranscriptEntry::user("twice")],
            )
            .unwrap();
        assert_eq!(updated.entries.len(), 2);
        let stored = store.open_conversation(workspace, conversation.id).unwrap();
        assert_eq!(
            stored
                .entries
                .iter()
                .map(|entry| entry.text.as_str())
                .collect::<Vec<_>>(),
            vec!["once", "twice"]
        );
    }

    #[test]
    fn delete_warning_reports_committed_sync_failure_and_removes_once() {
        let (_data, workspace, store) = setup();
        let workspace = workspace.path();
        let first = store.create_conversation(workspace, "Sync delete").unwrap();
        let path = conversation_file(&store, first.id);

        disk::fail_dir_sync_after(0);
        let warning = store
            .delete_conversation_with_warning(workspace, first.id)
            .unwrap()
            .expect("committed delete sync failure must surface a warning");
        assert!(warning.contains("deleted"), "{warning}");
        assert!(warning.contains("syncing"), "{warning}");
        assert!(!path.exists());
        assert!(store.open_conversation(workspace, first.id).is_err());

        let second = store
            .create_conversation(workspace, "Legacy delete")
            .unwrap();
        let second_path = conversation_file(&store, second.id);
        disk::fail_dir_sync_after(0);
        store.delete_conversation(workspace, second.id).unwrap();
        assert!(!second_path.exists());
    }

    #[test]
    fn oversize_reads_and_saves_leave_existing_bytes_intact() {
        let (_data, workspace, store) = setup();
        let workspace = workspace.path();

        // Memory read overflow is rejected before allocation; memory save
        // overflow never reaches the filesystem.
        let memory_path = store.memory_path(workspace).unwrap();
        fs::write(&memory_path, b"keep").unwrap();
        {
            let file = fs::OpenOptions::new()
                .write(true)
                .open(&memory_path)
                .unwrap();
            file.set_len(MAX_MEMORY_BYTES as u64 + 1).unwrap();
        }
        let error = store.load_memory(workspace).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("exceeding"), "{message}");
        assert!(message.contains("left untouched"), "{message}");
        assert_eq!(
            fs::metadata(&memory_path).unwrap().len(),
            MAX_MEMORY_BYTES as u64 + 1
        );
        let mut prefix = [0u8; 4];
        fs::File::open(&memory_path)
            .unwrap()
            .read_exact(&mut prefix)
            .unwrap();
        assert_eq!(&prefix, b"keep");

        fs::write(&memory_path, b"small memory").unwrap();
        let oversized_memory = "m".repeat(MAX_MEMORY_BYTES + 1);
        let error = store.save_memory(workspace, &oversized_memory).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("limit"), "{message}");
        assert!(message.contains("left untouched"), "{message}");
        assert_eq!(fs::read(&memory_path).unwrap(), b"small memory");

        // Settings read/write overflow preserves the exact previous bytes.
        let settings_path = store.root().join(SETTINGS_FILE);
        store.save_settings(&Settings::default()).unwrap();
        let small_settings = fs::read(&settings_path).unwrap();
        let oversized_settings = format!(
            "{{\"guidance\":\"{}\"}}\n",
            "g".repeat(MAX_SETTINGS_BYTES + 1)
        );
        fs::write(&settings_path, oversized_settings.as_bytes()).unwrap();
        let error = store.load_settings().unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("exceeding"), "{message}");
        assert!(message.contains("left untouched"), "{message}");
        assert_eq!(
            fs::read(&settings_path).unwrap(),
            oversized_settings.as_bytes()
        );

        store.save_settings(&Settings::default()).unwrap();
        assert_eq!(fs::read(&settings_path).unwrap(), small_settings);
        let oversized_fields = Settings {
            guidance: Some("g".repeat(MAX_SETTINGS_BYTES + 1)),
            ..Settings::default()
        };
        let error = store.save_settings(&oversized_fields).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("limit"), "{message}");
        assert!(message.contains("left untouched"), "{message}");
        assert_eq!(fs::read(&settings_path).unwrap(), small_settings);

        // Conversation read overflow is detected from metadata before reading;
        // append overflow checks entry count before writing.
        let oversized = store
            .create_conversation(workspace, "Oversized read")
            .unwrap();
        let oversized_path = conversation_file(&store, oversized.id);
        fs::write(&oversized_path, b"keep").unwrap();
        {
            let file = fs::OpenOptions::new()
                .write(true)
                .open(&oversized_path)
                .unwrap();
            file.set_len(MAX_CONVERSATION_BYTES as u64 + 1).unwrap();
        }
        let error = store
            .open_conversation(workspace, oversized.id)
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("exceeding"), "{message}");
        assert!(message.contains("left untouched"), "{message}");
        assert_eq!(
            fs::metadata(&oversized_path).unwrap().len(),
            MAX_CONVERSATION_BYTES as u64 + 1
        );
        let mut prefix = [0u8; 4];
        fs::File::open(&oversized_path)
            .unwrap()
            .read_exact(&mut prefix)
            .unwrap();
        assert_eq!(&prefix, b"keep");
        let error = store.list_conversations(workspace).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("exceeding"), "{message}");
        assert_eq!(
            fs::metadata(&oversized_path).unwrap().len(),
            MAX_CONVERSATION_BYTES as u64 + 1
        );

        let normal = store
            .create_conversation(workspace, "Too many entries")
            .unwrap();
        let normal_path = conversation_file(&store, normal.id);
        let before = fs::read(&normal_path).unwrap();
        let too_many_entries = vec![TranscriptEntry::user("x"); MAX_CONVERSATION_ENTRIES + 1];
        let error = store
            .append_turn_with_warning(workspace, normal.id, &too_many_entries)
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("entry limit"), "{message}");
        assert!(message.contains("left untouched"), "{message}");
        assert_eq!(fs::read(&normal_path).unwrap(), before);
        assert!(
            store
                .open_conversation(workspace, normal.id)
                .unwrap()
                .entries
                .is_empty()
        );
    }

    #[test]
    fn long_normal_chat_round_trips_and_tail_context_matches_full_history() {
        let (_data, workspace, store) = setup();
        let workspace = workspace.path();
        let conversation = store.create_conversation(workspace, "Long chat").unwrap();
        let entries: Vec<TranscriptEntry> = (0..120)
            .map(|index| {
                if index % 2 == 0 {
                    TranscriptEntry::user(format!("question {index}: {}", "q".repeat(900)))
                } else {
                    TranscriptEntry::assistant(format!("answer {index}: {}", "a".repeat(900)))
                }
            })
            .collect();
        let saved = store
            .append_turn(workspace, conversation.id, &entries)
            .unwrap();
        assert_eq!(saved.entries.len(), entries.len());
        assert_eq!(
            store.list_conversations(workspace).unwrap()[0].entry_count,
            entries.len()
        );

        let loaded = store.open_conversation(workspace, conversation.id).unwrap();
        assert_eq!(loaded.entries, entries);

        for limits in [
            ContextLimits::default(),
            ContextLimits {
                max_history_entries: 0,
                ..ContextLimits::default()
            },
            ContextLimits {
                max_history_entries: 7,
                max_history_chars: 2500,
                max_entry_chars: 900,
            },
        ] {
            let expected = AgentContext::build("", "", &entries, "next question", &limits);
            let actual = store
                .build_context(workspace, conversation.id, "next question", &limits)
                .unwrap();
            assert_eq!(actual, expected);
            assert_eq!(actual.prompt, "next question");
        }
    }

    #[cfg(unix)]
    #[test]
    fn historic_loose_modes_are_tightened_without_touching_external_paths() {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let ws = workspace.path();
        let root = data.path().join("aero");
        let workspaces = root.join(WORKSPACES_DIR);
        let identity = disk::workspace_identity_path(ws).unwrap();
        let workspace_dir = workspaces.join(workspace_key(&identity));
        let conversations = workspace_dir.join(CONVERSATIONS_DIR);
        fs::create_dir_all(&conversations).unwrap();

        let settings = Settings::default();
        let settings_path = root.join(SETTINGS_FILE);
        let settings_bytes = {
            let mut bytes = serde_json::to_vec_pretty(&settings).unwrap();
            bytes.push(b'\n');
            bytes
        };
        fs::write(&settings_path, &settings_bytes).unwrap();
        let memory_path = workspace_dir.join(MEMORY_FILE);
        fs::write(&memory_path, b"historic memory").unwrap();
        let conversation = Conversation {
            id: ConversationId::new(),
            name: "Historic".into(),
            created_at_ms: 1,
            updated_at_ms: 2,
            entries: vec![TranscriptEntry::user("hi")],
        };
        let conversation_path = conversations.join(format!("{}.json", conversation.id));
        fs::write(
            &conversation_path,
            serde_json::to_vec_pretty(&conversation).unwrap(),
        )
        .unwrap();
        let lock_path = workspace_dir.join(WORKSPACE_LOCK_FILE);
        fs::write(&lock_path, b"").unwrap();

        for dir in [&root, &workspaces, &workspace_dir, &conversations] {
            set_mode(dir, 0o755);
        }
        for file in [&settings_path, &memory_path, &conversation_path, &lock_path] {
            set_mode(file, 0o644);
        }
        set_mode(ws, 0o755);
        let external_file = ws.join("user-file.txt");
        fs::write(&external_file, b"user content").unwrap();
        set_mode(&external_file, 0o644);

        let store = Store::open_at(&root).unwrap();
        assert_eq!(unix_mode(store.root()), 0o700);
        assert_eq!(store.load_settings().unwrap(), settings);
        assert_eq!(unix_mode(&settings_path), 0o600);
        assert_eq!(store.load_memory(ws).unwrap(), "historic memory");
        assert_eq!(unix_mode(&memory_path), 0o600);
        let opened = store.open_conversation(ws, conversation.id).unwrap();
        assert_eq!(opened, conversation);
        assert_eq!(unix_mode(&conversation_path), 0o600);
        assert_eq!(store.list_conversations(ws).unwrap()[0].id, conversation.id);
        store
            .append_turn(ws, conversation.id, &[TranscriptEntry::user("next")])
            .unwrap();
        assert_eq!(unix_mode(&lock_path), 0o600);
        assert_eq!(unix_mode(&conversation_path), 0o600);
        assert_eq!(unix_mode(&workspaces), 0o700);
        assert_eq!(unix_mode(&workspace_dir), 0o700);
        assert_eq!(unix_mode(&conversations), 0o700);

        // External workspace paths/ files are never re-permissioned.
        assert_eq!(unix_mode(ws), 0o755);
        assert_eq!(unix_mode(&external_file), 0o644);
        assert_eq!(fs::read(&external_file).unwrap(), b"user content");
    }

    #[cfg(unix)]
    #[test]
    fn private_state_aliases_and_fifos_are_rejected_without_side_effects() {
        use std::os::unix::fs::{FileTypeExt, symlink};

        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let external = tempdir().unwrap();

        // Symlinked settings file: reject, never chmod/traverse the target.
        let external_secret = external.path().join("secret.json");
        fs::write(&external_secret, b"{\"source\":\"local\"}").unwrap();
        set_mode(&external_secret, 0o644);
        let root = data.path().join("aero-symlink-file");
        fs::create_dir(&root).unwrap();
        symlink(&external_secret, root.join(SETTINGS_FILE)).unwrap();
        let store = Store::open_at(&root).unwrap();
        let error = store.load_settings().unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("symlink"), "{message}");
        assert_eq!(unix_mode(&external_secret), 0o644);
        assert_eq!(
            fs::read(&external_secret).unwrap(),
            b"{\"source\":\"local\"}"
        );

        // Hard-linked settings file: reject without chmod of the shared inode.
        let hard_external = external.path().join("hard-secret.json");
        fs::write(&hard_external, b"{\"source\":\"local\"}").unwrap();
        set_mode(&hard_external, 0o644);
        let hard_root = data.path().join("aero-hardlink");
        fs::create_dir(&hard_root).unwrap();
        fs::hard_link(&hard_external, hard_root.join(SETTINGS_FILE)).unwrap();
        let hard_store = Store::open_at(&hard_root).unwrap();
        let error = hard_store.load_settings().unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("hard link"), "{message}");
        assert_eq!(unix_mode(&hard_external), 0o644);
        assert_eq!(fs::read(&hard_external).unwrap(), b"{\"source\":\"local\"}");

        // Symlinked app-data root and symlinked managed subdirectory.
        let shared_dir = external.path().join("shared-dir");
        fs::create_dir(&shared_dir).unwrap();
        set_mode(&shared_dir, 0o755);
        let root_link = data.path().join("aero-root-link");
        symlink(&shared_dir, &root_link).unwrap();
        let error = Store::open_at(&root_link).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("symlink"), "{message}");
        assert_eq!(unix_mode(&shared_dir), 0o755);

        let linked_root = data.path().join("aero-linked-workspaces");
        fs::create_dir(&linked_root).unwrap();
        let outside_workspaces = external.path().join("outside-workspaces");
        fs::create_dir(&outside_workspaces).unwrap();
        set_mode(&outside_workspaces, 0o755);
        symlink(&outside_workspaces, linked_root.join(WORKSPACES_DIR)).unwrap();
        let linked_store = Store::open_at(&linked_root).unwrap();
        let error = linked_store
            .list_conversations(workspace.path())
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("symlink") || message.contains("real directory"),
            "{message}"
        );
        assert_eq!(unix_mode(&outside_workspaces), 0o755);
        assert!(outside_workspaces.read_dir().unwrap().next().is_none());

        // FIFO state paths must fail promptly and never block or be replaced.
        let fifo_root = data.path().join("aero-fifo");
        fs::create_dir(&fifo_root).unwrap();
        let fifo_store = Store::open_at(&fifo_root).unwrap();
        let settings_fifo = fifo_root.join(SETTINGS_FILE);
        make_fifo(&settings_fifo);
        let error = fifo_store.load_settings().unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("FIFO"), "{message}");
        assert!(
            fs::symlink_metadata(&settings_fifo)
                .unwrap()
                .file_type()
                .is_fifo()
        );

        let ws = workspace.path();
        fifo_store.save_memory(ws, "ok").unwrap();
        let memory_path = fifo_store.memory_path(ws).unwrap();
        fs::remove_file(&memory_path).unwrap();
        make_fifo(&memory_path);
        let error = fifo_store.load_memory(ws).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("FIFO"), "{message}");
        assert!(
            fs::symlink_metadata(&memory_path)
                .unwrap()
                .file_type()
                .is_fifo()
        );
    }

    #[test]
    fn stale_temp_snapshots_are_reaped_only_in_managed_directories() {
        let (data, workspace, store) = setup();
        let ws = workspace.path();
        let conversation = store.create_conversation(ws, "Temp owner").unwrap();
        let root = store.root().to_path_buf();
        let workspace_dir = store.workspace_dir(ws).unwrap();
        let conversations = store.conversations_dir(ws).unwrap();
        let external = tempdir().unwrap();
        let old = std::time::Duration::from_secs(2 * 60 * 60);
        let id = "0123456789abcdef0123456789abcdef";

        let stale_root = root.join(format!(".settings.json.{id}.tmp"));
        let stale_workspace = workspace_dir.join(format!(".memory.md.{id}.tmp"));
        let stale_conversation = conversations.join(format!(".{}.json.{id}.tmp", conversation.id));
        let live_conversation =
            conversations.join(format!(".{}.json.{id}.tmp", ConversationId::new()));
        let unrelated_fixed = root.join("settings.json.tmp");
        let unrelated_hidden = conversations.join(format!(".notes.{id}.tmp.bak"));
        let external_stale = external.path().join(format!(".settings.json.{id}.tmp"));
        let exact_directory = workspace_dir.join(format!(".graph.json.{id}.tmp"));

        write_file_with_age(&stale_root, b"stale root", old);
        write_file_with_age(&stale_workspace, b"stale workspace", old);
        write_file_with_age(&stale_conversation, b"stale conversation", old);
        write_file_with_age(&live_conversation, b"live", std::time::Duration::ZERO);
        write_file_with_age(&unrelated_fixed, b"unrelated fixed", old);
        write_file_with_age(&unrelated_hidden, b"unrelated hidden", old);
        write_file_with_age(&external_stale, b"external", old);
        fs::create_dir(&exact_directory).unwrap();

        #[cfg(unix)]
        let (symlink_path, hardlink_path, external_target) = {
            use std::os::unix::fs::symlink;
            let target = external.path().join("live-target");
            write_file_with_age(&target, b"target", old);
            let link = conversations.join(format!(".symlink.md.{id}.tmp"));
            symlink(&target, &link).unwrap();
            let hardlink = conversations.join(format!(".hardlink.md.{id}.tmp"));
            fs::hard_link(&target, &hardlink).unwrap();
            (link, hardlink, target)
        };

        // Reopening the app-data root reaps abandoned managed snapshots.
        let store = Store::open_at(data.path()).unwrap();
        assert!(!stale_root.exists());
        assert!(!stale_workspace.exists());
        assert!(!stale_conversation.exists());
        assert!(live_conversation.exists());
        assert_eq!(fs::read(&live_conversation).unwrap(), b"live");
        assert!(unrelated_fixed.exists());
        assert!(unrelated_hidden.exists());
        assert!(exact_directory.is_dir());
        assert!(external_stale.exists());
        assert_eq!(fs::read(&external_stale).unwrap(), b"external");
        #[cfg(unix)]
        {
            assert!(fs::symlink_metadata(&symlink_path).is_ok());
            assert!(hardlink_path.exists());
            assert_eq!(fs::read(&external_target).unwrap(), b"target");
        }

        // Listing conversations also reaps old snapshots in that directory.
        let stale_after_open = conversations.join(format!(".{}.json.{id}.tmp", conversation.id));
        write_file_with_age(&stale_after_open, b"stale again", old);
        assert_eq!(store.list_conversations(ws).unwrap().len(), 1);
        assert!(!stale_after_open.exists());
    }

    #[test]
    fn json_escaping_accounting_matches_serde_exactly() {
        for sample in [
            "plain text",
            "quote \" and slash \\",
            "\u{0}\u{1}\u{1f}\u{8}\u{9}\u{a}\u{c}\u{d}",
            "unicode é 😀 and newline\n",
        ] {
            let encoded = serde_json::to_vec(sample).unwrap();
            assert_eq!(
                json_escaped_text_bytes(sample),
                encoded.len() - 2,
                "sample {sample:?} escaped length mismatch"
            );
        }
    }

    #[test]
    fn runner_ceiling_turns_fit_default_store_budget() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();

        // 5.7 MiB of U+0001 expands to ~34.2 MiB of JSON but must round-trip
        // byte-for-byte under the aligned 64 MiB serialized conversation budget.
        let conversation = store.create_conversation(ws, "control").unwrap();
        let control = "\u{0001}".repeat(5_700_000);
        let turn = vec![
            TranscriptEntry::user("ask"),
            TranscriptEntry::assistant(control.clone()),
        ];
        let saved = store.append_turn(ws, conversation.id, &turn).unwrap();
        assert_eq!(saved.entries[1].text, control);
        let loaded = store.open_conversation(ws, conversation.id).unwrap();
        assert_eq!(loaded.entries, turn);

        // One user plus the runner's full 65,536-tool-event ceiling must fit
        // and retain every entry exactly.
        let second = store.create_conversation(ws, "entries").unwrap();
        let mut many = vec![TranscriptEntry::user("ask")];
        many.extend(vec![TranscriptEntry::tool("x"); 65_536]);
        assert_eq!(many.len(), 65_537);
        let saved = store.append_turn(ws, second.id, &many).unwrap();
        assert_eq!(saved.entries.len(), many.len());
        let loaded = store.open_conversation(ws, second.id).unwrap();
        assert_eq!(loaded.entries.len(), many.len());
        assert!(loaded.entries.iter().skip(1).all(|entry| entry.text == "x"));
        let summary = store
            .list_conversations(ws)
            .unwrap()
            .into_iter()
            .find(|summary| summary.id == second.id)
            .expect("summary");
        assert_eq!(summary.entry_count, 65_537);
    }

    #[test]
    fn configured_entry_limits_round_trip_and_down_limits_reject_boundedly() {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let ws = workspace.path();
        let raised = ConversationLimits {
            max_entries: MAX_CONVERSATION_ENTRIES + 1,
            ..ConversationLimits::default()
        };
        let store = Store::open_at_with_limits(data.path(), raised).unwrap();
        let conversation = store.create_conversation(ws, "Raised").unwrap();
        let mut turn = vec![TranscriptEntry::user("ask")];
        turn.extend(vec![TranscriptEntry::tool("x"); MAX_CONVERSATION_ENTRIES]);
        assert_eq!(turn.len(), raised.max_entries);
        let saved = store.append_turn(ws, conversation.id, &turn).unwrap();
        assert_eq!(saved.entries.len(), raised.max_entries);
        let loaded = store.open_conversation(ws, conversation.id).unwrap();
        assert_eq!(loaded.entries, turn);
        let summaries = store.list_conversations(ws).unwrap();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].entry_count, raised.max_entries);
        let context = store
            .build_context(ws, conversation.id, "next", &ContextLimits::default())
            .unwrap();
        assert!(context.omitted_history > 0);
        assert!(!context.history.is_empty());

        let lowered = ConversationLimits {
            max_entries: 8,
            ..ConversationLimits::default()
        };
        let lowered_store = Store::open_at_with_limits(data.path(), lowered).unwrap();
        let path = conversation_file(&store, conversation.id);
        let before = fs::read(&path).unwrap();
        let open_error = lowered_store
            .open_conversation(ws, conversation.id)
            .unwrap_err();
        let list_error = lowered_store.list_conversations(ws).unwrap_err();
        let append_error = lowered_store
            .append_turn(ws, conversation.id, &[TranscriptEntry::user("more")])
            .unwrap_err();
        let continuation_error = lowered_store
            .append_turn_continuing_with_warning(
                ws,
                conversation.id,
                &[TranscriptEntry::user("more")],
                None,
            )
            .unwrap_err();
        let context_error = lowered_store
            .build_context(ws, conversation.id, "next", &ContextLimits::default())
            .unwrap_err();
        for error in [
            open_error,
            list_error,
            append_error,
            continuation_error,
            context_error,
        ] {
            let message = format!("{error:#}");
            assert!(message.contains("entry limit"), "{message}");
            assert!(message.contains("left untouched"), "{message}");
        }
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn strict_append_coalesces_runner_entry_burst_without_truncation() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        let conversation = store.create_conversation(ws, "Burst").unwrap();
        // Same shape as the review harness: one user plus MAX tools is one
        // entry over a single conversation's count budget. Adjacent tools are
        // coalesced with newline separators and every original item survives.
        let mut turn = vec![TranscriptEntry::user("ask")];
        turn.extend(vec![TranscriptEntry::tool("x"); MAX_CONVERSATION_ENTRIES]);
        let saved = store.append_turn(ws, conversation.id, &turn).unwrap();
        assert_eq!(saved.entries.len(), 2);
        assert_eq!(saved.entries[0].text, "ask");
        assert_eq!(
            saved.entries[1].text.split('\n').count(),
            MAX_CONVERSATION_ENTRIES
        );
        assert!(saved.entries[1].text.split('\n').all(|line| line == "x"));
        // No text bytes were dropped: original items plus separators.
        assert_eq!(
            saved.entries[1].text.len(),
            MAX_CONVERSATION_ENTRIES * 2 - 1
        );
        let loaded = store.open_conversation(ws, saved.id).unwrap();
        assert_eq!(loaded.entries, saved.entries);
        // The prior empty chat remains intact as the earlier part of the order.
        assert!(
            store
                .open_conversation(ws, conversation.id)
                .unwrap()
                .entries
                .is_empty()
        );
        assert!(saved.id != conversation.id);
    }

    #[test]
    fn continuation_handles_near_full_chat_and_exact_escape_budget() {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let ws = workspace.path();
        let limits = ConversationLimits {
            max_bytes: 8 * 1024,
            max_entries: 16,
        };
        let store = Store::open_at_with_limits(data.path(), limits).unwrap();
        let conversation = store
            .create_conversation(ws, "Action build · Release notes")
            .unwrap();

        // Fill the existing chat with plain text (~3 KiB), then append a turn
        // whose raw text is small but whose U+0001 JSON expansion is ~6 KiB.
        // Exact serialized accounting must rotate instead of comparing raw bytes.
        store
            .append_turn(
                ws,
                conversation.id,
                &[
                    TranscriptEntry::user("seed"),
                    TranscriptEntry::assistant("a".repeat(3000)),
                ],
            )
            .unwrap();
        let next = vec![
            TranscriptEntry::user("next"),
            TranscriptEntry::assistant("\u{0001}".repeat(1000)),
        ];
        let outcome = store
            .append_turn_continuing_with_warning(
                ws,
                conversation.id,
                &next,
                Some("Action build · Release notes (continued)"),
            )
            .unwrap();
        let info = outcome.continued_from.expect("existing chat was full");
        assert_eq!(info.previous_id, conversation.id);
        assert_eq!(info.reason, ContinuationReason::PreviousChatFull);
        assert_eq!(
            outcome.conversation.name,
            "Action build · Release notes (continued)"
        );
        assert_eq!(outcome.conversation.entries, next);
        assert!(outcome.conversation.id != conversation.id);
        // The previous chat is untouched and still openable.
        let old = store.open_conversation(ws, conversation.id).unwrap();
        assert_eq!(old.entries.len(), 2);
        assert_eq!(old.entries[1].text.len(), 3000);
        let summaries = store.list_conversations(ws).unwrap();
        assert_eq!(summaries.len(), 2);
        assert!(
            summaries
                .iter()
                .any(|chat| chat.name == "Action build · Release notes (continued)")
        );
    }

    #[test]
    fn continuation_coalesces_adjacent_entries_without_dropping_text() {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let ws = workspace.path();
        let limits = ConversationLimits {
            max_bytes: 4096,
            max_entries: 4,
        };
        let store = Store::open_at_with_limits(data.path(), limits).unwrap();
        let conversation = store.create_conversation(ws, "Tools").unwrap();
        let mut turn = vec![TranscriptEntry::user("ask")];
        turn.extend(vec![TranscriptEntry::tool("x"); 20]);
        let outcome = store
            .append_turn_continuing_with_warning(ws, conversation.id, &turn, None)
            .unwrap();
        let info = outcome
            .continued_from
            .expect("entry count forced continuation");
        assert_eq!(info.reason, ContinuationReason::TurnCoalesced);
        assert_eq!(outcome.conversation.entries.len(), 2);
        assert_eq!(outcome.conversation.entries[0].text, "ask");
        let merged = &outcome.conversation.entries[1].text;
        assert_eq!(merged.split('\n').collect::<Vec<_>>(), vec!["x"; 20]);
        assert!(outcome.conversation.name.ends_with("(continued)"));
        // Original empty chat remains untouched.
        assert!(
            store
                .open_conversation(ws, conversation.id)
                .unwrap()
                .entries
                .is_empty()
        );
    }

    #[test]
    fn permanently_oversized_turn_exports_full_recoverable_copy() {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let ws = workspace.path();
        let limits = ConversationLimits {
            max_bytes: 2048,
            max_entries: 8,
        };
        let store = Store::open_at_with_limits(data.path(), limits).unwrap();
        let conversation = store.create_conversation(ws, "Tiny").unwrap();
        let huge = "z".repeat(3000);
        let turn = vec![
            TranscriptEntry::user("keep me"),
            TranscriptEntry::assistant(huge.clone()),
        ];
        let error = store
            .append_turn_continuing_with_warning(ws, conversation.id, &turn, None)
            .unwrap_err();
        let limit = error
            .downcast_ref::<TurnStorageLimitError>()
            .expect("typed permanent storage-limit error");
        assert_eq!(limit.max_bytes, limits.max_bytes);
        assert_eq!(limit.max_entries, limits.max_entries);
        assert_eq!(store.list_conversations(ws).unwrap().len(), 1);
        assert!(
            store
                .open_conversation(ws, conversation.id)
                .unwrap()
                .entries
                .is_empty()
        );

        let (recovery, warning) = store
            .save_exceptional_tail_copy(conversation.id, &turn)
            .unwrap();
        assert!(warning.is_none());
        let recovered = fs::read_to_string(&recovery).unwrap();
        assert!(recovered.contains("keep me"));
        assert!(recovered.contains(&huge));
        assert!(recovered.contains("nothing was truncated"));
        assert!(recovery.starts_with(store.root()));
        // Recovery never writes into the user's workspace folder.
        assert!(fs::read_dir(ws).unwrap().next().is_none());
    }

    #[test]
    fn create_warning_reports_committed_sync_failure_without_retrying() {
        let (_data, workspace, store) = setup();
        let ws = workspace.path();
        disk::fail_dir_sync_after(0);
        let (conversation, warning) = store
            .create_conversation_with_warning(ws, "Created once")
            .unwrap();
        let warning = warning.expect("committed create must report durability warning");
        assert!(warning.contains("written"), "{warning}");
        assert!(warning.contains("syncing"), "{warning}");
        assert_eq!(store.list_conversations(ws).unwrap().len(), 1);
        assert_eq!(
            store.open_conversation(ws, conversation.id).unwrap().name,
            "Created once"
        );
    }
}
