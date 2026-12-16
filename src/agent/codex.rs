//! ChatGPT / OpenAI subscription adapter backed by the official Codex CLI.
//!
//! Security notes:
//! - Authentication is owned entirely by the official `codex` CLI. This module
//!   never opens `auth.json`, copies credentials, edits user configuration, or
//!   changes the configured login method. It only queries `login status`.
//! - API-key, token, workload-identity and endpoint override environment
//!   variables are stripped from every child process, including `login status`
//!   and `debug models`. No API key, dummy key or auth flag is ever supplied.
//! - Discovery and `exec` require an unambiguous existing ChatGPT subscription
//!   login status first, so API-key authentication is never silently used.
//! - `exec` runs with `--ignore-user-config`, `--ephemeral`, and
//!   `approval_policy="never"`.
//! - The only file read from `$CODEX_HOME` is `models_cache.json`, and only as
//!   a read-only fallback when `codex debug models` is unavailable.
//! - Proposal runs are independent of Ask/Build and structurally remove what
//!   Codex CLI 0.175 allows configuring: `--ignore-user-config`,
//!   `--ignore-rules`, `--ephemeral`, read-only sandbox, project instruction
//!   budget 0, environment/app/collaboration/permission instructions disabled,
//!   web search/request-user-input/update-plan disabled, and tool feature
//!   flags (shell, unified exec, view image, standalone web search, permission
//!   requests, apply_patch freeform, multi-agent, code mode, image generation,
//!   tool suggestions) disabled. Unavoidable CLI retention: `CODEX_HOME` must
//!   remain for ChatGPT login and managed/system config, and Codex's built-in
//!   base/model instructions remain. Because Codex CLI 0.175 has no supported
//!   per-run flag to suppress global `$CODEX_HOME/AGENTS.md` or
//!   `AGENTS.override.md`, proposal validation fails closed using file metadata
//!   only when either applicable global instructions file exists; ordinary
//!   Ask/Build runs are unaffected. Proposal parsing accepts only an explicit
//!   non-tool item allowlist (agent_message, reasoning, error, todo_list) and
//!   rejects tool outputs, unknown/malformed items, and any reported tool
//!   execution, then kills the process group.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::private_temp::{OwnedTempDir, private_owned_tempdir, private_tempfile_in};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use serde_json::Value;
use tempfile::TempPath;

use super::host;
use super::*;

const LOGIN_TIMEOUT: Duration = Duration::from_secs(15);
const CATALOG_TIMEOUT: Duration = Duration::from_secs(15);
/// Upper bound for the read-only `models_cache.json` fallback.
const MAX_MODELS_CACHE_BYTES: u64 = 2 * 1024 * 1024;
/// Bound on the cache fallback read so a pathological file cannot stall discovery.
const MODELS_CACHE_TIMEOUT: Duration = Duration::from_secs(2);
const EMPTY_TURN_ERROR: &str =
    "Codex ended without completing the turn (no turn.completed event was received).";
/// Maximum simultaneously tracked agent-message item ids.
const MAX_ITEM_TEXT_IDS: usize = 256;
/// Maximum accumulated parser item-text history across all tracked items
/// (8 MiB, matching the ordinary chat event byte ceiling).
const MAX_ITEM_TEXT_BYTES: usize = 8 * 1024 * 1024;
/// Maximum hashed replay/duplicate keys retained by each parser dedup set.
const MAX_SEEN_KEYS: usize = 4_096;
/// Maximum bytes charged to retained exact dedup keys (both the set and FIFO
/// copies are charged). Oversized keys are not retained rather than hashed
/// into a shorter identifier that could alias a distinct key.
const MAX_DEDUP_KEY_BYTES: usize = 1024 * 1024;

/// Variables that could make the Codex CLI authenticate with (and bill) an API
/// key, an ambient automation token, workload identity or another provider
/// instead of the stored ChatGPT login, or redirect its endpoint away from the
/// ChatGPT subscription service. They must be removed for every invocation,
/// including `login status` and `debug models`.
const AUTH_ENV_VARS: &[&str] = &[
    // API keys, bearer/access tokens and workload identity credentials.
    "CODEX_API_KEY",
    "OPENAI_API_KEY",
    "CODEX_ACCESS_TOKEN",
    "CODEX_ACCESS_TOKENS",
    "OPENAI_ACCESS_TOKEN",
    "CODEX_CONNECTORS_TOKEN",
    "CODEX_GITHUB_PERSONAL_ACCESS_TOKEN",
    "OPENAI_IDENTITY_TOKEN",
    "OPENAI_IDENTITY_TOKEN_FILE",
    "OPENAI_IDENTITY_TOKEN_SOURCE",
    "OPENAI_FEDERATION_RULE_ID",
    "OPENAI_WORKLOAD_IDENTITY_CONTEXT",
    "OPENAI_SPIFFE_ID",
    "SPIFFE_ENDPOINT_SOCKET",
    // Account routing / billing attribution overrides.
    "OPENAI_ORG_ID",
    "OPENAI_ORGANIZATION",
    "OPENAI_PROJECT_ID",
    // Endpoint and auth-service overrides.
    "OPENAI_BASE_URL",
    "OPENAI_API_BASE",
    "OPENAI_API_BASE_URL",
    "CODEX_BASE_URL",
    "CODEX_API_BASE_URL",
    "CODEX_OPENAI_BASE_URL",
    "CODEX_AUTH_API_BASE_URL",
    "CODEX_AUTHAPI_BASE_URL",
    "CODEX_APP_SERVER_CHATGPT_BASE_URL",
    "CODEX_OSS_BASE_URL",
    "CODEX_EXEC_SERVER_URL",
    "CODEX_REFRESH_TOKEN_URL_OVERRIDE",
    "CODEX_REVOKE_TOKEN_URL_OVERRIDE",
    "CODEX_AGENT_IDENTITY_AUTHAPI_BASE_URL",
    "CODEX_AGENT_IDENTITY_JWKS_BASE_URL",
    // Alternate cloud-provider credentials.
    "AZURE_OPENAI_API_KEY",
    "AZURE_OPENAI_ENDPOINT",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
];

/// Variables that identify where the CLI stores its state rather than selecting
/// authentication or an endpoint. `CODEX_HOME` must be preserved so the CLI
/// can use the user's existing ChatGPT login from that isolated location.
const PRESERVED_ENV_VARS: &[&str] = &["CODEX_HOME", "CODEX_CA_CERTIFICATE"];

const DEFAULT_MODEL_ID: &str = "default";
const CHATGPT_LOGIN_STATUS: &str = "logged in using chatgpt";

#[derive(Clone, Debug)]
struct CodexCli {
    program: OsString,
    /// Tests pass an explicit allowlisted environment and clear the inherited
    /// process environment so real user credentials and config can never leak
    /// into fake CLI runs. Production inherits the user environment and only
    /// strips the overrides in `AUTH_ENV_VARS`.
    isolated_env: Option<Vec<(OsString, OsString)>>,
    codex_home: Option<PathBuf>,
}

fn resolve_codex_program() -> Result<OsString> {
    host::resolve_cli(host::CODEX_CLI_ENV, "codex")
        .map(|path| path.into_os_string())
        .map_err(|err| {
            anyhow!(
                "Codex CLI (`codex`) is not available: {err:#}\n\nInstall the official Codex CLI and make sure `codex` works on your PATH, or set AERO_CODEX_CLI to the executable."
            )
        })
}

impl CodexCli {
    fn from_process() -> Result<Self> {
        Self::from_process_with_home(codex_home())
    }

    /// Build the CLI with a Codex home that was already resolved for this run.
    fn from_process_with_home(codex_home: Option<PathBuf>) -> Result<Self> {
        Ok(Self {
            program: resolve_codex_program()?,
            isolated_env: None,
            codex_home,
        })
    }

    #[cfg(test)]
    fn isolated(program: PathBuf, codex_home: PathBuf, env: Vec<(OsString, OsString)>) -> Self {
        Self {
            program: program.into_os_string(),
            isolated_env: Some(env),
            codex_home: Some(codex_home),
        }
    }

    fn command<I, S>(&self, args: I) -> Result<Command>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut command = host::command_with_args(Path::new(self.program.as_os_str()), args)?;
        if let Some(env) = &self.isolated_env {
            command.env_clear();
            for (key, value) in env {
                command.env(key, value);
            }
        }
        harden_env(&mut command);
        // Keep the child, model-cache fallback and proposal preflight on the
        // same absolute Codex home even after `--cd` changes the child's cwd.
        if let Some(codex_home) = &self.codex_home {
            command.env("CODEX_HOME", codex_home);
        }
        Ok(command)
    }
}

/// Discover models exposed to the signed-in ChatGPT account.
///
/// The returned list always starts with a working `"default"` entry (which
/// makes `run` omit `--model` so Codex picks the account default). The remaining
/// entries come from `codex debug models`, with a read-only fallback to
/// `$CODEX_HOME/models_cache.json`. Model ids returned here are suggestions
/// only; any custom id can be supplied to `run`.
#[allow(dead_code)]
pub(super) fn discover(source: Source, local: &LocalConfig) -> Result<Vec<Model>> {
    let cli = CodexCli::from_process()?;
    discover_with_cancel(source, local, &cli, None)
}

pub(super) fn discover_cancellable(
    source: Source,
    local: &LocalConfig,
    cancel: Option<&CancellationHandle>,
) -> Result<Vec<Model>> {
    let cli = CodexCli::from_process()?;
    discover_with_cancel(source, local, &cli, cancel)
}

#[cfg(test)]
fn discover_with(source: Source, local: &LocalConfig, cli: &CodexCli) -> Result<Vec<Model>> {
    discover_with_cancel(source, local, cli, None)
}

fn discover_with_cancel(
    source: Source,
    local: &LocalConfig,
    cli: &CodexCli,
    cancel: Option<&CancellationHandle>,
) -> Result<Vec<Model>> {
    if !matches!(source, Source::OpenAI) {
        bail!("The Codex adapter only discovers models for the OpenAI source.");
    }
    let _ = local;
    if cancel.is_some_and(CancellationHandle::is_cancelled) {
        bail!("cancelled");
    }

    ensure_chatgpt_login(cli, cancel)?;
    if cancel.is_some_and(CancellationHandle::is_cancelled) {
        bail!("cancelled");
    }

    let mut catalog = None;
    let command = cli.command(["debug", "models"])?;
    match capture_with_cancel(command, CATALOG_TIMEOUT, cancel) {
        Ok(output) => {
            if let Ok(value) = serde_json::from_str::<Value>(&output) {
                catalog = Some(value);
            }
        }
        Err(err) if cancel.is_some_and(CancellationHandle::is_cancelled) => return Err(err),
        Err(_) => {}
    }
    if cancel.is_some_and(CancellationHandle::is_cancelled) {
        bail!("cancelled");
    }
    if catalog.is_none() {
        catalog = read_models_cache(cli, cancel);
    }
    if cancel.is_some_and(CancellationHandle::is_cancelled) {
        bail!("cancelled");
    }

    let mut models = vec![default_model()];
    if let Some(value) = catalog {
        models.extend(parse_models_catalog(&value));
    }
    Ok(models)
}

/// Global instruction filenames Codex CLI 0.175 can still load from
/// `$CODEX_HOME` even with `--ignore-user-config` and `project_doc_max_bytes=0`.
const GLOBAL_INSTRUCTIONS_FILES: &[&str] = &["AGENTS.md", "AGENTS.override.md"];

/// Fail closed before spawning for proposal requests Codex cannot safely route.
/// Resolves `CODEX_HOME` once and returns that absolute path so the proposal
/// guard and the later child launch share the same Codex home.
pub(super) fn validate_proposal(request: &Request) -> Result<Option<PathBuf>> {
    validate_proposal_request(request)?;
    let home = codex_home();
    ensure_no_global_proposal_instructions(home.as_deref())?;
    Ok(home)
}

fn validate_proposal_request(request: &Request) -> Result<()> {
    if !matches!(request.model.source, Source::OpenAI) {
        bail!("The Codex proposal path only supports OpenAI/ChatGPT models.");
    }
    normalize_model_id(&request.model.id)?;
    if request.prompt.trim().is_empty() {
        bail!("Prompt is empty.");
    }
    if request.prompt.contains('\0') {
        bail!("Prompt must not contain NUL characters.");
    }
    Ok(())
}

/// Codex CLI 0.175 has no supported per-run switch that suppresses global
/// instruction files (`$CODEX_HOME/AGENTS.md` and `AGENTS.override.md`) while
/// preserving the existing ChatGPT login; `--ignore-user-config` and
/// `project_doc_max_bytes=0` only cover user config and project files. Refuse
/// proposal runs when either file exists, checking file metadata only so no
/// instruction content or credential is read, copied, linked, or exposed.
fn ensure_no_global_proposal_instructions(codex_home: Option<&Path>) -> Result<()> {
    let Some(codex_home) = codex_home else {
        bail!(
            "ChatGPT via Codex cannot verify whether global Codex instructions exist because CODEX_HOME could not be determined (no non-empty CODEX_HOME and no home directory). Proposal runs fail closed. Use Local via Pi, Configured Pi models, or OpenCode for this proposal; Codex Ask and Build are unaffected."
        );
    };
    for filename in GLOBAL_INSTRUCTIONS_FILES {
        let path = codex_home.join(filename);
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                bail!(
                    "ChatGPT via Codex cannot verify whether global Codex instructions exist at {} ({err}). Proposal runs fail closed because Codex CLI 0.175 can still load global instructions even with proposal flags. Use Local via Pi, Configured Pi models, or OpenCode for this proposal; Codex Ask and Build are unaffected.",
                    path.display()
                );
            }
        };
        if metadata.is_dir() {
            continue;
        }
        bail!(
            "ChatGPT via Codex cannot run graph proposals while global Codex instructions exist at {}. Codex CLI 0.175 has no supported per-run flag to suppress $CODEX_HOME/AGENTS.md or AGENTS.override.md for proposals, and aero will not read, edit, copy, link, or bypass that file or your credentials. Use Local via Pi, Configured Pi models, or OpenCode for this proposal, or move that global instructions file aside yourself before using Codex proposals; Codex Ask and Build are unaffected.",
            path.display()
        );
    }
    Ok(())
}

/// Run one structurally tool-free, context-minimal proposal turn through Codex.
pub(super) fn run_proposal(
    request: &Request,
    ctx: &RunContext,
    codex_home: Option<PathBuf>,
) -> Result<()> {
    let cli = CodexCli::from_process_with_home(codex_home)?;
    match run_with_mode(request, ctx, &cli, true) {
        Ok(()) => Ok(()),
        Err(err) => {
            let text = format!("{err:#}").to_ascii_lowercase();
            if text.contains("unexpected argument")
                || text.contains("unknown option")
                || text.contains("unrecognized")
            {
                Err(err.context(
                    "Codex CLI rejected Aero's proposal flags or config overrides. Update Codex CLI (verified with 0.175.0) so proposal runs can disable tools and ambient context.",
                ))
            } else if text.contains("model unavailable") || text.contains("not found") {
                Err(err.context(
                    "Codex proposal mode could not use the selected model. Check the model ID and ChatGPT subscription login with `codex login status`.",
                ))
            } else {
                Err(err)
            }
        }
    }
}

#[cfg(test)]
fn run_proposal_with(request: &Request, ctx: &RunContext, cli: &CodexCli) -> Result<()> {
    run_with_mode(request, ctx, cli, true)
}

/// Run one non-interactive Codex turn in the request's workspace.
///
/// Text and tool activity are emitted through `ctx.emit`. Fatal failures are
/// returned as errors so the parent can emit `Event::Error` and `Event::Done`
/// exactly once.
pub(super) fn run(request: &Request, ctx: &RunContext) -> Result<()> {
    let cli = CodexCli::from_process()?;
    run_with(request, ctx, &cli)
}

fn run_with(request: &Request, ctx: &RunContext, cli: &CodexCli) -> Result<()> {
    run_with_mode(request, ctx, cli, false)
}

fn run_with_mode(
    request: &Request,
    ctx: &RunContext,
    cli: &CodexCli,
    proposal: bool,
) -> Result<()> {
    if ctx.cancelled() {
        bail!("Cancelled");
    }

    if proposal {
        validate_proposal_request(request)?;
        ensure_no_global_proposal_instructions(cli.codex_home.as_deref())?;
    }
    if let Err(err) = ensure_chatgpt_login(cli, Some(ctx)) {
        if ctx.cancelled() {
            bail!("Cancelled");
        }
        return Err(err);
    }
    if ctx.cancelled() {
        bail!("Cancelled");
    }

    if request.prompt.trim().is_empty() {
        bail!("Prompt is empty.");
    }

    let workspace = dunce::canonicalize(&request.workspace).with_context(|| {
        format!(
            "Workspace directory is not accessible: {}",
            request.workspace.display()
        )
    })?;
    if !workspace.is_dir() {
        bail!("Workspace path is not a directory: {}", workspace.display());
    }

    let model_id = normalize_model_id(&request.model.id)?;
    let prepared = prepare_images(&request.images)?;
    let command = if proposal {
        build_proposal_exec_command(cli, &workspace, model_id.as_deref(), &prepared.paths)?
    } else {
        build_exec_command(
            cli,
            request,
            &workspace,
            model_id.as_deref(),
            &prepared.paths,
        )?
    };
    let stdin = Some(request.prompt.as_bytes().to_vec());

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
        if proposal && parser.proposal_halted() {
            bail!(
                "{}",
                parser.failure.clone().unwrap_or_else(|| {
                    "Proposal request is structurally tool-free; tool execution was rejected."
                        .to_string()
                })
            );
        }
        Ok(())
    });

    // A `turn.failed` event is authoritative even if the CLI exited 0.
    if let Some(failure) = parser.failure.clone() {
        return Err(anyhow!(failure));
    }
    if ctx.cancelled() {
        return Err(anyhow!("Cancelled"));
    }

    match stream_result {
        Err(err) => {
            if let Some(last_error) = parser.last_error.clone() {
                let stream_text = format!("{err:#}");
                if stream_text.contains(&last_error) {
                    Err(err)
                } else {
                    Err(anyhow!("{last_error} ({stream_text})"))
                }
            } else {
                Err(err)
            }
        }
        Ok(()) => {
            if !parser.saw_turn_completed {
                if let Some(last_error) = parser.last_error {
                    return Err(anyhow!(last_error));
                }
                bail!("{EMPTY_TURN_ERROR}");
            }
            Ok(())
        }
    }
}

fn harden_env(command: &mut Command) {
    for name in AUTH_ENV_VARS {
        command.env_remove(name);
    }
    // Also remove any inherited `OPENAI_*`, `CODEX_*` or `AZURE_OPENAI_*`
    // override whose exact name is not in the static list above (or was added
    // by a future CLI release), while preserving the state-location variables.
    for (name, _) in std::env::vars_os() {
        if let Some(text) = name.to_str()
            && is_blocked_env_name(text)
        {
            command.env_remove(&name);
        }
    }
}

fn is_blocked_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    if AUTH_ENV_VARS.contains(&upper.as_str()) {
        return true;
    }
    if PRESERVED_ENV_VARS.contains(&upper.as_str()) {
        return false;
    }
    upper.starts_with("OPENAI_")
        || upper.starts_with("CODEX_")
        || upper.starts_with("AZURE_OPENAI_")
}

fn default_model() -> Model {
    Model {
        source: Source::OpenAI,
        id: DEFAULT_MODEL_ID.to_string(),
        label: "Default".to_string(),
    }
}

struct LoginStatusOutput {
    stdout: String,
    stderr: String,
}

