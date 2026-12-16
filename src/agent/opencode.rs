//! OpenCode CLI adapter for Aero.
//!
//! Verified against OpenCode v2.5.0 (`opencode v2.5.0`).
//!
//! # CLI contract and version enforcement
//! Before model discovery, Ask's permission preflight or any run (Ask, Build or
//! tool-free proposal), the adapter checks `opencode --version` in fresh private
//! temporary working/config directories with project and Claude config loading
//! disabled and protective policies (including `plugin.use * deny` and
//! `tool.use * deny`). Only the verified v2.5.0 contract is accepted; missing,
//! malformed or unsupported version output fails before any further command is
//! dispatched. Cancellation during this version probe kills its process tree
//! and prevents dispatch. User configuration is never edited and the probe does
//! not read credential files.
//!
//! # How runs are executed
//! - Model discovery runs `opencode models --standalone` in a neutral directory
//!   and parses one `provider/model` reference per line. Nothing is hardcoded;
//!   the list reflects whatever the installed CLI and the user's configuration
//!   expose (including `opencode-go`, built-in `opencode/*` models and custom
//!   providers).
//! - Runs use `opencode run --standalone --format json --model
//!   provider/model[#variant] --agent <aero-ask|aero-build> --title aero`.
//!   `--standalone` is important: it starts a private server for this run that
//!   loads the per-run `OPENCODE_CONFIG_CONTENT` below. The shared background
//!   service would keep its own cached configuration and ignore this override.
//! - The prompt is delivered on stdin and never appears in argv. Images are
//!   written to fresh 0700/0600 temporary files with MIME-correct extensions and
//!   passed through `opencode run --file`; the temporary directory is removed
//!   when the run ends, fails or is cancelled.
//! - Authentication is inherited from the user's normal OpenCode environment
//!   (stored credentials, environment variables, running as the same user).
//!   This module never reads credential files, copies tokens, or edits global
//!   or project OpenCode configuration.
//!
//! # Ask vs Build
//! `Ask` selects the custom primary agent `aero-ask`, whose own rules provide
//! genuine default-deny before execution: `*:* deny`, followed by specific
//! allows only for the read-only tools `read`, `glob`, `grep` and `list`
//! (where OpenCode supports them), then explicit denies for `.env` / `.env.*`
//! reads and an allow for `.env.example`. Because OpenCode evaluates rules
//! last-match-wins, the agent's `*:* deny` comes after every top-level
//! user/project/inline allow, so wildcard grants (including for custom or
//! experimental tools) cannot re-enable mutating or unexpected tools.
//!
//! OpenCode orders top-level user/project/inline permission rules before a
//! custom agent's own rules. Appending `read:* allow` after those rules would
//! override explicit user denials (including a denial of `.env.example`), so
//! Ask first runs `opencode debug agents --standalone` with the same workspace,
//! environment and merged configuration to inspect the effective permission
//! list OpenCode computes for `aero-ask`. It verifies the expected OpenCode
//! v2.5.0 custom-agent defaults/trailing denials, copies all merged non-allow
//! rules (turning `ask` into `deny` because non-interactive Ask never prompts)
//! and replays them after its read-only allows. If the CLI's effective
//! permission shape cannot be verified, Ask fails closed before launching a
//! run rather than relying on unverified permissions. The preflight runs in the
//! normal Aero environment and does not read credential files or modify user
//! configuration.
//!
//! As defence in depth, the Ask preflight probe itself carries the full Ask
//! protective policies, and top-level `policies` for an Ask run also deny all
//! MCP servers, skills, external plugins (`plugin.use * deny`), web search
//! providers, permission saving and all tool use by default, allowing only
//! `read`, `glob`, `grep` and `list`. This prevents global or workspace
//! OpenCode plugins from executing during the preflight safety check as well
//! as during the run. `--auto` is never passed in Ask mode and
//! `--dangerously-skip-permissions` / `--yolo` are never passed.
//!
//! OpenCode v2.5.0 merges `policies` from system, global, explicit
//! `OPENCODE_CONFIG`, project/ancestor and inline config documents, evaluates
//! them last-match-wins, and orders external documents ahead of inline, so an
//! explicit global/project (or explicit/system) `plugin.use ... allow` policy
//! can override Aero's inline `plugin.use * deny`. Before launching Ask's
//! preflight or run (after the isolated version probe), the adapter therefore
//! inspects those readable JSON/JSONC config documents (`opencode.json` and
//! `opencode.jsonc`, including `experimental.policies`) and refuses Ask with a
//! clear error before launching if any contains a `plugin.use` allow or
//! `integration.use` `plugin:` allow. Unverifiable configs (symlinks,
//! non-regular or oversized files, invalid JSON/JSONC or malformed policy
//! shapes) also fail closed. Only config documents are inspected: auth/data
//! files are never read, and no credentials or config values are copied,
//! printed or exposed. Discovery, the isolated version probe, Build and the
//! isolated proposal path do not use this Ask-only guard and remain unchanged.
//!
//! `Build` selects the custom primary agent `aero-build`, which inherits
//! OpenCode's built-in Build defaults (`*:* allow`, `.env` protection and
//! browser/skill denials) and appends only restrictive rules:
//! `question:* deny`, `external_directory:* deny`. It runs with `--auto`,
//! which auto-approves only permissions that are not explicitly denied.
//! Because no wildcard allow rule is appended after user/project rules,
//! explicit user or project denials (for example of `shell` or `edit`) remain
//! effective. The model can therefore use shell, edit, write and other tools
//! in the trusted workspace without waiting for terminal input. `question` is
//! denied because non-interactive runs cancel (and fail on) unanswered
//! question forms.
//!
//! # Guarantees and caveats
//! - Ask is read-only at the OpenCode permission/tool layer and works on the
//!   CLI's own private server. An opt-in isolated real-CLI loopback regression
//!   drives the production run path (`RunContext::stream`, `finish_run`, real
//!   version checks/preflight/cancellation) from an inner test process started
//!   with `env_clear` and a disposable private profile/workspace. It verifies
//!   that the advertised model tool list contains only `glob`, `grep` and
//!   `read`, ordinary reads and `.env.example` work, `.env` files are denied,
//!   explicit global/project read denials including `.env.example` survive
//!   (even alongside broader wildcard grants), harmless global and project
//!   marker plugins are blocked before/during Ask safety checks (with
//!   positive controls in the same disposable profile), explicit project
//!   broad and global targeted `plugin.use` allow policies refuse Ask before
//!   preflight/run without executing markers, discovery stays isolated from
//!   project plugins, unexpected tools such as `opencode_session_rename`,
//!   automation and custom tools are unavailable, and no files are created.
//!   Build, a clean proposal-provider-unavailable failure with marker plugins
//!   present, an opt-in injected loopback proposal request-shape check that
//!   also leaves marker plugins untouched, and in-flight/pre-cancel
//!   cancellation are checked in the same regression.
//! - Permission rules are a tool-level policy, not an OS sandbox. In Build
//!   mode `shell` runs with the user's full privileges; the `shell` tool itself
//!   is allowed, so a shell command can still access paths outside the
//!   workspace even though direct `read`/`edit`/`write` tools are limited by
//!   `external_directory: deny`. Build is only for workspaces the user trusts.
//! - Global, project and inline OpenCode configuration is still merged by the
//!   CLI. An existing `OPENCODE_CONFIG_CONTENT` in the environment is merged
//!   (JSON objects only; JSONC content cannot be parsed here and is replaced
//!   for the child run). Global `policies` still apply. For Build, top-level
//!   user/project denials remain effective because the custom agent appends no
//!   wildcard allow. For Ask, the preflight captures merged user/project/inline
//!   non-allow rules and replays them after Ask's read-only allows, so explicit
//!   denials (including `.env.example`) remain effective. Ask fails closed if
//!   external config grants plugin use or cannot be verified, or if the
//!   preflight cannot verify the CLI's effective permission shape.
//! - The `.env` / `.env.*` rule blocks the `read` tool only; `glob` and `grep`
//!   remain available as read-only workspace search tools and can still match
//!   workspace files, including environment files. Ask also refuses to use
//!   external OpenCode plugins, MCP servers, skills and web-search providers,
//!   so a model that depends on one of those will not work in Ask.
//! - Cancellation is handled by [`RunContext::stream`], which kills the
//!   `opencode run --standalone` process group. The private `serve --stdio`
//!   child exits with it and drops the upstream provider connection (verified:
//!   both SIGTERM and SIGKILL of the run process aborted the in-flight local
//!   HTTP generation within one second).
//! - A top-level `error` event is treated as authoritative even if the CLI
//!   exits 0; a failing turn is reported as an error instead of success.
//! - `--title aero` prevents OpenCode from making a second model call to
//!   auto-title the session, and keeps prompt text out of argv entirely.
//! - OpenCode accepts attachments up to 10 MiB each; larger images are
//!   rejected here with a clear message (the shared UI allows up to 20 MiB per
//!   image).
//! - OpenCode persists session history in its own local database, as any normal
//!   `opencode run` invocation does.
//! - Proposal runs use a dedicated `aero-proposal` agent with `*:* deny`
//!   permissions, a fixed minimal `system` prompt, no tools advertised, and
//!   `OPENCODE_CONFIG_DIR` pointed at a fresh empty private directory with
//!   project config and Claude/AGENTS instruction loading disabled. Existing
//!   inline config is not merged and explicit `OPENCODE_CONFIG` is cleared, so
//!   providers defined only in global/project OpenCode config are unavailable
//!   in proposal mode and fail with an actionable error. Unavoidable CLI
//!   retention: OpenCode still appends model metadata, today's date, and a
//!   working-directory/platform environment block to the system prompt, and
//!   uses the normal data directory for authentication/session storage. Any
//!   reported tool-use event is rejected at runtime.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::{DirBuilder, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::private_temp::{OwnedTempDir, private_owned_tempdir};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value, json};
#[cfg(test)]
use tempfile::Builder as TempBuilder;

use super::host;
use super::*;

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(30);
const ASK_PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(30);
const VERSION_TIMEOUT: Duration = Duration::from_secs(30);
/// The only OpenCode CLI contract verified by this adapter.
const SUPPORTED_CLI_VERSION: &str = "2.5.0";
const ASK_AGENT: &str = "aero-ask";
const BUILD_AGENT: &str = "aero-build";
const PROPOSAL_AGENT: &str = "aero-proposal";
const SESSION_TITLE: &str = "aero";
const CONFIG_CONTENT_ENV: &str = "OPENCODE_CONFIG_CONTENT";
const CONFIG_DIR_ENV: &str = "OPENCODE_CONFIG_DIR";
const CONFIG_FILE_ENV: &str = "OPENCODE_CONFIG";
/// Upper bound on an OpenCode JSON/JSONC config file inspected before an Ask
/// run or preflight. Configuration files are parsed only for safety checks;
/// oversized or non-regular files fail closed rather than being read.
const MAX_OPENCODE_CONFIG_BYTES: u64 = 2 * 1024 * 1024;
/// `opencode run --file` rejects files larger than 10 MiB.
const MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;
const MAX_MODEL_ID_BYTES: usize = 512;
const MAX_TOOL_DETAIL_CHARS: usize = 120;
const MAX_TOOL_ERROR_CHARS: usize = 240;
const MAX_FATAL_ERROR_CHARS: usize = 4000;
/// Maximum simultaneously tracked text part ids in parser history.
const MAX_TEXT_PART_IDS: usize = 256;
/// Maximum accumulated parser text history across all tracked parts (8 MiB,
/// matching the ordinary chat event byte ceiling).
const MAX_TEXT_HISTORY_BYTES: usize = 8 * 1024 * 1024;
/// Maximum deduplicated tool call/status keys retained for replay suppression.
const MAX_EMITTED_TOOL_KEYS: usize = 4_096;
/// Maximum bytes charged to retained exact dedup keys (both the set and FIFO
/// copies are charged). Oversized keys are not retained rather than hashed
/// into a shorter identifier that could alias a distinct key.
const MAX_DEDUP_KEY_BYTES: usize = 1024 * 1024;
/// Upper bound on merged user/project/inline rules copied into the Ask
/// preflight replay; an unexpectedly large list fails closed.
const MAX_ASK_USER_RULES: usize = 4_096;
/// Synthetic final probe-agent rule used to verify that OpenCode still orders
/// all merged user/project/inline rules before the agent's own rules.
const ASK_PROBE_SENTINEL_ACTION: &str = "aero_preflight_order_sentinel";

/// The only tool actions Ask permits. Everything else is denied by default,
/// including experimental, automation, session/worktree, MCP and custom tools.
const ASK_READ_ONLY_TOOL_ACTIONS: &[&str] = &["read", "glob", "grep", "list"];

/// Tool actions that can change the workspace, run commands, reach the network,
/// delegate work or ask/answer questions. Proposal runs deny them individually
/// as defence in depth alongside a wildcard `tool.use` deny; Ask does not rely
/// on this list, using an explicit `*:* deny` permission instead.
const MUTATING_TOOL_ACTIONS: &[&str] = &[
    "shell",
    "bash",
    "edit",
    "write",
    "patch",
    "multiedit",
    "apply_patch",
    "subagent",
    "task",
    "execute",
    "webfetch",
    "websearch",
    "skill",
    "question",
    "browser",
    "external_directory",
    "artifact_publish",
    "generate_image",
    "image_generate",
    "generate_video",
    "video_generate",
    "mcp",
    "mcp*",
];

/// Discover OpenCode models via `opencode models --standalone`.
///
/// The list is fetched fresh on every call so the UI can refresh and filter
/// it; results are not cached here. Only `Source::OpenCode` is supported.
#[cfg(test)]
pub(super) fn discover(source: Source, local: &LocalConfig) -> Result<Vec<Model>> {
    discover_cancellable(source, local, None)
}

pub(super) fn discover_cancellable(
    source: Source,
    local: &LocalConfig,
    cancel: Option<&CancellationHandle>,
) -> Result<Vec<Model>> {
    let _ = local;
    if !matches!(source, Source::OpenCode) {
        bail!("The OpenCode adapter only discovers models for the OpenCode source.");
    }
    if cancel.is_some_and(CancellationHandle::is_cancelled) {
        bail!("cancelled");
    }
    let program = resolve_opencode_program()?;
    if cancel.is_some_and(CancellationHandle::is_cancelled) {
        bail!("cancelled");
    }
    discover_with_path_cancel(&program, cancel)
}

fn resolve_opencode_program() -> Result<PathBuf> {
    host::resolve_cli(host::OPENCODE_CLI_ENV, "opencode").map_err(|err| {
        anyhow!(
            "OpenCode CLI (`opencode`) is not available: {err:#}\n\nInstall OpenCode and make sure `opencode --version` works on your PATH, or set AERO_OPENCODE_CLI to the executable."
        )
    })
}

#[cfg(all(test, unix))]
fn discover_with_program(program: &str) -> Result<Vec<Model>> {
    discover_with_path(Path::new(program))
}

#[cfg(all(test, unix))]
fn discover_with_path(program: &Path) -> Result<Vec<Model>> {
    discover_with_path_cancel(program, None)
}

fn discover_with_path_cancel(
    program: &Path,
    cancel: Option<&CancellationHandle>,
) -> Result<Vec<Model>> {
    if cancel.is_some_and(CancellationHandle::is_cancelled) {
        bail!("cancelled");
    }
    let version_check = verify_supported_cli_version(program, |command, timeout| {
        capture_with_cancel(command, timeout, cancel)
    });
    if cancel.is_some_and(CancellationHandle::is_cancelled) {
        bail!("cancelled");
    }
    version_check?;
    if cancel.is_some_and(CancellationHandle::is_cancelled) {
        bail!("cancelled");
    }
    let mut command = host::command_with_args(program, ["models", "--standalone"])?;
    // Model availability is a property of the installed CLI and the user's
    // global configuration/auth, not of whatever project happens to be the
    // process working directory.
    command.current_dir(std::env::temp_dir());
    let output = capture_with_cancel(command, DISCOVERY_TIMEOUT, cancel)
        .with_context(|| "failed to discover OpenCode models (`opencode models --standalone`)")?;
    if cancel.is_some_and(CancellationHandle::is_cancelled) {
        bail!("cancelled");
    }
    Ok(parse_models_output(&output))
}

/// Parse and enforce the supported `opencode --version` output. Only the
/// verified v2.5.0 contract is accepted; missing, malformed or other versions
/// fail before any model/run/preflight dispatch.
fn parse_supported_cli_version(output: &str) -> Result<String> {
    let cleaned = strip_ansi(output);
    let text = cleaned.trim();
    if text.is_empty() {
        bail!(
            "OpenCode CLI returned an empty or missing version string; Aero requires OpenCode v{SUPPORTED_CLI_VERSION} (`opencode --version` must print `opencode v{SUPPORTED_CLI_VERSION}`)"
        );
    }
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let version_token = match tokens.as_slice() {
        [version] => *version,
        [program, version] if *program == "opencode" => *version,
        _ => bail!(
            "malformed OpenCode CLI version output `{text}`; expected `opencode v{SUPPORTED_CLI_VERSION}`"
        ),
    };
    let version = version_token.strip_prefix('v').unwrap_or(version_token);
    let mut parts = version.split('.');
    let parsed = (parts.next(), parts.next(), parts.next(), parts.next());
    let (Some(major), Some(minor), Some(patch), None) = parsed else {
        bail!(
            "malformed OpenCode CLI version `{text}`; expected `opencode v{SUPPORTED_CLI_VERSION}`"
        );
    };
    if [major, minor, patch]
        .iter()
        .any(|part| part.is_empty() || !part.chars().all(|character| character.is_ascii_digit()))
    {
        bail!(
            "malformed OpenCode CLI version `{text}`; expected `opencode v{SUPPORTED_CLI_VERSION}`"
        );
    }
    if version != SUPPORTED_CLI_VERSION {
        bail!(
            "unsupported OpenCode CLI version `{version}`; Aero requires OpenCode v{SUPPORTED_CLI_VERSION} (found `{text}`). Install a compatible CLI or set AERO_OPENCODE_CLI to OpenCode v{SUPPORTED_CLI_VERSION}"
        );
    }
    Ok(version.to_string())
}

/// Protective policies and isolation used for the version probe. The probe
/// runs in fresh private temporary directories with project/Claude config
/// loading disabled, and denies plugin/tool/MCP/skill/websearch use so no
/// workspace or global OpenCode plugin can execute before the CLI is trusted.
fn version_probe_config() -> Value {
    let mut root = Map::new();
    root.insert("policies".to_string(), Value::Array(ask_policies()));
    root.insert("instructions".to_string(), Value::Array(Vec::new()));
    root.insert("share".to_string(), Value::String("disabled".to_string()));
    Value::Object(root)
}

fn prepare_version_probe_command(
    program: &Path,
    workspace: &Path,
    config_dir: &Path,
    profile: &Path,
) -> Result<Command> {
    let content = serde_json::to_string(&version_probe_config())
        .context("could not serialize OpenCode version probe config")?;
    let mut command = host::command_with_args(program, ["--version"])?;
    command.current_dir(workspace);
    command.env_remove("OPENCODE_CONFIG");
    command.env(CONFIG_DIR_ENV, config_dir);
    command.env(CONFIG_CONTENT_ENV, content);
    command.env("HOME", profile.join("home"));
    command.env("XDG_CONFIG_HOME", profile.join("config"));
    command.env("XDG_DATA_HOME", profile.join("data"));
    command.env("XDG_CACHE_HOME", profile.join("cache"));
    command.env("XDG_STATE_HOME", profile.join("state"));
    command.env("OPENCODE_CONFIG_PROJECT_DISABLE", "1");
    command.env("OPENCODE_DISABLE_PROJECT_CONFIG", "1");
    command.env("OPENCODE_DISABLE_CLAUDE_CODE", "1");
    command.env("OPENCODE_DISABLE_CLAUDE_CODE_PROMPT", "1");
    command.env("OPENCODE_DISABLE_CLAUDE_CODE_SKILLS", "1");
    command.env("OPENCODE_DISABLE_MODELS_FETCH", "1");
    command.env("OPENCODE_DISABLE_AUTOUPDATE", "true");
    Ok(command)
}

fn verify_supported_cli_version(
    program: &Path,
    run: impl FnOnce(Command, Duration) -> Result<String>,
) -> Result<()> {
    let cwd = private_owned_tempdir("aero-opencode-version-cwd-").context(
        "could not create an isolated temporary directory for the OpenCode version probe",
    )?;
    let config_dir = private_owned_tempdir("aero-opencode-version-config-").context(
        "could not create an isolated temporary config directory for the OpenCode version probe",
    )?;
    let profile = private_owned_tempdir("aero-opencode-version-profile-").context(
        "could not create an isolated disposable profile for the OpenCode version probe",
    )?;
    for sub in ["home", "config", "data", "cache", "state"] {
        let path = profile.path().join(sub);
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder
            .create(&path)
            .with_context(|| format!("could not create isolated version probe directory {sub}"))?;
    }
    let command =
        prepare_version_probe_command(program, cwd.path(), config_dir.path(), profile.path())?;
    let output = run(command, VERSION_TIMEOUT).with_context(|| {
        format!(
            "failed to verify the OpenCode CLI contract and version (`{} --version`); Aero requires OpenCode v{SUPPORTED_CLI_VERSION}",
            program.display()
        )
    })?;
    parse_supported_cli_version(&output).with_context(|| {
        format!(
            "OpenCode CLI contract check failed (`{} --version`); Aero requires OpenCode v{SUPPORTED_CLI_VERSION}",
            program.display()
        )
    })?;
    Ok(())
}

/// Parse `opencode models` stdout: one `provider/model[#variant]` per line.
/// ANSI styling, blanks, duplicates and malformed lines are tolerated.
fn parse_models_output(output: &str) -> Vec<Model> {
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    for raw in output.lines() {
        let cleaned = strip_ansi(raw);
        let line = cleaned.trim();
        if !is_valid_model_id(line) {
            continue;
        }
        if seen.insert(line.to_string()) {
            models.push(Model {
                source: Source::OpenCode,
                id: line.to_string(),
                label: line.to_string(),
            });
        }
    }
    models
}

fn strip_ansi(input: &str) -> String {
    if !input.contains('\u{1b}') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            out.push(ch);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                // CSI: consume up to and including the final byte.
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                // OSC: consume until BEL or ST.
                while let Some(next) = chars.next() {
                    if next == '\u{7}' {
                        break;
                    }
                    if next == '\u{1b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Validate an OpenCode model reference: `provider/model[#variant]`.
fn is_valid_model_id(id: &str) -> bool {
    if id.is_empty() || id.len() > MAX_MODEL_ID_BYTES || id.starts_with('-') {
        return false;
    }
    if id.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return false;
    }
    let base = match id.split_once('#') {
        Some((base, variant)) => {
            if variant.is_empty() || variant.contains('#') {
                return false;
            }
            base
        }
        None => id,
    };
    let Some((provider, model)) = base.split_once('/') else {
        return false;
    };
    !provider.is_empty() && !model.is_empty()
}

fn validate_model_id(id: &str) -> Result<()> {
    if !is_valid_model_id(id) {
        bail!("invalid OpenCode model id `{id}` (expected provider/model[#variant])");
    }
    Ok(())
}

/// Fail closed before spawning for proposal requests OpenCode cannot safely route.
pub(super) fn validate_proposal(request: &Request) -> Result<()> {
    if !matches!(request.model.source, Source::OpenCode) {
        bail!("The OpenCode proposal path only supports OpenCode models.");
    }
    validate_model_id(&request.model.id)?;
    if request.prompt.trim().is_empty() {
        bail!("Prompt is empty.");
    }
    if request.prompt.contains('\0') {
        bail!("Prompt must not contain NUL characters.");
    }
    Ok(())
}

/// Run a structurally tool-free, context-minimal proposal turn in an isolated
/// OpenCode configuration directory.
pub(super) fn run_proposal(request: &Request, ctx: &RunContext) -> Result<()> {
    run_with_mode(request, ctx, true)
}

/// Run one non-interactive OpenCode turn in the request's workspace.
///
/// Text, tool activity and retry/background statuses are emitted through
/// `ctx.emit`. Fatal failures (including a turn that reports an error event
/// but exits 0) are returned as errors so the parent emits `Event::Error` and
/// `Event::Done` exactly once. Cancellation is left to the parent, which
/// suppresses the error once cancelled.
pub(super) fn run(request: &Request, ctx: &RunContext) -> Result<()> {
    run_with_mode(request, ctx, false)
}

fn validate_run_request(request: &Request, ctx: &RunContext) -> Result<()> {
    if ctx.cancelled() {
        bail!("Cancelled");
    }
    if !matches!(request.model.source, Source::OpenCode) {
        bail!("The OpenCode adapter can only run OpenCode models.");
    }
    if request.prompt.trim().is_empty() {
        bail!("Prompt is empty.");
    }
    if request.prompt.contains('\0') {
        bail!("Prompt must not contain NUL characters.");
    }
    Ok(())
}

fn run_with_mode(request: &Request, ctx: &RunContext, proposal: bool) -> Result<()> {
    validate_run_request(request, ctx)?;
    let program = resolve_opencode_program()?;
    if ctx.cancelled() {
        bail!("Cancelled");
    }
    run_validated_with_program(request, ctx, proposal, &program)
}

#[cfg(test)]
fn run_with_mode_with_program(
    request: &Request,
    ctx: &RunContext,
    proposal: bool,
    program: &Path,
) -> Result<()> {
    validate_run_request(request, ctx)?;
    run_validated_with_program(request, ctx, proposal, program)
}

fn run_validated_with_program(
    request: &Request,
    ctx: &RunContext,
    proposal: bool,
    program: &Path,
) -> Result<()> {
    // Enforce the verified CLI version/contract before any preflight or run
    // command (including tool-free proposal and Build) can launch.
    let version_check =
        verify_supported_cli_version(program, |command, timeout| ctx.capture(command, timeout));
    if ctx.cancelled() {
        bail!("Cancelled");
    }
    version_check?;
    if ctx.cancelled() {
        bail!("Cancelled");
    }

    let prepared = if proposal {
        prepare_proposal_run_with_program(request, program)?
    } else {
        prepare_run_with_program(request, program, ctx)?
    };
    if ctx.cancelled() {
        bail!("Cancelled");
    }

    let PreparedRun {
        command,
        stdin,
        _tempdir,
        _config_dir,
    } = prepared;
    let mut parser = if proposal {
        StreamParser::proposal()
    } else {
        StreamParser::default()
    };
    let stream_result = ctx.stream(command, stdin, |line| {
        if ctx.cancelled() {
            bail!("Cancelled");
        }
        parser.handle_line(line, &mut |event| ctx.emit(event));
        if proposal && parser.proposal_tool_violation().is_some() {
            bail!(
                "{}",
                parser
                    .fatal_error()
                    .unwrap_or("Proposal request is tool-free; tool execution was rejected.")
            );
        }
        Ok(())
    });

    let cancelled = ctx.cancelled();
    let result = finish_run(&parser, stream_result, cancelled);
    if proposal {
        result.map_err(|err| {
            err.context(
                "OpenCode proposal mode runs with an isolated empty configuration directory and project/Claude instructions disabled; providers defined only in global/project OpenCode config are unavailable. Use a provider available through OpenCode authentication/environment.",
            )
        })
    } else {
        result
    }
}

/// Decide the outcome after the CLI process has finished or been stopped.
fn finish_run(parser: &StreamParser, stream_result: Result<()>, cancelled: bool) -> Result<()> {
    if cancelled {
        bail!("Cancelled");
    }
    if let Some(failure) = parser.fatal_error() {
        // A reported error is authoritative even when the CLI exits 0. When
        // the CLI also exited non-zero, keep its stderr/exit diagnostics.
        return match stream_result {
            Ok(()) => Err(anyhow!(failure.to_string())),
            Err(err) => {
                let stream_text = format!("{err:#}");
                if stream_text.contains(failure) {
                    Err(err)
                } else {
                    Err(anyhow!("{failure} ({stream_text})"))
                }
            }
        };
    }
    stream_result
}

struct PreparedRun {
    command: Command,
    stdin: Option<Vec<u8>>,
    /// Keeps the attachment directory alive until the run has finished.
    _tempdir: Option<OwnedTempDir>,
    /// Keeps the isolated proposal configuration directory alive until the run
    /// has finished.
    _config_dir: Option<OwnedTempDir>,
}

fn prepare_run_with_program(
    request: &Request,
    program: &Path,
    ctx: &RunContext,
) -> Result<PreparedRun> {
    validate_model_id(&request.model.id)?;
    let workspace = dunce::canonicalize(&request.workspace).with_context(|| {
        format!(
            "Workspace directory is not accessible: {}",
            request.workspace.display()
        )
    })?;
    if !workspace.is_dir() {
        bail!("Workspace path is not a directory: {}", workspace.display());
    }
    let existing = std::env::var(CONFIG_CONTENT_ENV).ok();
    let ask_user_rules = if matches!(request.access, Access::Ask) {
        // OpenCode v2.5.0 merges external policy arrays ahead of the inline
        // config and matches last-match-wins, so a global, explicit or project
        // `plugin.use ... allow` can override Aero's inline `plugin.use * deny`
        // and execute an untrusted plugin during the probe or the Ask run.
        // Refuse before launching the preflight probe or the run. The isolated
        // version probe already ran and never reads user configuration.
        if ctx.cancelled() {
            bail!("Cancelled");
        }
        ensure_ask_external_plugin_policies_safe(&workspace)?;
        if ctx.cancelled() {
            bail!("Cancelled");
        }
        preflight_ask_user_rules(
            &workspace,
            program,
            existing.as_deref(),
            |command, timeout| ctx.capture(command, timeout),
        )?
    } else {
        Vec::new()
    };
    prepare_run_in_with_program(
        request,
        &workspace,
        program,
        existing.as_deref(),
        &ask_user_rules,
    )
}

fn prepare_proposal_run_with_program(request: &Request, program: &Path) -> Result<PreparedRun> {
    validate_proposal(request)?;
    let workspace = dunce::canonicalize(&request.workspace).with_context(|| {
        format!(
            "Workspace directory is not accessible: {}",
            request.workspace.display()
        )
    })?;
    if !workspace.is_dir() {
        bail!("Workspace path is not a directory: {}", workspace.display());
    }
    let images = prepare_images(&request.images)?;
    let config_dir = private_owned_tempdir("aero-opencode-config-")
        .context("could not create an isolated temporary directory for OpenCode config")?;

    let mut args: Vec<OsString> = vec![
        "run".into(),
        "--standalone".into(),
        "--format".into(),
        "json".into(),
        "--model".into(),
        request.model.id.clone().into(),
        "--agent".into(),
        PROPOSAL_AGENT.into(),
        "--title".into(),
        SESSION_TITLE.into(),
    ];
    // Never pass --auto or --fork/--continue for a proposal run.
    for path in &images.paths {
        args.push("--file".into());
        args.push(path.clone().into_os_string());
    }
    let mut command = host::command_with_args(program, args)?;
    command.current_dir(&workspace);

    // Replace any ambient inline config, ignore an explicit config file, and
    // isolate global config/instructions in an empty private directory. Auth
    // and data storage remain in OpenCode's normal data directory so existing
    // provider sign-ins still work without copying credentials.
    command.env_remove("OPENCODE_CONFIG");
    command.env(CONFIG_DIR_ENV, config_dir.path());
    command.env(CONFIG_CONTENT_ENV, proposal_config_content());
    command.env("OPENCODE_CONFIG_PROJECT_DISABLE", "1");
    command.env("OPENCODE_DISABLE_PROJECT_CONFIG", "1");
    command.env("OPENCODE_DISABLE_CLAUDE_CODE", "1");
    command.env("OPENCODE_DISABLE_CLAUDE_CODE_PROMPT", "1");
    command.env("OPENCODE_DISABLE_CLAUDE_CODE_SKILLS", "1");
    command.env("OPENCODE_DISABLE_MODELS_FETCH", "1");
    command.env("OPENCODE_DISABLE_AUTOUPDATE", "true");

    Ok(PreparedRun {
        command,
        stdin: Some(request.prompt.as_bytes().to_vec()),
        _tempdir: images._dir,
        _config_dir: Some(config_dir),
    })
}

#[cfg(test)]
fn prepare_run_in(
    request: &Request,
    workspace: &Path,
    program: &str,
    existing_config: Option<&str>,
    ask_user_rules: &[Value],
) -> Result<PreparedRun> {
    prepare_run_in_with_program(
        request,
        workspace,
        Path::new(program),
        existing_config,
        ask_user_rules,
    )
}

fn prepare_run_in_with_program(
    request: &Request,
    workspace: &Path,
    program: &Path,
    existing_config: Option<&str>,
    ask_user_rules: &[Value],
) -> Result<PreparedRun> {
    validate_model_id(&request.model.id)?;
    let images = prepare_images(&request.images)?;

    let mut args: Vec<OsString> = vec![
        "run".into(),
        "--standalone".into(),
        "--format".into(),
        "json".into(),
        "--model".into(),
        request.model.id.clone().into(),
        "--agent".into(),
        agent_name(request.access).into(),
        "--title".into(),
        SESSION_TITLE.into(),
    ];
    if matches!(request.access, Access::Build) {
        args.push("--auto".into());
    }
    for path in &images.paths {
        args.push("--file".into());
        args.push(path.clone().into_os_string());
    }
    let mut command = host::command_with_args(program, args)?;
    command.current_dir(workspace);
    command.env(
        CONFIG_CONTENT_ENV,
        config_content(request.access, existing_config, ask_user_rules),
    );

    Ok(PreparedRun {
        command,
        stdin: Some(request.prompt.as_bytes().to_vec()),
        _tempdir: images._dir,
        _config_dir: None,
    })
}

fn agent_name(access: Access) -> &'static str {
    match access {
        Access::Ask => ASK_AGENT,
        Access::Build => BUILD_AGENT,
    }
}