/// Run `codex login status` and capture both stdout and stderr.
///
/// The official CLI writes its status line to stderr (including
/// `Logged in using ChatGPT`), so checking stdout alone would reject valid
/// logins. This mirrors the parent runner's timeout/process-group behavior while
/// keeping both streams separate from stderr diagnostics.
fn capture_login_status<C: CancellationSource + ?Sized>(
    mut command: Command,
    timeout: Duration,
    cancel: Option<&C>,
) -> Result<LoginStatusOutput> {
    let program = command.get_program().to_string_lossy().into_owned();
    let secrets = super::normalize_secrets(super::collect_command_secrets(&command));
    super::configure_child_stdio(&mut command, false);
    let control = cancel.map(CancellationSource::cancellation_handle);

    let mut active = match super::ActiveChild::spawn(
        command,
        control
            .as_ref()
            .map(|control| std::sync::Arc::clone(&control.control)),
    ) {
        Ok(active) => active,
        Err(super::SpawnFailure::Cancelled) => bail!("cancelled"),
        Err(super::SpawnFailure::Io(err)) => {
            let program = super::sanitize_text(&program, &secrets);
            bail!("failed to start `{}`: {err}", program.trim());
        }
    };

    let stdout_pipe = match active.child_mut().stdout.take() {
        Some(pipe) => pipe,
        None => {
            let _ = active.terminate_and_reap();
            let program = super::sanitize_text(&program, &secrets);
            bail!("failed to capture stdout from `{}`", program.trim());
        }
    };
    let stderr_pipe = match active.child_mut().stderr.take() {
        Some(pipe) => pipe,
        None => {
            let _ = active.terminate_and_reap();
            let program = super::sanitize_text(&program, &secrets);
            bail!("failed to capture stderr from `{}`", program.trim());
        }
    };

    let stdout_worker = match spawn_login_status_stdout(stdout_pipe) {
        Ok(worker) => worker,
        Err(err) => {
            let _ = active.terminate_and_reap();
            let program = super::sanitize_text(&program, &secrets);
            bail!(
                "failed to start output reader for `{}`: {err}",
                program.trim()
            );
        }
    };
    let stderr_worker = match spawn_login_status_stderr(stderr_pipe) {
        Ok(worker) => worker,
        Err(err) => {
            stdout_worker.signal_stop();
            let _ = active.terminate_and_reap();
            let _ = stdout_worker.join();
            let program = super::sanitize_text(&program, &secrets);
            bail!(
                "failed to start error reader for `{}`: {err}",
                program.trim()
            );
        }
    };

    let deadline = Instant::now().checked_add(timeout);
    let mut status = None;
    let mut wait_error: Option<std::io::Error> = None;
    let mut timed_out = false;
    let mut cancelled = false;
    let mut last_poll: Option<Instant> = None;

    loop {
        if control
            .as_ref()
            .is_some_and(CancellationHandle::is_cancelled)
        {
            cancelled = true;
            break;
        }
        let now = Instant::now();
        if deadline.is_some_and(|deadline| now >= deadline) {
            timed_out = true;
            break;
        }
        if last_poll.is_none_or(|last| now.duration_since(last) >= Duration::from_millis(10)) {
            last_poll = Some(now);
            match active.poll_exit() {
                Ok(Some(exit)) => {
                    status = Some(exit);
                    break;
                }
                Ok(None) => {}
                Err(err) => {
                    wait_error = Some(err);
                    break;
                }
            }
        }
        let sleep_for = match deadline {
            Some(deadline) => deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(10)),
            None => Duration::from_millis(10),
        };
        if !sleep_for.is_zero() {
            std::thread::sleep(sleep_for);
        }
    }

    if status.is_none() {
        match active.terminate_and_reap() {
            Ok(exit) => {
                if !timed_out && !cancelled {
                    status = Some(exit);
                }
            }
            Err(err) => {
                if wait_error.is_none() && !timed_out && !cancelled {
                    wait_error = Some(err);
                }
            }
        }
    }
    drop(active);

    let not_cancelled = !cancelled
        && !control
            .as_ref()
            .is_some_and(CancellationHandle::is_cancelled);
    let drain_deadline = if status.is_some() && !timed_out && not_cancelled && wait_error.is_none()
    {
        let grace = Instant::now().checked_add(super::CAPTURE_DRAIN_GRACE);
        match (deadline, grace) {
            (Some(deadline), Some(grace)) => Some(deadline.min(grace)),
            (Some(deadline), None) => Some(deadline),
            (None, Some(grace)) => Some(grace),
            (None, None) => None,
        }
    } else {
        None
    };
    if let Some(drain_deadline) = drain_deadline {
        let _ = stdout_worker.wait_done_until(drain_deadline);
        let _ = stderr_worker.wait_done_until(drain_deadline);
    } else {
        stdout_worker.signal_stop();
        stderr_worker.signal_stop();
    }
    let stdout_raw = stdout_worker.join().unwrap_or_default();
    let stderr_raw = stderr_worker.join().unwrap_or_default();
    let stdout = super::sanitize_text(&stdout_raw, &secrets);
    let stderr = super::sanitize_text(&stderr_raw, &secrets);

    if cancelled
        || control
            .as_ref()
            .is_some_and(CancellationHandle::is_cancelled)
    {
        bail!("cancelled");
    }
    if timed_out {
        let mut message = format!(
            "command `{}` timed out after {timeout:?}",
            super::sanitize_text(&program, &secrets).trim()
        );
        let detail = stderr.trim();
        if !detail.is_empty() {
            message.push_str("\nstderr:\n");
            message.push_str(&preview(detail, 500));
        }
        bail!("{message}");
    }
    if let Some(err) = wait_error {
        bail!(
            "command `{}` failed: {err}",
            super::sanitize_text(&program, &secrets).trim()
        );
    }
    let Some(exit) = status else {
        bail!(
            "command `{}` ended without an exit status",
            super::sanitize_text(&program, &secrets).trim()
        );
    };
    if !exit.success() {
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        let mut message = format!(
            "command `{}` {}",
            super::sanitize_text(&program, &secrets).trim(),
            super::describe_exit_status(exit)
        );
        if !detail.is_empty() {
            message.push_str(": ");
            message.push_str(&preview(detail, 500));
        }
        bail!("{message}");
    }

    Ok(LoginStatusOutput { stdout, stderr })
}

const MAX_LOGIN_STATUS_BYTES: usize = 64 * 1024;

fn spawn_login_status_stdout(
    mut stdout: std::process::ChildStdout,
) -> io::Result<super::PipeWorker<String>> {
    super::set_pipe_nonblocking(&stdout)?;
    super::PipeWorker::spawn("aero-login-stdout", move |stop| {
        read_pipe_limited(&mut stdout, MAX_LOGIN_STATUS_BYTES, &stop)
    })
}

fn spawn_login_status_stderr(
    mut stderr: std::process::ChildStderr,
) -> io::Result<super::PipeWorker<String>> {
    super::set_pipe_nonblocking(&stderr)?;
    super::PipeWorker::spawn("aero-login-stderr", move |stop| {
        read_pipe_limited(&mut stderr, MAX_LOGIN_STATUS_BYTES, &stop)
    })
}

#[cfg(unix)]
fn read_pipe_limited<R: Read + std::os::fd::AsRawFd>(
    pipe: &mut R,
    max_bytes: usize,
    stop: &std::sync::atomic::AtomicBool,
) -> String {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match super::read_pipe_chunk(pipe, &mut chunk, stop) {
            Ok(Some(0)) | Ok(None) => break,
            Ok(Some(len)) => {
                let room = max_bytes.saturating_sub(bytes.len());
                if room > 0 {
                    let take = room.min(len);
                    bytes.extend_from_slice(&chunk[..take]);
                }
                // Keep draining an oversized stream so the child cannot block
                // on a full pipe; the retained output stays bounded.
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(not(unix))]
fn read_pipe_limited<R: Read>(
    pipe: &mut R,
    max_bytes: usize,
    stop: &std::sync::atomic::AtomicBool,
) -> String {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match super::read_pipe_chunk(pipe, &mut chunk, stop) {
            Ok(Some(0)) | Ok(None) => break,
            Ok(Some(len)) => {
                let room = max_bytes.saturating_sub(bytes.len());
                if room > 0 {
                    let take = room.min(len);
                    bytes.extend_from_slice(&chunk[..take]);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Check the official CLI login status without reading credential files.
fn ensure_chatgpt_login<C: CancellationSource + ?Sized>(
    cli: &CodexCli,
    cancel: Option<&C>,
) -> Result<()> {
    let control = cancel.map(CancellationSource::cancellation_handle);
    if control
        .as_ref()
        .is_some_and(CancellationHandle::is_cancelled)
    {
        bail!("cancelled");
    }
    let command = cli.command(["login", "status"])?;

    let output = match capture_login_status(command, LOGIN_TIMEOUT, control.as_ref()) {
        Ok(output) => {
            if control
                .as_ref()
                .is_some_and(CancellationHandle::is_cancelled)
            {
                bail!("cancelled");
            }
            output
        }
        Err(err) => {
            bail!(
                "Could not verify a ChatGPT subscription login with `codex login status` ({err:#}). \
                 Make sure the official Codex CLI (`codex`) is installed and run `codex login` to sign in \
                 with your ChatGPT account. aero only uses a ChatGPT/Codex subscription login and never \
                 falls back to API-key authentication."
            );
        }
    };

    let combined = format!("{}\n{}", output.stdout, output.stderr);
    if parse_chatgpt_login_status(&combined) {
        return Ok(());
    }

    let status = if combined.trim().is_empty() {
        "no status output".to_string()
    } else {
        preview(&combined, 300)
    };
    bail!(
        "ChatGPT subscription login required: `codex login status` reported \"{status}\". \
         Run `codex login` and sign in with your ChatGPT account. aero does not use API-key or \
         token authentication, so it will not silently bill an API key."
    );
}

/// Accept only an unambiguous ChatGPT subscription status.
///
/// The whole status output must be exactly the single `Logged in using ChatGPT`
/// line (case-insensitive, surrounding whitespace allowed). Extra status lines,
/// API-key/token/workload-identity statuses, or mixed output are rejected rather
/// than guessed at, because proceeding in an ambiguous auth state could let the
/// CLI switch login methods or silently bill an API key.
fn parse_chatgpt_login_status(output: &str) -> bool {
    let mut lines = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let Some(line) = lines.next() else {
        return false;
    };
    line.eq_ignore_ascii_case(CHATGPT_LOGIN_STATUS) && lines.next().is_none()
}

/// Resolve `CODEX_HOME` once to an absolute path. The Codex child runs with
/// `--cd <workspace>`, so an unresolved relative `CODEX_HOME` would point at a
/// different directory for the child than for cached-model loading and the
/// proposal instruction preflight. Relative values are resolved against the
/// process working directory here and the absolute path is passed to the child.
fn resolve_codex_home(raw: Option<&OsStr>, cwd: &Path, home_dir: Option<&Path>) -> Option<PathBuf> {
    let configured = raw
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir.map(|home| home.join(".codex")))?;
    if configured.is_absolute() {
        Some(configured)
    } else {
        Some(cwd.join(configured))
    }
}

fn codex_home() -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    let raw = std::env::var_os("CODEX_HOME");
    let home = dirs::home_dir();
    resolve_codex_home(raw.as_deref(), &cwd, home.as_deref())
}

fn models_cache_metadata_is_safe(metadata: &std::fs::Metadata) -> bool {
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

/// Open the cache without following symlinks/reparse points and without
/// blocking on FIFOs. The pre-open metadata check avoids side effects; the
/// opened handle is revalidated to close race gaps.
fn open_models_cache_no_follow(path: &Path) -> Option<std::fs::File> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !models_cache_metadata_is_safe(&metadata) || metadata.len() > MAX_MODELS_CACHE_BYTES {
        return None;
    }
    let mut options = std::fs::OpenOptions::new();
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
    let file = options.open(path).ok()?;
    let opened = file.metadata().ok()?;
    if !models_cache_metadata_is_safe(&opened) || opened.len() > MAX_MODELS_CACHE_BYTES {
        return None;
    }
    Some(file)
}

fn read_models_cache_bytes(
    path: &Path,
    cancel: Option<&CancellationHandle>,
    timeout: Duration,
) -> Option<Vec<u8>> {
    if cancel.is_some_and(CancellationHandle::is_cancelled) {
        return None;
    }
    let deadline = Instant::now().checked_add(timeout);
    let mut file = open_models_cache_no_follow(path)?;
    let max_bytes = usize::try_from(MAX_MODELS_CACHE_BYTES).ok()?;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        if cancel.is_some_and(CancellationHandle::is_cancelled) {
            return None;
        }
        if deadline.is_none_or(|deadline| Instant::now() >= deadline) {
            return None;
        }
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(len) => {
                if bytes.len().saturating_add(len) > max_bytes {
                    return None;
                }
                bytes.extend_from_slice(&chunk[..len]);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    if cancel.is_some_and(CancellationHandle::is_cancelled)
        || deadline.is_some_and(|deadline| Instant::now() >= deadline)
    {
        return None;
    }
    Some(bytes)
}

/// Read only the model cache; never touch `auth.json` or any credential store.
fn read_models_cache(cli: &CodexCli, cancel: Option<&CancellationHandle>) -> Option<Value> {
    let path = cli.codex_home.as_ref()?.join("models_cache.json");
    let bytes = read_models_cache_bytes(&path, cancel, MODELS_CACHE_TIMEOUT)?;
    let content = std::str::from_utf8(&bytes).ok()?;
    serde_json::from_str(content).ok()
}

fn parse_models_catalog(value: &Value) -> Vec<Model> {
    let entries = value
        .get("models")
        .and_then(Value::as_array)
        .or_else(|| value.as_array());

    let mut rows: Vec<(i64, String, String)> = Vec::new();
    let mut seen = HashSet::new();

    if let Some(entries) = entries {
        for entry in entries {
            let Some(slug) = entry
                .get("slug")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|slug| !slug.is_empty())
            else {
                continue;
            };
            if slug.eq_ignore_ascii_case(DEFAULT_MODEL_ID) || !is_valid_model_id(slug) {
                continue;
            }

            let visibility = entry
                .get("visibility")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if visibility.eq_ignore_ascii_case("hide") || visibility.eq_ignore_ascii_case("hidden")
            {
                continue;
            }
            if !seen.insert(slug.to_string()) {
                continue;
            }

            let label = entry
                .get("display_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .unwrap_or(slug)
                .to_string();
            let priority = entry
                .get("priority")
                .and_then(Value::as_i64)
                .unwrap_or(i64::MAX);
            rows.push((priority, slug.to_string(), label));
        }
    }

    rows.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.2.to_lowercase().cmp(&b.2.to_lowercase()))
            .then_with(|| a.1.cmp(&b.1))
    });

    rows.into_iter()
        .map(|(_, id, label)| Model {
            source: Source::OpenAI,
            id,
            label,
        })
        .collect()
}

fn is_valid_model_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 512
        && !id.starts_with('-')
        && !id
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
}

/// Resolve a user-selected or custom model id for `--model`.
///
/// `default`, empty, and whitespace-only ids map to `None` (omit `--model`).
fn normalize_model_id(id: &str) -> Result<Option<String>> {
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(DEFAULT_MODEL_ID) {
        return Ok(None);
    }
    if !is_valid_model_id(trimmed) {
        bail!(
            "Invalid Codex model id: model ids must not start with '-', contain whitespace or \
             control characters, or exceed 512 bytes."
        );
    }
    Ok(Some(trimmed.to_string()))
}

fn build_exec_command(
    cli: &CodexCli,
    request: &Request,
    workspace: &Path,
    model_id: Option<&str>,
    image_paths: &[PathBuf],
) -> Result<Command> {
    let sandbox = match &request.access {
        Access::Ask => "read-only",
        Access::Build => "workspace-write",
    };

    let mut args: Vec<OsString> = vec![
        "exec".into(),
        "--json".into(),
        "--ephemeral".into(),
        "--skip-git-repo-check".into(),
        "--sandbox".into(),
        sandbox.into(),
        "--cd".into(),
        workspace.as_os_str().to_os_string(),
        "--ignore-user-config".into(),
        "--config".into(),
        "approval_policy=\"never\"".into(),
        "--color".into(),
        "never".into(),
    ];

    if let Some(model_id) = model_id {
        // `--model=<id>` keeps even unusual custom ids in the value position.
        args.push(format!("--model={model_id}").into());
    }
    // Options stay before the final `-` stdin prompt marker so Codex reads the
    // prompt from stdin and never mistakes a generated image path for it.
    for path in image_paths {
        args.push("--image".into());
        args.push(path.as_os_str().to_os_string());
    }
    args.push("-".into());
    let mut command = cli.command(args)?;
    command.current_dir(workspace);
    Ok(command)
}

/// Config overrides that remove Codex's built-in tool families and ambient
/// context as supported by Codex CLI 0.175. `--ignore-user-config` skips
/// `$CODEX_HOME/config.toml`, `--ignore-rules` skips execpolicy rules, and
/// `--ephemeral` avoids session files. Project instructions, environment
/// context, app/collaboration instructions, web search, request-user-input,
/// update-plan, view-image, shell/unified-exec and permission-request tool
/// features are disabled; runtime parser rejection is the final backstop.
const PROPOSAL_CONFIG_OVERRIDES: &[&str] = &[
    "approval_policy=\"never\"",
    "tools.web_search=\"disabled\"",
    "tools.experimental_request_user_input.enabled=false",
    "tools.update_plan.enabled=false",
    "features.shell_tool=false",
    "features.unified_exec=false",
    "features.view_image=false",
    "features.standalone_web_search=false",
    "features.request_permissions_tool=false",
    "features.apply_patch_freeform=false",
    "features.multi_agent=false",
    "features.multi_agent_v2=false",
    "features.code_mode=false",
    "features.image_generation=false",
    "features.tool_suggest=false",
    "experimental_use_unified_exec_tool=false",
    "include_apps_instructions=false",
    "include_collaboration_mode_instructions=false",
    "include_environment_context=false",
    "include_permissions_instructions=false",
    "project_doc_max_bytes=0",
    "project_doc_fallback_filenames=[]",
];

fn build_proposal_exec_command(
    cli: &CodexCli,
    workspace: &Path,
    model_id: Option<&str>,
    image_paths: &[PathBuf],
) -> Result<Command> {
    let mut args: Vec<OsString> = vec![
        "exec".into(),
        "--json".into(),
        "--ephemeral".into(),
        "--skip-git-repo-check".into(),
        "--sandbox".into(),
        "read-only".into(),
        "--cd".into(),
        workspace.as_os_str().to_os_string(),
        "--ignore-user-config".into(),
        "--ignore-rules".into(),
    ];
    for override_value in PROPOSAL_CONFIG_OVERRIDES {
        args.push("--config".into());
        args.push((*override_value).into());
    }
    args.push("--color".into());
    args.push("never".into());

    if let Some(model_id) = model_id {
        args.push(format!("--model={model_id}").into());
    }
    for path in image_paths {
        args.push("--image".into());
        args.push(path.as_os_str().to_os_string());
    }
    args.push("-".into());
    let mut command = cli.command(args)?;
    command.current_dir(workspace);
    Ok(command)
}

struct PreparedImages {
    _dir: Option<OwnedTempDir>,
    _files: Vec<TempPath>,
    paths: Vec<PathBuf>,
}

fn attachment_name(attachment: &Attachment) -> &str {
    let name = attachment.name.trim();
    if name.is_empty() { "image" } else { name }
}

fn prepare_images(attachments: &[Attachment]) -> Result<PreparedImages> {
    if attachments.is_empty() {
        return Ok(PreparedImages {
            _dir: None,
            _files: Vec::new(),
            paths: Vec::new(),
        });
    }

    let dir = private_owned_tempdir("aero-codex-")
        .context("Could not create a secure temporary directory for image attachments.")?;
    let mut files = Vec::with_capacity(attachments.len());
    let mut paths = Vec::with_capacity(attachments.len());

    for attachment in attachments {
        let name = attachment_name(attachment);
        let bytes = decode_image_payload(attachment);
        if bytes.is_empty() {
            bail!("Image attachment \"{name}\" is empty.");
        }
        let extension = image_extension(attachment, &bytes);
        let mut file = private_tempfile_in(dir.path(), "aero-image-", &format!(".{extension}"))
            .with_context(|| {
                format!("Could not create a temporary image file for attachment \"{name}\".")
            })?;
        file.write_all(&bytes).with_context(|| {
            format!("Could not write image attachment \"{name}\" to a temporary file.")
        })?;
        file.flush()
            .with_context(|| format!("Could not flush image attachment \"{name}\"."))?;
        let temp_path = file.into_temp_path();
        paths.push(temp_path.to_path_buf());
        files.push(temp_path);
    }

    Ok(PreparedImages {
        _dir: Some(dir),
        _files: files,
        paths,
    })
}

fn decode_image_payload(attachment: &Attachment) -> Vec<u8> {
    let raw = attachment.bytes.as_slice();
    if image_extension_from_magic(raw).is_some() {
        return raw.to_vec();
    }
    if let Some(decoded) = decode_data_url(raw) {
        return decoded;
    }
    if let Some(decoded) = decode_base64_text(raw)
        && image_extension_from_magic(&decoded).is_some()
    {
        return decoded;
    }
    raw.to_vec()
}

fn decode_data_url(bytes: &[u8]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(bytes).ok()?.trim();
    if !text
        .as_bytes()
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"data:"))
    {
        return None;
    }
    let lowered = text.to_ascii_lowercase();
    let marker = ";base64,";
    let index = lowered.find(marker)?;
    let payload = &text[index + marker.len()..];
    let decoded = decode_base64_str(payload)?;
    if decoded.is_empty() {
        None
    } else {
        Some(decoded)
    }
}

fn decode_base64_text(bytes: &[u8]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(bytes).ok()?;
    decode_base64_str(text)
}

fn decode_base64_str(text: &str) -> Option<Vec<u8>> {
    let compact: String = text
        .chars()
        .filter(|character| !character.is_ascii_whitespace())
        .collect();
    if compact.len() < 16 {
        return None;
    }
    if !compact.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=' | b'-' | b'_')
    }) {
        return None;
    }
    let trimmed = compact.trim_end_matches('=');
    if trimmed.len() % 4 == 1 {
        return None;
    }
    if compact.contains('-') || compact.contains('_') {
        URL_SAFE_NO_PAD.decode(trimmed).ok()
    } else {
        STANDARD_NO_PAD.decode(trimmed).ok()
    }
}