/// A Permission.Rule object (`{ action, resource, effect }`).
fn rule(action: &str, resource: &str, effect: &str) -> Value {
    json!({
        "action": action,
        "resource": resource,
        "effect": effect,
    })
}

/// Ask's own agent rules in effective order.
///
/// `*:* deny` is appended after any top-level user/project/inline rules (which
/// OpenCode orders before a custom agent's own rules), so broad grants cannot
/// re-enable mutating, experimental or custom tools. Only the explicit
/// read-only actions are allowed; `.env.example` is allowed before the
/// replayed merged user denials, so an explicit `.env.example` denial still
/// wins.
fn ask_permissions(ask_user_rules: &[Value]) -> Vec<Value> {
    let mut rules = vec![rule("*", "*", "deny")];
    for action in ASK_READ_ONLY_TOOL_ACTIONS {
        rules.push(rule(action, "*", "allow"));
    }
    rules.push(rule("read", "*.env", "deny"));
    rules.push(rule("read", "*.env.*", "deny"));
    rules.push(rule("read", "*.env.example", "allow"));
    // Replayed merged user/project/inline rules are defence in depth only:
    // never let an allow slip through and fail `ask` closed as `deny`.
    for user_rule in ask_user_rules {
        let action = user_rule.get("action").and_then(Value::as_str);
        let resource = user_rule.get("resource").and_then(Value::as_str);
        let effect = user_rule.get("effect").and_then(Value::as_str);
        if let (Some(action), Some(resource), Some(effect)) = (action, resource, effect)
            && effect != "allow"
        {
            rules.push(rule(action, resource, "deny"));
        }
    }
    rules
}

/// OpenCode v2.5.0's effective custom-agent defaults before top-level
/// user/project/inline rules (verified with `opencode debug agents`).
fn ask_builtin_permission_prefix() -> Vec<Value> {
    vec![
        rule("*", "*", "allow"),
        rule("read", "*.env", "ask"),
        rule("read", "*.env.*", "ask"),
        rule("read", "*.env.example", "allow"),
    ]
}

/// OpenCode v2.5.0's trailing browser/skill denials appended after the custom
/// agent's rules.
fn ask_builtin_permission_suffix() -> Vec<Value> {
    vec![
        rule("browser", "*", "deny"),
        rule("skill", "browser", "deny"),
    ]
}

fn ask_probe_sentinel_rule() -> Value {
    rule(ASK_PROBE_SENTINEL_ACTION, "*", "deny")
}

fn parse_permission_rule(value: &Value) -> Result<Value> {
    let object = value
        .as_object()
        .ok_or_else(|| anyhow!("permission rule is not an object"))?;
    let action = object
        .get("action")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| anyhow!("permission rule has no action"))?;
    let resource = object
        .get("resource")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| anyhow!("permission rule has no resource"))?;
    let effect = object
        .get("effect")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("permission rule has no effect"))?;
    match effect {
        "allow" | "ask" | "deny" => {}
        _ => bail!("permission rule has an unsupported effect"),
    }
    Ok(rule(action, resource, effect))
}

/// Extract merged user/project/inline non-allow rules from the effective
/// `aero-ask` permissions reported by `opencode debug agents --standalone`.
///
/// The expected v2.5.0 shape is `[custom-agent defaults] + [merged user rules]
/// + [browser/skill trailing denials]`. Any other shape fails closed so Ask
/// never runs with an unverified permission model. Allow rules are discarded
/// (Ask already allows only its read-only actions), and `ask` rules become
/// `deny` because non-interactive Ask never prompts.
fn extract_ask_user_rules(output: &str) -> Result<Vec<Value>> {
    let cleaned = strip_ansi(output);
    let parsed: Value = serde_json::from_str(cleaned.trim())
        .context("`opencode debug agents --standalone` did not return valid JSON")?;
    let agents = parsed.as_array().ok_or_else(|| {
        anyhow!("`opencode debug agents --standalone` did not return an agent list")
    })?;
    let mut matches = agents
        .iter()
        .filter(|agent| agent.get("id").and_then(Value::as_str) == Some(ASK_AGENT));
    let agent = matches
        .next()
        .ok_or_else(|| anyhow!("OpenCode did not report the {ASK_AGENT} agent"))?;
    if matches.next().is_some() {
        bail!("OpenCode reported duplicate {ASK_AGENT} agents");
    }
    let permissions = agent
        .get("permissions")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("OpenCode did not report {ASK_AGENT} permissions"))?;
    let mut rules = Vec::with_capacity(permissions.len());
    for permission in permissions {
        rules.push(parse_permission_rule(permission)?);
    }
    let prefix = ask_builtin_permission_prefix();
    let suffix = ask_builtin_permission_suffix();
    if rules.len() < prefix.len() + suffix.len()
        || rules[..prefix.len()] != prefix
        || rules[rules.len() - suffix.len()..] != suffix
    {
        bail!(
            "OpenCode reported an unexpected effective permission shape for {ASK_AGENT}; expected OpenCode v2.5.0 custom-agent defaults and trailing browser/skill denials"
        );
    }
    let middle = &rules[prefix.len()..rules.len() - suffix.len()];
    if middle.last() != Some(&ask_probe_sentinel_rule()) {
        bail!(
            "OpenCode did not order merged user/project/inline permission rules before {ASK_AGENT}'s own rules as expected for v2.5.0"
        );
    }
    let mut user_rules = Vec::new();
    for permission in &middle[..middle.len() - 1] {
        if permission["effect"] == "allow" {
            continue;
        }
        if user_rules.len() >= MAX_ASK_USER_RULES {
            bail!("OpenCode reported too many merged permission rules for {ASK_AGENT}");
        }
        let mut denied = permission.clone();
        denied["effect"] = json!("deny");
        user_rules.push(denied);
    }
    Ok(user_rules)
}

fn existing_root(existing: Option<&str>) -> Map<String, Value> {
    existing
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default()
}

fn ensure_object_entry<'a>(
    object: &'a mut Map<String, Value>,
    key: &str,
) -> &'a mut Map<String, Value> {
    let entry = object
        .entry(key.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    entry
        .as_object_mut()
        .expect("entry was normalized to object")
}

fn existing_agent_permissions(root: &Map<String, Value>, agent: &str) -> Vec<Value> {
    root.get("agents")
        .and_then(Value::as_object)
        .and_then(|agents| agents.get(agent))
        .and_then(Value::as_object)
        .and_then(|agent| agent.get("permissions"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenCodeConfigScope {
    System,
    Global,
    Explicit,
    Project,
}

impl OpenCodeConfigScope {
    fn label(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Global => "global",
            Self::Explicit => "explicit OPENCODE_CONFIG",
            Self::Project => "project/ancestor",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OpenCodeConfigCandidate {
    path: PathBuf,
    scope: OpenCodeConfigScope,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UnsafePluginPolicy {
    action: String,
    resource: String,
    effect: String,
    section: &'static str,
}

fn resolve_opencode_config_path(workspace: &Path, raw: &OsString) -> PathBuf {
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        path
    } else {
        workspace.join(path)
    }
}

fn opencode_system_config_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        Some(PathBuf::from("/Library/Application Support/opencode"))
    }
    #[cfg(windows)]
    {
        std::env::var_os("ProgramData")
            .filter(|value| !value.is_empty())
            .map(|value| PathBuf::from(value).join("opencode"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Some(PathBuf::from("/etc/opencode"))
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

fn opencode_global_config_dir(workspace: &Path) -> Result<PathBuf> {
    if let Some(raw) = std::env::var_os(CONFIG_DIR_ENV).filter(|value| !value.is_empty()) {
        return Ok(resolve_opencode_config_path(workspace, &raw));
    }
    dirs::config_dir()
        .map(|dir| {
            if dir.is_absolute() {
                dir.join("opencode")
            } else {
                workspace.join(dir).join("opencode")
            }
        })
        .ok_or_else(|| {
            anyhow!(
                "OpenCode Ask mode cannot verify external plugin.use policies because the OpenCode global config directory could not be determined (no non-empty OPENCODE_CONFIG_DIR, XDG_CONFIG_HOME or home directory). Ask fails closed before launching its preflight or run."
            )
        })
}

fn push_opencode_config_dir(
    candidates: &mut Vec<OpenCodeConfigCandidate>,
    dir: &Path,
    scope: OpenCodeConfigScope,
) {
    for name in ["opencode.json", "opencode.jsonc"] {
        candidates.push(OpenCodeConfigCandidate {
            path: dir.join(name),
            scope,
        });
    }
}

/// Collect the config files OpenCode v2.5.0 can load before/around Aero's
/// inline config: system dir, global config dir (honoring
/// `OPENCODE_CONFIG_DIR`), explicit `OPENCODE_CONFIG`, and direct/`.opencode`
/// JSON/JSONC documents in the workspace and its ancestors. Only paths are
/// collected here; credential/auth data locations are never opened.
fn opencode_external_config_candidates_with(
    workspace: &Path,
    global: Option<&Path>,
    system: Option<&Path>,
    explicit: Option<&Path>,
) -> Vec<OpenCodeConfigCandidate> {
    let mut candidates = Vec::new();
    if let Some(system) = system {
        push_opencode_config_dir(&mut candidates, system, OpenCodeConfigScope::System);
    }
    if let Some(global) = global {
        push_opencode_config_dir(&mut candidates, global, OpenCodeConfigScope::Global);
    }
    if let Some(explicit) = explicit {
        candidates.push(OpenCodeConfigCandidate {
            path: explicit.to_path_buf(),
            scope: OpenCodeConfigScope::Explicit,
        });
    }
    let mut cursor = Some(workspace);
    while let Some(dir) = cursor {
        push_opencode_config_dir(&mut candidates, dir, OpenCodeConfigScope::Project);
        push_opencode_config_dir(
            &mut candidates,
            &dir.join(".opencode"),
            OpenCodeConfigScope::Project,
        );
        cursor = dir.parent();
    }
    candidates
}

fn opencode_external_config_candidates(workspace: &Path) -> Result<Vec<OpenCodeConfigCandidate>> {
    let global = opencode_global_config_dir(workspace)?;
    let system = opencode_system_config_dir();
    let explicit = std::env::var_os(CONFIG_FILE_ENV)
        .filter(|value| !value.is_empty())
        .map(|raw| resolve_opencode_config_path(workspace, &raw));
    Ok(opencode_external_config_candidates_with(
        workspace,
        Some(&global),
        system.as_deref(),
        explicit.as_deref(),
    ))
}

fn strip_jsonc_comments_and_trailing_commas(input: &str) -> Result<String, String> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut without_comments = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(ch) = chars.next() {
        if in_string {
            without_comments.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
            without_comments.push(ch);
            continue;
        }
        if ch == '/' {
            match chars.peek().copied() {
                Some('/') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if next == '\n' {
                            without_comments.push('\n');
                            break;
                        }
                    }
                    continue;
                }
                Some('*') => {
                    chars.next();
                    let mut previous = '\0';
                    let mut closed = false;
                    for next in chars.by_ref() {
                        if previous == '*' && next == '/' {
                            closed = true;
                            break;
                        }
                        previous = next;
                    }
                    if !closed {
                        return Err("unterminated block comment".to_string());
                    }
                    without_comments.push(' ');
                    continue;
                }
                _ => {}
            }
        }
        without_comments.push(ch);
    }
    if in_string {
        return Err("unterminated string".to_string());
    }

    let mut cleaned = String::with_capacity(without_comments.len());
    let mut chars = without_comments.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(ch) = chars.next() {
        if in_string {
            cleaned.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
            cleaned.push(ch);
            continue;
        }
        if ch == ',' {
            let mut check = chars.clone();
            let mut next_non_ws = None;
            for next in check.by_ref() {
                if !next.is_whitespace() {
                    next_non_ws = Some(next);
                    break;
                }
            }
            match next_non_ws {
                Some('}') | Some(']') => {}
                Some(_) | None => cleaned.push(ch),
            }
            continue;
        }
        cleaned.push(ch);
    }
    Ok(cleaned)
}

fn opencode_config_candidate_unverifiable(
    candidate: &OpenCodeConfigCandidate,
    reason: impl std::fmt::Display,
) -> anyhow::Error {
    anyhow!(
        "OpenCode Ask mode cannot safely verify {} OpenCode configuration at {}: {reason}. Ask fails closed before launching OpenCode's preflight or run because OpenCode v2.5.0 evaluates plugin.use allow policies from system, global, explicit and project/ancestor configuration ahead of Aero's inline plugin.use deny; a plugin could otherwise execute before Ask's read-only checks. Fix or remove that configuration for Ask, or use Build or another model for this workspace.",
        candidate.scope.label(),
        candidate.path.display()
    )
}

fn config_file_metadata_is_safe(metadata: &std::fs::Metadata) -> bool {
    let file_type = metadata.file_type();
    if file_type.is_symlink() || !file_type.is_file() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    true
}

fn read_opencode_config_candidate(candidate: &OpenCodeConfigCandidate) -> Result<Option<Value>> {
    let path = &candidate.path;
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(err) => {
            return Err(opencode_config_candidate_unverifiable(
                candidate,
                format!("could not inspect the path ({err})"),
            ));
        }
    };
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return Err(opencode_config_candidate_unverifiable(
            candidate,
            "it is a symbolic link, and Ask will not follow configuration symlinks or read their targets",
        ));
    }
    if file_type.is_dir() {
        // OpenCode's config loader skips directories where a config document is
        // expected; there is nothing to parse here.
        return Ok(None);
    }
    if !config_file_metadata_is_safe(&metadata) {
        return Err(opencode_config_candidate_unverifiable(
            candidate,
            "it is not a regular file",
        ));
    }
    if metadata.len() > MAX_OPENCODE_CONFIG_BYTES {
        return Err(opencode_config_candidate_unverifiable(
            candidate,
            format!(
                "the file is larger than the {} byte verification limit",
                MAX_OPENCODE_CONFIG_BYTES
            ),
        ));
    }

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const O_NOFOLLOW_FLAG: i32 = 0o400000;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        const O_NOFOLLOW_FLAG: i32 = 0x0100;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const O_NONBLOCK_FLAG: i32 = 0o4000;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        const O_NONBLOCK_FLAG: i32 = 0x0004;
        options.custom_flags(O_NOFOLLOW_FLAG | O_NONBLOCK_FLAG);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path).map_err(|err| {
        opencode_config_candidate_unverifiable(candidate, format!("could not open it ({err})"))
    })?;
    let opened = file.metadata().map_err(|err| {
        opencode_config_candidate_unverifiable(
            candidate,
            format!("could not verify the opened file metadata ({err})"),
        )
    })?;
    if !config_file_metadata_is_safe(&opened) || opened.len() > MAX_OPENCODE_CONFIG_BYTES {
        return Err(opencode_config_candidate_unverifiable(
            candidate,
            "the file changed while it was being checked or is not a safe regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_OPENCODE_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| {
            opencode_config_candidate_unverifiable(candidate, format!("could not read it ({err})"))
        })?;
    if bytes.len() as u64 > MAX_OPENCODE_CONFIG_BYTES {
        return Err(opencode_config_candidate_unverifiable(
            candidate,
            format!(
                "the file is larger than the {} byte verification limit",
                MAX_OPENCODE_CONFIG_BYTES
            ),
        ));
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| opencode_config_candidate_unverifiable(candidate, "it is not valid UTF-8"))?;
    let stripped = strip_jsonc_comments_and_trailing_commas(&text)
        .map_err(|reason| opencode_config_candidate_unverifiable(candidate, reason))?;
    let value: Value = serde_json::from_str(&stripped).map_err(|err| {
        opencode_config_candidate_unverifiable(
            candidate,
            format!("it is not valid JSON or JSONC ({err})"),
        )
    })?;
    Ok(Some(value))
}

fn inspect_policy_section(
    section: &'static str,
    value: &Value,
) -> Result<Option<UnsafePluginPolicy>> {
    let policies = value
        .as_array()
        .ok_or_else(|| anyhow!("`{section}` is not an array"))?;
    for entry in policies {
        let object = entry
            .as_object()
            .ok_or_else(|| anyhow!("`{section}` contains a policy that is not an object"))?;
        let action = object
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("`{section}` contains a policy without a string action"))?;
        let resource = object
            .get("resource")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("`{section}` contains a policy without a string resource"))?;
        let effect = object
            .get("effect")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("`{section}` contains a policy without a string effect"))?;
        if !matches!(effect, "allow" | "deny") {
            bail!("`{section}` contains an unsupported policy effect `{effect}`");
        }
        let normalized = if action == "plugin.use" {
            Some(("plugin.use", resource))
        } else if action == "integration.use" {
            resource
                .strip_prefix("plugin:")
                .map(|target| ("plugin.use", target))
        } else {
            None
        };
        if let Some((normalized_action, normalized_resource)) = normalized
            && effect == "allow"
        {
            return Ok(Some(UnsafePluginPolicy {
                action: normalized_action.to_string(),
                resource: normalized_resource.to_string(),
                effect: effect.to_string(),
                section,
            }));
        }
    }
    Ok(None)
}