fn image_extension(attachment: &Attachment, bytes: &[u8]) -> &'static str {
    if let Some(extension) = image_extension_from_magic(bytes) {
        return extension;
    }
    if let Some(extension) = extension_from_mime(&attachment.mime) {
        return extension;
    }
    if let Some(extension) = extension_from_name(&attachment.name) {
        return extension;
    }
    "png"
}

fn image_extension_from_magic(bytes: &[u8]) -> Option<&'static str> {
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
    let mime = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match mime.as_str() {
        "image/png" => Some("png"),
        "image/jpeg" | "image/jpg" | "image/pjpeg" => Some("jpg"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        "image/bmp" | "image/x-ms-bmp" => Some("bmp"),
        "image/tiff" | "image/tif" => Some("tiff"),
        _ => None,
    }
}

fn extension_from_name(name: &str) -> Option<&'static str> {
    let extension = Path::new(name).extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "png" => Some("png"),
        "jpg" | "jpeg" => Some("jpg"),
        "webp" => Some("webp"),
        "gif" => Some("gif"),
        "bmp" => Some("bmp"),
        "tif" | "tiff" => Some("tiff"),
        _ => None,
    }
}

fn preview(text: &str, max_chars: usize) -> String {
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() <= max_chars {
        compact
    } else {
        let mut result: String = compact.chars().take(max_chars.saturating_sub(3)).collect();
        result.push_str("...");
        result
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItemPhase {
    Started,
    Updated,
    Completed,
}

/// Bounded parser text history keyed by agent-message item id.
#[derive(Default)]
struct ItemTextHistory {
    entries: HashMap<String, String>,
    order: VecDeque<String>,
    bytes: usize,
}

impl ItemTextHistory {
    /// Item ids are retained twice (map key + FIFO order entry), so charge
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

    /// Append `chunk` to `key` in place while keeping ids (including both
    /// retained key copies) and bytes bounded. An oversized key is simply not
    /// remembered for snapshot comparison, never aliased to another id.
    /// Returns true when the chunk is retained for snapshot comparison.
    fn append(&mut self, key: &str, chunk: &str) -> bool {
        if chunk.is_empty() {
            return true;
        }
        let key_cost = Self::key_cost(key);
        let Some(new_entry_cost) = key_cost.checked_add(chunk.len()) else {
            self.remove(key);
            return false;
        };
        if new_entry_cost > MAX_ITEM_TEXT_BYTES {
            self.remove(key);
            return false;
        }

        if self.entries.contains_key(key) {
            let fits = self
                .entries
                .get(key)
                .and_then(|value| value.len().checked_add(chunk.len()))
                .and_then(|value_len| key_cost.checked_add(value_len))
                .is_some_and(|cost| cost <= MAX_ITEM_TEXT_BYTES);
            if !fits {
                self.remove(key);
                return false;
            }
            if let Some(value) = self.entries.get_mut(key) {
                value.push_str(chunk);
                self.bytes = self.bytes.saturating_add(chunk.len());
            }
            while self.bytes > MAX_ITEM_TEXT_BYTES {
                if !self.evict_oldest() {
                    break;
                }
            }
            return self.entries.contains_key(key);
        }

        while self.entries.len() >= MAX_ITEM_TEXT_IDS {
            if !self.evict_oldest() {
                break;
            }
        }
        while self.bytes.saturating_add(new_entry_cost) > MAX_ITEM_TEXT_BYTES {
            if !self.evict_oldest() {
                break;
            }
        }
        if self.bytes.saturating_add(new_entry_cost) <= MAX_ITEM_TEXT_BYTES {
            self.bytes += new_entry_cost;
            self.order.push_back(key.to_string());
            self.entries.insert(key.to_string(), chunk.to_string());
            return true;
        }
        false
    }
}

/// Bounded exact-key set with FIFO eviction for replay/duplicate suppression.
/// Keys are retained verbatim (never collapsed to a hash/prefix that could
/// alias two distinct ids); the byte budget includes both stored copies.
struct BoundedSeen {
    seen: HashSet<String>,
    order: VecDeque<String>,
    bytes: usize,
    capacity: usize,
}

impl BoundedSeen {
    fn new(capacity: usize) -> Self {
        Self {
            seen: HashSet::new(),
            order: VecDeque::new(),
            bytes: 0,
            capacity,
        }
    }

    fn contains(&self, value: &str) -> bool {
        self.seen.contains(value)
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

/// Incremental parser for `codex exec --json` NDJSON output.
struct StreamParser {
    forbid_tools: bool,
    proposal_tool_violation: Option<String>,
    proposal_item_violation: Option<String>,
    /// Text emitted so far for each agent message item id.
    item_text: ItemTextHistory,
    /// Completed item ids already handled, to suppress duplicate completion
    /// events for the same item without suppressing identical text from a
    /// distinct item id.
    completed_items: BoundedSeen,
    /// Completed id-less messages already emitted (hashed, bounded).
    completed_without_id: BoundedSeen,
    reasoning_seen: BoundedSeen,
    tool_started: BoundedSeen,
    tool_completed: BoundedSeen,
    web_seen: BoundedSeen,
    /// Last non-fatal error/warning text reported by the stream.
    last_error: Option<String>,
    /// Fatal failure reported by `turn.failed`.
    failure: Option<String>,
    saw_turn_completed: bool,
}

impl Default for StreamParser {
    fn default() -> Self {
        Self {
            forbid_tools: false,
            proposal_tool_violation: None,
            proposal_item_violation: None,
            item_text: ItemTextHistory::default(),
            completed_items: BoundedSeen::new(MAX_SEEN_KEYS),
            completed_without_id: BoundedSeen::new(MAX_SEEN_KEYS),
            reasoning_seen: BoundedSeen::new(MAX_SEEN_KEYS),
            tool_started: BoundedSeen::new(MAX_SEEN_KEYS),
            tool_completed: BoundedSeen::new(MAX_SEEN_KEYS),
            web_seen: BoundedSeen::new(MAX_SEEN_KEYS),
            last_error: None,
            failure: None,
            saw_turn_completed: false,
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

    #[cfg(test)]
    fn proposal_tool_violation(&self) -> Option<&str> {
        self.proposal_tool_violation.as_deref()
    }

    #[cfg(test)]
    fn proposal_item_violation(&self) -> Option<&str> {
        self.proposal_item_violation.as_deref()
    }

    fn proposal_halted(&self) -> bool {
        self.proposal_tool_violation.is_some() || self.proposal_item_violation.is_some()
    }

    fn reject_proposal_item(&mut self, detail: &str) {
        if self.failure.is_none() {
            self.proposal_item_violation = Some(detail.to_string());
            self.failure = Some(format!(
                "Proposal request was stopped because Codex reported {detail}; proposal requests are structurally tool-free and only accept non-tool agent message, reasoning, and safe metadata items, so the item was rejected."
            ));
        }
    }

    fn block_proposal_tool(&mut self, name: &str) {
        let name = if name.trim().is_empty() {
            "tool".to_string()
        } else {
            name.trim().to_string()
        };
        if self.proposal_tool_violation.is_none() {
            self.proposal_tool_violation = Some(name.clone());
            self.failure = Some(format!(
                "Proposal request was stopped because Codex reported an attempted tool execution ({name}); proposal requests are structurally tool-free and the attempted tool was rejected."
            ));
        }
    }

    fn handle_line(&mut self, line: &str, emit: &mut impl FnMut(Event)) {
        if self.failure.is_some() {
            return;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        // stdout is JSONL in --json mode, but ignore any stray diagnostics.
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        let Some(kind) = value.get("type").and_then(Value::as_str) else {
            return;
        };
        if self.forbid_tools && codex_event_is_tool(kind, value.get("item")) {
            let name = value
                .get("item")
                .and_then(Value::as_object)
                .and_then(|item| {
                    item.get("type")
                        .or_else(|| item.get("tool"))
                        .or_else(|| item.get("command"))
                        .and_then(Value::as_str)
                })
                .unwrap_or(kind);
            self.block_proposal_tool(name);
            return;
        }

        match kind {
            "item.started" => self.handle_item_event(&value, ItemPhase::Started, emit),
            "item.updated" => self.handle_item_event(&value, ItemPhase::Updated, emit),
            "item.completed" => self.handle_item_event(&value, ItemPhase::Completed, emit),
            "turn.completed" => {
                self.saw_turn_completed = true;
            }
            "turn.failed" => {
                let message = event_error_message(&value)
                    .or_else(|| self.last_error.clone())
                    .unwrap_or_else(|| "Codex turn failed.".to_string());
                self.failure = Some(message);
            }
            "error" => {
                if let Some(message) = event_error_message(&value) {
                    self.last_error = Some(message);
                }
            }
            // thread.started, turn.started, and unknown future events are ignored.
            _ => {}
        }
    }

    fn handle_item_event(&mut self, event: &Value, phase: ItemPhase, emit: &mut impl FnMut(Event)) {
        let Some(item) = event.get("item").filter(|item| item.is_object()) else {
            if self.forbid_tools {
                self.reject_proposal_item("a malformed item event without an item object");
            }
            return;
        };
        let Some(kind) = item
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|kind| !kind.is_empty())
        else {
            if self.forbid_tools {
                self.reject_proposal_item("a malformed item event without a non-empty string type");
            }
            return;
        };
        if self.forbid_tools {
            if codex_item_is_tool(kind) {
                let name = item
                    .get("tool")
                    .or_else(|| item.get("command"))
                    .and_then(Value::as_str)
                    .unwrap_or(kind);
                self.block_proposal_tool(name);
                return;
            }
            if !codex_proposal_item_is_allowed(kind) {
                self.reject_proposal_item(&format!(
                    "an item of type '{kind}' that is not on the proposal non-tool allowlist"
                ));
                return;
            }
            if let Err(reason) = validate_proposal_item(kind, item) {
                self.reject_proposal_item(&format!("a malformed '{kind}' item ({reason})"));
                return;
            }
        }
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty());

        match kind {
            "agent_message" => self.handle_agent_message(phase, id, item, emit),
            "reasoning" => self.handle_reasoning(phase, item, emit),
            "command_execution" => self.handle_command(phase, id, item, emit),
            "file_change" => self.handle_file_change(phase, id, item, emit),
            "mcp_tool_call" => self.handle_mcp_tool_call(phase, id, item, emit),
            "web_search" => self.handle_web_search(phase, id, item, emit),
            "collab_tool_call" => self.handle_collab_tool_call(phase, id, item, emit),
            "tool_call" => self.handle_generic_tool(phase, id, item, emit),
            "error" => self.handle_item_error(item, emit),
            // todo_list, hook_prompt, function_call_output, sub_agent_activity,
            // and unknown future item types are intentionally silent.
            _ => {}
        }
    }

    fn handle_agent_message(
        &mut self,
        phase: ItemPhase,
        id: Option<&str>,
        item: &Value,
        emit: &mut impl FnMut(Event),
    ) {
        match phase {
            ItemPhase::Started | ItemPhase::Updated => {
                let Some(id) = id else {
                    return;
                };
                if let Some(delta) = item
                    .get("delta")
                    .and_then(Value::as_str)
                    .filter(|delta| !delta.is_empty())
                {
                    self.push_text_delta(id, delta, emit);
                } else if let Some(text) = item.get("text").and_then(Value::as_str) {
                    self.push_text_snapshot(id, text, emit);
                }
            }
            ItemPhase::Completed => {
                if let Some(text) = item.get("text").and_then(Value::as_str) {
                    self.complete_text(id, text, emit);
                } else if let Some(delta) = item
                    .get("delta")
                    .and_then(Value::as_str)
                    .filter(|delta| !delta.is_empty())
                    && let Some(id) = id
                {
                    self.complete_delta(id, delta, emit);
                }
            }
        }
    }

    fn push_text_delta(&mut self, id: &str, delta: &str, emit: &mut impl FnMut(Event)) {
        if delta.is_empty() || self.completed_items.contains(id) {
            return;
        }
        self.item_text.append(id, delta);
        emit(Event::Text(delta.to_string()));
    }

    fn complete_delta(&mut self, id: &str, delta: &str, emit: &mut impl FnMut(Event)) {
        if delta.is_empty() || self.completed_items.contains(id) {
            return;
        }
        self.item_text.append(id, delta);
        self.item_text.remove(id);
        self.completed_items.insert(id);
        emit(Event::Text(delta.to_string()));
    }

    fn push_text_snapshot(&mut self, id: &str, snapshot: &str, emit: &mut impl FnMut(Event)) {
        if snapshot.is_empty() || self.completed_items.contains(id) {
            return;
        }
        let chunk = match self.item_text.get(id) {
            Some(previous) if snapshot == previous || previous.starts_with(snapshot) => None,
            Some(previous) => snapshot
                .strip_prefix(previous)
                .map(str::to_string)
                .or_else(|| Some(snapshot.to_string())),
            None => Some(snapshot.to_string()),
        };
        if let Some(chunk) = chunk
            && !chunk.is_empty()
        {
            self.item_text.append(id, &chunk);
            emit(Event::Text(chunk));
        }
    }

    fn complete_text(&mut self, id: Option<&str>, text: &str, emit: &mut impl FnMut(Event)) {
        if text.trim().is_empty() {
            return;
        }
        let Some(id) = id else {
            // Only id-less identical completions are suppressed; distinct
            // item ids with identical assistant text are legitimate messages.
            if self.completed_without_id.insert(text) {
                emit(Event::Text(text.to_string()));
            }
            return;
        };
        if self.completed_items.contains(id) {
            return;
        }

        let chunk = match self.item_text.get(id) {
            Some(previous) if !previous.is_empty() => {
                if text == previous || previous.starts_with(text) {
                    None
                } else if let Some(rest) = text.strip_prefix(previous) {
                    Some(rest.to_string())
                } else {
                    Some(text.to_string())
                }
            }
            _ => Some(text.to_string()),
        };
        self.item_text.remove(id);
        self.completed_items.insert(id);
        if let Some(chunk) = chunk
            && !chunk.is_empty()
        {
            emit(Event::Text(chunk));
        }
    }

    fn handle_reasoning(&mut self, phase: ItemPhase, item: &Value, emit: &mut impl FnMut(Event)) {
        if phase != ItemPhase::Completed {
            return;
        }
        let Some(text) = item
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
        else {
            return;
        };
        if self.reasoning_seen.insert(text) {
            emit(Event::Status(format!("Reasoning: {}", preview(text, 300))));
        }
    }

    fn handle_command(
        &mut self,
        phase: ItemPhase,
        id: Option<&str>,
        item: &Value,
        emit: &mut impl FnMut(Event),
    ) {
        let command = item
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|command| !command.is_empty())
            .unwrap_or("command");
        let default_status = if phase == ItemPhase::Completed {
            "completed"
        } else {
            "in_progress"
        };
        let status = item
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|status| !status.is_empty())
            .unwrap_or(default_status);
        let exit_code = item.get("exit_code").and_then(Value::as_i64);
        let key = item_key(id, || format!("command:{command}:{status}"));

        if status == "in_progress" {
            if self.tool_started.insert(format!("command-start:{key}")) {
                emit(Event::Tool(format!(
                    "Running command: {}",
                    preview(command, 300)
                )));
            }
            return;
        }
        if !self.tool_completed.insert(format!("command-end:{key}")) {
            return;
        }

        let label = match status {
            "failed" => "Command failed",
            "declined" => "Command declined",
            "completed" | "succeeded" => "Command completed",
            _ => "Command finished",
        };
        let mut line = label.to_string();
        if let Some(code) = exit_code {
            line.push_str(&format!(" (exit code {code})"));
        }
        line.push_str(": ");
        line.push_str(&preview(command, 300));

        let failed = status == "failed" || exit_code.is_some_and(|code| code != 0);
        if failed
            && let Some(output) = item
                .get("aggregated_output")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|output| !output.is_empty())
        {
            line.push_str(" - ");
            line.push_str(&preview(output, 200));
        }
        emit(Event::Tool(line));
    }

    fn handle_file_change(
        &mut self,
        phase: ItemPhase,
        id: Option<&str>,
        item: &Value,
        emit: &mut impl FnMut(Event),
    ) {
        let summary = summarize_changes(item.get("changes").and_then(Value::as_array));
        let default_status = if phase == ItemPhase::Completed {
            "completed"
        } else {
            "in_progress"
        };
        let status = item
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|status| !status.is_empty())
            .unwrap_or(default_status);
        let key = item_key(id, || format!("file:{summary}:{status}"));

        if status == "in_progress" {
            if self.tool_started.insert(format!("file-start:{key}")) {
                emit(Event::Tool(format!("Applying file changes: {summary}")));
            }
            return;
        }
        if !self.tool_completed.insert(format!("file-end:{key}")) {
            return;
        }
        let line = if status == "failed" {
            format!("File change failed: {summary}")
        } else {
            format!("File changes applied: {summary}")
        };
        emit(Event::Tool(line));
    }

    fn handle_mcp_tool_call(
        &mut self,
        phase: ItemPhase,
        id: Option<&str>,
        item: &Value,
        emit: &mut impl FnMut(Event),
    ) {
        let server = item
            .get("server")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|server| !server.is_empty())
            .unwrap_or("mcp");
        let tool = item
            .get("tool")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|tool| !tool.is_empty())
            .unwrap_or("tool");
        let default_status = if phase == ItemPhase::Completed {
            "completed"
        } else {
            "in_progress"
        };
        let status = item
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|status| !status.is_empty())
            .unwrap_or(default_status);
        let key = item_key(id, || format!("mcp:{server}.{tool}"));

        if status == "in_progress" {
            if self.tool_started.insert(format!("mcp-start:{key}")) {
                emit(Event::Tool(format!("Calling tool {server}.{tool}")));
            }
            return;
        }
        if !self.tool_completed.insert(format!("mcp-end:{key}")) {
            return;
        }
        let error = message_from_error(item.get("error"));
        let line = if status == "failed" || error.is_some() {
            match error {
                Some(message) => format!("Tool {server}.{tool} failed: {}", preview(&message, 240)),
                None => format!("Tool {server}.{tool} failed"),
            }
        } else {
            format!("Tool {server}.{tool} completed")
        };
        emit(Event::Tool(line));
    }

    fn handle_web_search(
        &mut self,
        phase: ItemPhase,
        id: Option<&str>,
        item: &Value,
        emit: &mut impl FnMut(Event),
    ) {
        let query = item
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|query| !query.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                item.get("action")
                    .and_then(|action| {
                        action
                            .get("query")
                            .or_else(|| action.get("url"))
                            .and_then(Value::as_str)
                    })
                    .map(str::trim)
                    .filter(|query| !query.is_empty())
                    .map(ToOwned::to_owned)
            });
        let Some(query) = query else {
            // Some streams only include the query on completion; wait for it.
            if phase == ItemPhase::Completed
                && self
                    .web_seen
                    .insert(item_key(id, || "web:search".to_string()))
            {
                emit(Event::Tool("Web search".to_string()));
            }
            return;
        };
        let key = item_key(id, || format!("web:{query}"));
        if self.web_seen.insert(key) {
            emit(Event::Tool(format!("Web search: {}", preview(&query, 240))));
        }
    }

    fn handle_collab_tool_call(
        &mut self,
        phase: ItemPhase,
        id: Option<&str>,
        item: &Value,
        emit: &mut impl FnMut(Event),
    ) {
        let tool = item
            .get("tool")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|tool| !tool.is_empty())
            .unwrap_or("sub-agent");
        let default_status = if phase == ItemPhase::Completed {
            "completed"
        } else {
            "in_progress"
        };
        let status = item
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|status| !status.is_empty())
            .unwrap_or(default_status);
        let key = item_key(id, || format!("collab:{tool}"));

        if status == "in_progress" {
            if self.tool_started.insert(format!("collab-start:{key}")) {
                let mut line = format!("Sub-agent tool {tool} started");
                if let Some(prompt) = item
                    .get("prompt")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|prompt| !prompt.is_empty())
                {
                    line.push_str(": ");
                    line.push_str(&preview(prompt, 160));
                }
                emit(Event::Tool(line));
            }
        } else if self.tool_completed.insert(format!("collab-end:{key}")) {
            emit(Event::Tool(format!("Sub-agent tool {tool} {status}")));
        }
    }

    fn handle_generic_tool(
        &mut self,
        _phase: ItemPhase,
        id: Option<&str>,
        item: &Value,
        emit: &mut impl FnMut(Event),
    ) {
        let Some(tool) = item
            .get("tool")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|tool| !tool.is_empty())
        else {
            return;
        };
        let key = item_key(id, || format!("tool:{tool}"));
        if self.tool_started.insert(format!("generic-tool:{key}")) {
            emit(Event::Tool(format!("Tool: {}", preview(tool, 200))));
        }
    }

    fn handle_item_error(&mut self, item: &Value, emit: &mut impl FnMut(Event)) {
        let Some(message) = item
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|message| !message.is_empty())
        else {
            return;
        };
        let severity = item.get("severity").and_then(Value::as_str).unwrap_or("");
        if severity.eq_ignore_ascii_case("warning") {
            emit(Event::Status(format!(
                "Codex warning: {}",
                preview(message, 300)
            )));
        } else {
            self.last_error = Some(message.to_string());
            emit(Event::Status(format!("Codex: {}", preview(message, 300))));
        }
    }

    #[cfg(test)]
    fn outcome(&self) -> Result<()> {
        if let Some(failure) = &self.failure {
            return Err(anyhow!(failure.clone()));
        }
        if !self.saw_turn_completed {
            if let Some(last_error) = &self.last_error {
                return Err(anyhow!(last_error.clone()));
            }
            bail!("{EMPTY_TURN_ERROR}");
        }
        Ok(())
    }
}