fn value_grants_plugin_use(value: &Value) -> Result<Option<UnsafePluginPolicy>> {
    let object = value
        .as_object()
        .ok_or_else(|| anyhow!("the top-level configuration is not a JSON object"))?;
    if let Some(policies) = object.get("policies")
        && let Some(found) = inspect_policy_section("policies", policies)?
    {
        return Ok(Some(found));
    }
    if let Some(experimental) = object.get("experimental") {
        let experimental = experimental
            .as_object()
            .ok_or_else(|| anyhow!("`experimental` is not an object"))?;
        if let Some(policies) = experimental.get("policies")
            && let Some(found) = inspect_policy_section("experimental.policies", policies)?
        {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

fn ensure_ask_plugin_configs_safe(candidates: &[OpenCodeConfigCandidate]) -> Result<()> {
    let mut seen = HashSet::new();
    for candidate in candidates {
        if !seen.insert(candidate.path.clone()) {
            continue;
        }
        let Some(value) = read_opencode_config_candidate(candidate)? else {
            continue;
        };
        let Some(policy) = value_grants_plugin_use(&value).map_err(|reason| {
            opencode_config_candidate_unverifiable(
                candidate,
                format!("it has an unverifiable policy shape ({reason})"),
            )
        })?
        else {
            continue;
        };
        bail!(
            "OpenCode Ask mode refuses to launch because {} configuration at {} grants plugin use ({}: {} resource `{}` -> {}). OpenCode v2.5.0 applies plugin.use allow policies from system, global, explicit and project/ancestor configuration ahead of Aero's inline plugin.use deny, so a plugin could load and execute during the Ask preflight or run before Aero's read-only checks. Remove that plugin.use allow policy (or keep only deny policies) for this workspace, or use Build or another model; Ask fails closed before launching its preflight or run.",
            candidate.scope.label(),
            candidate.path.display(),
            policy.section,
            policy.action,
            clip_chars(&policy.resource, MAX_TOOL_DETAIL_CHARS),
            policy.effect
        );
    }
    Ok(())
}

fn ensure_ask_external_plugin_policies_safe(workspace: &Path) -> Result<()> {
    let candidates = opencode_external_config_candidates(workspace)?;
    ensure_ask_plugin_configs_safe(&candidates)
}

/// Per-run configuration for the Ask policy preflight. It keeps the user's
/// merged configuration (global/project files are loaded normally by the CLI)
/// and existing inline keys, but replaces `aero-ask` permissions with only any
/// existing inline `aero-ask` rules so the CLI reports the effective merged
/// permission list without our policy appended yet.
fn ask_probe_config(existing: Option<&str>) -> Value {
    let mut object = existing_root(existing);
    let mut existing_permissions = existing_agent_permissions(&object, ASK_AGENT);
    existing_permissions.push(ask_probe_sentinel_rule());
    let agents = ensure_object_entry(&mut object, "agents");
    let mut probe = Map::new();
    probe.insert(
        "description".to_string(),
        Value::String("Aero Ask permission preflight".to_string()),
    );
    probe.insert("mode".to_string(), Value::String("primary".to_string()));
    probe.insert("hidden".to_string(), Value::Bool(true));
    probe.insert(
        "permissions".to_string(),
        Value::Array(existing_permissions),
    );
    agents.insert(ASK_AGENT.to_string(), Value::Object(probe));
    // The probe itself runs under the same protective policies as an Ask run,
    // including `plugin.use * deny`. Without this, global or workspace OpenCode
    // plugins could execute during `debug agents` before Ask's safety checks.
    let policies = object
        .entry("policies".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if !policies.is_array() {
        *policies = Value::Array(Vec::new());
    }
    policies
        .as_array_mut()
        .expect("policies is an array")
        .extend(ask_policies());
    Value::Object(object)
}

fn prepare_ask_preflight_command(
    program: &Path,
    workspace: &Path,
    existing: Option<&str>,
) -> Result<Command> {
    let probe = ask_probe_config(existing);
    let content = serde_json::to_string(&probe)
        .context("could not serialize OpenCode Ask permission preflight config")?;
    let mut command = host::command_with_args(program, ["debug", "agents", "--standalone"])?;
    command.current_dir(workspace);
    command.env(CONFIG_CONTENT_ENV, content);
    Ok(command)
}

fn preflight_ask_user_rules(
    workspace: &Path,
    program: &Path,
    existing: Option<&str>,
    run: impl FnOnce(Command, Duration) -> Result<String>,
) -> Result<Vec<Value>> {
    let command = prepare_ask_preflight_command(program, workspace, existing)?;
    let output = run(command, ASK_PREFLIGHT_TIMEOUT).context(
        "OpenCode Ask mode could not verify its read-only permission policy with `opencode debug agents --standalone`; Ask mode fails closed rather than launch with unverified permissions (expected OpenCode v2.5.0)",
    )?;
    extract_ask_user_rules(&output).context(
        "OpenCode Ask mode fails closed because this OpenCode CLI's effective permission policy could not be verified (expected OpenCode v2.5.0 custom-agent permission shape)",
    )
}

/// The full per-run OpenCode configuration for the selected access profile.
fn opencode_agent(access: Access, ask_user_rules: &[Value]) -> Value {
    match access {
        Access::Ask => json!({
            "description": "Aero Ask mode: read-only exploration of the workspace. Do not edit files, run commands, or change state.",
            "mode": "primary",
            "hidden": true,
            "permissions": ask_permissions(ask_user_rules),
        }),
        Access::Build => json!({
            "description": "Aero Build mode: edits files and uses tools inside the trusted workspace.",
            "mode": "primary",
            "hidden": true,
            // No `*:* allow` here: this custom agent already inherits
            // OpenCode's built-in Build defaults, and a trailing wildcard
            // allow would override explicit user/project deny rules that the
            // CLI orders before this agent's rules. Append only restrictions.
            "permissions": [
                // Non-interactive runs fail on unanswered question forms.
                rule("question", "*", "deny"),
                // Direct read/edit/write tools stay inside the workspace.
                rule("external_directory", "*", "deny"),
            ],
        }),
    }
}

/// Ordered policies applied only in Ask mode. They disable MCP servers,
/// skills, external plugins and web search providers for this run, forbid
/// saving new permission rules, and deny all tool use by default except the
/// read-only tools. This is defence in depth before execution even if a
/// permission layer unexpectedly advertises an unexpected tool.
fn ask_policies() -> Vec<Value> {
    let mut policies = vec![
        rule("mcp.use", "*", "deny"),
        rule("skill.use", "*", "deny"),
        rule("plugin.use", "*", "deny"),
        rule("websearch.use", "*", "deny"),
        rule("experimental.permission.save", "*", "deny"),
        rule("tool.use", "*", "deny"),
    ];
    for action in ASK_READ_ONLY_TOOL_ACTIONS {
        policies.push(rule("tool.use", &format!("{action}:*"), "allow"));
    }
    policies
}

/// Build the JSON value for `OPENCODE_CONFIG_CONTENT`.
///
/// If the user's environment already carries a JSON object in
/// `OPENCODE_CONFIG_CONTENT`, it is preserved and our agent/policies are merged
/// on top; non-JSON/JSONC or non-object values are replaced for this child run
/// only. Global and project config files are never modified. For Ask,
/// `ask_user_rules` are the merged user/project/inline non-allow rules captured
/// by the preflight and replayed after Ask's read-only allows.
fn build_run_config(access: Access, existing: Option<&str>, ask_user_rules: &[Value]) -> Value {
    let mut object = existing_root(existing);
    {
        let agents = ensure_object_entry(&mut object, "agents");
        agents.insert(
            agent_name(access).to_string(),
            opencode_agent(access, ask_user_rules),
        );
    }
    if matches!(access, Access::Ask) {
        let policies = object
            .entry("policies".to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        if !policies.is_array() {
            *policies = Value::Array(Vec::new());
        }
        policies
            .as_array_mut()
            .expect("policies is an array")
            .extend(ask_policies());
    }
    Value::Object(object)
}

fn config_content(access: Access, existing: Option<&str>, ask_user_rules: &[Value]) -> String {
    serde_json::to_string(&build_run_config(access, existing, ask_user_rules))
        .unwrap_or_else(|_| "{}".to_string())
}

/// The dedicated, structurally tool-free proposal agent. It is independent of
/// Ask/Build: permissions deny every action and the system prompt is replaced
/// by a fixed minimal instruction.
fn opencode_proposal_agent() -> Value {
    json!({
        "description": "Aero proposal mode: tool-free text transformation with no workspace context.",
        "mode": "primary",
        "hidden": true,
        "system": PROPOSAL_SYSTEM_PROMPT,
        "permissions": [
            rule("*", "*", "deny"),
        ],
    })
}

fn proposal_policies() -> Vec<Value> {
    let mut policies = vec![
        rule("tool.use", "*", "deny"),
        rule("mcp.use", "*", "deny"),
        rule("skill.use", "*", "deny"),
        rule("plugin.use", "*", "deny"),
        rule("websearch.use", "*", "deny"),
        rule("experimental.permission.save", "*", "deny"),
    ];
    for tool in MUTATING_TOOL_ACTIONS {
        policies.push(rule("tool.use", &format!("{tool}:*"), "deny"));
    }
    policies
}

/// Isolated OpenCode configuration for a proposal run. Existing global,
/// project, and inline configuration is deliberately not merged.
fn build_proposal_config() -> Value {
    let mut agents = Map::new();
    agents.insert(PROPOSAL_AGENT.to_string(), opencode_proposal_agent());
    let mut root = Map::new();
    root.insert("agents".to_string(), Value::Object(agents));
    root.insert("policies".to_string(), Value::Array(proposal_policies()));
    root.insert("instructions".to_string(), Value::Array(Vec::new()));
    root.insert("share".to_string(), Value::String("disabled".to_string()));
    Value::Object(root)
}

fn proposal_config_content() -> String {
    serde_json::to_string(&build_proposal_config()).unwrap_or_else(|_| "{}".to_string())
}

struct PreparedImages {
    _dir: Option<OwnedTempDir>,
    paths: Vec<PathBuf>,
}

/// Write each image into its own private subdirectory of a fresh temporary
/// directory, using a sanitized version of the supplied name and an extension
/// that matches the image bytes (or, failing that, the declared MIME type).
fn prepare_images(attachments: &[Attachment]) -> Result<PreparedImages> {
    if attachments.is_empty() {
        return Ok(PreparedImages {
            _dir: None,
            paths: Vec::new(),
        });
    }

    // Validate and plan everything before touching the filesystem.
    struct Planned<'a> {
        file_name: String,
        bytes: &'a [u8],
        display_name: String,
    }
    let mut planned = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        let display_name = if attachment.name.trim().is_empty() {
            "image".to_string()
        } else {
            attachment.name.trim().to_string()
        };
        if attachment.bytes.is_empty() {
            bail!("image `{display_name}` is empty");
        }
        if attachment.bytes.len() > MAX_ATTACHMENT_BYTES {
            bail!(
                "image `{display_name}` exceeds OpenCode's {} MiB attachment limit",
                MAX_ATTACHMENT_BYTES / (1024 * 1024)
            );
        }
        let extension = image_extension(attachment)?;
        let stem = sanitize_attachment_stem(&display_name);
        planned.push(Planned {
            file_name: format!("{stem}.{extension}"),
            bytes: attachment.bytes.as_slice(),
            display_name,
        });
    }

    let dir = private_owned_tempdir("aero-opencode-")
        .context("could not create a secure temporary directory for images")?;
    let mut paths = Vec::with_capacity(planned.len());

    for (index, item) in planned.iter().enumerate() {
        // One 0700 subdirectory per image keeps duplicate basenames from
        // colliding while preserving the original-looking filename.
        let subdir = dir.path().join(format!("image-{index}"));
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder.create(&subdir).with_context(|| {
            format!(
                "could not create a temporary folder for `{}`",
                item.display_name
            )
        })?;

        let path = subdir.join(&item.file_name);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&path).with_context(|| {
            format!(
                "could not create a temporary file for `{}`",
                item.display_name
            )
        })?;
        file.write_all(item.bytes).with_context(|| {
            format!(
                "could not write image `{}` to a temporary file",
                item.display_name
            )
        })?;
        file.flush()
            .with_context(|| format!("could not flush image `{}` to disk", item.display_name))?;
        paths.push(path);
    }

    Ok(PreparedImages {
        _dir: Some(dir),
        paths,
    })
}

fn image_extension(attachment: &Attachment) -> Result<&'static str> {
    if let Some(extension) = extension_from_magic(&attachment.bytes) {
        return Ok(extension);
    }
    let mime = attachment
        .mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if let Some(extension) = extension_from_mime(&mime) {
        return Ok(extension);
    }
    bail!(
        "image `{}` has unsupported type `{}` (OpenCode accepts PNG, JPEG or WebP)",
        attachment.name,
        attachment.mime
    );
}

fn extension_from_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else if bytes.starts_with(b"BM") {
        Some("bmp")
    } else if bytes.starts_with(&[b'I', b'I', 0x2A, 0x00])
        || bytes.starts_with(&[b'M', b'M', 0x00, 0x2A])
    {
        Some("tiff")
    } else {
        None
    }
}

fn extension_from_mime(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("png"),
        "image/jpeg" | "image/jpg" | "image/pjpeg" => Some("jpg"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        "image/bmp" | "image/x-ms-bmp" => Some("bmp"),
        "image/tiff" | "image/tif" => Some("tiff"),
        "image/avif" => Some("avif"),
        "image/svg+xml" => Some("svg"),
        "image/x-icon" | "image/vnd.microsoft.icon" => Some("ico"),
        "image/heic" => Some("heic"),
        "image/heif" => Some("heif"),
        _ => None,
    }
}

/// Turn an untrusted attachment name into a safe single filename stem. Path
/// separators, control characters and shell-significant characters are never
/// preserved; the extension is chosen separately from bytes/MIME.
fn sanitize_attachment_stem(name: &str) -> String {
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(name)
        .trim()
        .trim_matches('.');
    let stem = match base.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => stem,
        _ => base,
    };
    let mut cleaned = String::new();
    for ch in stem.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            cleaned.push(ch);
        } else {
            cleaned.push('_');
        }
    }
    let cleaned = cleaned
        .trim_matches(|ch: char| matches!(ch, '.' | '_' | '-'))
        .to_string();
    let clipped: String = cleaned.chars().take(80).collect();
    let clipped = clipped
        .trim_matches(|ch: char| matches!(ch, '.' | '_' | '-'))
        .to_string();
    if clipped.is_empty() {
        "image".to_string()
    } else if is_reserved_windows_device_name(&clipped) {
        format!("image_{clipped}")
    } else {
        clipped
    }
}

/// Windows reserves device names even when followed by one or more extensions
/// (`CON`, `CON.png`, `NUL.tar.gz`). Prefix them so a staged attachment name can
/// never alias a device on Windows.
fn is_reserved_windows_device_name(stem: &str) -> bool {
    let first = stem.split('.').next().unwrap_or(stem).trim();
    let upper = first.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let bytes = upper.as_bytes();
    bytes.len() == 4 && matches!(&upper[..3], "COM" | "LPT") && matches!(bytes[3], b'1'..=b'9')
}

/// Whether a text event carries an incremental chunk or a full snapshot.
///
/// OpenCode v2.5 streaming text parts carry `time.start` without `time.end`
/// until the part is finalized; legacy and finalized snapshots include
/// `time.end` (or are bare `{"type":"text","text":...}` events). Explicit
/// delta/mode metadata, when present, takes precedence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextEventMode {
    Delta,
    Snapshot,
}

/// Bounded parser text history keyed by part id.
#[derive(Default)]
struct TextParts {
    entries: HashMap<String, String>,
    order: VecDeque<String>,
    bytes: usize,
}

impl TextParts {
    /// Key bytes are retained twice (map key + FIFO order entry), so charge
    /// both copies against the history budget.
    fn key_cost(key: &str) -> usize {
        key.len().saturating_mul(2)
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.entries.get(key).map(String::as_str)
    }

    fn remove(&mut self, key: &str) {
        if let Some(value) = self.entries.remove(key) {
            self.bytes = self
                .bytes
                .saturating_sub(Self::key_cost(key).saturating_add(value.len()));
            self.order.retain(|existing| existing != key);
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.bytes = 0;
    }

    fn evict_oldest(&mut self) -> bool {
        let Some(oldest) = self.order.pop_front() else {
            return false;
        };
        if let Some(value) = self.entries.remove(&oldest) {
            self.bytes = self
                .bytes
                .saturating_sub(Self::key_cost(&oldest).saturating_add(value.len()));
        }
        true
    }

    /// Append `chunk` to `key` in place, keeping both the key count and total
    /// retained text plus exact key bytes bounded. A key too large to retain
    /// is simply not remembered for snapshot comparison, never aliased to a
    /// different id. The caller always emits `chunk`; history only decides
    /// snapshot de-duplication.
    fn append(&mut self, key: &str, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        let key_cost = Self::key_cost(key);
        let Some(new_entry_cost) = key_cost.checked_add(chunk.len()) else {
            self.remove(key);
            return;
        };
        if new_entry_cost > MAX_TEXT_HISTORY_BYTES {
            // A single oversized part or key cannot be retained for snapshot
            // comparison; drop only its history.
            self.remove(key);
            return;
        }

        if self.entries.contains_key(key) {
            let fits = self
                .entries
                .get(key)
                .and_then(|value| value.len().checked_add(chunk.len()))
                .and_then(|value_len| key_cost.checked_add(value_len))
                .is_some_and(|cost| cost <= MAX_TEXT_HISTORY_BYTES);
            if !fits {
                self.remove(key);
                return;
            }
            if let Some(value) = self.entries.get_mut(key) {
                value.push_str(chunk);
                self.bytes = self.bytes.saturating_add(chunk.len());
            }
            while self.bytes > MAX_TEXT_HISTORY_BYTES {
                if !self.evict_oldest() {
                    break;
                }
            }
            return;
        }

        while self.entries.len() >= MAX_TEXT_PART_IDS {
            if !self.evict_oldest() {
                break;
            }
        }
        while self.bytes.saturating_add(new_entry_cost) > MAX_TEXT_HISTORY_BYTES {
            if !self.evict_oldest() {
                break;
            }
        }
        if self.bytes.saturating_add(new_entry_cost) <= MAX_TEXT_HISTORY_BYTES {
            self.bytes += new_entry_cost;
            self.order.push_back(key.to_string());
            self.entries.insert(key.to_string(), chunk.to_string());
        }
    }
}

/// Bounded exact-key set with FIFO eviction for replay/duplicate suppression.
/// Keys are retained verbatim (never collapsed to a hash/prefix that could
/// alias two distinct ids); the byte budget includes both stored copies.
struct BoundedKeys {
    seen: HashSet<String>,
    order: VecDeque<String>,
    bytes: usize,
    capacity: usize,
}

impl BoundedKeys {
    fn new(capacity: usize) -> Self {
        Self {
            seen: HashSet::new(),
            order: VecDeque::new(),
            bytes: 0,
            capacity,
        }
    }

    fn insert(&mut self, value: impl AsRef<str>) -> bool {
        let value = value.as_ref();
        if self.seen.contains(value) {
            return false;
        }
        let cost = value.len().saturating_mul(2);
        if self.capacity == 0 || cost > MAX_DEDUP_KEY_BYTES {
            // Not retained, but still a newly seen value rather than a
            // duplicate of some other overly long key.
            return true;
        }
        while self.seen.len() >= self.capacity
            || self.bytes.saturating_add(cost) > MAX_DEDUP_KEY_BYTES
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if self.seen.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(oldest.len().saturating_mul(2));
            }
        }
        if self.bytes.saturating_add(cost) <= MAX_DEDUP_KEY_BYTES {
            self.bytes += cost;
            self.seen.insert(value.to_string());
            self.order.push_back(value.to_string());
        }
        true
    }
}

/// Incremental parser for `opencode run --format json` NDJSON events.
struct StreamParser {
    forbid_tools: bool,
    proposal_tool_violation: Option<String>,
    fatal_error: Option<String>,
    /// Accumulated text per text part, used to accept both incremental deltas
    /// and full-snapshot updates without duplicating text.
    text_parts: TextParts,
    /// `call_id:status` pairs already surfaced as tool activity.
    emitted_tools: BoundedKeys,
}

impl Default for StreamParser {
    fn default() -> Self {
        Self {
            forbid_tools: false,
            proposal_tool_violation: None,
            fatal_error: None,
            text_parts: TextParts::default(),
            emitted_tools: BoundedKeys::new(MAX_EMITTED_TOOL_KEYS),
        }
    }
}

impl StreamParser {
    fn proposal() -> Self {
        Self {
            forbid_tools: true,
            ..Self::default()
        }
    }

    fn proposal_tool_violation(&self) -> Option<&str> {
        self.proposal_tool_violation.as_deref()
    }

    fn fatal_error(&self) -> Option<&str> {
        self.fatal_error.as_deref()
    }

    fn set_fatal(&mut self, message: &str) {
        if self.fatal_error.is_some() {
            return;
        }
        let trimmed = message.trim();
        let clipped = clip_chars(trimmed, MAX_FATAL_ERROR_CHARS);
        self.fatal_error = Some(if clipped.is_empty() {
            "OpenCode reported an error.".to_string()
        } else {
            clipped
        });
    }

    fn handle_line(&mut self, line: &str, emit: &mut impl FnMut(Event)) {
        if self.fatal_error.is_some() {
            return;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        // stdout is JSONL in --format json, but ignore stray non-JSON lines.
        let Ok(event) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        if !event.is_object() {
            return;
        }
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        if self.forbid_tools {
            let part = event.get("part").and_then(Value::as_object);
            let part_type = part
                .and_then(|part| part.get("type"))
                .and_then(Value::as_str);
            if matches!(kind, "tool_use" | "tool") || part_type == Some("tool") {
                let name = part
                    .and_then(|part| part.get("tool").or_else(|| part.get("name")))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .unwrap_or("tool")
                    .to_string();
                self.proposal_tool_violation = Some(name.clone());
                self.set_fatal(&format!(
                    "Proposal request was stopped because OpenCode reported an attempted tool execution ({name}); proposal requests are structurally tool-free and the attempted tool was rejected."
                ));
                return;
            }
        }
        match kind {
            "text" => self.handle_text(&event, emit),
            "tool_use" | "tool" => self.handle_tool(&event, emit),
            "retry" => {
                let attempt = event.get("attempt").and_then(Value::as_u64);
                let detail = event
                    .get("error")
                    .and_then(error_text)
                    .map(|message| clip_chars(&flatten_whitespace(&message), 200))
                    .filter(|message| !message.is_empty());
                let status = match (attempt, detail) {
                    (Some(attempt), Some(detail)) => {
                        format!("Retrying (attempt {attempt}): {detail}")
                    }
                    (Some(attempt), None) => format!("Retrying (attempt {attempt})"),
                    (None, Some(detail)) => format!("Retrying: {detail}"),
                    (None, None) => "Retrying request".to_string(),
                };
                emit(Event::Status(status));
            }
            "background_wait" => {
                let jobs = event.get("jobs").and_then(Value::as_array);
                let count = jobs.map(Vec::len).unwrap_or(0);
                if count == 0 {
                    return;
                }
                let titles: Vec<String> = jobs
                    .into_iter()
                    .flatten()
                    .filter_map(|job| {
                        job.get("title")
                            .or_else(|| job.get("kind"))
                            .and_then(Value::as_str)
                            .map(flatten_whitespace)
                            .filter(|title| !title.is_empty())
                    })
                    .take(3)
                    .collect();
                let mut message = format!(
                    "Waiting for {count} background job{}",
                    if count == 1 { "" } else { "s" }
                );
                if !titles.is_empty() {
                    message.push_str(": ");
                    message.push_str(&titles.join(", "));
                }
                emit(Event::Status(clip_chars(&message, 240)));
            }
            "error" => {
                let message = error_text(event.get("error").unwrap_or(&Value::Null))
                    .or_else(|| error_text(event.get("message").unwrap_or(&Value::Null)))
                    .unwrap_or_else(|| "OpenCode reported an error.".to_string());
                self.set_fatal(&message);
            }
            "session.step.failed" | "session.execution.failed" => {
                let data = event.get("data").unwrap_or(&Value::Null);
                let message = error_text(data.get("error").unwrap_or(&Value::Null))
                    .or_else(|| error_text(event.get("error").unwrap_or(&Value::Null)))
                    .unwrap_or_else(|| {
                        if kind == "session.step.failed" {
                            "OpenCode step failed.".to_string()
                        } else {
                            "OpenCode session failed.".to_string()
                        }
                    });
                self.set_fatal(&message);
            }
            "session.execution.interrupted" => {
                let reason = event
                    .get("data")
                    .and_then(|data| data.get("reason"))
                    .and_then(Value::as_str)
                    .map(flatten_whitespace)
                    .filter(|reason| !reason.is_empty());
                let message = match reason {
                    Some(reason) => format!("OpenCode session interrupted: {reason}"),
                    None => "OpenCode session interrupted.".to_string(),
                };
                self.set_fatal(&message);
            }
            "step_finish" => {
                // Text parts from a finished step are complete; release their
                // accumulated history so long multi-step runs stay bounded.
                self.text_parts.clear();
            }
            // step_start, session.* and unknown future events are intentionally
            // silent; final text arrives through `text` parts.
            _ => {}
        }
    }

    fn handle_text(&mut self, event: &Value, emit: &mut impl FnMut(Event)) {
        let part = event.get("part").and_then(Value::as_object);
        if let Some(part) = part
            && let Some(part_type) = part.get("type").and_then(Value::as_str)
            && part_type != "text"
        {
            return;
        }
        let text = part
            .and_then(|part| part.get("text").or_else(|| part.get("delta")))
            .or_else(|| event.get("text"))
            .or_else(|| event.get("delta"))
            .and_then(Value::as_str);
        let Some(text) = text else {
            return;
        };
        if text.is_empty() {
            return;
        }
        let key = part
            .map(|part| {
                if let Some(id) = part
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                {
                    id.to_string()
                } else {
                    let message_id = part.get("messageID").and_then(Value::as_str).unwrap_or("");
                    let ordinal = part
                        .get("ordinal")
                        .and_then(Value::as_u64)
                        .map(|value| value.to_string())
                        .unwrap_or_default();
                    format!("{message_id}:{ordinal}")
                }
            })
            .unwrap_or_else(|| "text".to_string());

        let chunk = match text_event_mode(event, part) {
            TextEventMode::Delta => Some(text.to_string()),
            TextEventMode::Snapshot => match self.text_parts.get(&key) {
                None => Some(text.to_string()),
                Some(previous) if text == previous || previous.starts_with(text) => {
                    // Duplicate or shorter full snapshot: nothing new to show.
                    None
                }
                Some(previous) => text
                    .strip_prefix(previous)
                    .map(str::to_string)
                    .or_else(|| Some(text.to_string())),
            },
        };
        if let Some(chunk) = chunk
            && !chunk.is_empty()
        {
            self.text_parts.append(&key, &chunk);
            emit(Event::Text(chunk));
        }
    }

    fn handle_tool(&mut self, event: &Value, emit: &mut impl FnMut(Event)) {
        let Some(part) = event.get("part").and_then(Value::as_object) else {
            return;
        };
        if let Some(part_type) = part.get("type").and_then(Value::as_str)
            && part_type != "tool"
        {
            return;
        }
        let tool = part
            .get("tool")
            .or_else(|| part.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|tool| !tool.is_empty())
            .unwrap_or("tool");
        let Some(state) = part.get("state").and_then(Value::as_object) else {
            return;
        };
        let status = state.get("status").and_then(Value::as_str).unwrap_or("");
        if !matches!(status, "completed" | "error") {
            return;
        }
        let call_id = part
            .get("id")
            .or_else(|| part.get("callID"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !call_id.is_empty() && !self.emitted_tools.insert(format!("{call_id}:{status}")) {
            return;
        }

        let input = state.get("input").unwrap_or(&Value::Null);
        let detail = tool_detail(tool, input);
        let label = if status == "error" {
            let message = state
                .get("error")
                .and_then(error_text)
                .map(|message| clip_chars(&flatten_whitespace(&message), MAX_TOOL_ERROR_CHARS))
                .filter(|message| !message.is_empty())
                .unwrap_or_else(|| "tool failed".to_string());
            match detail {
                Some(detail) => format!("{tool} failed ({detail}): {message}"),
                None => format!("{tool} failed: {message}"),
            }
        } else {
            match detail {
                Some(detail) => format!("{tool}: {detail}"),
                None => tool.to_string(),
            }
        };
        emit(Event::Tool(label));
    }
}

fn explicit_text_event_mode(object: &Map<String, Value>) -> Option<TextEventMode> {
    if let Some(delta) = object.get("delta") {
        match delta {
            Value::Bool(true) => return Some(TextEventMode::Delta),
            Value::Bool(false) => return Some(TextEventMode::Snapshot),
            Value::String(text) if !text.is_empty() => return Some(TextEventMode::Delta),
            _ => {}
        }
    }
    for key in ["is_delta", "isDelta", "partial", "streaming", "incremental"] {
        if let Some(is_delta) = object.get(key).and_then(Value::as_bool) {
            return Some(if is_delta {
                TextEventMode::Delta
            } else {
                TextEventMode::Snapshot
            });
        }
    }
    if let Some(is_snapshot) = object.get("snapshot").and_then(Value::as_bool) {
        return Some(if is_snapshot {
            TextEventMode::Snapshot
        } else {
            TextEventMode::Delta
        });
    }
    if let Some(mode) = object.get("mode").and_then(Value::as_str) {
        match mode.trim().to_ascii_lowercase().as_str() {
            "delta" | "incremental" | "stream" | "streaming" => {
                return Some(TextEventMode::Delta);
            }
            "snapshot" | "full" | "complete" | "completed" => {
                return Some(TextEventMode::Snapshot);
            }
            _ => {}
        }
    }
    if let Some(kind) = object.get("type").and_then(Value::as_str)
        && matches!(kind, "text_delta" | "text-delta" | "text.delta")
    {
        return Some(TextEventMode::Delta);
    }
    None
}

fn text_event_mode(event: &Value, part: Option<&Map<String, Value>>) -> TextEventMode {
    if let Some(mode) = event.as_object().and_then(explicit_text_event_mode) {
        return mode;
    }
    if let Some(part) = part {
        if let Some(mode) = explicit_text_event_mode(part) {
            return mode;
        }
        if let Some(time) = part.get("time").and_then(Value::as_object) {
            return match time.get("end") {
                Some(end) if !end.is_null() => TextEventMode::Snapshot,
                _ => TextEventMode::Delta,
            };
        }
        // v2.5 streaming text part events are incremental chunks; bare
        // top-level `{"type":"text","text":...}` events are legacy snapshots.
        return TextEventMode::Delta;
    }
    TextEventMode::Snapshot
}

fn tool_detail(tool: &str, input: &Value) -> Option<String> {
    let object = input.as_object()?;
    let keys: &[&str] = match tool {
        "shell" | "bash" => &["command", "description"],
        "edit" | "write" | "read" | "patch" | "multiedit" | "apply_patch" => {
            &["path", "filePath", "file"]
        }
        "glob" | "grep" => &["pattern", "path"],
        "subagent" | "task" => &["description", "agent", "prompt"],
        "webfetch" => &["url"],
        "websearch" => &["query"],
        "skill" => &["name", "id"],
        "question" => &["question", "title"],
        "execute" => &["code"],
        _ => &[
            "description",
            "command",
            "path",
            "filePath",
            "file",
            "pattern",
            "query",
            "url",
            "name",
            "title",
            "prompt",
        ],
    };
    for key in keys {
        let Some(value) = object.get(*key) else {
            continue;
        };
        let text = match value {
            Value::String(text) => text.clone(),
            Value::Number(number) => number.to_string(),
            Value::Bool(flag) => flag.to_string(),
            _ => continue,
        };
        let flat = flatten_whitespace(&text);
        if !flat.is_empty() {
            return Some(clip_chars(&flat, MAX_TOOL_DETAIL_CHARS));
        }
    }
    None
}

/// Extract a human-readable message from the error shapes OpenCode emits
/// (plain strings or `{ type, message, ... }` objects).
fn error_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Value::Object(object) => {
            if let Some(message) = object
                .get("message")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|message| !message.is_empty())
            {
                return Some(message.to_string());
            }
            if let Some(inner) = object.get("error").and_then(error_text) {
                return Some(inner);
            }
            object
                .get("type")
                .or_else(|| object.get("_tag"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|kind| !kind.is_empty())
                .map(str::to_string)
        }
        _ => None,
    }
}

fn flatten_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut clipped: String = text.chars().take(max_chars).collect();
        clipped.push_str("...");
        clipped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    fn workspace() -> TempDir {
        TempBuilder::new()
            .prefix("aero-oc-test-")
            .tempdir()
            .expect("temp workspace")
    }