fn codex_item_is_tool(kind: &str) -> bool {
    matches!(
        kind,
        "command_execution"
            | "file_change"
            | "mcp_tool_call"
            | "web_search"
            | "collab_tool_call"
            | "tool_call"
            | "function_call"
            | "custom_tool_call"
            | "local_shell_call"
            | "view_image"
            | "image_generation"
            | "computer_use"
            | "patch_apply"
            | "function_call_output"
            | "sub_agent_activity"
    ) || kind.contains("tool_call")
        || kind.contains("exec_command")
}

/// Proposal mode accepts only explicitly non-tool item types. `error` and
/// `todo_list` are safe metadata, `reasoning` is status-only, and
/// `agent_message` is the only source of proposal text. Everything else,
/// including tool outputs and unknown future item kinds, fails closed.
fn codex_proposal_item_is_allowed(kind: &str) -> bool {
    matches!(kind, "agent_message" | "reasoning" | "error" | "todo_list")
}

fn validate_proposal_item(kind: &str, item: &Value) -> std::result::Result<(), &'static str> {
    let Some(object) = item.as_object() else {
        return Err("item is not an object");
    };
    if let Some(id) = object.get("id")
        && !id.is_string()
    {
        return Err("item id is not a string");
    }
    match kind {
        "agent_message" => {
            if let Some(phase) = object.get("phase")
                && !phase.is_string()
            {
                return Err("agent_message phase is not a string");
            }
            for field in ["text", "delta"] {
                if let Some(value) = object.get(field)
                    && !value.is_string()
                    && !value.is_null()
                {
                    return Err(match field {
                        "text" => "agent_message text is not a string",
                        _ => "agent_message delta is not a string",
                    });
                }
            }
        }
        "reasoning" => {
            if let Some(text) = object.get("text")
                && !text.is_string()
                && !text.is_null()
            {
                return Err("reasoning text is not a string");
            }
        }
        "error" => {
            for field in ["message", "severity"] {
                if let Some(value) = object.get(field)
                    && !value.is_string()
                {
                    return Err(match field {
                        "message" => "error message is not a string",
                        _ => "error severity is not a string",
                    });
                }
            }
        }
        "todo_list" => {
            if let Some(items) = object.get("items")
                && !items.is_array()
            {
                return Err("todo_list items is not an array");
            }
        }
        _ => return Err("item type is not on the proposal allowlist"),
    }
    Ok(())
}

fn codex_event_is_tool(kind: &str, item: Option<&Value>) -> bool {
    if matches!(kind, "item.started" | "item.updated" | "item.completed") {
        return item
            .and_then(|item| item.get("type"))
            .and_then(Value::as_str)
            .is_some_and(codex_item_is_tool);
    }
    let lower = kind.to_ascii_lowercase();
    matches!(
        kind,
        "exec_command_begin"
            | "exec_command_end"
            | "exec_command_output_delta"
            | "terminal_interaction"
            | "view_image_tool_call"
            | "web_search_begin"
            | "web_search_end"
            | "image_generation_begin"
            | "image_generation_end"
            | "apply_patch_approval_request"
            | "patch_apply_begin"
            | "patch_apply_updated"
            | "patch_apply_end"
            | "exec_approval_request"
            | "request_permissions"
            | "request_user_input"
            | "dynamic_tool_call_request"
            | "dynamic_tool_call_response"
            | "mcp_tool_call_begin"
            | "mcp_tool_call_end"
            | "collab_agent_spawn_begin"
            | "collab_agent_spawn_end"
            | "collab_agent_interaction_begin"
            | "collab_agent_interaction_end"
            | "collab_waiting_begin"
            | "collab_waiting_end"
            | "collab_close_begin"
            | "collab_close_end"
            | "collab_resume_begin"
            | "collab_resume_end"
            | "sub_agent_activity"
            | "turn_diff"
            | "function_call"
            | "custom_tool_call"
            | "local_shell_call"
            | "web_search_call"
            | "image_generation_call"
            | "mcp_tool_call"
    ) || lower.contains("tool_call")
        || lower.contains("exec_command")
}

fn item_key(id: Option<&str>, fallback: impl FnOnce() -> String) -> String {
    match id {
        Some(id) => id.to_string(),
        None => fallback(),
    }
}

fn summarize_changes(changes: Option<&Vec<Value>>) -> String {
    let mut parts = Vec::new();
    if let Some(changes) = changes {
        for change in changes {
            let path = change
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .unwrap_or("?");
            let kind = change
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|kind| !kind.is_empty())
                .unwrap_or("update");
            parts.push(format!("{kind} {path}"));
        }
    }
    if parts.is_empty() {
        "no file details".to_string()
    } else {
        preview(&parts.join(", "), 300)
    }
}

fn message_from_error(error: Option<&Value>) -> Option<String> {
    let error = error?;
    if let Some(text) = error.as_str() {
        let text = text.trim();
        if !text.is_empty() {
            return Some(text.to_string());
        }
    }
    let message = error.get("message").and_then(Value::as_str)?.trim();
    if message.is_empty() {
        None
    } else {
        Some(message.to_string())
    }
}

fn event_error_message(value: &Value) -> Option<String> {
    message_from_error(value.get("error")).or_else(|| {
        let message = value.get("message").and_then(Value::as_str)?.trim();
        if message.is_empty() {
            None
        } else {
            Some(message.to_string())
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sample_request(access: Access, model_id: &str) -> Request {
        Request {
            model: Model {
                source: Source::OpenAI,
                id: model_id.to_string(),
                label: "Model".to_string(),
            },
            workspace: PathBuf::from("/tmp/aero-workspace"),
            prompt: "hello".to_string(),
            images: Vec::new(),
            access,
            local: LocalConfig {
                base_url: String::new(),
                key_env: String::new(),
            },
        }
    }

    fn collect_events(parser: &mut StreamParser, lines: &[&str]) -> Vec<(String, String)> {
        let mut events = Vec::new();
        for line in lines {
            parser.handle_line(line, &mut |event| {
                let tagged = match event {
                    Event::Text(text) => ("text", text),
                    Event::Tool(tool) => ("tool", tool),
                    Event::Status(status) => ("status", status),
                    Event::Error(error) => ("error", error),
                    Event::Done => ("done", String::new()),
                };
                events.push((tagged.0.to_string(), tagged.1));
            });
        }
        events
    }

    fn kinds(events: &[(String, String)], kind: &str) -> Vec<String> {
        events
            .iter()
            .filter(|(event_kind, _)| event_kind == kind)
            .map(|(_, value)| value.clone())
            .collect()
    }

    fn text_of(events: &[(String, String)]) -> String {
        kinds(events, "text").join("")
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

    fn png_bytes() -> Vec<u8> {
        vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4]
    }

    #[test]
    fn catalog_parser_filters_hidden_models_and_orders_by_priority() {
        let catalog = serde_json::json!({
            "models": [
                {"slug": "hidden-first", "display_name": "Hidden", "visibility": "hide", "priority": 1},
                {"slug": "second-model", "display_name": "Second Model", "visibility": "list", "priority": 5},
                {"slug": "first-model", "visibility": "list", "priority": 2},
                {"slug": "first-model", "display_name": "Duplicate", "visibility": "list", "priority": 1},
                {"slug": "default", "display_name": "Reserved", "visibility": "list", "priority": 0},
                {"slug": "--bad", "display_name": "Bad", "visibility": "list", "priority": 0},
                {"slug": "bad slug", "display_name": "Bad", "visibility": "list", "priority": 0},
                {"slug": "no-priority", "display_name": "", "visibility": "list"}
            ]
        });
        let models = parse_models_catalog(&catalog);
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, vec!["first-model", "second-model", "no-priority"]);
        assert_eq!(models[0].label, "first-model");
        assert_eq!(models[1].label, "Second Model");
        assert!(matches!(models[0].source, Source::OpenAI));
    }

    #[test]
    fn catalog_parser_accepts_bare_array() {
        let catalog = serde_json::json!([
            {"slug": "solo", "display_name": "Solo", "visibility": "list"}
        ]);
        let models = parse_models_catalog(&catalog);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "solo");
    }

    #[test]
    fn model_ids_default_and_custom() {
        assert_eq!(normalize_model_id("default").unwrap(), None);
        assert_eq!(normalize_model_id("  Default  ").unwrap(), None);
        assert_eq!(normalize_model_id("   ").unwrap(), None);
        assert_eq!(
            normalize_model_id("  gpt-6.3-astra  ").unwrap().as_deref(),
            Some("gpt-6.3-astra")
        );
        assert_eq!(
            normalize_model_id("custom/my-model").unwrap().as_deref(),
            Some("custom/my-model")
        );
        assert!(normalize_model_id("bad\nmodel").is_err());
        assert!(normalize_model_id("bad\0model").is_err());
        assert!(normalize_model_id("bad model").is_err());
        assert!(normalize_model_id("--dangerously-bypass").is_err());
        assert!(normalize_model_id(&"x".repeat(600)).is_err());
    }

    #[test]
    fn login_status_requires_unambiguous_chatgpt_subscription() {
        assert!(parse_chatgpt_login_status("Logged in using ChatGPT\n"));
        assert!(parse_chatgpt_login_status(
            "  logged in using chatgpt  \r\n\n"
        ));

        for rejected in [
            "",
            "no status output",
            "Not logged in\n",
            "Logged in using an API key\n",
            "Logged in using access token\n",
            "Logged in using personal access token\n",
            "Logged in using workload identity\n",
            "Logged in using Amazon Bedrock API key\n",
            "Logged in using ChatGPT\nLogged in using an API key\n",
            "Not logged in\nLogged in using ChatGPT\n",
            "Logged in using ChatGPT (but not really)\n",
            "not logged in using chatgpt\n",
        ] {
            assert!(
                !parse_chatgpt_login_status(rejected),
                "expected ambiguous/non-ChatGPT status to be rejected: {rejected:?}"
            );
        }
    }

    #[test]
    fn exec_command_sets_sandbox_model_images_and_environment() {
        let workspace = PathBuf::from("/tmp/aero workspace");
        let images = vec![PathBuf::from("/tmp/aero-image-1.png")];
        let cli = CodexCli {
            program: OsString::from("codex"),
            isolated_env: None,
            codex_home: None,
        };

        let ask = sample_request(Access::Ask, "gpt-6.3-astra");
        let command =
            build_exec_command(&cli, &ask, &workspace, Some("gpt-6.3-astra"), &images).unwrap();
        assert_eq!(command.get_program(), "codex");
        assert_eq!(command.get_current_dir(), Some(workspace.as_path()));
        let args = args_of(&command);
        assert_eq!(
            args,
            vec![
                "exec",
                "--json",
                "--ephemeral",
                "--skip-git-repo-check",
                "--sandbox",
                "read-only",
                "--cd",
                "/tmp/aero workspace",
                "--ignore-user-config",
                "--config",
                "approval_policy=\"never\"",
                "--color",
                "never",
                "--model=gpt-6.3-astra",
                "--image",
                "/tmp/aero-image-1.png",
                "-",
            ]
        );
        assert!(!args.iter().any(|arg| arg.contains("dangerously-bypass")));
        assert!(!args.contains(&"--trust".to_string()));
        assert!(!args.contains(&"--with-api-key".to_string()));
        assert!(!args.contains(&"--with-access-token".to_string()));
        assert!(
            !args
                .iter()
                .any(|arg| arg.contains("forced_login") || arg.contains("login_method")),
            "exec must not force or alter the configured login method"
        );

        let envs: HashMap<String, Option<String>> = command
            .get_envs()
            .filter_map(|(key, value)| {
                key.to_str().map(|key| {
                    (
                        key.to_string(),
                        value.map(|value| value.to_string_lossy().into_owned()),
                    )
                })
            })
            .collect();
        for variable in AUTH_ENV_VARS {
            assert!(
                envs.get(*variable).is_some_and(Option::is_none),
                "expected {variable} to be removed"
            );
        }
        for variable in [
            "OPENAI_BASE_URL",
            "OPENAI_API_BASE",
            "OPENAI_API_BASE_URL",
            "CODEX_BASE_URL",
            "CODEX_OSS_BASE_URL",
            "AZURE_OPENAI_API_KEY",
            "AZURE_OPENAI_ENDPOINT",
        ] {
            assert!(
                envs.get(variable).is_some_and(Option::is_none),
                "expected endpoint/credential override {variable} to be removed"
            );
        }
        for variable in PRESERVED_ENV_VARS {
            assert!(
                !envs.get(*variable).is_some_and(Option::is_none),
                "expected {variable} to be preserved"
            );
        }
        assert!(
            !envs
                .iter()
                .any(|(_, value)| value.as_deref().is_some_and(|value| !value.is_empty())),
            "no dummy credentials or environment values should be injected"
        );

        let build = sample_request(Access::Build, "default");
        let command = build_exec_command(&cli, &build, &workspace, None, &[]).unwrap();
        let args = args_of(&command);
        let sandbox = args.iter().position(|arg| arg == "--sandbox").unwrap();
        assert_eq!(args[sandbox + 1], "workspace-write");
        assert!(!args.iter().any(|arg| arg.starts_with("--model=")));
        assert!(!args.iter().any(|arg| arg == "--image"));
        assert_eq!(args.last().map(String::as_str), Some("-"));
    }

    #[test]
    fn image_payload_accepts_raw_data_url_and_plain_base64() {
        let png = png_bytes();
        let encoded = base64::engine::general_purpose::STANDARD.encode(&png);

        let raw = Attachment {
            name: "raw".to_string(),
            mime: "image/png".to_string(),
            bytes: png.clone(),
        };
        assert_eq!(decode_image_payload(&raw), png);
        assert_eq!(image_extension(&raw, &png), "png");

        let data_url = Attachment {
            name: "pasted".to_string(),
            mime: "image/png".to_string(),
            bytes: format!("data:image/png;base64,{encoded}").into_bytes(),
        };
        assert_eq!(decode_image_payload(&data_url), png);

        let plain = Attachment {
            name: "pasted".to_string(),
            mime: "image/png".to_string(),
            bytes: encoded.into_bytes(),
        };
        assert_eq!(decode_image_payload(&plain), png);

        let not_base64 = Attachment {
            name: "note.txt".to_string(),
            mime: "text/plain".to_string(),
            bytes: b"hello, this is not an image".to_vec(),
        };
        assert_eq!(
            decode_image_payload(&not_base64),
            b"hello, this is not an image".to_vec()
        );
    }

    #[test]
    fn image_extension_prefers_magic_then_mime_then_name() {
        let jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 0];
        let by_magic = Attachment {
            name: "photo.png".to_string(),
            mime: "image/png".to_string(),
            bytes: jpeg.clone(),
        };
        assert_eq!(image_extension(&by_magic, &jpeg), "jpg");

        let opaque = vec![1, 2, 3, 4];
        let by_mime = Attachment {
            name: "photo.bin".to_string(),
            mime: "image/webp".to_string(),
            bytes: opaque.clone(),
        };
        assert_eq!(image_extension(&by_mime, &opaque), "webp");

        let by_name = Attachment {
            name: "diagram.PNG".to_string(),
            mime: "application/octet-stream".to_string(),
            bytes: opaque.clone(),
        };
        assert_eq!(image_extension(&by_name, &opaque), "png");

        let unknown = Attachment {
            name: "../evil.sh".to_string(),
            mime: "application/octet-stream".to_string(),
            bytes: opaque.clone(),
        };
        assert_eq!(image_extension(&unknown, &opaque), "png");
    }

    #[test]
    fn prepare_images_writes_temp_files_and_removes_them_on_drop() {
        let png = png_bytes();
        let attachments = vec![
            Attachment {
                name: "../../secret.png".to_string(),
                mime: "image/png".to_string(),
                bytes: png.clone(),
            },
            Attachment {
                name: "second".to_string(),
                mime: "image/jpeg".to_string(),
                bytes: vec![0xFF, 0xD8, 0xFF, 0xE0, 9, 9],
            },
        ];
        let prepared = prepare_images(&attachments).unwrap();
        assert_eq!(prepared.paths.len(), 2);
        let first_path = prepared.paths[0].clone();
        let second_path = prepared.paths[1].clone();
        assert!(first_path.extension().is_some_and(|ext| ext == "png"));
        assert!(second_path.extension().is_some_and(|ext| ext == "jpg"));
        assert_eq!(std::fs::read(&first_path).unwrap(), png);
        assert_eq!(
            std::fs::read(&second_path).unwrap(),
            vec![0xFF, 0xD8, 0xFF, 0xE0, 9, 9]
        );
        assert!(!first_path.to_string_lossy().contains("secret"));

        let parent_dir = first_path.parent().unwrap().to_path_buf();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(&parent_dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "image temp root must be 0700");
            for path in [&first_path, &second_path] {
                let file_mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
                assert_eq!(file_mode, 0o600, "image temp file must be 0600");
            }
        }

        drop(prepared);
        assert!(!first_path.exists());
        assert!(!second_path.exists());
        assert!(!parent_dir.exists());
    }

    #[test]
    fn prepare_images_rejects_empty_attachment() {
        let attachment = Attachment {
            name: "empty.png".to_string(),
            mime: "image/png".to_string(),
            bytes: Vec::new(),
        };
        let error = prepare_images(&[attachment]).err().unwrap();
        assert!(error.to_string().contains("empty"));
    }

    #[test]
    fn parser_emits_tool_activity_and_final_text() {
        let lines = [
            r#"{"type":"thread.started","thread_id":"thread-1"}"#,
            r#"{"type":"turn.started"}"#,
            r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"ls -la","aggregated_output":"","exit_code":null,"status":"in_progress"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"ls -la","aggregated_output":"README.md\n","exit_code":0,"status":"completed"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"All done.","phase":"final_answer"}}"#,
            r#"{"type":"turn.completed","usage":{"input_tokens":10,"cached_input_tokens":0,"output_tokens":5,"reasoning_output_tokens":0}}"#,
        ];
        let mut parser = StreamParser::default();
        let events = collect_events(&mut parser, &lines);
        assert!(parser.outcome().is_ok());
        assert!(parser.failure.is_none());

        let tools = kinds(&events, "tool");
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0], "Running command: ls -la");
        assert_eq!(tools[1], "Command completed (exit code 0): ls -la");

        let texts = kinds(&events, "text");
        assert_eq!(texts, vec!["All done."]);
        assert!(kinds(&events, "done").is_empty());
        assert!(kinds(&events, "error").is_empty());
    }

    #[test]
    fn parser_deduplicates_streamed_and_repeated_agent_text() {
        let lines = [
            r#"{"type":"item.updated","item":{"id":"item_1","type":"agent_message","text":"Hel"}}"#,
            r#"{"type":"item.updated","item":{"id":"item_1","type":"agent_message","text":"Hello"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"Hello world"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"Hello world"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"Hello world"}}"#,
            r#"{"type":"turn.completed","usage":{}}"#,
        ];
        let mut parser = StreamParser::default();
        let events = collect_events(&mut parser, &lines);
        assert!(parser.outcome().is_ok());
        // Same-item duplicate completion is suppressed, but a distinct item id
        // with identical assistant text is a distinct message and is emitted.
        assert_eq!(text_of(&events), "Hello worldHello world");
        assert_eq!(
            kinds(&events, "text"),
            vec!["Hel", "lo", " world", "Hello world"]
        );

        // Delta-style updates dedupe against the same item's completion, while
        // a distinct completed item still emits its text.
        let delta_lines = [
            r#"{"type":"item.updated","item":{"id":"m1","type":"agent_message","delta":"Hel"}}"#,
            r#"{"type":"item.updated","item":{"id":"m1","type":"agent_message","delta":"lo"}}"#,
            r#"{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"Hello"}}"#,
            r#"{"type":"item.completed","item":{"id":"m2","type":"agent_message","text":"Hello"}}"#,
            r#"{"type":"turn.completed","usage":{}}"#,
        ];
        let mut parser = StreamParser::default();
        let events = collect_events(&mut parser, &delta_lines);
        assert_eq!(text_of(&events), "HelloHello");
        assert_eq!(kinds(&events, "text"), vec!["Hel", "lo", "Hello"]);

        let completed_only = [
            r#"{"type":"item.completed","item":{"id":"a","type":"agent_message","text":"Same"}}"#,
            r#"{"type":"item.completed","item":{"id":"a","type":"agent_message","text":"Same"}}"#,
            r#"{"type":"item.completed","item":{"id":"b","type":"agent_message","text":"Same"}}"#,
            r#"{"type":"turn.completed","usage":{}}"#,
        ];
        let mut parser = StreamParser::default();
        let events = collect_events(&mut parser, &completed_only);
        // Same-id duplicate completion once; separate item ids both emit "Same".
        assert_eq!(kinds(&events, "text"), vec!["Same", "Same"]);
    }

    #[test]
    fn parser_history_is_bounded_and_cleaned_up_after_completion() {
        let mut parser = StreamParser::default();
        for index in 0..(MAX_ITEM_TEXT_IDS + 25) {
            let line = format!(
                r#"{{"type":"item.updated","item":{{"id":"item_{index}","type":"agent_message","text":"x"}}}}"#
            );
            parser.handle_line(&line, &mut |_| {});
        }
        assert!(parser.item_text.entries.len() <= MAX_ITEM_TEXT_IDS);
        assert!(parser.item_text.bytes <= MAX_ITEM_TEXT_BYTES);
        let charged: usize = parser
            .item_text
            .entries
            .iter()
            .map(|(key, value)| key.len() * 2 + value.len())
            .sum();
        assert_eq!(
            parser.item_text.bytes, charged,
            "item text bytes must charge both retained key copies"
        );

        // A single oversized item is not retained without bound.
        let huge = "y".repeat(MAX_ITEM_TEXT_BYTES + 1);
        parser.item_text.append("huge", &huge);
        assert!(parser.item_text.bytes <= MAX_ITEM_TEXT_BYTES);
        assert!(parser.item_text.get("huge").is_none());

        // Completion removes the per-item accumulated text and suppresses only
        // duplicate completions of the same id.
        let lines = [
            r#"{"type":"item.updated","item":{"id":"m1","type":"agent_message","text":"Hel"}}"#,
            r#"{"type":"item.updated","item":{"id":"m1","type":"agent_message","text":"Hello"}}"#,
            r#"{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"Hello"}}"#,
            r#"{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"Hello"}}"#,
            r#"{"type":"turn.completed","usage":{}}"#,
        ];
        let events = collect_events(&mut parser, &lines);
        assert!(parser.item_text.get("m1").is_none());
        assert!(parser.completed_items.contains("m1"));
        assert_eq!(kinds(&events, "text"), vec!["Hel", "lo"]);

        // Dedup sets stay bounded and exactly keyed under bursts.
        for index in 0..(MAX_SEEN_KEYS + 20) {
            assert!(parser.reasoning_seen.insert(format!("reason-{index}")));
        }
        assert!(parser.reasoning_seen.seen.len() <= MAX_SEEN_KEYS);
        assert!(parser.reasoning_seen.order.len() <= MAX_SEEN_KEYS);
        let seen_bytes: usize = parser
            .reasoning_seen
            .seen
            .iter()
            .map(|key| key.len() * 2)
            .sum();
        assert_eq!(parser.reasoning_seen.bytes, seen_bytes);
        assert!(parser.reasoning_seen.bytes <= MAX_DEDUP_KEY_BYTES);
    }

    #[test]
    fn item_text_ids_are_byte_charged_and_distinct_long_ids_never_alias() {
        let mut parser = StreamParser::default();
        let prefix = "p".repeat(32 * 1024);
        for index in 0..(MAX_ITEM_TEXT_IDS + 32) {
            let line = format!(
                r#"{{"type":"item.updated","item":{{"id":"{prefix}-{index}","type":"agent_message","text":"x"}}}}"#
            );
            parser.handle_line(&line, &mut |_| {});
        }
        assert!(parser.item_text.entries.len() <= MAX_ITEM_TEXT_IDS);
        assert!(parser.item_text.bytes <= MAX_ITEM_TEXT_BYTES);
        let charged: usize = parser
            .item_text
            .entries
            .iter()
            .map(|(key, value)| key.len() * 2 + value.len())
            .sum();
        assert_eq!(parser.item_text.bytes, charged);
        assert_eq!(parser.item_text.order.len(), parser.item_text.entries.len());
        assert!(
            parser
                .item_text
                .order
                .iter()
                .all(|key| parser.item_text.entries.contains_key(key))
        );

        // An id too long to retain is dropped from history rather than
        // truncated/hashed onto another id.
        let oversized = "h".repeat(MAX_ITEM_TEXT_BYTES / 2 + 1);
        let mut history = ItemTextHistory::default();
        assert!(!history.append(&oversized, "x"));
        assert!(history.entries.is_empty());
        assert_eq!(history.bytes, 0);
        assert!(history.order.is_empty());

        // Distinct long ids sharing a huge prefix remain distinct, while a
        // duplicate snapshot of the same retained long id is suppressed.
        let id_a = format!("{}a", "z".repeat(16 * 1024));
        let id_b = format!("{}b", "z".repeat(16 * 1024));
        let line_a = format!(
            r#"{{"type":"item.updated","item":{{"id":"{id_a}","type":"agent_message","text":"Same"}}}}"#
        );
        let line_b = format!(
            r#"{{"type":"item.updated","item":{{"id":"{id_b}","type":"agent_message","text":"Same"}}}}"#
        );
        let complete = r#"{"type":"turn.completed","usage":{}}"#;
        let events = collect_events(
            &mut parser,
            &[line_a.as_str(), line_b.as_str(), line_a.as_str(), complete],
        );
        assert_eq!(kinds(&events, "text"), vec!["Same", "Same"]);
        assert!(parser.item_text.entries.contains_key(&id_a));
        assert!(parser.item_text.entries.contains_key(&id_b));
        assert_eq!(
            parser
                .item_text
                .order
                .iter()
                .filter(|key| *key == &id_a || *key == &id_b)
                .count(),
            2
        );
    }

    #[test]
    fn parser_fails_on_turn_failed_even_when_exit_was_zero() {
        let lines = [
            r#"{"type":"thread.started","thread_id":"t"}"#,
            r#"{"type":"turn.started"}"#,
            r#"{"type":"item.completed","item":{"id":"item_0","type":"error","message":"Model metadata missing"}}"#,
            r#"{"type":"error","message":"The model is not supported on this account."}"#,
            r#"{"type":"turn.failed","error":{"message":"The model is not supported on this account."}}"#,
        ];
        let mut parser = StreamParser::default();
        let events = collect_events(&mut parser, &lines);
        assert!(parser.failure.is_some());
        let error = parser.outcome().err().unwrap().to_string();
        assert_eq!(error, "The model is not supported on this account.");
        assert!(kinds(&events, "error").is_empty());
        assert!(kinds(&events, "done").is_empty());
    }

    #[test]
    fn parser_fails_without_turn_completion() {
        let lines = [
            r#"{"type":"thread.started","thread_id":"t"}"#,
            r#"{"type":"turn.started"}"#,
            r#"{"type":"error","message":"Reconnecting failed: 401 Unauthorized"}"#,
        ];
        let mut parser = StreamParser::default();
        collect_events(&mut parser, &lines);
        assert!(parser.failure.is_none());
        let error = parser.outcome().err().unwrap().to_string();
        assert!(error.contains("401 Unauthorized"));

        let mut empty = StreamParser::default();
        collect_events(
            &mut empty,
            &[r#"{"type":"thread.started","thread_id":"t"}"#],
        );
        let error = empty.outcome().err().unwrap().to_string();
        assert!(error.contains("without completing the turn"));
    }

    #[test]
    fn parser_ignores_noise_and_non_fatal_warnings() {
        let lines = [
            "Reading additional input from stdin...",
            "not json at all",
            "",
            r#"{"type":"thread.started","thread_id":"t"}"#,
            r#"{"type":"item.completed","item":{"id":"w1","type":"error","severity":"warning","message":"Config warning"}}"#,
            r#"{"type":"item.completed","item":{"id":"w2","type":"error","message":"model rerouted: a -> b"}}"#,
            r#"{"type":"item.completed","item":{"id":"r1","type":"reasoning","text":"Considering options"}}"#,
            r#"{"type":"item.completed","item":{"id":"t1","type":"todo_list","items":[{"text":"Step","completed":false}]}}"#,
            r#"{"type":"future.event","payload":{"x":1}}"#,
            r#"{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"Final answer"}}"#,
            r#"{"type":"turn.completed","usage":{}}"#,
        ];
        let mut parser = StreamParser::default();
        let events = collect_events(&mut parser, &lines);
        assert!(parser.outcome().is_ok());
        assert_eq!(kinds(&events, "text"), vec!["Final answer"]);
        let statuses = kinds(&events, "status");
        assert_eq!(statuses.len(), 3);
        assert!(statuses[0].contains("Config warning"));
        assert!(statuses[1].contains("model rerouted"));
        assert!(statuses[2].contains("Considering options"));
        assert!(kinds(&events, "tool").is_empty());
    }

    #[test]
    fn parser_emits_failed_command_mcp_file_and_search_activity() {
        let lines = [
            r#"{"type":"item.started","item":{"id":"c1","type":"command_execution","command":"cargo test","aggregated_output":"","exit_code":null,"status":"in_progress"}}"#,
            r#"{"type":"item.completed","item":{"id":"c1","type":"command_execution","command":"cargo test","aggregated_output":"assertion failed\nmore output","exit_code":101,"status":"failed"}}"#,
            r#"{"type":"item.completed","item":{"id":"f1","type":"file_change","changes":[{"path":"src/lib.rs","kind":"update"},{"path":"src/new.rs","kind":"add"}],"status":"completed"}}"#,
            r#"{"type":"item.started","item":{"id":"mcp1","type":"mcp_tool_call","server":"docs","tool":"search","arguments":{},"status":"in_progress"}}"#,
            r#"{"type":"item.completed","item":{"id":"mcp1","type":"mcp_tool_call","server":"docs","tool":"search","arguments":{},"result":{"content":[]},"error":null,"status":"completed"}}"#,
            r#"{"type":"item.started","item":{"id":"mcp2","type":"mcp_tool_call","server":"docs","tool":"fetch","arguments":{},"status":"in_progress"}}"#,
            r#"{"type":"item.completed","item":{"id":"mcp2","type":"mcp_tool_call","server":"docs","tool":"fetch","arguments":{},"result":null,"error":{"message":"not found"},"status":"failed"}}"#,
            r#"{"type":"item.started","item":{"id":"w1","type":"web_search","query":"rust 2024"}}"#,
            r#"{"type":"item.completed","item":{"id":"w1","type":"web_search","query":"rust 2024","results":[]}}"#,
            r#"{"type":"item.completed","item":{"id":"col1","type":"collab_tool_call","tool":"spawn_agent","sender_thread_id":"t","receiver_thread_ids":["c"],"prompt":"inspect","agents_states":{},"status":"completed"}}"#,
            r#"{"type":"item.completed","item":{"id":"gen1","type":"tool_call","tool":"image_generation"}}"#,
            r#"{"type":"turn.completed","usage":{}}"#,
        ];
        let mut parser = StreamParser::default();
        let events = collect_events(&mut parser, &lines);
        assert!(parser.outcome().is_ok());
        let tools = kinds(&events, "tool");
        assert_eq!(
            tools,
            vec![
                "Running command: cargo test",
                "Command failed (exit code 101): cargo test - assertion failed more output",
                "File changes applied: update src/lib.rs, add src/new.rs",
                "Calling tool docs.search",
                "Tool docs.search completed",
                "Calling tool docs.fetch",
                "Tool docs.fetch failed: not found",
                "Web search: rust 2024",
                "Sub-agent tool spawn_agent completed",
                "Tool: image_generation",
            ]
        );
    }

    #[test]
    fn proposal_command_disables_tools_and_ambient_context() {
        let workspace = PathBuf::from("/tmp/aero proposal workspace");
        let cli = CodexCli {
            program: OsString::from("codex"),
            isolated_env: None,
            codex_home: None,
        };
        let command = build_proposal_exec_command(
            &cli,
            &workspace,
            Some("gpt-6.3-astra"),
            &[PathBuf::from("/tmp/aero-image-1.png")],
        )
        .unwrap();
        assert_eq!(command.get_program(), "codex");
        assert_eq!(command.get_current_dir(), Some(workspace.as_path()));
        let args = args_of(&command);
        assert_eq!(
            &args[0..4],
            ["exec", "--json", "--ephemeral", "--skip-git-repo-check"]
        );
        assert_eq!(arg_after(&args, "--sandbox"), Some("read-only"));
        assert_eq!(
            arg_after(&args, "--cd"),
            Some("/tmp/aero proposal workspace")
        );
        assert!(args.contains(&"--ignore-user-config".to_string()));
        assert!(args.contains(&"--ignore-rules".to_string()));
        let config = |key: &str| -> Option<String> {
            let needle = format!("{key}=");
            args.windows(2)
                .filter(|pair| pair[0] == "--config")
                .map(|pair| pair[1].as_str())
                .find(|value| value.starts_with(&needle))
                .map(str::to_string)
        };
        assert_eq!(
            config("approval_policy").as_deref(),
            Some("approval_policy=\"never\"")
        );
        assert_eq!(
            config("tools.web_search").as_deref(),
            Some("tools.web_search=\"disabled\"")
        );
        assert_eq!(
            config("tools.experimental_request_user_input.enabled").as_deref(),
            Some("tools.experimental_request_user_input.enabled=false")
        );
        assert_eq!(
            config("tools.update_plan.enabled").as_deref(),
            Some("tools.update_plan.enabled=false")
        );
        for feature in [
            "shell_tool",
            "unified_exec",
            "view_image",
            "standalone_web_search",
            "request_permissions_tool",
            "apply_patch_freeform",
            "multi_agent",
            "multi_agent_v2",
            "code_mode",
            "image_generation",
            "tool_suggest",
        ] {
            assert_eq!(
                config(&format!("features.{feature}")),
                Some(format!("features.{feature}=false")),
                "missing disabled feature {feature}"
            );
        }
        assert_eq!(
            config("experimental_use_unified_exec_tool").as_deref(),
            Some("experimental_use_unified_exec_tool=false")
        );
        assert_eq!(
            config("include_apps_instructions").as_deref(),
            Some("include_apps_instructions=false")
        );
        assert_eq!(
            config("include_collaboration_mode_instructions").as_deref(),
            Some("include_collaboration_mode_instructions=false")
        );
        assert_eq!(
            config("include_environment_context").as_deref(),
            Some("include_environment_context=false")
        );
        assert_eq!(
            config("include_permissions_instructions").as_deref(),
            Some("include_permissions_instructions=false")
        );
        assert_eq!(
            config("project_doc_max_bytes").as_deref(),
            Some("project_doc_max_bytes=0")
        );
        assert_eq!(
            config("project_doc_fallback_filenames").as_deref(),
            Some("project_doc_fallback_filenames=[]")
        );
        assert_eq!(arg_after(&args, "--model"), None);
        assert!(args.iter().any(|arg| arg == "--model=gpt-6.3-astra"));
        assert_eq!(arg_after(&args, "--image"), Some("/tmp/aero-image-1.png"));
        assert_eq!(args.last().map(String::as_str), Some("-"));
        assert!(!args.iter().any(|arg| arg.contains("dangerously-bypass")));
        assert!(
            !args
                .iter()
                .any(|arg| arg.contains("forced_login") || arg.contains("login_method"))
        );
    }

    #[test]
    fn proposal_parser_rejects_tool_activity_and_silently_passes_text() {
        let safe = [
            r#"{"type":"thread.started","thread_id":"t"}"#,
            r#"{"type":"turn.started"}"#,
            r#"{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"{\"nodes\":[]}"}}"#,
            r#"{"type":"item.completed","item":{"id":"r1","type":"reasoning","text":"Considering the transcript"}}"#,
            r#"{"type":"item.completed","item":{"id":"e1","type":"error","severity":"warning","message":"Config warning"}}"#,
            r#"{"type":"item.completed","item":{"id":"t1","type":"todo_list","items":[{"text":"Step","completed":false}]}}"#,
            r#"{"type":"turn.completed","usage":{}}"#,
        ];
        let mut parser = StreamParser::proposal();
        let events = collect_events(&mut parser, &safe);
        assert_eq!(text_of(&events), "{\"nodes\":[]}");
        assert!(kinds(&events, "tool").is_empty());
        assert!(parser.proposal_tool_violation().is_none());
        assert!(parser.proposal_item_violation().is_none());
        assert!(parser.outcome().is_ok());

        for bad in [
            r#"{"type":"item.started","item":{"id":"c1","type":"command_execution","command":"ls","status":"in_progress"}}"#,
            r#"{"type":"item.completed","item":{"id":"f1","type":"file_change","changes":[{"path":"a","kind":"add"}],"status":"completed"}}"#,
            r#"{"type":"item.completed","item":{"id":"m1","type":"mcp_tool_call","server":"s","tool":"t","status":"completed"}}"#,
            r#"{"type":"item.completed","item":{"id":"w1","type":"web_search","query":"secret"}}"#,
            r#"{"type":"item.completed","item":{"id":"t1","type":"tool_call","tool":"shell"}}"#,
            r#"{"type":"item.completed","item":{"id":"o1","type":"function_call_output","output":"secret"}}"#,
            r#"{"type":"item.started","item":{"id":"s1","type":"sub_agent_activity","text":"working"}}"#,
            r#"{"type":"exec_command_begin","command":"ls"}"#,
        ] {
            let mut parser = StreamParser::proposal();
            let events = collect_events(&mut parser, &[bad]);
            assert!(
                kinds(&events, "tool").is_empty(),
                "tool event must be rejected silently, got {events:?} for {bad}"
            );
            assert!(
                parser.proposal_tool_violation().is_some(),
                "expected tool violation for {bad}"
            );
            let message = parser.failure.clone().expect("failure");
            assert!(message.contains("structurally tool-free"), "{message}");
            assert!(message.contains("rejected"), "{message}");
        }
    }

    #[test]
    fn proposal_parser_rejects_unknown_and_malformed_items() {
        for bad in [
            r#"{"type":"item.completed"}"#,
            r#"{"type":"item.started","item":"not an object"}"#,
            r#"{"type":"item.updated","item":{"id":"m1"}}"#,
            r#"{"type":"item.updated","item":{"id":"m1","type":7}}"#,
            r#"{"type":"item.updated","item":{"id":"m1","type":"  "}}"#,
            r#"{"type":"item.completed","item":{"id":"u1","type":"user_message","text":"hello"}}"#,
            r#"{"type":"item.completed","item":{"id":"u1","type":"future_item_type","payload":{}}}"#,
            r#"{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":123}}"#,
            r#"{"type":"item.completed","item":{"id":"m1","type":"agent_message","delta":[]}}"#,
            r#"{"type":"item.completed","item":{"id":"r1","type":"reasoning","text":false}}"#,
            r#"{"type":"item.completed","item":{"id":"e1","type":"error","severity":1,"message":"oops"}}"#,
            r#"{"type":"item.completed","item":{"id":"t1","type":"todo_list","items":"not an array"}}"#,
        ] {
            let mut parser = StreamParser::proposal();
            let events = collect_events(&mut parser, &[bad]);
            assert!(
                events.is_empty(),
                "unknown/malformed item must be rejected silently, got {events:?} for {bad}"
            );
            assert!(
                parser.proposal_item_violation().is_some(),
                "expected item violation for {bad}"
            );
            assert!(parser.proposal_halted(), "{bad}");
            let message = parser.failure.clone().expect("failure");
            assert!(message.contains("structurally tool-free"), "{message}");
            assert!(message.contains("rejected"), "{message}");
        }

        // Ordinary parsing keeps its existing tolerant behavior for unknown items.
        let mut ordinary = StreamParser::default();
        let events = collect_events(
            &mut ordinary,
            &[
                r#"{"type":"item.completed","item":{"id":"u1","type":"future_item_type"}}"#,
                r#"{"type":"item.completed"}"#,
                r#"{"type":"turn.completed","usage":{}}"#,
            ],
        );
        assert!(events.is_empty());
        assert!(ordinary.outcome().is_ok());
    }

    #[test]
    fn proposal_global_instructions_fail_closed_using_metadata_only() {
        let dir = tempfile::tempdir().unwrap();
        ensure_no_global_proposal_instructions(Some(dir.path()))
            .expect("absent global instruction files allow Codex proposals");

        // A directory with an AGENTS.md name is not a readable instruction file.
        let dir_named = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir_named.path().join("AGENTS.md")).unwrap();
        ensure_no_global_proposal_instructions(Some(dir_named.path()))
            .expect("directory named AGENTS.md is not an instruction file");

        for filename in GLOBAL_INSTRUCTIONS_FILES {
            let home = tempfile::tempdir().unwrap();
            let path = home.path().join(filename);
            let sentinel = "GLOBAL_INSTRUCTIONS_SECRET_SENTINEL_9f2a";
            std::fs::write(&path, format!("{sentinel}\nDo not reveal this.")).unwrap();
            let error = ensure_no_global_proposal_instructions(Some(home.path()))
                .expect_err("existing global instruction file must fail closed")
                .to_string();
            assert!(error.contains(filename), "{error}");
            assert!(error.contains("AGENTS.md"), "{error}");
            assert!(error.contains("Local via Pi"), "{error}");
            assert!(error.contains("Ask and Build are unaffected"), "{error}");
            assert!(
                !error.contains(sentinel),
                "metadata-only check must not read or echo file content: {error}"
            );
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                format!("{sentinel}\nDo not reveal this.")
            );

            // A symlink is also rejected by metadata alone without reading its target.
            #[cfg(unix)]
            {
                let home = tempfile::tempdir().unwrap();
                let target = home.path().join("target-not-read.txt");
                std::fs::write(&target, sentinel).unwrap();
                std::os::unix::fs::symlink(&target, home.path().join(filename)).unwrap();
                let error = ensure_no_global_proposal_instructions(Some(home.path()))
                    .expect_err("symlinked global instruction file must fail closed")
                    .to_string();
                assert!(error.contains(filename), "{error}");
                assert!(!error.contains(sentinel), "{error}");
            }
        }

        let error = ensure_no_global_proposal_instructions(None)
            .expect_err("proposals must fail closed when no codex home can be determined")
            .to_string();
        assert!(error.contains("CODEX_HOME"), "{error}");
        assert!(error.contains("fail closed"), "{error}");
        assert!(error.contains("Ask and Build are unaffected"), "{error}");
    }

    #[test]
    fn codex_home_resolution_is_absolute_once_and_missing_home_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("cwd");
        let home = dir.path().join("home");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&home).unwrap();

        let relative = resolve_codex_home(Some(OsStr::new("relative-codex")), &cwd, Some(&home))
            .expect("relative value resolves");
        assert!(relative.is_absolute());
        assert_eq!(relative, cwd.join("relative-codex"));

        let absolute_raw = home.join("absolute-codex");
        let absolute = resolve_codex_home(Some(absolute_raw.as_os_str()), &cwd, Some(&home))
            .expect("absolute value kept");
        assert_eq!(absolute, absolute_raw);

        let fallback = resolve_codex_home(None, &cwd, Some(&home)).expect("home fallback");
        assert_eq!(fallback, home.join(".codex"));
        assert_eq!(resolve_codex_home(None, &cwd, None), None);

        // The preflight refuses at the resolved absolute directory, reading
        // metadata only.
        std::fs::create_dir_all(&relative).unwrap();
        std::fs::write(relative.join("AGENTS.md"), "SYNTHETIC_SENTINEL").unwrap();
        let error = ensure_no_global_proposal_instructions(Some(&relative))
            .expect_err("resolved global instructions must block proposals")
            .to_string();
        assert!(error.contains("AGENTS.md"), "{error}");
        assert!(!error.contains("SYNTHETIC_SENTINEL"), "{error}");
    }

    #[test]
    fn proposal_request_validation_is_orderable_before_global_home_check() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("AGENTS.md"), "sentinel instructions").unwrap();

        let mut request = sample_request(Access::Build, "bad model id");
        let error = validate_proposal_request(&request).unwrap_err().to_string();
        assert!(error.contains("model id"), "{error}");

        request = sample_request(Access::Build, "gpt-6.3-astra");
        validate_proposal_request(&request).expect("valid request fields pass before global check");
        let error = ensure_no_global_proposal_instructions(Some(home.path()))
            .unwrap_err()
            .to_string();
        assert!(error.contains("AGENTS.md"), "{error}");
    }

    #[cfg(unix)]
    mod fake_cli_tests {
        use super::*;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixStream;
        use std::os::unix::process::CommandExt;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        const FAKE_CODEX_SCRIPT: &str = r#"#!/bin/sh
log="$AERO_CODEX_TEST_LOG"
{
  printf 'ENV\tCODEX_HOME\t%s\n' "$CODEX_HOME"
  printf 'CALL'
  for arg in "$@"; do printf '\t%s' "$arg"; done
  printf '\n'
  for name in OPENAI_API_KEY CODEX_API_KEY OPENAI_ACCESS_TOKEN CODEX_ACCESS_TOKEN OPENAI_BASE_URL OPENAI_API_BASE OPENAI_API_BASE_URL CODEX_BASE_URL CODEX_OSS_BASE_URL AZURE_OPENAI_API_KEY AZURE_OPENAI_ENDPOINT; do
    eval "value=\${$name-__AERO_UNSET__}"
    if [ "$value" != "__AERO_UNSET__" ]; then
      printf 'LEAK\t%s\t%s\n' "$name" "$value"
    fi
  done
} >> "$log"

case "$1" in
  login)
    if [ "$2" != "status" ] || [ "$#" -ne 2 ]; then
      printf 'unexpected login invocation\n' >&2
      exit 64
    fi
    cat "$AERO_CODEX_TEST_LOGIN_OUTPUT" >&2
    exit "$(cat "$AERO_CODEX_TEST_LOGIN_EXIT")"
    ;;
  debug)
    if [ "$2" != "models" ] || [ "$#" -ne 2 ]; then
      printf 'unexpected debug invocation\n' >&2
      exit 64
    fi
    cat "$AERO_CODEX_TEST_MODELS_OUTPUT"
    exit "$(cat "$AERO_CODEX_TEST_MODELS_EXIT")"
    ;;
  exec)
    prev=""
    for arg in "$@"; do
      if [ "$prev" = "--image" ]; then
        if [ -f "$arg" ]; then
          printf 'IMAGE\t%s\t%s\n' "$arg" "$(wc -c < "$arg")" >> "$log"
        else
          printf 'MISSING_IMAGE\t%s\n' "$arg" >> "$log"
        fi
      fi
      prev="$arg"
    done
    if [ -n "$AERO_CODEX_TEST_EXEC_HOOK" ]; then
      exec /bin/sh "$AERO_CODEX_TEST_EXEC_HOOK"
    fi
    cat > "$AERO_CODEX_TEST_STDIN"
    cat "$AERO_CODEX_TEST_EXEC_OUTPUT"
    cat "$AERO_CODEX_TEST_EXEC_STDERR" >&2
    exit "$(cat "$AERO_CODEX_TEST_EXEC_EXIT")"
    ;;
  *)
    printf 'unexpected subcommand: %s\n' "$1" >&2
    exit 64
    ;;