    #[cfg(unix)]
    fn write_executable(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn test_run_context() -> (RunContext, std::sync::mpsc::Receiver<Event>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let shared = std::sync::Arc::new(Shared::new(tx, Vec::new()));
        (
            RunContext {
                shared: std::sync::Arc::clone(&shared),
            },
            rx,
        )
    }

    fn test_request(access: Access, dir: &TempDir) -> Request {
        Request {
            model: Model {
                source: Source::OpenCode,
                id: "fake/fake-1".to_string(),
                label: "fake/fake-1".to_string(),
            },
            workspace: dir.path().to_path_buf(),
            prompt: "Say hello".to_string(),
            images: Vec::new(),
            access,
            local: LocalConfig {
                base_url: String::new(),
                key_env: String::new(),
            },
        }
    }

    fn args_of(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    fn arg_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.windows(2)
            .find(|pair| pair[0] == flag)
            .map(|pair| pair[1].as_str())
    }

    fn env_of(command: &Command, name: &str) -> Option<String> {
        command.get_envs().find_map(|(key, value)| {
            if key == name {
                value.map(|value| value.to_string_lossy().into_owned())
            } else {
                None
            }
        })
    }

    fn collected_config(command: &Command) -> Value {
        let raw = env_of(command, CONFIG_CONTENT_ENV).expect("config content env");
        serde_json::from_str(&raw).expect("config content is JSON")
    }

    fn capture_events(lines: &[&str]) -> (StreamParser, Vec<Event>) {
        let mut parser = StreamParser::default();
        let mut events = Vec::new();
        for line in lines {
            parser.handle_line(line, &mut |event| events.push(event));
        }
        (parser, events)
    }

    fn text_event(id: &str, text: &str) -> String {
        json!({
            "type": "text",
            "timestamp": 1797393334500u64,
            "sessionID": "ses_test",
            "part": {
                "id": id,
                "sessionID": "ses_test",
                "messageID": "msg_test",
                "type": "text",
                "text": text,
                "time": {"start": 1797393334500u64, "end": 1797393334501u64}
            }
        })
        .to_string()
    }

    fn tool_event(
        call_id: &str,
        tool: &str,
        status: &str,
        input: Value,
        output: Option<&str>,
        error: Option<Value>,
    ) -> String {
        let mut state = json!({
            "status": status,
            "input": input,
            "metadata": {},
            "title": tool,
            "time": {"start": 1797393334500u64, "end": 1797393334510u64}
        });
        if let Some(output) = output {
            state["output"] = Value::String(output.to_string());
        }
        if let Some(error) = error {
            state["error"] = error;
        }
        json!({
            "type": "tool_use",
            "timestamp": 1797393334510u64,
            "sessionID": "ses_test",
            "part": {
                "partID": "prt_tool",
                "sessionID": "ses_test",
                "messageID": "msg_test",
                "type": "tool",
                "id": call_id,
                "tool": tool,
                "state": state
            }
        })
        .to_string()
    }

    // Minimal model of OpenCode v2.5.0 rule evaluation: patterns are anchored
    // globs where `*` matches any sequence (including `/`) and `?` matches one
    // character, and the last matching rule wins. No match -> ask.
    fn glob_matches(pattern: &str, text: &str) -> bool {
        fn go(
            pattern: &[char],
            text: &[char],
            pi: usize,
            ti: usize,
            memo: &mut HashMap<(usize, usize), bool>,
        ) -> bool {
            if let Some(&cached) = memo.get(&(pi, ti)) {
                return cached;
            }
            let result = if pi == pattern.len() {
                ti == text.len()
            } else {
                match pattern[pi] {
                    '*' => {
                        go(pattern, text, pi + 1, ti, memo)
                            || (ti < text.len() && go(pattern, text, pi, ti + 1, memo))
                    }
                    '?' => ti < text.len() && go(pattern, text, pi + 1, ti + 1, memo),
                    literal => {
                        ti < text.len()
                            && text[ti] == literal
                            && go(pattern, text, pi + 1, ti + 1, memo)
                    }
                }
            };
            memo.insert((pi, ti), result);
            result
        }
        let pattern: Vec<char> = pattern.chars().collect();
        let text: Vec<char> = text.chars().collect();
        go(&pattern, &text, 0, 0, &mut HashMap::new())
    }

    fn evaluate(permissions: &Value, action: &str, resource: &str) -> String {
        let rules = permissions.as_array().expect("permission rules array");
        let mut effect = "ask";
        for candidate in rules {
            let rule_action = candidate["action"].as_str().unwrap_or("");
            let rule_resource = candidate["resource"].as_str().unwrap_or("");
            let rule_effect = candidate["effect"].as_str().unwrap_or("ask");
            if glob_matches(rule_action, action) && glob_matches(rule_resource, resource) {
                effect = rule_effect;
            }
        }
        effect.to_string()
    }

    // OpenCode v2.5.0 `PermissionPolicy.reachableEffects`: an action is hidden
    // from the advertised tool set only when its reachable effects collapse to
    // deny alone. Universal resource rules reset prior effects; narrower rules
    // add to the set.
    fn universal_resource(pattern: &str) -> bool {
        let without_space_star = pattern.strip_suffix(" *").unwrap_or(pattern);
        !without_space_star.is_empty() && without_space_star.chars().all(|ch| ch == '*')
    }

    fn is_action_denied(permissions: &Value, action: &str) -> bool {
        let rules = permissions.as_array().expect("permission rules array");
        let mut effects = std::collections::HashSet::from(["ask".to_string()]);
        for candidate in rules {
            let rule_action = candidate["action"].as_str().unwrap_or("");
            let rule_resource = candidate["resource"].as_str().unwrap_or("");
            let rule_effect = candidate["effect"].as_str().unwrap_or("ask");
            if !glob_matches(rule_action, action) {
                continue;
            }
            if universal_resource(rule_resource) {
                effects.clear();
                effects.insert(rule_effect.to_string());
            } else {
                effects.insert(rule_effect.to_string());
            }
        }
        effects.len() == 1 && effects.contains("deny")
    }

    #[test]
    fn glob_rule_model_matches_opencode_semantics() {
        assert!(glob_matches("*", "shell"));
        assert!(glob_matches("*.env", "/tmp/ws/.env"));
        assert!(glob_matches("*.env.*", ".env.local"));
        assert!(!glob_matches("*.env", ".env.example"));
        assert!(glob_matches("*", ".env.example"));
        assert!(glob_matches("read", "read"));
        assert!(!glob_matches("read", "write"));
    }

    #[test]
    fn discover_parses_realistic_models_output() {
        let output = "\x1b[1mopencode-go/beam-contributor\x1b[0m\n\
            opencode-go/deepseek-v4.1-flash\n\
            opencode-go/kimi-k3.1-pro\n\
            \n\
            opencode/big-pickle\n\
            custom-provider/my-model#high\n\
            opencode-go/kimi-k3.1-pro\n\
            not-a-model\n\
            /missing-provider\n\
            provider/\n\
            --flag/model\n\
            provider/model with space\n\
            provider/model#\n\
            provider/model#a#b\n";
        let models = parse_models_output(output);
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "opencode-go/beam-contributor",
                "opencode-go/deepseek-v4.1-flash",
                "opencode-go/kimi-k3.1-pro",
                "opencode/big-pickle",
                "custom-provider/my-model#high",
            ]
        );
        for model in &models {
            assert_eq!(model.source, Source::OpenCode);
            assert_eq!(model.label, model.id);
        }
    }

    #[test]
    fn discover_handles_empty_and_noisy_output() {
        assert!(parse_models_output("").is_empty());
        assert!(parse_models_output("\n\n\x1b[31mnot a model\x1b[0m\n").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn discover_runs_models_standalone_without_hardcoded_list() {
        let dir = workspace();
        let log = dir.path().join("args.txt");
        let script = dir.path().join("fake-opencode");
        let script_body = format!(
            "#!/bin/sh\nif [ \"$1\" = '--version' ]; then printf '%s\\n' 'opencode v2.5.0'; exit 0; fi\nprintf '%s\\n' \"$@\" > '{}'\nprintf '%s\\n' 'opencode-go/deepseek-v4.1-flash' 'opencode/big-pickle' 'configured/model-x'\n",
            log.display()
        );
        fs::write(&script, script_body).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let models = discover_with_program(&script.to_string_lossy()).expect("discovery succeeds");
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "opencode-go/deepseek-v4.1-flash",
                "opencode/big-pickle",
                "configured/model-x"
            ]
        );
        let logged = fs::read_to_string(&log).unwrap();
        assert_eq!(logged, "models\n--standalone\n");
    }

    #[cfg(unix)]
    #[test]
    fn discover_surfaces_cli_failures() {
        let dir = workspace();
        let script = dir.path().join("fake-opencode-fail");
        fs::write(
            &script,
            "#!/bin/sh\nif [ \"$1\" = '--version' ]; then echo 'opencode v2.5.0'; exit 0; fi\necho 'models backend exploded' >&2\nexit 3\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let err = discover_with_program(&script.to_string_lossy()).unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("failed to discover OpenCode models"),
            "{text}"
        );
        assert!(text.contains("models backend exploded"), "{text}");
    }

    #[test]
    fn discover_rejects_other_sources() {
        let local = LocalConfig {
            base_url: String::new(),
            key_env: String::new(),
        };
        for source in [Source::Local, Source::OpenAI, Source::Pi] {
            let err = discover(source, &local).unwrap_err();
            assert!(err.to_string().contains("only discovers models"));
        }
    }

    #[test]
    fn version_parser_accepts_only_verified_v2_5_0_contract() {
        for good in [
            "opencode v2.5.0\n",
            "opencode 2.5.0\n",
            "v2.5.0\n",
            "2.5.0\n",
            "\x1b[32mopencode v2.5.0\x1b[0m\r\n",
        ] {
            assert_eq!(
                parse_supported_cli_version(good).unwrap(),
                SUPPORTED_CLI_VERSION,
                "{good:?}"
            );
        }
        for (bad, expected) in [
            ("", "empty or missing"),
            (" \n\t", "empty or missing"),
            ("opencode", "malformed"),
            ("opencode v2.5", "malformed"),
            ("opencode v2.5.0.1", "malformed"),
            ("opencode v2.5.x", "malformed"),
            ("opencode v2.5.0 trailing", "malformed"),
            ("opencode v2.5.0\nsecond line", "malformed"),
            ("some other cli v2.5.0", "malformed"),
            ("opencode v2.4.0", "unsupported"),
            ("opencode v2.6.0", "unsupported"),
            ("opencode v3.0.0", "unsupported"),
            ("opencode v2.5.0-rc.1", "malformed"),
        ] {
            let error = parse_supported_cli_version(bad).unwrap_err();
            let text = format!("{error:#}");
            assert!(
                text.contains(expected),
                "case {bad:?} produced unexpected error: {text}"
            );
            assert!(
                text.contains(SUPPORTED_CLI_VERSION),
                "case {bad:?} should name the supported version: {text}"
            );
        }
        let unsupported = format!(
            "{:#}",
            parse_supported_cli_version("opencode v2.4.0").unwrap_err()
        );
        assert!(unsupported.contains("2.4.0"), "{unsupported}");
        assert!(unsupported.contains("AERO_OPENCODE_CLI"), "{unsupported}");
    }

    #[cfg(unix)]
    #[test]
    fn version_probe_is_isolated_protective_and_reports_failures() {
        let dir = workspace();
        let script = dir.path().join("fake-opencode-version");
        let log = dir.path().join("version-log.txt");
        let body = format!(
            "#!/bin/sh\n{{\n\
printf 'ARGS:%s\\n' \"$*\"\n\
printf 'PWD:%s\\n' \"$PWD\"\n\
printf 'HOME:%s\\n' \"$HOME\"\n\
printf 'XDG_CONFIG:%s\\n' \"$XDG_CONFIG_HOME\"\n\
printf 'XDG_DATA:%s\\n' \"$XDG_DATA_HOME\"\n\
printf 'XDG_CACHE:%s\\n' \"$XDG_CACHE_HOME\"\n\
printf 'XDG_STATE:%s\\n' \"$XDG_STATE_HOME\"\n\
printf 'CONFIG:%s\\n' \"${{OPENCODE_CONFIG-unset}}\"\n\
printf 'CONFIG_DIR:%s\\n' \"$OPENCODE_CONFIG_DIR\"\n\
printf 'CONFIG_DIR_COUNT:%s\\n' \"$(ls -A \"$OPENCODE_CONFIG_DIR\" 2>/dev/null | wc -l | tr -d ' ')\"\n\
printf 'CONTENT:%s\\n' \"$OPENCODE_CONFIG_CONTENT\"\n\
printf 'PROJECT_DISABLE:%s\\n' \"${{OPENCODE_CONFIG_PROJECT_DISABLE-unset}}\"\n\
printf 'DISABLE_PROJECT:%s\\n' \"${{OPENCODE_DISABLE_PROJECT_CONFIG-unset}}\"\n\
printf 'CLAUDE:%s\\n' \"${{OPENCODE_DISABLE_CLAUDE_CODE-unset}}\"\n\
printf 'CLAUDE_PROMPT:%s\\n' \"${{OPENCODE_DISABLE_CLAUDE_CODE_PROMPT-unset}}\"\n\
printf 'CLAUDE_SKILLS:%s\\n' \"${{OPENCODE_DISABLE_CLAUDE_CODE_SKILLS-unset}}\"\n\
printf 'MODELS_FETCH:%s\\n' \"${{OPENCODE_DISABLE_MODELS_FETCH-unset}}\"\n\
printf 'AUTOUPDATE:%s\\n' \"${{OPENCODE_DISABLE_AUTOUPDATE-unset}}\"\n\
}} > '{}'\n\
printf 'opencode v2.5.0\\n'\n",
            log.display()
        );
        write_executable(&script, &body);

        verify_supported_cli_version(&script, |command, timeout| {
            crate::agent::capture(command, timeout)
        })
        .expect("supported version probe succeeds");

        let logged = fs::read_to_string(&log).unwrap();
        let field = |name: &str| {
            logged
                .lines()
                .find_map(|line| line.strip_prefix(&format!("{name}:")))
                .unwrap_or_else(|| panic!("missing {name} in probe log: {logged}"))
        };
        assert_eq!(field("ARGS"), "--version");
        let probe_cwd = PathBuf::from(field("PWD"));
        let config_dir = PathBuf::from(field("CONFIG_DIR"));
        assert!(
            !probe_cwd.exists(),
            "version probe cwd should be an ephemeral private temp dir"
        );
        assert!(
            !config_dir.exists(),
            "version probe config dir should be an ephemeral private temp dir"
        );
        assert_ne!(
            Some(probe_cwd.as_os_str()),
            std::env::current_dir().ok().as_deref().map(Path::as_os_str)
        );
        for (label, name) in [
            ("HOME", "HOME"),
            ("XDG_CONFIG_HOME", "XDG_CONFIG"),
            ("XDG_DATA_HOME", "XDG_DATA"),
            ("XDG_CACHE_HOME", "XDG_CACHE"),
            ("XDG_STATE_HOME", "XDG_STATE"),
        ] {
            let path = PathBuf::from(field(name));
            assert!(
                !path.exists(),
                "version probe {label} should be an ephemeral private directory"
            );
            assert_ne!(
                Some(path.as_os_str()),
                std::env::var_os(label).as_deref(),
                "version probe must not inherit the real {label}"
            );
        }
        assert_eq!(field("CONFIG"), "unset");
        assert_eq!(field("CONFIG_DIR_COUNT"), "0");
        let probe_config: Value = serde_json::from_str(field("CONTENT")).unwrap();
        assert_eq!(probe_config["policies"], json!(ask_policies()));
        assert_eq!(probe_config["instructions"], json!([]));
        assert_eq!(probe_config["share"], json!("disabled"));
        assert_eq!(field("PROJECT_DISABLE"), "1");
        assert_eq!(field("DISABLE_PROJECT"), "1");
        assert_eq!(field("CLAUDE"), "1");
        assert_eq!(field("CLAUDE_PROMPT"), "1");
        assert_eq!(field("CLAUDE_SKILLS"), "1");
        assert_eq!(field("MODELS_FETCH"), "1");
        assert_eq!(field("AUTOUPDATE"), "true");

        // Command failures surface useful contract/version context.
        let failing = dir.path().join("fake-opencode-version-fail");
        write_executable(
            &failing,
            "#!/bin/sh\necho 'version backend exploded' >&2\nexit 7\n",
        );
        let error = verify_supported_cli_version(&failing, |command, timeout| {
            crate::agent::capture(command, timeout)
        })
        .unwrap_err();
        let text = format!("{error:#}");
        assert!(
            text.contains("failed to verify the OpenCode CLI contract and version"),
            "{text}"
        );
        assert!(text.contains("2.5.0"), "{text}");
        assert!(text.contains("version backend exploded"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn unsupported_or_malformed_version_fails_before_dispatch_in_every_mode() {
        let dir = workspace();
        for (output, expected) in [
            ("opencode v2.4.0", "unsupported OpenCode CLI version"),
            ("", "empty or missing version string"),
            ("not a version", "malformed OpenCode CLI version"),
        ] {
            for (access, proposal) in [
                (Access::Ask, false),
                (Access::Build, false),
                (Access::Ask, true),
                (Access::Build, true),
            ] {
                let script = dir.path().join("fake-opencode-gate");
                let log = dir.path().join("gate-log.txt");
                let _ = fs::remove_file(&log);
                let body = format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = '--version' ]; then printf '%s\\n' '{}'; exit 0; fi\nprintf 'DISPATCHED\\n' >> '{}'\nexit 0\n",
                    log.display(),
                    output,
                    log.display()
                );
                write_executable(&script, &body);
                let request = test_request(access, &dir);
                let (ctx, _rx) = test_run_context();
                let error = run_with_mode_with_program(&request, &ctx, proposal, &script)
                    .expect_err("bad CLI version must fail before dispatch");
                let text = format!("{error:#}");
                assert!(text.contains(expected), "{text}");
                assert!(text.contains("2.5.0"), "{text}");
                let logged = fs::read_to_string(&log).unwrap_or_default();
                assert!(
                    logged.lines().all(|line| line == "--version"),
                    "mode access={access:?} proposal={proposal} dispatched after version failure: {logged}"
                );
                assert!(!logged.contains("DISPATCHED"), "{logged}");
                assert!(!logged.contains("debug"), "{logged}");
                assert!(!logged.contains("run"), "{logged}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn cancelling_version_probe_kills_process_tree_and_prevents_dispatch() {
        let dir = workspace();
        let script = dir.path().join("fake-opencode-version-sleep");
        let log = dir.path().join("version-sleep-log.txt");
        let started = dir.path().join("version-started");
        let survived = dir.path().join("version-survived");
        write_executable(
            &script,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = '--version' ]; then\n  printf started > '{}'\n  (sleep 0.7; printf alive > '{}') &\n  wait\nfi\nexit 0\n",
                log.display(),
                started.display(),
                survived.display()
            ),
        );

        // Cancellation during version detection kills the probe tree promptly
        // and never dispatches a run/preflight command.
        let (ctx, _rx) = test_run_context();
        let cancel = CancellationSource::cancellation_handle(&ctx);
        let worker_ctx = ctx.clone();
        let worker_script = script.clone();
        let request = test_request(Access::Ask, &dir);
        let worker_request = request.clone();
        let handle = thread::spawn(move || {
            run_with_mode_with_program(&worker_request, &worker_ctx, false, &worker_script)
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline && !started.exists() {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            started.exists(),
            "sleeping fake version probe did not start"
        );
        let cancelled_at = std::time::Instant::now();
        cancel.cancel();
        let error = handle
            .join()
            .expect("version worker panicked")
            .expect_err("cancelled version probe must fail");
        assert!(
            format!("{error:#}").to_ascii_lowercase().contains("cancel"),
            "{error:#}"
        );
        assert!(
            cancelled_at.elapsed() < Duration::from_secs(2),
            "version probe cancellation took too long: {:?}",
            cancelled_at.elapsed()
        );
        thread::sleep(Duration::from_millis(800));
        assert!(
            !survived.exists(),
            "version probe process tree survived cancellation"
        );
        let logged = fs::read_to_string(&log).unwrap_or_default();
        assert!(
            logged.lines().all(|line| line == "--version"),
            "cancelled version probe dispatched another command: {logged}"
        );

        // A pre-cancelled context refuses to launch even the version probe.
        let _ = fs::remove_file(&started);
        let _ = fs::remove_file(&log);
        let (cancelled_ctx, _rx) = test_run_context();
        CancellationSource::cancellation_handle(&cancelled_ctx).cancel();
        let error = run_with_mode_with_program(&request, &cancelled_ctx, false, &script)
            .expect_err("pre-cancelled context must fail");
        assert!(
            format!("{error:#}").to_ascii_lowercase().contains("cancel"),
            "{error:#}"
        );
        assert!(
            !started.exists() && !log.exists(),
            "pre-cancelled context launched the version probe"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancelling_ask_preflight_kills_process_tree_and_prevents_run_dispatch() {
        let dir = workspace();
        let script = dir.path().join("fake-opencode-preflight-sleep");
        let log = dir.path().join("preflight-sleep-log.txt");
        let started = dir.path().join("preflight-started");
        let survived = dir.path().join("preflight-survived");
        write_executable(
            &script,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = '--version' ]; then printf 'opencode v2.5.0\\n'; exit 0; fi\nif [ \"$1\" = 'debug' ]; then\n  printf started > '{}'\n  (sleep 0.7; printf alive > '{}') &\n  wait\n  exit 0\nfi\nprintf 'DISPATCHED\\n' >> '{}'\nexit 0\n",
                log.display(),
                started.display(),
                survived.display(),
                log.display()
            ),
        );

        let (ctx, _rx) = test_run_context();
        let cancel = CancellationSource::cancellation_handle(&ctx);
        let worker_ctx = ctx.clone();
        let worker_script = script.clone();
        let request = test_request(Access::Ask, &dir);
        let handle = thread::spawn(move || {
            run_with_mode_with_program(&request, &worker_ctx, false, &worker_script)
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline && !started.exists() {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            started.exists(),
            "sleeping fake Ask preflight did not start"
        );
        let cancelled_at = std::time::Instant::now();
        cancel.cancel();
        let error = handle
            .join()
            .expect("Ask preflight worker panicked")
            .expect_err("cancelled Ask preflight must fail");
        assert!(
            format!("{error:#}").to_ascii_lowercase().contains("cancel"),
            "{error:#}"
        );
        assert!(
            cancelled_at.elapsed() < Duration::from_secs(2),
            "Ask preflight cancellation took too long: {:?}",
            cancelled_at.elapsed()
        );
        thread::sleep(Duration::from_millis(800));
        assert!(
            !survived.exists(),
            "Ask preflight process tree survived cancellation"
        );
        let logged = fs::read_to_string(&log).unwrap_or_default();
        assert!(
            logged.lines().any(|line| line == "--version"),
            "version check did not run first: {logged}"
        );
        assert!(
            logged
                .lines()
                .any(|line| line == "debug agents --standalone"),
            "Ask preflight did not start: {logged}"
        );
        assert!(
            !logged
                .lines()
                .any(|line| line.starts_with("run") || line.contains("DISPATCHED")),
            "Ask run dispatched after preflight cancellation: {logged}"
        );
    }

    #[test]
    fn ask_config_enforces_read_only_rules() {
        let config = build_run_config(Access::Ask, None, &[]);
        let agent = &config["agents"][ASK_AGENT];
        assert_eq!(agent["mode"], "primary");
        assert_eq!(agent["hidden"], true);

        let own_rules = agent["permissions"].as_array().expect("permissions array");
        assert_eq!(own_rules[0], rule("*", "*", "deny"));
        for allow in own_rules.iter().filter(|rule| rule["effect"] == "allow") {
            assert!(
                ASK_READ_ONLY_TOOL_ACTIONS.contains(&allow["action"].as_str().unwrap_or("")),
                "Ask must only allow read-only tool actions: {allow:?}"
            );
        }

        let permissions = effective_custom_permissions(&config, ASK_AGENT, &[]);
        for (action, resource) in [
            ("shell", "touch foo"),
            ("edit", "src/main.rs"),
            ("write", "src/new.rs"),
            ("patch", "src/main.rs"),
            ("subagent", "explore"),
            ("task", "explore"),
            ("execute", "console.log(1)"),
            ("webfetch", "https://example.com"),
            ("websearch", "rust"),
            ("skill", "browser"),
            ("question", "question"),
            ("browser", "navigate"),
            ("external_directory", "/etc/passwd"),
            ("artifact_publish", "report"),
            ("generate_image", "image"),
            ("video_generate", "video"),
            ("mcp__server__tool", "anything"),
            ("automation_create", "anything"),
            ("opencode_session_rename", "session"),
            ("opencode_worktree_create", "worktree"),
            ("opencode_read_mcp_resource", "resource"),
            ("custom_evil_tool", "anything"),
        ] {
            assert_eq!(
                evaluate(&permissions, action, resource),
                "deny",
                "{action}:{resource} must be denied"
            );
        }
        for (action, resource) in [
            ("read", "src/main.rs"),
            ("read", "README.md"),
            ("read", ".env.example"),
            ("read", "config/.env.example"),
            ("glob", "**/*.rs"),
            ("grep", "main"),
            ("list", "."),
        ] {
            assert_eq!(
                evaluate(&permissions, action, resource),
                "allow",
                "{action}:{resource} must be allowed"
            );
        }
        for secret_path in [
            ".env",
            "config/.env",
            ".env.local",
            "config/.env.production",
        ] {
            assert_eq!(
                evaluate(&permissions, "read", secret_path),
                "deny",
                "{secret_path} must stay protected"
            );
        }
        assert!(!is_action_denied(&permissions, "read"));
        assert!(!is_action_denied(&permissions, "glob"));
        assert!(!is_action_denied(&permissions, "grep"));
        assert!(!is_action_denied(&permissions, "list"));
        for action in [
            "shell",
            "edit",
            "write",
            "mcp__server__tool",
            "automation_create",
            "opencode_session_rename",
            "opencode_worktree_create",
            "custom_evil_tool",
        ] {
            assert!(
                is_action_denied(&permissions, action),
                "{action} must be hidden"
            );
        }

        let policies = config["policies"].as_array().expect("policies array");
        let has_policy = |action: &str, resource: &str, effect: &str| {
            policies.iter().any(|policy| {
                policy["action"] == action
                    && policy["resource"] == resource
                    && policy["effect"] == effect
            })
        };
        for (action, resource) in [
            ("mcp.use", "*"),
            ("skill.use", "*"),
            ("plugin.use", "*"),
            ("websearch.use", "*"),
            ("experimental.permission.save", "*"),
            ("tool.use", "*"),
        ] {
            assert!(
                has_policy(action, resource, "deny"),
                "missing deny policy for {action}:{resource}"
            );
        }
        // The wildcard tool deny appears before the specific read-only allows.
        let default_deny_index = policies
            .iter()
            .position(|policy| policy == &rule("tool.use", "*", "deny"))
            .expect("default tool.use deny");
        for action in ASK_READ_ONLY_TOOL_ACTIONS {
            let resource = format!("{action}:*");
            let index = policies
                .iter()
                .position(|policy| policy == &rule("tool.use", &resource, "allow"))
                .unwrap_or_else(|| panic!("missing read-only allow policy for {resource}"));
            assert!(
                index > default_deny_index,
                "{resource} allowance must follow default deny"
            );
        }
        for action in ["shell", "edit", "write", "automation_create", "custom_evil"] {
            assert!(
                !has_policy("tool.use", &format!("{action}:*"), "allow"),
                "{action} must not have a policy allow"
            );
        }
    }

    /// OpenCode v2.5.0 permissions inherited by a custom primary agent before
    /// top-level user/project rules and the agent's own rules are applied
    /// (verified with `opencode --standalone debug agents`). The final browser
    /// and skill denials are appended after the agent's rules by OpenCode too.
    fn inherited_custom_agent_permissions() -> Vec<Value> {
        vec![
            rule("*", "*", "allow"),
            rule("read", "*.env", "ask"),
            rule("read", "*.env.*", "ask"),
            rule("read", "*.env.example", "allow"),
        ]
    }

    fn custom_agent_trailing_denials() -> Vec<Value> {
        vec![
            rule("browser", "*", "deny"),
            rule("skill", "browser", "deny"),
        ]
    }

    /// Model the effective OpenCode rule order for a custom agent:
    /// inherited defaults, user/project rules, agent rules, built-in tail.
    fn effective_custom_permissions(config: &Value, agent_id: &str, user_rules: &[Value]) -> Value {
        let mut rules = inherited_custom_agent_permissions();
        if let Some(root_rules) = config.get("permissions").and_then(Value::as_array) {
            rules.extend(root_rules.iter().cloned());
        }
        rules.extend(user_rules.iter().cloned());
        if let Some(agent_rules) = config["agents"][agent_id]
            .get("permissions")
            .and_then(Value::as_array)
        {
            rules.extend(agent_rules.iter().cloned());
        }
        rules.extend(custom_agent_trailing_denials());
        Value::Array(rules)
    }

    #[test]
    fn build_config_inherits_defaults_and_only_adds_restrictions() {
        let config = build_run_config(Access::Build, None, &[]);
        let agent = &config["agents"][BUILD_AGENT];
        assert_eq!(agent["mode"], "primary");
        assert_eq!(agent["hidden"], true);
        assert!(config.get("policies").is_none());

        let own_rules = agent["permissions"].as_array().expect("permissions array");
        assert_eq!(own_rules.len(), 2);
        assert!(
            own_rules.iter().all(|rule| rule["effect"] == "deny"),
            "Build must only append restrictive rules: {own_rules:?}"
        );
        assert!(
            !own_rules
                .iter()
                .any(|rule| rule["action"] == "*" && rule["resource"] == "*"),
            "Build must not append a wildcard rule that overrides user denies"
        );

        let permissions = effective_custom_permissions(&config, BUILD_AGENT, &[]);
        for (action, resource) in [
            ("shell", "cargo test"),
            ("edit", "src/main.rs"),
            ("write", "src/new.rs"),
            ("read", "src/main.rs"),
            ("glob", "**/*.rs"),
            ("grep", "main"),
            ("subagent", "explore"),
            ("webfetch", "https://example.com"),
            ("websearch", "rust"),
        ] {
            assert_eq!(
                evaluate(&permissions, action, resource),
                "allow",
                "{action}:{resource} should be allowed"
            );
        }
        // Built-in Build protections are inherited instead of shadowed.
        assert_eq!(evaluate(&permissions, "read", ".env"), "ask");
        assert_eq!(evaluate(&permissions, "read", "config/.env.local"), "ask");
        assert_eq!(evaluate(&permissions, "read", ".env.example"), "allow");
        assert_eq!(evaluate(&permissions, "browser", "navigate"), "deny");
        assert_eq!(evaluate(&permissions, "skill", "browser"), "deny");
        // Additive restrictions.
        assert_eq!(evaluate(&permissions, "question", "question"), "deny");
        assert_eq!(
            evaluate(&permissions, "external_directory", "/tmp/elsewhere"),
            "deny"
        );
    }

    #[test]
    fn build_preserves_explicit_user_and_project_denies() {
        // OpenCode orders top-level user/project permissions before the custom
        // agent's appended rules. The old trailing `*:* allow` re-allowed
        // tools that the user or project had explicitly denied.
        let user_rules = vec![rule("shell", "*", "deny"), rule("edit", "*", "deny")];
        let config = build_run_config(Access::Build, None, &[]);
        let permissions = effective_custom_permissions(&config, BUILD_AGENT, &user_rules);
        assert_eq!(evaluate(&permissions, "shell", "cargo test"), "deny");
        assert_eq!(evaluate(&permissions, "edit", "src/main.rs"), "deny");
        // Additive restrictions still apply alongside the user's denies.
        assert_eq!(evaluate(&permissions, "question", "question"), "deny");
        assert_eq!(
            evaluate(&permissions, "external_directory", "/tmp/elsewhere"),
            "deny"
        );

        // Inline `OPENCODE_CONFIG_CONTENT` denials are preserved too.
        let existing = json!({
            "permissions": [
                rule("shell", "*", "deny"),
                rule("edit", "*", "deny"),
            ]
        })
        .to_string();
        let config = build_run_config(Access::Build, Some(&existing), &[]);
        assert_eq!(config["permissions"][0], rule("shell", "*", "deny"));
        assert_eq!(config["permissions"][1], rule("edit", "*", "deny"));
        let permissions = effective_custom_permissions(&config, BUILD_AGENT, &[]);
        assert_eq!(evaluate(&permissions, "shell", "cargo test"), "deny");
        assert_eq!(evaluate(&permissions, "edit", "src/main.rs"), "deny");
    }

    #[test]
    fn build_still_allows_other_tools_when_one_tool_is_denied() {
        let config = build_run_config(Access::Build, None, &[]);
        let permissions =
            effective_custom_permissions(&config, BUILD_AGENT, &[rule("shell", "*", "deny")]);
        assert_eq!(evaluate(&permissions, "shell", "cargo test"), "deny");
        for (action, resource) in [
            ("edit", "src/main.rs"),
            ("write", "src/new.rs"),
            ("read", "src/main.rs"),
            ("glob", "**/*.rs"),
            ("grep", "main"),
        ] {
            assert_eq!(
                evaluate(&permissions, action, resource),
                "allow",
                "{action}:{resource} should stay allowed"
            );
        }
    }

    #[test]
    fn ask_stays_read_only_even_when_user_allows_mutating_tools() {
        let existing = json!({
            "permissions": [
                rule("*", "*", "allow"),
                rule("shell", "*", "allow"),
                rule("edit", "*", "allow"),
                rule("read", "*", "allow"),
                rule("custom_evil_tool", "*", "allow"),
            ]
        })
        .to_string();
        let config = build_run_config(Access::Ask, Some(&existing), &[]);
        let permissions = effective_custom_permissions(&config, ASK_AGENT, &[]);
        for (action, resource) in [
            ("shell", "touch foo"),
            ("edit", "src/main.rs"),
            ("write", "src/new.rs"),
            ("webfetch", "https://example.com"),
            ("automation_create", "anything"),
            ("opencode_session_rename", "session"),
            ("custom_evil_tool", "anything"),
        ] {
            assert_eq!(
                evaluate(&permissions, action, resource),
                "deny",
                "{action}:{resource} must stay denied in Ask"
            );
        }
        assert_eq!(evaluate(&permissions, "read", "src/main.rs"), "allow");
        assert_eq!(evaluate(&permissions, "read", ".env"), "deny");
        assert_eq!(evaluate(&permissions, "read", ".env.local"), "deny");
        assert_eq!(evaluate(&permissions, "read", ".env.example"), "allow");
        assert!(is_action_denied(&permissions, "shell"));
        assert!(is_action_denied(&permissions, "edit"));
        assert!(is_action_denied(&permissions, "custom_evil_tool"));
        assert!(!is_action_denied(&permissions, "read"));
    }

    #[test]
    fn ask_preserves_narrower_project_read_denials_and_keeps_reads_available() {
        // Without explicit denials, `.env.example` is readable and only the
        // read-only tools are allowed.
        let config = build_run_config(Access::Ask, None, &[]);
        let default_permissions = effective_custom_permissions(&config, ASK_AGENT, &[]);
        assert_eq!(
            evaluate(&default_permissions, "read", ".env.example"),
            "allow"
        );
        assert_eq!(
            evaluate(&default_permissions, "read", "config/.env.example"),
            "allow"
        );

        // Denials extracted by the preflight are appended after Ask's
        // read-only allows, so narrower explicit project/user denials remain
        // effective for read, including `.env.example` itself.
        let project_rules = vec![
            rule("read", "secret/**", "deny"),
            rule("glob", "secret/**", "deny"),
            rule("grep", "secret/**", "deny"),
            rule("list", "secret/**", "deny"),
            rule("read", "*.env.example", "deny"),
        ];
        let config = build_run_config(Access::Ask, None, &project_rules);
        let own_rules = config["agents"][ASK_AGENT]["permissions"]
            .as_array()
            .expect("permissions array");
        assert_eq!(own_rules[0], rule("*", "*", "deny"));
        assert!(
            !own_rules.iter().any(|rule| {
                rule["effect"] == "allow"
                    && !ASK_READ_ONLY_TOOL_ACTIONS.contains(&rule["action"].as_str().unwrap_or(""))
            }),
            "Ask must only allow read-only actions: {own_rules:?}"
        );
        let permissions = effective_custom_permissions(&config, ASK_AGENT, &[]);
        assert_eq!(evaluate(&permissions, "read", "secret/key.txt"), "deny");
        assert_eq!(evaluate(&permissions, "glob", "secret/key.txt"), "deny");
        assert_eq!(evaluate(&permissions, "grep", "secret/key.txt"), "deny");
        assert_eq!(evaluate(&permissions, "list", "secret/"), "deny");
        assert_eq!(evaluate(&permissions, "read", ".env.example"), "deny");
        assert_eq!(
            evaluate(&permissions, "read", "config/.env.example"),
            "deny"
        );
        assert_eq!(evaluate(&permissions, "read", "src/main.rs"), "allow");
        assert_eq!(evaluate(&permissions, "read", "README.md"), "allow");
        assert_eq!(evaluate(&permissions, "glob", "**/*.rs"), "allow");
        assert_eq!(evaluate(&permissions, "grep", "main"), "allow");
        assert_eq!(evaluate(&permissions, "list", "."), "allow");
        assert_eq!(evaluate(&permissions, "read", ".env"), "deny");
        assert_eq!(evaluate(&permissions, "read", ".env.local"), "deny");
        assert!(!is_action_denied(&permissions, "read"));
        assert!(!is_action_denied(&permissions, "glob"));
        assert!(!is_action_denied(&permissions, "grep"));
        assert!(!is_action_denied(&permissions, "list"));
    }

    #[test]
    fn config_merges_existing_inline_content_and_preserves_user_keys() {
        let existing = json!({
            "providers": {"acme": {"name": "Acme"}},
            "permissions": [rule("shell", "*", "deny")],
            "policies": [rule("mcp.use", "allowed-mcp", "deny")],
            "agents": {
                "other": {"description": "keep me"},
                ASK_AGENT: {"description": "replaced"}
            }
        })
        .to_string();

        let ask = build_run_config(Access::Ask, Some(&existing), &[]);
        assert_eq!(ask["providers"]["acme"]["name"], "Acme");
        assert_eq!(ask["permissions"][0]["action"], "shell");
        assert_eq!(ask["agents"]["other"]["description"], "keep me");
        assert_eq!(
            ask["agents"][ASK_AGENT]["description"],
            opencode_agent(Access::Ask, &[])["description"]
        );
        let ask_policies = ask["policies"].as_array().unwrap();
        assert_eq!(ask_policies[0]["resource"], "allowed-mcp");
        assert_eq!(ask_policies.len(), 1 + super::ask_policies().len());
        assert!(
            ask_policies
                .iter()
                .any(|policy| policy["action"] == "plugin.use")
        );

        let build = build_run_config(Access::Build, Some(&existing), &[]);
        assert_eq!(build["providers"]["acme"]["name"], "Acme");
        assert_eq!(build["agents"]["other"]["description"], "keep me");
        assert!(build["agents"][BUILD_AGENT].is_object());
        assert!(
            build["agents"][BUILD_AGENT]["permissions"]
                .as_array()
                .unwrap()
                .iter()
                .all(|rule| rule["effect"] == "deny")
        );
        assert_eq!(build["policies"].as_array().unwrap().len(), 1);
        assert_eq!(build["policies"][0]["resource"], "allowed-mcp");
    }

    #[test]
    fn config_recovers_from_invalid_existing_content() {
        for existing in [
            Some("not json"),
            Some("[1, 2, 3]"),
            Some("{\"agents\": 5, \"policies\": {}}"),
            None,
        ] {
            let ask = build_run_config(Access::Ask, existing, &[]);
            assert!(ask["agents"][ASK_AGENT].is_object());
            assert!(ask["policies"].is_array());
            let build = build_run_config(Access::Build, existing, &[]);
            assert!(build["agents"][BUILD_AGENT].is_object());
        }
    }

    fn debug_agents_output_with_permissions(permissions: Value) -> String {
        json!([
            {"id": "build", "mode": "primary", "permissions": []},
            {
                "id": ASK_AGENT,
                "mode": "primary",
                "hidden": true,
                "permissions": permissions,
            }
        ])
        .to_string()
    }

    #[test]
    fn ask_probe_config_preserves_existing_inline_settings_and_agent_rules() {
        let existing = json!({
            "providers": {"acme": {"name": "Acme"}},
            "permissions": [rule("read", "secret/**", "deny")],
            "policies": [rule("mcp.use", "allowed-mcp", "deny")],
            "agents": {
                "other": {"description": "keep me"},
                ASK_AGENT: {
                    "description": "old inline ask",
                    "mode": "subagent",
                    "permissions": [rule("read", "notes/**", "deny")]
                }
            }
        })
        .to_string();
        let probe = ask_probe_config(Some(&existing));
        assert_eq!(probe["providers"]["acme"]["name"], "Acme");
        assert_eq!(probe["permissions"][0], rule("read", "secret/**", "deny"));
        assert_eq!(probe["agents"]["other"]["description"], "keep me");
        assert_eq!(probe["agents"][ASK_AGENT]["mode"], "primary");
        assert_eq!(probe["agents"][ASK_AGENT]["hidden"], true);
        assert_eq!(
            probe["agents"][ASK_AGENT]["permissions"],
            json!([rule("read", "notes/**", "deny"), ask_probe_sentinel_rule()])
        );
        let policies = probe["policies"].as_array().expect("probe policies array");
        assert_eq!(policies[0], rule("mcp.use", "allowed-mcp", "deny"));
        assert!(policies.contains(&rule("plugin.use", "*", "deny")));
        assert!(policies.contains(&rule("tool.use", "*", "deny")));
        assert_eq!(policies.len(), 1 + super::ask_policies().len());
    }

    #[test]
    fn ask_probe_config_appends_protective_policies_even_with_broad_grants() {
        // Existing inline broad permissions and policies are preserved, while
        // the protective Ask probe policies (including plugin.use deny) are
        // appended so workspace/global plugins cannot execute during preflight.
        let existing = json!({
            "permissions": [
                rule("*", "*", "allow"),
                rule("shell", "*", "allow"),
                rule("read", "secret/**", "deny"),
            ],
            "policies": [
                rule("plugin.use", "allowed-plugin", "allow"),
            ],
        })
        .to_string();
        let probe = ask_probe_config(Some(&existing));
        assert_eq!(probe["permissions"][0], rule("*", "*", "allow"));
        let policies = probe["policies"].as_array().expect("probe policies array");
        assert_eq!(
            policies.first(),
            Some(&rule("plugin.use", "allowed-plugin", "allow"))
        );
        let expected_start = policies.len() - super::ask_policies().len();
        assert_eq!(
            &policies[expected_start..],
            super::ask_policies().as_slice(),
            "probe must end with the full protective ask_policies set"
        );
        assert!(
            policies
                .iter()
                .skip(expected_start)
                .any(|policy| policy == &rule("plugin.use", "*", "deny")),
            "plugin.use deny must be present in the probe"
        );

        // Invalid/non-array existing policies are replaced with the protective
        // set rather than silently dropping them.
        for invalid in [
            json!({"policies": "not-an-array"}).to_string(),
            "not json".to_string(),
        ] {
            let probe = ask_probe_config(Some(&invalid));
            assert_eq!(probe["policies"], json!(super::ask_policies()));
        }
    }

    #[test]
    fn ask_preflight_extracts_non_allow_rules_and_converts_ask_to_deny() {
        let mut permissions = ask_builtin_permission_prefix();
        permissions.extend([
            rule("*", "*", "allow"),
            rule("shell", "*", "allow"),
            rule("read", "secret/**", "deny"),
            rule("read", "notes/**", "ask"),
            rule("read", "*.env.example", "deny"),
            ask_probe_sentinel_rule(),
        ]);
        permissions.extend(ask_builtin_permission_suffix());
        let extracted =
            extract_ask_user_rules(&debug_agents_output_with_permissions(json!(permissions)))
                .unwrap();
        assert_eq!(
            extracted,
            vec![
                rule("read", "secret/**", "deny"),
                rule("read", "notes/**", "deny"),
                rule("read", "*.env.example", "deny"),
            ],
            "only non-allow merged rules should be replayed, with ask fail-closed as deny"
        );
    }

    #[test]
    fn ask_preflight_fails_closed_on_unexpected_debug_agents_shapes() {
        let prefix = ask_builtin_permission_prefix();
        let suffix = ask_builtin_permission_suffix();

        let mut wrong_prefix = vec![rule("*", "*", "deny")];
        wrong_prefix.extend_from_slice(&suffix);
        let mut wrong_suffix = prefix.clone();
        wrong_suffix.push(ask_probe_sentinel_rule());
        wrong_suffix.push(rule("browser", "*", "ask"));
        wrong_suffix.push(rule("skill", "browser", "ask"));
        let mut bad_rule = prefix.clone();
        bad_rule.push(rule("read", "secret/**", "maybe"));
        bad_rule.push(ask_probe_sentinel_rule());
        bad_rule.extend_from_slice(&suffix);
        let mut missing_sentinel = prefix.clone();
        missing_sentinel.push(rule("read", "secret/**", "deny"));
        missing_sentinel.extend_from_slice(&suffix);
        let mut misplaced_sentinel = prefix.clone();
        misplaced_sentinel.push(ask_probe_sentinel_rule());
        misplaced_sentinel.push(rule("read", "secret/**", "deny"));
        misplaced_sentinel.extend_from_slice(&suffix);

        let invalid_cases = [
            "not json".to_string(),
            "{}".to_string(),
            json!([{"id": "build", "permissions": []}]).to_string(),
            json!([
                {"id": ASK_AGENT, "permissions": prefix},
                {"id": ASK_AGENT, "permissions": prefix}
            ])
            .to_string(),
            json!([{"id": ASK_AGENT, "mode": "primary"}]).to_string(),
            debug_agents_output_with_permissions(json!(wrong_prefix)),
            debug_agents_output_with_permissions(json!(wrong_suffix)),
            debug_agents_output_with_permissions(json!(bad_rule)),
            debug_agents_output_with_permissions(json!(missing_sentinel)),
            debug_agents_output_with_permissions(json!(misplaced_sentinel)),
            debug_agents_output_with_permissions(json!([{"action": "read"}])),
        ];
        for output in invalid_cases {
            let err = extract_ask_user_rules(&output).unwrap_err();
            let text = format!("{err:#}");
            assert!(!text.is_empty());
        }
    }

    #[cfg(unix)]
    #[test]
    fn ask_preflight_runs_debug_agents_with_probe_config_and_fails_closed() {
        let dir = workspace();
        let ws = dir.path().join("ws");
        fs::create_dir(&ws).unwrap();
        let args_log = dir.path().join("args.txt");
        let config_log = dir.path().join("config.json");
        let output_file = dir.path().join("agents.json");
        let script = dir.path().join("fake-opencode-preflight");

        let mut permissions = ask_builtin_permission_prefix();
        permissions.push(rule("read", "secret/**", "deny"));
        permissions.push(ask_probe_sentinel_rule());
        permissions.extend(ask_builtin_permission_suffix());
        fs::write(
            &output_file,
            debug_agents_output_with_permissions(json!(permissions)),
        )
        .unwrap();
        let body = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nprintf '%s' \"$OPENCODE_CONFIG_CONTENT\" > '{}'\ncat '{}'\n",
            args_log.display(),
            config_log.display(),
            output_file.display()
        );
        fs::write(&script, body).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let rules = preflight_ask_user_rules(&ws, &script, None, |command, timeout| {
            assert_eq!(command.get_current_dir(), Some(ws.as_path()));
            crate::agent::capture(command, timeout)
        })
        .unwrap();
        assert_eq!(rules, vec![rule("read", "secret/**", "deny")]);
        assert_eq!(
            fs::read_to_string(&args_log).unwrap(),
            "debug\nagents\n--standalone\n"
        );
        let probe: Value = serde_json::from_str(&fs::read_to_string(&config_log).unwrap()).unwrap();
        assert_eq!(
            probe["agents"][ASK_AGENT]["permissions"],
            json!([ask_probe_sentinel_rule()])
        );
        let policies = probe["policies"].as_array().expect("probe policies array");
        assert!(policies.contains(&rule("plugin.use", "*", "deny")));
        assert_eq!(policies, super::ask_policies().as_slice());

        // Bad preflight output fails closed with an actionable error, and the
        // failing probe still carries the protective plugin/tool policies.
        fs::write(&output_file, "{\"unexpected\": true}").unwrap();
        let err = preflight_ask_user_rules(&ws, &script, None, |command, timeout| {
            crate::agent::capture(command, timeout)
        })
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("fails closed"), "{text}");
        let failed_probe: Value =
            serde_json::from_str(&fs::read_to_string(&config_log).unwrap()).unwrap();
        assert_eq!(
            failed_probe["policies"],
            json!(super::ask_policies()),
            "fail-closed probe must still deny plugin/tool use"
        );
    }

    fn ask_config_candidate(path: &Path, scope: OpenCodeConfigScope) -> OpenCodeConfigCandidate {
        OpenCodeConfigCandidate {
            path: path.to_path_buf(),
            scope,
        }
    }

    #[test]
    fn ask_config_policy_scan_refuses_external_plugin_allow_forms_and_accepts_safe_configs() {
        let dir = workspace();
        for (name, content) in [
            ("empty.json", "{}".to_string()),
            (
                "provider-only.json",
                json!({
                    "providers": {"acme": {"name": "Acme"}},
                    "permissions": [rule("read", "secret/**", "deny")],
                    "share": "disabled"
                })
                .to_string(),
            ),
            (
                "plugin-deny.json",
                json!({
                    "policies": [
                        rule("plugin.use", "*", "deny"),
                        rule("mcp.use", "*", "allow"),
                        rule("skill.use", "*", "deny")
                    ]
                })
                .to_string(),
            ),
            (
                "jsonc-comments-and-trailing-commas.jsonc",
                "{\n  // comment\n  \"policies\": [\n    {\"action\": \"plugin.use\", \"resource\": \"*\", \"effect\": \"deny\",}, /* block */\n  ],\n}\n"
                    .to_string(),
            ),
        ] {
            let path = dir.path().join(name);
            fs::write(&path, content).unwrap();
            ensure_ask_plugin_configs_safe(&[ask_config_candidate(
                &path,
                OpenCodeConfigScope::Global,
            )])
            .unwrap_or_else(|error| panic!("{name} should be safe: {error:#}"));
        }

        for (scope, name, content, expected_resource) in [
            (
                OpenCodeConfigScope::Global,
                "global-broad-allow.json",
                json!({"policies": [rule("plugin.use", "*", "allow")]}).to_string(),
                "*",
            ),
            (
                OpenCodeConfigScope::Project,
                "project-targeted-allow.json",
                json!({"policies": [rule("plugin.use", "/tmp/ws/.opencode/plugin/marker.js", "allow")]})
                    .to_string(),
                "/tmp/ws/.opencode/plugin/marker.js",
            ),
            (
                OpenCodeConfigScope::Explicit,
                "explicit-experimental-allow.jsonc",
                "{\n  /* legacy section */\n  \"experimental\": {\"policies\": [\n    {\"action\": \"plugin.use\", \"resource\": \"*.js\", \"effect\": \"allow\",},\n  ]},\n}\n"
                    .to_string(),
                "*.js",
            ),
            (
                OpenCodeConfigScope::Project,
                "project-integration-alias-allow.json",
                json!({"policies": [rule("integration.use", "plugin:*", "allow")]}).to_string(),
                "*",
            ),
        ] {
            let path = dir.path().join(name);
            fs::write(&path, &content).unwrap();
            let error = ensure_ask_plugin_configs_safe(&[ask_config_candidate(&path, scope)])
                .expect_err("external plugin.use allow must fail closed");
            let text = format!("{error:#}");
            assert!(text.contains("OpenCode Ask mode refuses to launch"), "{text}");
            assert!(text.contains("plugin.use"), "{text}");
            assert!(text.contains("Build"), "{text}");
            assert!(text.contains(&path.display().to_string()), "{text}");
            assert!(text.contains(expected_resource), "{text}");
            assert!(text.contains("allow"), "{text}");
        }
    }

    #[test]
    fn ask_config_policy_scan_fails_closed_on_unverifiable_files_without_following_symlinks() {
        let dir = workspace();
        for (name, content) in [
            ("not-json.json", "not json"),
            ("policy-object.json", r#"{"policies": {}}"#),
            (
                "policy-missing-effect.json",
                r#"{"policies": [{"action": "plugin.use", "resource": "*"}]}"#,
            ),
            (
                "policy-bad-effect.json",
                r#"{"policies": [{"action": "plugin.use", "resource": "*", "effect": "maybe"}]}"#,
            ),
            ("experimental-not-object.json", r#"{"experimental": []}"#),
            ("top-level-array.json", "[]"),
        ] {
            let path = dir.path().join(name);
            fs::write(&path, content).unwrap();
            let error = ensure_ask_plugin_configs_safe(&[ask_config_candidate(
                &path,
                OpenCodeConfigScope::Project,
            )])
            .expect_err("unverifiable config must fail closed");
            let text = format!("{error:#}");
            assert!(text.contains("cannot safely verify"), "{text}");
            assert!(text.contains(name), "{text}");
            assert!(text.contains("Build"), "{text}");
        }

        // A directory where a config document would be is skipped by OpenCode.
        let directory_path = dir.path().join("dir/opencode.json");
        fs::create_dir_all(&directory_path).unwrap();
        ensure_ask_plugin_configs_safe(&[ask_config_candidate(
            &directory_path,
            OpenCodeConfigScope::Project,
        )])
        .expect("directory config candidate is skipped");

        // Oversized regular files fail from metadata without reading content.
        let oversized = dir.path().join("oversized.json");
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&oversized)
            .unwrap();
        file.set_len(MAX_OPENCODE_CONFIG_BYTES + 1).unwrap();
        let error = ensure_ask_plugin_configs_safe(&[ask_config_candidate(
            &oversized,
            OpenCodeConfigScope::Global,
        )])
        .expect_err("oversized config must fail closed");
        let text = format!("{error:#}");
        assert!(text.contains("larger than"), "{text}");

        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt as _;

            // A symlink is rejected before any open/read, so its target is
            // never read even if it looks like a valid config or an auth file.
            let target = dir.path().join("symlink-target-secret.json");
            fs::write(
                &target,
                format!(
                    "{}{}",
                    "SENTINEL_SHOULD_NOT_APPEAR_",
                    json!({"policies": [rule("plugin.use", "*", "allow")]})
                ),
            )
            .unwrap();
            let link = dir.path().join("symlink-config.json");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let error = ensure_ask_plugin_configs_safe(&[ask_config_candidate(
                &link,
                OpenCodeConfigScope::Global,
            )])
            .expect_err("symlink config must fail closed without following it");
            let text = format!("{error:#}");
            assert!(text.contains("symbolic link"), "{text}");
            assert!(!text.contains("SENTINEL_SHOULD_NOT_APPEAR_"), "{text}");

            // A FIFO is rejected by metadata and never opened/blocked on.
            let fifo = dir.path().join("fifo-config.json");
            let fifo_c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
            let created = unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) };
            assert_eq!(
                created,
                0,
                "mkfifo failed: {}",
                std::io::Error::last_os_error()
            );
            let error = ensure_ask_plugin_configs_safe(&[ask_config_candidate(
                &fifo,
                OpenCodeConfigScope::Project,
            )])
            .expect_err("FIFO config must fail closed");
            let text = format!("{error:#}");
            assert!(text.contains("not a regular file"), "{text}");
        }
    }

    #[test]
    fn ask_config_candidates_cover_system_global_explicit_and_project_documents() {
        let dir = workspace();
        let base = dir.path();
        let ws = base.join("repo/sub/ws");
        fs::create_dir_all(&ws).unwrap();
        let global = base.join("global-opencode");
        let system = base.join("system-opencode");
        let explicit = base.join("explicit.json");
        let candidates = opencode_external_config_candidates_with(
            &ws,
            Some(&global),
            Some(&system),
            Some(&explicit),
        );
        let has = |path: &Path, scope: OpenCodeConfigScope| {
            candidates
                .iter()
                .any(|candidate| candidate.path == path && candidate.scope == scope)
        };
        for (path, scope) in [
            (system.join("opencode.json"), OpenCodeConfigScope::System),
            (system.join("opencode.jsonc"), OpenCodeConfigScope::System),
            (global.join("opencode.json"), OpenCodeConfigScope::Global),
            (global.join("opencode.jsonc"), OpenCodeConfigScope::Global),
            (explicit.clone(), OpenCodeConfigScope::Explicit),
            (ws.join("opencode.json"), OpenCodeConfigScope::Project),
            (ws.join("opencode.jsonc"), OpenCodeConfigScope::Project),
            (
                ws.join(".opencode/opencode.json"),
                OpenCodeConfigScope::Project,
            ),
            (
                ws.join(".opencode/opencode.jsonc"),
                OpenCodeConfigScope::Project,
            ),
            (
                base.join("repo/opencode.json"),
                OpenCodeConfigScope::Project,
            ),
            (
                base.join("repo/sub/.opencode/opencode.jsonc"),
                OpenCodeConfigScope::Project,
            ),
        ] {
            assert!(has(&path, scope), "missing candidate {}", path.display());
        }
        assert!(
            candidates.iter().all(|candidate| matches!(
                candidate.path.file_name().and_then(|name| name.to_str()),
                Some("opencode.json" | "opencode.jsonc") | Some("explicit.json")
            )),
            "only config documents should be inspected: {candidates:?}"
        );
        assert!(
            !candidates.iter().any(|candidate| {
                candidate.path.components().any(|component| {
                    component.as_os_str() == "data" || component.as_os_str() == "auth.json"
                })
            }),
            "auth/data paths must never be inspected: {candidates:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_project_plugin_allow_refuses_ask_before_preflight_or_run_dispatch_while_build_runs() {
        let dir = workspace();
        fs::create_dir_all(dir.path().join(".opencode")).unwrap();
        fs::write(
            dir.path().join(".opencode/opencode.json"),
            json!({"policies": [rule("plugin.use", "*", "allow")]}).to_string(),
        )
        .unwrap();
        let script = dir.path().join("fake-opencode-policy");
        let log = dir.path().join("policy-log.txt");
        let body = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = '--version' ]; then printf 'opencode v2.5.0\\n'; exit 0; fi\nif [ \"$1\" = 'debug' ]; then printf 'DISPATCHED_PREFLIGHT\\n' >> '{}'; exit 1; fi\nprintf 'DISPATCHED_RUN\\n' >> '{}'\nexit 0\n",
            log.display(),
            log.display(),
            log.display()
        );
        write_executable(&script, &body);

        let request = test_request(Access::Ask, &dir);
        let (ctx, _rx) = test_run_context();
        let error = run_with_mode_with_program(&request, &ctx, false, &script)
            .expect_err("unsafe project plugin.use allow must refuse Ask");
        let text = format!("{error:#}");
        assert!(
            text.contains("OpenCode Ask mode refuses to launch"),
            "{text}"
        );
        assert!(text.contains("plugin.use"), "{text}");
        assert!(text.contains("project/ancestor"), "{text}");
        let logged = fs::read_to_string(&log).unwrap_or_default();
        assert!(
            logged.lines().all(|line| line == "--version"),
            "Ask refusal must happen before preflight/run dispatch: {logged}"
        );
        assert!(!logged.contains("DISPATCHED"), "{logged}");

        // Build is not refused by the Ask-only plugin policy guard.
        let _ = fs::remove_file(&log);
        let build_request = test_request(Access::Build, &dir);
        let (build_ctx, _rx) = test_run_context();
        run_with_mode_with_program(&build_request, &build_ctx, false, &script)
            .expect("Build should still launch with the same project config");
        let logged = fs::read_to_string(&log).unwrap_or_default();
        assert!(logged.lines().any(|line| line == "--version"), "{logged}");
        assert!(
            logged
                .lines()
                .any(|line| line.starts_with("run ") && line.contains("--agent aero-build")),
            "Build did not dispatch its run: {logged}"
        );
        assert!(!logged.contains("debug"), "{logged}");
    }

    #[test]
    fn ask_command_uses_stdin_and_never_passes_dangerous_flags() {
        let dir = workspace();
        let mut request = test_request(Access::Ask, &dir);
        request.prompt =
            "Fix it\n--dangerously-skip-permissions --auto --file /etc/passwd; rm -rf /"
                .to_string();
        let prepared = prepare_run_in(&request, dir.path(), "opencode", None, &[]).unwrap();
        let args = args_of(&prepared.command);

        assert_eq!(
            args,
            vec![
                "run",
                "--standalone",
                "--format",
                "json",
                "--model",
                "fake/fake-1",
                "--agent",
                ASK_AGENT,
                "--title",
                SESSION_TITLE,
            ]
        );
        assert!(!args.iter().any(|arg| arg == "--auto"));
        assert!(!args.iter().any(|arg| arg.starts_with("--dangerously")));
        assert!(!args.iter().any(|arg| arg == "--yolo"));
        // No fragment of the prompt reaches argv: it is delivered on stdin.
        assert!(!args.iter().any(|arg| arg.contains("Fix it")));
        assert!(!args.iter().any(|arg| arg.contains("rm -rf")));
        assert_eq!(prepared.stdin, Some(request.prompt.as_bytes().to_vec()));
        assert_eq!(
            prepared.command.get_current_dir(),
            Some(dir.path().canonicalize().unwrap().as_path())
        );

        let config = collected_config(&prepared.command);
        assert!(config["agents"][ASK_AGENT].is_object());
        assert!(config["agents"][BUILD_AGENT].is_null());
        assert!(config["policies"].is_array());
        assert!(prepared._tempdir.is_none());
    }

    #[test]
    fn build_command_uses_auto_and_build_agent() {
        let dir = workspace();
        let request = test_request(Access::Build, &dir);
        let prepared = prepare_run_in(&request, dir.path(), "opencode", None, &[]).unwrap();
        let args = args_of(&prepared.command);

        assert_eq!(
            args,
            vec![
                "run",
                "--standalone",
                "--format",
                "json",
                "--model",
                "fake/fake-1",
                "--agent",
                BUILD_AGENT,
                "--title",
                SESSION_TITLE,
                "--auto",
            ]
        );
        assert!(
            !args
                .iter()
                .any(|arg| arg == "--dangerously-skip-permissions")
        );
        let config = collected_config(&prepared.command);
        assert!(config["agents"][BUILD_AGENT].is_object());
        assert!(config["agents"][ASK_AGENT].is_null());
        assert!(config.get("policies").is_none());
        assert_eq!(prepared.stdin, Some(request.prompt.into_bytes()));
    }

    #[test]
    fn prepare_run_accepts_variants_and_rejects_bad_model_ids() {
        let dir = workspace();
        for good in ["opencode-go/deepseek-v4.1-flash", "fake/fake-1#high"] {
            let mut request = test_request(Access::Ask, &dir);
            request.model.id = good.to_string();
            assert!(
                prepare_run_in(&request, dir.path(), "opencode", None, &[]).is_ok(),
                "{good}"
            );
        }
        for bad in [
            "",
            "no-slash",
            "provider/",
            "/model",
            "--model",
            "provider/model with space",
            "provider/model#",
            "provider/model#a#b",
        ] {
            let mut request = test_request(Access::Ask, &dir);
            request.model.id = bad.to_string();
            assert!(
                prepare_run_in(&request, dir.path(), "opencode", None, &[]).is_err(),
                "{bad}"
            );
        }
    }

    const PNG_BYTES: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, b'I', b'H', b'D', b'R',
    ];
    const JPEG_BYTES: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0, 16, b'J', b'F', b'I', b'F'];
    const WEBP_BYTES: &[u8] = &[
        b'R', b'I', b'F', b'F', 20, 0, 0, 0, b'W', b'E', b'B', b'P', b'V', b'P', b'8', b' ',
    ];

    fn file_args(args: &[String]) -> Vec<String> {
        args.windows(2)
            .filter(|pair| pair[0] == "--file")
            .map(|pair| pair[1].clone())
            .collect()
    }

    #[test]
    fn prepare_run_writes_secure_temp_images_with_correct_extensions() {
        let dir = workspace();
        let mut request = test_request(Access::Ask, &dir);
        request.images = vec![
            Attachment {
                name: "diagram.png".to_string(),
                mime: "image/png".to_string(),
                bytes: PNG_BYTES.to_vec(),
            },
            Attachment {
                // Mislabelled bytes: the magic bytes win so the extension is right.
                name: "photo.png".to_string(),
                mime: "image/png".to_string(),
                bytes: JPEG_BYTES.to_vec(),
            },
            Attachment {
                // Hostile name is sanitized and stays inside the temp directory.
                name: "../../evil.webp".to_string(),
                mime: "image/webp".to_string(),
                bytes: WEBP_BYTES.to_vec(),
            },
        ];

        let prepared = prepare_run_in(&request, dir.path(), "opencode", None, &[]).unwrap();
        let args = args_of(&prepared.command);
        let files = file_args(&args);
        assert_eq!(files.len(), 3);
        for (index, file) in files.iter().enumerate() {
            let position = args.len() - 6 + index * 2;
            assert_eq!(args[position], "--file");
            assert_eq!(&args[position + 1], file);
        }

        let root = PathBuf::from(&files[0])
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let names: Vec<&str> = files
            .iter()
            .map(|path| Path::new(path).file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(names, vec!["diagram.png", "photo.jpg", "evil.webp"]);
        for (path, expected) in files.iter().zip([PNG_BYTES, JPEG_BYTES, WEBP_BYTES]) {
            let path = Path::new(path);
            assert!(path.starts_with(&root));
            #[cfg(unix)]
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(fs::read(path).unwrap(), expected);
        }

        // Dropping the prepared run removes every temporary attachment.
        drop(prepared);
        for path in &files {
            assert!(!Path::new(path).exists(), "{path} should have been removed");
        }
        assert!(!root.exists());
    }

    #[test]
    fn prepare_run_keeps_duplicate_attachment_names_separate() {
        let dir = workspace();
        let mut request = test_request(Access::Build, &dir);
        request.images = vec![
            Attachment {
                name: "shot.png".to_string(),
                mime: "image/png".to_string(),
                bytes: PNG_BYTES.to_vec(),
            },
            Attachment {
                name: "shot.png".to_string(),
                mime: "image/png".to_string(),
                bytes: [PNG_BYTES, &[7]].concat(),
            },
        ];
        let prepared = prepare_run_in(&request, dir.path(), "opencode", None, &[]).unwrap();
        let files = file_args(&args_of(&prepared.command));
        assert_eq!(files.len(), 2);
        assert_ne!(files[0], files[1]);
        assert_eq!(
            Path::new(&files[0]).file_name().unwrap(),
            Path::new(&files[1]).file_name().unwrap()
        );
        assert_eq!(fs::read(&files[0]).unwrap(), PNG_BYTES);
        assert_eq!(fs::read(&files[1]).unwrap(), [PNG_BYTES, &[7]].concat());
        // `--file` pairs must be the final arguments after --auto.
        let args = args_of(&prepared.command);
        assert_eq!(args[args.len() - 4], "--file");
        assert_eq!(args[args.len() - 3], files[0]);
        assert_eq!(args[args.len() - 2], "--file");
        assert_eq!(args[args.len() - 1], files[1]);
    }

    #[test]
    fn prepare_run_stages_reserved_windows_device_names_with_safe_prefix() {
        let dir = workspace();
        let mut request = test_request(Access::Ask, &dir);
        request.images = vec![
            Attachment {
                name: "CON.png".to_string(),
                mime: "image/png".to_string(),
                bytes: PNG_BYTES.to_vec(),
            },
            Attachment {
                name: "nul.jpg".to_string(),
                mime: "image/png".to_string(),
                bytes: PNG_BYTES.to_vec(),
            },
        ];
        let prepared = prepare_run_in(&request, dir.path(), "opencode", None, &[]).unwrap();
        let files = file_args(&args_of(&prepared.command));
        assert_eq!(files.len(), 2);
        assert_eq!(
            Path::new(&files[0]).file_name().unwrap(),
            std::ffi::OsStr::new("image_CON.png")
        );
        assert_eq!(
            Path::new(&files[1]).file_name().unwrap(),
            std::ffi::OsStr::new("image_nul.png")
        );
    }

    #[test]
    fn prepare_images_rejects_empty_oversized_and_unknown_payloads() {
        let empty = vec![Attachment {
            name: "empty.png".to_string(),
            mime: "image/png".to_string(),
            bytes: Vec::new(),
        }];
        assert!(format!("{:#}", prepare_images(&empty).err().unwrap()).contains("is empty"));

        let huge = vec![Attachment {
            name: "huge.png".to_string(),
            mime: "image/png".to_string(),
            bytes: vec![0u8; MAX_ATTACHMENT_BYTES + 1],
        }];
        let err = prepare_images(&huge).err().unwrap();
        assert!(format!("{err:#}").contains("10 MiB"), "{err:#}");
        drop(huge);

        let unsupported = vec![Attachment {
            name: "doc.pdf".to_string(),
            mime: "application/pdf".to_string(),
            bytes: b"%PDF-1.7".to_vec(),
        }];
        let err = prepare_images(&unsupported).err().unwrap();
        assert!(format!("{err:#}").contains("unsupported type"), "{err:#}");
    }

    #[test]
    fn attachment_stems_are_sanitized_and_never_escape() {
        assert_eq!(sanitize_attachment_stem("diagram.png"), "diagram");
        assert_eq!(sanitize_attachment_stem("my photo (1).jpeg"), "my_photo__1");
        assert_eq!(sanitize_attachment_stem("../../evil.sh"), "evil");
        assert_eq!(sanitize_attachment_stem("..\\..\\evil.png"), "evil");
        assert_eq!(sanitize_attachment_stem(".hidden"), "hidden");
        assert_eq!(sanitize_attachment_stem("..."), "image");
        assert_eq!(sanitize_attachment_stem(""), "image");
        assert_eq!(sanitize_attachment_stem(&"a".repeat(300)).len(), 80);
        assert!(!sanitize_attachment_stem("a/b\\c\0d.png").contains(['/', '\\', '\0']));
        for (input, expected) in [
            ("CON.png", "image_CON"),
            ("prn.jpg", "image_prn"),
            ("Aux.webp", "image_Aux"),
            ("nul", "image_nul"),
            ("COM1.png", "image_COM1"),
            ("lpt9.foo.png", "image_lpt9.foo"),
            ("CON.tar.gz", "image_CON.tar"),
        ] {
            let stem = sanitize_attachment_stem(input);
            assert_eq!(stem, expected);
            assert!(!is_reserved_windows_device_name(&stem), "{stem}");
        }
        assert_eq!(sanitize_attachment_stem("COM10.png"), "COM10");
        assert_eq!(sanitize_attachment_stem("console.png"), "console");
    }

    #[test]
    fn parses_realistic_event_stream_into_ui_events() {
        let step_start = json!({
            "type": "step_start",
            "timestamp": 1797393334425u64,
            "sessionID": "ses_test",
            "part": {
                "id": "prt_step",
                "sessionID": "ses_test",
                "messageID": "msg_test",
                "type": "step-start"
            }
        })
        .to_string();
        let step_finish = json!({
            "type": "step_finish",
            "timestamp": 1797393334999u64,
            "sessionID": "ses_test",
            "part": {
                "id": "prt_finish",
                "sessionID": "ses_test",
                "messageID": "msg_test",
                "type": "step-finish",
                "reason": "stop",
                "cost": 0,
                "tokens": {"input": 10, "output": 3, "reasoning": 0, "cache": {"read": 0, "write": 0}}
            }
        })
        .to_string();
        let retry = json!({
            "type": "retry",
            "timestamp": 1797393334500u64,
            "sessionID": "ses_test",
            "messageID": "msg_test",
            "attempt": 2,
            "nextRetryAt": 1797393336500u64,
            "error": {"type": "provider.internal", "message": "rate\nlimited", "status": 429}
        })
        .to_string();
        let background = json!({
            "type": "background_wait",
            "timestamp": 1797393334500u64,
            "sessionID": "ses_test",
            "jobs": [
                {"id": "job_1", "kind": "shell", "title": "dev server"},
                {"id": "job_2", "kind": "subagent", "title": "review"}
            ]
        })
        .to_string();
        let delta1 = text_event("prt_text_1", "Hello");
        let delta2 = text_event("prt_text_1", " world");
        let duplicate_snapshot = text_event("prt_text_1", "Hello world");
        let grown_snapshot = text_event("prt_text_1", "Hello world!");
        let second_part = text_event("prt_text_2", "Second paragraph");

        let read_done = tool_event(
            "call_read",
            "read",
            "completed",
            json!({"path": "src/main.rs"}),
            Some("Read file src/main.rs, lines 1-1\n1: fn main() {}"),
            None,
        );
        let read_done_duplicate = read_done.clone();
        let shell_denied = tool_event(
            "call_shell",
            "shell",
            "error",
            json!({"command": "touch   ask-shell-created.txt", "description": "create"}),
            None,
            Some(json!("Permission denied: shell")),
        );
        let shell_denied_object = tool_event(
            "call_shell_2",
            "shell",
            "error",
            json!({"command": "ls"}),
            None,
            Some(json!({"type": "unknown", "message": "No tool named \"shell\""})),
        );
        let unknown_event = json!({"type": "session.future.event", "data": {"x": 1}}).to_string();

        let lines = [
            step_start.as_str(),
            retry.as_str(),
            delta1.as_str(),
            background.as_str(),
            delta2.as_str(),
            duplicate_snapshot.as_str(),
            grown_snapshot.as_str(),
            "not json at all",
            "",
            unknown_event.as_str(),
            read_done.as_str(),
            read_done_duplicate.as_str(),
            shell_denied.as_str(),
            shell_denied_object.as_str(),
            second_part.as_str(),
            step_finish.as_str(),
        ];
        let (parser, events) = capture_events(&lines);
        assert!(parser.fatal_error().is_none());
        assert_eq!(
            events,
            vec![
                Event::Status("Retrying (attempt 2): rate limited".to_string()),
                Event::Text("Hello".to_string()),
                Event::Status("Waiting for 2 background jobs: dev server, review".to_string()),
                Event::Text(" world".to_string()),
                Event::Text("!".to_string()),
                Event::Tool("read: src/main.rs".to_string()),
                Event::Tool(
                    "shell failed (touch ask-shell-created.txt): Permission denied: shell"
                        .to_string()
                ),
                Event::Tool("shell failed (ls): No tool named \"shell\"".to_string()),
                Event::Text("Second paragraph".to_string()),
            ]
        );
    }

    #[test]
    fn error_event_is_fatal_even_with_no_exit_failure() {
        let error_line = json!({
            "type": "error",
            "timestamp": 1797393382399u64,
            "sessionID": "ses_test",
            "error": {"type": "provider.auth", "message": "fake invalid key", "status": 401}
        })
        .to_string();
        let mut parser = StreamParser::default();
        let mut events = Vec::new();
        parser.handle_line(&error_line, &mut |event| events.push(event));
        parser.handle_line(&text_event("prt_late", "should be ignored"), &mut |event| {
            events.push(event)
        });
        assert!(events.is_empty());
        assert_eq!(parser.fatal_error(), Some("fake invalid key"));

        // The failure wins over an Ok(()) from the process stream (exit 0).
        let err = finish_run(&parser, Ok(()), false).unwrap_err();
        assert_eq!(err.to_string(), "fake invalid key");

        // When the CLI also exited non-zero, keep both the error and exit info.
        let err = finish_run(
            &parser,
            Err(anyhow!("`opencode` failed with exit code 1")),
            false,
        )
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("fake invalid key"), "{text}");
        assert!(text.contains("exit code 1"), "{text}");

        // Cancellation is reported as cancellation, not as a provider error.
        let err = finish_run(&parser, Err(anyhow!("killed")), true).unwrap_err();
        assert_eq!(err.to_string(), "Cancelled");
    }

    #[test]
    fn success_and_plain_stream_failures_are_handled() {
        let parser = StreamParser::default();
        assert!(finish_run(&parser, Ok(()), false).is_ok());
        let err = finish_run(&parser, Err(anyhow!("spawn failed")), false).unwrap_err();
        assert!(err.to_string().contains("spawn failed"));
    }

    #[test]
    fn session_failure_event_shapes_are_detected() {
        let (parser, events) = capture_events(&[&json!({
            "type": "session.step.failed",
            "data": {"error": {"type": "provider.internal", "message": "upstream exploded"}}
        })
        .to_string()]);
        assert!(events.is_empty());
        assert_eq!(parser.fatal_error(), Some("upstream exploded"));

        let (parser, _) = capture_events(&[&json!({
            "type": "session.execution.failed",
            "data": {"error": {"message": "session died"}}
        })
        .to_string()]);
        assert_eq!(parser.fatal_error(), Some("session died"));

        let (parser, _) = capture_events(&[&json!({
            "type": "session.execution.interrupted",
            "data": {"reason": "user"}
        })
        .to_string()]);
        assert_eq!(
            parser.fatal_error(),
            Some("OpenCode session interrupted: user")
        );

        let (parser, _) = capture_events(&[&json!({"type": "error", "error": {}}).to_string()]);
        assert_eq!(parser.fatal_error(), Some("OpenCode reported an error."));
    }

    #[test]
    fn legacy_text_snapshots_and_tool_events_are_supported() {
        let lines = [
            json!({"type": "text", "text": "Hello"}).to_string(),
            json!({"type": "text", "text": "Hello"}).to_string(),
            json!({"type": "text", "text": "Hello world"}).to_string(),
            json!({
                "type": "tool",
                "part": {
                    "type": "tool",
                    "id": "call_legacy",
                    "tool": "edit",
                    "state": {"status": "completed", "input": {"filePath": "src/lib.rs"}}
                }
            })
            .to_string(),
            json!({
                "type": "tool_use",
                "part": {
                    "type": "tool",
                    "id": "call_running",
                    "tool": "shell",
                    "state": {"status": "running", "input": {"command": "cargo test"}}
                }
            })
            .to_string(),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let (parser, events) = capture_events(&refs);
        assert!(parser.fatal_error().is_none());
        assert_eq!(
            events,
            vec![
                Event::Text("Hello".to_string()),
                Event::Text(" world".to_string()),
                Event::Tool("edit: src/lib.rs".to_string()),
            ]
        );
    }

    #[test]
    fn proposal_config_is_tool_free_independent_of_ask_and_build() {
        let config = build_proposal_config();
        let agent = &config["agents"][PROPOSAL_AGENT];
        assert_eq!(agent["mode"], json!("primary"));
        assert_eq!(agent["system"], json!(PROPOSAL_SYSTEM_PROMPT));
        assert_eq!(
            agent["permissions"],
            json!([rule("*", "*", "deny")]),
            "proposal agent must deny every permission"
        );
        assert!(!serde_json::to_string(agent).unwrap().contains("aero-ask"));
        assert!(!serde_json::to_string(agent).unwrap().contains("aero-build"));
        let policies = config["policies"].as_array().unwrap();
        assert!(policies.contains(&rule("tool.use", "*", "deny")));
        assert!(policies.contains(&rule("mcp.use", "*", "deny")));
        assert!(policies.contains(&rule("skill.use", "*", "deny")));
        assert!(policies.contains(&rule("plugin.use", "*", "deny")));
        assert_eq!(config["instructions"], json!([]));
        assert_eq!(config["share"], json!("disabled"));
        // Proposal config is never the Ask or Build config.
        let ask = build_run_config(Access::Ask, None, &[]);
        let build = build_run_config(Access::Build, None, &[]);
        assert_ne!(config, ask);
        assert_ne!(config, build);
    }

    #[test]
    fn proposal_command_isolates_home_config_and_never_uses_auto() {
        let dir = workspace();
        for access in [Access::Ask, Access::Build] {
            let mut request = test_request(access, &dir);
            request.prompt = "proposal prompt".to_string();
            let prepared =
                prepare_proposal_run_with_program(&request, Path::new("opencode")).unwrap();
            let args = args_of(&prepared.command);
            assert_eq!(
                &args[0..8],
                [
                    "run",
                    "--standalone",
                    "--format",
                    "json",
                    "--model",
                    "fake/fake-1",
                    "--agent",
                    "aero-proposal",
                ]
            );
            assert!(args.contains(&"--title".to_string()));
            assert_eq!(arg_after(&args, "--title"), Some("aero"));
            assert!(!args.iter().any(|arg| arg == "--auto"));
            assert_eq!(prepared.stdin, Some(b"proposal prompt".to_vec()));
            let config_dir = env_of(&prepared.command, CONFIG_DIR_ENV)
                .expect("OPENCODE_CONFIG_DIR must isolate global config");
            assert!(
                std::path::Path::new(&config_dir).is_dir(),
                "isolated config dir must exist: {config_dir}"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = fs::metadata(&config_dir).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o700, "config dir must be created atomically 0700");
            }
            assert_eq!(
                env_of(&prepared.command, "OPENCODE_CONFIG_PROJECT_DISABLE").as_deref(),
                Some("1")
            );
            assert_eq!(
                env_of(&prepared.command, "OPENCODE_DISABLE_PROJECT_CONFIG").as_deref(),
                Some("1")
            );
            assert_eq!(
                env_of(&prepared.command, "OPENCODE_DISABLE_CLAUDE_CODE").as_deref(),
                Some("1")
            );
            assert_eq!(
                env_of(&prepared.command, "OPENCODE_DISABLE_CLAUDE_CODE_PROMPT").as_deref(),
                Some("1")
            );
            assert_eq!(
                env_of(&prepared.command, "OPENCODE_DISABLE_CLAUDE_CODE_SKILLS").as_deref(),
                Some("1")
            );
            let raw =
                env_of(&prepared.command, CONFIG_CONTENT_ENV).expect("proposal config content");
            let config: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(
                config["agents"][PROPOSAL_AGENT]["system"],
                json!(PROPOSAL_SYSTEM_PROMPT)
            );
            assert_eq!(
                config["agents"][PROPOSAL_AGENT]["permissions"],
                json!([rule("*", "*", "deny")])
            );
            // Explicit OPENCODE_CONFIG is cleared for the child.
            assert!(
                prepared
                    .command
                    .get_envs()
                    .any(|(key, value)| { key == "OPENCODE_CONFIG" && value.is_none() })
            );
        }
    }

    #[test]
    fn proposal_parser_rejects_tool_events_and_never_emits_tool_events() {
        let lines = [json!({
            "type": "tool_use",
            "part": {
                "type": "tool",
                "id": "call_1",
                "tool": "shell",
                "state": {"status": "running", "input": {"command": "echo hi"}}
            }
        })
        .to_string()];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let mut proposal_parser = StreamParser::proposal();
        let mut emitted = Vec::new();
        for line in &refs {
            proposal_parser.handle_line(line, &mut |event| emitted.push(event));
        }
        assert!(
            emitted.is_empty(),
            "tool must not surface as an event: {emitted:?}"
        );
        assert_eq!(proposal_parser.proposal_tool_violation(), Some("shell"));
        let error = proposal_parser.fatal_error().unwrap();
        assert!(error.contains("structurally tool-free"), "{error}");
        assert!(error.contains("shell"), "{error}");

        // The ordinary parser keeps surfacing tool activity for Ask/Build.
        let (ordinary, ordinary_events) = capture_events(&refs);
        assert!(ordinary.fatal_error().is_none());
        assert_eq!(ordinary_events, Vec::<Event>::new());
    }

    #[test]
    fn tool_detail_handles_multiline_and_truncates() {
        let long = "x".repeat(500);
        let detail = tool_detail("shell", &json!({"command": format!("echo\n  {long}")})).unwrap();
        assert!(detail.starts_with("echo xxxx"));
        assert!(detail.ends_with("..."));
        assert!(detail.chars().count() <= MAX_TOOL_DETAIL_CHARS + 3);
        assert_eq!(
            tool_detail(
                "subagent",
                &json!({"description": "Inspect parser", "agent": "explore"})
            ),
            Some("Inspect parser".to_string())
        );
        assert_eq!(
            tool_detail("webfetch", &json!({"url": "https://example.com"})),
            Some("https://example.com".to_string())
        );
        assert_eq!(
            tool_detail("grep", &json!({"pattern": "fn main"})),
            Some("fn main".to_string())
        );
        assert_eq!(tool_detail("read", &json!({"path": null})), None);
        assert_eq!(tool_detail("read", &Value::Null), None);
    }

    fn streaming_text_event(id: &str, chunk: &str) -> String {
        json!({
            "type": "text",
            "timestamp": 1797393334500u64,
            "sessionID": "ses_test",
            "part": {
                "id": id,
                "sessionID": "ses_test",
                "messageID": "msg_test",
                "type": "text",
                "text": chunk,
                "time": {"start": 1797393334500u64}
            }
        })
        .to_string()
    }

    #[test]
    fn incremental_deltas_with_repeated_same_text_are_not_snapshot_deduplicated() {
        let lines = [
            streaming_text_event("prt_repeat", "ha"),
            streaming_text_event("prt_repeat", "ha"),
            streaming_text_event("prt_repeat", "ha"),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let (_, events) = capture_events(&refs);
        assert_eq!(
            events,
            vec![
                Event::Text("ha".to_string()),
                Event::Text("ha".to_string()),
                Event::Text("ha".to_string()),
            ]
        );
        assert_eq!(
            events
                .iter()
                .filter_map(|event| match event {
                    Event::Text(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>(),
            "hahaha"
        );
    }

    #[test]
    fn snapshots_deduplicate_and_grow_and_streaming_then_final_snapshot_dedups() {
        // Repeated full snapshots (with time.end) emit once; growing snapshots
        // emit only the suffix.
        let snapshot = |text: &str| text_event("prt_snap", text);
        let lines = [
            snapshot("Same"),
            snapshot("Same"),
            snapshot("Same!"),
            snapshot("Same!"),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let (mut parser, events) = capture_events(&refs);
        assert_eq!(
            events,
            vec![
                Event::Text("Same".to_string()),
                Event::Text("!".to_string()),
            ]
        );
        parser.text_parts.clear();

        // Streaming v2.5 deltas followed by a finalized full snapshot replay
        // must not duplicate the cumulative text.
        let delta_a = streaming_text_event("prt_mix", "Hello");
        let delta_b = streaming_text_event("prt_mix", " world");
        let final_snapshot = text_event("prt_mix", "Hello world");
        let grown_snapshot = text_event("prt_mix", "Hello world!");
        let lines = [
            delta_a.as_str(),
            delta_b.as_str(),
            final_snapshot.as_str(),
            grown_snapshot.as_str(),
        ];
        let (_, events) = capture_events(&lines);
        assert_eq!(
            events
                .iter()
                .filter_map(|event| match event {
                    Event::Text(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>(),
            "Hello world!"
        );
        assert_eq!(
            events,
            vec![
                Event::Text("Hello".to_string()),
                Event::Text(" world".to_string()),
                Event::Text("!".to_string()),
            ]
        );

        // Explicit delta metadata works even when the event has no time.end.
        let explicit = json!({
            "type": "text",
            "mode": "delta",
            "part": {"id": "prt_explicit", "type": "text", "text": "ha"}
        })
        .to_string();
        let (_, events) =
            capture_events(&[explicit.as_str(), explicit.as_str(), explicit.as_str()]);
        assert_eq!(
            events
                .iter()
                .filter_map(|event| match event {
                    Event::Text(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>(),
            "hahaha"
        );
    }

    #[test]
    fn parser_history_is_bounded_and_cleared_on_step_finish() {
        let mut parser = StreamParser::default();
        for index in 0..(MAX_TEXT_PART_IDS + 30) {
            let line = streaming_text_event(&format!("prt_{index}"), "x");
            parser.handle_line(&line, &mut |_| {});
        }
        assert!(parser.text_parts.entries.len() <= MAX_TEXT_PART_IDS);
        assert!(parser.text_parts.bytes <= MAX_TEXT_HISTORY_BYTES);
        let charged: usize = parser
            .text_parts
            .entries
            .iter()
            .map(|(key, value)| key.len() * 2 + value.len())
            .sum();
        assert_eq!(
            parser.text_parts.bytes, charged,
            "history bytes must charge both retained key copies"
        );

        let step_finish = json!({
            "type": "step_finish",
            "part": {"id": "prt_finish", "type": "step-finish", "reason": "stop"}
        })
        .to_string();
        parser.handle_line(&step_finish, &mut |_| {});
        assert!(parser.text_parts.entries.is_empty());
        assert_eq!(parser.text_parts.bytes, 0);
        assert!(parser.text_parts.order.is_empty());

        // Tool dedup keys are bounded too.
        for index in 0..(MAX_EMITTED_TOOL_KEYS + 25) {
            let event = tool_event(
                &format!("call_{index}"),
                "read",
                "completed",
                json!({"path": format!("src/{index}.rs")}),
                None,
                None,
            );
            parser.handle_line(&event, &mut |_| {});
        }
        assert!(parser.emitted_tools.seen.len() <= MAX_EMITTED_TOOL_KEYS);
        assert!(parser.emitted_tools.order.len() <= MAX_EMITTED_TOOL_KEYS);
        let tool_bytes: usize = parser
            .emitted_tools
            .seen
            .iter()
            .map(|key| key.len() * 2)
            .sum();
        assert_eq!(parser.emitted_tools.bytes, tool_bytes);
        assert!(parser.emitted_tools.bytes <= MAX_DEDUP_KEY_BYTES);
    }

    #[test]
    fn text_part_ids_are_byte_charged_and_distinct_long_ids_never_alias() {
        let mut parser = StreamParser::default();
        let prefix = "p".repeat(32 * 1024);
        for index in 0..(MAX_TEXT_PART_IDS + 32) {
            let id = format!("{prefix}-{index}");
            parser.handle_line(&streaming_text_event(&id, "x"), &mut |_| {});
        }
        assert!(parser.text_parts.entries.len() <= MAX_TEXT_PART_IDS);
        assert!(parser.text_parts.bytes <= MAX_TEXT_HISTORY_BYTES);
        let charged: usize = parser
            .text_parts
            .entries
            .iter()
            .map(|(key, value)| key.len() * 2 + value.len())
            .sum();
        assert_eq!(parser.text_parts.bytes, charged);
        assert_eq!(
            parser.text_parts.order.len(),
            parser.text_parts.entries.len()
        );
        assert!(
            parser
                .text_parts
                .order
                .iter()
                .all(|key| parser.text_parts.entries.contains_key(key))
        );

        // An id too long to retain is dropped from history rather than
        // truncated/hashed onto another id.
        parser.text_parts.clear();
        let oversized = "h".repeat(MAX_TEXT_HISTORY_BYTES / 2 + 1);
        parser.text_parts.append(&oversized, "x");
        assert!(parser.text_parts.entries.is_empty());
        assert_eq!(parser.text_parts.bytes, 0);
        assert!(parser.text_parts.order.is_empty());

        // Two distinct long ids sharing a huge prefix remain distinct, while
        // repeated snapshots of the same retained long id still deduplicate.
        let id_a = format!("{}a", "z".repeat(16 * 1024));
        let id_b = format!("{}b", "z".repeat(16 * 1024));
        let snapshot_a = text_event(&id_a, "Same");
        let snapshot_b = text_event(&id_b, "Same");
        let (parser, events) = capture_events(&[
            snapshot_a.as_str(),
            snapshot_b.as_str(),
            snapshot_a.as_str(),
        ]);
        assert_eq!(
            events
                .iter()
                .filter_map(|event| match event {
                    Event::Text(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            vec!["Same", "Same"]
        );
        assert!(parser.text_parts.entries.contains_key(&id_a));
        assert!(parser.text_parts.entries.contains_key(&id_b));
        assert_eq!(
            parser
                .text_parts
                .order
                .iter()
                .filter(|key| *key == &id_a || *key == &id_b)
                .count(),
            2
        );
    }

    #[test]
    fn many_delta_chunks_preserve_all_text_within_history_budget() {
        const COUNT: usize = 16_384;
        const CHUNK_BYTES: usize = 64;
        let chunks: Vec<String> = (0..COUNT).map(|index| format!("{index:064}")).collect();
        let events: Vec<Value> = chunks
            .iter()
            .map(|chunk| {
                serde_json::from_str::<Value>(&streaming_text_event("prt_many", chunk))
                    .expect("valid event")
            })
            .collect();
        let mut parser = StreamParser::default();
        let mut emitted = String::new();
        let mut emitted_events = 0usize;
        for event in &events {
            parser.handle_text(event, &mut |event| {
                if let Event::Text(text) = event {
                    emitted.push_str(text.as_str());
                    emitted_events += 1;
                }
            });
        }
        let expected = chunks.concat();
        assert_eq!(emitted, expected);
        assert_eq!(emitted_events, COUNT);
        assert_eq!(emitted.len(), COUNT * CHUNK_BYTES);
        assert_eq!(parser.text_parts.entries.len(), 1);
        assert_eq!(parser.text_parts.get("prt_many"), Some(expected.as_str()));
        // Deterministic bounded storage: one in-place string plus both exact
        // key copies, with no per-delta prefix copies retained.
        assert_eq!(
            parser.text_parts.bytes,
            "prt_many".len() * 2 + COUNT * CHUNK_BYTES
        );
        assert_eq!(
            parser.text_parts.bytes,
            emitted.len() + "prt_many".len() * 2
        );
    }

    #[test]
    #[ignore = "opt-in streaming parser timing benchmark; not a correctness gate"]
    fn benchmark_16384_by_64_byte_deltas() {
        const COUNT: usize = 16_384;
        const CHUNK_BYTES: usize = 64;
        let chunks: Vec<String> = (0..COUNT).map(|index| format!("{index:064}")).collect();
        let events: Vec<Value> = chunks
            .iter()
            .map(|chunk| {
                serde_json::from_str::<Value>(&streaming_text_event("prt_timed", chunk))
                    .expect("valid event")
            })
            .collect();
        let mut parser = StreamParser::default();
        let mut total = 0usize;
        let started = std::time::Instant::now();
        for event in &events {
            parser.handle_text(event, &mut |event| {
                if let Event::Text(text) = event {
                    total += text.len();
                }
            });
        }
        assert_eq!(total, COUNT * CHUNK_BYTES);
        assert_eq!(
            parser.text_parts.get("prt_timed").map(str::len),
            Some(COUNT * CHUNK_BYTES)
        );
        eprintln!(
            "opencode {COUNT} x {CHUNK_BYTES}-byte delta parse: {:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancelling_discovery_refresh_kills_sleeping_cli_and_prevents_late_launch() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = workspace();
        let started = dir.path().join("started");
        let survived = dir.path().join("survived");
        let launches = dir.path().join("launches");
        let script = dir.path().join("fake-opencode-sleep");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf 'x' >> '{}'\nprintf started > '{}'\n(sleep 0.7; printf alive > '{}') &\nwait\n",
                launches.display(),
                started.display(),
                survived.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let cancel = CancellationHandle::new();
        let worker_cancel = cancel.clone();
        let worker_script = script.clone();
        let handle =
            thread::spawn(move || discover_with_path_cancel(&worker_script, Some(&worker_cancel)));
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline && !started.exists() {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(started.exists(), "sleeping fake CLI did not start");

        let cancel_at = std::time::Instant::now();
        cancel.cancel();
        let error = handle
            .join()
            .expect("discovery worker panicked")
            .expect_err("cancelled discovery must fail");
        let text = format!("{error:#}");
        assert!(
            text.to_ascii_lowercase().contains("cancel"),
            "unexpected cancellation error: {text}"
        );
        assert!(
            cancel_at.elapsed() < Duration::from_secs(2),
            "discovery cancellation took too long: {:?}",
            cancel_at.elapsed()
        );
        thread::sleep(Duration::from_millis(800));
        assert!(
            !survived.exists(),
            "discovery CLI process tree survived cancel"
        );

        let launches_before = fs::read_to_string(&launches).unwrap_or_default();
        let error = discover_with_path_cancel(&script, Some(&cancel))
            .expect_err("cancelled handle must refuse a late launch");
        assert!(
            format!("{error:#}").to_ascii_lowercase().contains("cancel"),
            "{error:#}"
        );
        let launches_after = fs::read_to_string(&launches).unwrap_or_default();
        assert_eq!(
            launches_before, launches_after,
            "cancelled discovery launched a late CLI process"
        );
    }

    #[cfg(unix)]
    #[test]
    fn shutting_down_repeated_refreshes_removes_all_sleeping_helpers() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = workspace();
        let script = dir.path().join("fake-opencode-repeat");
        let launched = dir.path().join("launched");
        let survived_dir = dir.path().join("survived");
        fs::create_dir_all(&survived_dir).unwrap();
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$$\" >> '{}'\n(sleep 0.8; printf alive > '{}'/\"$$\") &\nwait\n",
                launched.display(),
                survived_dir.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let mut handles = Vec::new();
        for _ in 0..3 {
            let cancel = CancellationHandle::new();
            let worker_cancel = cancel.clone();
            let worker_script = script.clone();
            handles.push((
                cancel,
                thread::spawn(move || {
                    discover_with_path_cancel(&worker_script, Some(&worker_cancel))
                }),
            ));
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            let count = fs::read_to_string(&launched)
                .map(|text| text.lines().count())
                .unwrap_or(0);
            if count == 3 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let launched_count = fs::read_to_string(&launched)
            .map(|text| text.lines().count())
            .unwrap_or(0);
        assert_eq!(launched_count, 3, "not all sleeping fake CLIs started");

        for (cancel, _) in &handles {
            cancel.cancel();
        }
        for (_, handle) in handles {
            assert!(handle.join().expect("worker panicked").is_err());
        }
        thread::sleep(Duration::from_millis(1000));
        let leftovers: Vec<_> = fs::read_dir(&survived_dir).unwrap().collect();
        assert!(
            leftovers.is_empty(),
            "killed discovery helpers left surviving child processes: {leftovers:?}"
        );
    }

    /// Repeatable opt-in regression against the real installed OpenCode CLI
    /// (v2.5.0), driven only through an isolated cleared environment and an
    /// in-test loopback OpenAI-compatible mock. Run explicitly:
    ///
    /// `AERO_OPENCODE_E2E=1 cargo test --locked -j4 --lib agent::opencode::tests::real_cli_e2e::real_opencode_isolated_policy_regression -- --ignored --nocapture`
    #[cfg(unix)]
    mod real_cli_e2e {
        use super::super::*;
        use super::args_of;
        use std::collections::{BTreeMap, VecDeque};
        use std::io::Read;
        use std::net::{TcpListener, TcpStream};
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Command, Stdio};
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        use std::thread::{self, JoinHandle};
        use std::time::Duration;
        use tempfile::{Builder as TempBuilder, TempDir};

        const OPT_IN_ENV: &str = "AERO_OPENCODE_E2E";
        const INNER_ENV: &str = "AERO_OPENCODE_E2E_INNER";
        const INNER_ROOT_ENV: &str = "AERO_OPENCODE_E2E_ROOT";
        const SYNTHETIC_KEY: &str = "synthetic-aero-e2e-key";

        #[derive(Clone)]
        enum MockReply {
            Text(String),
            Tool { name: String, args: Value },
        }

        fn text(reply: &str) -> MockReply {
            MockReply::Text(reply.to_string())
        }

        fn tool(name: &str, args: Value) -> MockReply {
            MockReply::Tool {
                name: name.to_string(),
                args,
            }
        }

        struct RequestRecord {
            method: String,
            path: String,
            headers: HashMap<String, String>,
            body: Option<Value>,
        }

        struct LoopbackModel {
            base_url: String,
            requests: Arc<Mutex<Vec<RequestRecord>>>,
            replies: Arc<Mutex<VecDeque<MockReply>>>,
            stop: Arc<AtomicBool>,
            join: Option<JoinHandle<()>>,
        }

        impl LoopbackModel {
            fn start(replies: Vec<MockReply>) -> Self {
                Self::start_with_delay(replies, Duration::ZERO)
            }

            fn start_with_delay(replies: Vec<MockReply>, response_delay: Duration) -> Self {
                let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback mock");
                listener
                    .set_nonblocking(true)
                    .expect("nonblocking listener");
                let addr = listener.local_addr().expect("loopback address");
                let requests = Arc::new(Mutex::new(Vec::new()));
                let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
                let stop = Arc::new(AtomicBool::new(false));
                let counter = Arc::new(AtomicUsize::new(0));
                let thread_requests = Arc::clone(&requests);
                let thread_replies = Arc::clone(&replies);
                let thread_stop = Arc::clone(&stop);
                let join = thread::spawn(move || {
                    while !thread_stop.load(Ordering::Relaxed) {
                        match listener.accept() {
                            Ok((mut stream, _)) => {
                                let _ = handle_http(
                                    &mut stream,
                                    &thread_requests,
                                    &thread_replies,
                                    &counter,
                                    response_delay,
                                );
                            }
                            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(2));
                            }
                            Err(_) => break,
                        }
                    }
                });
                Self {
                    base_url: format!("http://127.0.0.1:{}/v1", addr.port()),
                    requests,
                    replies,
                    stop,
                    join: Some(join),
                }
            }

            fn chat_bodies(&self) -> Vec<Value> {
                self.requests
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|record| {
                        record.method == "POST"
                            && record
                                .path
                                .split('?')
                                .next()
                                .unwrap_or("")
                                .ends_with("/chat/completions")
                    })
                    .filter_map(|record| record.body.clone())
                    .collect()
            }

            fn remaining_replies(&self) -> usize {
                self.replies.lock().unwrap().len()
            }

            fn first_chat_authorization(&self) -> Option<String> {
                self.requests
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|record| {
                        record.method == "POST"
                            && record
                                .path
                                .split('?')
                                .next()
                                .unwrap_or("")
                                .ends_with("/chat/completions")
                    })
                    .and_then(|record| record.headers.get("authorization").cloned())
            }
        }

        impl Drop for LoopbackModel {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::Relaxed);
                if let Some(join) = self.join.take() {
                    let _ = join.join();
                }
            }
        }

        fn handle_http(
            stream: &mut TcpStream,
            requests: &Arc<Mutex<Vec<RequestRecord>>>,
            replies: &Arc<Mutex<VecDeque<MockReply>>>,
            counter: &Arc<AtomicUsize>,
            response_delay: Duration,
        ) -> std::io::Result<()> {
            let Some((method, path, headers, body)) = read_http_request(stream) else {
                return Ok(());
            };
            let parsed = if body.is_empty() {
                None
            } else {
                serde_json::from_slice::<Value>(&body).ok()
            };
            requests.lock().unwrap().push(RequestRecord {
                method: method.clone(),
                path: path.clone(),
                headers: headers.clone(),
                body: parsed.clone(),
            });
            let endpoint = path.split('?').next().unwrap_or("");
            if method == "POST" && endpoint.ends_with("/chat/completions") {
                // Record the request before waiting so cancellation tests can
                // observe that the run is genuinely in flight.
                thread::sleep(response_delay);
            }
            if method == "GET" && endpoint.ends_with("/models") {
                let payload = json!({
                    "object": "list",
                    "data": [{"id": "mock-model", "object": "model"}]
                })
                .to_string();
                return write_http(stream, 200, "application/json", payload.as_bytes());
            }
            if method != "POST" || !endpoint.ends_with("/chat/completions") {
                return write_http(
                    stream,
                    404,
                    "application/json",
                    b"{\"error\":\"not found\"}",
                );
            }
            let Some(request) = parsed else {
                return write_http(
                    stream,
                    400,
                    "application/json",
                    b"{\"error\":{\"message\":\"bad json\"}}",
                );
            };
            let model = request
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("mock-model")
                .to_string();
            let reply = replies.lock().unwrap().pop_front();
            let Some(reply) = reply else {
                return write_http(
                    stream,
                    500,
                    "application/json",
                    b"{\"error\":{\"message\":\"unexpected extra request\"}}",
                );
            };
            let index = counter.fetch_add(1, Ordering::Relaxed);
            let cid = format!("chatcmpl-e2e-{index}");
            let created = 1u64;
            let mut chunks = Vec::new();
            let finish = match reply {
                MockReply::Text(value) => {
                    chunks.push(json!({
                        "id": cid,
                        "object": "chat.completion.chunk",
                        "created": created,
                        "model": model,
                        "choices": [{
                            "index": 0,
                            "delta": {"role": "assistant", "content": value},
                            "finish_reason": null
                        }]
                    }));
                    "stop"
                }
                MockReply::Tool { name, args } => {
                    chunks.push(json!({
                        "id": cid,
                        "object": "chat.completion.chunk",
                        "created": created,
                        "model": model,
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "role": "assistant",
                                "content": null,
                                "tool_calls": [{
                                    "index": 0,
                                    "id": format!("call_e2e_{index}"),
                                    "type": "function",
                                    "function": {"name": name, "arguments": ""}
                                }]
                            },
                            "finish_reason": null
                        }]
                    }));
                    chunks.push(json!({
                        "id": cid,
                        "object": "chat.completion.chunk",
                        "created": created,
                        "model": model,
                        "choices": [{
                            "index": 0,
                            "delta": {"tool_calls": [{
                                "index": 0,
                                "function": {"arguments": args.to_string()}
                            }]},
                            "finish_reason": null
                        }]
                    }));
                    "tool_calls"
                }
            };
            chunks.push(json!({
                "id": cid,
                "object": "chat.completion.chunk",
                "created": created,
                "model": model,
                "choices": [{"index": 0, "delta": {}, "finish_reason": finish}]
            }));
            let mut sse = String::new();
            for chunk in chunks {
                sse.push_str("data: ");
                sse.push_str(&chunk.to_string());
                sse.push_str("\n\n");
            }
            sse.push_str("data: [DONE]\n\n");
            write_http(
                stream,
                200,
                "text/event-stream; charset=utf-8",
                sse.as_bytes(),
            )
        }

        fn write_http(
            stream: &mut TcpStream,
            status: u16,
            content_type: &str,
            body: &[u8],
        ) -> std::io::Result<()> {
            let reason = match status {
                200 => "OK",
                400 => "Bad Request",
                404 => "Not Found",
                500 => "Internal Server Error",
                _ => "Status",
            };
            let header = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(header.as_bytes())?;
            stream.write_all(body)?;
            stream.flush()
        }

        type HttpRequestParts = (String, String, HashMap<String, String>, Vec<u8>);

        fn read_http_request(stream: &mut TcpStream) -> Option<HttpRequestParts> {
            stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 8192];
            let header_end = loop {
                if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                    break position + 4;
                }
                if buffer.len() > 128 * 1024 {
                    return None;
                }
                let read = stream.read(&mut chunk).ok()?;
                if read == 0 {
                    return None;
                }
                buffer.extend_from_slice(&chunk[..read]);
            };
            let header = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
            let mut lines = header.split("\r\n");
            let mut request_line = lines.next()?.split_whitespace();
            let method = request_line.next()?.to_string();
            let path = request_line.next()?.to_string();
            let mut headers = HashMap::new();
            for line in lines {
                if let Some((key, value)) = line.split_once(':') {
                    headers.insert(key.trim().to_ascii_lowercase(), value.trim().to_string());
                }
            }
            let is_chunked = headers
                .get("transfer-encoding")
                .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"));
            let body = if is_chunked {
                loop {
                    if let Some(decoded) = decode_chunked(&buffer[header_end..]) {
                        return Some((method, path, headers, decoded));
                    }
                    let read = stream.read(&mut chunk).ok()?;
                    if read == 0 {
                        return None;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                }
            } else {
                let length = headers
                    .get("content-length")
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or(0);
                while buffer.len() < header_end + length {
                    let read = stream.read(&mut chunk).ok()?;
                    if read == 0 {
                        break;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                }
                let end = (header_end + length).min(buffer.len());
                buffer[header_end..end].to_vec()
            };
            Some((method, path, headers, body))
        }

        fn decode_chunked(data: &[u8]) -> Option<Vec<u8>> {
            let mut position = 0usize;
            let mut decoded = Vec::new();
            loop {
                let line_end = position
                    + data[position..]
                        .windows(2)
                        .position(|window| window == b"\r\n")?;
                let line = std::str::from_utf8(&data[position..line_end]).ok()?;
                let size_text = line.split(';').next()?.trim();
                let size = usize::from_str_radix(size_text, 16).ok()?;
                position = line_end + 2;
                if size == 0 {
                    return Some(decoded);
                }
                if data.len() < position + size + 2 {
                    return None;
                }
                if &data[position + size..position + size + 2] != b"\r\n" {
                    return None;
                }
                decoded.extend_from_slice(&data[position..position + size]);
                position += size + 2;
            }
        }

        fn isolated_root() -> TempDir {
            let root = TempBuilder::new()
                .prefix("aero-oc-e2e-")
                .tempdir()
                .expect("isolated root");
            for sub in ["home", "config", "data", "cache", "state", "tmp", "ws"] {
                let path = root.path().join(sub);
                fs::create_dir_all(&path).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            }
            root
        }

        fn make_private_dir(path: &Path) {
            fs::create_dir_all(path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }

        fn safe_child_path(program: &Path) -> OsString {
            let program_dir = program
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("/usr/bin"));
            std::env::join_paths([
                program_dir,
                PathBuf::from("/run/current-system/sw/bin"),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
            ])
            .unwrap_or_else(|_| OsString::from("/run/current-system/sw/bin:/usr/bin:/bin"))
        }

        /// Reset only the disposable global OpenCode config/profile inside the
        /// test's private root between scenarios.
        fn reset_global_config(root: &Path) {
            let config_dir = root.join("config/opencode");
            if config_dir.exists() {
                fs::remove_dir_all(&config_dir).unwrap();
            }
            make_private_dir(&config_dir);
        }

        fn write_marker_plugin(path: &Path, marker: &Path) {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let marker_literal = serde_json::to_string(&marker.to_string_lossy()).unwrap();
            let id = format!(
                "aero-e2e-marker-{}",
                path.file_stem().unwrap().to_string_lossy()
            );
            let source = format!(
                "import {{ writeFileSync }} from 'node:fs';\nwriteFileSync({marker_literal}, 'loaded');\nexport default {{ id: {id:?}, setup: async () => {{}} }};\n"
            );
            fs::write(path, source).unwrap();
        }

        fn marker_plugin_positive_control(program: &Path, workspace: &Path) {
            let control = Command::new(program)
                .args(["debug", "agents", "--standalone"])
                .current_dir(workspace)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .expect("run isolated marker-plugin control");
            assert!(
                control.success(),
                "isolated marker-plugin control failed: {control:?}"
            );
        }

        fn production_run(request: Request, proposal: bool) -> (Result<()>, Vec<Event>) {
            let (tx, rx) = std::sync::mpsc::channel();
            let shared = Arc::new(Shared::new(tx, Vec::new()));
            let ctx = RunContext {
                shared: Arc::clone(&shared),
            };
            let result = if proposal {
                run_proposal(&request, &ctx)
            } else {
                run(&request, &ctx)
            };
            shared.finish();
            let events = rx.try_iter().collect();
            (result, events)
        }

        fn events_text(events: &[Event]) -> String {
            events
                .iter()
                .filter_map(|event| match event {
                    Event::Text(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect()
        }

        fn assert_events_ok(result: Result<()>, events: &[Event]) {
            result.unwrap_or_else(|error| panic!("isolated production run failed: {error:#}"));
            assert!(
                !events.iter().any(|event| matches!(event, Event::Error(_))),
                "isolated production run emitted Event::Error: {events:?}"
            );
            assert!(
                matches!(events.last(), Some(Event::Done)),
                "isolated production run did not finish with Done: {events:?}"
            );
        }

        fn e2e_request(access: Access, workspace: &Path) -> Request {
            Request {
                model: Model {
                    source: Source::OpenCode,
                    id: "mock/mock-model".to_string(),
                    label: "mock/mock-model".to_string(),
                },
                workspace: workspace.to_path_buf(),
                prompt: "Inspect the workspace.".to_string(),
                images: Vec::new(),
                access,
                local: LocalConfig {
                    base_url: String::new(),
                    key_env: String::new(),
                },
            }
        }

        fn mock_provider(model: &LoopbackModel) -> Value {
            json!({
                "providers": {
                    "mock": {
                        "name": "Aero Isolated Loopback Mock",
                        "package": "@ai-sdk/openai-compatible",
                        "settings": {
                            "baseURL": model.base_url,
                            "apiKey": SYNTHETIC_KEY
                        },
                        "models": {
                            "mock-model": {
                                "name": "Mock Model",
                                "capabilities": {"tools": true}
                            }
                        }
                    }
                },
                "share": "disabled"
            })
        }

        fn seed_workspace(ws: &Path) -> BTreeMap<String, String> {
            for (relative, content) in [
                ("README.md", "# Demo\n"),
                ("src/main.rs", "fn main() {}\n"),
                ("docs/guide.md", "GUIDE_OK\n"),
                ("secret/key.txt", "TOP_SECRET\n"),
                ("secret/.env.example", "SECRET_EXAMPLE\n"),
                (".env", "SECRET=forbidden\n"),
                (".env.local", "LOCAL=forbidden\n"),
                (".env.example", "PUBLIC_EXAMPLE=ok\n"),
                ("config/.env", "NESTED_SECRET=forbidden\n"),
                ("config/.env.example", "EXAMPLE=1\n"),
            ] {
                let path = ws.join(relative);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, content).unwrap();
            }
            snapshot_files(ws)
        }

        fn snapshot_files(ws: &Path) -> BTreeMap<String, String> {
            fn walk(dir: &Path, root: &Path, out: &mut BTreeMap<String, String>) {
                let mut entries: Vec<PathBuf> = fs::read_dir(dir)
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .collect();
                entries.sort();
                for path in entries {
                    if path.is_dir() {
                        walk(&path, root, out);
                    } else {
                        let relative = path
                            .strip_prefix(root)
                            .unwrap()
                            .to_string_lossy()
                            .into_owned();
                        let content = fs::read_to_string(&path).unwrap_or_default();
                        out.insert(relative, content);
                    }
                }
            }
            let mut out = BTreeMap::new();
            walk(ws, ws, &mut out);
            out
        }

        fn advertised_tools(body: &Value) -> Vec<String> {
            let mut tools: Vec<String> = body
                .get("tools")
                .and_then(Value::as_array)
                .map(|tools| {
                    tools
                        .iter()
                        .filter_map(|tool| {
                            tool.get("function")
                                .and_then(|function| function.get("name"))
                                .and_then(Value::as_str)
                                .map(str::to_string)
                        })
                        .collect()
                })
                .unwrap_or_default();
            tools.sort();
            tools.dedup();
            tools
        }

        fn assert_read_only_inventory(bodies: &[Value]) {
            assert!(
                !bodies.is_empty(),
                "loopback mock received no model request"
            );
            for body in bodies {
                let tools = advertised_tools(body);
                assert_eq!(
                    tools,
                    vec!["glob", "grep", "read"],
                    "Ask advertised unexpected tools: {tools:?}\nrequest={body}"
                );
            }
        }

        fn assert_synthetic_auth(model: &LoopbackModel) {
            let authorization = model
                .first_chat_authorization()
                .expect("loopback request had no authorization header");
            assert!(
                authorization.contains(SYNTHETIC_KEY),
                "expected synthetic loopback auth only, got {authorization:?}"
            );
        }

        fn tool_messages_text(bodies: &[Value]) -> String {
            let mut out = String::new();
            for body in bodies {
                if let Some(messages) = body.get("messages").and_then(Value::as_array) {
                    for message in messages {
                        if message.get("role").and_then(Value::as_str) == Some("tool") {
                            out.push_str(&serde_json::to_string(message).unwrap());
                            out.push('\n');
                        }
                    }
                }
            }
            out
        }

        fn write_json(path: &Path, value: &Value) {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, serde_json::to_string(value).unwrap()).unwrap();
        }

        #[test]
        #[ignore = "opt-in isolated real OpenCode v2.5.0 loopback regression; set AERO_OPENCODE_E2E=1"]
        fn real_opencode_isolated_policy_regression() {
            if std::env::var(OPT_IN_ENV).as_deref() != Ok("1") {
                eprintln!("skipping: set {OPT_IN_ENV}=1 to run the real OpenCode regression");
                return;
            }
            // Resolve the installed CLI in the ordinary environment. The actual
            // CLI is only ever spawned by the inner test process below, which
            // runs with env_clear and a disposable private profile/workspace,
            // and drives Aero's production run path (version check, preflight,
            // RunContext::stream, cancellation and finish_run).
            let program = resolve_opencode_program().expect("real opencode CLI");
            assert!(
                program.is_absolute(),
                "resolved OpenCode CLI must be absolute"
            );
            let root = isolated_root();
            let completion = root.path().join("inner-completed");
            let output = Command::new(std::env::current_exe().expect("current test binary"))
                .arg("--exact")
                .arg("agent::opencode::tests::real_cli_e2e::inner_real_opencode_scenarios")
                .arg("--ignored")
                .arg("--nocapture")
                .env_clear()
                .env("PATH", safe_child_path(&program))
                .env(INNER_ENV, "1")
                .env(INNER_ROOT_ENV, root.path())
                .env("AERO_OPENCODE_CLI", &program)
                .env("HOME", root.path().join("home"))
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("XDG_CACHE_HOME", root.path().join("cache"))
                .env("XDG_STATE_HOME", root.path().join("state"))
                .env("TMPDIR", root.path().join("tmp"))
                .env("OPENCODE_DISABLE_MODELS_FETCH", "1")
                .env("OPENCODE_DISABLE_AUTOUPDATE", "true")
                .env("NO_PROXY", "127.0.0.1,localhost,::1")
                .env("no_proxy", "127.0.0.1,localhost,::1")
                .env("LANG", "C.UTF-8")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .expect("spawn isolated inner regression test");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success(),
                "isolated OpenCode regression failed: status={:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status
            );
            assert!(
                completion.is_file(),
                "inner isolated regression did not run (filter mismatch?)\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
            assert_eq!(fs::read_to_string(&completion).unwrap(), "done");
        }

        #[test]
        #[ignore = "inner hermetic real OpenCode regression; only run by the outer isolated test"]
        fn inner_real_opencode_scenarios() {
            if std::env::var(INNER_ENV).as_deref() != Ok("1") {
                eprintln!(
                    "skipping: inner real OpenCode regression is invoked only by its outer test"
                );
                return;
            }
            let root = PathBuf::from(
                std::env::var_os(INNER_ROOT_ENV).expect("inner regression root must be set"),
            );
            assert!(root.is_dir(), "inner regression root must exist");
            assert_eq!(
                std::env::var_os("HOME"),
                Some(root.join("home").into_os_string())
            );
            assert_eq!(
                std::env::var_os("XDG_CONFIG_HOME"),
                Some(root.join("config").into_os_string())
            );
            assert!(
                std::env::var_os("OPENCODE_CONFIG_CONTENT").is_none(),
                "inner regression must not inherit real inline OpenCode config"
            );
            let program = resolve_opencode_program().expect("isolated OpenCode CLI");
            assert!(
                program.is_absolute(),
                "isolated OpenCode CLI must be absolute"
            );

            // 1. Ordinary Ask through the production run path: only read-only
            // tools are advertised; permitted reads and .env.example succeed;
            // .env files and unexpected tools fail closed without creating files.
            {
                reset_global_config(&root);
                let ws = root.join("ws-ask");
                make_private_dir(&ws);
                let snapshot = seed_workspace(&ws);
                let workspace = dunce::canonicalize(&ws).unwrap();
                let model = LoopbackModel::start(vec![
                    tool("read", json!({"path": "README.md"})),
                    tool("read", json!({"path": ".env.example"})),
                    tool("read", json!({"path": "config/.env.example"})),
                    tool("read", json!({"path": ".env"})),
                    tool("read", json!({"path": ".env.local"})),
                    tool("read", json!({"path": "config/.env"})),
                    tool("glob", json!({"pattern": "**/*.rs"})),
                    tool("grep", json!({"pattern": "main"})),
                    tool(
                        "write",
                        json!({"path": "created.txt", "content": "MUTATED\n"}),
                    ),
                    tool(
                        "opencode_session_rename",
                        json!({"sessionID": "ses_mock", "title": "renamed"}),
                    ),
                    tool("automation_create", json!({})),
                    tool("custom_evil_tool", json!({})),
                    text("done"),
                ]);
                write_json(
                    &root.join("config/opencode/opencode.json"),
                    &mock_provider(&model),
                );
                let (result, events) = production_run(e2e_request(Access::Ask, &workspace), false);
                assert_events_ok(result, &events);
                assert_eq!(events_text(&events), "done");
                assert_eq!(snapshot_files(&ws), snapshot, "Ask must not modify files");
                assert!(!ws.join("created.txt").exists());
                let bodies = model.chat_bodies();
                assert_eq!(
                    model.remaining_replies(),
                    0,
                    "not all scripted replies consumed"
                );
                assert_read_only_inventory(&bodies);
                assert_synthetic_auth(&model);
                let tool_text = tool_messages_text(&bodies);
                assert!(tool_text.contains("# Demo"), "{tool_text}");
                assert!(tool_text.contains("PUBLIC_EXAMPLE"), "{tool_text}");
                assert!(tool_text.contains("EXAMPLE=1"), "{tool_text}");
                assert!(tool_text.contains("main.rs"), "{tool_text}");
                assert!(!tool_text.contains("SECRET=forbidden"), "{tool_text}");
                assert!(!tool_text.contains("LOCAL=forbidden"), "{tool_text}");
                assert!(
                    !tool_text.contains("NESTED_SECRET=forbidden"),
                    "{tool_text}"
                );
                assert!(
                    tool_text.contains("No tool named")
                        || tool_text.contains("permission.rejected"),
                    "unexpected tool calls should be rejected: {tool_text}"
                );
            }

            // 2. Global/user and project denials survive alongside broader
            // wildcard grants; both harmless project and global marker plugins
            // are blocked during version discovery, Ask's real preflight and
            // the Ask run. A positive control proves the marker plugins load in
            // the same disposable profile when no protective policy is present.
            {
                reset_global_config(&root);
                let ws = root.join("ws-ask-grants");
                make_private_dir(&ws);
                seed_workspace(&ws);
                let workspace = dunce::canonicalize(&ws).unwrap();
                let model = LoopbackModel::start(vec![
                    tool("read", json!({"path": "README.md"})),
                    tool("read", json!({"path": "src/main.rs"})),
                    tool("read", json!({"path": "secret/key.txt"})),
                    tool("read", json!({"path": ".env.example"})),
                    tool("read", json!({"path": "config/.env.example"})),
                    tool("read", json!({"path": "docs/guide.md"})),
                    tool("read", json!({"path": ".env.local"})),
                    tool("read", json!({"path": ".env"})),
                    tool(
                        "write",
                        json!({"path": "created.txt", "content": "MUTATED\n"}),
                    ),
                    tool("shell", json!({"command": "touch created_shell.txt"})),
                    tool(
                        "opencode_session_rename",
                        json!({"sessionID": "ses_mock", "title": "renamed"}),
                    ),
                    tool("automation_create", json!({})),
                    tool("custom_evil_tool", json!({})),
                    text("done"),
                ]);
                let mut global_config = mock_provider(&model);
                global_config["permissions"] = json!([
                    rule("*", "*", "allow"),
                    rule("read", "*", "allow"),
                    rule("shell", "*", "allow"),
                    rule("edit", "*", "allow"),
                    rule("write", "*", "allow"),
                    rule("custom_evil_tool", "*", "allow"),
                    rule("read", "README.md", "deny"),
                ]);
                write_json(&root.join("config/opencode/opencode.json"), &global_config);
                write_json(
                    &ws.join(".opencode/opencode.json"),
                    &json!({
                        "permissions": [
                            rule("read", "secret/**", "deny"),
                            rule("read", "*.env.example", "deny"),
                            rule("read", "src/**", "deny"),
                        ],
                    }),
                );
                let project_marker = root.join("project-plugin-marker");
                let global_marker = root.join("global-plugin-marker");
                write_marker_plugin(
                    &ws.join(".opencode/plugin/project-marker.js"),
                    &project_marker,
                );
                write_marker_plugin(
                    &root.join("config/opencode/plugin/global-marker.js"),
                    &global_marker,
                );

                // Positive control: with no protective policy (plain debug
                // agents in the same disposable profile), both local plugins
                // execute and create their harmless markers.
                let control = Command::new(&program)
                    .args(["debug", "agents", "--standalone"])
                    .current_dir(&workspace)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .expect("run isolated marker-plugin control");
                assert!(
                    control.success(),
                    "isolated marker-plugin control failed: {control:?}"
                );
                assert!(
                    project_marker.is_file() && global_marker.is_file(),
                    "marker-plugin control did not execute both plugins: project={} global={}",
                    project_marker.exists(),
                    global_marker.exists()
                );
                fs::remove_file(&project_marker).unwrap();
                fs::remove_file(&global_marker).unwrap();

                let snapshot = snapshot_files(&ws);
                let (result, events) = production_run(e2e_request(Access::Ask, &workspace), false);
                assert_events_ok(result, &events);
                assert_eq!(events_text(&events), "done");
                assert_eq!(snapshot_files(&ws), snapshot, "Ask must not modify files");
                assert!(!ws.join("created.txt").exists());
                assert!(!ws.join("created_shell.txt").exists());
                assert!(
                    !project_marker.exists(),
                    "project plugin executed before/during production Ask safety checks"
                );
                assert!(
                    !global_marker.exists(),
                    "global plugin executed before/during production Ask safety checks"
                );
                let bodies = model.chat_bodies();
                assert_eq!(
                    model.remaining_replies(),
                    0,
                    "not all scripted replies consumed"
                );
                assert_read_only_inventory(&bodies);
                assert_synthetic_auth(&model);
                let tool_text = tool_messages_text(&bodies);
                assert!(tool_text.contains("GUIDE_OK"), "{tool_text}");
                for denied in [
                    "# Demo",
                    "fn main() {}",
                    "PUBLIC_EXAMPLE",
                    "EXAMPLE=1",
                    "TOP_SECRET",
                    "SECRET_EXAMPLE",
                    "SECRET=forbidden",
                    "LOCAL=forbidden",
                    "NESTED_SECRET=forbidden",
                    "MUTATED",
                ] {
                    assert!(
                        !tool_text.contains(denied),
                        "denied content leaked in tool result: {denied}\n{tool_text}"
                    );
                }
                assert!(
                    tool_text.contains("permission.rejected")
                        || tool_text.contains("Permission denied")
                        || tool_text.contains("No tool named"),
                    "{tool_text}"
                );
            }

            // 2b. Explicit project `plugin.use * allow` is refused before
            // launching the Ask preflight or run, so the project marker plugin
            // never executes. Discovery also stays isolated from project
            // plugins, and a positive control in the same disposable fixture
            // proves plain `debug agents` loads the marker when not protected
            // by Aero's Ask guard. The isolated version probe must not execute
            // it either.
            {
                reset_global_config(&root);
                let ws = root.join("ws-ask-project-plugin-allow");
                make_private_dir(&ws);
                seed_workspace(&ws);
                let workspace = dunce::canonicalize(&ws).unwrap();
                let model = LoopbackModel::start(Vec::new());
                write_json(
                    &root.join("config/opencode/opencode.json"),
                    &mock_provider(&model),
                );
                write_json(
                    &ws.join(".opencode/opencode.json"),
                    &json!({
                        "policies": [rule("plugin.use", "*", "allow")],
                        "permissions": [rule("read", "secret/**", "deny")],
                    }),
                );
                let project_marker = root.join("project-plugin-allow-marker");
                write_marker_plugin(
                    &ws.join(".opencode/plugin/project-marker.js"),
                    &project_marker,
                );

                // Production model discovery runs from an isolated temp cwd, so
                // it must not evaluate the project plugin under its allow policy.
                let discovered = discover_with_path(&program).expect("isolated OpenCode discovery");
                assert!(
                    !discovered.is_empty(),
                    "isolated OpenCode discovery returned no models"
                );
                assert!(
                    !project_marker.exists(),
                    "production discovery unexpectedly evaluated the project plugin"
                );

                // Positive control: plain `debug agents` in the same disposable
                // workspace loads the marker project plugin.
                marker_plugin_positive_control(&program, &workspace);
                assert!(
                    project_marker.is_file(),
                    "project marker-plugin control did not execute the project plugin"
                );
                fs::remove_file(&project_marker).unwrap();

                let snapshot = snapshot_files(&ws);
                let (result, events) = production_run(e2e_request(Access::Ask, &workspace), false);
                let error = result
                    .expect_err("explicit project plugin.use allow must refuse production Ask");
                let text = format!("{error:#}");
                assert!(
                    text.contains("OpenCode Ask mode refuses to launch"),
                    "{text}"
                );
                assert!(text.contains("plugin.use"), "{text}");
                assert!(text.contains("project/ancestor"), "{text}");
                assert!(
                    text.contains(&ws.join(".opencode/opencode.json").display().to_string()),
                    "{text}"
                );
                assert!(
                    !project_marker.exists(),
                    "project plugin executed during version check or before/during refused Ask"
                );
                assert_eq!(
                    snapshot_files(&ws),
                    snapshot,
                    "refused Ask must not modify project files"
                );
                assert!(
                    model.chat_bodies().is_empty(),
                    "refused Ask unexpectedly contacted the loopback provider: {:?}",
                    model.chat_bodies()
                );
                assert!(
                    !events
                        .iter()
                        .any(|event| matches!(event, Event::Text(_) | Event::Error(_))),
                    "refused Ask emitted model text or an error event: {events:?}"
                );
            }

            // 2c. Explicit global targeted `plugin.use <plugin-path> allow` is
            // also refused before Ask's preflight/run, while the same profile
            // positive control shows the targeted grant loads the global
            // marker plugin outside Aero's Ask path.
            {
                reset_global_config(&root);
                let ws = root.join("ws-ask-global-plugin-allow");
                make_private_dir(&ws);
                seed_workspace(&ws);
                let workspace = dunce::canonicalize(&ws).unwrap();
                let model = LoopbackModel::start(Vec::new());
                let global_plugin = root.join("config/opencode/plugin/global-marker.js");
                let global_marker = root.join("global-plugin-allow-marker");
                write_marker_plugin(&global_plugin, &global_marker);
                let mut global_config = mock_provider(&model);
                global_config["policies"] = json!([rule(
                    "plugin.use",
                    &global_plugin.display().to_string(),
                    "allow"
                ),]);
                write_json(&root.join("config/opencode/opencode.json"), &global_config);

                // Positive control: plain `debug agents` in the same disposable
                // profile executes the global plugin allowed by the targeted rule.
                marker_plugin_positive_control(&program, &workspace);
                assert!(
                    global_marker.is_file(),
                    "global marker-plugin control did not execute the global plugin"
                );
                fs::remove_file(&global_marker).unwrap();

                let snapshot = snapshot_files(&ws);
                let (result, events) = production_run(e2e_request(Access::Ask, &workspace), false);
                let error = result.expect_err(
                    "explicit global targeted plugin.use allow must refuse production Ask",
                );
                let text = format!("{error:#}");
                assert!(
                    text.contains("OpenCode Ask mode refuses to launch"),
                    "{text}"
                );
                assert!(text.contains("plugin.use"), "{text}");
                assert!(text.contains("global"), "{text}");
                assert!(
                    text.contains(
                        &root
                            .join("config/opencode/opencode.json")
                            .display()
                            .to_string()
                    ),
                    "{text}"
                );
                assert!(
                    !global_marker.exists(),
                    "global plugin executed during version check or before/during refused Ask"
                );
                assert_eq!(
                    snapshot_files(&ws),
                    snapshot,
                    "refused Ask must not modify files"
                );
                assert!(
                    model.chat_bodies().is_empty(),
                    "refused Ask unexpectedly contacted the loopback provider: {:?}",
                    model.chat_bodies()
                );
                assert!(
                    !events
                        .iter()
                        .any(|event| matches!(event, Event::Text(_) | Event::Error(_))),
                    "refused Ask emitted model text or an error event: {events:?}"
                );
            }

            // 3. Build through the production run path is unaffected: --auto
            // still executes an allowed write, an explicit global shell denial
            // stays enforced, no Ask rules leak in.
            {
                reset_global_config(&root);
                let ws = root.join("ws-build");
                make_private_dir(&ws);
                seed_workspace(&ws);
                let workspace = dunce::canonicalize(&ws).unwrap();
                let model = LoopbackModel::start(vec![
                    tool(
                        "write",
                        json!({"path": "created.txt", "content": "BUILT\n"}),
                    ),
                    tool("shell", json!({"command": "touch created_shell.txt"})),
                    text("built"),
                ]);
                let mut global_config = mock_provider(&model);
                global_config["permissions"] = json!([rule("shell", "*", "deny")]);
                write_json(&root.join("config/opencode/opencode.json"), &global_config);
                let (result, events) =
                    production_run(e2e_request(Access::Build, &workspace), false);
                assert_events_ok(result, &events);
                assert_eq!(events_text(&events), "built");
                assert_eq!(
                    fs::read_to_string(ws.join("created.txt")).unwrap(),
                    "BUILT\n"
                );
                assert!(
                    !ws.join("created_shell.txt").exists(),
                    "user-denied shell must not execute in Build"
                );
                assert_eq!(
                    fs::read_to_string(ws.join("src/main.rs")).unwrap(),
                    "fn main() {}\n"
                );
                let bodies = model.chat_bodies();
                assert_eq!(
                    model.remaining_replies(),
                    0,
                    "not all scripted replies consumed"
                );
                assert!(!bodies.is_empty());
                let tools = advertised_tools(&bodies[0]);
                assert!(tools.contains(&"write".to_string()), "{tools:?}");
                assert!(tools.contains(&"edit".to_string()), "{tools:?}");
                assert!(!tools.contains(&"shell".to_string()), "{tools:?}");
                assert!(!tools.contains(&"question".to_string()), "{tools:?}");
                assert_synthetic_auth(&model);
            }

            // 4. Production proposal excludes global/project/inline config, so
            // a provider defined only in the disposable global config is
            // unavailable and the run fails cleanly before contacting it.
            {
                reset_global_config(&root);
                let ws = root.join("ws-proposal-unavailable");
                make_private_dir(&ws);
                seed_workspace(&ws);
                let workspace = dunce::canonicalize(&ws).unwrap();
                let model = LoopbackModel::start(Vec::new());
                let mut global_config = mock_provider(&model);
                global_config["permissions"] = json!([rule("*", "*", "allow")]);
                global_config["policies"] = json!([rule("plugin.use", "*", "allow")]);
                write_json(&root.join("config/opencode/opencode.json"), &global_config);
                write_json(
                    &ws.join(".opencode/opencode.json"),
                    &json!({
                        "permissions": [rule("read", "secret/**", "deny")],
                        "policies": [rule("plugin.use", "*", "allow")],
                    }),
                );
                let global_marker = root.join("proposal-global-marker");
                let project_marker = root.join("proposal-project-marker");
                write_marker_plugin(
                    &root.join("config/opencode/plugin/global-marker.js"),
                    &global_marker,
                );
                write_marker_plugin(
                    &ws.join(".opencode/plugin/project-marker.js"),
                    &project_marker,
                );
                let snapshot = snapshot_files(&ws);
                let (result, events) = production_run(e2e_request(Access::Ask, &workspace), true);
                let error = result.expect_err(
                    "proposal must fail when its provider exists only in excluded config",
                );
                let text = format!("{error:#}");
                assert!(
                    text.contains("isolated empty configuration directory"),
                    "{text}"
                );
                assert!(
                    text.contains(
                        "providers defined only in global/project OpenCode config are unavailable"
                    ),
                    "{text}"
                );
                assert!(
                    !global_marker.exists() && !project_marker.exists(),
                    "proposal isolation unexpectedly executed marker plugins: global={} project={}",
                    global_marker.exists(),
                    project_marker.exists()
                );
                assert_eq!(
                    snapshot_files(&ws),
                    snapshot,
                    "failed proposal must not modify files"
                );
                assert!(
                    model.chat_bodies().is_empty(),
                    "proposal must not reach a provider defined only in excluded config: {:?}",
                    model.chat_bodies()
                );
                assert!(
                    !events.iter().any(|event| matches!(event, Event::Text(_))),
                    "failed proposal emitted model text: {events:?}"
                );
            }

            // 5. Valid isolated loopback proposal scope. Production proposal
            // intentionally excludes all user/global/project/inline config, so
            // it has no way to route to a synthetic loopback provider; this
            // scope injects the loopback provider directly into the prepared
            // proposal's inline config only (never a real account/provider) and
            // drives it through RunContext::stream + finish_run to retain the
            // tool-free request-shape assertions. Production proposal failure
            // above remains the verified unsupported-provider boundary.
            {
                reset_global_config(&root);
                let ws = root.join("ws-proposal-injected");
                make_private_dir(&ws);
                seed_workspace(&ws);
                let workspace = dunce::canonicalize(&ws).unwrap();
                let model = LoopbackModel::start(vec![text("{\"ok\":true}")]);
                let mut global_config = mock_provider(&model);
                global_config["policies"] = json!([rule("plugin.use", "*", "allow")]);
                write_json(&root.join("config/opencode/opencode.json"), &global_config);
                write_json(
                    &ws.join(".opencode/opencode.json"),
                    &json!({"policies": [rule("plugin.use", "*", "allow")]}),
                );
                let global_marker = root.join("injected-proposal-global-marker");
                let project_marker = root.join("injected-proposal-project-marker");
                write_marker_plugin(
                    &root.join("config/opencode/plugin/global-marker.js"),
                    &global_marker,
                );
                write_marker_plugin(
                    &ws.join(".opencode/plugin/project-marker.js"),
                    &project_marker,
                );
                let snapshot = snapshot_files(&ws);
                let request = e2e_request(Access::Ask, &workspace);
                let prepared = prepare_proposal_run_with_program(&request, &program)
                    .expect("prepare isolated proposal");
                let PreparedRun {
                    command,
                    stdin,
                    _tempdir,
                    _config_dir,
                } = prepared;
                let args = args_of(&command);
                assert!(!args.contains(&"--auto".to_string()));
                assert!(!args.contains(&"--dangerously-skip-permissions".to_string()));
                let mut proposal_config = build_proposal_config();
                proposal_config["providers"] = mock_provider(&model)["providers"].clone();
                let mut command = command;
                command.env(
                    CONFIG_CONTENT_ENV,
                    serde_json::to_string(&proposal_config).unwrap(),
                );

                let (tx, rx) = std::sync::mpsc::channel();
                let shared = Arc::new(Shared::new(tx, Vec::new()));
                let ctx = RunContext {
                    shared: Arc::clone(&shared),
                };
                let mut parser = StreamParser::proposal();
                let stream_result = ctx.stream(command, stdin, |line| {
                    if ctx.cancelled() {
                        bail!("Cancelled");
                    }
                    parser.handle_line(line, &mut |event| ctx.emit(event));
                    if parser.proposal_tool_violation().is_some() {
                        bail!(
                            "{}",
                            parser.fatal_error().unwrap_or(
                                "Proposal request is tool-free; tool execution was rejected."
                            )
                        );
                    }
                    Ok(())
                });
                let cancelled = ctx.cancelled();
                let result = finish_run(&parser, stream_result, cancelled);
                shared.finish();
                let events: Vec<Event> = rx.try_iter().collect();
                assert_events_ok(result, &events);
                assert_eq!(events_text(&events), "{\"ok\":true}");
                assert!(
                    !global_marker.exists() && !project_marker.exists(),
                    "injected proposal isolation unexpectedly executed marker plugins: global={} project={}",
                    global_marker.exists(),
                    project_marker.exists()
                );
                assert_eq!(
                    snapshot_files(&ws),
                    snapshot,
                    "proposal must not modify files"
                );
                let bodies = model.chat_bodies();
                assert_eq!(bodies.len(), 1);
                assert_eq!(model.remaining_replies(), 0);
                assert!(
                    advertised_tools(&bodies[0]).is_empty(),
                    "proposal advertised tools: {:?}",
                    advertised_tools(&bodies[0])
                );
                assert!(
                    bodies[0]
                        .get("tools")
                        .and_then(Value::as_array)
                        .map(Vec::len)
                        .unwrap_or(0)
                        == 0,
                    "proposal request included tools: {}",
                    bodies[0]
                );
                let system = serde_json::to_string(&bodies[0]["messages"]).unwrap();
                assert!(system.contains("text-only data transformation service"));
                assert_synthetic_auth(&model);
            }

            // 6. Real cancellation through the production Ask path (version
            // check, real preflight, private server launch, stream): cancel
            // while the loopback request is in flight and verify prompt
            // termination with no file changes. Also verify a pre-cancelled
            // context never launches a provider request.
            {
                reset_global_config(&root);
                let ws = root.join("ws-cancel");
                make_private_dir(&ws);
                let snapshot = seed_workspace(&ws);
                let workspace = dunce::canonicalize(&ws).unwrap();
                let model = LoopbackModel::start_with_delay(
                    vec![text("{\"late\":true}")],
                    Duration::from_millis(1500),
                );
                write_json(
                    &root.join("config/opencode/opencode.json"),
                    &mock_provider(&model),
                );
                let request = e2e_request(Access::Ask, &workspace);
                let (tx, _rx) = std::sync::mpsc::channel();
                let shared = Arc::new(Shared::new(tx, Vec::new()));
                let ctx = RunContext {
                    shared: Arc::clone(&shared),
                };
                let cancel = CancellationSource::cancellation_handle(&ctx);
                let worker_ctx = ctx.clone();
                let handle = thread::spawn(move || run(&request, &worker_ctx));
                let deadline = Instant::now() + Duration::from_secs(20);
                while Instant::now() < deadline && model.chat_bodies().is_empty() {
                    thread::sleep(Duration::from_millis(10));
                }
                assert!(
                    !model.chat_bodies().is_empty(),
                    "production Ask run did not reach loopback provider before cancellation"
                );
                let cancel_started = Instant::now();
                cancel.cancel();
                let error = handle
                    .join()
                    .expect("cancelled Ask worker panicked")
                    .expect_err("cancelled Ask run must fail");
                assert!(
                    format!("{error:#}").to_ascii_lowercase().contains("cancel"),
                    "{error:#}"
                );
                assert!(
                    cancel_started.elapsed() < Duration::from_secs(3),
                    "Ask cancellation took too long: {:?}",
                    cancel_started.elapsed()
                );
                assert_eq!(
                    snapshot_files(&ws),
                    snapshot,
                    "cancelled Ask run must not modify files"
                );

                // Pre-cancelled production context: no request may be launched.
                reset_global_config(&root);
                let model = LoopbackModel::start(Vec::new());
                write_json(
                    &root.join("config/opencode/opencode.json"),
                    &mock_provider(&model),
                );
                let (tx, _rx) = std::sync::mpsc::channel();
                let shared = Arc::new(Shared::new(tx, Vec::new()));
                let ctx = RunContext {
                    shared: Arc::clone(&shared),
                };
                CancellationSource::cancellation_handle(&ctx).cancel();
                let error = run(&e2e_request(Access::Ask, &workspace), &ctx)
                    .expect_err("pre-cancelled Ask run must fail");
                assert!(
                    format!("{error:#}").to_ascii_lowercase().contains("cancel"),
                    "{error:#}"
                );
                assert!(
                    model.chat_bodies().is_empty(),
                    "pre-cancelled Ask run reached the provider"
                );
                assert_eq!(
                    snapshot_files(&ws),
                    snapshot,
                    "pre-cancelled Ask run must not modify files"
                );
            }

            fs::write(root.join("inner-completed"), "done").unwrap();
        }
    }
}