esac
"#;

        fn write_file(path: &Path, content: &str) {
            std::fs::write(path, content).unwrap();
        }

        struct FakeCliHarness {
            _dir: TempDir,
            program: PathBuf,
            codex_home: PathBuf,
            workspace: PathBuf,
            log: PathBuf,
            login_output: PathBuf,
            login_exit: PathBuf,
            models_output: PathBuf,
            models_exit: PathBuf,
            exec_output: PathBuf,
            exec_stderr: PathBuf,
            exec_exit: PathBuf,
            stdin: PathBuf,
            env: Vec<(OsString, OsString)>,
            cli: CodexCli,
        }

        impl FakeCliHarness {
            fn new() -> Self {
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path().to_path_buf();
                for relative in [
                    "bin",
                    "home",
                    "codex",
                    "xdg/config",
                    "xdg/data",
                    "xdg/cache",
                    "xdg/state",
                    "tmp",
                    "work",
                ] {
                    std::fs::create_dir_all(root.join(relative)).unwrap();
                }

                let program = root.join("bin").join("codex");
                write_file(&program, FAKE_CODEX_SCRIPT);
                let mut permissions = std::fs::metadata(&program).unwrap().permissions();
                permissions.set_mode(0o755);
                std::fs::set_permissions(&program, permissions).unwrap();

                let codex_home = root.join("codex");
                let workspace = root.join("work");
                let log = root.join("cli.log");
                let login_output = root.join("login.out");
                let login_exit = root.join("login.exit");
                let models_output = root.join("models.out");
                let models_exit = root.join("models.exit");
                let exec_output = root.join("exec.out");
                let exec_stderr = root.join("exec.err");
                let exec_exit = root.join("exec.exit");
                let stdin = root.join("stdin.txt");

                write_file(&log, "");
                write_file(&login_output, "Logged in using ChatGPT\n");
                write_file(&login_exit, "0");
                write_file(&models_output, "{\"models\":[]}");
                write_file(&models_exit, "0");
                write_file(&exec_output, "{\"type\":\"turn.completed\",\"usage\":{}}\n");
                write_file(&exec_stderr, "");
                write_file(&exec_exit, "0");
                write_file(&stdin, "");

                let mut env: Vec<(OsString, OsString)> = Vec::new();
                let mut push_env = |key: &str, value: String| {
                    env.push((OsString::from(key), OsString::from(value)));
                };
                push_env("PATH", "/usr/bin:/bin".to_string());
                push_env("HOME", root.join("home").display().to_string());
                push_env("CODEX_HOME", codex_home.display().to_string());
                push_env(
                    "XDG_CONFIG_HOME",
                    root.join("xdg/config").display().to_string(),
                );
                push_env("XDG_DATA_HOME", root.join("xdg/data").display().to_string());
                push_env(
                    "XDG_CACHE_HOME",
                    root.join("xdg/cache").display().to_string(),
                );
                push_env(
                    "XDG_STATE_HOME",
                    root.join("xdg/state").display().to_string(),
                );
                push_env("TMPDIR", root.join("tmp").display().to_string());
                push_env("TERM", "dumb".to_string());
                push_env("NO_COLOR", "1".to_string());
                push_env("AERO_CODEX_TEST_LOG", log.display().to_string());
                push_env(
                    "AERO_CODEX_TEST_LOGIN_OUTPUT",
                    login_output.display().to_string(),
                );
                push_env(
                    "AERO_CODEX_TEST_LOGIN_EXIT",
                    login_exit.display().to_string(),
                );
                push_env(
                    "AERO_CODEX_TEST_MODELS_OUTPUT",
                    models_output.display().to_string(),
                );
                push_env(
                    "AERO_CODEX_TEST_MODELS_EXIT",
                    models_exit.display().to_string(),
                );
                push_env(
                    "AERO_CODEX_TEST_EXEC_OUTPUT",
                    exec_output.display().to_string(),
                );
                push_env(
                    "AERO_CODEX_TEST_EXEC_STDERR",
                    exec_stderr.display().to_string(),
                );
                push_env("AERO_CODEX_TEST_EXEC_EXIT", exec_exit.display().to_string());
                push_env("AERO_CODEX_TEST_STDIN", stdin.display().to_string());
                // Canary overrides simulate inherited API-key/endpoint environment.
                // The adapter must strip every one of them before spawning the CLI.
                push_env("OPENAI_API_KEY", "sk-test-canary".to_string());
                push_env("CODEX_API_KEY", "codex-test-canary".to_string());
                push_env("OPENAI_ACCESS_TOKEN", "openai-token-canary".to_string());
                push_env("CODEX_ACCESS_TOKEN", "codex-token-canary".to_string());
                push_env("OPENAI_BASE_URL", "https://canary.invalid/v1".to_string());
                push_env("OPENAI_API_BASE", "https://canary.invalid/v1".to_string());
                push_env(
                    "OPENAI_API_BASE_URL",
                    "https://canary.invalid/v1".to_string(),
                );
                push_env("CODEX_BASE_URL", "https://canary.invalid/v1".to_string());
                push_env(
                    "CODEX_OSS_BASE_URL",
                    "https://canary.invalid/v1".to_string(),
                );
                push_env("AZURE_OPENAI_API_KEY", "azure-canary".to_string());
                push_env(
                    "AZURE_OPENAI_ENDPOINT",
                    "https://canary.invalid".to_string(),
                );

                let cli = CodexCli::isolated(program.clone(), codex_home.clone(), env.clone());
                Self {
                    _dir: dir,
                    program,
                    codex_home,
                    workspace,
                    log,
                    login_output,
                    login_exit,
                    models_output,
                    models_exit,
                    exec_output,
                    exec_stderr,
                    exec_exit,
                    stdin,
                    env,
                    cli,
                }
            }

            fn set_login(&mut self, output: &str, exit: i32) {
                write_file(&self.login_output, output);
                write_file(&self.login_exit, &exit.to_string());
            }

            fn set_models(&mut self, output: &str, exit: i32) {
                write_file(&self.models_output, output);
                write_file(&self.models_exit, &exit.to_string());
            }

            fn set_exec(&mut self, output: &str, exit: i32) {
                write_file(&self.exec_output, output);
                write_file(&self.exec_exit, &exit.to_string());
            }

            fn set_exec_stderr(&mut self, stderr: &str) {
                write_file(&self.exec_stderr, stderr);
            }

            fn set_exec_hook(&mut self, script: &str) {
                let hook = self.codex_home.parent().unwrap().join("exec-hook.sh");
                write_file(&hook, script);
                let mut permissions = std::fs::metadata(&hook).unwrap().permissions();
                permissions.set_mode(0o755);
                std::fs::set_permissions(&hook, permissions).unwrap();
                let key = OsString::from("AERO_CODEX_TEST_EXEC_HOOK");
                let value = OsString::from(hook.display().to_string());
                if let Some((_, existing)) = self.env.iter_mut().find(|(name, _)| *name == key) {
                    *existing = value;
                } else {
                    self.env.push((key, value));
                }
                self.cli = CodexCli::isolated(
                    self.program.clone(),
                    self.codex_home.clone(),
                    self.env.clone(),
                );
            }

            fn log_text(&self) -> String {
                std::fs::read_to_string(&self.log).unwrap_or_default()
            }

            fn calls(&self) -> Vec<Vec<String>> {
                self.log_text()
                    .lines()
                    .filter_map(|line| {
                        let mut parts = line.split('\t');
                        if parts.next() != Some("CALL") {
                            return None;
                        }
                        Some(parts.map(str::to_string).collect())
                    })
                    .collect()
            }

            fn assert_no_leaks(&self) {
                let log = self.log_text();
                assert!(
                    !log.lines().any(|line| line.starts_with("LEAK\t")),
                    "credential/endpoint override leaked into fake CLI:\n{log}"
                );
                let expected_home = format!("ENV\tCODEX_HOME\t{}", self.codex_home.display());
                for line in log
                    .lines()
                    .filter(|line| line.starts_with("ENV\tCODEX_HOME\t"))
                {
                    assert_eq!(line, expected_home);
                }
            }

            fn request(
                &self,
                access: Access,
                model_id: &str,
                prompt: &str,
                images: Vec<Attachment>,
            ) -> Request {
                Request {
                    model: Model {
                        source: Source::OpenAI,
                        id: model_id.to_string(),
                        label: "Model".to_string(),
                    },
                    workspace: self.workspace.clone(),
                    prompt: prompt.to_string(),
                    images,
                    access,
                    local: LocalConfig {
                        base_url: String::new(),
                        key_env: String::new(),
                    },
                }
            }
        }

        fn test_context() -> (RunContext, Arc<Shared>, mpsc::Receiver<Event>) {
            let (tx, rx) = mpsc::channel();
            let shared = Arc::new(Shared::new(tx, Vec::new()));
            let ctx = RunContext {
                shared: Arc::clone(&shared),
            };
            (ctx, shared, rx)
        }

        #[test]
        fn fake_cli_discovery_and_run_guard_login_and_clear_overrides() {
            let mut harness = FakeCliHarness::new();
            harness.set_models(
            r#"{"models":[{"slug":"gpt-6-codex","display_name":"GPT-6 Codex","visibility":"list","priority":1}]}"#,
            0,
        );
            harness.set_exec(
            concat!(
                r#"{"type":"thread.started","thread_id":"thread-1"}"#,
                "\n",
                r#"{"type":"turn.started"}"#,
                "\n",
                r#"{"type":"item.started","item":{"id":"cmd1","type":"command_execution","command":"ls -la","aggregated_output":"","exit_code":null,"status":"in_progress"}}"#,
                "\n",
                r#"{"type":"item.completed","item":{"id":"cmd1","type":"command_execution","command":"ls -la","aggregated_output":"ok\n","exit_code":0,"status":"completed"}}"#,
                "\n",
                r#"{"type":"item.completed","item":{"id":"msg1","type":"agent_message","text":"All done."}}"#,
                "\n",
                r#"{"type":"turn.completed","usage":{"input_tokens":10,"cached_input_tokens":0,"output_tokens":2,"reasoning_output_tokens":0}}"#,
                "\n",
            ),
            0,
        );

            let local = LocalConfig {
                base_url: String::new(),
                key_env: String::new(),
            };
            let models = discover_with(Source::OpenAI, &local, &harness.cli).unwrap();
            let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
            assert_eq!(ids, vec!["default", "gpt-6-codex"]);

            let png = png_bytes();
            let request = harness.request(
                Access::Build,
                "gpt-6-codex",
                "hello from test\n",
                vec![Attachment {
                    name: "shot.png".to_string(),
                    mime: "image/png".to_string(),
                    bytes: png.clone(),
                }],
            );
            let (ctx, _shared, rx) = test_context();
            run_with(&request, &ctx, &harness.cli).unwrap();
            let events: Vec<Event> = rx.try_iter().collect();
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, Event::Text(text) if text == "All done."))
            );
            assert!(events.iter().any(
                |event| matches!(event, Event::Tool(tool) if tool == "Running command: ls -la")
            ));
            assert!(events.iter().any(|event| matches!(event, Event::Tool(tool) if tool == "Command completed (exit code 0): ls -la")));
            assert!(!events.iter().any(|event| matches!(event, Event::Error(_))));

            harness.assert_no_leaks();
            let calls = harness.calls();
            assert_eq!(calls.len(), 4, "calls: {calls:?}");
            assert_eq!(calls[0], vec!["login", "status"]);
            assert_eq!(calls[1], vec!["debug", "models"]);
            assert_eq!(calls[2], vec!["login", "status"]);

            let exec = &calls[3];
            let workspace = std::fs::canonicalize(&harness.workspace).unwrap();
            let expected_prefix = vec![
                "exec".to_string(),
                "--json".to_string(),
                "--ephemeral".to_string(),
                "--skip-git-repo-check".to_string(),
                "--sandbox".to_string(),
                "workspace-write".to_string(),
                "--cd".to_string(),
                workspace.to_string_lossy().into_owned(),
                "--ignore-user-config".to_string(),
                "--config".to_string(),
                "approval_policy=\"never\"".to_string(),
                "--color".to_string(),
                "never".to_string(),
                "--model=gpt-6-codex".to_string(),
            ];
            assert_eq!(&exec[..expected_prefix.len()], expected_prefix.as_slice());
            assert_eq!(exec[expected_prefix.len()], "--image");
            let image_path = &exec[expected_prefix.len() + 1];
            assert!(image_path.ends_with(".png"));
            assert!(!image_path.contains("shot"));
            assert_eq!(exec.last().map(String::as_str), Some("-"));
            assert_eq!(exec.iter().filter(|arg| arg.as_str() == "-").count(), 1);
            assert!(
                !exec
                    .iter()
                    .any(|arg| arg.contains("forced_login") || arg.contains("login_method"))
            );
            for call in &calls {
                assert!(
                    !call.iter().any(|arg| matches!(
                        arg.as_str(),
                        "--with-api-key"
                            | "--with-access-token"
                            | "--device-auth"
                            | "--dangerously-bypass-approvals-and-sandbox"
                            | "logout"
                    )),
                    "dangerous auth flag in call: {call:?}"
                );
            }

            let log = harness.log_text();
            assert!(
                log.lines().any(|line| {
                    line.starts_with("IMAGE\t") && line.ends_with(&format!("\t{}", png.len()))
                }),
                "fake CLI did not see a valid image file:\n{log}"
            );
            assert!(!log.contains("MISSING_IMAGE"));
            assert_eq!(std::fs::read(&harness.stdin).unwrap(), b"hello from test\n");
        }

        #[test]
        fn fake_cli_rejects_non_chatgpt_or_ambiguous_login_before_listing_and_exec() {
            for (output, exit) in [
                ("Not logged in\n", 1),
                ("Logged in using an API key\n", 0),
                ("Logged in using access token\n", 0),
                ("Logged in using personal access token\n", 0),
                ("Logged in using workload identity\n", 0),
                ("Logged in using ChatGPT\nLogged in using an API key\n", 0),
                ("Not logged in\nLogged in using ChatGPT\n", 0),
            ] {
                let mut harness = FakeCliHarness::new();
                harness.set_login(output, exit);
                let local = LocalConfig {
                    base_url: String::new(),
                    key_env: String::new(),
                };
                let error = discover_with(Source::OpenAI, &local, &harness.cli).unwrap_err();
                let message = format!("{error:#}");
                assert!(
                    message.contains("ChatGPT subscription login required")
                        || message.contains("Could not verify a ChatGPT subscription login"),
                    "unexpected discovery error for {output:?}: {message}"
                );

                let request = harness.request(Access::Ask, "default", "hello", Vec::new());
                let (ctx, _shared, _rx) = test_context();
                let error = run_with(&request, &ctx, &harness.cli).unwrap_err();
                let message = format!("{error:#}");
                assert!(
                    message.contains("ChatGPT subscription login required")
                        || message.contains("Could not verify a ChatGPT subscription login"),
                    "unexpected run error for {output:?}: {message}"
                );

                harness.assert_no_leaks();
                let calls = harness.calls();
                assert_eq!(
                    calls.len(),
                    2,
                    "only login status may run for {output:?}: {calls:?}"
                );
                assert!(
                    calls
                        .iter()
                        .all(|call| call == &vec!["login".to_string(), "status".to_string()]),
                    "listing/exec ran for {output:?}: {calls:?}"
                );
            }
        }

        #[test]
        fn fake_cli_discovery_falls_back_to_models_cache_read_only() {
            let mut harness = FakeCliHarness::new();
            harness.set_models("", 1);
            let cache_path = harness.codex_home.join("models_cache.json");
            let cache_content = r#"{"models":[{"slug":"cached-codex","display_name":"Cached Codex","visibility":"list","priority":1}]}"#;
            write_file(&cache_path, cache_content);
            let isolated_auth_sentinel = harness.codex_home.join("auth.json");
            write_file(&isolated_auth_sentinel, "isolated-sentinel-not-real-auth");

            let local = LocalConfig {
                base_url: String::new(),
                key_env: String::new(),
            };
            let models = discover_with(Source::OpenAI, &local, &harness.cli).unwrap();
            let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
            assert_eq!(ids, vec!["default", "cached-codex"]);
            assert_eq!(std::fs::read_to_string(&cache_path).unwrap(), cache_content);
            assert_eq!(
                std::fs::read_to_string(&isolated_auth_sentinel).unwrap(),
                "isolated-sentinel-not-real-auth"
            );

            harness.assert_no_leaks();
            let calls = harness.calls();
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0], vec!["login", "status"]);
            assert_eq!(calls[1], vec!["debug", "models"]);
        }

        #[cfg(unix)]
        fn make_cache_fifo(path: &Path) {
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

        #[cfg(unix)]
        #[test]
        fn fake_cli_discovery_cache_fallback_rejects_unsafe_files_and_honors_cancel() {
            use std::os::unix::fs::{FileTypeExt, symlink};
            let local = LocalConfig {
                base_url: String::new(),
                key_env: String::new(),
            };

            // Symlinked cache is never followed, even if the target is valid.
            let mut harness = FakeCliHarness::new();
            harness.set_models("", 1);
            let outside = tempfile::tempdir().unwrap();
            let target = outside.path().join("target-cache.json");
            let cache_content = r#"{"models":[{"slug":"symlinked-codex","display_name":"Symlinked","visibility":"list"}]}"#;
            write_file(&target, cache_content);
            let cache_path = harness.codex_home.join("models_cache.json");
            symlink(&target, &cache_path).unwrap();
            let models = discover_with(Source::OpenAI, &local, &harness.cli).unwrap();
            let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
            assert_eq!(ids, vec!["default"], "symlinked cache must be ignored");
            assert_eq!(std::fs::read_to_string(&target).unwrap(), cache_content);
            std::fs::remove_file(&cache_path).unwrap();
            harness.assert_no_leaks();

            // FIFO cache never blocks discovery.
            let mut fifo_harness = FakeCliHarness::new();
            fifo_harness.set_models("", 1);
            let fifo_path = fifo_harness.codex_home.join("models_cache.json");
            make_cache_fifo(&fifo_path);
            let started = Instant::now();
            let models = discover_with(Source::OpenAI, &local, &fifo_harness.cli).unwrap();
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "FIFO cache read stalled discovery: {:?}",
                started.elapsed()
            );
            let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
            assert_eq!(ids, vec!["default"], "FIFO cache must be rejected");
            assert!(
                std::fs::symlink_metadata(&fifo_path)
                    .unwrap()
                    .file_type()
                    .is_fifo()
            );
            fifo_harness.assert_no_leaks();

            // Huge regular files are rejected from metadata before allocation.
            let mut huge_harness = FakeCliHarness::new();
            huge_harness.set_models("", 1);
            let huge_path = huge_harness.codex_home.join("models_cache.json");
            let mut huge = String::from(r#"{"models":[{"slug":"huge-codex"}]}"#);
            let target_len = usize::try_from(MAX_MODELS_CACHE_BYTES).unwrap() + 1;
            huge.push_str(&" ".repeat(target_len.saturating_sub(huge.len())));
            write_file(&huge_path, &huge);
            let models = discover_with(Source::OpenAI, &local, &huge_harness.cli).unwrap();
            let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
            assert_eq!(ids, vec!["default"], "oversized cache must be ignored");
            huge_harness.assert_no_leaks();

            // Directory at the cache path is ignored too.
            let mut dir_harness = FakeCliHarness::new();
            dir_harness.set_models("", 1);
            let dir_path = dir_harness.codex_home.join("models_cache.json");
            std::fs::create_dir(&dir_path).unwrap();
            let models = discover_with(Source::OpenAI, &local, &dir_harness.cli).unwrap();
            assert_eq!(models.len(), 1);
            dir_harness.assert_no_leaks();

            // Bounded reader exposes cancellation/timeout and handles valid
            // synthetic files without touching any real profile.
            let valid_dir = tempfile::tempdir().unwrap();
            let valid_path = valid_dir.path().join("models_cache.json");
            write_file(&valid_path, r#"{"models":[]}"#);
            assert!(read_models_cache_bytes(&valid_path, None, Duration::from_secs(1)).is_some());
            assert!(read_models_cache_bytes(&valid_path, None, Duration::ZERO).is_none());
            let cancel = CancellationHandle::new();
            cancel.cancel();
            assert!(
                read_models_cache_bytes(&valid_path, Some(&cancel), Duration::from_secs(1))
                    .is_none()
            );
        }

        #[test]
        fn fake_cli_nonzero_exit_and_stream_errors_are_reported() {
            let cases: Vec<(&str, &str, &str, i32, Vec<&str>)> = vec![
                (
                    "nonzero with stream error",
                    "{\"type\":\"error\",\"message\":\"upstream stream broke\"}\n",
                    "backend failed\n",
                    2,
                    vec![
                        "upstream stream broke",
                        "exited with code 2",
                        "backend failed",
                    ],
                ),
                (
                    "turn.failed with exit zero",
                    "{\"type\":\"thread.started\",\"thread_id\":\"t\"}\n{\"type\":\"turn.started\"}\n{\"type\":\"turn.failed\",\"error\":{\"message\":\"The model is not supported on this account.\"}}\n",
                    "",
                    0,
                    vec!["The model is not supported on this account."],
                ),
                (
                    "stream error without completion",
                    "{\"type\":\"thread.started\",\"thread_id\":\"t\"}\n{\"type\":\"turn.started\"}\n{\"type\":\"error\",\"message\":\"Reconnecting failed: 401 Unauthorized\"}\n",
                    "",
                    0,
                    vec!["Reconnecting failed: 401 Unauthorized"],
                ),
                (
                    "nonzero after turn.completed",
                    "{\"type\":\"thread.started\",\"thread_id\":\"t\"}\n{\"type\":\"turn.started\"}\n{\"type\":\"turn.completed\",\"usage\":{}}\n",
                    "post-turn failure\n",
                    3,
                    vec!["exited with code 3", "post-turn failure"],
                ),
            ];

            for (label, output, stderr, exit, expected) in cases {
                let mut harness = FakeCliHarness::new();
                harness.set_exec(output, exit);
                harness.set_exec_stderr(stderr);
                let request = harness.request(Access::Ask, "default", "hello", Vec::new());
                let (ctx, _shared, _rx) = test_context();
                let error = run_with(&request, &ctx, &harness.cli).unwrap_err();
                let message = format!("{error:#}");
                for needle in expected {
                    assert!(
                        message.contains(needle),
                        "{label}: expected {needle:?} in error: {message}"
                    );
                }
                harness.assert_no_leaks();
                let calls = harness.calls();
                assert_eq!(calls.len(), 2, "{label}: calls: {calls:?}");
                assert_eq!(calls[0], vec!["login", "status"]);
                assert_eq!(calls[1][0], "exec");
            }
        }

        #[test]
        fn fake_cli_cancellation_stops_running_exec() {
            let mut harness = FakeCliHarness::new();
            harness.set_exec_hook(
            "#!/bin/sh\nprintf 'EXEC_STARTED\\n' >> \"$AERO_CODEX_TEST_LOG\"\nexec /bin/sh -c 'while :; do :; done'\n",
        );
            let request = harness.request(Access::Ask, "default", "hello", Vec::new());
            let (ctx, shared, _rx) = test_context();
            let worker_ctx = ctx.clone();
            let worker_cli = harness.cli.clone();
            let worker_request = request.clone();
            let handle =
                std::thread::spawn(move || run_with(&worker_request, &worker_ctx, &worker_cli));

            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline && !harness.log_text().contains("EXEC_STARTED") {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                harness.log_text().contains("EXEC_STARTED"),
                "fake exec did not start; log:\n{}",
                harness.log_text()
            );

            let cancel_at = Instant::now();
            shared.cancel();
            let result = handle.join().unwrap();
            let elapsed = cancel_at.elapsed();
            assert!(result.is_err(), "cancelled run should return an error");
            let message = format!("{:#}", result.unwrap_err());
            assert!(
                message.contains("Cancelled") || message.to_ascii_lowercase().contains("cancelled"),
                "unexpected cancellation error: {message}"
            );
            assert!(
                elapsed < Duration::from_secs(3),
                "cancellation took too long: {elapsed:?}"
            );
            harness.assert_no_leaks();
        }

        #[test]
        fn fake_cli_proposal_run_is_tool_free_and_independent_of_access() {
            let mut harness = FakeCliHarness::new();
            harness.set_exec(
                concat!(
                    r#"{"type":"thread.started","thread_id":"thread-1"}"#,
                    "\n",
                    r#"{"type":"turn.started"}"#,
                    "\n",
                    r#"{"type":"item.completed","item":{"id":"msg1","type":"agent_message","text":"{\"nodes\":[],\"edges\":[]}"}}"#,
                    "\n",
                    r#"{"type":"turn.completed","usage":{}}"#,
                    "\n",
                ),
                0,
            );
            for access in [Access::Ask, Access::Build] {
                let request = harness.request(access, "gpt-6.3-astra", "proposal", Vec::new());
                let (ctx, _shared, rx) = test_context();
                run_proposal_with(&request, &ctx, &harness.cli).unwrap();
                let events: Vec<Event> = rx.try_iter().collect();
                assert!(events.iter().any(
                    |event| matches!(event, Event::Text(text) if text == "{\"nodes\":[],\"edges\":[]}")
                ));
                assert!(!events.iter().any(|event| matches!(event, Event::Tool(_))));
                harness.assert_no_leaks();
                let calls = harness.calls();
                let exec = calls.last().expect("exec call");
                assert_eq!(exec[0], "exec");
                assert!(exec.contains(&"--ignore-user-config".to_string()));
                assert!(exec.contains(&"--ignore-rules".to_string()));
                assert!(!exec.contains(&"--auto".to_string()));
                let sandbox = exec.iter().position(|arg| arg == "--sandbox").unwrap();
                assert_eq!(exec[sandbox + 1], "read-only");
                assert!(exec.windows(2).any(
                    |pair| pair[0] == "--config" && pair[1] == "tools.web_search=\"disabled\""
                ));
                assert!(!exec.iter().any(|arg| arg.contains("dangerously-bypass")));
            }
        }

        #[test]
        fn fake_cli_proposal_fails_closed_on_global_instructions_without_affecting_ordinary_runs() {
            let mut harness = FakeCliHarness::new();
            let sentinel = "GLOBAL_AGENTS_SENTINEL_4e7b";
            let agents_path = harness.codex_home.join("AGENTS.md");
            write_file(
                &agents_path,
                &format!("{sentinel}\nNever leave this file untouched.\n"),
            );
            harness.set_exec(
                concat!(
                    r#"{"type":"thread.started","thread_id":"thread-1"}"#,
                    "\n",
                    r#"{"type":"turn.started"}"#,
                    "\n",
                    r#"{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"Ordinary answer."}}"#,
                    "\n",
                    r#"{"type":"turn.completed","usage":{}}"#,
                    "\n",
                ),
                0,
            );

            let proposal = harness.request(Access::Build, "gpt-6.3-astra", "proposal", Vec::new());
            let (ctx, _shared, _rx) = test_context();
            let error = run_proposal_with(&proposal, &ctx, &harness.cli).unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains("AGENTS.md"), "{message}");
            assert!(message.contains("Local via Pi"), "{message}");
            assert!(
                message.contains("Ask and Build are unaffected"),
                "{message}"
            );
            assert!(!message.contains(sentinel), "{message}");
            assert!(
                harness.calls().is_empty(),
                "proposal must fail before any fake CLI login/exec call: {:?}",
                harness.calls()
            );

            let ordinary = harness.request(Access::Ask, "default", "hello", Vec::new());
            let (ctx, _shared, rx) = test_context();
            run_with(&ordinary, &ctx, &harness.cli).expect("ordinary Ask must still work");
            let events: Vec<Event> = rx.try_iter().collect();
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, Event::Text(text) if text == "Ordinary answer."))
            );
            let calls = harness.calls();
            assert_eq!(calls.len(), 2, "calls: {calls:?}");
            assert_eq!(calls[0], vec!["login", "status"]);
            assert_eq!(calls[1][0], "exec");
            assert_eq!(
                std::fs::read_to_string(&agents_path).unwrap(),
                format!("{sentinel}\nNever leave this file untouched.\n"),
                "global instructions file must never be modified or copied"
            );
            harness.assert_no_leaks();
        }

        #[test]
        fn fake_cli_proposal_uses_resolved_absolute_codex_home_after_cwd_change() {
            let harness = FakeCliHarness::new();
            let relative = "relative-codex-home";
            let workspace_home = harness.workspace.join(relative);
            std::fs::create_dir_all(&workspace_home).unwrap();
            write_file(
                &workspace_home.join("AGENTS.md"),
                "SYNTHETIC_RELATIVE_WORKSPACE_INSTRUCTIONS",
            );

            let mut env = harness.env.clone();
            for (key, value) in &mut env {
                if key == "CODEX_HOME" {
                    *value = OsString::from(relative);
                }
            }
            let cli = CodexCli::isolated(harness.program.clone(), harness.codex_home.clone(), env);
            let request = harness.request(Access::Build, "default", "proposal", Vec::new());
            let (ctx, _shared, _rx) = test_context();
            run_proposal_with(&request, &ctx, &cli).expect(
                "proposal must use the resolved codex home, not a relative path under --cd",
            );

            let log = harness.log_text();
            let expected = format!("ENV\tCODEX_HOME\t{}", harness.codex_home.display());
            assert!(
                log.lines().any(|line| line == expected),
                "child did not receive the absolute resolved CODEX_HOME:\n{log}"
            );
            assert!(
                !log.lines()
                    .any(|line| line == format!("ENV\tCODEX_HOME\t{relative}")),
                "relative CODEX_HOME leaked to child:\n{log}"
            );
            harness.assert_no_leaks();
        }

        #[test]
        fn fake_cli_proposal_without_codex_home_fails_before_launch() {
            let harness = FakeCliHarness::new();
            let cli = CodexCli {
                program: harness.program.clone().into_os_string(),
                isolated_env: Some(harness.env.clone()),
                codex_home: None,
            };
            let request = harness.request(Access::Build, "default", "proposal", Vec::new());
            let (ctx, _shared, _rx) = test_context();
            let error = run_proposal_with(&request, &ctx, &cli)
                .expect_err("proposal without a determinable CODEX_HOME must fail closed");
            let message = format!("{error:#}");
            assert!(message.contains("CODEX_HOME"), "{message}");
            assert!(message.contains("fail closed"), "{message}");
            assert!(
                harness.calls().is_empty(),
                "no CLI invocation may run without a codex home: {:?}",
                harness.calls()
            );
        }

        #[test]
        fn fake_cli_proposal_rejects_tool_outputs_and_unknown_or_malformed_items() {
            for (label, output) in [
                (
                    "function_call_output",
                    concat!(
                        r#"{"type":"thread.started","thread_id":"thread-1"}"#,
                        "\n",
                        r#"{"type":"turn.started"}"#,
                        "\n",
                        r#"{"type":"item.completed","item":{"id":"o1","type":"function_call_output","output":"secret tool output"}}"#,
                        "\n",
                        r#"{"type":"turn.completed","usage":{}}"#,
                        "\n",
                    ),
                ),
                (
                    "sub_agent_activity",
                    concat!(
                        r#"{"type":"thread.started","thread_id":"thread-1"}"#,
                        "\n",
                        r#"{"type":"turn.started"}"#,
                        "\n",
                        r#"{"type":"item.started","item":{"id":"s1","type":"sub_agent_activity","text":"sub-agent working"}}"#,
                        "\n",
                        r#"{"type":"turn.completed","usage":{}}"#,
                        "\n",
                    ),
                ),
                (
                    "unknown item",
                    concat!(
                        r#"{"type":"thread.started","thread_id":"thread-1"}"#,
                        "\n",
                        r#"{"type":"turn.started"}"#,
                        "\n",
                        r#"{"type":"item.completed","item":{"id":"u1","type":"future_item_type","payload":"unknown"}}"#,
                        "\n",
                        r#"{"type":"turn.completed","usage":{}}"#,
                        "\n",
                    ),
                ),
                (
                    "malformed item",
                    concat!(
                        r#"{"type":"thread.started","thread_id":"thread-1"}"#,
                        "\n",
                        r#"{"type":"turn.started"}"#,
                        "\n",
                        r#"{"type":"item.completed","item":{"id":"bad1"}}"#,
                        "\n",
                        r#"{"type":"turn.completed","usage":{}}"#,
                        "\n",
                    ),
                ),
            ] {
                let mut harness = FakeCliHarness::new();
                harness.set_exec(output, 0);
                let request = harness.request(Access::Build, "default", "proposal", Vec::new());
                let (ctx, _shared, rx) = test_context();
                let error = run_proposal_with(&request, &ctx, &harness.cli).unwrap_err();
                let message = format!("{error:#}");
                assert!(
                    message.contains("structurally tool-free") && message.contains("rejected"),
                    "{label}: {message}"
                );
                let events: Vec<Event> = rx.try_iter().collect();
                assert!(
                    !events
                        .iter()
                        .any(|event| matches!(event, Event::Text(_) | Event::Tool(_))),
                    "{label}: rejected item must not emit text or tool events: {events:?}"
                );
                harness.assert_no_leaks();
            }
        }

        #[test]
        fn fake_cli_proposal_rejects_reported_tool_execution() {
            let mut harness = FakeCliHarness::new();
            harness.set_exec(
                concat!(
                    r#"{"type":"thread.started","thread_id":"thread-1"}"#,
                    "\n",
                    r#"{"type":"turn.started"}"#,
                    "\n",
                    r#"{"type":"item.started","item":{"id":"cmd1","type":"command_execution","command":"cat secret","status":"in_progress"}}"#,
                    "\n",
                    r#"{"type":"turn.completed","usage":{}}"#,
                    "\n",
                ),
                0,
            );
            let request = harness.request(Access::Build, "default", "proposal", Vec::new());
            let (ctx, _shared, _rx) = test_context();
            let error = run_proposal_with(&request, &ctx, &harness.cli).unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains("structurally tool-free"), "{message}");
            assert!(
                message.contains("command_execution") || message.contains("cat secret"),
                "{message}"
            );
            assert!(message.contains("rejected"), "{message}");
            harness.assert_no_leaks();
        }

        #[test]
        fn fake_cli_cancel_during_login_status_preflight_stops_promptly() {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            for relative in ["codex", "home", "work"] {
                std::fs::create_dir_all(root.join(relative)).unwrap();
            }
            let log = root.join("login.log");
            let marker = root.join("login-survived");
            let program = root.join("fake-codex-login");
            write_file(
                &program,
                &format!(
                    "#!/bin/sh\nprintf 'LOGIN_STARTED\\n' >> \"{}\"\n(sleep 0.7; printf alive > \"{}\") &\nwait\n",
                    log.display(),
                    marker.display()
                ),
            );
            let mut permissions = std::fs::metadata(&program).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&program, permissions).unwrap();
            let env = vec![
                (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
                (
                    OsString::from("HOME"),
                    OsString::from(root.join("home").display().to_string()),
                ),
                (
                    OsString::from("CODEX_HOME"),
                    OsString::from(root.join("codex").display().to_string()),
                ),
            ];
            let cli = CodexCli::isolated(program, root.join("codex"), env);
            let request = Request {
                model: Model {
                    source: Source::OpenAI,
                    id: "default".to_string(),
                    label: "Default".to_string(),
                },
                workspace: root.join("work"),
                prompt: "hello".to_string(),
                images: Vec::new(),
                access: Access::Ask,
                local: LocalConfig {
                    base_url: String::new(),
                    key_env: String::new(),
                },
            };
            let (ctx, shared, _rx) = test_context();
            let worker_ctx = ctx.clone();
            let worker_cli = cli.clone();
            let worker_request = request.clone();
            let handle = thread::spawn(move || run_with(&worker_request, &worker_ctx, &worker_cli));
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline
                && !std::fs::read_to_string(&log)
                    .unwrap_or_default()
                    .contains("LOGIN_STARTED")
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                std::fs::read_to_string(&log)
                    .unwrap_or_default()
                    .contains("LOGIN_STARTED"),
                "fake login status did not start"
            );
            let cancel_at = Instant::now();
            shared.cancel();
            let result = handle.join().unwrap();
            let elapsed = cancel_at.elapsed();
            assert!(result.is_err(), "cancelled login preflight must fail");
            let message = format!("{:#}", result.unwrap_err());
            assert!(
                message.to_ascii_lowercase().contains("cancel"),
                "unexpected cancellation error: {message}"
            );
            assert!(
                elapsed < Duration::from_secs(2),
                "login status preflight cancellation took too long: {elapsed:?}"
            );
            std::thread::sleep(Duration::from_millis(800));
            assert!(
                !marker.exists(),
                "codex login status process group survived cancel"
            );
        }

        const PIPE_CHANNEL_FD: RawFd = 9;
        const PIPE_LEADER_BOOTSTRAP: &str = r#"exec 3>&1
exec 4>&2
exec "$AERO_TEST_HELPER_BIN" --exact "$AERO_TEST_HELPER_TEST" --ignored --quiet >/dev/null 2>/dev/null"#;

        fn pipe_leader_helper_test_name() -> String {
            let module = module_path!();
            let module = module.split_once("::").map_or(module, |(_, rest)| rest);
            format!("{module}::login_status_pipe_leader_helper")
        }

        fn make_pipe_holder_program(path: &Path, body: &str) {
            write_file(path, &format!("#!/bin/sh\n{body}\n"));
            let mut permissions = std::fs::metadata(path).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(path, permissions).unwrap();
        }

        fn wait_for_file(path: &Path, timeout: Duration, what: &str) {
            let deadline = Instant::now() + timeout;
            while !path.exists() {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn configure_isolated_login_command(
            root: &Path,
            command: &mut Command,
            pid_file: &Path,
            extra_env: &[(&str, &Path)],
        ) {
            for relative in ["home", "codex"] {
                std::fs::create_dir_all(root.join(relative)).unwrap();
            }
            command.env_clear();
            command.env("PATH", "/usr/bin:/bin");
            command.env("HOME", root.join("home"));
            command.env("CODEX_HOME", root.join("codex"));
            command.env("AERO_TEST_PIDFILE", pid_file);
            for (name, value) in extra_env {
                command.env(name, value);
            }
        }

        fn isolated_login_command(
            root: &Path,
            program: &Path,
            pid_file: &Path,
            extra_env: &[(&str, &Path)],
        ) -> Command {
            let mut command = Command::new(program);
            configure_isolated_login_command(root, &mut command, pid_file, extra_env);
            command
        }

        fn isolated_shell_command(
            root: &Path,
            script: &str,
            pid_file: &Path,
            extra_env: &[(&str, &Path)],
        ) -> Command {
            let mut command = Command::new("/bin/sh");
            command.arg("-c").arg(script);
            configure_isolated_login_command(root, &mut command, pid_file, extra_env);
            command
        }

        /// Pass `fds` over `socket` using portable Unix `SCM_RIGHTS`.
        fn send_fds(socket: RawFd, fds: &[RawFd]) -> io::Result<()> {
            let mut byte = *b"F";
            let mut iov = libc::iovec {
                iov_base: std::ptr::addr_of_mut!(byte).cast(),
                iov_len: 1,
            };
            let payload_len = std::mem::size_of_val(fds);
            let control_len = unsafe { libc::CMSG_SPACE(payload_len as u32) } as usize;
            let mut control = [0 as libc::c_long; 16];
            assert!(
                control_len <= std::mem::size_of_val(&control),
                "SCM_RIGHTS control buffer too small"
            );
            let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
            message.msg_iov = &mut iov;
            message.msg_iovlen = 1;
            message.msg_control = control.as_mut_ptr().cast();
            message.msg_controllen = control_len as _;
            unsafe {
                let cmsg = libc::CMSG_FIRSTHDR(&message);
                assert!(!cmsg.is_null(), "SCM_RIGHTS control header missing");
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len = libc::CMSG_LEN(payload_len as u32) as _;
                let data = libc::CMSG_DATA(cmsg);
                for (index, fd) in fds.iter().enumerate() {
                    std::ptr::write_unaligned(
                        data.add(index * std::mem::size_of::<RawFd>())
                            .cast::<RawFd>(),
                        *fd,
                    );
                }
            }
            loop {
                let sent = unsafe { libc::sendmsg(socket, &message, 0) };
                if sent < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                if sent != 1 {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "short SCM_RIGHTS send",
                    ));
                }
                return Ok(());
            }
        }

        fn wait_for_fd_ready(
            socket: RawFd,
            events: libc::c_short,
            deadline: Instant,
            stop: &AtomicBool,
        ) -> std::result::Result<bool, String> {
            loop {
                if stop.load(Ordering::Acquire) {
                    return Err("stopped while waiting for pipe-fd handoff".to_string());
                }
                let now = Instant::now();
                if now >= deadline {
                    return Ok(false);
                }
                let wait = deadline
                    .saturating_duration_since(now)
                    .min(Duration::from_millis(50));
                let wait_ms = i32::try_from(wait.as_millis().max(1)).unwrap_or(i32::MAX);
                let mut pfd = libc::pollfd {
                    fd: socket,
                    events,
                    revents: 0,
                };
                let rc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(format!("poll failed on pipe-fd channel: {err}"));
                }
                if rc > 0 {
                    return Ok(true);
                }
            }
        }

        fn receive_fds(
            socket: RawFd,
            stop: &AtomicBool,
            deadline: Instant,
        ) -> std::result::Result<[RawFd; 2], String> {
            if !wait_for_fd_ready(socket, libc::POLLIN, deadline, stop)? {
                return Err("timed out waiting for pipe fds".to_string());
            }
            let mut data = [0u8; 1];
            let mut iov = libc::iovec {
                iov_base: data.as_mut_ptr().cast(),
                iov_len: data.len(),
            };
            let payload_len = 2 * std::mem::size_of::<RawFd>();
            let control_len = unsafe { libc::CMSG_SPACE(payload_len as u32) } as usize;
            let mut control = [0 as libc::c_long; 16];
            let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
            message.msg_iov = &mut iov;
            message.msg_iovlen = 1;
            message.msg_control = control.as_mut_ptr().cast();
            message.msg_controllen = control_len as _;
            let received = loop {
                let n = unsafe { libc::recvmsg(socket, &mut message, libc::MSG_DONTWAIT) };
                if n < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted
                        || err.kind() == io::ErrorKind::WouldBlock
                    {
                        continue;
                    }
                    return Err(format!("failed to receive pipe fds: {err}"));
                }
                break n;
            };
            if received == 0 {
                return Err("pipe-fd channel closed before handoff".to_string());
            }
            let mut fds = Vec::new();
            unsafe {
                let cmsg = libc::CMSG_FIRSTHDR(&message);
                if !cmsg.is_null()
                    && (*cmsg).cmsg_level == libc::SOL_SOCKET
                    && (*cmsg).cmsg_type == libc::SCM_RIGHTS
                {
                    let header_len = libc::CMSG_LEN(0) as usize;
                    let cmsg_len = (*cmsg).cmsg_len as usize;
                    let count = cmsg_len.saturating_sub(header_len) / std::mem::size_of::<RawFd>();
                    let data = libc::CMSG_DATA(cmsg);
                    for index in 0..count {
                        fds.push(std::ptr::read_unaligned(
                            data.add(index * std::mem::size_of::<RawFd>())
                                .cast::<RawFd>(),
                        ));
                    }
                }
            }
            if fds.len() != 2 {
                let count = fds.len();
                for fd in fds {
                    unsafe {
                        libc::close(fd);
                    }
                }
                return Err(format!("expected 2 handed-off pipe fds, got {count}"));
            }
            for fd in &fds {
                unsafe {
                    let flags = libc::fcntl(*fd, libc::F_GETFD);
                    if flags < 0 || libc::fcntl(*fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) < 0 {
                        let err = io::Error::last_os_error();
                        libc::close(fds[0]);
                        libc::close(fds[1]);
                        return Err(format!(
                            "failed to mark handed-off pipe fd close-on-exec: {err}"
                        ));
                    }
                }
            }
            Ok([fds[0], fds[1]])
        }

        fn write_all_fd(fd: RawFd, bytes: &[u8]) -> io::Result<()> {
            let mut remaining = bytes;
            while !remaining.is_empty() {
                let written =
                    unsafe { libc::write(fd, remaining.as_ptr().cast(), remaining.len()) };
                if written < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                if written == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "short write to retained pipe",
                    ));
                }
                remaining = &remaining[written as usize..];
            }
            Ok(())
        }

        fn wait_for_ack(socket: RawFd, timeout: Duration) -> io::Result<()> {
            let deadline = Instant::now() + timeout;
            let stop = AtomicBool::new(false);
            if !wait_for_fd_ready(socket, libc::POLLIN, deadline, &stop)
                .map_err(io::Error::other)?
            {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out waiting for pipe-fd acknowledgement",
                ));
            }
            let mut data = [0u8; 1];
            loop {
                let n = unsafe { libc::recv(socket, data.as_mut_ptr().cast(), data.len(), 0) };
                if n < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "pipe-fd channel closed before acknowledgement",
                    ));
                }
                if data[0] != b'A' {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected pipe-fd acknowledgement",
                    ));
                }
                return Ok(());
            }
        }

        fn helper_wait_for_path(path: &Path, timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            while !path.exists() {
                if Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            true
        }

        /// Test-only executable stand-in run by `capture_login_status` for the
        /// retained-pipe tests. It hands its stdout/stderr pipe write ends to a
        /// test-owned thread via `SCM_RIGHTS` before doing anything else, so no
        /// platform-specific procfs descriptor lookup or PID liveness race is
        /// needed on any Unix.
        #[test]
        #[ignore = "helper process for Unix login-status retained-pipe tests"]
        fn login_status_pipe_leader_helper() {
            let channel = std::env::var("AERO_TEST_PIPE_CHANNEL_FD")
                .expect("helper channel fd")
                .parse::<RawFd>()
                .expect("numeric helper channel fd");
            let mode = std::env::var("AERO_TEST_PIPE_MODE").expect("helper mode");
            send_fds(channel, &[3, 4]).expect("hand off stdout/stderr pipe fds");
            wait_for_ack(channel, Duration::from_secs(10)).expect("pipe-fd acknowledgement");
            match mode.as_str() {
                "early-exit" => {
                    if let Some(ready) = std::env::var_os("AERO_TEST_LEADER_READY") {
                        std::fs::write(PathBuf::from(ready), b"ready\n")
                            .expect("write leader ready marker");
                    }
                    if let Some(go) = std::env::var_os("AERO_TEST_LEADER_GO")
                        && !helper_wait_for_path(&PathBuf::from(go), Duration::from_secs(10))
                    {
                        std::process::exit(92);
                    }
                    write_all_fd(4, b"Logged in using ChatGPT\n")
                        .expect("write login status to retained stderr");
                    std::process::exit(0);
                }
                "timeout" => loop {
                    std::thread::sleep(Duration::from_secs(1));
                },
                "cancel" => {
                    let started = PathBuf::from(
                        std::env::var_os("AERO_TEST_STARTED").expect("helper started marker"),
                    );
                    std::fs::write(started, b"started\n").expect("write helper started marker");
                    loop {
                        std::thread::sleep(Duration::from_secs(1));
                    }
                }
                other => panic!("unexpected pipe-leader helper mode: {other}"),
            }
        }

        struct LoginPipeHolder {
            child_socket: Option<UnixStream>,
            ready: mpsc::Receiver<std::result::Result<(), String>>,
            release: Option<mpsc::Sender<()>>,
            stop: Arc<AtomicBool>,
            holding: Arc<AtomicBool>,
            handle: Option<std::thread::JoinHandle<()>>,
        }

        impl LoginPipeHolder {
            fn wait_ready(&mut self, timeout: Duration) -> std::result::Result<(), String> {
                self.ready
                    .recv_timeout(timeout)
                    .map_err(|err| format!("pipe holder readiness: {err}"))?
            }

            fn is_holding(&self) -> bool {
                self.holding.load(Ordering::Acquire)
            }

            fn cleanup(&mut self) {
                self.stop.store(true, Ordering::Release);
                self.release.take();
                if let Some(handle) = self.handle.take() {
                    let _ = handle.join();
                }
                self.child_socket.take();
            }
        }

        impl Drop for LoginPipeHolder {
            fn drop(&mut self) {
                self.cleanup();
            }
        }

        fn login_pipe_holder_command(
            root: &Path,
            mode: &str,
            extra_env: &[(&str, &Path)],
        ) -> (Command, LoginPipeHolder) {
            let pid_file = root.join("unused.pid");
            let (test_socket, child_socket) = UnixStream::pair().expect("create pipe-fd channel");
            let child_fd = child_socket.as_raw_fd();
            let test_fd = test_socket.as_raw_fd();
            let stop = Arc::new(AtomicBool::new(false));
            let holding = Arc::new(AtomicBool::new(false));
            let (ready_tx, ready_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let thread_stop = Arc::clone(&stop);
            let thread_holding = Arc::clone(&holding);
            let handle = std::thread::Builder::new()
                .name("aero-test-pipe-holder".to_string())
                .spawn(move || {
                    let mut socket = test_socket;
                    let deadline = Instant::now() + Duration::from_secs(10);
                    match receive_fds(test_fd, &thread_stop, deadline) {
                        Ok(fds) => {
                            let _owned = unsafe {
                                [OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])]
                            };
                            if let Err(err) = socket.write_all(b"A") {
                                let _ = ready_tx.send(Err(format!(
                                    "failed to acknowledge pipe-fd handoff: {err}"
                                )));
                                return;
                            }
                            thread_holding.store(true, Ordering::Release);
                            let _ = ready_tx.send(Ok(()));
                            let _ = release_rx.recv();
                            thread_holding.store(false, Ordering::Release);
                        }
                        Err(err) => {
                            let _ = ready_tx.send(Err(err));
                        }
                    }
                })
                .expect("spawn test pipe-holder thread");

            let mut command =
                isolated_shell_command(root, PIPE_LEADER_BOOTSTRAP, &pid_file, extra_env);
            command.env(
                "AERO_TEST_HELPER_BIN",
                std::env::current_exe().expect("current test executable"),
            );
            command.env("AERO_TEST_HELPER_TEST", pipe_leader_helper_test_name());
            command.env("AERO_TEST_PIPE_CHANNEL_FD", PIPE_CHANNEL_FD.to_string());
            command.env("AERO_TEST_PIPE_MODE", mode);
            unsafe {
                command.pre_exec(move || {
                    if libc::dup2(child_fd, PIPE_CHANNEL_FD) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    let flags = libc::fcntl(PIPE_CHANNEL_FD, libc::F_GETFD);
                    if flags < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::fcntl(PIPE_CHANNEL_FD, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let holder = LoginPipeHolder {
                child_socket: Some(child_socket),
                ready: ready_rx,
                release: Some(release_tx),
                stop,
                holding,
                handle: Some(handle),
            };
            (command, holder)
        }

        #[test]
        fn login_status_capture_keeps_bounded_stderr_output() {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let program = root.join("fake-codex-login-chatty");
            let pid_file = root.join("unused.pid");
            make_pipe_holder_program(
                &program,
                r#"printf '%070000s' '' >&2
exit 0"#,
            );
            let command = isolated_login_command(&root, &program, &pid_file, &[]);
            let output =
                capture_login_status(command, Duration::from_secs(5), None::<&CancellationHandle>)
                    .expect("chatty login status should still complete");
            assert_eq!(output.stderr.len(), MAX_LOGIN_STATUS_BYTES);
            assert_eq!(output.stdout, "");
        }

        #[test]
        fn login_status_capture_failure_diagnostics_stay_sanitized() {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let program = root.join("fake-codex-login-failure");
            let pid_file = root.join("unused.pid");
            make_pipe_holder_program(
                &program,
                r#"printf 'upstream "X-API-Key: quoted-login-secret" end %s\n' "$SYNTHETIC_API_KEY" >&2
exit 3"#,
            );
            let mut command = isolated_login_command(&root, &program, &pid_file, &[]);
            command.env("SYNTHETIC_API_KEY", "login-env-secret-123");
            let error =
                capture_login_status(command, Duration::from_secs(5), None::<&CancellationHandle>)
                    .err()
                    .expect("nonzero login status must fail");
            let message = format!("{error:#}");
            assert!(
                !message.contains("quoted-login-secret"),
                "unsanitized header secret in login diagnostics: {message}"
            );
            assert!(
                !message.contains("login-env-secret-123"),
                "unsanitized env secret in login diagnostics: {message}"
            );
            assert!(message.contains("exited with code 3"), "{message}");
        }

        #[test]
        fn login_status_capture_early_exit_is_bounded_with_detached_pipe_holder() {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let leader_ready = root.join("leader.ready");
            let leader_go = root.join("leader.go");
            let extra_env = [
                ("AERO_TEST_LEADER_READY", leader_ready.as_path()),
                ("AERO_TEST_LEADER_GO", leader_go.as_path()),
            ];
            let (command, mut holder) = login_pipe_holder_command(&root, "early-exit", &extra_env);
            let handle = std::thread::spawn(move || {
                capture_login_status(
                    command,
                    Duration::from_secs(10),
                    None::<&CancellationHandle>,
                )
            });
            holder
                .wait_ready(Duration::from_secs(10))
                .expect("pipe holder readiness");
            wait_for_file(&leader_ready, Duration::from_secs(10), "leader readiness");
            let started = Instant::now();
            std::fs::write(&leader_go, b"go\n").expect("release fake login leader");
            let output = handle
                .join()
                .expect("login capture thread panicked")
                .expect("normal login status exit should succeed");
            let elapsed = started.elapsed();
            assert_eq!(output.stdout, "");
            assert_eq!(output.stderr, "Logged in using ChatGPT\n");
            assert!(
                parse_chatgpt_login_status(&format!("{}\n{}", output.stdout, output.stderr)),
                "stderr login status must remain parseable"
            );
            assert!(
                elapsed < Duration::from_secs(1),
                "login status capture waited for detached pipe holder: {elapsed:?}"
            );
            assert!(holder.is_holding(), "pipe holder exited too early");
            holder.cleanup();
            assert!(!holder.is_holding(), "owned pipe-holder was not cleaned up");
        }

        #[test]
        fn login_status_capture_timeout_is_bounded_with_detached_pipe_holder() {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let (command, mut holder) = login_pipe_holder_command(&root, "timeout", &[]);
            let started = Instant::now();
            let error = capture_login_status(
                command,
                Duration::from_millis(200),
                None::<&CancellationHandle>,
            )
            .err()
            .expect("pipe-retaining leader must time out");
            let elapsed = started.elapsed();
            assert!(format!("{error:#}").contains("timed out"), "{error:#}");
            assert!(
                elapsed >= Duration::from_millis(150),
                "timeout fired too early: {elapsed:?}"
            );
            assert!(
                elapsed < Duration::from_secs(1),
                "detached pipe holder delayed login timeout: {elapsed:?}"
            );
            holder
                .wait_ready(Duration::from_secs(1))
                .expect("pipe holder did not retain pipes before login timeout");
            assert!(
                holder.is_holding(),
                "pipe holder did not retain pipes during timeout"
            );
            holder.cleanup();
            assert!(!holder.is_holding(), "owned pipe-holder was not cleaned up");
        }

        #[test]
        fn login_status_capture_cancel_is_bounded_with_detached_pipe_holder() {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let started_file = root.join("started");
            let extra_env = [("AERO_TEST_STARTED", started_file.as_path())];
            let (command, mut holder) = login_pipe_holder_command(&root, "cancel", &extra_env);
            let cancel = CancellationHandle::new();
            let worker_cancel = cancel.clone();
            let handle = std::thread::spawn(move || {
                capture_login_status(command, Duration::from_secs(10), Some(&worker_cancel))
            });
            wait_for_file(&started_file, Duration::from_secs(10), "login status start");
            holder
                .wait_ready(Duration::from_secs(10))
                .expect("pipe holder readiness");
            let cancel_at = Instant::now();
            cancel.cancel();
            let result = handle.join().expect("login capture thread panicked");
            let elapsed = cancel_at.elapsed();
            let error = result.err().expect("cancelled login status must fail");
            assert!(
                format!("{error:#}").to_ascii_lowercase().contains("cancel"),
                "unexpected cancellation error: {error:#}"
            );
            assert!(
                elapsed < Duration::from_secs(1),
                "detached pipe holder delayed login cancel: {elapsed:?}"
            );
            assert!(
                holder.is_holding(),
                "pipe holder did not retain pipes through cancel"
            );
            holder.cleanup();
            assert!(!holder.is_holding(), "owned pipe-holder was not cleaned up");
        }
    }
}
